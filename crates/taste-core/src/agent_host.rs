//! An agent that runs under its container's agent host, as both ends of
//! the IDE see it (docs/spikes/agent-continuity.md, phase 2).
//!
//! The host (`taste_devcontainer::channel`) owns the agent process; the IDE
//! reaches it through the environment channel's attachment on two service
//! codes the IDE opens: **Control**, where the IDE asks for an agent to be
//! started, stopped, or described and hears that one exited, and **ACP**,
//! where the agent's own protocol travels, numbered by the host so that an
//! IDE that comes back can ask for what it missed and nothing it has.
//!
//! The types here are the wire, both ways, so the session that speaks it
//! (`taste_acp::session`) and the tests that drive the host directly read
//! one definition. [`HostLink`] is how a session opens those streams
//! without knowing what an environment channel is.

use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};

/// The two things an IDE opens on the agent host, as opposed to the ones
/// the container's clients open (MCP, auth, tasks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostService {
    /// The agent's ACP stream: an [`AttachRequest`] line first, then ACP.
    Acp,
    /// JSON lines: [`ControlRequest`] in, [`ControlEvent`] out.
    Control,
}

/// A stream being opened to the agent host.
pub type Opening =
    Pin<Box<dyn Future<Output = anyhow::Result<tokio::io::DuplexStream>> + Send + 'static>>;

/// How a session reaches its environment's agent host: whatever attachment
/// is current, attached again if the last one went. Implemented over the
/// environment channel, and over the supervisor that keeps one.
pub trait HostLink: Send + Sync + 'static {
    fn open(&self, service: HostService) -> Opening;
}

/// What an IDE says on a control stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControlRequest {
    /// Describe agent `agent`: [`ControlEvent::Status`].
    Status { agent: String },
    /// Start agent `agent` with this command line, stopping whatever runs
    /// under that name first: [`ControlEvent::Started`] or
    /// [`ControlEvent::Failed`].
    Start {
        agent: String,
        argv: Vec<String>,
        env: Vec<(String, String)>,
        cwd: String,
        /// The whole start, hashed: argv, environment, and directory.
        fingerprint: String,
        /// The same without the credential's placeholder and the proxy's
        /// address, which change at every spawn while the agent does not.
        stable: String,
    },
    /// Stop agent `agent` if `epoch` is the one running, and say
    /// [`ControlEvent::Stopped`] either way.
    Stop { agent: String, epoch: String },
    /// The keep-awake leases: those in force, and the journal's entries
    /// numbered above `after` ([`ControlEvent::Leases`]).
    Leases { after: u64 },
    /// A prompt for agent `agent`'s session `session`, sent by the host
    /// itself once no turn runs — at once if none does: what an IDE that
    /// is going away hands over of the messages waiting behind a turn
    /// ([`ControlEvent::After`]). `prompt` is ACP content blocks.
    After {
        agent: String,
        session: String,
        prompt: Vec<serde_json::Value>,
    },
}

/// What the host says on a control stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "ev", rename_all = "snake_case")]
pub enum ControlEvent {
    Status {
        agent: String,
        running: bool,
        #[serde(default)]
        epoch: Option<String>,
        #[serde(default)]
        pid: Option<u32>,
        #[serde(default)]
        fingerprint: Option<String>,
        #[serde(default)]
        stable: Option<String>,
        /// The placeholder it spends with, so an IDE can tell whether its
        /// proxy still honours it.
        #[serde(default)]
        token: Option<String>,
        #[serde(default)]
        sessions: Vec<String>,
        #[serde(default)]
        turn: bool,
    },
    Started {
        agent: String,
        epoch: String,
        pid: u32,
    },
    Failed {
        agent: String,
        error: String,
    },
    Stopped {
        agent: String,
    },
    /// The answer to [`ControlRequest::Leases`].
    Leases {
        /// The leases in force now, oldest first.
        active: Vec<Lease>,
        /// What happened to leases, numbered from 1, above the `after` asked.
        entries: Vec<LeaseEntry>,
    },
    /// The answer to [`ControlRequest::After`]: how many prompts now wait
    /// for the host to send them.
    After {
        agent: String,
        queued: usize,
    },
    /// Said to every control stream when an agent's process ends.
    Exited {
        agent: String,
        epoch: String,
        #[serde(default)]
        code: Option<i32>,
        #[serde(default)]
        signal: Option<String>,
        #[serde(default)]
        stderr: String,
    },
}

/// The tool an agent keeps its VM running with past its turn: listed by
/// the IDE's MCP server and answered by the agent host, which terminates
/// the agent's MCP connection, so it works with no IDE attached.
pub const KEEP_AWAKE_TOOL: &str = "keep_awake";

/// The tool that ends a [`KEEP_AWAKE_TOOL`] lease, answered the same way.
pub const RELEASE_TOOL: &str = "keep_awake_release";

/// A keep-awake lease in force: a busy marker
/// (`taste_core::busy::LEASE_PREFIX`) an agent asked the host for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    /// `k1`, `k2`, … — the host's own numbering, kept across its restarts.
    pub lease: String,
    pub reason: String,
    /// When it was taken and when it ends, Unix milliseconds.
    pub since: u64,
    pub until: u64,
}

/// One line of the host's lease journal (`leases.journal` in the channel's
/// directory): what an IDE that comes back shows of the stretch it missed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseEntry {
    /// From 1, in order.
    pub n: u64,
    /// When, Unix milliseconds.
    pub at: u64,
    pub op: LeaseOp,
    pub lease: String,
    /// Set on `keep`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Set on `keep`: the minutes granted, after the cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minutes: Option<u64>,
    /// Set on `keep`: when it ends, Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
    /// Whether an IDE was attached when it happened.
    #[serde(default)]
    pub attached: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseOp {
    /// Taken.
    Keep,
    /// Ended by the agent.
    Release,
    /// Ran out.
    Expire,
}

/// The first line an IDE writes on an ACP stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachRequest {
    pub agent: String,
    /// The highest sequence number of this agent's the IDE has recorded,
    /// 0 for none: everything above it is replayed, nothing at or below.
    pub have: u64,
    /// Attach only if no other client has the agent, and otherwise be
    /// refused with [`HELD_ELSEWHERE`] rather than take it: what the
    /// keeper asks, so it never takes an agent from a window, a returning
    /// one included. A host from before this field takes it regardless.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub if_free: bool,
}

/// The host's refusal of an [`AttachRequest::if_free`] while another
/// client has the agent.
pub const HELD_ELSEWHERE: &str = "another client has this agent";

/// The host's first line back: attached, with the agent's state, or why
/// not.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachReply {
    Attached(AttachAnswer),
    Refused(String),
}

/// A running agent as the host has seen it: what an IDE that did not
/// start it takes as if it had.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttachAnswer {
    /// This agent process's own name: sequence numbers are its.
    pub epoch: String,
    pub pid: u32,
    /// The last number it has given a message.
    pub seq: u64,
    /// The oldest number the journal still holds; a `have` below it lost
    /// what lay between.
    pub oldest: u64,
    /// Its `initialize` result.
    #[serde(default)]
    pub initialize: Option<serde_json::Value>,
    #[serde(default)]
    pub sessions: Vec<HostedSession>,
    /// The turn in progress, or one that ended after `have`.
    #[serde(default)]
    pub turn: Option<HostedTurn>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostedSession {
    pub session: String,
    /// ACP `SessionModeState`, as current as the agent's updates made it.
    #[serde(default)]
    pub modes: Option<serde_json::Value>,
    /// ACP `SessionConfigOption`s, likewise.
    #[serde(default)]
    pub config: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedTurn {
    /// When its prompt reached the host, Unix milliseconds.
    pub since: u64,
    pub session: String,
    /// It ended after `have`: its end is in the replay.
    #[serde(default)]
    pub ended: bool,
}

/// Every line the host writes on an ACP stream after its [`AttachReply`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Envelope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// A message from the agent, ids already the IDE's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg: Option<serde_json::Value>,
    /// A request the agent is still waiting on, sent again to a new
    /// attachment whatever its number.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub again: bool,
    /// A turn's end whose prompt came from another attachment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<Ended>,
    /// A request the host answered itself while no IDE listened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<Kept>,
    /// The agent's process ended; the stream ends after this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exited: Option<Exited>,
    /// A prompt the host sent the agent itself ([`ControlRequest::After`]):
    /// a turn begins that no attachment asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompted: Option<Prompted>,
    /// Another attachment took this agent's ACP over; the stream ends after
    /// this, and is not to be attached again by the one it ended.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub superseded: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Prompted {
    pub session: String,
    /// ACP content blocks, as sent.
    #[serde(default)]
    pub prompt: Vec<serde_json::Value>,
    /// When the host sent it, Unix milliseconds.
    #[serde(default)]
    pub since: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ended {
    pub session: String,
    #[serde(default)]
    pub result: Option<serde_json::Value>,
    #[serde(default)]
    pub error: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Kept {
    pub method: String,
    pub id: serde_json::Value,
    #[serde(default)]
    pub params: serde_json::Value,
    /// What the host answered: `{"result": …}` or `{"error": …}`.
    pub answer: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exited {
    #[serde(default)]
    pub code: Option<i32>,
    #[serde(default)]
    pub signal: Option<String>,
    #[serde(default)]
    pub stderr: String,
}

impl Exited {
    /// Said as the ACP crate says a child's exit, so the chat's reading of
    /// an agent's death (`describe_close_error`) reads this one too.
    pub fn describe(&self) -> String {
        let status = match (self.code, &self.signal) {
            (Some(code), _) => code.to_string(),
            (None, Some(signal)) => format!("signal {signal}"),
            (None, None) => "unknown".into(),
        };
        format!("Process exited with exit status: {status}: {}", self.stderr)
    }
}

/// The name an environment's chat agent runs under in its container's
/// agent host: one per environment, so the IDE and the keeper find the
/// same agent.
pub const CHAT_AGENT: &str = "chat";

/// The `_meta` key a session update's host sequence number rides under, on
/// its way from the session's line pump to its notification handler.
pub const SEQ_META: &str = "tasteSeq";

/// The `_meta` key of the agent process (its epoch) the number is its.
pub const EPOCH_META: &str = "tasteEpoch";

/// The `_meta` key that marks the user's message of a turn the host began
/// itself (a prompt an IDE handed over as it went), with when its prompt
/// reached the host, Unix milliseconds: the session follows that turn to
/// its end as one it attached to in the middle of, waiting with
/// [`AWAIT_TURN`].
pub const TURN_BEGAN_META: &str = "tasteTurnBegan";

/// The extension request a session sends to wait for a turn it did not
/// start — one running when it attached — whose answer is that turn's
/// `session/prompt` result. Answered by the session's own line pump; it
/// never reaches the host.
pub const AWAIT_TURN: &str = "_taste/await_turn";

/// The `_meta` key, on a tool call, that says the agent can stop the
/// command its terminal runs: `{"terminal_id": …}`. The host's ACP v2
/// bridge (`acp2.js`) sets it from v2's `capabilities.cancel`, which the
/// Claude Code adapter gives a command running in the background.
pub const TERMINAL_CANCEL_META: &str = "tasteTerminalCancel";

/// The extension request that stops such a command, `{"sessionId",
/// "terminalId"}`: the bridge sends it on as v2's `terminal/cancel`.
pub const TERMINAL_CANCEL: &str = "_taste/terminal_cancel";

/// The `_meta` key, on the tool call that began a subagent's run, that
/// carries how the subagent stands: `{"session" (the agent's own id for
/// it), "run", "state" ("running", "idle", …), "stopReason" ("end_turn",
/// "cancelled", "error"), "error", "model", "background", "report" (what
/// it handed back), "lastMessage" (its last words, once idle),
/// "durationMs", "tokens", "toolUses"}`, each field there only when known.
/// The IDE's ACP client sets it from what Claude Code says beside ACP
/// (`taste_acp`'s `tasks.rs`), and under ACP v2, which runs a subagent as
/// a session of its own, the host's bridge does (`acp2.js`).
pub const SUBAGENT_META: &str = "tasteSubagent";

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire as the host's node program writes and reads it: tagged
    /// lines, snake-case names, and the reply's one key.
    #[test]
    fn the_wire_is_what_the_host_speaks() {
        let start = ControlRequest::Start {
            agent: "chat".into(),
            argv: vec!["node".into()],
            env: vec![("HOME".into(), "/h".into())],
            cwd: "/w".into(),
            fingerprint: "f".into(),
            stable: "s".into(),
        };
        let line = serde_json::to_string(&start).unwrap();
        assert!(
            line.starts_with(r#"{"op":"start","agent":"chat""#),
            "{line}"
        );
        assert!(line.contains(r#""env":[["HOME","/h"]]"#), "{line}");
        let exited: ControlEvent = serde_json::from_str(
            r#"{"ev":"exited","agent":"chat","epoch":"e","code":1,"stderr":"x"}"#,
        )
        .unwrap();
        assert!(matches!(exited, ControlEvent::Exited { code: Some(1), .. }));
        let reply: AttachReply = serde_json::from_str(
            r#"{"attached":{"epoch":"e","pid":3,"seq":9,"oldest":1,"sessions":[{"session":"s"}]}}"#,
        )
        .unwrap();
        let AttachReply::Attached(answer) = reply else {
            panic!("attached");
        };
        assert_eq!(answer.sessions[0].session, "s");
        assert!(answer.turn.is_none());
        let refused: AttachReply = serde_json::from_str(r#"{"refused":"no agent"}"#).unwrap();
        assert_eq!(refused, AttachReply::Refused("no agent".into()));
        assert_eq!(
            serde_json::to_string(&ControlRequest::Leases { after: 3 }).unwrap(),
            r#"{"op":"leases","after":3}"#
        );
        let leases: ControlEvent = serde_json::from_str(
            r#"{"ev":"leases","active":[{"lease":"k2","reason":"build","since":1,"until":2}],
               "entries":[{"n":4,"at":1,"op":"keep","lease":"k2","reason":"build","minutes":30,
               "until":2},{"n":5,"at":3,"op":"expire","lease":"k1"}]}"#,
        )
        .unwrap();
        let ControlEvent::Leases { active, entries } = leases else {
            panic!("leases");
        };
        assert_eq!(active[0].lease, "k2");
        assert_eq!(entries[1].op, LeaseOp::Expire);
        assert!(!entries[1].attached);
        let envelope: Envelope =
            serde_json::from_str(r#"{"seq":4,"msg":{"jsonrpc":"2.0","method":"x"}}"#).unwrap();
        assert_eq!(envelope.seq, Some(4));
        assert!(!envelope.again);
        assert!(!envelope.superseded);
        let after = ControlRequest::After {
            agent: "chat".into(),
            session: "s".into(),
            prompt: vec![serde_json::json!({"type": "text", "text": "hi"})],
        };
        assert_eq!(
            serde_json::to_value(&after).unwrap(),
            serde_json::json!({"op": "after", "agent": "chat", "session": "s",
                "prompt": [{"type": "text", "text": "hi"}]})
        );
        let prompted: Envelope = serde_json::from_str(
            r#"{"seq":7,"prompted":{"session":"s","prompt":[{"type":"text","text":"hi"}],"since":5}}"#,
        )
        .unwrap();
        assert_eq!(prompted.prompted.unwrap().since, 5);
        let superseded: Envelope = serde_json::from_str(r#"{"superseded":true}"#).unwrap();
        assert!(superseded.superseded);
        assert_eq!(
            Exited {
                code: Some(127),
                signal: None,
                stderr: "sh: npx: not found".into()
            }
            .describe(),
            "Process exited with exit status: 127: sh: npx: not found"
        );
    }
}
