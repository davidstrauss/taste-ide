//! A session's end of an agent its container's agent host runs
//! (docs/spikes/agent-continuity.md, phase 2).
//!
//! The host owns the process and numbers what it says; the session speaks
//! ACP through a line pump that sits between the host's ACP stream and the
//! ACP crate's [`agent_client_protocol::Lines`] transport. The pump is what
//! lets an attachment come and go under a session that never notices:
//!
//! - **Setup**, on the host's control stream: an agent already running
//!   under this name, on the conversation being restored, started by a
//!   start this one would make (or one whose placeholder the IDE's proxy
//!   still honours), is **attached to** — its `initialize` and session come
//!   from the host, and the session takes them as if it had made them.
//!   Anything else is started afresh, and the session initializes it as
//!   it always has.
//! - **Numbers**: each update carries the host's number to the chat, in
//!   its notification's `_meta` ([`taste_core::agent_host::SEQ_META`]), and
//!   anything at or below the highest the session has seen is dropped — so
//!   a replay overlapping what arrived is recorded once.
//! - **A lost attachment** is attached again with the highest number seen;
//!   the turn in flight finishes through the new one (its end arrives as
//!   the host's `ended` and is answered to the prompt that is waiting on
//!   it), a request the agent is still waiting on is asked again and
//!   dropped here if the chat already holds it, and one the host answered
//!   meanwhile is withdrawn from the chat. Only when the host cannot be
//!   reached, or no longer runs this agent, does the session end — or when
//!   another client took the agent over (`superseded`), which this one does
//!   not fight for.
//! - **A turn the host began itself** (a prompt handed over by an IDE that
//!   went, `prompted`) reaches the chat as the user's message, numbered and
//!   marked with when it began ([`TURN_BEGAN_META`]), which the session
//!   follows with an [`AWAIT_TURN`] as it does a turn it attached to — so a
//!   chat attached when the host begins one is busy with it and sees it
//!   end. A prompt the session sends before that wait waits here for the
//!   turn's end, so the agent is never sent a prompt in the middle of one.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures::SinkExt as _;
use serde_json::Value;
use taste_core::agent_host::{
    AttachAnswer, AttachReply, AttachRequest, ControlEvent, ControlRequest, Ended, Envelope,
    HostService, AWAIT_TURN, EPOCH_META, HELD_ELSEWHERE, SEQ_META, TURN_BEGAN_META,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing_mutex::stdsync::Mutex;

use crate::relocate::{HostAgent, HostedStart};
use crate::session::Restore;

/// What setup found, for the session to begin from.
pub(crate) struct Hosting {
    /// Attached to an agent already running, rather than one just started.
    pub attached: bool,
    pub answer: AttachAnswer,
}

/// The session's half of the pump's setup: what it found, and the word to
/// start pumping once the session has said `Ready` — nothing the agent
/// says may reach the chat before it.
pub(crate) struct HostedSession {
    pub ready: tokio::sync::oneshot::Receiver<Result<Hosting, String>>,
    pub go: tokio::sync::oneshot::Sender<()>,
    /// The auth proxy's placeholder minted for this start, if any: given
    /// back when the start attaches to an agent already running instead.
    pub minted: Option<String>,
}

/// What the client keeps: enough to stop its agent on purpose.
#[derive(Clone)]
pub(crate) struct HostedHandle {
    host: HostAgent,
    epoch: Arc<Mutex<Option<String>>>,
    runtime: tokio::runtime::Handle,
}

impl HostedHandle {
    /// Stop the agent this session started or attached to, if it is still
    /// the one running under its name; a later start under the name is
    /// never stopped by this.
    pub fn stop(&self) {
        let Some(epoch) = self.epoch.lock().ok().and_then(|e| e.clone()) else {
            return;
        };
        let host = self.host.clone();
        self.runtime.spawn(async move {
            let stopped = tokio::time::timeout(std::time::Duration::from_secs(8), async {
                let mut control = Control::open(&host).await?;
                control
                    .send(&ControlRequest::Stop {
                        agent: host.name.clone(),
                        epoch,
                    })
                    .await?;
                control
                    .until(
                        |ev| matches!(ev, ControlEvent::Stopped { agent } if *agent == host.name),
                    )
                    .await
                    .map(|_| ())
            })
            .await;
            match stopped {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::info!("stopping agent {}: {e}", host.name),
                Err(_) => tracing::info!("stopping agent {}: no answer within 8s", host.name),
            }
        });
    }
}

impl HostedHandle {
    /// Hand the host a prompt for `session`, which it sends itself once no
    /// turn runs ([`ControlRequest::After`]): how many it then holds.
    pub async fn after(
        &self,
        session: String,
        prompt: Vec<serde_json::Value>,
    ) -> Result<usize, String> {
        let mut control = Control::open(&self.host).await?;
        control
            .send(&ControlRequest::After {
                agent: self.host.name.clone(),
                session,
                prompt,
            })
            .await?;
        match control
            .until(|ev| matches!(ev, ControlEvent::After { agent, .. } if *agent == self.host.name))
            .await?
        {
            ControlEvent::After { queued, .. } => Ok(queued),
            _ => unreachable!("until took only this"),
        }
    }
}

/// The transport a hosted session connects through, its setup half, and
/// its handle. `exit` is where the pump leaves why the session ended, for
/// the session's `Closed`.
pub(crate) fn connect(
    host: HostAgent,
    start: HostedStart,
    restore: Option<Restore>,
    exit: Arc<Mutex<Option<String>>>,
) -> (
    agent_client_protocol::DynConnectTo<agent_client_protocol::Client>,
    HostedSession,
    HostedHandle,
) {
    let (to_lib, incoming) = futures::channel::mpsc::unbounded::<std::io::Result<String>>();
    let (outgoing, from_lib) = futures::channel::mpsc::unbounded::<String>();
    let lines = agent_client_protocol::Lines::new(
        outgoing.sink_map_err(|_| std::io::Error::other("the session's line pump has ended")),
        incoming,
    );
    let (ready_tx, ready) = tokio::sync::oneshot::channel();
    let (go, go_rx) = tokio::sync::oneshot::channel();
    let epoch = Arc::new(Mutex::new(None));
    let handle = HostedHandle {
        host: host.clone(),
        epoch: epoch.clone(),
        runtime: tokio::runtime::Handle::current(),
    };
    tokio::spawn(pump(
        host, start, restore, to_lib, from_lib, ready_tx, go_rx, epoch, exit,
    ));
    (
        agent_client_protocol::DynConnectTo::new(lines),
        HostedSession {
            ready,
            go,
            minted: None,
        },
        handle,
    )
}

/// A control stream, as JSON lines.
struct Control {
    lines: tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    write: tokio::io::WriteHalf<tokio::io::DuplexStream>,
}

impl Control {
    async fn open(host: &HostAgent) -> Result<Self, String> {
        let stream = host
            .link
            .open(HostService::Control)
            .await
            .map_err(|e| format!("the environment's agent host cannot be reached: {e:#}"))?;
        let (read, write) = tokio::io::split(stream);
        Ok(Self {
            lines: BufReader::new(read).lines(),
            write,
        })
    }

    async fn send(&mut self, request: &ControlRequest) -> Result<(), String> {
        let mut line = serde_json::to_string(request).map_err(|e| e.to_string())?;
        line.push('\n');
        self.write
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("the agent host's control stream closed: {e}"))
    }

    /// The next event `want` takes, within 20s; an exit said meanwhile is
    /// kept for the asking.
    async fn until(
        &mut self,
        want: impl Fn(&ControlEvent) -> bool,
    ) -> Result<ControlEvent, String> {
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                match self.lines.next_line().await {
                    Ok(Some(line)) => {
                        if let Ok(event) = serde_json::from_str::<ControlEvent>(&line) {
                            if want(&event) {
                                return Ok(event);
                            }
                        }
                    }
                    _ => return Err("the agent host's control stream closed".to_string()),
                }
            }
        })
        .await
        .map_err(|_| "the agent host did not answer within 20s".to_string())?
    }
}

/// The ACP stream to the host, as lines.
struct Stream {
    lines: tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    write: tokio::io::WriteHalf<tokio::io::DuplexStream>,
}

impl Stream {
    /// Open an ACP stream on agent `name`, asking for what lies above
    /// `have`, and read the host's answer.
    async fn attach(
        host: &HostAgent,
        have: u64,
        if_free: bool,
    ) -> Result<(Self, AttachReply), String> {
        let stream = host
            .link
            .open(HostService::Acp)
            .await
            .map_err(|e| format!("the environment's agent host cannot be reached: {e:#}"))?;
        let (read, mut write) = tokio::io::split(stream);
        let mut line = serde_json::to_string(&AttachRequest {
            agent: host.name.clone(),
            have,
            if_free,
        })
        .map_err(|e| e.to_string())?;
        line.push('\n');
        write
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("the agent host's ACP stream closed: {e}"))?;
        let mut lines = BufReader::new(read).lines();
        let first = tokio::time::timeout(std::time::Duration::from_secs(20), lines.next_line())
            .await
            .map_err(|_| "the agent host did not answer an attach within 20s".to_string())?
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "the agent host hung up on an attach".to_string())?;
        let reply: AttachReply = serde_json::from_str(&first).map_err(|e| {
            format!("the agent host's answer to an attach is not one ({e}): {first}")
        })?;
        Ok((Self { lines, write }, reply))
    }
}

/// Whether the agent running under the host is the one to attach to, and
/// with which number: running, on the conversation being restored, and
/// started as this start would start it — or differing only in a
/// placeholder this IDE's proxy still honours, or however it was started
/// for a client that only attaches. The number is the
/// restore's when it is this agent process's, and 0 otherwise: everything
/// this process said is then new to the chat.
fn attachable(
    status: &ControlEvent,
    start: &HostedStart,
    restore: Option<&Restore>,
) -> Option<(String, u64)> {
    let ControlEvent::Status {
        running: true,
        epoch: Some(epoch),
        fingerprint,
        stable,
        token,
        sessions,
        turn,
        ..
    } = status
    else {
        return None;
    };
    let restore = restore?;
    if !sessions.contains(&restore.session) {
        return None;
    }
    let same = fingerprint.as_deref() == Some(start.fingerprint().as_str());
    let honoured = stable.as_deref() == Some(start.stable().as_str())
        && token
            .as_deref()
            .is_none_or(|token| Some(token) == start.token() || crate::authproxy::honours(token));
    // A client that only keeps what runs — the keeper — attaches to the
    // conversation's agent however it was started: it starts nothing, so
    // there is no start of its own to compare. Nor is an agent in a turn
    // started again because this start differs (a node or Task found
    // elsewhere by this window's probe, an IDE update): starting stops it
    // first, and the turn with it (2026-12-06). The start in force is
    // this one's at the agent's next spawn.
    if !(same || honoured || restore.attach_only || *turn) {
        return None;
    }
    let have = restore
        .have
        .as_ref()
        .filter(|numbered| numbered.epoch == *epoch)
        .map_or(0, |numbered| numbered.seq);
    Some((epoch.clone(), have))
}

/// Set up: attach to the agent running, or start one, and open its ACP
/// stream.
async fn setup(
    host: &HostAgent,
    start: &HostedStart,
    restore: Option<&Restore>,
    epoch_slot: &Mutex<Option<String>>,
) -> Result<(Stream, Hosting, u64), String> {
    let mut control = Control::open(host).await?;
    control
        .send(&ControlRequest::Status {
            agent: host.name.clone(),
        })
        .await?;
    let status = control
        .until(|ev| matches!(ev, ControlEvent::Status { agent, .. } if *agent == host.name))
        .await?;
    let found = attachable(&status, start, restore);
    let attached = found.is_some();
    let (epoch, have) = match found {
        Some(found) => found,
        // Attach or nothing: a client that only keeps what runs starts
        // nothing of its own.
        None if restore.is_some_and(|r| r.attach_only) => {
            return Err(
                "no agent of this conversation runs in this container; nothing was started".into(),
            );
        }
        None => {
            control
                .send(&ControlRequest::Start {
                    agent: host.name.clone(),
                    argv: start.argv.clone(),
                    env: start.env.clone(),
                    cwd: start.cwd.clone(),
                    fingerprint: start.fingerprint(),
                    stable: start.stable(),
                })
                .await?;
            let started = control
                .until(|ev| match ev {
                    ControlEvent::Started { agent, .. } | ControlEvent::Failed { agent, .. } => {
                        *agent == host.name
                    }
                    _ => false,
                })
                .await?;
            match started {
                ControlEvent::Started { epoch, .. } => (epoch, 0),
                ControlEvent::Failed { error, .. } => {
                    return Err(match start.argv.first() {
                        Some(program) if error.contains("ENOENT") => format!(
                            "`{program}` is not installed where this chat's agent runs — the \
                             environment's container has no such command"
                        ),
                        _ => format!("the agent did not start: {error}"),
                    });
                }
                _ => unreachable!("until took only these"),
            }
        }
    };
    if let Ok(mut slot) = epoch_slot.lock() {
        *slot = Some(epoch.clone());
    }
    // A client that only keeps what runs (the keeper) takes no agent
    // another client has.
    let if_free = restore.is_some_and(|r| r.attach_only);
    let (stream, reply) = Stream::attach(host, have, if_free).await?;
    match reply {
        AttachReply::Attached(answer) if answer.epoch == epoch => {
            if answer.oldest > have + 1 && have > 0 {
                tracing::warn!(
                    "agent {}: its journal no longer holds {}..{}; the chat's record misses them",
                    host.name,
                    have + 1,
                    answer.oldest - 1
                );
            }
            Ok((stream, Hosting { attached, answer }, have))
        }
        AttachReply::Attached(_) => {
            Err("the agent host replaced the agent while it was being reached".into())
        }
        // Another client has it: said as is, for the keeper to try again
        // once that client goes — the window it is taking over from, which
        // goes within seconds — and to stop trying when it is the one
        // being taken over.
        AttachReply::Refused(why) if why == HELD_ELSEWHERE => Err(why),
        AttachReply::Refused(why) => {
            // An agent that died at once said why on the control stream.
            let exited = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                control
                    .until(|ev| matches!(ev, ControlEvent::Exited { epoch: e, .. } if *e == epoch)),
            )
            .await;
            match exited {
                Ok(Ok(ControlEvent::Exited {
                    code,
                    signal,
                    stderr,
                    ..
                })) => Err(taste_core::agent_host::Exited {
                    code,
                    signal,
                    stderr,
                }
                .describe()),
                _ => Err(why),
            }
        }
    }
}

/// The JSON-RPC id of a message, as a key.
fn id_key(id: &Value) -> String {
    id.to_string()
}

fn is_request(msg: &Value) -> bool {
    msg.get("method").is_some() && msg.get("id").is_some_and(|id| !id.is_null())
}

fn is_response(msg: &Value) -> bool {
    msg.get("method").is_none() && msg.get("id").is_some_and(|id| !id.is_null())
}

/// What the pump keeps between the host and the session.
struct State {
    epoch: String,
    /// The highest number the session has been given.
    last: u64,
    /// The session's requests out, by id: their methods.
    out: HashMap<String, (Value, String)>,
    /// The session's `session/prompt` waiting on its turn's end.
    prompt: Option<Value>,
    /// Its [`AWAIT_TURN`] for a turn it attached to.
    await_turn: Option<Value>,
    /// Turns' ends with nobody waiting on them yet: one a session that
    /// attached mid-turn has not asked for, or a turn the host began that
    /// its [`AWAIT_TURN`] has not reached here for.
    ended: std::collections::VecDeque<Ended>,
    /// The agent's requests the session holds unanswered.
    asked: HashSet<String>,
    /// Those the host answered itself meanwhile: the session's own answer
    /// goes nowhere.
    answered: HashSet<String>,
    /// Turns the host began itself (`prompted`) that nothing here waits
    /// on, not yet ended.
    host_turns: usize,
    /// The session's prompts sent while such a turn runs, sent when it
    /// ends.
    held: Vec<String>,
    to_lib: futures::channel::mpsc::UnboundedSender<std::io::Result<String>>,
}

enum Heard {
    Fine,
    /// The agent exited: the session ends with this.
    Exited(String),
    /// Another client took the agent over.
    Superseded,
}

impl State {
    fn give(&self, msg: &Value) {
        if let Ok(line) = serde_json::to_string(msg) {
            let _ = self.to_lib.unbounded_send(Ok(line));
        }
    }

    /// A line from the host.
    fn heard(&mut self, line: &str) -> Heard {
        let Ok(envelope) = serde_json::from_str::<Envelope>(line) else {
            tracing::warn!("agent host: a line that is not an envelope: {line:.200}");
            return Heard::Fine;
        };
        if let Some(exited) = envelope.exited {
            return Heard::Exited(exited.describe());
        }
        if envelope.superseded {
            return Heard::Superseded;
        }
        if let Some(seq) = envelope.seq {
            if !envelope.again {
                if seq <= self.last {
                    return Heard::Fine;
                }
                self.last = seq;
            }
        }
        if let Some(kept) = envelope.kept {
            let key = id_key(&kept.id);
            tracing::info!(
                "agent host: answered the agent's {} itself while no IDE was attached: {}",
                kept.method,
                kept.answer
            );
            if self.asked.remove(&key) {
                self.answered.insert(key);
                self.give(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "$/cancel_request",
                    "params": { "requestId": kept.id },
                }));
            }
            return Heard::Fine;
        }
        if let Some(ended) = envelope.ended {
            self.end_turn(ended);
            return Heard::Fine;
        }
        if let Some(prompted) = envelope.prompted {
            if self.prompt.is_none() && self.await_turn.is_none() {
                self.host_turns += 1;
            }
            let text = prompted
                .prompt
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            let mut params = serde_json::json!({
                "sessionId": prompted.session,
                "update": {
                    "sessionUpdate": "user_message_chunk",
                    "content": { "type": "text", "text": text },
                },
            });
            if let Some(seq) = envelope.seq {
                params["_meta"] = serde_json::json!({
                    SEQ_META: seq,
                    EPOCH_META: self.epoch.clone(),
                });
            }
            // Followed by the session only when nothing here waits on a
            // turn already, which is when this one is counted.
            if self.prompt.is_none() && self.await_turn.is_none() {
                params["_meta"][TURN_BEGAN_META] = prompted.since.into();
            }
            self.give(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": params,
            }));
            return Heard::Fine;
        }
        let Some(mut msg) = envelope.msg else {
            return Heard::Fine;
        };
        if is_request(&msg) {
            let key = id_key(&msg["id"]);
            if envelope.again && self.asked.contains(&key) {
                return Heard::Fine;
            }
            self.asked.insert(key);
        } else if is_response(&msg) {
            let key = id_key(&msg["id"]);
            self.out.remove(&key);
            if self.prompt.as_ref().map(id_key) == Some(key) {
                self.prompt = None;
            }
        } else if matches!(
            msg.get("method").and_then(Value::as_str),
            Some("session/update" | crate::tasks::SDK_MESSAGE)
        ) {
            if let (Some(seq), Some(params)) = (envelope.seq, msg.get_mut("params")) {
                if let Some(params) = params.as_object_mut() {
                    let meta = params
                        .entry("_meta")
                        .or_insert_with(|| Value::Object(Default::default()));
                    if let Some(meta) = meta.as_object_mut() {
                        meta.insert(SEQ_META.into(), seq.into());
                        meta.insert(EPOCH_META.into(), self.epoch.clone().into());
                    }
                }
            }
        }
        self.give(&msg);
        Heard::Fine
    }

    /// A turn's end, answered to whatever waits on it.
    fn end_turn(&mut self, ended: Ended) {
        let Some(id) = self.prompt.take().or_else(|| self.await_turn.take()) else {
            // A turn the host began, whose wait has not come yet, or the
            // turn a session attached to before it asks: kept for the
            // wait.
            self.host_turns = self.host_turns.saturating_sub(1);
            self.ended.push_back(ended);
            return;
        };
        self.out.remove(&id_key(&id));
        let reply = match (ended.result, ended.error) {
            (_, Some(error)) if !error.is_null() => {
                serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": error })
            }
            (result, _) => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result.unwrap_or_else(|| serde_json::json!({ "stopReason": "end_turn" })),
            }),
        };
        self.give(&reply);
    }

    /// A line from the session: `Some` to send on to the host.
    fn said(&mut self, line: String) -> Option<String> {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            return Some(line);
        };
        if is_request(&msg) {
            let id = msg["id"].clone();
            let method = msg["method"].as_str().unwrap_or_default().to_string();
            if method == AWAIT_TURN {
                // A wait on the turn running: one the host began is now
                // waited on, so its end answers this rather than counting.
                match self.ended.pop_front() {
                    Some(ended) => {
                        self.await_turn = Some(id);
                        self.end_turn(ended);
                    }
                    None => {
                        self.host_turns = self.host_turns.saturating_sub(1);
                        self.await_turn = Some(id);
                    }
                }
                return None;
            }
            if method == "session/prompt" {
                if self.host_turns > 0 {
                    // The agent is in a turn the host began: this one
                    // follows it.
                    self.held.push(line);
                    return None;
                }
                self.prompt = Some(id.clone());
            }
            self.out.insert(id_key(&id), (id, method));
        } else if is_response(&msg) {
            let key = id_key(&msg["id"]);
            if self.answered.remove(&key) {
                return None;
            }
            self.asked.remove(&key);
        }
        Some(line)
    }

    /// Attached again with `answer`: what the session asked over the
    /// stream that went is answered now, since nothing else will — but a
    /// prompt whose turn the host has keeps waiting for its end.
    fn reattached(&mut self, answer: &AttachAnswer) {
        let prompt = self.prompt.as_ref().map(id_key);
        let lost: Vec<(Value, String)> = self
            .out
            .iter()
            .filter(|(key, _)| Some(*key) != prompt.as_ref())
            .map(|(_, sent)| sent.clone())
            .collect();
        for (id, method) in lost {
            self.out.remove(&id_key(&id));
            self.give(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32603,
                    "message": format!(
                        "the IDE's connection to the agent dropped while {method} was on its \
                         way; it may or may not have reached the agent"
                    ),
                },
            }));
        }
        if self.prompt.is_some() && answer.turn.is_none() {
            // The host has no turn and none ended since: the prompt never
            // reached it.
            if let Some(id) = self.prompt.take() {
                self.out.remove(&id_key(&id));
                self.give(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32603,
                        "message": "the prompt did not reach the agent: the IDE's connection to \
                                    it dropped as it was sent",
                    },
                }));
            }
        }
    }
}

/// Why a session ends when another client took its agent over: the IDE
/// that came back, from the keeper that held the agent meanwhile.
pub const SUPERSEDED: &str = "another client attached to this agent and has it now";

/// How a session's end begins when its attachment went and the host could
/// not be reached again: the agent may well be running still, so a client
/// that keeps it (the keeper) attaches again rather than calling it ended.
pub const HOST_AWAY: &str = "the agent's host went away";

/// The waits before each further attach, once one after a lost attachment
/// could not reach the host: about fifteen seconds in all.
const REATTACH_WAITS: [std::time::Duration; 4] = [
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(4),
    std::time::Duration::from_secs(8),
];

/// [`Stream::attach`], tried again after each of [`REATTACH_WAITS`] while
/// the host cannot be reached. An answer — attached, or refused — is final.
async fn reattach(
    host: &HostAgent,
    have: u64,
    if_free: bool,
) -> Result<(Stream, AttachReply), String> {
    let mut last = match Stream::attach(host, have, if_free).await {
        Ok(attached) => return Ok(attached),
        Err(why) => why,
    };
    for wait in REATTACH_WAITS {
        tracing::info!(
            "agent {}: could not attach again ({last}); trying again in {}s",
            host.name,
            wait.as_secs()
        );
        tokio::time::sleep(wait).await;
        match Stream::attach(host, have, if_free).await {
            Ok(attached) => return Ok(attached),
            Err(why) => last = why,
        }
    }
    Err(last)
}

#[allow(clippy::too_many_arguments)]
async fn pump(
    host: HostAgent,
    start: HostedStart,
    restore: Option<Restore>,
    to_lib: futures::channel::mpsc::UnboundedSender<std::io::Result<String>>,
    mut from_lib: futures::channel::mpsc::UnboundedReceiver<String>,
    ready: tokio::sync::oneshot::Sender<Result<Hosting, String>>,
    go: tokio::sync::oneshot::Receiver<()>,
    epoch_slot: Arc<Mutex<Option<String>>>,
    exit: Arc<Mutex<Option<String>>>,
) {
    use futures::StreamExt as _;
    let if_free = restore.as_ref().is_some_and(|r| r.attach_only);
    let (mut stream, hosting, have) =
        match setup(&host, &start, restore.as_ref(), &epoch_slot).await {
            Ok(set) => set,
            Err(message) => {
                let _ = ready.send(Err(message));
                return;
            }
        };
    let mut state = State {
        epoch: hosting.answer.epoch.clone(),
        last: have,
        out: HashMap::new(),
        prompt: None,
        await_turn: None,
        ended: Default::default(),
        asked: HashSet::new(),
        answered: HashSet::new(),
        host_turns: 0,
        held: Vec::new(),
        to_lib,
    };
    if ready.send(Ok(hosting)).is_err() || go.await.is_err() {
        return;
    }
    let end = |state: &State, message: String| {
        if let Ok(mut slot) = exit.lock() {
            *slot = Some(message.clone());
        }
        let _ = state
            .to_lib
            .unbounded_send(Err(std::io::Error::other(message)));
    };
    loop {
        tokio::select! {
            line = stream.lines.next_line() => match line {
                Ok(Some(line)) => {
                    match state.heard(&line) {
                        Heard::Fine => {}
                        Heard::Exited(message) => {
                            end(&state, message);
                            return;
                        }
                        Heard::Superseded => {
                            // The agent is the other client's now, under the
                            // same epoch, so this session's stop must not
                            // reach it: a window displaced by its keeper
                            // ended its session, as a close does, and its
                            // stop killed the agent mid-turn under the
                            // keeper that had just taken it (2026-12-06).
                            if let Ok(mut slot) = epoch_slot.lock() {
                                *slot = None;
                            }
                            end(&state, SUPERSEDED.into());
                            return;
                        }
                    }
                    // A turn the host began has ended: what the session
                    // sent meanwhile goes now — not while the session still
                    // waits on that turn.
                    if state.host_turns == 0
                        && state.await_turn.is_none()
                        && !state.held.is_empty()
                    {
                        for line in std::mem::take(&mut state.held) {
                            if let Some(mut line) = state.said(line) {
                                line.push('\n');
                                let _ = stream.write.write_all(line.as_bytes()).await;
                            }
                        }
                    }
                }
                // The attachment went, and the agent did not: attach again
                // and carry on from the highest number seen — tried
                // [`REATTACH_WAITS`] more times when the host cannot be
                // reached, since what took the attachment (an ssh blip, a
                // VM paused and going on, a bridge restarting) is often
                // over in seconds, and a session ended here leaves its
                // agent with no client at all.
                _ => match reattach(&host, state.last, if_free).await {
                    Ok((again, AttachReply::Attached(answer))) if answer.epoch == state.epoch => {
                        tracing::info!(
                            "agent {}: attached again after its attachment went, from {}",
                            host.name,
                            state.last
                        );
                        stream = again;
                        state.reattached(&answer);
                    }
                    Ok((_, AttachReply::Attached(_))) => {
                        end(&state, "the agent host now runs another agent in this one's place".into());
                        return;
                    }
                    // Another client took it while this one was away.
                    Ok((_, AttachReply::Refused(why))) if why == HELD_ELSEWHERE => {
                        end(&state, SUPERSEDED.into());
                        return;
                    }
                    Ok((_, AttachReply::Refused(why))) => {
                        end(&state, format!("the agent is gone: {why}"));
                        return;
                    }
                    Err(why) => {
                        end(&state, format!("{HOST_AWAY}: {why}"));
                        return;
                    }
                },
            },
            line = from_lib.next() => match line {
                Some(line) => {
                    if let Some(mut line) = state.said(line) {
                        line.push('\n');
                        // A write to a stream that went is noticed by the
                        // read above, which attaches again.
                        let _ = stream.write.write_all(line.as_bytes()).await;
                    }
                }
                // The session is over: detach, and leave the agent running.
                None => return,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> (
        State,
        futures::channel::mpsc::UnboundedReceiver<std::io::Result<String>>,
    ) {
        let (to_lib, rx) = futures::channel::mpsc::unbounded();
        (
            State {
                epoch: "e1".into(),
                last: 0,
                out: HashMap::new(),
                prompt: None,
                await_turn: None,
                ended: Default::default(),
                asked: HashSet::new(),
                answered: HashSet::new(),
                host_turns: 0,
                held: Vec::new(),
                to_lib,
            },
            rx,
        )
    }

    fn drain(
        rx: &mut futures::channel::mpsc::UnboundedReceiver<std::io::Result<String>>,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(Ok(line)) = rx.try_recv() {
            out.push(serde_json::from_str(&line).unwrap());
        }
        out
    }

    fn update(seq: u64, text: &str) -> String {
        serde_json::json!({
            "seq": seq,
            "msg": {"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s", "update": {"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": text}}}},
        })
        .to_string()
    }

    /// Each update reaches the session numbered, in its notification's
    /// `_meta`, once: a replay that overlaps what arrived — or anything at
    /// or below the number the session began from — is dropped.
    #[test]
    fn an_update_is_given_once_with_its_number() {
        let (mut state, mut rx) = state();
        state.last = 2;
        for line in [
            update(2, "old"),
            update(3, "a"),
            update(4, "b"),
            update(3, "a"),
        ] {
            assert!(matches!(state.heard(&line), Heard::Fine));
        }
        let given = drain(&mut rx);
        assert_eq!(given.len(), 2, "{given:?}");
        assert_eq!(given[0]["params"]["_meta"][SEQ_META], 3);
        assert_eq!(given[0]["params"]["_meta"][EPOCH_META], "e1");
        assert_eq!(given[1]["params"]["update"]["content"]["text"], "b");
        assert_eq!(state.last, 4);
    }

    /// What Claude Code says of a subagent becomes an update of the chat's
    /// (`crate::tasks`), and is numbered as one: a window that comes back
    /// asks for what it missed by the highest number it holds.
    #[test]
    fn a_subagents_report_is_numbered_as_an_update_is() {
        let (mut state, mut rx) = state();
        let line = serde_json::json!({
            "seq": 4,
            "msg": {"jsonrpc": "2.0", "method": crate::tasks::SDK_MESSAGE, "params": {
                "sessionId": "s", "message": {"subtype": "task_started"}}},
        });
        assert!(matches!(state.heard(&line.to_string()), Heard::Fine));
        let given = drain(&mut rx);
        assert_eq!(given[0]["params"]["_meta"][SEQ_META], 4);
        assert_eq!(given[0]["params"]["_meta"][EPOCH_META], "e1");
    }

    /// A turn's end that the host sends as `ended` answers the prompt
    /// waiting on it, or the session's wait for a turn it attached to —
    /// and one that comes before either waits for it.
    #[test]
    fn a_turn_end_answers_whoever_waits_on_it() {
        let (mut state, mut rx) = state();
        assert!(state
            .said(r#"{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{}}"#.into())
            .is_some());
        state.heard(r#"{"seq":5,"ended":{"session":"s","result":{"stopReason":"end_turn"}}}"#);
        let given = drain(&mut rx);
        assert_eq!(given[0]["id"], 7);
        assert_eq!(given[0]["result"]["stopReason"], "end_turn");
        assert!(state.out.is_empty() && state.prompt.is_none());

        // Before the wait is asked: kept, and given when it is.
        state.heard(r#"{"seq":6,"ended":{"session":"s","result":{"stopReason":"cancelled"}}}"#);
        assert!(drain(&mut rx).is_empty());
        let asked = format!(r#"{{"jsonrpc":"2.0","id":9,"method":"{AWAIT_TURN}","params":{{}}}}"#);
        assert!(state.said(asked).is_none(), "never sent to the host");
        let given = drain(&mut rx);
        assert_eq!(given[0]["id"], 9);
        assert_eq!(given[0]["result"]["stopReason"], "cancelled");
    }

    /// A turn the host began with a prompt handed over to it reaches the
    /// session as the user's message, numbered and marked with when it
    /// began; the session's wait on it is answered with its end, whether
    /// the end comes first or the wait; and a prompt the session sends
    /// before its wait is held until the turn is over.
    #[test]
    fn a_turn_the_host_began_is_shown_followed_and_waited_on() {
        let (mut state, mut rx) = state();
        let wait = |id: u64| {
            format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{AWAIT_TURN}","params":{{}}}}"#)
        };
        state.heard(
            r#"{"seq":3,"prompted":{"session":"s","prompt":[{"type":"text","text":"one"},{"type":"text","text":"two"}],"since":1}}"#,
        );
        let given = drain(&mut rx);
        assert_eq!(
            given[0]["params"]["update"]["sessionUpdate"],
            "user_message_chunk"
        );
        assert_eq!(
            given[0]["params"]["update"]["content"]["text"],
            "one\n\ntwo"
        );
        assert_eq!(given[0]["params"]["_meta"][SEQ_META], 3);
        assert_eq!(given[0]["params"]["_meta"][TURN_BEGAN_META], 1);
        // The session's wait reaches here first; the end answers it.
        assert!(state.said(wait(9)).is_none());
        state.heard(r#"{"seq":4,"ended":{"session":"s","result":{"stopReason":"end_turn"}}}"#);
        let given = drain(&mut rx);
        assert_eq!(given[0]["id"], 9);
        assert_eq!(given[0]["result"]["stopReason"], "end_turn");
        assert_eq!(state.host_turns, 0);

        // The end first, then the wait: answered at once.
        state.heard(r#"{"seq":5,"prompted":{"session":"s","prompt":[],"since":2}}"#);
        drain(&mut rx);
        state.heard(r#"{"seq":6,"ended":{"session":"s","result":{"stopReason":"end_turn"}}}"#);
        assert!(drain(&mut rx).is_empty(), "nobody waits yet");
        assert!(state.said(wait(10)).is_none());
        assert_eq!(drain(&mut rx)[0]["id"], 10);
        assert!(state.ended.is_empty());

        // A prompt before the wait is held while the turn runs, and while
        // the wait is out; it goes once the turn is over.
        state.heard(r#"{"seq":7,"prompted":{"session":"s","prompt":[],"since":3}}"#);
        drain(&mut rx);
        assert!(state
            .said(r#"{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{}}"#.into())
            .is_none());
        assert_eq!(state.held.len(), 1);
        assert!(state.said(wait(11)).is_none());
        assert_eq!(state.host_turns, 0);
        assert!(state.await_turn.is_some(), "the held prompt waits on this");
        state.heard(r#"{"seq":8,"ended":{"session":"s","result":{"stopReason":"end_turn"}}}"#);
        assert_eq!(drain(&mut rx)[0]["id"], 11);
        assert!(state.await_turn.is_none());
        let line = state.held.pop().unwrap();
        assert!(state.said(line).is_some(), "sent once the turn is over");
        assert!(state.prompt.is_some());

        // While the session's own prompt runs, the host begins nothing it
        // follows: its message is not marked.
        state.heard(r#"{"seq":9,"prompted":{"session":"s","prompt":[],"since":4}}"#);
        assert!(drain(&mut rx)[0]["params"]["_meta"]
            .get(TURN_BEGAN_META)
            .is_none());
    }

    /// A request the agent waits on, asked again after an attach, is not
    /// given twice; one the host answered itself is withdrawn from the
    /// session, whose own late answer then goes nowhere.
    #[test]
    fn a_request_asked_again_is_given_once_and_one_kept_is_withdrawn() {
        let (mut state, mut rx) = state();
        let ask = |again: bool| {
            serde_json::json!({ "seq": 3, "again": again, "msg": {"jsonrpc": "2.0", "id": 0,
                "method": "session/request_permission", "params": {}}})
            .to_string()
        };
        state.heard(&ask(false));
        state.heard(&ask(true));
        assert_eq!(drain(&mut rx).len(), 1);
        state.heard(
            r#"{"seq":4,"kept":{"method":"session/request_permission","id":0,"params":{},"answer":{"result":{}}}}"#,
        );
        let given = drain(&mut rx);
        assert_eq!(given[0]["method"], "$/cancel_request");
        assert_eq!(given[0]["params"]["requestId"], 0);
        assert!(state
            .said(r#"{"jsonrpc":"2.0","id":0,"result":{"outcome":{"outcome":"cancelled"}}}"#.into())
            .is_none());
    }

    /// Attached again: what the session asked is answered, since nothing
    /// will be over the stream that went — but a prompt whose turn the
    /// host has goes on waiting, and one it has not is said to be lost.
    #[test]
    fn what_was_asked_over_a_lost_attachment_is_answered() {
        let (mut state, mut rx) = state();
        state.said(r#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{}}"#.into());
        state.said(r#"{"jsonrpc":"2.0","id":2,"method":"session/set_mode","params":{}}"#.into());
        let answer = |turn: bool| AttachAnswer {
            epoch: "e1".into(),
            pid: 1,
            seq: 0,
            oldest: 1,
            initialize: None,
            sessions: Vec::new(),
            turn: turn.then(|| taste_core::agent_host::HostedTurn {
                since: 0,
                session: "s".into(),
                ended: false,
            }),
        };
        state.reattached(&answer(true));
        let given = drain(&mut rx);
        assert_eq!(given.len(), 1);
        assert_eq!(given[0]["id"], 2);
        assert!(given[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("session/set_mode"));
        assert!(state.prompt.is_some());
        state.reattached(&answer(false));
        let given = drain(&mut rx);
        assert_eq!(given[0]["id"], 1);
        assert!(given[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("did not reach"));
    }

    /// The agent's exit ends the session with what it said, in the words
    /// the chat already reads an agent's death in.
    #[test]
    fn an_exit_ends_the_session_with_its_status() {
        let (mut state, _rx) = state();
        let Heard::Exited(message) =
            state.heard(r#"{"exited":{"code":1,"signal":null,"stderr":"Error: boom"}}"#)
        else {
            panic!("an exit");
        };
        assert_eq!(message, "Process exited with exit status: 1: Error: boom");
    }

    /// Who is attached to: the agent on the conversation being restored,
    /// started as this start would start it, or with only a placeholder
    /// apart; anything else is started afresh. The number asked from is
    /// the restore's only when it is this agent process's. An agent in a
    /// turn is attached to however it was started, since starting it again
    /// would stop the turn.
    #[test]
    fn an_agent_is_attached_to_only_when_it_is_this_conversation_s() {
        let start = HostedStart {
            argv: vec!["node".into()],
            env: vec![("ANTHROPIC_AUTH_TOKEN".into(), "sk-ant-taste-new".into())],
            cwd: "/w".into(),
        };
        let mut old = start.clone();
        old.env[0].1 = "sk-ant-taste-old".into();
        let in_turn = |of: &HostedStart, sessions: &[&str], turn: bool| ControlEvent::Status {
            agent: "chat".into(),
            running: true,
            epoch: Some("e1".into()),
            pid: Some(9),
            fingerprint: Some(of.fingerprint()),
            stable: Some(of.stable()),
            token: of.token().map(str::to_string),
            sessions: sessions.iter().map(|s| s.to_string()).collect(),
            turn,
        };
        let status = |of: &HostedStart, sessions: &[&str]| in_turn(of, sessions, false);
        let restore = |have: Option<(&str, u64)>| Restore {
            session: "s1".into(),
            history_here: true,
            have: have.map(|(epoch, seq)| taste_core::chatarchive::Numbered {
                epoch: epoch.into(),
                seq,
            }),
            attach_only: false,
        };
        assert_eq!(
            attachable(
                &status(&start, &["s1"]),
                &start,
                Some(&restore(Some(("e1", 40))))
            ),
            Some(("e1".into(), 40))
        );
        assert_eq!(
            attachable(
                &status(&start, &["s1"]),
                &start,
                Some(&restore(Some(("e0", 40))))
            ),
            Some(("e1".into(), 0)),
            "a number of another agent process's asks for everything"
        );
        assert_eq!(
            attachable(&status(&start, &["s2"]), &start, Some(&restore(None))),
            None
        );
        assert_eq!(attachable(&status(&start, &["s1"]), &start, None), None);
        // A placeholder this process's proxy never issued: started afresh.
        assert_eq!(
            attachable(&status(&old, &["s1"]), &start, Some(&restore(None))),
            None
        );
        let mut other = start.clone();
        other.argv.push("--flag".into());
        assert_eq!(
            attachable(&status(&other, &["s1"]), &start, Some(&restore(None))),
            None
        );
        // ...unless it is in a turn, which a start would stop: attached to,
        // its own conversation's only.
        assert_eq!(
            attachable(
                &in_turn(&other, &["s1"], true),
                &start,
                Some(&restore(None))
            ),
            Some(("e1".into(), 0))
        );
        assert_eq!(
            attachable(
                &in_turn(&other, &["s2"], true),
                &start,
                Some(&restore(None))
            ),
            None
        );
        // A client that only attaches takes the conversation's agent however
        // it was started — and still only that conversation's.
        let only = Restore {
            attach_only: true,
            ..restore(None)
        };
        assert_eq!(
            attachable(&status(&other, &["s1"]), &start, Some(&only)),
            Some(("e1".into(), 0))
        );
        assert_eq!(
            attachable(&status(&other, &["s2"]), &start, Some(&only)),
            None
        );
        let stopped = ControlEvent::Status {
            agent: "chat".into(),
            running: false,
            epoch: None,
            pid: None,
            fingerprint: None,
            stable: None,
            token: None,
            sessions: Vec::new(),
            turn: false,
        };
        assert_eq!(attachable(&stopped, &start, Some(&restore(None))), None);
    }
}
