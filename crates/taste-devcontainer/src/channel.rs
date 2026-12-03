//! The environment channel: how a relocated agent reaches the IDE.
//!
//! # Why the direction is inverted
//!
//! Phase 4 relocated the agent into its environment's devcontainer and then
//! hit a wall on every SELinux-enforcing host. The IDE bound its unix
//! sockets — one MCP socket per environment, one auth-proxy socket per
//! workspace — and bind-mounted them into the container. Mounting worked.
//! Dialling did not: a `container_t` process is refused `connectto` on a
//! socket whose listener is the unconfined desktop app, so `connect(2)`
//! returns `EACCES` however the file is labelled. Re-verified live on this
//! host (Fedora 44, `getenforce` → `Enforcing`), including with the `:z`
//! relabel that makes the socket `container_file_t` and readable. The
//! `AgentHosting` probe therefore refused relocation there, which was
//! correct and useless.
//!
//! Two things are permitted, and both were re-verified live:
//!
//! - a `container_t` process may connect to a socket **it** bound, and
//! - the unconfined IDE may connect to a socket a `container_t` process
//!   bound.
//!
//! So the endpoint moves into the container. The IDE `podman exec`s one
//! helper per environment; the helper binds
//! [`taste_core::environment::container_mcp_socket`] and
//! [`taste_core::environment::container_auth_socket`] **inside** the
//! container, and everything in there — the agent's MCP stdio bridge, its
//! auth forwarder — dials a socket bound by its own peer. Container to
//! container. Nothing crosses the SELinux boundary as a socket at all.
//!
//! # Why the bytes ride `podman exec` stdio
//!
//! The helper has to hand what it accepts back to the IDE somehow, and its
//! own stdio is already an IDE-owned pipe: `podman exec -i` is how the
//! relocated agent speaks ACP, so it is a channel this design already
//! trusts and already depends on. Measured byte-exact for 200 KB of random
//! data through `podman exec -i` on this host.
//!
//! The alternative — the container binding a socket in a shared host
//! directory for the IDE to dial (also permitted) — needs a mount, a
//! rendezvous protocol on top of it, and a connection pool to avoid a
//! stall, to arrive at the same place. One less moving part wins, and the
//! IDE now bind-mounts **no** socket into a repo-built container.
//!
//! # Why it multiplexes
//!
//! One exec per connection was measured and rejected: `podman exec` costs
//! ~190 ms on this host. MCP would survive that (one agent, one long-lived
//! connection) but the auth path would not — hyper pools connections and an
//! SSE turn holds one open, so every request would pay it, on the path the
//! user watches token by token. One exec per *environment*, framed, pays it
//! once per container.
//!
//! # Identity is still the channel, not the wire
//!
//! ENVIRONMENTS.md's "the socket is the identity" survives the move intact,
//! and by the same construction. The IDE knows which container it exec'd
//! into, so it knows which environment the far end of that pipe is; the
//! environment id is attached here, at the demux, exactly where it used to
//! be attached at `accept`. Nothing a client sends names an environment,
//! and [`Service`] is a closed set of codes — a container cannot ask for an
//! environment, only for one of the things the IDE serves it.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing_mutex::stdsync::Mutex;

use anyhow::{bail, Context, Result};
use taste_core::environment::{self, EnvironmentId};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

/// What the IDE serves down an environment channel.
///
/// Deliberately a closed set, and deliberately a code on the wire
/// rather than a name: the container asks for one of the things the IDE
/// offers, and there is no string for it to get creative with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    /// This environment's MCP server — the tools, routed to this
    /// environment because of which channel they arrived on.
    Mcp,
    /// The workspace's auth proxy. The wire carries its own identity (a
    /// per-environment placeholder), so this is the same proxy every
    /// environment reaches; the channel does not have to be the identity
    /// here, and is not.
    Auth,
    /// Runs of `task` the IDE's wrapper reports — from the user's terminal,
    /// the agent's shell, `ide_exec` — for the Tasks section to show. The
    /// channel is the identity, as for MCP: a run is the environment's whose
    /// container it was reported from.
    Tasks,
}

impl Service {
    pub fn code(self) -> u8 {
        match self {
            Service::Mcp => 1,
            Service::Auth => 2,
            Service::Tasks => 3,
        }
    }

    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Service::Mcp),
            2 => Some(Service::Auth),
            3 => Some(Service::Tasks),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Service::Mcp => "mcp",
            Service::Auth => "auth",
            Service::Tasks => "tasks",
        }
    }
}

/// One end of a demultiplexed connection, as the IDE's servers see it.
///
/// An in-memory duplex rather than a socket: the byte stream is the whole
/// contract, and both consumers ([`taste-mcp`]'s connection handler and the
/// auth proxy's hyper service) are already generic over it. Its buffer is
/// where backpressure comes from — a consumer that stops reading stops the
/// mux reading the pipe, which stops the helper reading the socket, all the
/// way back to the client.
pub type ChannelStream = tokio::io::DuplexStream;

/// The IDE's side of what a channel carries.
///
/// Implemented in `taste-app`, which is the one crate that can see both the
/// MCP server and the auth proxy. Kept as a trait so `taste-devcontainer`
/// depends on neither.
pub trait ChannelServices: Send + Sync + 'static {
    /// Whether this service is available at all. A proxy switched off with
    /// `TASTE_AUTH_PROXY=0` is not, and the hosting probe must not fail an
    /// environment for a door the IDE never opened.
    fn serves(&self, service: Service) -> bool;

    /// Take one connection an in-container client just made. Called on the
    /// IDE's runtime; implementations spawn and return.
    fn accept(&self, env: &EnvironmentId, service: Service, stream: ChannelStream);
}

/// Buffer per demultiplexed connection, both directions.
///
/// Large enough that an SSE turn never stalls on a slow reader in practice,
/// small enough that a stuck consumer cannot grow the IDE: the mux blocks
/// instead, which is the backpressure this design wants.
const CHANNEL_BUFFER: usize = 256 * 1024;

/// Ceiling on one frame's payload. The helper never writes more (it caps
/// its own reads), so anything larger is a corrupt or hostile stream and
/// the channel dies rather than allocating.
const MAX_FRAME: usize = 64 * 1024;

/// How long the helper gets to bind its sockets and say so.
const READY_TIMEOUT: Duration = Duration::from_secs(20);

// --- framing ---------------------------------------------------------------

/// A frame header: `u32be channel | u8 kind | u32be len`.
pub const HEADER_LEN: usize = 9;

/// Frame kinds. `Open` only ever travels container→IDE: the container's
/// clients are the ones that connect, and the IDE never opens a channel of
/// its own. (Agent-created terminals, the next batch, are `podman exec`s in
/// their own right and want nothing from this pipe.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// A client in the container connected to `service`; `channel` is its
    /// id from here on.
    Open { channel: u32, service: Service },
    /// Payload for a live channel.
    Data { channel: u32, bytes: Vec<u8> },
    /// One end hung up. Sent by both sides.
    Close { channel: u32 },
}

impl Frame {
    pub fn encode(&self) -> Vec<u8> {
        let (channel, kind, payload): (u32, u8, &[u8]) = match self {
            Frame::Open { channel, service } => (
                *channel,
                0,
                &SERVICE_CODES[service.code() as usize..service.code() as usize + 1],
            ),
            Frame::Data { channel, bytes } => (*channel, 1, bytes),
            Frame::Close { channel } => (*channel, 2, &[]),
        };
        let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
        out.extend_from_slice(&channel.to_be_bytes());
        out.push(kind);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// Decode one frame from the front of `buf`, returning it and how many
    /// bytes it consumed. `Ok(None)` means "not a whole frame yet".
    pub fn decode(buf: &[u8]) -> Result<Option<(Frame, usize)>> {
        if buf.len() < HEADER_LEN {
            return Ok(None);
        }
        let channel = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let kind = buf[4];
        let len = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]) as usize;
        if len > MAX_FRAME {
            bail!("channel frame claims {len} bytes, over the {MAX_FRAME} ceiling");
        }
        if buf.len() < HEADER_LEN + len {
            return Ok(None);
        }
        let payload = &buf[HEADER_LEN..HEADER_LEN + len];
        let frame = match kind {
            0 => {
                let code = *payload
                    .first()
                    .context("an open frame carries a service code")?;
                let service = Service::from_code(code)
                    .with_context(|| format!("no service has code {code}"))?;
                Frame::Open { channel, service }
            }
            1 => Frame::Data {
                channel,
                bytes: payload.to_vec(),
            },
            2 => Frame::Close { channel },
            other => bail!("unknown channel frame kind {other}"),
        };
        Ok(Some((frame, HEADER_LEN + len)))
    }
}

/// Service codes as bytes, so an `Open` frame's one-byte payload can be
/// borrowed rather than allocated. Indexed by the code itself.
const SERVICE_CODES: [u8; 4] = [0, 1, 2, 3];

// --- the in-container helper ----------------------------------------------

/// The helper, as a node program.
///
/// `node` for the same reason every other in-container helper here is node:
/// the image belongs to the repo, and the one interpreter an ACP agent's
/// presence guarantees is the one its adapter is written in. It is also
/// what the hosting probe has already established is present.
///
/// It binds one socket per service, tags each accepted connection with that
/// service, and shuttles everything over its own stdio. stdout carries
/// frames and nothing else; stderr carries readiness and diagnostics, so a
/// helper that cannot bind SAYS so instead of hanging.
///
/// Backpressure is honoured in both directions — `pause()` when the far
/// side's buffer is full, `resume()` on drain — because an SSE turn streams
/// through here and a dropped byte is a corrupted turn.
pub const HELPER: &str = "\
const net=require('net'),fs=require('fs'),path=require('path');\
const dir=process.argv[1],all=process.argv.slice(2);\
const specs=all.filter(a=>/^[0-9]+:/.test(a));\
fs.mkdirSync(dir,{recursive:true,mode:0o700});\
for(const w of all.filter(a=>a.startsWith('w:'))){\
const [,name,mode,b64]=w.split(':');const p=path.join(dir,name);\
fs.mkdirSync(path.dirname(p),{recursive:true,mode:0o700});\
const body=Buffer.from(b64,'base64').toString().split('@NODE@').join(process.execPath).split('@DIR@').join(dir);\
fs.writeFileSync(p+'.part',body,{mode:parseInt(mode,8)});fs.renameSync(p+'.part',p)}\
const chans=new Map();let next=1;\
const out=process.stdout;\
const frame=(id,kind,payload)=>{\
const h=Buffer.alloc(9);h.writeUInt32BE(id,0);h.writeUInt8(kind,4);\
h.writeUInt32BE(payload.length,5);\
return out.write(Buffer.concat([h,payload]))};\
const paused=[];\
out.on('drain',()=>{while(paused.length)paused.pop().resume()});\
const listen=(spec)=>{\
const [code,name]=spec.split(':');\
const p=path.join(dir,name);try{fs.unlinkSync(p)}catch(e){}\
const srv=net.createServer(c=>{\
const id=next++;chans.set(id,c);\
frame(id,0,Buffer.from([parseInt(code,10)]));\
c.on('data',d=>{\
for(let i=0;i<d.length;i+=65536){\
if(!frame(id,1,d.subarray(i,Math.min(i+65536,d.length)))){c.pause();paused.push(c)}}});\
const gone=()=>{if(chans.delete(id))frame(id,2,Buffer.alloc(0))};\
c.on('close',gone);c.on('error',gone)});\
srv.on('error',e=>{console.error('taste-ide channel: '+p+': '+e.message);process.exit(1)});\
srv.listen(p,()=>{fs.chmodSync(p,0o600)});\
return new Promise(r=>srv.on('listening',r))};\
Promise.all(specs.map(listen)).then(()=>{console.error('taste-ide channel ready');\
const r=path.join(dir,'task-report.js');if(fs.existsSync(r))require('child_process').spawn(\
process.execPath,[r,path.join(dir,'tasks.sock'),'--taste-announce'],{stdio:'ignore'})});\
let buf=Buffer.alloc(0);\
process.stdin.on('data',d=>{\
buf=Buffer.concat([buf,d]);\
for(;;){\
if(buf.length<9)break;\
const id=buf.readUInt32BE(0),kind=buf.readUInt8(4),len=buf.readUInt32BE(5);\
if(buf.length<9+len)break;\
const payload=buf.subarray(9,9+len);buf=buf.subarray(9+len);\
const c=chans.get(id);if(!c)continue;\
if(kind===1){if(!c.write(Buffer.from(payload))){process.stdin.pause();\
c.once('drain',()=>process.stdin.resume())}}\
else if(kind===2){chans.delete(id);c.end()}}});\
process.stdin.on('end',()=>process.exit(0));";

/// The hosting probe's question, as a node program: can something in this
/// container get a real answer out of the IDE through the channel?
///
/// Lives here rather than in the supervisor so the live test can run the
/// same bytes the probe runs. A probe tested by a paraphrase of itself
/// proves nothing about the probe.
///
/// Not "is the socket there" — the helper just bound it, so of course it
/// is. Each service is dialled and made to answer as itself: MCP gets a
/// JSON-RPC `ping` and must return a result carrying the id, the auth proxy
/// gets a credential-less request and must return its own 401. Both prove
/// the whole path — helper, framing, demux, the IDE's own server — and
/// neither costs a token or an upstream call.
///
/// `argv[1]` is the MCP endpoint; `argv[2]` is the auth endpoint, omitted
/// when the IDE is not serving one.
pub const REACH_PROBE: &str = "\
const net=require('net');const [mcp,auth]=process.argv.slice(1);\
const deadline=setTimeout(()=>{console.error('no answer within 15s');process.exit(1)},15000);\
const fail=m=>{console.error(m);process.exit(1)};\
const talk=(p,send,want)=>new Promise(res=>{\
const c=net.connect(p);let got='';\
c.on('connect',()=>c.write(send));\
c.on('data',d=>{got+=d.toString();if(got.includes(want)){c.destroy();res()}});\
c.on('error',e=>fail(p+': '+(e.code||e.message)));\
c.on('close',()=>{if(!got.includes(want))fail(p+': answered '+JSON.stringify(got.slice(0,200)))})});\
const jobs=[talk(mcp,JSON.stringify({jsonrpc:'2.0',id:'taste-probe',method:'ping'})+'\\n',\
'taste-probe')];\
if(auth)jobs.push(talk(auth,'GET /v1/models HTTP/1.1\\r\\nHost: probe\\r\\n\\r\\n','HTTP/1.1 401'));\
Promise.all(jobs).then(()=>{clearTimeout(deadline);console.log('reachable');process.exit(0)});";

/// The helper's argv, given the environment whose container it runs in.
///
/// Each service arrives as `<code>:<basename>`, so the helper never has to
/// know what a service means — it tags what it accepts and the IDE decides.
///
/// `node` is the program that runs it: the IDE's own node in the container
/// when the hosting probe found it there (`crate::agentnode`), which is on
/// no PATH, and the image's `node` otherwise. A bare `node` against an
/// image with none failed every channel with `crun: executable file
/// `node` not found` beside a node the probe had just run (2026-10-02).
///
/// Protected from the out-of-memory killer (`taste_core::oom`): every
/// connection the container makes to the IDE — the agent's MCP, its
/// credential, its tasks — runs through this one process.
pub fn helper_command(env: &EnvironmentId, node: &str) -> Vec<String> {
    taste_core::oom::protected(vec![
        node.into(),
        "-e".into(),
        HELPER.into(),
        environment::container_channel_dir(env)
            .display()
            .to_string(),
        format!("{}:mcp.sock", Service::Mcp.code()),
        format!("{}:auth.sock", Service::Auth.code()),
        format!("{}:tasks.sock", Service::Tasks.code()),
        written("task-report.js", "644", &task_reporter()),
        written("bin/task", "755", TASK_WRAPPER),
    ])
}

/// A file for the helper to write into its directory at start: `w:` and
/// its name, mode, and contents, base64'd so no character of it means
/// anything on a command line. `@NODE@` and `@DIR@` in the contents become
/// the helper's own node and directory.
fn written(name: &str, mode: &str, contents: &str) -> String {
    use base64::Engine as _;
    format!(
        "w:{name}:{mode}:{}",
        base64::engine::general_purpose::STANDARD.encode(contents)
    )
}

/// The `task` the user's terminals, the agent's shell, and `ide_exec` find
/// first on their `PATH` (`taste_core::environment::container_task_wrapper_dir`):
/// the reporter, on the node the channel's helper runs on.
const TASK_WRAPPER: &str = "#!/bin/sh\n\
# Written by taste-ide: runs of `task` in this environment, shown in the\n\
# IDE's Tasks section. The real Task runs as it would without this.\n\
exec \"@NODE@\" \"@DIR@/task-report.js\" \"@DIR@/tasks.sock\" \"$@\"\n";

/// The reporter the wrapper runs: it finds the real Task as the GUI's runs
/// do (`taste_core::tasks::locate_task`) — the image's `task`, then its
/// `go-task`, then the IDE's pinned one, never this wrapper — runs it with
/// the caller's input, its output passed through as it comes and copied to
/// the IDE, and tells the IDE the run began and how it ended. A run is a
/// task named or the default; `--list`, `--version`, and the like pass
/// straight through unreported. Nothing it says to the IDE decides how the
/// task runs: with the IDE gone, the task runs the same — and keeps its VM
/// up while it does, with a busy marker (`taste_core::busy`). The IDE's
/// stop is a `stop` line back, and the task is sent SIGTERM.
///
/// Each run is journaled in the container (`taste_core::tasks::JOURNAL_DIR`):
/// what it was, its output, and how it ended. A connection that drops — the
/// IDE closed, its channel restarted — is tried again every two seconds, and
/// the run comes back as `resume` with the end of its output, so a reopened
/// IDE finds it still running, and can stop it. With `--taste-announce` it
/// is the channel helper's, at its start: each task's last run that ended
/// while no IDE was listening, as `ended`.
fn task_reporter() -> String {
    TASK_REPORTER
        .replace("@JOURNAL@", taste_core::tasks::JOURNAL_DIR)
        .replace("@TASKDIR@", taste_core::tasks::IDE_TASK_DIR)
        .replace("@TASKVERSION@", taste_core::tasks::IDE_TASK_VERSION)
        .replace("@BUSYDIR@", taste_core::busy::CONTAINER_DIR)
        .replace("@BUSYTTL@", &taste_core::busy::TTL_SECS.to_string())
        .replace("@BUSYREFRESH@", &taste_core::busy::REFRESH_SECS.to_string())
}

const TASK_REPORTER: &str = r#"'use strict';
const net = require('net'), fs = require('fs'), path = require('path');
const { spawn } = require('child_process');
const { StringDecoder } = require('string_decoder');
const [sock, ...args] = process.argv.slice(2);
// The journal: each run kept where it runs, so an IDE that closes and
// comes back finds it — still running, or how it ended.
const JOURNAL = process.env.TASTE_TASK_JOURNAL || '@JOURNAL@';
// How much of a run's output a resume or an announcement carries.
const TAIL = 64 * 1024;
// Past this the journal's output starts again, the last part kept as out.1.
const ROTATE = 4 * 1024 * 1024;
const tailOf = (dir) => {
  let text = '';
  for (const f of ['out', 'out.1']) {
    if (text.length >= TAIL) break;
    try {
      const p = path.join(dir, f);
      const size = fs.statSync(p).size;
      const want = Math.min(size, TAIL - text.length);
      const b = Buffer.alloc(want);
      const fd = fs.openSync(p, 'r');
      fs.readSync(fd, b, 0, want, size - want);
      fs.closeSync(fd);
      text = b.toString('utf8') + text;
    } catch (e) {}
  }
  // Cut at a line: the first one is likely half of one.
  if (text.length >= TAIL) text = text.slice(text.indexOf('\n') + 1);
  return text;
};
const readJson = (p) => { try { return JSON.parse(fs.readFileSync(p, 'utf8')); } catch (e) { return null; } };
// `--taste-announce`: the channel's helper, at its start, telling a newly
// opened IDE how each task's last run ended while it was away.
if (args[0] === '--taste-announce') {
  const latest = new Map();
  let entries = [];
  try { entries = fs.readdirSync(JOURNAL); } catch (e) {}
  // A run with no exit whose wrapper is gone was cut off — its container
  // stopped under it — and is told as that; one whose wrapper is alive is
  // still going, and says so itself when it reconnects.
  const alive = (mark) => {
    try {
      return fs.readFileSync('/proc/' + mark.split('-')[0] + '/cmdline', 'latin1').includes('task-report');
    } catch (e) { return false; }
  };
  for (const e of entries) {
    const dir = path.join(JOURNAL, e);
    const meta = readJson(path.join(dir, 'meta.json'));
    let exit = readJson(path.join(dir, 'exit'));
    if (!meta || typeof meta.name !== 'string') continue;
    if (!exit) {
      if (alive(e)) continue;
      exit = { code: null, cut: true };
    }
    const had = latest.get(meta.name);
    if (!had || had.meta.started < meta.started) latest.set(meta.name, { dir, meta, exit });
  }
  const runs = [...latest.values()];
  const one = () => {
    const run = runs.shift();
    if (!run) return;
    const c = net.connect(sock);
    c.on('error', () => {});
    c.on('close', one);
    c.end(JSON.stringify({ ev: 'ended', name: run.meta.name, args: run.meta.args,
      origin: run.meta.origin, started: run.meta.started, code: run.exit.code,
      cut: !!run.exit.cut, text: tailOf(run.dir) }) + '\n');
  };
  one();
  return;
}
const own = path.resolve(path.dirname(sock), 'bin');
const runs = (p) => { try { fs.accessSync(p, fs.constants.X_OK); return fs.statSync(p).isFile(); } catch (e) { return false; } };
const find = (name) => {
  for (const d of (process.env.PATH || '').split(':')) {
    if (!d || path.resolve(d) === own) continue;
    const p = path.join(d, name);
    if (runs(p)) return p;
  }
  return null;
};
const ide = () => {
  try {
    for (const e of fs.readdirSync('@TASKDIR@')) {
      if (e.startsWith('task-v@TASKVERSION@-linux-') && runs(path.join('@TASKDIR@', e, 'task'))) {
        return path.join('@TASKDIR@', e, 'task');
      }
    }
  } catch (e) {}
  return null;
};
const real = find('task') || find('go-task') || ide();
if (!real) {
  process.stderr.write('task: Task is not installed in this environment\n');
  process.exit(127);
}
const meta = new Set(['--list', '-l', '--list-all', '-a', '--version', '--help', '-h', '--init', '-i',
  '--summary', '--completion', '--status', '--dry', '-n', '--json', '--experiments']);
let name = 'default';
for (const a of args) {
  if (a === '--') break;
  if (meta.has(a)) { name = null; break; }
  if (!a.startsWith('-')) { name = a; break; }
}
if (name === null) {
  const plain = spawn(real, args, { stdio: 'inherit' });
  plain.on('error', (e) => { process.stderr.write('task: ' + e.message + '\n'); process.exit(127); });
  plain.on('close', (code, signal) => process.exit(code == null ? 1 : code));
  return;
}
let conn = null, child = null, ended = false;
// The run's mark, which everything the task starts inherits: the board's
// Stop is Ctrl+C to every process carrying it and SIGKILL to what is left
// five seconds on, because a signal to the task alone left what it started
// running and holding its locks. Its own name, so a mark the run was
// started under (`TASTE_RUN`, the IDE's exec) still reaches it too.
const mark = process.pid + '-' + Date.now();
const signalMarked = (sig) => {
  let names = [];
  try { names = fs.readdirSync('/proc'); } catch (e) {}
  for (const d of names) {
    if (!/^[0-9]+$/.test(d) || Number(d) === process.pid) continue;
    try {
      const vars = fs.readFileSync('/proc/' + d + '/environ', 'latin1').split('\0');
      if (vars.includes('TASTE_TASK_RUN=' + mark)) process.kill(Number(d), sig);
    } catch (e) {}
  }
};
// Who asked: the IDE's own board or an agent's task_run say so, and a
// terminal or a shell is told apart by its input.
const interactive = !!process.stdin.isTTY;
const origin = process.env.TASTE_TASK_ORIGIN || (interactive ? 'terminal' : 'shell');
const started = Date.now();
const dir = path.join(JOURNAL, mark);
let journal = null, written = 0;
try {
  fs.mkdirSync(dir, { recursive: true });
  // One run kept per task: its earlier ones that have ended go.
  for (const e of fs.readdirSync(JOURNAL)) {
    if (e === mark) continue;
    const d = path.join(JOURNAL, e);
    const m = readJson(path.join(d, 'meta.json'));
    if (m && m.name === name && fs.existsSync(path.join(d, 'exit'))) {
      try { fs.rmSync(d, { recursive: true, force: true }); } catch (e) {}
    }
  }
  fs.writeFileSync(path.join(dir, 'meta.json'), JSON.stringify({ name, args, origin, started }));
  journal = fs.openSync(path.join(dir, 'out'), 'a');
} catch (e) { journal = null; }
const keep = (d) => {
  if (journal === null) return;
  try {
    fs.writeSync(journal, d);
    written += d.length;
    if (written > ROTATE) {
      fs.closeSync(journal);
      fs.renameSync(path.join(dir, 'out'), path.join(dir, 'out.1'));
      journal = fs.openSync(path.join(dir, 'out'), 'a');
      written = 0;
    }
  } catch (e) {}
};
// The run keeps its VM up once the IDE has gone, for as long as it runs
// (`taste_core::busy`): a marker of `<until> <reason>`, until on the boot
// clock, refreshed while it runs and removed when it ends, so a run cut
// off holds nothing up past its until.
const BUSY = process.env.TASTE_TASK_BUSY || '@BUSYDIR@', busyFile = path.join(BUSY, 'task-' + mark);
const busy = () => {
  try {
    if (!fs.existsSync(BUSY)) {
      fs.mkdirSync(BUSY, { recursive: true });
      // Anyone's to mark in, as /tmp is.
      fs.chmodSync(BUSY, 0o1777);
    }
    const until = Math.floor(require('os').uptime()) + @BUSYTTL@;
    fs.writeFileSync(busyFile, until + ' task ' + name + ' (' + origin + ')\n');
  } catch (e) {}
};
busy();
const busyTimer = setInterval(busy, @BUSYREFRESH@ * 1000);
busyTimer.unref();
const unbusy = () => { clearInterval(busyTimer); try { fs.unlinkSync(busyFile); } catch (e) {} };
const send = (o) => { if (conn) { try { conn.write(JSON.stringify(o) + '\n'); } catch (e) {} } };
// The IDE's end of the run, kept or found again: a connection dropped —
// the IDE closed, its channel restarted — is tried again every two
// seconds, and the run says it is still going, with the end of what it
// has printed, when one answers.
const connect = (hello) => {
  let c;
  try { c = net.connect(sock); } catch (e) { c = null; }
  if (!c) return;
  conn = c;
  send(hello);
  c.on('error', () => {});
  c.on('close', () => {
    if (conn === c) conn = null;
    if (!ended) setTimeout(() => connect({ ev: 'resume', name, args, origin, started,
      text: tailOf(dir) }), 2000).unref();
  });
  c.on('data', (d) => {
    if (!child || stopping || !d.toString().includes('stop')) return;
    stopping = true;
    signalMarked('SIGINT');
    setTimeout(() => signalMarked('SIGKILL'), 5000).unref();
  });
};
let stopping = false;
connect({ ev: 'start', name, args, origin });
const env = Object.assign({}, process.env, { TASTE_TASK_RUN: mark });
// Colour when there is a terminal to show it, and when the IDE is the one
// showing the output: its task tab draws it.
if (process.stdout.isTTY || origin === 'board' || origin === 'agent') {
  env.FORCE_COLOR = env.FORCE_COLOR || '1';
  env.CLICOLOR_FORCE = env.CLICOLOR_FORCE || '1';
}
child = spawn(real, args, { stdio: ['inherit', 'pipe', 'pipe'], env });
for (const [from, to] of [[child.stdout, process.stdout], [child.stderr, process.stderr]]) {
  const text = new StringDecoder('utf8');
  from.on('data', (d) => { to.write(d); keep(d); send({ ev: 'out', text: text.write(d) }); });
}
// A terminal's Ctrl+C reaches the task itself; a signal sent to this
// process alone is passed on.
process.on('SIGINT', () => { if (!interactive) child.kill('SIGINT'); });
for (const sig of ['SIGTERM', 'SIGHUP']) process.on(sig, () => child.kill(sig));
const finish = (code) => {
  ended = true;
  unbusy();
  try { fs.writeFileSync(path.join(dir, 'exit'), JSON.stringify({ code, ended: Date.now() })); } catch (e) {}
  send({ ev: 'exit', code });
};
child.on('error', (e) => {
  process.stderr.write('task: ' + e.message + '\n');
  finish(127);
  process.exit(127);
});
child.on('close', (code, signal) => {
  finish(code == null ? null : code);
  const done = () => process.exit(code == null ? 128 + (require('os').constants.signals[signal] || 1) : code);
  if (conn) conn.end(done); else done();
});
"#;

// --- the host side --------------------------------------------------------

/// Where one environment's channel endpoints are, inside its container.
///
/// What a relocated spawn needs: the agent's stdio bridge dials the first,
/// its auth forwarder the second.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelPaths {
    pub mcp: PathBuf,
    pub auth: PathBuf,
    /// The directory the helper wrote the IDE's `task` wrapper into, for
    /// the front of a relocated agent's `PATH`.
    pub task_wrapper: PathBuf,
}

/// A live environment channel. Dropping it kills the helper, which drops
/// every connection riding it.
pub struct EnvChannel {
    env: EnvironmentId,
    paths: ChannelPaths,
    alive: Arc<AtomicBool>,
    _child: ChildGuard,
    _pump: AbortOnDrop,
}

struct ChildGuard(Mutex<tokio::process::Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Ok(mut child) = self.0.lock() {
            let _ = child.start_kill();
        }
    }
}

struct AbortOnDrop(Vec<tokio::task::JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
}

impl EnvChannel {
    /// Which environment this channel speaks for. The far end never says;
    /// this is what the IDE knows because of which container it exec'd into.
    pub fn environment(&self) -> &EnvironmentId {
        &self.env
    }

    /// The in-container endpoints a relocated spawn points at.
    pub fn paths(&self) -> &ChannelPaths {
        &self.paths
    }

    /// Whether the helper is still running. A channel whose helper died —
    /// the container stopped, or something killed it — answers `false`, and
    /// the supervisor starts a fresh one rather than handing out a dead
    /// address.
    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// Exec the helper into `container` and start pumping.
    ///
    /// Returns once the helper has bound every socket, so a caller that
    /// hands these paths to an agent knows the agent will find them. A
    /// helper that cannot bind fails here with what it said, rather than
    /// leaving an agent to discover it has no tools.
    /// The substrate is threaded in rather than a `sandboxed` flag because
    /// the channel is the transport everything else rides, and it must
    /// reach the container **wherever that container is**. It is
    /// transport-agnostic by construction — the bytes are the helper's own
    /// stdio — so a machine or a remote host costs it nothing but the
    /// connection flag, which is the property `crates/taste-devcontainer/
    /// tests/substrate.rs` asserts against a real non-local connection.
    ///
    /// As `user`, the user the container's commands run as
    /// (`Supervisor::container_user`): the sockets and the directory are
    /// its alone (0600, 0700), so the agent that dials them must be the
    /// same user.
    pub async fn start(
        env: EnvironmentId,
        container: &str,
        user: Option<&str>,
        node: &str,
        substrate: &crate::substrate::Substrate,
        services: Arc<dyn ChannelServices>,
    ) -> Result<Arc<Self>> {
        let mut args: Vec<String> = vec!["exec".into(), "-i".into()];
        if let Some(user) = user {
            args.extend(["--user".into(), user.to_string()]);
        }
        args.push(container.to_string());
        args.extend(helper_command(&env, node));
        let mut child = crate::reconcile::podman(substrate, &args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("exec'ing the environment channel helper")?;

        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");

        // Readiness rides stderr because stdout is frames and nothing else.
        let mut lines = BufReader::new(stderr).lines();
        let mut said = Vec::new();
        let ready = tokio::time::timeout(READY_TIMEOUT, async {
            while let Ok(Some(line)) = lines.next_line().await {
                if line.contains("channel ready") {
                    return true;
                }
                said.push(line);
            }
            false
        })
        .await;
        if !matches!(ready, Ok(true)) {
            let _ = child.start_kill();
            let said = if said.is_empty() {
                "it said nothing".to_string()
            } else {
                said.join("; ")
            };
            bail!("the environment channel helper never bound its sockets ({said})");
        }

        let alive = Arc::new(AtomicBool::new(true));
        // Whatever it says from here on is a diagnostic; keep draining so a
        // chatty helper cannot fill a pipe and wedge itself.
        let noisy = tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::warn!("environment channel helper: {line}");
            }
        });

        let (writes_tx, writes_rx) = mpsc::channel::<Vec<u8>>(64);
        let writer = tokio::spawn(write_loop(stdin, writes_rx));
        let pump = tokio::spawn(read_loop(
            stdout,
            env.clone(),
            services,
            writes_tx,
            alive.clone(),
        ));

        Ok(Arc::new(Self {
            paths: ChannelPaths {
                mcp: environment::container_mcp_socket(&env),
                auth: environment::container_auth_socket(&env),
                task_wrapper: environment::container_task_wrapper_dir(&env),
            },
            env,
            alive,
            _child: ChildGuard(Mutex::new(child)),
            _pump: AbortOnDrop(vec![pump, writer, noisy]),
        }))
    }
}

/// Everything the IDE wants to send the helper, serialized through one
/// task: concurrent channels must never interleave halves of a frame.
async fn write_loop(mut stdin: tokio::process::ChildStdin, mut rx: mpsc::Receiver<Vec<u8>>) {
    while let Some(bytes) = rx.recv().await {
        if stdin.write_all(&bytes).await.is_err() {
            break;
        }
    }
}

/// Read frames off the helper's stdout, opening, feeding and closing
/// connections as they arrive.
async fn read_loop(
    mut stdout: impl tokio::io::AsyncRead + Unpin,
    env: EnvironmentId,
    services: Arc<dyn ChannelServices>,
    writes: mpsc::Sender<Vec<u8>>,
    alive: Arc<AtomicBool>,
) {
    use std::collections::HashMap;

    // The IDE's half of each live connection: what we write client-bound
    // bytes into.
    let mut open: HashMap<u32, tokio::io::WriteHalf<ChannelStream>> = HashMap::new();
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 32 * 1024];

    loop {
        let read = match stdout.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..read]);
        loop {
            let decoded = match Frame::decode(&buf) {
                Ok(Some(decoded)) => decoded,
                Ok(None) => break,
                Err(e) => {
                    tracing::error!("environment channel {env}: {e}");
                    alive.store(false, Ordering::SeqCst);
                    return;
                }
            };
            let (frame, used) = decoded;
            buf.drain(..used);
            match frame {
                Frame::Open { channel, service } => {
                    if !services.serves(service) {
                        let _ = writes.send(Frame::Close { channel }.encode()).await;
                        continue;
                    }
                    let (ours, theirs) = tokio::io::duplex(CHANNEL_BUFFER);
                    let (read_half, write_half) = tokio::io::split(ours);
                    open.insert(channel, write_half);
                    // The environment is attached HERE — from which channel
                    // this is, never from anything the client said.
                    services.accept(&env, service, theirs);
                    tokio::spawn(client_bound(channel, read_half, writes.clone()));
                }
                Frame::Data { channel, bytes } => {
                    if let Some(write_half) = open.get_mut(&channel) {
                        if write_half.write_all(&bytes).await.is_err() {
                            open.remove(&channel);
                            let _ = writes.send(Frame::Close { channel }.encode()).await;
                        }
                    }
                }
                Frame::Close { channel } => {
                    if let Some(mut write_half) = open.remove(&channel) {
                        hang_up(&mut write_half).await;
                    }
                }
            }
        }
    }
    alive.store(false, Ordering::SeqCst);
    // The helper is gone — its container stopped, or it was killed — and
    // every connection through it with it: each is hung up, so whatever
    // the IDE serves on it ends, rather than waiting on a peer that is not
    // there (a task run reported through it stood "running" after a
    // rebuild had taken its container, 2026-10-24).
    for (_, mut write_half) in open.drain() {
        hang_up(&mut write_half).await;
    }
}

/// End the container's half of a connection, so the IDE's server reading
/// it sees the end: dropping the half alone ends nothing while the other
/// half — `client_bound`'s, still reading what the server says — lives.
async fn hang_up(write_half: &mut tokio::io::WriteHalf<ChannelStream>) {
    let _ = write_half.shutdown().await;
}

/// One live connection's IDE→container direction: whatever the IDE's server
/// writes becomes data frames, and its hang-up becomes a close.
async fn client_bound(
    channel: u32,
    mut read_half: tokio::io::ReadHalf<ChannelStream>,
    writes: mpsc::Sender<Vec<u8>>,
) {
    let mut chunk = vec![0u8; 32 * 1024];
    loop {
        match read_half.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let frame = Frame::Data {
                    channel,
                    bytes: chunk[..n].to_vec(),
                };
                if writes.send(frame.encode()).await.is_err() {
                    return;
                }
            }
        }
    }
    let _ = writes.send(Frame::Close { channel }.encode()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A connection the container closes, and every connection when the
    /// helper goes, reaches the IDE's server as the end of its stream:
    /// dropped without a hang-up, a reported task run waited on its peer
    /// for ever and stood "running" after its container was gone.
    #[test]
    fn a_connection_ends_when_its_container_end_does() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        struct Keep(Mutex<Vec<ChannelStream>>);
        impl ChannelServices for Keep {
            fn serves(&self, _: Service) -> bool {
                true
            }
            fn accept(&self, _: &EnvironmentId, _: Service, stream: ChannelStream) {
                self.0.lock().unwrap().push(stream);
            }
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let kept = Arc::new(Keep(Mutex::new(Vec::new())));
            let (mut helper, ide) = tokio::io::duplex(64 * 1024);
            let (writes, _frames) = mpsc::channel::<Vec<u8>>(64);
            let looping = tokio::spawn(read_loop(
                ide,
                EnvironmentId::primary(),
                kept.clone(),
                writes,
                Arc::new(AtomicBool::new(true)),
            ));
            for channel in [1, 2] {
                helper
                    .write_all(
                        &Frame::Open {
                            channel,
                            service: Service::Tasks,
                        }
                        .encode(),
                    )
                    .await
                    .unwrap();
            }
            helper
                .write_all(&Frame::Close { channel: 1 }.encode())
                .await
                .unwrap();
            let ends = |stream: ChannelStream| async move {
                let mut stream = stream;
                let mut byte = [0u8; 1];
                tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut byte))
                    .await
                    .map(|read| matches!(read, Ok(0)))
                    .unwrap_or(false)
            };
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let first = kept.0.lock().unwrap().remove(0);
            assert!(ends(first).await, "closed in the container: ended here");
            // The helper gone: the one still open ends too.
            drop(helper);
            looping.await.unwrap();
            let second = kept.0.lock().unwrap().remove(0);
            assert!(ends(second).await, "the helper gone: ended here");
        });
    }

    /// A run outlives the IDE it was reported to: its connection dropped —
    /// the IDE closed — it goes on, journaled; a listener at the same socket
    /// again — the IDE reopened — hears it come back as `resume` with what
    /// it printed meanwhile, and its exit; and the helper's announcement at
    /// a later start tells how it ended. With node where the tests run.
    #[test]
    fn a_run_comes_back_after_the_ide_was_gone() {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            println!("no node here — skipped");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("journal");
        let busy = dir.path().join("busy");
        let sock = dir.path().join("tasks.sock");
        let reporter = dir.path().join("task-report.js");
        std::fs::write(&reporter, task_reporter()).unwrap();
        let fake = dir.path().join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(
            fake.join("task"),
            "#!/bin/sh\necho one\nsleep 3\necho two\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(
            fake.join("task"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let wrapper = |args: &[&str]| {
            let mut command = std::process::Command::new("node");
            command
                .arg(&reporter)
                .arg(&sock)
                .args(args)
                .env("TASTE_TASK_JOURNAL", &journal)
                .env("TASTE_TASK_BUSY", &busy)
                .env("TASTE_TASK_ORIGIN", "board")
                .env("PATH", format!("{}:/usr/bin:/bin", fake.display()))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            command
        };
        let markers = || -> Vec<String> {
            std::fs::read_dir(&busy)
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| std::fs::read_to_string(entry.path()).unwrap_or_default())
                .collect()
        };
        let read_event = |reader: &mut std::io::BufReader<std::os::unix::net::UnixStream>| {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            serde_json::from_str::<serde_json::Value>(&line).unwrap_or(serde_json::Value::Null)
        };
        let accept = |listener: &UnixListener| {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            std::io::BufReader::new(stream)
        };

        // The IDE there when it starts.
        let first = UnixListener::bind(&sock).unwrap();
        let mut run = wrapper(&["dev"]).spawn().unwrap();
        let mut conn = accept(&first);
        let start = read_event(&mut conn);
        assert_eq!(start["ev"], "start");
        assert_eq!(start["origin"], "board");
        // While it runs, it keeps its VM up (`taste_core::busy`): one
        // marker, fresh past the boot clock's now.
        let marked = markers();
        assert_eq!(marked.len(), 1, "{marked:?}");
        let (until, reason) = marked[0].trim_end().split_once(' ').unwrap();
        let uptime: f64 = std::fs::read_to_string("/proc/uptime")
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(until.parse::<f64>().unwrap() > uptime, "{marked:?}");
        assert_eq!(reason, "task dev (board)");
        // ...and gone, while the task is still printing.
        drop(conn);
        drop(first);
        std::fs::remove_file(&sock).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(500));

        // Back: the run says it is still going, with what it printed.
        let second = UnixListener::bind(&sock).unwrap();
        let mut conn = accept(&second);
        let resume = read_event(&mut conn);
        assert_eq!(resume["ev"], "resume", "{resume}");
        assert_eq!(resume["name"], "dev");
        assert!(resume["text"].as_str().unwrap().contains("one"), "{resume}");
        let mut exit = read_event(&mut conn);
        while exit["ev"] == "out" {
            exit = read_event(&mut conn);
        }
        assert_eq!(exit["ev"], "exit", "{exit}");
        assert_eq!(exit["code"], 0);
        assert!(run.wait().unwrap().success());
        assert!(markers().is_empty(), "an ended run holds nothing up");
        drop(conn);

        // A later start of the channel: how its last run ended.
        let mut announce = wrapper(&["--taste-announce"]).spawn().unwrap();
        let mut conn = accept(&second);
        let ended = read_event(&mut conn);
        assert_eq!(ended["ev"], "ended", "{ended}");
        assert_eq!(ended["name"], "dev");
        assert_eq!(ended["code"], 0);
        let text = ended["text"].as_str().unwrap();
        assert!(text.contains("one") && text.contains("two"), "{text}");
        let _ = conn.get_mut().write_all(b"");
        drop(conn);
        assert!(announce.wait().unwrap().success());

        // A run whose container stopped under it: a journal with no end,
        // its wrapper gone. Told as cut off.
        let cut = journal.join("999999-1");
        std::fs::create_dir_all(&cut).unwrap();
        std::fs::write(
            cut.join("meta.json"),
            r#"{"name":"serve","args":["serve"],"origin":"terminal","started":1}"#,
        )
        .unwrap();
        std::fs::write(cut.join("out"), "listening\n").unwrap();
        let mut announce = wrapper(&["--taste-announce"]).spawn().unwrap();
        let mut told = Vec::new();
        for _ in 0..2 {
            let mut conn = accept(&second);
            told.push(read_event(&mut conn));
        }
        assert!(announce.wait().unwrap().success());
        let serve = told.iter().find(|t| t["name"] == "serve").unwrap();
        assert_eq!(serve["cut"], true, "{serve}");
        assert_eq!(serve["text"], "listening\n");
    }

    /// The whole in-container path of a reported run, with node where the
    /// tests run (skipped where it is not): the helper, as the IDE starts it,
    /// writes the `task` wrapper; the wrapper runs a stand-in Task with the
    /// caller's arguments and passes its output through; and the run comes
    /// out of the helper's stdout as frames on the `Tasks` service — start,
    /// output, exit — for the IDE's demux to hand the task board.
    #[test]
    fn a_task_run_is_reported_through_the_helper() {
        use std::io::{BufRead, Read};
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            println!("no node here — skipped");
            return;
        }
        let env = EnvironmentId::parse(format!("wrap{}", std::process::id())).unwrap();
        let dir = environment::container_channel_dir(&env);
        let _ = std::fs::remove_dir_all(&dir);
        let argv = helper_command(&env, "node");
        let mut helper = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = std::io::BufReader::new(helper.stderr.take().unwrap());
        let mut line = String::new();
        while said.read_line(&mut line).unwrap() > 0 && !line.contains("channel ready") {
            line.clear();
        }
        // A stand-in Task, on the PATH after the wrapper.
        let fake = tempfile::tempdir().unwrap();
        std::fs::write(
            fake.path().join("task"),
            "#!/bin/sh\necho \"ran $*\"\necho oops >&2\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(
            fake.path().join("task"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let wrapper = environment::container_task_wrapper_dir(&env);
        let run = std::process::Command::new(wrapper.join("task"))
            .args(["gmail:add", "--", "personal", "a b"])
            .env(
                "PATH",
                format!(
                    "{}:{}:/usr/bin:/bin",
                    wrapper.display(),
                    fake.path().display()
                ),
            )
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            run.status.code(),
            Some(3),
            "the task's own exit status; the wrapper said {:?}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            "ran gmail:add -- personal a b\n"
        );
        assert_eq!(String::from_utf8_lossy(&run.stderr), "oops\n");

        // What the helper sent the IDE: an open on Tasks, then the report.
        drop(helper.stdin.take());
        let mut frames = Vec::new();
        helper
            .stdout
            .take()
            .unwrap()
            .read_to_end(&mut frames)
            .unwrap();
        let _ = helper.wait();
        let mut at = 0;
        let mut service = None;
        let mut report = String::new();
        while let Some((frame, used)) = Frame::decode(&frames[at..]).unwrap() {
            at += used;
            match frame {
                Frame::Open { service: s, .. } => service = Some(s),
                Frame::Data { bytes, .. } => report.push_str(&String::from_utf8_lossy(&bytes)),
                Frame::Close { .. } => {}
            }
        }
        assert_eq!(service, Some(Service::Tasks));
        let events: Vec<serde_json::Value> = report
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(events[0]["ev"], "start");
        assert_eq!(events[0]["name"], "gmail:add");
        assert_eq!(events[0]["args"][3], "a b");
        assert!(events.iter().any(|e| e["ev"] == "out"));
        assert_eq!(events.last().unwrap()["ev"], "exit");
        assert_eq!(events.last().unwrap()["code"], 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_frame_survives_its_own_encoding() {
        let frames = [
            Frame::Open {
                channel: 1,
                service: Service::Mcp,
            },
            Frame::Open {
                channel: 4_000_000_000,
                service: Service::Auth,
            },
            Frame::Data {
                channel: 7,
                bytes: b"{\"jsonrpc\":\"2.0\"}\n".to_vec(),
            },
            Frame::Data {
                channel: 7,
                bytes: Vec::new(),
            },
            Frame::Close { channel: 9 },
        ];
        for frame in frames {
            let encoded = frame.encode();
            let (decoded, used) = Frame::decode(&encoded).unwrap().unwrap();
            assert_eq!(decoded, frame);
            assert_eq!(used, encoded.len(), "{frame:?} left bytes behind");
        }
    }

    /// The stream is a stream: frames arrive split and glued, and the
    /// decoder has to want more rather than guess.
    #[test]
    fn a_partial_frame_is_not_a_frame() {
        let frame = Frame::Data {
            channel: 3,
            bytes: b"hello".to_vec(),
        };
        let encoded = frame.encode();
        for cut in 0..encoded.len() {
            assert_eq!(
                Frame::decode(&encoded[..cut]).unwrap(),
                None,
                "decoded a frame from {cut} of {} bytes",
                encoded.len()
            );
        }
        // ...and two glued together come back one at a time.
        let mut both = encoded.clone();
        both.extend_from_slice(&Frame::Close { channel: 3 }.encode());
        let (first, used) = Frame::decode(&both).unwrap().unwrap();
        assert_eq!(first, frame);
        let (second, _) = Frame::decode(&both[used..]).unwrap().unwrap();
        assert_eq!(second, Frame::Close { channel: 3 });
    }

    /// A corrupt or hostile length must not become an allocation, and an
    /// unknown service must not become a connection.
    #[test]
    fn nonsense_is_refused_rather_than_allocated() {
        let mut huge = vec![0u8; HEADER_LEN];
        huge[4] = 1;
        huge[5..9].copy_from_slice(&(MAX_FRAME as u32 + 1).to_be_bytes());
        assert!(Frame::decode(&huge).is_err());

        let mut unknown = vec![0u8; HEADER_LEN + 1];
        unknown[4] = 0; // open
        unknown[8] = 1; // len 1
        unknown[9] = 99; // no such service
        assert!(Frame::decode(&unknown).is_err());

        let mut kind = vec![0u8; HEADER_LEN];
        kind[4] = 77;
        assert!(Frame::decode(&kind).is_err());
    }

    /// The service codes are the wire. Changing one silently re-points a
    /// container's connections at the other service.
    #[test]
    fn the_service_codes_are_fixed() {
        assert_eq!(Service::Mcp.code(), 1);
        assert_eq!(Service::Auth.code(), 2);
        assert_eq!(Service::from_code(1), Some(Service::Mcp));
        assert_eq!(Service::from_code(2), Some(Service::Auth));
        assert_eq!(Service::Tasks.code(), 3);
        assert_eq!(Service::from_code(3), Some(Service::Tasks));
        assert_eq!(Service::from_code(0), None);
        assert_eq!(Service::from_code(4), None);
    }

    /// The helper's argv is the whole of what the container is told: where
    /// to bind, and which code goes with which name. The IDE side decodes
    /// the code, so the two must agree here or connections land on the
    /// wrong server.
    #[test]
    fn the_helper_is_told_where_to_bind_and_what_to_call_it() {
        let env = EnvironmentId::parse("review").unwrap();
        let argv = helper_command(&env, "node");
        // Out of the out-of-memory killer's way first.
        let skip = taste_core::oom::PROTECTED_PREFIX;
        assert_eq!(argv[..skip], taste_core::oom::protected([])[..]);
        let argv = &argv[skip..];
        assert_eq!(argv[0], "node");
        // The IDE's own node, where the probe found it, by its path.
        let ours = helper_command(&env, "/opt/taste-agent/node/bin/node");
        assert_eq!(ours[skip], "/opt/taste-agent/node/bin/node");
        assert_eq!(argv[1], "-e");
        let dir = environment::container_channel_dir(&env);
        assert_eq!(argv[3], dir.display().to_string());
        assert_eq!(argv[4], format!("{}:mcp.sock", Service::Mcp.code()));
        assert_eq!(argv[5], format!("{}:auth.sock", Service::Auth.code()));
        assert_eq!(argv[6], format!("{}:tasks.sock", Service::Tasks.code()));
        // And the wrapper, written into the directory the PATHs put first.
        assert!(argv.iter().any(|a| a.starts_with("w:bin/task:755:")));
        assert_eq!(
            environment::container_task_wrapper_dir(&env),
            dir.join("bin")
        );
        assert_eq!(
            environment::container_mcp_socket(&env),
            dir.join("mcp.sock"),
            "the helper binds what a relocated agent is told to dial"
        );
        assert_eq!(
            environment::container_auth_socket(&env),
            dir.join("auth.sock")
        );
    }

    /// Properties of the helper that are load-bearing and easy to lose in
    /// an edit: it must frame with the same header the Rust side decodes,
    /// respect backpressure both ways, and say when it cannot bind.
    #[test]
    fn the_helper_frames_and_breathes() {
        let js = HELPER;
        // Same 9-byte header, same field order.
        assert!(js.contains("Buffer.alloc(9)"), "{js}");
        assert!(js.contains("h.writeUInt32BE(id,0)"), "{js}");
        assert!(js.contains("h.writeUInt8(kind,4)"), "{js}");
        assert!(js.contains("h.writeUInt32BE(payload.length,5)"), "{js}");
        // Backpressure in both directions: a stalled reader must pause a
        // socket, not drop bytes or grow forever.
        assert!(js.contains("c.pause()") && js.contains("resume()"), "{js}");
        assert!(js.contains("process.stdin.pause()"), "{js}");
        // Never write a payload bigger than the Rust side will decode.
        assert!(js.contains("65536"), "{js}");
        // A helper that cannot bind SAYS so and dies, rather than hanging.
        assert!(
            js.contains("console.error") && js.contains("process.exit(1)"),
            "{js}"
        );
        assert!(js.contains("channel ready"), "{js}");
        // Its own sockets, its own directory, its own permissions.
        assert!(js.contains("mode:0o700"), "{js}");
        assert!(js.contains("chmodSync(p,0o600)"), "{js}");
        assert!(!js.contains("socat"), "{js}");
    }
}
