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
/// Codes 4 and 5 are the other direction: streams the IDE opens on the
/// host, for the agent that runs under it (docs/spikes/agent-continuity.md)
/// — never opened by the container, and closed again if one asks.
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
    /// An agent's ACP stream, opened by the IDE: an attach line, then the
    /// agent's protocol, numbered by the host (`taste_core::agent_host`).
    Acp,
    /// The host's control stream, opened by the IDE: start, stop, and
    /// describe an agent, and hear that one exited.
    Control,
}

impl Service {
    pub fn code(self) -> u8 {
        match self {
            Service::Mcp => 1,
            Service::Auth => 2,
            Service::Tasks => 3,
            Service::Acp => 4,
            Service::Control => 5,
        }
    }

    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Service::Mcp),
            2 => Some(Service::Auth),
            3 => Some(Service::Tasks),
            4 => Some(Service::Acp),
            5 => Some(Service::Control),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Service::Mcp => "mcp",
            Service::Auth => "auth",
            Service::Tasks => "tasks",
            Service::Acp => "acp",
            Service::Control => "control",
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

/// Frame kinds. `Open` travels container→IDE for what the container's
/// clients connect to, and IDE→container for the agent's ACP and control
/// streams, on channel ids with the top bit set so the two never collide.
/// (Agent-created terminals are `podman exec`s in their own right and want
/// nothing from this pipe.) `Hello` travels both ways, on channel 0, which
/// no connection is given.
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
const SERVICE_CODES: [u8; 6] = [0, 1, 2, 3, 4, 5];

/// The first channel id of those the IDE opens: the host numbers its own
/// from 1 and never reaches it.
const IDE_CHANNELS: u32 = 0x8000_0000;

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
    /// Agents running under it.
    #[serde(default)]
    pub agents: u32,
    /// Whether one of them is in a turn: a host of another protocol is
    /// replaced only once none is.
    #[serde(default)]
    pub turn: bool,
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
    /// Another protocol, and no turn running under it: retire it — or, if
    /// connections keep it from retiring, end it — and start ours. Its
    /// agent, if it has one, goes with it, and the chat continues the
    /// conversation with `session/resume` on an agent started under ours.
    Replace,
    /// Another protocol, with a turn running under it: wait for the turn
    /// to end, and meet it again.
    Wait(String),
}

/// Whether an IDE can use the host that said `host`. One protocol at a
/// time: a host of another version, older or newer, is replaced, but not
/// while one of its agents is in a turn, which replacing it would cut.
pub fn meet(host: &HostHello) -> Meeting {
    if host.v == HOST_PROTOCOL {
        Meeting::Attach
    } else if !host.turn {
        Meeting::Replace
    } else {
        Meeting::Wait(format!(
            "the agent host in this container speaks protocol {} and this IDE speaks {}; it is \
             replaced once the turn running under it ends",
            host.v, HOST_PROTOCOL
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
pub const HOST_PROTOCOL: u32 = 6;

/// How long the host holds a connection opened while no IDE is attached,
/// before closing it: long enough to ride out a quick restart or a dropped
/// attachment being made again, short enough that an agent's call does not
/// hang for good. The keeper (phase 5) is what will answer past it.
pub const HOLD: Duration = Duration::from_secs(10);

/// The agent host, as a node program: the channel's end in the container,
/// started with `podman exec -d` so it lives under the container's conmon
/// and outlives whichever IDE started it (`argv`: its directory, then
/// `<code>:<socket name>[:jsonrpc]` per service, then `hold:<ms>`, and
/// optionally `journal:<bytes>`).
///
/// `node` for the same reason every other in-container program here is
/// node: the image belongs to the repo, and the one interpreter an ACP
/// agent's presence guarantees is the one its adapter is written in — the
/// IDE's own, mounted at `crate::agentnode::IN_CONTAINER`, where it runs.
///
/// It binds the attach socket first, and that bind is its lock: a socket
/// file there that answers is a host already running, and this one exits;
/// one that refuses is left by a host that is gone, and is replaced. Then
/// one socket per service, as the helper it replaces did.
///
/// **Raw services** (auth, tasks): each connection a client in the
/// container makes goes to the newest attached IDE as an `Open` on its own
/// channel, for as long as it lives — a newer attachment takes new
/// connections, never ones in flight — and ends with its attachment. With
/// no IDE attached, a new connection waits [`HOLD`] for one, unread, and is
/// then closed.
///
/// **JSON-RPC services** (`:jsonrpc`, the agent's MCP): terminated here, so
/// a connection outlives every attachment and Claude Code never sees its
/// server go away. Each request goes to the current attachment, on an
/// upstream channel the host opens for that connection there, which begins
/// with the client's own `initialize` said again (its answer swallowed); a
/// request in flight is answered on the attachment it started on, or told
/// it was cut if that attachment goes first. With none attached, a request
/// waits [`HOLD`] and is then answered with an error that says only what is
/// known: no IDE is attached, since when, it may come back at any time or
/// not for a long while, and the request was not run.
///
/// **Agents** ([`Service::Control`], [`Service::Acp`], opened by the IDE):
/// a control stream starts an agent by name with the command line, the
/// environment, and the directory the IDE gives (`taste_acp::relocate`
/// builds them, as it built the `podman exec` they replace), stops one, or
/// describes one, and hears when one exits. The agent is the host's child
/// in a process group of its own, out of the OOM killer's way as the host
/// is. Every message it sends the client is numbered and journaled — in
/// memory for a replay and in `agents/<name>.journal` beside it, the oldest
/// half dropped past the cap — and an ACP stream opened later says which
/// number it has and is answered with the agent's `initialize` result, its
/// sessions with their current modes and options, the turn in progress,
/// and then the journal above that number, and whatever the agent still
/// waits on, asked again. What the client sends while the agent is
/// starting is held until it has. A request the agent makes while no IDE
/// is attached waits [`HOLD`], then a permission is declined once, a
/// question cancelled, and anything else refused as unrun — each noted in
/// the journal as kept, for the IDE that comes back. An ACP stream opened
/// while another has the agent takes it over, and the one it displaced is
/// told `superseded` before it ends, so its client does not attach again
/// (the headless keeper and the IDE that returns, docs/spikes/
/// agent-continuity.md, phase 5). A control stream's `after` hands the host
/// a prompt to send itself once no turn runs — the messages waiting behind
/// a turn when an IDE goes — journaled as `prompted` so whoever attaches
/// sees that turn begin.
///
/// An MCP answer whose error says `"data":{"reroute":true}` is not the
/// agent's: the attachment that had the request is going and hands it on,
/// to the newest attachment, or to the hold when there is none newer.
///
/// An attachment's first frame is the host's hello (`{"v","pid","open",
/// "agents","turn"}`); the IDE answers with its own (`{"v"}`), and the host
/// says hello again with `"attached":true` before anything else, so an IDE
/// that has read it knows every connection from then on is its own.
/// `{"v","retire":true}` instead asks a host the IDE cannot use to go: it
/// exits if nothing is open, and otherwise says `refused`. SIGTERM takes
/// its agents with it.
///
/// Backpressure is honoured in both directions on the raw services — an
/// SSE turn streams through here and a dropped byte is a corrupted turn.
/// What goes wrong before it is ready is written to `host.err` in its
/// directory, which the bridge reports when it finds no host, since a
/// detached exec's output goes nowhere.
const HOST: &str = r#"'use strict';
// taste-ide agent host
const net = require('net'), fs = require('fs'), path = require('path');
const { spawn } = require('child_process');
const { StringDecoder } = require('string_decoder');
const VERSION = @VERSION@;
const MAX = 65536;
const [dir, ...args] = process.argv.slice(1);
const specs = args.filter((a) => /^[0-9]+:/.test(a));
const opt = (name, dflt) => {
  const a = args.find((x) => x.startsWith(name + ':'));
  return a ? Number(a.slice(name.length + 1)) : dflt;
};
const sopt = (name, dflt) => {
  const a = args.find((x) => x.startsWith(name + ':'));
  return a ? a.slice(name.length + 1) : dflt;
};
const HOLD = opt('hold', 10000);
const CAP = opt('journal', 32 * 1024 * 1024);
// ACP v2 behind a v1 face, for an agent started with
// CLAUDE_AGENT_ACP_PROTOCOL=v2 (`acp2.js`).
@ACP2@
const ACP = 4, CONTROL = 5;
const attachPath = path.join(dir, 'attach.sock'), errPath = path.join(dir, 'host.err');
const fail = (m) => {
  try { fs.writeFileSync(errPath, m + '\n'); } catch (e) {}
  process.exit(1);
};
fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
fs.chmodSync(dir, 0o700);
// A fault of its own is said where the bridge reads it, not lost with a
// detached exec's output.
process.on('uncaughtException', (e) => fail('the agent host failed: ' + (e && e.stack || e)));

const header = (id, kind, len) => {
  const h = Buffer.alloc(9);
  h.writeUInt32BE(id, 0); h.writeUInt8(kind, 4); h.writeUInt32BE(len, 5);
  return h;
};
const send = (att, id, kind, payload) => att.sock.write(Buffer.concat([header(id, kind, payload.length), payload]));

const atts = new Set();   // every live attachment
let current = null;       // the newest that said hello: where new work goes
let away = Date.now();    // since when no IDE has been attached
let next = 1;
const held = [];          // raw connections opened while no IDE was attached
const clients = new Set(); // JSON-RPC connections, which outlive attachments
const agents = new Map(); // name -> the agent running under that name
const ctls = new Set();   // control streams
// Each attachment's channels are its own (`att.chans`, id -> { att, data(payload),
// close(byIde), raw? }): the ids an IDE opens are numbered by that IDE, so two
// attached at once — a keeper draining while a window takes over — use the same.
const rawCount = () => { let n = 0; for (const a of atts) for (const c of a.chans.values()) if (c.raw) n++; return n; };
const openCount = () => rawCount() + held.length + clients.size + agents.size;
const turning = () => [...agents.values()].some((a) => a.turn);
const hello = (att, extra) => send(att, 0, 3, Buffer.from(JSON.stringify(Object.assign(
  { v: VERSION, pid: process.pid, open: openCount(), agents: agents.size, turn: turning() }, extra || {}))));
const hhmm = (t) => new Date(t).toISOString().slice(11, 16) + ' UTC';
const notRun = (t) => 'No IDE is attached (since ' + hhmm(t) + '). It may return at any time, or not for a long while. This request was not run.';
const cut = (t) => 'The IDE went away while this request was running (since ' + hhmm(t) + '); whether it finished is not known. It may return at any time, or not for a long while.';
const key = (id) => JSON.stringify(id);
const lines = (onLine) => {
  const dec = new StringDecoder('utf8');
  let rest = '';
  return (d) => {
    rest += dec.write(d);
    let i;
    while ((i = rest.indexOf('\n')) >= 0) {
      const l = rest.slice(0, i);
      rest = rest.slice(i + 1);
      if (l.trim()) onLine(l);
    }
  };
};
const parse = (l) => {
  try { const m = JSON.parse(l); return m && typeof m === 'object' && !Array.isArray(m) ? m : null; } catch (e) { return null; }
};
const own = (att, id, ch) => { att.chans.set(id, Object.assign({ att }, ch)); };
const shut = (att, id) => {
  if (!att.chans.delete(id)) return;
  if (atts.has(att)) send(att, id, 2, Buffer.alloc(0));
};
const writeLine = (att, id, obj) => {
  if (!atts.has(att) || !att.chans.has(id)) return;
  const b = Buffer.from(JSON.stringify(obj) + '\n');
  for (let i = 0; i < b.length; i += MAX) send(att, id, 1, b.subarray(i, Math.min(i + MAX, b.length)));
};

// A raw connection (auth, tasks), given to the current attachment for its
// whole life, and ended with it.
const route = (code, c) => {
  const att = current, id = next++;
  own(att, id, {
    raw: true,
    data: (p) => {
      if (!c.write(p)) {
        att.sock.pause();
        const go = () => att.sock.resume();
        c.once('drain', go);
        c.once('close', go);
      }
    },
    close: (byIde) => { if (byIde) c.end(); else c.destroy(); },
  });
  send(att, id, 0, Buffer.from([code]));
  c.on('data', (d) => {
    if (!atts.has(att) || !att.chans.has(id)) return;
    for (let i = 0; i < d.length; i += MAX) {
      if (!send(att, id, 1, d.subarray(i, Math.min(i + MAX, d.length)))) { c.pause(); att.paused.push(c); }
    }
  });
  const gone = () => shut(att, id);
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

// A JSON-RPC connection (the agent's MCP): terminated here, so it outlives
// every attachment. Each request goes to the current attachment, on an
// upstream channel of this connection's there, which starts with the
// client's own `initialize` said again; one in flight is answered where it
// started, or told it was cut if that attachment goes first. With none
// attached, a request waits HOLD for one and is then refused unrun.
const INIT = 'taste-host-initialize';
const jsonrpc = (code) => (c) => {
  c.on('error', () => {});
  const conn = { c, code, init: null, initialized: false, ups: new Map(), waiting: [], asked: new Map() };
  clients.add(conn);
  c.on('data', lines((l) => {
    const m = parse(l);
    if (!m || answerHere(conn, m)) return;
    if (current) relay(conn, m); else wait(conn, m);
  }));
  const gone = () => {
    if (!clients.delete(conn)) return;
    for (const up of [...conn.ups.values()]) upShut(up);
    for (const w of conn.waiting) clearTimeout(w.timer);
    conn.waiting = [];
  };
  c.on('close', gone);
};
const refuse = (conn, id, message) => {
  try { conn.c.write(JSON.stringify({ jsonrpc: '2.0', id, error: { code: -32000, message } }) + '\n'); } catch (e) {}
};
const isRequest = (m) => m.method !== undefined && m.id !== undefined && m.id !== null;
const isResponse = (m) => m.method === undefined && m.id !== undefined && m.id !== null;
const wait = (conn, m) => {
  if (isResponse(m)) return; // to a server request whose upstream is gone
  const w = { m };
  if (isRequest(m)) {
    w.timer = setTimeout(() => {
      const i = conn.waiting.indexOf(w);
      if (i >= 0) conn.waiting.splice(i, 1);
      refuse(conn, m.id, notRun(away));
    }, HOLD);
  }
  conn.waiting.push(w);
};
const flush = (conn) => {
  const ws = conn.waiting;
  conn.waiting = [];
  for (const w of ws) { clearTimeout(w.timer); relay(conn, w.m); }
};
const relay = (conn, m) => {
  if (isResponse(m)) {
    const up = conn.asked.get(key(m.id));
    conn.asked.delete(key(m.id));
    if (up && up.att.chans.has(up.id)) writeLine(up.att, up.id, m);
    return;
  }
  if (m.method === 'notifications/cancelled' && m.params) {
    for (const up of conn.ups.values()) {
      if (up.inflight.has(key(m.params.requestId))) { writeLine(up.att, up.id, m); return; }
    }
  }
  const up = conn.ups.get(current) || upOpen(conn, current);
  if (isRequest(m)) up.inflight.set(key(m.id), m);
  writeLine(up.att, up.id, m);
  if (m.method === 'initialize' && isRequest(m)) conn.init = m;
  if (m.method === 'notifications/initialized') conn.initialized = true;
};
const upOpen = (conn, att) => {
  const id = next++;
  const up = { conn, att, id, inflight: new Map() };
  own(att, id, { data: lines((l) => fromServer(up, l)), close: () => upGone(up) });
  conn.ups.set(att, up);
  send(att, id, 0, Buffer.from([conn.code]));
  if (conn.init) {
    writeLine(att, id, Object.assign({}, conn.init, { id: INIT }));
    if (conn.initialized) writeLine(att, id, { jsonrpc: '2.0', method: 'notifications/initialized' });
  }
  return up;
};
const fromServer = (up, l) => {
  const conn = up.conn, m = parse(l);
  if (m && m.method === undefined && m.id === INIT) return;
  if (m && isRequest(m)) conn.asked.set(key(m.id), up);
  else if (m && isResponse(m)) {
    const asked = up.inflight.get(key(m.id));
    up.inflight.delete(key(m.id));
    // Handed on by the attachment it reached — a client going away that
    // cannot answer it and knows a newer one may: to the newest
    // attachment, or held for one.
    if (asked && m.error && m.error.data && m.error.data.reroute === true) {
      if (current && current !== up.att) relay(conn, asked); else wait(conn, asked);
      if (up.att !== current && up.inflight.size === 0) upShut(up);
      return;
    }
  }
  try { conn.c.write(l + '\n'); } catch (e) {}
  if (up.att !== current && up.inflight.size === 0) upShut(up);
};
const upGone = (up) => {
  const conn = up.conn;
  if (conn.ups.get(up.att) === up) conn.ups.delete(up.att);
  for (const k of up.inflight.keys()) refuse(conn, JSON.parse(k), cut(Date.now()));
  up.inflight.clear();
};
const upShut = (up) => {
  shut(up.att, up.id);
  if (up.conn.ups.get(up.att) === up) up.conn.ups.delete(up.att);
};

// --- busy markers (`taste_core::busy`): what keeps the VM up ------------
// One file each, `<until> <reason>`, until on the boot clock: an agent's
// turn while it runs, refreshed, and a keep-awake lease until its end.
const BUSY = sopt('busy', '@BUSYDIR@');
const TTL = @BUSYTTL@, REFRESH = @BUSYREFRESH@ * 1000, LEASE_MAX = @LEASEMAX@;
const TURN = '@TURNPREFIX@', LEASE = '@LEASEPREFIX@';
const uptime = () => Math.floor(require('os').uptime());
const clean = (r) => String(r).replace(/\s+/g, ' ').replace(/[^A-Za-z0-9 ._:\/@()-]/g, '').trim().slice(0, @REASONMAX@);
const mark = (name, until, reason) => {
  try {
    if (!fs.existsSync(BUSY)) {
      fs.mkdirSync(BUSY, { recursive: true });
      // Anyone's to mark in, as /tmp is.
      fs.chmodSync(BUSY, 0o1777);
    }
    fs.writeFileSync(path.join(BUSY, name), until + ' ' + clean(reason) + '\n');
  } catch (e) {}
};
const unmark = (name) => { try { fs.unlinkSync(path.join(BUSY, name)); } catch (e) {} };
const promptStart = (m) => ((m.params && m.params.prompt) || [])
  .filter((b) => b && b.type === 'text' && typeof b.text === 'string').map((b) => b.text).join(' ');
const turnMark = (a) => { if (a.turn) mark(TURN + a.name, uptime() + TTL, a.turn.reason); };
const turnBegin = (a) => {
  turnMark(a);
  if (!a.busy) a.busy = setInterval(() => turnMark(a), REFRESH);
};
const turnEnd = (a) => {
  if (a.busy) { clearInterval(a.busy); a.busy = null; }
  unmark(TURN + a.name);
};

// Keep-awake leases: taken and released by the agent through its MCP
// connection, answered here so they work with no IDE attached, and
// journaled for the IDE that comes back (`leases.journal`, numbered).
const leasePath = path.join(dir, 'leases.journal');
const leases = new Map(); // id -> { lease, reason, since, until, timer }
let leaseNext = 1, entryNext = 1, entries = [];
const ENTRIES_KEPT = 1000;
const journalLease = (op, l, extra) => {
  const e = Object.assign({ n: entryNext++, at: Date.now(), op, lease: l.lease, attached: !!current }, extra || {});
  entries.push(e);
  if (entries.length > ENTRIES_KEPT) entries = entries.slice(-ENTRIES_KEPT);
  try { fs.appendFileSync(leasePath, JSON.stringify(e) + '\n', { mode: 0o600 }); } catch (err) {}
};
const leaseArm = (l) => {
  clearTimeout(l.timer);
  l.timer = setTimeout(() => leaseEnd(l.lease, 'expire'), Math.max(0, l.until - Date.now()));
};
const leaseEnd = (id, op) => {
  const l = leases.get(id);
  if (!l) return false;
  clearTimeout(l.timer);
  leases.delete(id);
  unmark(LEASE + id);
  journalLease(op, l);
  return true;
};
const keepAwake = (a) => {
  const reason = clean(a && a.reason);
  let minutes = Math.floor(Number(a && a.minutes));
  if (!reason) return { error: 'keep_awake needs `reason`: a few words on what keeps running.' };
  if (!(minutes >= 1)) return { error: 'keep_awake needs `minutes`: a whole number from 1 to ' + LEASE_MAX + '.' };
  const capped = minutes > LEASE_MAX;
  if (capped) minutes = LEASE_MAX;
  const since = Date.now();
  const l = { lease: 'k' + leaseNext++, reason, since, until: since + minutes * 60000, timer: null };
  leases.set(l.lease, l);
  mark(LEASE + l.lease, uptime() + minutes * 60, 'keep-awake: ' + reason);
  leaseArm(l);
  journalLease('keep', l, { reason, minutes, until: l.until });
  const out = { lease: l.lease, minutes, until: hhmm(l.until) };
  if (capped) out.capped = LEASE_MAX + ' minutes is the most a lease lasts.';
  out.next = 'Call @RELEASETOOL@ with this lease when the work is done.';
  return out;
};
const release = (a) => {
  const id = a && typeof a.lease === 'string' && a.lease ? a.lease : null;
  if (id && !leases.has(id)) return { released: [], held: [...leases.keys()], note: 'No lease ' + JSON.stringify(id) + ' is held; it may have run out.' };
  const ids = id ? [id] : [...leases.keys()];
  for (const k of ids) leaseEnd(k, 'release');
  return { released: ids, held: [...leases.keys()] };
};
const leaseView = (l) => ({ lease: l.lease, reason: l.reason, since: l.since, until: l.until });
// The journal read back at start: leases a host before this one granted
// carry on, their markers written again on this boot's clock; a marker no
// lease or agent of this host's stands behind is removed.
const restoreLeases = () => {
  let text = '';
  try { text = fs.readFileSync(leasePath, 'utf8'); } catch (e) {}
  const all = [];
  for (const line of text.split('\n')) {
    const e = parse(line);
    if (!e || typeof e.lease !== 'string') continue;
    all.push(e);
    entryNext = Math.max(entryNext, (Number(e.n) || 0) + 1);
    leaseNext = Math.max(leaseNext, (Number(String(e.lease).slice(1)) || 0) + 1);
    if (e.op === 'keep') leases.set(e.lease, { lease: e.lease, reason: e.reason || '', since: e.at, until: Number(e.until) || 0, timer: null });
    else leases.delete(e.lease);
  }
  entries = all.slice(-ENTRIES_KEPT);
  if (all.length > 2 * ENTRIES_KEPT) {
    try { fs.writeFileSync(leasePath, entries.map((e) => JSON.stringify(e) + '\n').join(''), { mode: 0o600 }); } catch (e) {}
  }
  for (const l of [...leases.values()]) {
    if (l.until <= Date.now()) { leaseEnd(l.lease, 'expire'); continue; }
    mark(LEASE + l.lease, uptime() + Math.ceil((l.until - Date.now()) / 1000), 'keep-awake: ' + l.reason);
    leaseArm(l);
  }
  try {
    for (const f of fs.readdirSync(BUSY)) {
      if (f.startsWith(TURN) || (f.startsWith(LEASE) && !leases.has(f.slice(LEASE.length)))) unmark(f);
    }
  } catch (e) {}
};
// A `tools/call` of the two lease tools, answered here whoever is attached.
const answerHere = (conn, m) => {
  if (!isRequest(m) || m.method !== 'tools/call' || !m.params) return false;
  const name = m.params.name, a = m.params.arguments || {};
  let out;
  if (name === '@KEEPTOOL@') out = keepAwake(a);
  else if (name === '@RELEASETOOL@') out = release(a);
  else return false;
  const result = { content: [{ type: 'text', text: JSON.stringify(out, null, 2) }], isError: out.error !== undefined };
  try { conn.c.write(JSON.stringify({ jsonrpc: '2.0', id: m.id, result }) + '\n'); } catch (e) {}
  return true;
};
// Its own permission card answered yes when nobody is there to see it, as
// the IDE answers it when someone is (`taste_mcp::asks_nobody`).
const leaseTool = (m) => {
  const t = m.params && m.params.toolCall;
  const title = t && String(t.title || '').trim().toLowerCase();
  return title === 'mcp__taste-ide__@KEEPTOOL@' || title === 'mcp__taste-ide__@RELEASETOOL@';
};

// --- agents: started, numbered, journaled, and attached to -------------
let starts = 0;
const control = (att, id) => {
  const k = { att, id };
  ctls.add(k);
  own(att, id, { data: lines((l) => order(k, parse(l))), close: () => ctls.delete(k) });
};
const tell = (k, ev) => writeLine(k.att, k.id, ev);
const order = (k, r) => {
  if (r && r.op === 'leases') {
    const after = Math.max(0, Number(r.after) || 0);
    tell(k, { ev: 'leases', active: [...leases.values()].map(leaseView), entries: entries.filter((e) => e.n > after) });
    return;
  }
  if (!r || typeof r.agent !== 'string' || !/^[a-z0-9-]{1,40}$/.test(r.agent)) return;
  const a = agents.get(r.agent);
  if (r.op === 'after') {
    const ok = a && !a.gone && typeof r.session === 'string' && Array.isArray(r.prompt) && r.prompt.length;
    if (ok) { a.after.push({ session: r.session, prompt: r.prompt }); afterNext(a); }
    tell(k, { ev: 'after', agent: r.agent, queued: a ? a.after.length : 0 });
    return;
  }
  if (r.op === 'status') {
    tell(k, a ? { ev: 'status', agent: r.agent, running: true, epoch: a.epoch, pid: a.pid,
      fingerprint: a.fingerprint, stable: a.stable, token: a.token, sessions: [...a.sessions.keys()],
      turn: !!a.turn } : { ev: 'status', agent: r.agent, running: false });
  } else if (r.op === 'start') {
    stop(a, () => start(k, r));
  } else if (r.op === 'stop') {
    const said = () => tell(k, { ev: 'stopped', agent: r.agent });
    if (a && a.epoch === r.epoch) stop(a, said); else said();
  }
};
const stop = (a, then) => {
  if (!a || a.gone) { then(); return; }
  const prev = a.then;
  a.then = () => { if (prev) prev(); then(); };
  if (a.stopping) return;
  a.stopping = true;
  const kill = (sig) => {
    try { process.kill(-a.proc.pid, sig); } catch (e) { try { a.proc.kill(sig); } catch (e2) {} }
  };
  try { a.proc.stdin.end(); } catch (e) {}
  kill('SIGTERM');
  setTimeout(() => { if (!a.gone) kill('SIGKILL'); }, 5000).unref();
};
const start = (k, r) => {
  const name = r.agent;
  const env = Object.assign({}, process.env);
  for (const [n, v] of r.env || []) env[n] = v;
  const a = {
    name, epoch: process.pid + '-' + Date.now() + '-' + (++starts), fingerprint: r.fingerprint || '',
    stable: r.stable || '', token: env.ANTHROPIC_AUTH_TOKEN || null, pid: 0, seq: 0, journal: [],
    bytes: 0, fd: null, init: null, initSent: false, initWaiters: [], sessions: new Map(), turn: null,
    lastEnd: null, out: new Map(), nextId: 1, pending: new Map(), answered: new Set(), acp: null,
    away: Date.now(), queue: [], ready: false, err: '', gone: null, then: null, stopping: false,
    busy: null, after: [],
    // The agent speaks ACP v2 and everything here v1: the adapter's own
    // switch, in the environment the IDE starts it with, says which.
    bridge: env.CLAUDE_AGENT_ACP_PROTOCOL === 'v2' ? acp2.make({ resolve: (c) => onPath(c, env.PATH, r.cwd) }) : null,
  };
  try {
    const jdir = path.join(dir, 'agents');
    fs.mkdirSync(jdir, { recursive: true, mode: 0o700 });
    a.file = path.join(jdir, name + '.journal');
    fs.writeFileSync(a.file, '', { mode: 0o600 });
    a.fd = fs.openSync(a.file, 'a');
  } catch (e) { a.fd = null; }
  let child;
  try {
    child = spawn(r.argv[0], r.argv.slice(1), { cwd: r.cwd, env, stdio: ['pipe', 'pipe', 'pipe'], detached: true });
  } catch (e) {
    tell(k, { ev: 'failed', agent: name, error: e.message });
    return;
  }
  a.proc = child;
  agents.set(name, a);
  child.on('spawn', () => {
    a.ready = true;
    a.pid = child.pid;
    for (const l of a.queue) child.stdin.write(l);
    a.queue = [];
    tell(k, { ev: 'started', agent: name, epoch: a.epoch, pid: child.pid });
  });
  child.on('error', (e) => {
    if (a.ready) return;
    tell(k, { ev: 'failed', agent: name, error: e.message });
    ended(a, null, null);
  });
  child.stdin.on('error', () => {});
  child.stdout.on('data', lines((l) => fromAgent(a, l)));
  child.stderr.on('data', (d) => { a.err = (a.err + d.toString()).slice(-16384); });
  // Its output read to the end first; a grandchild holding the pipe open
  // past its exit gets half a second.
  child.on('exit', (code, signal) => setTimeout(() => ended(a, code, signal), 500).unref());
  child.on('close', (code, signal) => ended(a, code, signal));
};
const ended = (a, code, signal) => {
  if (a.gone) return;
  a.gone = { code: code === null || code === undefined ? null : code, signal: signal || null, stderr: a.err };
  a.turn = null;
  turnEnd(a);
  for (const p of a.pending.values()) clearTimeout(p.timer);
  if (a.acp) {
    const ch = a.acp;
    a.acp = null;
    writeLine(ch.att, ch.id, { exited: a.gone });
    shut(ch.att, ch.id);
  }
  if (agents.get(a.name) === a) agents.delete(a.name);
  if (a.fd !== null) { try { fs.closeSync(a.fd); } catch (e) {} a.fd = null; }
  if (a.ready) for (const k of ctls) tell(k, Object.assign({ ev: 'exited', agent: a.name, epoch: a.epoch }, a.gone));
  const then = a.then;
  a.then = null;
  if (then) then();
};
// Every message the agent sends the client, numbered and journaled: kept
// in memory for a replay and written beside it, the oldest half dropped
// past the cap.
const entryLine = (e) => JSON.stringify({ seq: e.seq, kind: e.kind, method: e.method, session: e.session, msg: e.m }) + '\n';
const record = (a, kind, m, o) => {
  const e = { seq: ++a.seq, kind, m, method: o ? o.method : undefined,
    session: o && o.params ? o.params.sessionId : undefined };
  const text = entryLine(e);
  e.size = Buffer.byteLength(text);
  a.journal.push(e);
  a.bytes += e.size;
  if (a.fd !== null) { try { fs.writeSync(a.fd, text); } catch (err) {} }
  if (a.bytes > CAP) {
    let drop = 0, freed = 0;
    while (drop < a.journal.length - 1 && a.bytes - freed > CAP / 2) freed += a.journal[drop++].size;
    a.journal.splice(0, drop);
    a.bytes -= freed;
    if (a.fd !== null) {
      try {
        fs.closeSync(a.fd);
        fs.writeFileSync(a.file, a.journal.map(entryLine).join(''));
        a.fd = fs.openSync(a.file, 'a');
      } catch (err) { a.fd = null; }
    }
  }
  return e;
};
const deliver = (a, env) => { if (a.acp) writeLine(a.acp.att, a.acp.id, env); };
const toAgent = (a, m) => {
  for (const x of a.bridge ? a.bridge.down(m) : [m]) {
    const l = JSON.stringify(x) + '\n';
    if (!a.ready) a.queue.push(l); else { try { a.proc.stdin.write(l); } catch (e) {} }
  }
};
// A command as an absolute path, found on `PATH` as a shell would (v2's
// stdio MCP servers are named that way), or as it was when it is not there.
const onPath = (command, PATH, cwd) => {
  if (typeof command !== 'string' || !command) return command;
  if (command.includes('/')) return path.resolve(cwd || '/', command);
  for (const d of String(PATH || '/usr/local/bin:/usr/bin:/bin').split(':')) {
    if (!d) continue;
    const p = path.join(d, command);
    try { fs.accessSync(p, fs.constants.X_OK); if (fs.statSync(p).isFile()) return p; } catch (e) {}
  }
  return command;
};
const endOf = (session, m) => ({ session: session || '', result: m.result === undefined ? null : m.result,
  error: m.error === undefined ? null : m.error });
// What the host says for a request the agent made while no IDE listened:
// a permission declined once, questions cancelled, anything else refused.
const unattended = (m, since) => {
  if (m.method === 'session/request_permission') {
    const opts = (m.params && m.params.options) || [];
    const o = leaseTool(m) ? opts.find((x) => x.kind === 'allow_once')
      : opts.find((x) => x.kind === 'reject_once') || opts.find((x) => String(x.kind).startsWith('reject'));
    return { result: { outcome: o ? { outcome: 'selected', optionId: o.optionId } : { outcome: 'cancelled' } } };
  }
  if (m.method === 'elicitation/create') return { result: { action: 'cancel' } };
  return { error: { code: -32000, message: notRun(since) } };
};
const keep = (a, k) => {
  const p = a.pending.get(k);
  if (!p) return;
  a.pending.delete(k);
  a.answered.add(k);
  const answer = unattended(p.m, a.away);
  toAgent(a, Object.assign({ jsonrpc: '2.0', id: p.m.id }, answer));
  record(a, 'kept', { method: p.m.method, id: p.m.id, params: p.m.params === undefined ? null : p.m.params, answer });
};
// A prompt an IDE handed over as it went (`after`), sent by the host itself
// once no turn runs: journaled as `prompted` so whoever attaches sees the
// turn begin, its end answered as any turn's whose prompt came from
// elsewhere.
const afterNext = (a) => {
  if (a.turn || a.gone || !a.after.length) return;
  const p = a.after.shift();
  const hid = a.nextId++, since = Date.now();
  const params = { sessionId: p.session, prompt: p.prompt };
  const m = { jsonrpc: '2.0', id: hid, method: 'session/prompt', params };
  a.out.set(hid, { acp: null, id: null, method: 'session/prompt', params, hostId: hid, since });
  a.turn = { since, session: p.session, hostId: hid, reason: 'agent turn: ' + promptStart(m) };
  turnBegin(a);
  const e = record(a, 'prompted', { session: p.session, prompt: p.prompt, since });
  deliver(a, { seq: e.seq, prompted: e.m });
  toAgent(a, m);
};
const learn = (a, o, m, e) => {
  const r = m.result, p = o.params || {};
  if (o.method === 'initialize') {
    if (r) a.init = r;
    for (const w of a.initWaiters) if (w.acp === a.acp) deliver(a, { msg: { jsonrpc: '2.0', id: w.id, result: m.result, error: m.error } });
    a.initWaiters = [];
  } else if (o.method === 'session/new' && r && r.sessionId) {
    a.sessions.set(r.sessionId, { modes: r.modes || null, config: r.configOptions || null });
  } else if ((o.method === 'session/load' || o.method === 'session/resume') && r && p.sessionId) {
    a.sessions.set(p.sessionId, { modes: r.modes || null, config: r.configOptions || null });
  } else if (o.method === 'session/prompt') {
    if (a.turn && a.turn.hostId === o.hostId) { a.turn = null; turnEnd(a); }
    a.lastEnd = { seq: e.seq, since: o.since, session: p.sessionId || '' };
  } else if (o.method === 'session/set_mode' && !m.error) {
    const s = a.sessions.get(p.sessionId);
    if (s && s.modes) s.modes.currentModeId = p.modeId;
  } else if (o.method === 'session/set_config_option' && r && r.configOptions) {
    const s = a.sessions.get(p.sessionId);
    if (s) s.config = r.configOptions;
  }
};
const learnUpdate = (a, m) => {
  if (m.method !== 'session/update' || !m.params || !m.params.update) return;
  const s = a.sessions.get(m.params.sessionId), u = m.params.update;
  if (!s) return;
  if (u.sessionUpdate === 'current_mode_update' && s.modes) s.modes.currentModeId = u.currentModeId;
  if (u.sessionUpdate === 'config_option_update') s.config = u.configOptions;
};
const fromAgent = (a, l) => {
  const m = parse(l);
  if (!m) return;
  for (const x of a.bridge ? a.bridge.up(m) : [m]) fromAgentMessage(a, x);
};
const fromAgentMessage = (a, m) => {
  if (isRequest(m)) {
    const e = record(a, 'req', m);
    const p = { m, seq: e.seq, timer: null };
    a.pending.set(key(m.id), p);
    if (a.acp) deliver(a, { seq: e.seq, msg: m });
    else p.timer = setTimeout(() => keep(a, key(m.id)), HOLD);
  } else if (m.method !== undefined) {
    learnUpdate(a, m);
    const e = record(a, 'note', m);
    deliver(a, { seq: e.seq, msg: m });
  } else if (isResponse(m)) {
    const o = a.out.get(m.id);
    if (!o) return;
    a.out.delete(m.id);
    const e = record(a, 'resp', m, o);
    learn(a, o, m, e);
    if (o.acp === a.acp && a.acp) deliver(a, { seq: e.seq, msg: Object.assign({}, m, { id: o.id }) });
    else if (o.method === 'session/prompt') deliver(a, { seq: e.seq, ended: endOf(o.params && o.params.sessionId, m) });
    if (o.method === 'session/prompt') afterNext(a);
  }
};
const fromIde = (a, ch, l) => {
  const m = parse(l);
  if (!m) return;
  if (isRequest(m)) {
    if (m.method === 'initialize' && a.initSent) {
      if (a.init) writeLine(ch.att, ch.id, { msg: { jsonrpc: '2.0', id: m.id, result: a.init } });
      else a.initWaiters.push({ acp: ch, id: m.id });
      return;
    }
    const hid = a.nextId++;
    const o = { acp: ch, id: m.id, method: m.method, params: m.params, hostId: hid, since: Date.now() };
    a.out.set(hid, o);
    if (m.method === 'initialize') a.initSent = true;
    if (m.method === 'session/prompt') {
      a.turn = { since: o.since, session: (m.params && m.params.sessionId) || '', hostId: hid,
        reason: 'agent turn: ' + promptStart(m) };
      turnBegin(a);
    }
    toAgent(a, Object.assign({}, m, { id: hid }));
  } else if (isResponse(m)) {
    const k = key(m.id), p = a.pending.get(k);
    if (!p) return; // answered already, by the host while nobody was here
    clearTimeout(p.timer);
    a.pending.delete(k);
    toAgent(a, m);
  } else {
    toAgent(a, m);
  }
};
// An ACP stream: its first line names the agent and the highest number the
// IDE holds; the host answers with the agent's state, replays the journal
// above that number, and asks again whatever the agent still waits on.
const acp = (att, id) => {
  const ch = { att, id, agent: null };
  own(att, id, {
    data: lines((l) => { if (ch.agent) fromIde(ch.agent, ch, l); else attachAgent(ch, parse(l)); }),
    close: () => detachAgent(ch),
  });
};
const attachAgent = (ch, r) => {
  const a = r && agents.get(r.agent);
  if (!a || a.gone) {
    writeLine(ch.att, ch.id, { refused: 'no agent ' + JSON.stringify(r && r.agent) + ' runs in this container' });
    shut(ch.att, ch.id);
    return;
  }
  if (a.acp && r.if_free) {
    // Asked only if free (the keeper): the client that has it keeps it.
    writeLine(ch.att, ch.id, { refused: 'another client has this agent' });
    shut(ch.att, ch.id);
    return;
  }
  if (a.acp) {
    // Taken over: the stream it had is told so, and ends, and the client
    // on it does not attach again.
    const old = a.acp;
    a.acp = null;
    writeLine(old.att, old.id, { superseded: true });
    shut(old.att, old.id);
  }
  ch.agent = a;
  a.acp = ch;
  const have = Math.max(0, Number(r.have) || 0);
  const turn = a.turn ? { since: a.turn.since, session: a.turn.session, ended: false }
    : a.lastEnd && a.lastEnd.seq > have ? { since: a.lastEnd.since, session: a.lastEnd.session, ended: true } : null;
  writeLine(ch.att, ch.id, { attached: {
    epoch: a.epoch, pid: a.pid, seq: a.seq, oldest: a.journal.length ? a.journal[0].seq : a.seq + 1,
    initialize: a.init, sessions: [...a.sessions].map(([session, s]) => ({ session, modes: s.modes, config: s.config })),
    turn } });
  for (const e of a.journal) {
    if (e.seq <= have) continue;
    if (e.kind === 'note') deliver(a, { seq: e.seq, msg: e.m });
    else if (e.kind === 'kept') deliver(a, { seq: e.seq, kept: e.m });
    else if (e.kind === 'prompted') deliver(a, { seq: e.seq, prompted: e.m });
    else if (e.kind === 'resp' && e.method === 'session/prompt') deliver(a, { seq: e.seq, ended: endOf(e.session, e.m) });
  }
  for (const p of a.pending.values()) {
    clearTimeout(p.timer);
    p.timer = null;
    deliver(a, { seq: p.seq, msg: p.m, again: true });
  }
};
const detachAgent = (ch) => {
  const a = ch.agent;
  if (!a || a.acp !== ch) return;
  a.acp = null;
  a.away = Date.now();
  for (const [k, p] of a.pending) {
    clearTimeout(p.timer);
    p.timer = setTimeout(() => keep(a, k), HOLD);
  }
};
const opened = (att, id, code) => {
  if (id < 0x80000000 || att.chans.has(id)) return;
  if (code === CONTROL) control(att, id);
  else if (code === ACP) acp(att, id);
  else send(att, id, 2, Buffer.alloc(0));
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
  for (const conn of clients) {
    for (const up of [...conn.ups.values()]) if (up.att !== att && up.inflight.size === 0) upShut(up);
    flush(conn);
  }
  announce();
};

let ready = null;
const attach = (sock) => {
  const att = { sock, chans: new Map(), paused: [] };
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
      const payload = Buffer.from(buf.subarray(9, 9 + len));
      buf = buf.subarray(9 + len);
      if (kind === 3) { said(att, payload); continue; }
      if (kind === 0) { opened(att, id, payload[0]); continue; }
      const ch = att.chans.get(id);
      if (!ch) continue;
      if (kind === 1) ch.data(payload);
      else if (kind === 2) { att.chans.delete(id); ch.close(true); }
    }
  });
  sock.on('close', () => {
    atts.delete(att);
    if (current === att) { current = null; away = Date.now(); }
    const open = [...att.chans.values()];
    att.chans.clear();
    for (const ch of open) ch.close(false);
  });
  ready.then(() => { if (!sock.destroyed) hello(att); });
};

const listen = (spec) => new Promise((resolve) => {
  const [code, name, kind] = spec.split(':');
  const p = path.join(dir, name);
  try { fs.unlinkSync(p); } catch (e) {}
  const n = parseInt(code, 10);
  const srv = net.createServer(kind === 'jsonrpc' ? jsonrpc(n) : accept(n));
  srv.on('error', (e) => fail(p + ': ' + e.message));
  srv.listen(p, () => { fs.chmodSync(p, 0o600); resolve(); });
});

// Its agents go with it, and their turns' markers; a lease outlives it,
// for the host after it to carry on.
process.on('SIGTERM', () => {
  for (const a of agents.values()) { turnEnd(a); try { process.kill(-a.proc.pid, 'SIGTERM'); } catch (e) {} }
  process.exit(0);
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
  restoreLeases();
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
        host_program(version),
        environment::container_channel_dir(env)
            .display()
            .to_string(),
        // The agent's MCP, terminated by the host so it outlives an
        // attachment; the others piped as they come.
        format!("{}:mcp.sock:jsonrpc", Service::Mcp.code()),
        format!("{}:auth.sock", Service::Auth.code()),
        format!("{}:tasks.sock", Service::Tasks.code()),
        format!("hold:{}", hold.as_millis()),
    ])
}

/// The host's program at protocol `version`, its constants filled in.
fn host_program(version: u32) -> String {
    use taste_core::agent_host::{KEEP_AWAKE_TOOL, RELEASE_TOOL};
    use taste_core::busy;
    HOST.replace("@ACP2@", ACP2)
        .replace("@VERSION@", &version.to_string())
        .replace("@BUSYDIR@", busy::CONTAINER_DIR)
        .replace("@BUSYTTL@", &busy::TTL_SECS.to_string())
        .replace("@BUSYREFRESH@", &busy::REFRESH_SECS.to_string())
        .replace("@LEASEMAX@", &busy::LEASE_MAX_MINUTES.to_string())
        .replace("@REASONMAX@", &busy::REASON_MAX.to_string())
        .replace("@TURNPREFIX@", busy::TURN_PREFIX)
        .replace("@LEASEPREFIX@", busy::LEASE_PREFIX)
        .replace("@KEEPTOOL@", KEEP_AWAKE_TOOL)
        .replace("@RELEASETOOL@", RELEASE_TOOL)
}

/// ACP v2 behind a v1 face: the host's bridge for an agent started with
/// `CLAUDE_AGENT_ACP_PROTOCOL=v2`, in a file of its own so it reads and is
/// tested as the JavaScript it is (`acp2_test.js`).
const ACP2: &str = include_str!("acp2.js");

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
      cut: !!run.exit.cut, adhoc: run.meta.adhoc || undefined, text: tailOf(run.dir) }) + '\n');
  };
  one();
  return;
}
// `--taste-forget NAME`: the IDE's Remove on an ad hoc run's row — its
// journal goes, so no later attach tells of it again. Only an ad hoc run
// that has ended: a task's runs, and anything still going, stay.
if (args[0] === '--taste-forget') {
  let entries = [];
  try { entries = fs.readdirSync(JOURNAL); } catch (e) {}
  for (const e of entries) {
    const d = path.join(JOURNAL, e);
    const m = readJson(path.join(d, 'meta.json'));
    if (m && m.name === args[1] && m.adhoc && fs.existsSync(path.join(d, 'exit'))) {
      try { fs.rmSync(d, { recursive: true, force: true }); } catch (e) {}
    }
  }
  return;
}
// `--taste-run ID DESCRIPTION COMMAND` and `--taste-watch ID DESCRIPTION
// OUTPUT [WAIT]`: a run that is no task of the Taskfile's, put on the user's
// Tasks list by an agent (`taste_core::tasks::Adhoc`), shaped as Claude
// Code's background commands and Monitor are. The first runs COMMAND in bash
// (sh where the container has none) as the run. The second watches work already going: OUTPUT's stdout and
// stderr are the run's output, and its exit ends the run — or, given WAIT,
// WAIT exiting does, with its exit status, and OUTPUT is ended a second
// after, since a log's `tail -f` never ends on its own. Both are journaled,
// reported, kept awake, and stopped as a task's run is; a watch's stop
// ends the watching, not the work.
//
// A watch may also say when it is over by what OUTPUT prints: `--until=RE`
// ends it finished (exit 0) at the first line matching the JavaScript
// regular expression RE, and `--failed-if=RE` ends it failed (exit 1), that
// one checked first on a line both match. They are FLAGS between
// `--taste-watch` and the id, taken off before the positionals are counted,
// rather than more positionals (an optional WAIT already makes the count
// vary, so a third and fourth optional would be guessed at from the count)
// or environment variables (the board starts the wrapper through an exec
// that carries arguments and no environment of its own). An id never starts
// with `-` (`taste_core::tasks::adhoc_name_ok`), so a flag cannot be
// mistaken for one, and the id comes first among the positionals, so
// nothing a description or a command says can be mistaken for a flag.
const watchFlags = {};
if (args[0] === '--taste-watch') {
  let m;
  while ((m = /^--(until|failed-if)=([^]*)$/.exec(args[1] || ''))) {
    watchFlags[m[1] === 'until' ? 'until' : 'failed_if'] = m[2];
    args.splice(1, 1);
  }
}
let adhoc = null;
if (args[0] === '--taste-run' && args.length === 4) {
  adhoc = { command: args[3], description: args[2] };
} else if (args[0] === '--taste-watch' && (args.length === 4 || args.length === 5)) {
  adhoc = { output: args[3], description: args[2] };
  if (args.length === 5) adhoc.wait = args[4];
  Object.assign(adhoc, watchFlags);
} else if (args[0] === '--taste-run' || args[0] === '--taste-watch') {
  process.stderr.write('task: ' + args[0] + ' takes an id, a description, and ' +
    (args[0] === '--taste-run' ? 'a command' : 'one or two commands') + '\n');
  process.exit(2);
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
const real = adhoc ? null : (find('task') || find('go-task') || ide());
if (!adhoc && !real) {
  process.stderr.write('task: Task is not installed in this environment\n');
  process.exit(127);
}
const meta = new Set(['--list', '-l', '--list-all', '-a', '--version', '--help', '-h', '--init', '-i',
  '--summary', '--completion', '--status', '--dry', '-n', '--json', '--experiments']);
let name = adhoc ? args[1] : 'default';
for (const a of adhoc ? [] : args) {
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
    if (m && m.name === name && !m.adhoc === !adhoc && fs.existsSync(path.join(d, 'exit'))) {
      try { fs.rmSync(d, { recursive: true, force: true }); } catch (e) {}
    }
  }
  fs.writeFileSync(path.join(dir, 'meta.json'), JSON.stringify(
    { name, args: adhoc ? [] : args, origin, started, adhoc: adhoc || undefined }));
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
    const what = adhoc ? (adhoc.output ? 'watching ' : 'running ') : 'task ';
    fs.writeFileSync(busyFile, until + ' ' + what + name + ' (' + origin + ')\n');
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
    if (!ended) setTimeout(() => connect({ ev: 'resume', name, args: adhoc ? [] : args, origin,
      started, adhoc: adhoc || undefined, text: tailOf(dir) }), 2000).unref();
  });
  c.on('data', (d) => {
    if (!child || stopping || !d.toString().includes('stop')) return;
    stopping = true;
    signalMarked('SIGINT');
    setTimeout(() => signalMarked('SIGKILL'), 5000).unref();
  });
};
let stopping = false;
connect({ ev: 'start', name, args: adhoc ? [] : args, origin, adhoc: adhoc || undefined });
const env = Object.assign({}, process.env, { TASTE_TASK_RUN: mark });
// Colour when there is a terminal to show it, and when the IDE is the one
// showing the output: its task tab draws it.
if (process.stdout.isTTY || origin === 'board' || origin === 'agent') {
  env.FORCE_COLOR = env.FORCE_COLOR || '1';
  env.CLICOLOR_FORCE = env.CLICOLOR_FORCE || '1';
}
// An ad hoc run's input is nobody's: it is started detached, by the IDE.
const input = adhoc ? 'ignore' : 'inherit';
// A watch's OUTPUT, in a process group of its own so its end reaches
// whatever its shell started (`tail -f` under `sh -c`).
let feed = null;
// A pattern that is not a regular expression is no reason to run the watch:
// the run is made to fail at once with the engine's own message as its
// output, which the agent reads as it reads any run's (`task_output`). The
// IDE does not check them first, because it would be checking a JavaScript
// pattern with Rust's engine, whose syntax differs (lookahead, named
// groups) and would refuse patterns this one accepts.
const rx = {};
let badPattern = null;
if (adhoc && adhoc.output) {
  for (const key of ['until', 'failed_if']) {
    if (adhoc[key] === undefined) continue;
    try { rx[key] = new RegExp(adhoc[key]); } catch (e) {
      badPattern = 'task: ' + (key === 'until' ? 'until' : 'failed_if') + ' is not a regular expression: ' + e.message;
    }
  }
}
const ruled = !!(rx.until || rx.failed_if);
// The code a matching line ended the watch with, once one has.
let verdict = null;
// An agent's command line runs in bash when the container has it, as
// ide_exec's foreground lines do, so `${PIPESTATUS[@]}` means the same in
// either; sh otherwise.
const shell = adhoc ? (find('bash') || 'sh') : null;
if (badPattern) {
  child = spawn(shell, ['-c', 'echo "$1" >&2; exit 2', 'sh', badPattern], { stdio: ['ignore', 'pipe', 'pipe'], env });
} else if (adhoc && adhoc.command) {
  child = spawn(shell, ['-c', adhoc.command], { stdio: [input, 'pipe', 'pipe'], env });
} else if (adhoc && adhoc.wait) {
  feed = spawn(shell, ['-c', adhoc.output], { stdio: ['ignore', 'pipe', 'pipe'], env, detached: true });
  feed.on('error', () => {});
  child = spawn(shell, ['-c', adhoc.wait], { stdio: ['ignore', 'pipe', 'pipe'], env });
} else if (adhoc) {
  // In a group of its own when a line may end it, so that end reaches what
  // its shell started, as the WAIT form's does.
  child = spawn(shell, ['-c', adhoc.output], { stdio: ['ignore', 'pipe', 'pipe'], env, detached: ruled });
} else {
  child = spawn(real, args, { stdio: [input, 'pipe', 'pipe'], env });
}
// The process whose lines `until` and `failed_if` read: the watched work's
// output, which is `feed` when a WAIT command ends the run and the command
// itself otherwise.
const watched = ruled ? (feed || child) : null;
const ansi = /\x1b(?:\[[0-9;?]*[ -\/]*[@-~]|\][^\x07]*(?:\x07|\x1b\\))/g;
// A line read: the run ends at the first one a rule matches, the process
// group of the watched output ended and the run's exit the rule's. Held
// here, in the wrapper, so it holds while no IDE is listening.
const judge = (line) => {
  if (verdict !== null) return;
  const plain = line.replace(ansi, '').replace(/\r$/, '');
  if (rx.failed_if && rx.failed_if.test(plain)) verdict = 1;
  else if (rx.until && rx.until.test(plain)) verdict = 0;
  else return;
  const end = (sig) => { try { process.kill(-watched.pid, sig); } catch (e) {} };
  end('SIGTERM');
  setTimeout(() => end('SIGKILL'), 3000).unref();
  // With a WAIT command, it is what the run is waiting on: ended too.
  if (watched !== child) child.kill('SIGTERM');
};
for (const p of feed ? [feed, child] : [child]) {
  for (const [from, to] of [[p.stdout, process.stdout], [p.stderr, process.stderr]]) {
    const text = new StringDecoder('utf8');
    let partial = '';
    const lines = (chunk, last) => {
      if (p !== watched) return;
      partial += chunk;
      const parts = partial.split('\n');
      partial = last ? '' : parts.pop();
      for (const line of last ? parts.filter((l) => l !== '') : parts) judge(line);
    };
    from.on('data', (d) => {
      to.write(d); keep(d);
      const t = text.write(d);
      send({ ev: 'out', text: t });
      lines(t, false);
    });
    from.on('end', () => lines(text.end(), true));
  }
}
// The watched work over: OUTPUT is given a second for its last lines, then
// ended, and the run ends once it has gone (or two seconds after that).
const quiet = (then) => {
  if (!feed || feed.exitCode !== null || feed.signalCode !== null) { then(); return; }
  let once = false;
  const go = () => { if (!once) { once = true; then(); } };
  feed.on('close', go);
  setTimeout(() => { try { process.kill(-feed.pid, 'SIGTERM'); } catch (e) {} }, 1000);
  setTimeout(go, 3000);
};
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
child.on('close', (code, signal) => quiet(() => {
  if (verdict !== null) { code = verdict; signal = null; }
  finish(code == null ? null : code);
  const done = () => process.exit(code == null ? 128 + (require('os').constants.signals[signal] || 1) : code);
  if (conn) conn.end(done); else done();
}));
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
    /// Frames to the host, for the streams this IDE opens.
    writes: mpsc::Sender<Vec<u8>>,
    /// Those streams' IDE ends, handed to the read loop before their
    /// `Open` is sent, so nothing the host says on one can arrive first.
    opened: mpsc::UnboundedSender<(u32, tokio::io::WriteHalf<ChannelStream>)>,
    next_open: std::sync::atomic::AtomicU32,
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

/// The attachment's tasks, ended with it. Not aborted at once: the bridge
/// is killed first (`ChildGuard`, dropped before this), and the read loop
/// reading its end is what hangs up every stream that rode it — an MCP
/// server's, a session's — so each sees its end rather than waiting for
/// ever on a stream nobody will write to again. Aborted only if that has
/// not happened within a few seconds.
struct AbortOnDrop(Vec<tokio::task::JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        let handles = std::mem::take(&mut self.0);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    for handle in handles {
                        handle.abort();
                    }
                });
            }
            Err(_) => {
                for handle in handles {
                    handle.abort();
                }
            }
        }
    }
}

/// How the channel's commands reach the container: `podman exec` against
/// the substrate it lives on, or, for the tests of the host itself and of
/// the sessions that speak to it, this machine with no container at all.
#[derive(Clone)]
enum Launch {
    Podman {
        container: String,
        user: Option<String>,
        substrate: Box<crate::substrate::Substrate>,
    },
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
            Launch::Here if detached => {
                let mut command = tokio::process::Command::new("sh");
                command
                    .args(["-c", "\"$@\" </dev/null >/dev/null 2>&1 &", "sh"])
                    .args(argv);
                command
            }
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
    /// has: the bridge ending is the host gone. `Ok(false)` is a host that
    /// would not, since connections are open through it.
    async fn retire(mut self) -> Result<bool> {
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
            Ok(Ok(None)) => Ok(true),
            Ok(Ok(Some(_))) => Ok(false),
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
        let (opened_tx, opened_rx) = mpsc::unbounded_channel();
        let writer = tokio::spawn(write_loop(self.stdin, writes_rx));
        let pump = tokio::spawn(read_loop(
            self.stdout,
            self.rest,
            env.clone(),
            services,
            writes_tx.clone(),
            opened_rx,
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
            writes: writes_tx,
            opened: opened_tx,
            next_open: std::sync::atomic::AtomicU32::new(IDE_CHANNELS),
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

    /// Open a stream of the IDE's own on the host — an agent's ACP or the
    /// host's control stream — on this attachment.
    pub async fn open_stream(&self, service: Service) -> Result<ChannelStream> {
        if !matches!(service, Service::Acp | Service::Control) {
            bail!(
                "the IDE opens only an agent's streams on the host, not {}",
                service.name()
            );
        }
        if !self.alive() {
            bail!(
                "environment {}'s attachment to its agent host has ended",
                self.env
            );
        }
        let channel = self.next_open.fetch_add(1, Ordering::SeqCst);
        let (ours, theirs) = tokio::io::duplex(CHANNEL_BUFFER);
        let (read_half, write_half) = tokio::io::split(ours);
        self.opened
            .send((channel, write_half))
            .map_err(|_| anyhow::anyhow!("environment {}'s attachment has ended", self.env))?;
        // Ended between the check and the send: the read loop may have
        // drained what it had before this arrived, and nobody would hang
        // the stream up.
        if !self.alive() {
            bail!(
                "environment {}'s attachment to its agent host has ended",
                self.env
            );
        }
        self.writes
            .send(Frame::Open { channel, service }.encode())
            .await
            .map_err(|_| anyhow::anyhow!("environment {}'s attachment has ended", self.env))?;
        tokio::spawn(client_bound(channel, read_half, self.writes.clone()));
        Ok(theirs)
    }

    /// This attachment as a [`taste_core::agent_host::HostLink`], for as
    /// long as it lives: a session whose stream it was finds it gone
    /// rather than keeping it.
    pub fn link(self: &Arc<Self>) -> Arc<dyn taste_core::agent_host::HostLink> {
        Arc::new(ChannelLink(Arc::downgrade(self)))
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

    /// [`Self::start`] on this machine, with no container: the host and its
    /// bridge run on the `node` the tests run with, under
    /// [`environment::container_channel_dir`] here. For the tests of the
    /// sessions that speak to a host (`taste_acp`), which have no podman of
    /// their own to ask; never the IDE's, whose agents run in a VM.
    #[doc(hidden)]
    pub async fn start_here_for_tests(
        env: EnvironmentId,
        services: Arc<dyn ChannelServices>,
    ) -> Result<Arc<Self>> {
        Self::start_via(env, &Launch::Here, "node", host_command, services).await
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
        let mut deadline = tokio::time::Instant::now() + READY_TIMEOUT;
        let mut started = false;
        let mut replaced = false;
        // The host this IDE retired or ended, by its pid: found again, it
        // is still on its way out, not a successor of the old protocol.
        let mut retired: Option<u32> = None;
        let mut waiting: Option<tokio::time::Instant> = None;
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
                        let pid = found.hello.pid;
                        if !found.retire().await? {
                            // Connections keep it — an idle agent's own,
                            // a task's report — and no turn: it is ended,
                            // and what used it comes back through ours.
                            tracing::info!(
                                "environment {env}: its agent host (pid {pid}) is in use but \
                                 between turns; ending it"
                            );
                            let _ = launch
                                .command(false, end_host(pid))
                                .stdin(Stdio::null())
                                .output()
                                .await;
                        }
                        replaced = true;
                        retired = Some(pid);
                        started = false;
                        deadline = tokio::time::Instant::now() + READY_TIMEOUT;
                    }
                    // The host it ended, still answering on a loaded machine:
                    // looked for again until it has gone, or the deadline.
                    Meeting::Replace if retired == Some(found.hello.pid) => {
                        drop(found);
                        if tokio::time::Instant::now() >= deadline {
                            bail!("the agent host it replaced has not gone");
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Meeting::Replace => bail!(
                        "the agent host was replaced and its successor still speaks protocol {}",
                        found.hello.v
                    ),
                    Meeting::Wait(why) => {
                        drop(found);
                        let since = *waiting.get_or_insert_with(tokio::time::Instant::now);
                        if since.elapsed() >= SKEW_PATIENCE {
                            bail!("{why}; it has run for {SKEW_PATIENCE:?} since this IDE came");
                        }
                        tracing::info!("environment {env}: {why}; waiting");
                        tokio::time::sleep(skew_poll()).await;
                        deadline = tokio::time::Instant::now() + READY_TIMEOUT;
                    }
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

/// How long an IDE that finds an agent host of another protocol in a turn
/// waits for the turn to end before giving up on the environment's channel.
const SKEW_PATIENCE: Duration = Duration::from_secs(15 * 60);

/// How often it looks again meanwhile.
fn skew_poll() -> Duration {
    if cfg!(test) {
        Duration::from_millis(200)
    } else {
        Duration::from_secs(5)
    }
}

/// End the host whose pid is `pid`, in its container: SIGTERM, which takes
/// a current host's agents with it and ends an older one outright.
fn end_host(pid: u32) -> Vec<String> {
    vec![
        "sh".into(),
        "-c".into(),
        "kill \"$1\"".into(),
        "taste-ide".into(),
        pid.to_string(),
    ]
}

/// An attachment as a [`taste_core::agent_host::HostLink`].
struct ChannelLink(std::sync::Weak<EnvChannel>);

impl taste_core::agent_host::HostLink for ChannelLink {
    fn open(
        &self,
        service: taste_core::agent_host::HostService,
    ) -> taste_core::agent_host::Opening {
        let channel = self.0.upgrade();
        Box::pin(async move {
            let channel = channel.context("the attachment to the agent host has ended")?;
            channel.open_stream(service.into()).await
        })
    }
}

impl From<taste_core::agent_host::HostService> for Service {
    fn from(service: taste_core::agent_host::HostService) -> Self {
        match service {
            taste_core::agent_host::HostService::Acp => Service::Acp,
            taste_core::agent_host::HostService::Control => Service::Control,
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
    mut opened: mpsc::UnboundedReceiver<(u32, tokio::io::WriteHalf<ChannelStream>)>,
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
            // The streams this IDE opened, before anything the host says on
            // them: each is handed over before its `Open` goes out.
            while let Ok((channel, write_half)) = opened.try_recv() {
                open.insert(channel, write_half);
            }
            match frame {
                Frame::Open { channel, service } => {
                    // The agent's streams are the IDE's to open; one the
                    // container asks for is refused, as an unknown would be.
                    let ours = matches!(service, Service::Acp | Service::Control);
                    if ours || channel >= IDE_CHANNELS || !services.serves(service) {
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
    while let Ok((channel, write_half)) = opened.try_recv() {
        open.insert(channel, write_half);
    }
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
            let (_opened, opened) = mpsc::unbounded_channel();
            let looping = tokio::spawn(read_loop(
                ide,
                Vec::new(),
                EnvironmentId::primary(),
                kept.clone(),
                writes,
                opened,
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

    /// An agent's ad hoc runs through the same reporter: `--taste-run` runs
    /// its command as the run and says it is ad hoc; `--taste-watch` takes
    /// its output from one command and its end, and exit status, from the
    /// other, ending the first; the journal tells of both at an attach; and
    /// `--taste-forget` removes an ended one's journal, a task's left alone.
    #[test]
    fn an_adhoc_run_and_a_watch_are_reported_as_themselves() {
        use std::io::BufRead;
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
        let log = dir.path().join("work.log");
        std::fs::write(&log, "compiling\n").unwrap();
        let wrapper = |args: &[&str]| {
            let mut command = std::process::Command::new("node");
            command
                .arg(&reporter)
                .arg(&sock)
                .args(args)
                .env("TASTE_TASK_JOURNAL", &journal)
                .env("TASTE_TASK_BUSY", &busy)
                .env("TASTE_TASK_ORIGIN", "agent")
                .env("PATH", "/usr/bin:/bin")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            command
        };
        let listener = UnixListener::bind(&sock).unwrap();
        let accept = || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            std::io::BufReader::new(stream)
        };
        let events = |conn: &mut std::io::BufReader<std::os::unix::net::UnixStream>| {
            let mut all = Vec::new();
            loop {
                let mut line = String::new();
                if conn.read_line(&mut line).unwrap_or(0) == 0 {
                    return all;
                }
                let event: serde_json::Value = serde_json::from_str(&line).unwrap();
                let last = event["ev"] == "exit";
                all.push(event);
                if last {
                    return all;
                }
            }
        };
        let said = |all: &[serde_json::Value]| -> String {
            all.iter()
                .filter(|e| e["ev"] == "out")
                .filter_map(|e| e["text"].as_str())
                .collect()
        };

        let mut run = wrapper(&["--taste-run", "b1", "Build it", "echo built; exit 3"])
            .spawn()
            .unwrap();
        let all = events(&mut accept());
        assert_eq!(all[0]["ev"], "start");
        assert_eq!(all[0]["name"], "b1");
        assert_eq!(all[0]["adhoc"]["command"], "echo built; exit 3");
        assert_eq!(all[0]["adhoc"]["description"], "Build it");
        assert!(said(&all).contains("built"), "{all:?}");
        assert_eq!(all.last().unwrap()["code"], 3);
        assert_eq!(run.wait().unwrap().code(), Some(3));

        // A background line runs in bash where there is one, as a
        // foreground ide_exec line does, so a pipe's stages are readable.
        let mut piped = wrapper(&[
            "--taste-run",
            "p1",
            "Pipe it",
            "false | true; echo \"pipe ${PIPESTATUS[*]}\"",
        ])
        .spawn()
        .unwrap();
        let all = events(&mut accept());
        if std::path::Path::new("/usr/bin/bash").exists() {
            assert!(said(&all).contains("pipe 1 0"), "{all:?}");
        }
        assert!(piped.wait().unwrap().success());

        // The watch: a log followed for good, and the work's end a second on.
        let started = std::time::Instant::now();
        let follow = format!("tail -n +1 -f {}", log.display());
        let mut watch = wrapper(&[
            "--taste-watch",
            "w1",
            "Watch it",
            &follow,
            "sleep 1; exit 0",
        ])
        .spawn()
        .unwrap();
        let all = events(&mut accept());
        assert_eq!(all[0]["adhoc"]["output"], follow.as_str());
        assert_eq!(all[0]["adhoc"]["wait"], "sleep 1; exit 0");
        assert!(said(&all).contains("compiling"), "{all:?}");
        assert_eq!(all.last().unwrap()["code"], 0);
        assert!(watch.wait().unwrap().success());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(8),
            "the watch outlived its work: {:?}",
            started.elapsed()
        );
        let tails = std::process::Command::new("pgrep")
            .args(["-f", &format!("tail -n \\+1 -f {}", log.display())])
            .output();
        if let Ok(tails) = tails {
            assert!(tails.stdout.is_empty(), "its tail -f was left running");
        }

        // Monitor's shape: one command, whose exit ends the watch.
        let mut follow_only = wrapper(&["--taste-watch", "m1", "Follow it", "echo seen; exit 4"])
            .spawn()
            .unwrap();
        let all = events(&mut accept());
        assert!(all[0]["adhoc"]["wait"].is_null(), "{all:?}");
        assert!(said(&all).contains("seen"), "{all:?}");
        assert_eq!(all.last().unwrap()["code"], 4);
        assert_eq!(follow_only.wait().unwrap().code(), Some(4));

        // A line that ends the watch, while its command would run for ever:
        // `--until` ends it finished at `step 3`, `--failed-if` failed, and
        // the one checked first wins a line both match. Each is bounded, so
        // a rule that never fired fails the test rather than hanging it.
        let reap = |child: &mut std::process::Child| -> Option<i32> {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    return status.code();
                }
                if std::time::Instant::now() > deadline {
                    let _ = child.kill();
                    panic!("the watch did not end on its line");
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        let forever = r#"i=0; while true; do i=$((i+1)); echo "step $i"; sleep 0.2; done"#;
        let mut until = wrapper(&[
            "--taste-watch",
            "--until=step 3",
            "u1",
            "Count to three",
            forever,
        ])
        .spawn()
        .unwrap();
        let all = events(&mut accept());
        assert_eq!(all[0]["adhoc"]["until"], "step 3", "{all:?}");
        assert!(all[0]["adhoc"]["failed_if"].is_null(), "{all:?}");
        assert_eq!(all[0]["adhoc"]["output"], forever, "{all:?}");
        assert!(said(&all).contains("step 3"), "{all:?}");
        assert_eq!(all.last().unwrap()["ev"], "exit", "{all:?}");
        assert_eq!(all.last().unwrap()["code"], 0, "{all:?}");
        assert_eq!(reap(&mut until), Some(0));
        let loops = std::process::Command::new("pgrep")
            .args(["-f", "step \\$i"])
            .output();
        if let Ok(loops) = loops {
            assert!(loops.stdout.is_empty(), "its loop was left running");
        }

        let mut failed = wrapper(&[
            "--taste-watch",
            "--until=step 5",
            "--failed-if=step [23]$",
            "f1",
            "Fail at two",
            forever,
        ])
        .spawn()
        .unwrap();
        let all = events(&mut accept());
        assert_eq!(all[0]["adhoc"]["failed_if"], "step [23]$", "{all:?}");
        assert_eq!(all.last().unwrap()["code"], 1, "{all:?}");
        assert!(!said(&all).contains("step 4"), "{all:?}");
        assert_eq!(reap(&mut failed), Some(1));

        // A pattern JavaScript cannot read is a run that failed at once,
        // saying so, with nothing started.
        let mut bad = wrapper(&["--taste-watch", "--until=(", "x1", "Bad rule", forever])
            .spawn()
            .unwrap();
        let all = events(&mut accept());
        assert!(
            said(&all).contains("until is not a regular expression"),
            "{all:?}"
        );
        assert_eq!(all.last().unwrap()["code"], 2, "{all:?}");
        assert_eq!(reap(&mut bad), Some(2));

        // A task's run beside them, ended, for --taste-forget to leave.
        let task = journal.join("999999-2");
        std::fs::create_dir_all(&task).unwrap();
        std::fs::write(
            task.join("meta.json"),
            r#"{"name":"b1","args":["b1"],"origin":"terminal","started":1}"#,
        )
        .unwrap();
        std::fs::write(task.join("exit"), r#"{"code":0}"#).unwrap();
        let mut announce = wrapper(&["--taste-announce"]).spawn().unwrap();
        let mut told = Vec::new();
        for _ in 0..7 {
            let mut conn = accept();
            let mut line = String::new();
            conn.read_line(&mut line).unwrap();
            told.push(serde_json::from_str::<serde_json::Value>(&line).unwrap());
        }
        assert!(announce.wait().unwrap().success());
        // One per name: the newer b1 (the ad hoc one), the piped run, and
        // the watches, the ruled ones and the one that failed to start among
        // them.
        let deploy = told.iter().find(|t| t["name"] == "w1").unwrap();
        assert_eq!(deploy["adhoc"]["wait"], "sleep 1; exit 0", "{told:?}");
        let build = told.iter().find(|t| t["name"] == "b1").unwrap();
        assert_eq!(build["adhoc"]["command"], "echo built; exit 3", "{told:?}");
        assert!(told.iter().any(|t| t["name"] == "p1"), "{told:?}");
        for name in ["u1", "f1", "x1"] {
            assert!(told.iter().any(|t| t["name"] == name), "{name}: {told:?}");
        }
        let counted = told.iter().find(|t| t["name"] == "u1").unwrap();
        assert_eq!(counted["adhoc"]["until"], "step 3", "{told:?}");

        let journaled = |name: &str, adhoc: bool| {
            std::fs::read_dir(&journal)
                .unwrap()
                .flatten()
                .filter_map(|e| std::fs::read_to_string(e.path().join("meta.json")).ok())
                .filter_map(|m| serde_json::from_str::<serde_json::Value>(&m).ok())
                .filter(|m| m["name"] == name && m["adhoc"].is_object() == adhoc)
                .count()
        };
        assert_eq!(journaled("b1", true), 1);
        assert!(wrapper(&["--taste-forget", "b1"])
            .status()
            .unwrap()
            .success());
        assert_eq!(journaled("b1", true), 0, "the ad hoc run's journal went");
        assert_eq!(journaled("b1", false), 1, "the task's run stayed");
        assert_eq!(journaled("w1", true), 1);
    }

    /// Whether node is where the tests run; the host's tests are skipped
    /// where it is not.
    fn node_here() -> bool {
        std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
    }

    /// The IDE's end of a channel, small enough to read: an MCP server that
    /// answers every request with which attachment it is (`slow` after
    /// 600ms, and `reroute` handed on by attachment A) and counts the `initialize`s it is given, the auth proxy's
    /// 401, and the task reports kept.
    struct Echo {
        label: &'static str,
        tasks: Arc<Mutex<String>>,
        inits: Arc<Mutex<u32>>,
    }

    impl Echo {
        fn new(label: &'static str) -> Arc<Self> {
            Arc::new(Self {
                label,
                tasks: Arc::default(),
                inits: Arc::default(),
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
            let inits = self.inits.clone();
            tokio::spawn(async move {
                let (read, write) = tokio::io::split(stream);
                let write = Arc::new(tokio::sync::Mutex::new(write));
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let reply = match service {
                        Service::Mcp => {
                            let Ok(m) = serde_json::from_str::<serde_json::Value>(&line) else {
                                continue;
                            };
                            let (Some(method), Some(id)) = (m["method"].as_str(), m.get("id"))
                            else {
                                continue;
                            };
                            if method == "initialize" {
                                *inits.lock().unwrap() += 1;
                            }
                            let reply = if method == "reroute" && label == "A" {
                                // A client going away, handing it on.
                                serde_json::json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "error": { "code": -32001, "message": "going",
                                        "data": { "reroute": true } },
                                })
                            } else {
                                serde_json::json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "result": { "by": label, "method": method },
                                })
                            };
                            if method == "slow" {
                                let write = write.clone();
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_millis(600)).await;
                                    let _ = write
                                        .lock()
                                        .await
                                        .write_all(format!("{reply}\n").as_bytes())
                                        .await;
                                });
                                continue;
                            }
                            format!("{reply}\n")
                        }
                        Service::Auth if line.is_empty() => {
                            "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n".into()
                        }
                        Service::Auth | Service::Acp | Service::Control => continue,
                        Service::Tasks => {
                            tasks.lock().unwrap().push_str(&format!("{line}\n"));
                            continue;
                        }
                    };
                    if write
                        .lock()
                        .await
                        .write_all(reply.as_bytes())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
    }

    /// A host that holds a connection for less than a second, so a test
    /// can watch the hold run out, and writes its busy markers into
    /// [`test_busy`] rather than the machine's `/tmp/taste-busy`.
    fn quick_host(env: &EnvironmentId, node: &str) -> Vec<String> {
        let mut argv = host_argv(env, node, Duration::from_millis(800), HOST_PROTOCOL);
        argv.push(format!("busy:{}", test_busy(env).display()));
        argv
    }

    /// Where a [`quick_host`] writes its busy markers.
    fn test_busy(env: &EnvironmentId) -> std::path::PathBuf {
        environment::container_channel_dir(env).join("busy")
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

    /// One JSON-RPC line to the MCP socket, and the line that answers it.
    async fn say(stream: &mut tokio::net::UnixStream, line: serde_json::Value) {
        stream
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
    }

    /// The next line on an MCP connection, parsed — `None` when it ends.
    async fn heard(reader: &mut tokio::net::UnixStream) -> Option<serde_json::Value> {
        let mut got = Vec::new();
        let mut byte = [0u8; 1];
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match reader.read(&mut byte).await {
                    Ok(0) | Err(_) => return None,
                    Ok(_) if byte[0] == b'\n' => return serde_json::from_slice(&got).ok(),
                    Ok(_) => got.push(byte[0]),
                }
            }
        })
        .await
        .expect("an answer or the end within 5s")
    }

    fn request(id: u64, method: &str) -> serde_json::Value {
        serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": {} })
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

    /// The boot clock, as the host reads it and the guest compares with.
    fn boot_secs() -> u64 {
        std::fs::read_to_string("/proc/uptime")
            .unwrap()
            .split('.')
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }

    /// A busy marker's `until` and reason, if it is there.
    fn marker(env: &EnvironmentId, name: &str) -> Option<(u64, String)> {
        let line = std::fs::read_to_string(test_busy(env).join(name)).ok()?;
        let (until, reason) = line.trim_end().split_once(' ')?;
        Some((until.parse().ok()?, reason.to_string()))
    }

    /// One lease tool call on an MCP connection, as the agent makes it, and
    /// what the tool said.
    async fn lease_call(
        agent: &mut tokio::net::UnixStream,
        id: u64,
        name: &str,
        arguments: serde_json::Value,
    ) -> serde_json::Value {
        say(
            agent,
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}}),
        )
        .await;
        let answer = heard(agent).await.expect("an answer");
        assert_eq!(answer["id"], id, "{answer}");
        let text = answer["result"]["content"][0]["text"].as_str().unwrap();
        let mut said: serde_json::Value = serde_json::from_str(text).unwrap();
        said["isError"] = answer["result"]["isError"].clone();
        said
    }

    /// What keeps a VM up, as the host writes it (`taste_core::busy`): a
    /// marker while an agent's turn runs, its reason the prompt's start and
    /// its until a refresh's length ahead on the boot clock, gone when the
    /// turn ends; and a keep-awake lease, taken and released through the
    /// agent's MCP connection with no IDE attached — answered by the host
    /// itself — its marker until the lease's end, capped at the shutdown
    /// policy's ceiling, journaled, and carried on by the host after this
    /// one, which ends a lease the journal says ran out. A permission card
    /// for a lease tool, asked with nobody there, is answered yes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_and_a_lease_keep_the_vm_up_with_nobody_attached() {
        use taste_core::agent_host::{KEEP_AWAKE_TOOL, RELEASE_TOOL};
        use taste_core::busy::{LEASE_MAX_MINUTES, LEASE_PREFIX, TTL_SECS, TURN_PREFIX};
        if !node_here() {
            println!("no node here — skipped");
            return;
        }
        let env = fresh("lease");
        let attach = || {
            EnvChannel::start_via(
                env.clone(),
                &Launch::Here,
                "node",
                quick_host,
                Echo::new("B"),
            )
        };
        let a = attach().await.unwrap();
        let pid = a.host_pid();
        let mcp = a.paths().mcp.clone();
        start_agent(&a, "chat").await;
        let (mut acp, _) = attach_agent(&a, "chat", 0).await;
        let session = begin(&mut acp).await;
        let turn = format!("{TURN_PREFIX}chat");
        assert!(marker(&env, &turn).is_none(), "no turn, no marker");
        acp.send(prompt(3, &session, "/slow 6 150\nand more")).await;
        acp.until(|l| text_of(l).is_some()).await;
        let (until, reason) = marker(&env, &turn).expect("a marker while the turn runs");
        assert_eq!(reason, "agent turn: /slow 6 150 and more");
        let now = boot_secs();
        assert!(
            until > now && until <= now + TTL_SECS + 1,
            "{until} against {now}"
        );
        acp.until(|l| l["msg"]["id"] == 3).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(marker(&env, &turn).is_none(), "gone at the turn's end");

        // Nobody attached: a lease, through the agent's MCP connection,
        // answered at once by the host — no `initialize` first.
        drop(acp);
        drop(a);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let err = environment::container_channel_dir(&env).join("host.err");
        assert!(running(pid), "{:?}", std::fs::read_to_string(&err));
        let mut agent = tokio::net::UnixStream::connect(&mcp).await.unwrap();
        let asked = std::time::Instant::now();
        let kept = lease_call(
            &mut agent,
            1,
            KEEP_AWAKE_TOOL,
            serde_json::json!({"reason": "nightly build; then tests", "minutes": 100000}),
        )
        .await;
        assert!(
            asked.elapsed() < Duration::from_millis(500),
            "answered by the host"
        );
        assert_eq!(kept["isError"], false, "{kept}");
        assert_eq!(kept["lease"], "k1");
        assert_eq!(kept["minutes"], LEASE_MAX_MINUTES, "capped: {kept}");
        assert!(kept["capped"].is_string(), "{kept}");
        let (until, reason) =
            marker(&env, &format!("{LEASE_PREFIX}k1")).expect("the lease's marker");
        assert_eq!(reason, "keep-awake: nightly build then tests");
        let now = boot_secs();
        assert!(until.abs_diff(now + LEASE_MAX_MINUTES * 60) <= 2, "{until}");
        let refused = lease_call(&mut agent, 2, KEEP_AWAKE_TOOL, serde_json::json!({})).await;
        assert_eq!(refused["isError"], true, "{refused}");
        let released = lease_call(&mut agent, 3, RELEASE_TOOL, serde_json::json!({})).await;
        assert_eq!(
            released["released"],
            serde_json::json!(["k1"]),
            "{released}"
        );
        assert!(marker(&env, &format!("{LEASE_PREFIX}k1")).is_none());
        let k2 = lease_call(
            &mut agent,
            4,
            KEEP_AWAKE_TOOL,
            serde_json::json!({"reason": "soak", "minutes": 30}),
        )
        .await;
        assert_eq!(k2["lease"], "k2");

        // A host after this one carries the lease on, and ends one the
        // journal says ran out while it was gone.
        let journal = environment::container_channel_dir(&env).join("leases.journal");
        {
            use std::io::Write;
            let past = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
                - 1000;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&journal)
                .unwrap();
            writeln!(
                file,
                r#"{{"n":9,"at":{past},"op":"keep","lease":"k7","reason":"old","minutes":1,"until":{past}}}"#
            )
            .unwrap();
        }
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&journal).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        drop(agent);
        kill(pid);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let b = attach().await.unwrap();
        assert_ne!(b.host_pid(), pid, "a new host");
        assert!(
            marker(&env, &format!("{LEASE_PREFIX}k2")).is_some(),
            "carried on"
        );
        let mut control = Talk::open(&b, Service::Control).await;
        control
            .send(serde_json::json!({"op": "leases", "after": 0}))
            .await;
        let (_, leases) = control.until(|l| l["ev"] == "leases").await;
        let leases: taste_core::agent_host::ControlEvent = serde_json::from_value(leases).unwrap();
        let taste_core::agent_host::ControlEvent::Leases { active, entries } = leases else {
            panic!("leases");
        };
        assert_eq!(active.len(), 1, "{active:?}");
        assert_eq!(active[0].lease, "k2");
        assert_eq!(active[0].reason, "soak");
        let ops: Vec<(String, taste_core::agent_host::LeaseOp, bool)> = entries
            .iter()
            .map(|e| (e.lease.clone(), e.op, e.attached))
            .collect();
        use taste_core::agent_host::LeaseOp::{Expire, Keep, Release};
        assert_eq!(
            ops,
            [
                ("k1".to_string(), Keep, false),
                ("k1".into(), Release, false),
                ("k2".into(), Keep, false),
                ("k7".into(), Keep, false),
                ("k7".into(), Expire, false),
            ]
        );
        assert_eq!(
            entries.last().unwrap().n,
            10,
            "numbered on from the journal"
        );
        control
            .send(serde_json::json!({"op": "leases", "after": 9}))
            .await;
        let (_, later) = control.until(|l| l["ev"] == "leases").await;
        assert_eq!(later["entries"].as_array().unwrap().len(), 1, "{later}");

        // A lease tool's permission card with nobody there: yes.
        start_agent(&b, "chat").await;
        let (mut acp, _) = attach_agent(&b, "chat", 0).await;
        let session = begin(&mut acp).await;
        acp.send(prompt(5, &session, "/ask mcp__taste-ide__keep_awake"))
            .await;
        let (_, asked) = acp
            .until(|l| l["msg"]["method"] == "session/request_permission")
            .await;
        let have = asked["seq"].as_u64().unwrap();
        drop(acp);
        drop(control);
        drop(b);
        tokio::time::sleep(Duration::from_millis(1400)).await;
        let c = attach().await.unwrap();
        let (mut acp, _) = attach_agent(&c, "chat", have).await;
        let (rest, _) = acp.until(|l| l.get("ended").is_some()).await;
        let said = rest.iter().find_map(text_of).unwrap();
        assert!(said.contains(r#""optionId":"allow""#), "{said}");
        kill(c.host_pid());
        let _ = std::fs::remove_dir_all(environment::container_channel_dir(&env));
    }

    /// The host's routing, with node where the tests run: started once and
    /// found by a second start, the newest attachment taking new work; and
    /// the agent's MCP connection, which the host terminates, outliving
    /// every attachment — each request answered by the attachment current
    /// when it was made, one in flight by the attachment it started on, a
    /// new upstream begun with the client's own `initialize` said again,
    /// one made while none is attached held for the next, refused unrun
    /// past the hold, and one cut by its attachment's end told so. The host
    /// the same process throughout.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_host_routes_to_the_newest_attachment_and_its_mcp_outlives_them() {
        if !node_here() {
            println!("no node here — skipped");
            return;
        }
        let env = fresh("route");
        let start = |echo: Arc<Echo>| {
            EnvChannel::start_via(env.clone(), &Launch::Here, "node", quick_host, echo)
        };
        let (a_echo, b_echo, c_echo) = (Echo::new("A"), Echo::new("B"), Echo::new("C"));
        let a = start(a_echo.clone()).await.expect("the first start");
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
        let mut agent = tokio::net::UnixStream::connect(&mcp).await.unwrap();
        say(&mut agent, request(1, "initialize")).await;
        assert_eq!(heard(&mut agent).await.unwrap()["result"]["by"], "A");
        say(
            &mut agent,
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await;
        // A call in flight on A when B attaches finishes on A; the next
        // goes to B, which is given the client's `initialize` first.
        say(&mut agent, request(2, "slow")).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let b = start(b_echo.clone()).await.expect("the second start");
        assert_eq!(b.host_pid(), pid, "one host, not two");
        say(&mut agent, request(3, "tools/list")).await;
        let mut by = std::collections::BTreeMap::new();
        for _ in 0..2 {
            let answer = heard(&mut agent).await.unwrap();
            by.insert(
                answer["id"].as_u64().unwrap(),
                answer["result"]["by"].clone(),
            );
        }
        assert_eq!(by[&3], "B", "a new request goes to the newest");
        assert_eq!(by[&2], "A", "in flight on the attachment it started on");
        assert_eq!(
            *b_echo.inits.lock().unwrap(),
            1,
            "B was told the initialize"
        );
        // A gone: the connection goes on through B.
        drop(a);
        say(&mut agent, request(4, "tools/call")).await;
        assert_eq!(heard(&mut agent).await.unwrap()["result"]["by"], "B");
        assert!(reaches(&b).await);

        // None attached: a request waits for the next attachment.
        drop(b);
        tokio::time::sleep(Duration::from_millis(300)).await;
        say(&mut agent, request(5, "tools/call")).await;
        let c = start(c_echo.clone()).await.expect("attached again");
        assert_eq!(c.host_pid(), pid);
        assert_eq!(heard(&mut agent).await.unwrap()["result"]["by"], "C");
        assert_eq!(*c_echo.inits.lock().unwrap(), 1);
        assert!(reaches(&c).await, "the round trips work again");

        // A call in flight when its attachment goes is told it was cut.
        say(&mut agent, request(6, "slow")).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(c);
        let cut = heard(&mut agent).await.unwrap();
        assert_eq!(cut["id"], 6);
        let said = cut["error"]["message"].as_str().unwrap();
        assert!(
            said.contains("went away while this request was running"),
            "{said}"
        );

        // ...and one made with none attached is refused, unrun, once the
        // hold runs out — saying only what is known.
        let asked = std::time::Instant::now();
        say(&mut agent, request(7, "tools/call")).await;
        let refused = heard(&mut agent).await.unwrap();
        assert!(
            asked.elapsed() >= Duration::from_millis(600),
            "held for the hold first: {:?}",
            asked.elapsed()
        );
        let said = refused["error"]["message"].as_str().unwrap();
        assert!(said.starts_with("No IDE is attached (since "), "{said}");
        assert!(
            said.ends_with(
                "It may return at any time, or not for a long while. This request was not run."
            ),
            "{said}"
        );
        assert!(!said.contains("restart"), "{said}");
        // The connection itself is never cut.
        let d = start(Echo::new("D")).await.unwrap();
        say(&mut agent, request(8, "tools/call")).await;
        assert_eq!(heard(&mut agent).await.unwrap()["result"]["by"], "D");

        // A raw service's connection still ends with its attachment, and
        // one made while none is attached is closed past the hold.
        let auth = d.paths().auth.clone();
        drop(d);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut lonely = tokio::net::UnixStream::connect(&auth).await.unwrap();
        let asked = std::time::Instant::now();
        lonely.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        let mut sink = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), lonely.read_to_end(&mut sink)).await;
        assert!(
            asked.elapsed() >= Duration::from_millis(600),
            "{:?}",
            asked.elapsed()
        );
        assert!(running(pid), "and the host outlived every attachment");
        kill(pid);
        let _ = std::fs::remove_dir_all(environment::container_channel_dir(&env));
    }

    /// The deterministic ACP agent the agent host's tests run under it.
    const FAKE_AGENT: &str = include_str!("../tests/fixtures/fake-acp-agent.js");

    /// A stream the IDE opened on the host, as JSON lines.
    struct Talk {
        lines: tokio::io::Lines<BufReader<tokio::io::ReadHalf<ChannelStream>>>,
        write: tokio::io::WriteHalf<ChannelStream>,
    }

    impl Talk {
        async fn open(channel: &EnvChannel, service: Service) -> Self {
            let stream = channel
                .open_stream(service)
                .await
                .expect("a stream on the host");
            let (read, write) = tokio::io::split(stream);
            Self {
                lines: BufReader::new(read).lines(),
                write,
            }
        }

        async fn send(&mut self, line: serde_json::Value) {
            self.write
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
        }

        /// The next line, or `None` at the stream's end.
        async fn next(&mut self) -> Option<serde_json::Value> {
            let line = tokio::time::timeout(Duration::from_secs(10), self.lines.next_line())
                .await
                .expect("a line within 10s")
                .ok()??;
            Some(serde_json::from_str(&line).unwrap())
        }

        /// Lines until one `want` takes, which is returned with those before.
        async fn until(
            &mut self,
            want: impl Fn(&serde_json::Value) -> bool,
        ) -> (Vec<serde_json::Value>, serde_json::Value) {
            let mut before = Vec::new();
            loop {
                let line = self.next().await.expect("the stream ended first");
                if want(&line) {
                    return (before, line);
                }
                before.push(line);
            }
        }
    }

    /// Start the fake agent under the host as `name`, and say its epoch.
    async fn start_agent(channel: &EnvChannel, name: &str) -> String {
        let mut control = Talk::open(channel, Service::Control).await;
        control
            .send(serde_json::json!({
                "op": "start", "agent": name, "argv": ["node", "-e", FAKE_AGENT],
                "env": [["TASTE_TEST", "1"]], "cwd": "/", "fingerprint": "f", "stable": "s",
            }))
            .await;
        let (_, started) = control.until(|l| l["agent"] == name).await;
        assert_eq!(started["ev"], "started", "{started}");
        started["epoch"].as_str().unwrap().to_string()
    }

    /// Attach to agent `name`, asking for what lies above `have`: the
    /// stream and the host's answer.
    async fn attach_agent(
        channel: &EnvChannel,
        name: &str,
        have: u64,
    ) -> (Talk, serde_json::Value) {
        let mut acp = Talk::open(channel, Service::Acp).await;
        acp.send(serde_json::json!({ "agent": name, "have": have }))
            .await;
        let answer = acp.next().await.expect("an answer to the attach");
        (acp, answer)
    }

    fn prompt(id: u64, session: &str, text: &str) -> serde_json::Value {
        serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt",
            "params": {"sessionId": session, "prompt": [{"type": "text", "text": text}]}})
    }

    /// Initialize the agent and open a session on it: the session's id.
    async fn begin(acp: &mut Talk) -> String {
        acp.send(request(1, "initialize")).await;
        let (_, init) = acp.until(|l| l["msg"]["id"] == 1).await;
        assert_eq!(init["msg"]["result"]["protocolVersion"], 1, "{init}");
        acp.send(
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "session/new",
            "params": {"cwd": "/", "mcpServers": []}}),
        )
        .await;
        let (_, new) = acp.until(|l| l["msg"]["id"] == 2).await;
        new["msg"]["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn text_of(line: &serde_json::Value) -> Option<String> {
        line["msg"]["params"]["update"]["content"]["text"]
            .as_str()
            .map(str::to_string)
    }

    /// An agent runs under the host and outlives its attachment: a turn
    /// streams, the attachment is dropped mid-turn, the turn goes on, and a
    /// new attachment that says the highest number it has is answered with
    /// the agent's `initialize`, its session and modes, the turn in
    /// progress — no `initialize` sent again — and then exactly the
    /// updates above that number and the turn's end. Every update is had
    /// once: the numbers seen across both run on without a gap or a repeat,
    /// and the words are those the turn streams lived attached.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_agent_outlives_its_attachment_and_a_new_one_gets_exactly_what_it_missed() {
        if !node_here() {
            println!("no node here — skipped");
            return;
        }
        let env = fresh("agent");
        let a = EnvChannel::start_via(
            env.clone(),
            &Launch::Here,
            "node",
            quick_host,
            Echo::new("A"),
        )
        .await
        .unwrap();
        let pid = a.host_pid();
        let epoch = start_agent(&a, "chat").await;
        let (mut acp, answer) = attach_agent(&a, "chat", 0).await;
        assert_eq!(answer["attached"]["epoch"], epoch.as_str(), "{answer}");
        assert!(
            answer["attached"]["initialize"].is_null(),
            "not initialized yet"
        );
        let session = begin(&mut acp).await;

        // The same turn lived attached, for what it streams.
        acp.send(prompt(3, &session, "/slow 12 20")).await;
        let (lived, end) = acp.until(|l| l["msg"]["id"] == 3).await;
        assert_eq!(end["msg"]["result"]["stopReason"], "end_turn");
        let lived: Vec<String> = lived.iter().filter_map(text_of).collect();
        assert_eq!(lived.len(), 12);

        // Again, and the attachment goes mid-turn.
        acp.send(prompt(4, &session, "/slow 12 150")).await;
        let mut seen: Vec<(u64, String)> = Vec::new();
        while seen.len() < 4 {
            let line = acp.next().await.unwrap();
            if let Some(text) = text_of(&line) {
                seen.push((line["seq"].as_u64().unwrap(), text));
            }
        }
        drop(acp);
        drop(a);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(running(pid));

        let b = EnvChannel::start_via(
            env.clone(),
            &Launch::Here,
            "node",
            quick_host,
            Echo::new("B"),
        )
        .await
        .unwrap();
        assert_eq!(b.host_pid(), pid);
        let have = seen.last().unwrap().0;
        let (mut acp, answer) = attach_agent(&b, "chat", have).await;
        let attached = &answer["attached"];
        assert_eq!(attached["epoch"], epoch.as_str());
        assert_eq!(attached["initialize"]["protocolVersion"], 1, "{answer}");
        assert_eq!(attached["sessions"][0]["session"], session.as_str());
        assert_eq!(attached["sessions"][0]["modes"]["currentModeId"], "default");
        assert_eq!(attached["turn"]["session"], session.as_str(), "{answer}");
        assert_eq!(attached["oldest"], 1);
        let (rest, end) = acp.until(|l| l.get("ended").is_some()).await;
        assert_eq!(end["ended"]["result"]["stopReason"], "end_turn", "{end}");
        assert_eq!(end["ended"]["session"], session.as_str());
        for line in &rest {
            seen.push((line["seq"].as_u64().unwrap(), text_of(line).unwrap()));
        }
        let seqs: Vec<u64> = seen.iter().map(|(seq, _)| *seq).collect();
        let first = seqs[0];
        assert_eq!(
            seqs,
            (first..first + 12).collect::<Vec<_>>(),
            "each update once, in order, none missing"
        );
        assert_eq!(end["seq"].as_u64(), Some(first + 12));
        let texts: Vec<String> = seen.into_iter().map(|(_, text)| text).collect();
        assert_eq!(
            texts, lived,
            "the turn lived across a detach streams what it streams attached"
        );

        // A third attachment that has everything is given nothing more.
        drop(acp);
        let (mut acp, answer) = attach_agent(&b, "chat", first + 12).await;
        assert!(answer["attached"]["turn"].is_null(), "{answer}");
        // ...and its own prompt's answer comes back as its own, by its id.
        acp.send(prompt(9, &session, "hello")).await;
        let (before, end) = acp.until(|l| l["msg"]["id"] == 9).await;
        assert_eq!(before.len(), 1, "only the new turn: {before:?}");
        assert_eq!(text_of(&before[0]).as_deref(), Some("echo: hello"));
        assert_eq!(end["seq"].as_u64(), Some(first + 14));
        // The journal is in the container, beside the host.
        let journal = std::fs::read_to_string(
            environment::container_channel_dir(&env).join("agents/chat.journal"),
        )
        .unwrap();
        assert_eq!(journal.lines().count() as u64, first + 14);
        kill(pid);
        let _ = std::fs::remove_dir_all(environment::container_channel_dir(&env));
    }

    /// The deterministic ACP v2 agent the host's bridge is tested under.
    const FAKE_AGENT_V2: &str = include_str!("../tests/fixtures/fake-acp2-agent.js");

    /// The bridge's own tests (`acp2_test.js`), run on the bridge as the
    /// host carries it: every mapping from v2 to v1 and back.
    #[test]
    fn the_v2_bridge_translates_both_ways() {
        if !node_here() {
            println!("no node here — skipped");
            return;
        }
        let script = format!("{ACP2}\n{}", include_str!("acp2_test.js"));
        let out = std::process::Command::new("node")
            .args(["-e", &script])
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && said.trim_end().ends_with("ok"),
            "{said}{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// An agent started with `CLAUDE_AGENT_ACP_PROTOCOL=v2` is spoken to
    /// in v2 and heard in v1: the attachment initializes and opens a
    /// session as it always has, a stdio MCP server's command reaches the
    /// agent absolute, a turn answered at once with a message id ends for
    /// the IDE when the agent says idle, a turn the attachment left is
    /// told as running and then as ended to the one that comes back, a
    /// mode is set through the agent's mode option, and a load replays the
    /// conversation through v2's resume.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_agent_on_v2_is_heard_in_v1() {
        if !node_here() {
            println!("no node here — skipped");
            return;
        }
        let env = fresh("acp2");
        let attach = || {
            EnvChannel::start_via(
                env.clone(),
                &Launch::Here,
                "node",
                quick_host,
                Echo::new("V"),
            )
        };
        let a = attach().await.unwrap();
        let pid = a.host_pid();
        let mut control = Talk::open(&a, Service::Control).await;
        control
            .send(serde_json::json!({
                "op": "start", "agent": "chat", "argv": ["node", "-e", FAKE_AGENT_V2],
                "env": [["CLAUDE_AGENT_ACP_PROTOCOL", "v2"]], "cwd": "/",
                "fingerprint": "f", "stable": "s",
            }))
            .await;
        let (_, started) = control.until(|l| l["agent"] == "chat").await;
        assert_eq!(started["ev"], "started", "{started}");

        let (mut acp, _) = attach_agent(&a, "chat", 0).await;
        acp.send(request(1, "initialize")).await;
        let (_, init) = acp.until(|l| l["msg"]["id"] == 1).await;
        let init = &init["msg"]["result"];
        assert_eq!(init["protocolVersion"], 1, "{init}");
        assert_eq!(init["agentInfo"]["name"], "fake2", "{init}");
        assert_eq!(init["agentCapabilities"]["loadSession"], true, "{init}");
        acp.send(
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "session/new",
            "params": {"cwd": "/", "mcpServers": [
                {"name": "ide", "command": "node", "args": [], "env": []}]}}),
        )
        .await;
        let (_, new) = acp.until(|l| l["msg"]["id"] == 2).await;
        let session = new["msg"]["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            new["msg"]["result"]["modes"]["currentModeId"], "default",
            "{new}"
        );

        acp.send(prompt(3, &session, "/servers")).await;
        let (said, end) = acp.until(|l| l["msg"]["id"] == 3).await;
        assert_eq!(end["msg"]["result"]["stopReason"], "end_turn", "{end}");
        let named: Vec<String> = said.iter().filter_map(text_of).collect();
        assert_eq!(named.len(), 1, "{said:?}");
        assert!(
            named[0].starts_with("stdio /") && named[0].ends_with("/node"),
            "the command reaches the agent absolute: {named:?}"
        );

        // A subagent, a session of its own on v2, is the root session's
        // in v1: its launch a tool call, its own call under it, its prose
        // not sent, and its turn not taken for the conversation's.
        acp.send(prompt(30, &session, "/subagent")).await;
        let (said, end) = acp.until(|l| l["msg"]["id"] == 30).await;
        assert_eq!(end["msg"]["result"]["stopReason"], "end_turn", "{end}");
        let updates: Vec<&serde_json::Value> = said
            .iter()
            .filter(|l| l["msg"]["method"] == "session/update")
            .map(|l| &l["msg"]["params"])
            .collect();
        assert!(
            updates.iter().all(|p| p["sessionId"] == session.as_str()),
            "{said:?}"
        );
        let calls: Vec<(&str, &str)> = updates
            .iter()
            .filter(|p| p["update"]["sessionUpdate"] == "tool_call")
            .map(|p| {
                let u = &p["update"];
                (
                    u["toolCallId"].as_str().unwrap_or(""),
                    u["_meta"]["claudeCode"]["parentToolUseId"]
                        .as_str()
                        .unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            calls,
            [("launch-1", ""), ("kid-call", "launch-1")],
            "{said:?}"
        );
        let last = updates
            .iter()
            .rev()
            .find(|p| p["update"]["toolCallId"] == "launch-1")
            .unwrap();
        assert_eq!(last["update"]["status"], "completed", "{last}");
        assert_eq!(
            last["update"]["_meta"][taste_core::agent_host::SUBAGENT_META]["lastMessage"],
            "Three.",
            "{last}"
        );
        assert!(
            !said.iter().filter_map(text_of).any(|t| t == "Three."),
            "the subagent's prose is not the conversation's: {said:?}"
        );

        // A turn the attachment leaves, and the one that comes back.
        acp.send(prompt(4, &session, "/slow 8 150")).await;
        let mut have = 0;
        let mut parts = 0;
        while parts < 2 {
            let line = acp.next().await.unwrap();
            have = line["seq"].as_u64().unwrap_or(have);
            if text_of(&line).is_some() {
                parts += 1;
            }
        }
        drop(acp);
        drop(control);
        drop(a);
        let b = attach().await.unwrap();
        assert_eq!(b.host_pid(), pid);
        let (mut acp, answer) = attach_agent(&b, "chat", have).await;
        let attached = &answer["attached"];
        assert_eq!(attached["initialize"]["protocolVersion"], 1, "{answer}");
        assert_eq!(attached["sessions"][0]["session"], session.as_str());
        assert_eq!(
            attached["sessions"].as_array().map(Vec::len),
            Some(1),
            "a subagent's session is not one of the conversation's: {answer}"
        );
        assert_eq!(attached["turn"]["session"], session.as_str(), "{answer}");
        let (rest, end) = acp.until(|l| l.get("ended").is_some()).await;
        assert_eq!(end["ended"]["result"]["stopReason"], "end_turn", "{end}");
        assert_eq!(rest.iter().filter_map(text_of).count(), 6, "{rest:?}");

        // A mode, set as v1 sets it.
        acp.send(
            serde_json::json!({"jsonrpc": "2.0", "id": 5, "method": "session/set_mode",
            "params": {"sessionId": session, "modeId": "plan"}}),
        )
        .await;
        let (_, set) = acp.until(|l| l["msg"]["id"] == 5).await;
        assert!(set["msg"]["error"].is_null(), "{set}");
        let (_, mode) = acp
            .until(|l| l["msg"]["params"]["update"]["sessionUpdate"] == "current_mode_update")
            .await;
        assert_eq!(
            mode["msg"]["params"]["update"]["currentModeId"], "plan",
            "{mode}"
        );

        // A load, which is how a conversation begun on v1 comes back: v2's
        // resume from the start, its history replayed as v1 chunks.
        acp.send(
            serde_json::json!({"jsonrpc": "2.0", "id": 6, "method": "session/load",
            "params": {"sessionId": session, "cwd": "/", "mcpServers": []}}),
        )
        .await;
        let (replayed, loaded) = acp.until(|l| l["msg"]["id"] == 6).await;
        assert!(loaded["msg"]["error"].is_null(), "{loaded}");
        assert_eq!(
            loaded["msg"]["result"]["modes"]["currentModeId"], "plan",
            "{loaded}"
        );
        let kinds: Vec<(String, String)> = replayed
            .iter()
            .filter_map(|l| {
                let u = &l["msg"]["params"]["update"];
                Some((u["sessionUpdate"].as_str()?.to_string(), text_of(l)?))
            })
            .collect();
        assert_eq!(
            kinds,
            [
                ("user_message_chunk".to_string(), "before".to_string()),
                ("agent_message_chunk".to_string(), "remembered".to_string()),
            ],
            "{replayed:?}"
        );
        kill(pid);
        let _ = std::fs::remove_dir_all(environment::container_channel_dir(&env));
    }

    /// What the agent asks while no IDE is attached is held for the hold,
    /// then answered by the host — a permission declined once, a question
    /// cancelled, a file read refused unrun — and noted in the journal as
    /// kept, so the attachment that comes back is told; the turn carries
    /// on. Asked again to an attachment that comes back within the hold,
    /// the request is answered by it.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_the_agent_asks_with_nobody_attached_is_declined_once_and_kept() {
        if !node_here() {
            println!("no node here — skipped");
            return;
        }
        // A hold long enough that an attachment made right after a drop is
        // within it however loaded the machine; one that runs out is
        // waited for by its mark in the journal, not by a time.
        fn held(env: &EnvironmentId, node: &str) -> Vec<String> {
            let mut argv = host_argv(env, node, Duration::from_millis(3000), HOST_PROTOCOL);
            argv.push(format!("busy:{}", test_busy(env).display()));
            argv
        }
        let env = fresh("kept");
        let attach =
            || EnvChannel::start_via(env.clone(), &Launch::Here, "node", held, Echo::new("K"));
        let journal = environment::container_channel_dir(&env).join("agents/chat.journal");
        let kept_marks = || {
            std::fs::read_to_string(&journal)
                .unwrap_or_default()
                .lines()
                .filter(|line| line.contains(r#""kind":"kept""#))
                .count()
        };
        let a = attach().await.unwrap();
        let pid = a.host_pid();
        start_agent(&a, "chat").await;
        let (mut acp, _) = attach_agent(&a, "chat", 0).await;
        let session = begin(&mut acp).await;
        let mut next = 10;
        let mut have = 0;
        let mut channel = a;
        for (ask, answered) in [
            (
                "/ask",
                r#"permission: {"outcome":{"outcome":"selected","optionId":"reject"}}"#,
            ),
            ("/question", r#"answer: {"action":"cancel"}"#),
            ("/read /etc/hostname", "read: "),
        ] {
            acp.send(prompt(next, &session, ask)).await;
            let (_, asked) = acp
                .until(|l| l["msg"]["method"].is_string() && l["msg"]["id"].is_number())
                .await;
            have = asked["seq"].as_u64().unwrap();
            let before = kept_marks();
            drop(acp);
            drop(channel);
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            while kept_marks() == before {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the host never answered {ask} itself"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            channel = attach().await.unwrap();
            let (talk, _) = attach_agent(&channel, "chat", have).await;
            acp = talk;
            let (rest, end) = acp.until(|l| l.get("ended").is_some()).await;
            let kept = rest.iter().find(|l| l.get("kept").is_some()).expect("kept");
            assert_eq!(kept["kept"]["method"], asked["msg"]["method"]);
            let said = rest.iter().find_map(text_of).unwrap();
            assert!(said.starts_with(answered), "{said}");
            if ask.starts_with("/read") {
                assert!(said.contains("No IDE is attached (since "), "{said}");
                assert!(said.contains("This request was not run."), "{said}");
            }
            assert_eq!(end["ended"]["result"]["stopReason"], "end_turn");
            have = end["seq"].as_u64().unwrap();
            next += 1;
        }
        // Back within the hold: asked again, and answered by the IDE.
        acp.send(prompt(next, &session, "/ask")).await;
        let (_, asked) = acp
            .until(|l| l["msg"]["method"] == "session/request_permission")
            .await;
        drop(acp);
        drop(channel);
        let channel = attach().await.unwrap();
        let (mut acp, _) = attach_agent(&channel, "chat", asked["seq"].as_u64().unwrap()).await;
        let (_, again) = acp.until(|l| l["again"] == true).await;
        assert_eq!(again["msg"]["id"], asked["msg"]["id"]);
        acp.send(
            serde_json::json!({"jsonrpc": "2.0", "id": again["msg"]["id"],
            "result": {"outcome": {"outcome": "selected", "optionId": "allow"}}}),
        )
        .await;
        let (rest, _) = acp.until(|l| l.get("ended").is_some()).await;
        let said = rest.iter().find_map(text_of).unwrap();
        assert!(said.contains(r#""optionId":"allow""#), "{said}");
        assert!(have > 0);
        kill(pid);
        let _ = std::fs::remove_dir_all(environment::container_channel_dir(&env));
    }

    /// Two clients attached at once each number their streams from the
    /// same start, and each stream is answered on its own: the host keeps
    /// a client's streams apart from another's, so neither's open is taken
    /// for one already open.
    #[tokio::test(flavor = "multi_thread")]
    async fn two_attached_at_once_may_number_their_streams_alike() {
        if !node_here() {
            println!("no node here — skipped");
            return;
        }
        let env = fresh("alike");
        let start = |echo: Arc<Echo>| {
            EnvChannel::start_via(env.clone(), &Launch::Here, "node", quick_host, echo)
        };
        let status = serde_json::json!({"op": "status", "agent": "chat"});
        let a = start(Echo::new("A")).await.unwrap();
        let pid = a.host_pid();
        let mut first = Vec::new();
        for _ in 0..4 {
            let mut talk = Talk::open(&a, Service::Control).await;
            talk.send(status.clone()).await;
            talk.until(|l| l["ev"] == "status").await;
            first.push(talk);
        }
        // Another client attached while the first still is — a keeper
        // draining while a window takes over — numbers its streams from
        // the same start; each is its own all the same.
        let b = start(Echo::new("B")).await.unwrap();
        assert_eq!(b.host_pid(), pid);
        let mut second = Vec::new();
        for _ in 0..4 {
            let mut talk = Talk::open(&b, Service::Control).await;
            talk.send(status.clone()).await;
            talk.until(|l| l["ev"] == "status").await;
            second.push(talk);
        }
        for talk in first.iter_mut().chain(second.iter_mut()) {
            talk.send(status.clone()).await;
            talk.until(|l| l["ev"] == "status").await;
        }
        kill(pid);
        let _ = std::fs::remove_dir_all(environment::container_channel_dir(&env));
    }

    /// A second client takes an agent over: the stream the first had is
    /// told it was superseded and ends. A prompt handed to the host while a
    /// turn ran is sent by the host once the turn ends, and the client
    /// that has the agent sees it begin as `prompted` and end as any turn
    /// does. An MCP request the first client hands back (`reroute`) waits
    /// for the next attachment and is answered there.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_client_takes_over_and_gets_what_the_one_before_handed_on() {
        if !node_here() {
            println!("no node here — skipped");
            return;
        }
        let env = fresh("over");
        let start = |echo: Arc<Echo>| {
            EnvChannel::start_via(env.clone(), &Launch::Here, "node", quick_host, echo)
        };
        let a = start(Echo::new("A")).await.unwrap();
        let pid = a.host_pid();
        start_agent(&a, "chat").await;
        let (mut first, _) = attach_agent(&a, "chat", 0).await;
        let session = begin(&mut first).await;
        first.send(prompt(3, &session, "/slow 6 150")).await;
        first.until(|l| text_of(l).is_some()).await;

        let mut control = Talk::open(&a, Service::Control).await;
        control
            .send(
                serde_json::json!({"op": "after", "agent": "chat", "session": session,
                "prompt": [{"type": "text", "text": "handed"}]}),
            )
            .await;
        let (_, after) = control.until(|l| l["ev"] == "after").await;
        assert_eq!(after["queued"], 1, "{after}");

        let mut agent = tokio::net::UnixStream::connect(&a.paths().mcp)
            .await
            .unwrap();
        say(&mut agent, request(1, "initialize")).await;
        assert_eq!(heard(&mut agent).await.unwrap()["result"]["by"], "A");
        say(&mut agent, request(2, "reroute")).await;
        // A answers in order on one stream, so its answer to a later request
        // reaches the host after its hand-back: once that is heard, the host
        // holds the request handed on, and B may come.
        say(&mut agent, request(3, "ping")).await;
        let pinged = heard(&mut agent).await.unwrap();
        assert_eq!(pinged["id"], 3, "{pinged}");
        assert_eq!(pinged["result"]["by"], "A");

        let b = start(Echo::new("B")).await.unwrap();
        assert_eq!(b.host_pid(), pid);
        let answer = heard(&mut agent).await.unwrap();
        assert_eq!(answer["id"], 2);
        assert_eq!(answer["result"]["by"], "B", "handed on: {answer}");

        let (mut second, _) = attach_agent(&b, "chat", 0).await;
        let (_, told) = first.until(|l| l.get("superseded").is_some()).await;
        assert_eq!(told["superseded"], true);
        assert!(first.next().await.is_none(), "the first stream ends");

        let (_, prompted) = second.until(|l| l.get("prompted").is_some()).await;
        assert_eq!(prompted["prompted"]["session"], session.as_str());
        assert_eq!(prompted["prompted"]["prompt"][0]["text"], "handed");
        let (rest, end) = second.until(|l| l.get("ended").is_some()).await;
        assert_eq!(
            rest.iter().find_map(text_of).as_deref(),
            Some("echo: handed"),
            "{rest:?}"
        );
        assert_eq!(end["ended"]["result"]["stopReason"], "end_turn");
        assert!(end["seq"].as_u64() > prompted["seq"].as_u64());
        kill(pid);
        let _ = std::fs::remove_dir_all(environment::container_channel_dir(&env));
    }

    /// The journal is bounded: past its cap the oldest half goes, in memory
    /// and on disk, and an attach is told the oldest number left. An agent
    /// is stopped only by the epoch it runs as, and its exit is said on
    /// every control stream and ends its ACP stream with its status.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_journal_is_capped_and_an_agent_stops_only_by_its_own_epoch() {
        if !node_here() {
            println!("no node here — skipped");
            return;
        }
        fn small(env: &EnvironmentId, node: &str) -> Vec<String> {
            let mut argv = host_argv(env, node, Duration::from_millis(800), HOST_PROTOCOL);
            argv.push("journal:8192".into());
            argv
        }
        let env = fresh("cap");
        let channel =
            EnvChannel::start_via(env.clone(), &Launch::Here, "node", small, Echo::new("J"))
                .await
                .unwrap();
        let pid = channel.host_pid();
        let epoch = start_agent(&channel, "chat").await;
        let (mut acp, _) = attach_agent(&channel, "chat", 0).await;
        let session = begin(&mut acp).await;
        acp.send(prompt(3, &session, "/slow 200 1")).await;
        acp.until(|l| l["msg"]["id"] == 3).await;
        drop(acp);
        let (mut acp, answer) = attach_agent(&channel, "chat", 0).await;
        let oldest = answer["attached"]["oldest"].as_u64().unwrap();
        assert!(oldest > 100, "the oldest half went: {answer}");
        let first = acp.next().await.unwrap();
        assert!(first["seq"].as_u64().unwrap() >= oldest, "{first}");
        let file = environment::container_channel_dir(&env).join("agents/chat.journal");
        assert!(std::fs::metadata(&file).unwrap().len() <= 8192 + 512);

        let mut control = Talk::open(&channel, Service::Control).await;
        control
            .send(serde_json::json!({"op": "stop", "agent": "chat", "epoch": "someone-else"}))
            .await;
        control.until(|l| l["ev"] == "stopped").await;
        control
            .send(serde_json::json!({"op": "status", "agent": "chat"}))
            .await;
        let (_, status) = control.until(|l| l["ev"] == "status").await;
        assert_eq!(
            status["running"], true,
            "another epoch's stop stops nothing"
        );
        assert_eq!(status["sessions"][0], session.as_str());
        control
            .send(serde_json::json!({"op": "stop", "agent": "chat", "epoch": epoch}))
            .await;
        let (_, exited) = control.until(|l| l["ev"] == "exited").await;
        assert_eq!(exited["epoch"], epoch.as_str());
        let (_, gone) = acp.until(|l| l.get("exited").is_some()).await;
        assert!(gone["exited"].is_object());
        assert!(acp.next().await.is_none(), "the stream ends with the agent");
        control
            .send(serde_json::json!({"op": "status", "agent": "chat"}))
            .await;
        let (_, status) = control.until(|l| l["ev"] == "status").await;
        assert_eq!(status["running"], false);
        kill(pid);
        let _ = std::fs::remove_dir_all(environment::container_channel_dir(&env));
    }

    /// A host of another protocol is replaced when nothing runs a turn
    /// under it — idle, or kept by connections and ended — and waited for
    /// while one does: the new host comes once the turn has ended.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_outdated_host_is_replaced_once_no_turn_runs_under_it() {
        if !node_here() {
            println!("no node here — skipped");
            return;
        }
        fn old_host(env: &EnvironmentId, node: &str) -> Vec<String> {
            host_argv(env, node, Duration::from_secs(30), HOST_PROTOCOL - 1)
        }
        let start_old = |env: EnvironmentId| async move {
            let started = Launch::Here
                .command(true, old_host(&env, "node"))
                .status()
                .await
                .unwrap();
            assert!(started.success());
            // Up once it answers on its attach socket and has bound the MCP
            // one, which it binds after: the "kept by a connection" case
            // connects there. A file, not a connection, so looking does not
            // keep the host.
            let attach = environment::container_attach_socket(&env);
            let mcp = environment::container_mcp_socket(&env);
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while !(mcp.exists() && tokio::net::UnixStream::connect(&attach).await.is_ok()) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the old host never bound its sockets"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let new = |env: EnvironmentId| {
            EnvChannel::start_via(env, &Launch::Here, "node", quick_host, Echo::new("N"))
        };

        // Idle: replaced.
        let env = fresh("old");
        start_old(env.clone()).await;
        let channel = new(env.clone()).await.expect("replaced and attached");
        assert!(reaches(&channel).await);
        kill(channel.host_pid());
        drop(channel);

        // Kept by a connection, with no turn: ended, and replaced.
        let env = fresh("busy");
        start_old(env.clone()).await;
        let _held = tokio::net::UnixStream::connect(environment::container_mcp_socket(&env))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let channel = new(env.clone())
            .await
            .expect("an old host between turns is replaced");
        assert!(reaches(&channel).await);
        kill(channel.host_pid());
        drop(channel);

        // A turn running under it: waited for.
        let env = fresh("turn");
        start_old(env.clone()).await;
        let old = old_attach(&env).await;
        let waited = std::time::Instant::now();
        let channel = new(env.clone())
            .await
            .expect("replaced once the turn ended");
        assert!(
            waited.elapsed() >= Duration::from_millis(1500),
            "waited for the turn: {:?}",
            waited.elapsed()
        );
        assert!(!running(old), "the old host is gone");
        assert!(reaches(&channel).await);
        kill(channel.host_pid());
        for env in ["old", "busy", "turn"] {
            let _ = std::fs::remove_dir_all(environment::container_channel_dir(&fresh(env)));
        }
    }

    /// Attach to an old host by hand, as an IDE of its own protocol would,
    /// start the fake agent under it, and set it on a turn of about 4.5s (long enough that a loaded machine
    /// cannot let it end before the caller is waiting on it):
    /// the old host's pid. The attachment lives on in a task.
    async fn old_attach(env: &EnvironmentId) -> u32 {
        let mut stream = tokio::net::UnixStream::connect(environment::container_attach_socket(env))
            .await
            .unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let read_frame = |buf: &mut Vec<u8>| -> Option<Frame> {
            let (frame, used) = Frame::decode(buf).unwrap()?;
            buf.drain(..used);
            Some(frame)
        };
        let hello: HostHello = loop {
            if let Some(Frame::Hello { body }) = read_frame(&mut buf) {
                break serde_json::from_slice(&body).unwrap();
            }
            let n = stream.read(&mut chunk).await.unwrap();
            buf.extend_from_slice(&chunk[..n]);
        };
        async fn say(stream: &mut tokio::net::UnixStream, frame: Frame) {
            stream.write_all(&frame.encode()).await.unwrap();
        }
        let line = |channel: u32, value: serde_json::Value| Frame::Data {
            channel,
            bytes: format!("{value}\n").into_bytes(),
        };
        say(
            &mut stream,
            Frame::Hello {
                body: format!(r#"{{"v":{}}}"#, hello.v).into_bytes(),
            },
        )
        .await;
        let (control, acp) = (IDE_CHANNELS, IDE_CHANNELS + 1);
        say(
            &mut stream,
            Frame::Open {
                channel: control,
                service: Service::Control,
            },
        )
        .await;
        say(
            &mut stream,
            line(
                control,
                serde_json::json!({
            "op": "start", "agent": "chat", "argv": ["node", "-e", FAKE_AGENT], "env": [],
            "cwd": "/", "fingerprint": "f", "stable": "s"}),
            ),
        )
        .await;
        // Lines on the ACP channel, as they come.
        let mut text = String::new();
        let mut acp_lines = Vec::<serde_json::Value>::new();
        let mut started = false;
        while !started {
            while let Some(frame) = read_frame(&mut buf) {
                if let Frame::Data { channel, bytes } = frame {
                    if channel == control && String::from_utf8_lossy(&bytes).contains("started") {
                        started = true;
                    }
                }
            }
            if !started {
                let n = stream.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
            }
        }
        say(
            &mut stream,
            Frame::Open {
                channel: acp,
                service: Service::Acp,
            },
        )
        .await;
        say(
            &mut stream,
            line(acp, serde_json::json!({"agent": "chat", "have": 0})),
        )
        .await;
        say(&mut stream, line(acp, request(1, "initialize"))).await;
        say(
            &mut stream,
            line(
                acp,
                serde_json::json!({"jsonrpc": "2.0", "id": 2,
            "method": "session/new", "params": {"cwd": "/", "mcpServers": []}}),
            ),
        )
        .await;
        let session = loop {
            while let Some(frame) = read_frame(&mut buf) {
                if let Frame::Data { channel, bytes } = frame {
                    if channel == acp {
                        text.push_str(&String::from_utf8_lossy(&bytes));
                    }
                }
            }
            while let Some(at) = text.find('\n') {
                let l: String = text.drain(..=at).collect();
                acp_lines.push(serde_json::from_str(&l).unwrap());
            }
            if let Some(id) = acp_lines
                .iter()
                .find_map(|l| l["msg"]["result"]["sessionId"].as_str())
            {
                break id.to_string();
            }
            let n = stream.read(&mut chunk).await.unwrap();
            buf.extend_from_slice(&chunk[..n]);
        };
        say(&mut stream, line(acp, prompt(3, &session, "/slow 30 150"))).await;
        // Kept attached, reading, until the host goes.
        tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            while matches!(stream.read(&mut chunk).await, Ok(n) if n > 0) {}
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        hello.pid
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
        assert_eq!(Service::Acp.code(), 4);
        assert_eq!(Service::from_code(4), Some(Service::Acp));
        assert_eq!(Service::Control.code(), 5);
        assert_eq!(Service::from_code(5), Some(Service::Control));
        assert_eq!(Service::from_code(0), None);
        assert_eq!(Service::from_code(6), None);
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
        assert_eq!(argv[4], format!("{}:mcp.sock:jsonrpc", Service::Mcp.code()));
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

    /// Every constant the host's program is given is filled in.
    #[test]
    fn the_host_program_has_no_placeholder_left() {
        let program = host_program(HOST_PROTOCOL);
        let left: Vec<&str> = program
            .split('@')
            .skip(1)
            .step_by(2)
            .filter(|word| word.chars().all(|c| c.is_ascii_uppercase()) && !word.is_empty())
            .collect();
        assert!(left.is_empty(), "unfilled: {left:?}");
        assert!(program.contains(&format!(
            "LEASE_MAX = {}",
            taste_core::busy::LEASE_MAX_MINUTES
        )));
        assert_eq!(
            crate::provision::DETACHED_CEILING.as_secs(),
            taste_core::busy::LEASE_MAX_MINUTES * 60,
            "a lease's cap is the shutdown policy's ceiling"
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
                agents: 0,
                turn: false,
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
        let host = |v, open, turn| HostHello {
            v,
            pid: 7,
            open,
            refused: false,
            attached: false,
            agents: u32::from(turn),
            turn,
        };
        assert_eq!(meet(&host(HOST_PROTOCOL, 0, false)), Meeting::Attach);
        assert_eq!(meet(&host(HOST_PROTOCOL, 5, true)), Meeting::Attach);
        assert_eq!(meet(&host(HOST_PROTOCOL - 1, 0, false)), Meeting::Replace);
        assert_eq!(meet(&host(HOST_PROTOCOL + 1, 0, false)), Meeting::Replace);
        assert_eq!(
            meet(&host(HOST_PROTOCOL - 1, 2, false)),
            Meeting::Replace,
            "in use between turns: replaced"
        );
        let Meeting::Wait(why) = meet(&host(HOST_PROTOCOL - 1, 2, true)) else {
            panic!("an outdated host in a turn is waited for");
        };
        assert!(why.contains("once the turn"), "{why}");
        // A phase-1 host, which says nothing of agents, is between turns.
        let first: HostHello = serde_json::from_str(r#"{"v":1,"pid":42,"open":3}"#).unwrap();
        assert_eq!(meet(&first), Meeting::Replace);
    }
}
