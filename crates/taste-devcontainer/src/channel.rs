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
//! agent host per environment; the host binds
//! [`taste_core::environment::container_mcp_socket`] and
//! [`taste_core::environment::container_auth_socket`] **inside** the
//! container, and everything in there — the agent's MCP stdio bridge, its
//! auth forwarder — dials a socket bound by its own peer. Container to
//! container. Nothing crosses the SELinux boundary as a socket at all.
//!
//! # Why a host, and an attach
//!
//! Until 2026-12-02 the endpoint was a helper the IDE `podman exec -i`'d,
//! whose stdio was the channel: it died with the IDE, and every connection
//! with it. The agent is to keep working through an IDE restart
//! (docs/spikes/agent-continuity.md), so the sockets now belong to a host
//! started with `podman exec -d` ([`HOST`]), which lives under the
//! container's conmon until the container stops, and the IDE **attaches**
//! to it: a `podman exec -i` of a small bridge ([`BRIDGE`]) that dials the
//! host's attach socket from inside — the same container-to-container
//! direction — and pipes its stdio there. The frames are what they were;
//! only the far end of the pipe changed. One host per environment, found
//! running by a second start, and replaced only when it speaks another
//! protocol and nothing uses it ([`meet`]).
//!
//! # Why the bytes ride `podman exec` stdio
//!
//! The host has to hand what it accepts back to the IDE somehow, and the
//! bridge's stdio is an IDE-owned pipe: `podman exec -i` is how the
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
///
/// Codes 4 and 5 are reserved for the agent's ACP stream and the host's
/// control stream (docs/spikes/agent-continuity.md, phase 2), and are
/// refused as unknown until then.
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
/// mux reading the pipe, which stops the host reading the socket, all the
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

/// Ceiling on one frame's payload. The host never writes more (it caps
/// its own reads), so anything larger is a corrupt or hostile stream and
/// the channel dies rather than allocating.
const MAX_FRAME: usize = 64 * 1024;

/// How long the host gets to come up and say hello through a bridge.
const READY_TIMEOUT: Duration = Duration::from_secs(20);

// --- framing ---------------------------------------------------------------

/// A frame header: `u32be channel | u8 kind | u32be len`.
pub const HEADER_LEN: usize = 9;

/// Frame kinds. `Open` only ever travels container→IDE: the container's
/// clients are the ones that connect, and the IDE never opens a channel of
/// its own. (Agent-created terminals are `podman exec`s in their own right
/// and want nothing from this pipe.) `Hello` travels both ways, on channel
/// 0, which no connection is given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// A client in the container connected to `service`; `channel` is its
    /// id from here on.
    Open { channel: u32, service: Service },
    /// Payload for a live channel.
    Data { channel: u32, bytes: Vec<u8> },
    /// One end hung up. Sent by both sides.
    Close { channel: u32 },
    /// The agent host and an attaching IDE introducing themselves: a JSON
    /// [`HostHello`] from the host as an attachment opens, and a JSON
    /// [`AttachHello`] back. Channel 0.
    Hello { body: Vec<u8> },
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
            Frame::Hello { body } => (0, 3, body),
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
            3 => Frame::Hello {
                body: payload.to_vec(),
            },
            other => bail!("unknown channel frame kind {other}"),
        };
        Ok(Some((frame, HEADER_LEN + len)))
    }
}

/// Service codes as bytes, so an `Open` frame's one-byte payload can be
/// borrowed rather than allocated. Indexed by the code itself.
const SERVICE_CODES: [u8; 4] = [0, 1, 2, 3];

/// What the agent host says as an attachment opens.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HostHello {
    /// Its [`HOST_PROTOCOL`].
    pub v: u32,
    /// Its process id, in the container's namespace: the same across
    /// attachments while the host lives.
    pub pid: u32,
    /// Connections open through it, on any attachment, and held waiting
    /// for one: whether anything is using it.
    pub open: u32,
    /// Its answer to a retire it would not carry out, since something was
    /// using it.
    #[serde(default)]
    pub refused: bool,
    /// Its answer to an attach: new connections go to this attachment
    /// from here on.
    #[serde(default)]
    pub attached: bool,
}

/// What an IDE says back: attached from now on, or asking the host to go.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AttachHello {
    /// The IDE's [`HOST_PROTOCOL`].
    pub v: u32,
    /// Exit if nothing is using you, rather than attach.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retire: bool,
}

impl AttachHello {
    fn frame(retire: bool) -> Frame {
        Frame::Hello {
            body: serde_json::to_vec(&AttachHello {
                v: HOST_PROTOCOL,
                retire,
            })
            .expect("a hello serializes"),
        }
    }
}

/// What an IDE does about the host it found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Meeting {
    /// Its protocol: attach.
    Attach,
    /// Another protocol, and nothing using it: retire it and start ours.
    Replace,
    /// Another protocol, in use: nothing can be done until it is not.
    Refuse(String),
}

/// Whether an IDE can use the host that said `host`. One protocol at a
/// time, in phase 1: a host of another version, older or newer, is
/// replaced when nothing is using it, and otherwise left alone with a
/// reason, since retiring it would cut what runs through it.
pub fn meet(host: &HostHello) -> Meeting {
    if host.v == HOST_PROTOCOL {
        Meeting::Attach
    } else if host.open == 0 {
        Meeting::Replace
    } else {
        Meeting::Refuse(format!(
            "the agent host in this container speaks protocol {} and this IDE speaks {}; it is \
             replaced once nothing uses it, and {} connection(s) do now",
            host.v, HOST_PROTOCOL, host.open
        ))
    }
}

// --- the agent host --------------------------------------------------------

/// The agent host's protocol: what its hello says, and what an IDE checks
/// before it attaches (docs/spikes/agent-continuity.md). Raised whenever
/// the host's behaviour or its frames change in a way an attached IDE
/// would notice; a host of any other version is replaced once nothing
/// uses it ([`meet`]). The hello itself, `{"v":…}` both ways, and the
/// retire it can carry are fixed forever, so any IDE can ask any host.
pub const HOST_PROTOCOL: u32 = 1;

/// How long the host holds a connection opened while no IDE is attached,
/// before closing it: long enough to ride out a quick restart or a dropped
/// attachment being made again, short enough that an agent's call does not
/// hang for good. The keeper (phase 5) is what will answer past it.
pub const HOLD: Duration = Duration::from_secs(10);

/// The agent host, as a node program: the channel's end in the container,
/// started with `podman exec -d` so it lives under the container's conmon
/// and outlives whichever IDE started it (`argv`: its directory, then
/// `<code>:<socket name>` per service, then `hold:<ms>`).
///
/// `node` for the same reason every other in-container program here is
/// node: the image belongs to the repo, and the one interpreter an ACP
/// agent's presence guarantees is the one its adapter is written in — the
/// IDE's own, mounted at `crate::agentnode::IN_CONTAINER`, where it runs.
///
/// It binds the attach socket first, and that bind is its lock: a socket
/// file there that answers is a host already running, and this one exits;
/// one that refuses is left by a host that is gone, and is replaced. Then
/// one socket per service, as the helper it replaces did, and from there
/// each connection a client in the container makes goes to the newest
/// attached IDE as an `Open` on its own channel, for as long as it lives —
/// a newer attachment takes new connections, never ones in flight. With no
/// IDE attached, a new connection waits [`HOLD`] for one, unread, and is
/// then closed; an attachment that ends takes its connections with it.
///
/// An attachment's first frame is the host's hello (`{"v","pid","open"}`);
/// the IDE answers with its own (`{"v"}`), and the host says hello again
/// with `"attached":true` before anything else, so an IDE that has read it
/// knows every connection from then on is its own.
/// `{"v","retire":true}` instead asks a host the IDE cannot use to go: it
/// exits if no connection is open, and otherwise says `refused`.
///
/// Backpressure is honoured in both directions, as the helper's was — an
/// SSE turn streams through here and a dropped byte is a corrupted turn.
/// What goes wrong before it is ready is written to `host.err` in its
/// directory, which the bridge reports when it finds no host, since a
/// detached exec's output goes nowhere.
const HOST: &str = r#"'use strict';
// taste-ide agent host
const net = require('net'), fs = require('fs'), path = require('path');
const { spawn } = require('child_process');
const VERSION = @VERSION@;
const MAX = 65536;
const [dir, ...args] = process.argv.slice(1);
const specs = args.filter((a) => /^[0-9]+:/.test(a));
const holdArg = args.find((a) => a.startsWith('hold:'));
const HOLD = holdArg ? Number(holdArg.slice(5)) : 10000;
const attachPath = path.join(dir, 'attach.sock'), errPath = path.join(dir, 'host.err');
const fail = (m) => {
  try { fs.writeFileSync(errPath, m + '\n'); } catch (e) {}
  process.exit(1);
};
fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
fs.chmodSync(dir, 0o700);

const header = (id, kind, len) => {
  const h = Buffer.alloc(9);
  h.writeUInt32BE(id, 0); h.writeUInt8(kind, 4); h.writeUInt32BE(len, 5);
  return h;
};
const send = (att, id, kind, payload) => att.sock.write(Buffer.concat([header(id, kind, payload.length), payload]));

const atts = new Set();   // every live attachment
let current = null;       // the newest that said hello: where new connections go
const chans = new Map();  // channel id -> { c, att }
let next = 1;
const held = [];          // connections opened while no IDE was attached
const openCount = () => chans.size + held.length;
const hello = (att, extra) => send(att, 0, 3, Buffer.from(JSON.stringify(
  Object.assign({ v: VERSION, pid: process.pid, open: openCount() }, extra || {}))));

// A client's connection, given to the current attachment for its whole life.
const route = (code, c) => {
  const att = current, id = next++;
  chans.set(id, { c, att });
  att.open.add(id);
  send(att, id, 0, Buffer.from([code]));
  c.on('data', (d) => {
    if (!atts.has(att)) return;
    for (let i = 0; i < d.length; i += MAX) {
      if (!send(att, id, 1, d.subarray(i, Math.min(i + MAX, d.length)))) { c.pause(); att.paused.push(c); }
    }
  });
  const gone = () => {
    if (!chans.delete(id)) return;
    att.open.delete(id);
    if (atts.has(att)) send(att, id, 2, Buffer.alloc(0));
  };
  c.on('close', gone);
  c.on('error', gone);
  c.resume();
};
const accept = (code) => (c) => {
  c.on('error', () => {});
  c.pause();
  if (current) return route(code, c);
  const h = { code, c };
  h.timer = setTimeout(() => {
    const i = held.indexOf(h);
    if (i >= 0) held.splice(i, 1);
    c.destroy();
  }, HOLD);
  held.push(h);
  c.once('close', () => {
    const i = held.indexOf(h);
    if (i >= 0) { held.splice(i, 1); clearTimeout(h.timer); }
  });
};

// Each task's last run that ended while no IDE was listening, told to the
// IDE that just attached (`task-report.js`, written by its bridge).
const announce = () => {
  const r = path.join(dir, 'task-report.js');
  if (!fs.existsSync(r)) return;
  spawn(process.execPath, [r, path.join(dir, 'tasks.sock'), '--taste-announce'], { stdio: 'ignore' })
    .on('error', () => {});
};
const said = (att, payload) => {
  let h = null;
  try { h = JSON.parse(payload.toString()); } catch (e) {}
  if (!h || typeof h !== 'object') { att.sock.destroy(); return; }
  if (h.retire) {
    if (openCount() > 0) { hello(att, { refused: true }); return; }
    try { fs.unlinkSync(attachPath); } catch (e) {}
    process.exit(0);
  }
  current = att;
  hello(att, { attached: true });
  while (held.length) {
    const w = held.shift();
    clearTimeout(w.timer);
    if (!w.c.destroyed) route(w.code, w.c);
  }
  announce();
};

let ready = null;
const attach = (sock) => {
  const att = { sock, open: new Set(), paused: [] };
  atts.add(att);
  sock.on('error', () => {});
  sock.on('drain', () => { while (att.paused.length) att.paused.pop().resume(); });
  let buf = Buffer.alloc(0);
  sock.on('data', (d) => {
    buf = Buffer.concat([buf, d]);
    while (buf.length >= 9) {
      const id = buf.readUInt32BE(0), kind = buf.readUInt8(4), len = buf.readUInt32BE(5);
      if (len > MAX) { sock.destroy(); return; }
      if (buf.length < 9 + len) break;
      const payload = buf.subarray(9, 9 + len);
      buf = buf.subarray(9 + len);
      if (kind === 3) { said(att, payload); continue; }
      const ch = chans.get(id);
      if (!ch || ch.att !== att) continue;
      if (kind === 1) {
        if (!ch.c.write(Buffer.from(payload))) {
          sock.pause();
          const go = () => sock.resume();
          ch.c.once('drain', go);
          ch.c.once('close', go);
        }
      } else if (kind === 2) {
        chans.delete(id);
        att.open.delete(id);
        ch.c.end();
      }
    }
  });
  sock.on('close', () => {
    atts.delete(att);
    if (current === att) current = null;
    for (const id of att.open) {
      const ch = chans.get(id);
      chans.delete(id);
      if (ch) ch.c.destroy();
    }
    att.open.clear();
  });
  ready.then(() => { if (!sock.destroyed) hello(att); });
};

const listen = (spec) => new Promise((resolve) => {
  const [code, name] = spec.split(':');
  const p = path.join(dir, name);
  try { fs.unlinkSync(p); } catch (e) {}
  const srv = net.createServer(accept(parseInt(code, 10)));
  srv.on('error', (e) => fail(p + ': ' + e.message));
  srv.listen(p, () => { fs.chmodSync(p, 0o600); resolve(); });
});

// The attach socket first: binding it is this host's claim to the directory.
const server = net.createServer(attach);
let tries = 0;
server.on('error', (e) => {
  if (e.code !== 'EADDRINUSE' || ++tries > 3) fail(attachPath + ': ' + e.message);
  const probe = net.connect(attachPath);
  probe.on('connect', () => { probe.destroy(); process.exit(0); });
  probe.on('error', () => {
    try { fs.unlinkSync(attachPath); } catch (e) {}
    server.listen(attachPath);
  });
});
server.on('listening', () => {
  fs.chmodSync(attachPath, 0o600);
  ready = Promise.all(specs.map(listen)).then(() => { try { fs.unlinkSync(errPath); } catch (e) {} });
});
server.listen(attachPath);
"#;

/// The bridge an IDE attaches through, as a node program, run with
/// `podman exec -i`: it dials the host's attach socket from inside the
/// container — container to container, the direction SELinux allows — and
/// pipes the IDE's stdio to it and back, so the frames are the host's and
/// the IDE's and none of its own (`argv`: the attach socket, then the `w:`
/// files to write first).
///
/// It writes the files the IDE puts in the channel's directory — the task
/// reporter and the `task` wrapper — on every attach, so they are always
/// the attached IDE's, whichever IDE started the host. A host that is not
/// there is `taste-ide agent host absent` on stderr, with what the last
/// host to fail said, and exit 3, which is the IDE's cue to start one.
const BRIDGE: &str = r#"'use strict';
const net = require('net'), fs = require('fs'), path = require('path');
const [sock, ...files] = process.argv.slice(1);
const dir = path.dirname(sock);
fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
for (const w of files.filter((a) => a.startsWith('w:'))) {
  const [, name, mode, b64] = w.split(':');
  const p = path.join(dir, name);
  fs.mkdirSync(path.dirname(p), { recursive: true, mode: 0o700 });
  const body = Buffer.from(b64, 'base64').toString()
    .split('@NODE@').join(process.execPath).split('@DIR@').join(dir);
  fs.writeFileSync(p + '.part', body, { mode: parseInt(mode, 8) });
  fs.renameSync(p + '.part', p);
}
let connected = false;
const c = net.connect(sock);
c.on('connect', () => {
  connected = true;
  process.stdin.pipe(c);
  c.pipe(process.stdout);
});
c.on('error', (e) => {
  if (connected) process.exit(1);
  let last = '';
  try { last = fs.readFileSync(path.join(dir, 'host.err'), 'utf8').trim(); } catch (e) {}
  console.error('taste-ide agent host absent: ' + (e.code || e.message) + (last ? ' (the last host said: ' + last + ')' : ''));
  process.exit(3);
});
c.on('close', () => process.exit(0));
process.stdout.on('error', () => process.exit(0));
"#;

/// What the bridge says when there is no host to dial.
const HOST_ABSENT: &str = "taste-ide agent host absent";

/// The hosting probe's question, as a node program: can something in this
/// container get a real answer out of the IDE through the channel?
///
/// Lives here rather than in the supervisor so the live test can run the
/// same bytes the probe runs. A probe tested by a paraphrase of itself
/// proves nothing about the probe.
///
/// Not "is the socket there" — the host just bound it, so of course it
/// is. Each service is dialled and made to answer as itself: MCP gets a
/// JSON-RPC `ping` and must return a result carrying the id, the auth proxy
/// gets a credential-less request and must return its own 401. Both prove
/// the whole path — host, bridge, framing, demux, the IDE's own server — and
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

/// The agent host's argv, given the environment whose container it runs in
/// and the `node` that runs it.
///
/// Each service arrives as `<code>:<basename>`, so the host never has to
/// know what a service means — it tags what it accepts and the IDE decides.
///
/// `node` is the IDE's own node in the container when the hosting probe
/// found it there (`crate::agentnode`), which is on no PATH, and the
/// image's `node` otherwise. A bare `node` against an image with none
/// failed every channel with `crun: executable file `node` not found`
/// beside a node the probe had just run (2026-10-02).
///
/// Protected from the out-of-memory killer (`taste_core::oom`): every
/// connection the container makes to the IDE — the agent's MCP, its
/// credential, its tasks — runs through this one process.
pub fn host_command(env: &EnvironmentId, node: &str) -> Vec<String> {
    host_argv(env, node, HOLD, HOST_PROTOCOL)
}

fn host_argv(env: &EnvironmentId, node: &str, hold: Duration, version: u32) -> Vec<String> {
    taste_core::oom::protected(vec![
        node.into(),
        "-e".into(),
        HOST.replace("@VERSION@", &version.to_string()),
        environment::container_channel_dir(env)
            .display()
            .to_string(),
        format!("{}:mcp.sock", Service::Mcp.code()),
        format!("{}:auth.sock", Service::Auth.code()),
        format!("{}:tasks.sock", Service::Tasks.code()),
        format!("hold:{}", hold.as_millis()),
    ])
}

/// The bridge's argv: the host's attach socket, and the files the IDE
/// writes into the channel's directory each time it attaches. Unprotected:
/// the bridge carries one attachment, and the host outlives its loss.
pub fn bridge_command(env: &EnvironmentId, node: &str) -> Vec<String> {
    vec![
        node.into(),
        "-e".into(),
        BRIDGE.into(),
        environment::container_attach_socket(env)
            .display()
            .to_string(),
        written("task-report.js", "644", &task_reporter()),
        written("bin/task", "755", TASK_WRAPPER),
    ]
}

/// A file for the bridge to write into the channel's directory as it
/// attaches: `w:` and its name, mode, and contents, base64'd so no
/// character of it means anything on a command line. `@NODE@` and `@DIR@`
/// in the contents become the bridge's own node and directory.
fn written(name: &str, mode: &str, contents: &str) -> String {
    use base64::Engine as _;
    format!(
        "w:{name}:{mode}:{}",
        base64::engine::general_purpose::STANDARD.encode(contents)
    )
}

/// The `task` the user's terminals, the agent's shell, and `ide_exec` find
/// first on their `PATH` (`taste_core::environment::container_task_wrapper_dir`):
/// the reporter, on the node the channel's bridge runs on.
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
/// is the agent host's, as an IDE attaches: each task's last run that ended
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
// `--taste-announce`: the agent host, as an IDE attaches, telling a newly
// attached IDE how each task's last run ended while it was away.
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

// --- the IDE's side --------------------------------------------------------

/// Where one environment's channel endpoints are, inside its container.
///
/// What a relocated spawn needs: the agent's stdio bridge dials the first,
/// its auth forwarder the second.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelPaths {
    pub mcp: PathBuf,
    pub auth: PathBuf,
    /// The directory the bridge wrote the IDE's `task` wrapper into, for
    /// the front of a relocated agent's `PATH`.
    pub task_wrapper: PathBuf,
}

/// A live attachment to an environment's agent host. Dropping it kills
/// the bridge, and the host closes the connections that started on it;
/// the host itself, and its sockets, stay.
pub struct EnvChannel {
    env: EnvironmentId,
    paths: ChannelPaths,
    host: HostHello,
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

/// How the channel's commands reach the container: `podman exec` against
/// the substrate it lives on, or, for the tests of the host itself, this
/// machine with no container at all.
#[derive(Clone)]
enum Launch {
    Podman {
        container: String,
        user: Option<String>,
        substrate: Box<crate::substrate::Substrate>,
    },
    #[cfg(test)]
    Here,
}

impl Launch {
    /// `argv` in the container: attached (`-i`, its stdio piped here) or
    /// detached (`-d`, which returns once it has started and leaves it to
    /// the container's conmon).
    fn command(&self, detached: bool, argv: Vec<String>) -> tokio::process::Command {
        match self {
            Launch::Podman {
                container,
                user,
                substrate,
            } => {
                let mut args: Vec<String> =
                    vec!["exec".into(), if detached { "-d" } else { "-i" }.into()];
                if let Some(user) = user {
                    args.extend(["--user".into(), user.clone()]);
                }
                args.push(container.clone());
                args.extend(argv);
                crate::reconcile::podman(substrate, &args)
            }
            #[cfg(test)]
            Launch::Here if detached => {
                let mut command = tokio::process::Command::new("sh");
                command
                    .args(["-c", "\"$@\" </dev/null >/dev/null 2>&1 &", "sh"])
                    .args(argv);
                command
            }
            #[cfg(test)]
            Launch::Here => {
                let mut command = tokio::process::Command::new(&argv[0]);
                command.args(&argv[1..]);
                command
            }
        }
    }
}

/// What dialling the host found.
enum Reached {
    /// No host: the bridge's words, with what the last one to fail said.
    Absent(String),
    /// A host, which has said hello.
    Host(Box<Attachment>),
}

/// A bridge whose host has said hello, not yet attached.
struct Attachment {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
    /// What the bridge's stdout carried past the hello.
    rest: Vec<u8>,
    said: mpsc::UnboundedReceiver<String>,
    hello: HostHello,
}

impl Attachment {
    /// Dial the host through a fresh bridge, and wait for its hello.
    async fn dial(env: &EnvironmentId, launch: &Launch, node: &str) -> Result<Reached> {
        let mut child = launch
            .command(false, bridge_command(env, node))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("exec'ing the agent host's bridge")?;
        let stdin = child.stdin.take().expect("piped");
        let mut stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        // stdout is frames and nothing else; what the bridge says rides
        // stderr, read all along so a chatty one cannot fill its pipe.
        let (said_tx, mut said) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if said_tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut buf = Vec::new();
        let mut chunk = vec![0u8; 32 * 1024];
        let first = tokio::time::timeout(READY_TIMEOUT, async {
            loop {
                if let Some((frame, used)) = Frame::decode(&buf)? {
                    buf.drain(..used);
                    return Ok::<_, anyhow::Error>(Some(frame));
                }
                match stdout.read(&mut chunk).await {
                    Ok(0) | Err(_) => return Ok(None),
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
        })
        .await;
        let first = match first {
            Ok(first) => first?,
            Err(_) => {
                let _ = child.start_kill();
                bail!("the agent host did not say hello within {READY_TIMEOUT:?}");
            }
        };
        match first {
            Some(Frame::Hello { body }) => {
                let hello: HostHello = serde_json::from_slice(&body).with_context(|| {
                    format!(
                        "the agent host's hello is not one: {}",
                        String::from_utf8_lossy(&body)
                    )
                })?;
                Ok(Reached::Host(Box::new(Attachment {
                    child,
                    stdin,
                    stdout,
                    rest: buf,
                    said,
                    hello,
                })))
            }
            Some(other) => bail!("the agent host spoke before saying hello: {other:?}"),
            None => {
                let _ = child.wait().await;
                let mut lines = Vec::new();
                while let Some(line) = said.recv().await {
                    lines.push(line);
                }
                let words = if lines.is_empty() {
                    "it said nothing".to_string()
                } else {
                    lines.join("; ")
                };
                if words.contains(HOST_ABSENT) {
                    Ok(Reached::Absent(words))
                } else {
                    bail!("the agent host's bridge ended before the host said hello ({words})")
                }
            }
        }
    }

    /// Ask the host to go, since this IDE cannot use it, and wait until it
    /// has: the bridge ending is the host gone.
    async fn retire(mut self) -> Result<()> {
        self.stdin
            .write_all(&AttachHello::frame(true).encode())
            .await
            .context("asking the agent host to retire")?;
        let mut buf = std::mem::take(&mut self.rest);
        let mut chunk = vec![0u8; 4096];
        let answer = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some((frame, used)) = Frame::decode(&buf)? {
                    buf.drain(..used);
                    if let Frame::Hello { body } = frame {
                        return Ok::<_, anyhow::Error>(
                            serde_json::from_slice::<HostHello>(&body).ok(),
                        );
                    }
                    continue;
                }
                match self.stdout.read(&mut chunk).await {
                    Ok(0) | Err(_) => return Ok(None),
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
        })
        .await;
        let _ = self.child.start_kill();
        match answer {
            Ok(Ok(None)) => Ok(()),
            Ok(Ok(Some(hello))) => bail!(
                "the agent host in this container speaks protocol {} and would not retire: \
                 {} connection(s) are using it",
                hello.v,
                hello.open
            ),
            Ok(Err(e)) => Err(e),
            Err(_) => bail!("the agent host neither retired nor answered within 5s"),
        }
    }

    /// Say hello back, and carry the channel from here on.
    async fn attach(
        mut self,
        env: EnvironmentId,
        services: Arc<dyn ChannelServices>,
    ) -> Result<Arc<EnvChannel>> {
        self.stdin
            .write_all(&AttachHello::frame(false).encode())
            .await
            .context("attaching to the agent host")?;
        // Attached once the host says so, and not before: a connection
        // made in between would still go to the attachment before this one.
        let mut chunk = vec![0u8; 4096];
        let ack = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some((frame, used)) = Frame::decode(&self.rest)? {
                    self.rest.drain(..used);
                    return Ok::<_, anyhow::Error>(Some(frame));
                }
                match self.stdout.read(&mut chunk).await {
                    Ok(0) | Err(_) => return Ok(None),
                    Ok(n) => self.rest.extend_from_slice(&chunk[..n]),
                }
            }
        })
        .await;
        match ack {
            Ok(Ok(Some(Frame::Hello { body })))
                if serde_json::from_slice::<HostHello>(&body).is_ok_and(|h| h.attached) => {}
            Ok(Ok(Some(other))) => bail!("the agent host answered an attach with {other:?}"),
            Ok(Ok(None)) => bail!("the agent host hung up on an attach"),
            Ok(Err(e)) => return Err(e),
            Err(_) => bail!("the agent host did not take the attach within 5s"),
        }
        let alive = Arc::new(AtomicBool::new(true));
        // Whatever the bridge says from here on is a diagnostic.
        let mut said = self.said;
        let noisy = tokio::spawn(async move {
            while let Some(line) = said.recv().await {
                tracing::warn!("agent host bridge: {line}");
            }
        });
        let (writes_tx, writes_rx) = mpsc::channel::<Vec<u8>>(64);
        let writer = tokio::spawn(write_loop(self.stdin, writes_rx));
        let pump = tokio::spawn(read_loop(
            self.stdout,
            self.rest,
            env.clone(),
            services,
            writes_tx,
            alive.clone(),
        ));
        Ok(Arc::new(EnvChannel {
            paths: ChannelPaths {
                mcp: environment::container_mcp_socket(&env),
                auth: environment::container_auth_socket(&env),
                task_wrapper: environment::container_task_wrapper_dir(&env),
            },
            env,
            host: self.hello,
            alive,
            _child: ChildGuard(Mutex::new(self.child)),
            _pump: AbortOnDrop(vec![pump, writer, noisy]),
        }))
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

    /// The agent host's process id in its container, as its hello said:
    /// one host across every attachment while its container runs.
    pub fn host_pid(&self) -> u32 {
        self.host.pid
    }

    /// Whether the attachment is still carrying. One whose bridge ended —
    /// the container stopped, the host died, or something killed the
    /// exec — answers `false`, and the supervisor attaches again rather
    /// than handing out a dead address.
    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// Attach to the agent host in `container`, starting it first if it is
    /// not running, and start pumping.
    ///
    /// Returns once the host has bound every socket and this IDE is
    /// attached, so a caller that hands these paths to an agent knows the
    /// agent will find them. A host that cannot bind fails here with what
    /// it said, rather than leaving an agent to discover it has no tools.
    ///
    /// The substrate is threaded in rather than a `sandboxed` flag because
    /// the channel is the transport everything else rides, and it must
    /// reach the container **wherever that container is**. It is
    /// transport-agnostic by construction — the bytes are the bridge's own
    /// stdio — so a machine or a remote host costs it nothing but the
    /// connection flag, which is the property `crates/taste-devcontainer/
    /// tests/substrate.rs` asserts against a real non-local connection.
    ///
    /// As `user`, the user the container's commands run as
    /// (`Supervisor::container_user`): the sockets and the directory are
    /// its alone (0600, 0700), so the agent that dials them must be the
    /// same user, and so must the host and every bridge.
    pub async fn start(
        env: EnvironmentId,
        container: &str,
        user: Option<&str>,
        node: &str,
        substrate: &crate::substrate::Substrate,
        services: Arc<dyn ChannelServices>,
    ) -> Result<Arc<Self>> {
        let launch = Launch::Podman {
            container: container.to_string(),
            user: user.map(str::to_string),
            substrate: Box::new(substrate.clone()),
        };
        Self::start_via(env, &launch, node, host_command, services).await
    }

    /// [`Self::start`], with how commands reach the container and how the
    /// host is started given, so the tests can run the host on this machine
    /// at another version or hold.
    async fn start_via(
        env: EnvironmentId,
        launch: &Launch,
        node: &str,
        host: fn(&EnvironmentId, &str) -> Vec<String>,
        services: Arc<dyn ChannelServices>,
    ) -> Result<Arc<Self>> {
        let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
        let mut started = false;
        let mut replaced = false;
        loop {
            match Attachment::dial(&env, launch, node).await? {
                Reached::Host(found) => match meet(&found.hello) {
                    Meeting::Attach => return found.attach(env, services).await,
                    Meeting::Replace if !replaced => {
                        tracing::info!(
                            "environment {env}: replacing its agent host of protocol {} with {}",
                            found.hello.v,
                            HOST_PROTOCOL
                        );
                        found.retire().await?;
                        replaced = true;
                        started = false;
                    }
                    Meeting::Replace => bail!(
                        "the agent host was replaced and its successor still speaks protocol {}",
                        found.hello.v
                    ),
                    Meeting::Refuse(why) => bail!(why),
                },
                Reached::Absent(said) => {
                    if !started {
                        let out = launch
                            .command(true, host(&env, node))
                            .stdin(Stdio::null())
                            .output()
                            .await
                            .context("starting the agent host")?;
                        if !out.status.success() {
                            bail!(
                                "starting the agent host: {}",
                                String::from_utf8_lossy(&out.stderr).trim()
                            );
                        }
                        started = true;
                    } else if tokio::time::Instant::now() >= deadline {
                        bail!("the agent host never bound its sockets ({said})");
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }
        }
    }
}

/// Everything the IDE wants to send the host, serialized through one
/// task: concurrent channels must never interleave halves of a frame.
async fn write_loop(mut stdin: tokio::process::ChildStdin, mut rx: mpsc::Receiver<Vec<u8>>) {
    while let Some(bytes) = rx.recv().await {
        if stdin.write_all(&bytes).await.is_err() {
            break;
        }
    }
}

/// Read frames off the bridge's stdout, opening, feeding and closing
/// connections as they arrive. `buf` is what was read past the hello.
async fn read_loop(
    mut stdout: impl tokio::io::AsyncRead + Unpin,
    mut buf: Vec<u8>,
    env: EnvironmentId,
    services: Arc<dyn ChannelServices>,
    writes: mpsc::Sender<Vec<u8>>,
    alive: Arc<AtomicBool>,
) {
    use std::collections::HashMap;

    // The IDE's half of each live connection: what we write client-bound
    // bytes into.
    let mut open: HashMap<u32, tokio::io::WriteHalf<ChannelStream>> = HashMap::new();
    let mut chunk = vec![0u8; 32 * 1024];

    loop {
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
                // Said once, as the attachment opened; one later is noise.
                Frame::Hello { .. } => {}
            }
        }
        let read = match stdout.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..read]);
    }
    alive.store(false, Ordering::SeqCst);
    // The attachment is gone — its container stopped, the host died, or
    // the bridge was killed — and the host closes every connection that
    // started on it, so each is hung up here too, so whatever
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
    use std::path::Path;

    /// A connection the container closes, and every connection when the
    /// attachment goes, reaches the IDE's server as the end of its stream:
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
            let (mut host, ide) = tokio::io::duplex(64 * 1024);
            let (writes, _frames) = mpsc::channel::<Vec<u8>>(64);
            let looping = tokio::spawn(read_loop(
                ide,
                Vec::new(),
                EnvironmentId::primary(),
                kept.clone(),
                writes,
                Arc::new(AtomicBool::new(true)),
            ));
            for channel in [1, 2] {
                host.write_all(
                    &Frame::Open {
                        channel,
                        service: Service::Tasks,
                    }
                    .encode(),
                )
                .await
                .unwrap();
            }
            host.write_all(&Frame::Close { channel: 1 }.encode())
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
            // The attachment gone: the one still open ends too.
            drop(host);
            looping.await.unwrap();
            let second = kept.0.lock().unwrap().remove(0);
            assert!(ends(second).await, "the attachment gone: ended here");
        });
    }

    /// A run outlives the IDE it was reported to: its connection dropped —
    /// the IDE closed — it goes on, journaled; a listener at the same socket
    /// again — the IDE reopened — hears it come back as `resume` with what
    /// it printed meanwhile, and its exit; and the host's announcement at
    /// a later attach tells how it ended. With node where the tests run.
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

    /// Whether node is where the tests run; the host's tests are skipped
    /// where it is not.
    fn node_here() -> bool {
        std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
    }

    /// The IDE's end of a channel, small enough to read: MCP lines echoed
    /// back with which attachment answered, the auth proxy's 401, and the
    /// task reports kept.
    struct Echo {
        label: &'static str,
        tasks: Arc<Mutex<String>>,
    }

    impl Echo {
        fn new(label: &'static str) -> Arc<Self> {
            Arc::new(Self {
                label,
                tasks: Arc::default(),
            })
        }
    }

    impl ChannelServices for Echo {
        fn serves(&self, _: Service) -> bool {
            true
        }
        fn accept(&self, _: &EnvironmentId, service: Service, stream: ChannelStream) {
            let label = self.label;
            let tasks = self.tasks.clone();
            tokio::spawn(async move {
                let (read, mut write) = tokio::io::split(stream);
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let reply = match service {
                        Service::Mcp => format!("{label}:{line}\n"),
                        Service::Auth if line.is_empty() => {
                            "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n".into()
                        }
                        Service::Auth => continue,
                        Service::Tasks => {
                            tasks.lock().unwrap().push_str(&format!("{line}\n"));
                            continue;
                        }
                    };
                    if write.write_all(reply.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    }

    /// A host that holds a connection for less than a second, so a test
    /// can watch the hold run out.
    fn quick_host(env: &EnvironmentId, node: &str) -> Vec<String> {
        host_argv(env, node, Duration::from_millis(800), HOST_PROTOCOL)
    }

    fn fresh(name: &str) -> EnvironmentId {
        let env = EnvironmentId::parse(format!("{name}{}", std::process::id())).unwrap();
        let _ = std::fs::remove_dir_all(environment::container_channel_dir(&env));
        env
    }

    fn kill(pid: u32) {
        let _ = std::process::Command::new("kill")
            .arg(pid.to_string())
            .status();
    }

    fn running(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/cmdline"))
            .is_ok_and(|cmdline| cmdline.contains("taste-ide agent host"))
    }

    /// One line to the MCP socket and its answer — `None` when the
    /// connection ends unanswered.
    async fn ask(stream: &mut tokio::net::UnixStream, line: &str) -> Option<String> {
        stream
            .write_all(format!("{line}\n").as_bytes())
            .await
            .ok()?;
        let mut got = Vec::new();
        let mut byte = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match stream.read(&mut byte).await {
                    Ok(0) | Err(_) => return None,
                    Ok(_) if byte[0] == b'\n' => return Some(()),
                    Ok(_) => got.push(byte[0]),
                }
            }
        })
        .await
        .expect("an answer or the end within 5s");
        read.map(|()| String::from_utf8_lossy(&got).into_owned())
    }

    /// The IDE's own reach probe, as the hosting probe runs it in the
    /// container: an MCP and an auth round trip through the host.
    async fn reaches(channel: &EnvChannel) -> bool {
        let out = tokio::process::Command::new("node")
            .args(["-e", REACH_PROBE])
            .arg(&channel.paths().mcp)
            .arg(&channel.paths().auth)
            .output()
            .await
            .unwrap();
        if !out.status.success() {
            eprintln!("{}", String::from_utf8_lossy(&out.stderr));
        }
        out.status.success()
    }

    /// The host's routing, with node where the tests run: started once and
    /// found by a second start; a newer attachment taking new connections
    /// while one in flight finishes on the attachment it started on; an
    /// attachment's end taking its connections; and, with none attached, a
    /// connection waiting for the next attachment, or closed when none
    /// comes within the hold. The host the same process throughout.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_host_routes_to_the_newest_attachment_and_holds_while_detached() {
        if !node_here() {
            println!("no node here — skipped");
            return;
        }
        let env = fresh("route");
        let start = |label| {
            EnvChannel::start_via(
                env.clone(),
                &Launch::Here,
                "node",
                quick_host,
                Echo::new(label),
            )
        };
        let a = start("A").await.expect("the first start");
        let pid = a.host_pid();
        assert!(running(pid), "the host runs on its own, pid {pid}");
        let attach = environment::container_attach_socket(&env);
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&attach), 0o600);
            assert_eq!(mode(attach.parent().unwrap()), 0o700);
        }
        assert!(reaches(&a).await, "MCP and auth through the host");
        let mcp = a.paths().mcp.clone();
        let mut kept = tokio::net::UnixStream::connect(&mcp).await.unwrap();
        assert_eq!(ask(&mut kept, "one").await.as_deref(), Some("A:one"));

        // Found running by a second start, which is the newest.
        let b = start("B").await.expect("the second start");
        assert_eq!(b.host_pid(), pid, "one host, not two");
        let mut fresh_one = tokio::net::UnixStream::connect(&mcp).await.unwrap();
        assert_eq!(ask(&mut fresh_one, "two").await.as_deref(), Some("B:two"));
        assert_eq!(
            ask(&mut kept, "three").await.as_deref(),
            Some("A:three"),
            "in flight on the attachment it started on"
        );

        // The first attachment gone: what started on it ends; the rest
        // carries on.
        drop(a);
        assert_eq!(ask(&mut kept, "four").await, None);
        assert_eq!(ask(&mut fresh_one, "five").await.as_deref(), Some("B:five"));
        assert!(reaches(&b).await);

        // None attached: a new connection waits for the next attachment.
        drop(b);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(ask(&mut fresh_one, "six").await, None);
        let mut waiting = tokio::net::UnixStream::connect(&mcp).await.unwrap();
        waiting.write_all(b"seven\n").await.unwrap();
        let c = start("C").await.expect("attached again");
        assert_eq!(c.host_pid(), pid);
        assert_eq!(ask(&mut waiting, "eight").await.as_deref(), Some("C:seven"));
        assert!(reaches(&c).await, "the round trips work again");

        // ...and is closed once the hold runs out with nobody attached.
        drop(c);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut lonely = tokio::net::UnixStream::connect(&mcp).await.unwrap();
        let asked = std::time::Instant::now();
        assert_eq!(ask(&mut lonely, "nine").await, None);
        assert!(
            asked.elapsed() >= Duration::from_millis(600),
            "held for the hold first, not refused: {:?}",
            asked.elapsed()
        );
        assert!(running(pid), "and the host outlived every attachment");
        kill(pid);
        let _ = std::fs::remove_dir_all(environment::container_channel_dir(&env));
    }

    /// A host of another protocol is replaced when nothing uses it, and
    /// left alone, with the reason, when something does.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_outdated_host_is_replaced_only_when_idle() {
        if !node_here() {
            println!("no node here — skipped");
            return;
        }
        fn old_host(env: &EnvironmentId, node: &str) -> Vec<String> {
            host_argv(env, node, Duration::from_secs(30), HOST_PROTOCOL - 1)
        }
        async fn hello_of(env: &EnvironmentId) -> HostHello {
            let attach = environment::container_attach_socket(env);
            for _ in 0..100 {
                if let Ok(mut stream) = tokio::net::UnixStream::connect(&attach).await {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 512];
                    loop {
                        if let Some((Frame::Hello { body }, _)) = Frame::decode(&buf).unwrap() {
                            return serde_json::from_slice(&body).unwrap();
                        }
                        let n = stream.read(&mut chunk).await.unwrap();
                        assert!(n > 0, "the host hung up before saying hello");
                        buf.extend_from_slice(&chunk[..n]);
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("no host came up");
        }

        // Idle: replaced.
        let env = fresh("old");
        let started = Launch::Here
            .command(true, old_host(&env, "node"))
            .status()
            .await
            .unwrap();
        assert!(started.success());
        let old = hello_of(&env).await;
        assert_eq!(old.v, HOST_PROTOCOL - 1);
        let channel = EnvChannel::start_via(
            env.clone(),
            &Launch::Here,
            "node",
            quick_host,
            Echo::new("N"),
        )
        .await
        .expect("replaced and attached");
        assert_ne!(channel.host_pid(), old.pid);
        assert!(!running(old.pid), "the old host retired");
        assert!(reaches(&channel).await);
        let pid = channel.host_pid();
        drop(channel);
        kill(pid);

        // In use — a connection held for an attachment — left alone.
        let env = fresh("busy");
        Launch::Here
            .command(true, old_host(&env, "node"))
            .status()
            .await
            .unwrap();
        let old = hello_of(&env).await;
        let _held = tokio::net::UnixStream::connect(environment::container_mcp_socket(&env))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let refused = EnvChannel::start_via(
            env.clone(),
            &Launch::Here,
            "node",
            quick_host,
            Echo::new("N"),
        )
        .await
        .err()
        .expect("an outdated host in use is not replaced");
        assert!(
            refused
                .to_string()
                .contains(&format!("protocol {}", HOST_PROTOCOL - 1)),
            "{refused:#}"
        );
        assert!(running(old.pid), "and goes on");
        kill(old.pid);
        for env in ["old", "busy"] {
            let _ = std::fs::remove_dir_all(environment::container_channel_dir(&fresh(env)));
        }
    }

    /// The whole in-container path of a reported run, with node where the
    /// tests run (skipped where it is not): the bridge, as the IDE attaches
    /// through it, writes the `task` wrapper; the wrapper runs a stand-in
    /// Task with the caller's arguments and passes its output through; and
    /// the run reaches the IDE's end of the channel on the `Tasks` service
    /// — start, output, exit — through the host.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_run_is_reported_through_the_host() {
        if !node_here() {
            println!("no node here — skipped");
            return;
        }
        let env = fresh("wrap");
        let echo = Echo::new("T");
        let channel =
            EnvChannel::start_via(env.clone(), &Launch::Here, "node", quick_host, echo.clone())
                .await
                .unwrap();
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
        assert_eq!(channel.paths().task_wrapper, wrapper);
        let run = tokio::process::Command::new(wrapper.join("task"))
            .args(["gmail:add", "--", "personal", "a b"])
            .env(
                "PATH",
                format!(
                    "{}:{}:/usr/bin:/bin",
                    wrapper.display(),
                    fake.path().display()
                ),
            )
            .env("TASTE_TASK_JOURNAL", fake.path().join("journal"))
            .env("TASTE_TASK_BUSY", fake.path().join("busy"))
            .stdin(Stdio::null())
            .output()
            .await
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

        // What reached the IDE: the report, ending in the exit.
        let mut report = String::new();
        for _ in 0..50 {
            report = echo.tasks.lock().unwrap().clone();
            if report.contains("\"exit\"") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let events: Vec<serde_json::Value> = report
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(events[0]["ev"], "start", "{report}");
        assert_eq!(events[0]["name"], "gmail:add");
        assert_eq!(events[0]["args"][3], "a b");
        assert!(events.iter().any(|e| e["ev"] == "out"));
        assert_eq!(events.last().unwrap()["ev"], "exit");
        assert_eq!(events.last().unwrap()["code"], 3);
        let pid = channel.host_pid();
        drop(channel);
        kill(pid);
        let _ = std::fs::remove_dir_all(environment::container_channel_dir(&env));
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
            Frame::Hello {
                body: br#"{"v":1,"pid":12,"open":0}"#.to_vec(),
            },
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

    /// The host's argv is the whole of what the container is told: where
    /// to bind, which code goes with which name, and how long to hold. The
    /// IDE side decodes the code, so the two must agree here or connections
    /// land on the wrong server.
    #[test]
    fn the_host_is_told_where_to_bind_and_what_to_call_it() {
        let env = EnvironmentId::parse("review").unwrap();
        let argv = host_command(&env, "node");
        // Out of the out-of-memory killer's way first.
        let skip = taste_core::oom::PROTECTED_PREFIX;
        assert_eq!(argv[..skip], taste_core::oom::protected([])[..]);
        let argv = &argv[skip..];
        assert_eq!(argv[0], "node");
        // The IDE's own node, where the probe found it, by its path.
        let ours = host_command(&env, "/opt/taste-agent/node/bin/node");
        assert_eq!(ours[skip], "/opt/taste-agent/node/bin/node");
        assert_eq!(argv[1], "-e");
        assert!(argv[2].contains(&format!("const VERSION = {HOST_PROTOCOL};")));
        let dir = environment::container_channel_dir(&env);
        assert_eq!(argv[3], dir.display().to_string());
        assert_eq!(argv[4], format!("{}:mcp.sock", Service::Mcp.code()));
        assert_eq!(argv[5], format!("{}:auth.sock", Service::Auth.code()));
        assert_eq!(argv[6], format!("{}:tasks.sock", Service::Tasks.code()));
        assert_eq!(argv[7], format!("hold:{}", HOLD.as_millis()));
        assert_eq!(
            environment::container_mcp_socket(&env),
            dir.join("mcp.sock"),
            "the host binds what a relocated agent is told to dial"
        );
        assert_eq!(
            environment::container_auth_socket(&env),
            dir.join("auth.sock")
        );

        // The bridge dials the attach socket beside them, and writes the
        // wrapper into the directory the PATHs put first.
        let bridge = bridge_command(&env, "node");
        assert_eq!(bridge[..2], ["node".to_string(), "-e".into()]);
        assert_eq!(
            bridge[3],
            environment::container_attach_socket(&env)
                .display()
                .to_string()
        );
        assert_eq!(
            environment::container_attach_socket(&env),
            dir.join("attach.sock")
        );
        assert!(bridge.iter().any(|a| a.starts_with("w:bin/task:755:")));
        assert!(bridge
            .iter()
            .any(|a| a.starts_with("w:task-report.js:644:")));
        assert_eq!(
            environment::container_task_wrapper_dir(&env),
            dir.join("bin")
        );
    }

    /// Properties of the host that are load-bearing and easy to lose in an
    /// edit: it must frame with the same header the Rust side decodes,
    /// respect backpressure both ways, keep its sockets its user's, and say
    /// why it could not start where the bridge will find it.
    #[test]
    fn the_host_frames_and_breathes() {
        let js = HOST;
        // Same 9-byte header, same field order.
        assert!(js.contains("Buffer.alloc(9)"), "{js}");
        assert!(js.contains("h.writeUInt32BE(id, 0)"), "{js}");
        assert!(js.contains("h.writeUInt8(kind, 4)"), "{js}");
        assert!(js.contains("h.writeUInt32BE(len, 5)"), "{js}");
        // Backpressure in both directions: a stalled reader must pause a
        // socket, not drop bytes or grow forever.
        assert!(js.contains("c.pause()") && js.contains(".resume()"), "{js}");
        assert!(js.contains("sock.pause()"), "{js}");
        // Never write a payload bigger than the Rust side will decode.
        assert!(js.contains("const MAX = 65536"), "{js}");
        assert_eq!(MAX_FRAME, 65536);
        // Its own sockets, its own directory, its own permissions.
        assert!(js.contains("mode: 0o700"), "{js}");
        assert!(js.contains("chmodSync(p, 0o600)"), "{js}");
        assert!(js.contains("chmodSync(attachPath, 0o600)"), "{js}");
        // Why it failed, kept for the bridge to say.
        assert!(js.contains("host.err") && BRIDGE.contains("host.err"));
        assert!(BRIDGE.contains(HOST_ABSENT));
        assert!(!js.contains("socat"), "{js}");
    }

    /// The hello both ways, as the wire carries it: the host's, with or
    /// without its refusal, and the IDE's, which says `retire` only when it
    /// means it.
    #[test]
    fn the_hello_is_small_and_typed() {
        let host: HostHello = serde_json::from_str(r#"{"v":1,"pid":42,"open":3}"#).unwrap();
        assert_eq!(
            host,
            HostHello {
                v: 1,
                pid: 42,
                open: 3,
                refused: false,
                attached: false,
            }
        );
        let refused: HostHello =
            serde_json::from_str(r#"{"v":1,"pid":42,"open":3,"refused":true}"#).unwrap();
        assert!(refused.refused && !refused.attached);
        let attached: HostHello =
            serde_json::from_str(r#"{"v":1,"pid":42,"open":0,"attached":true}"#).unwrap();
        assert!(attached.attached);
        let Frame::Hello { body } = AttachHello::frame(false) else {
            panic!("a hello frame");
        };
        assert_eq!(
            String::from_utf8(body).unwrap(),
            format!(r#"{{"v":{HOST_PROTOCOL}}}"#)
        );
        let Frame::Hello { body } = AttachHello::frame(true) else {
            panic!("a hello frame");
        };
        assert_eq!(
            String::from_utf8(body).unwrap(),
            format!(r#"{{"v":{HOST_PROTOCOL},"retire":true}}"#)
        );
        // On channel 0, which no connection is given.
        let encoded = AttachHello::frame(false).encode();
        assert_eq!(encoded[..5], [0, 0, 0, 0, 3]);
    }

    /// Ours is attached to; another protocol is replaced when idle and
    /// otherwise refused with what is using it — older or newer alike.
    #[test]
    fn an_ide_meets_a_host_by_its_protocol() {
        let host = |v, open| HostHello {
            v,
            pid: 7,
            open,
            refused: false,
            attached: false,
        };
        assert_eq!(meet(&host(HOST_PROTOCOL, 0)), Meeting::Attach);
        assert_eq!(meet(&host(HOST_PROTOCOL, 5)), Meeting::Attach);
        assert_eq!(meet(&host(HOST_PROTOCOL - 1, 0)), Meeting::Replace);
        assert_eq!(meet(&host(HOST_PROTOCOL + 1, 0)), Meeting::Replace);
        let Meeting::Refuse(why) = meet(&host(HOST_PROTOCOL - 1, 2)) else {
            panic!("an outdated host in use is refused");
        };
        assert!(why.contains("2 connection(s)"), "{why}");
    }
}
