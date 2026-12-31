//! One live agent connection and its session.
//!
//! `AgentClient::spawn` starts the agent subprocess (confined; see
//! `sandbox`), drives the ACP connection on the tokio runtime, and exposes
//! two channels: commands in, [`SessionEvent`]s out. The GTK chat pane holds
//! only the channel ends, so nothing UI-side blocks the protocol and nothing
//! protocol-side touches GTK.
//!
//! Session setup surfaces the agent's own knobs to the UI instead of hiding
//! them: authentication methods (from `initialize`), session modes (the
//! agent's permission approach — e.g. Claude Code's default/acceptEdits),
//! and config options (model selection travels here).

use std::path::PathBuf;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AuthMethod, AuthMethodId, AuthenticateRequest, CancelNotification, ContentBlock,
    CreateElicitationRequest, CreateElicitationResponse, CreateTerminalRequest,
    CreateTerminalResponse, ElicitationAction, ElicitationCapabilities,
    ElicitationFormCapabilities, InitializeRequest, InitializeResponse, KillTerminalRequest,
    KillTerminalResponse, LoadSessionRequest, McpServer, McpServerStdio, Meta, NewSessionRequest,
    PermissionOption, PermissionOptionKind, PromptRequest, ReadTextFileRequest,
    ReadTextFileResponse, ReleaseTerminalRequest, ReleaseTerminalResponse,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    ResumeSessionRequest, SelectedPermissionOutcome, SessionConfigId, SessionConfigOption,
    SessionConfigValueId, SessionModeId, SessionModeState, SessionNotification, SessionUpdate,
    SetSessionConfigOptionRequest, SetSessionModeRequest, StopReason, TerminalOutputRequest,
    TextContent, Usage, WaitForTerminalExitRequest, WaitForTerminalExitResponse,
    WriteTextFileRequest, WriteTextFileResponse,
};
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{AcpAgent, AcpAgentConfig, Agent};
use anyhow::Result;

use crate::AgentSpec;

/// The user's answer to an agent permission request.
pub type PermissionReply = tokio::sync::oneshot::Sender<RequestPermissionOutcome>;

/// The user's answer to an agent's questions (an ACP form elicitation).
/// Dropped unanswered, it goes back as `cancel`.
pub type ElicitationReply = tokio::sync::oneshot::Sender<CreateElicitationResponse>;

/// Instructions from the UI to the session task.
pub enum Command {
    /// A full prompt: text plus any attached context blocks (files,
    /// selections, images) — and, for one written while a turn ran, when
    /// and where it was written, for the note it goes out after if it does
    /// wait behind that turn (`taste_core::queued`). One written while a
    /// turn runs goes INTO that turn when the agent steers
    /// ([`AgentClient::steers`]), and waits behind it only when the agent
    /// will not take it there.
    Prompt {
        blocks: Vec<ContentBlock>,
        queued: Option<taste_core::queued::Queued>,
        /// The chat's id for it, by which [`Command::Withdraw`] and
        /// [`Command::Expedite`] name it while it waits.
        id: Option<String>,
    },
    /// Cancel the in-flight turn.
    Cancel,
    /// Drop the prompt with this id while it waits behind the turn, before
    /// the agent sees it ([`SessionEvent::QueuedWithdrawn`]); nothing once
    /// it has gone.
    Withdraw(String),
    /// Stop the in-flight turn and send the prompt with this id next,
    /// dropping every other prompt waiting behind the turn
    /// ([`SessionEvent::QueuedWithdrawn`]); nothing once it has gone.
    Expedite(String),
    /// Cancel the in-flight turn and drop the prompts waiting behind it,
    /// which never reach the agent ([`SessionEvent::QueuedDropped`]).
    CancelAll,
    /// Take the messages waiting behind the turn as one prompt, as they
    /// would have gone after it, for the agent host to send in the IDE's
    /// place ([`AgentClient::hand_over_waiting`]): text alone, up to the
    /// first that carries a picture or a file, which stays
    /// ([`SessionEvent::QueuedHandedOver`]). `None` when nothing waits.
    HandOver(tokio::sync::oneshot::Sender<Option<Vec<ContentBlock>>>),
    /// Follow a turn the agent's host began itself — a prompt an IDE that
    /// went handed over — to its end: [`SessionEvent::TurnRunning`], then
    /// [`SessionEvent::TurnEnded`]. Sent by the session to itself, when the
    /// turn's first update says so (`crate::hosted`).
    FollowHostTurn {
        since: u64,
    },
    Authenticate(AuthMethodId),
    SetMode(SessionModeId),
    SetConfigOption(SessionConfigId, SessionConfigValueId),
    SetConfigBool(SessionConfigId, bool),
}

/// What the chat pane renders.
pub enum SessionEvent {
    /// The agent requires sign-in before a session can start; pick a method
    /// and send [`Command::Authenticate`].
    AuthRequired { methods: Vec<AuthMethod> },
    /// A prompt was rejected (auth expiry, transient agent error). The
    /// connection stays up; when it looks auth-related an AuthRequired
    /// precedes this.
    PromptFailed { message: String },
    /// The agent lost this session — the process behind it died under a
    /// turn, or it was gone before a prompt reached it — and the session
    /// asked for it back with `session/resume` on the same connection,
    /// where it runs and with the IDE's MCP server as before. `cut_turn`:
    /// the turn under way when it died is over, its prompt delivered and
    /// not sent again. Otherwise the prompt that met the loss goes again
    /// after this, once, when `resumed` is `Ok`, and fails with
    /// [`Self::PromptFailed`] when it is not.
    SessionLost {
        why: String,
        cut_turn: bool,
        resumed: Result<(), String>,
    },
    /// The session is live. Carries the session id (persist it to restore
    /// the conversation later via `session/load`) and the agent's control
    /// surface: permission modes and config options (model choice included).
    Ready {
        session_id: String,
        /// True when this is a restored conversation.
        restored: bool,
        /// Whether its history came as ordinary updates before this event
        /// (`session/load`); false when it was resumed without one
        /// (`session/resume`), and its history is the one this machine kept
        /// ([`Restore::history_here`]).
        replayed: bool,
        /// True when a restore was attempted (or wanted) and this fresh
        /// session is the fallback — the UI should say the old
        /// conversation didn't come back, not silently present a blank.
        restore_failed: bool,
        modes: Option<SessionModeState>,
        config_options: Vec<SessionConfigOption>,
    },
    /// The session is attaching to its agent, which kept running under its
    /// container's agent host, rather than starting or resuming one: its
    /// `Ready` follows, then what the host's journal holds above the
    /// chat's last number, up to `through`, as ordinary updates.
    Reattaching { through: u64 },
    /// Streamed session update: message/thought chunks, tool calls, plans,
    /// mode/config change notifications — with the number the agent host
    /// gave it when the agent runs under one, which the chat records beside
    /// it so a later attach asks only for what lies above it.
    Update(SessionUpdate, Option<taste_core::chatarchive::Numbered>),
    /// The session attached to an agent in the middle of a turn — one the
    /// IDE that started it did not see end — whose end comes as
    /// [`SessionEvent::TurnEnded`] like any other. `since` is when its
    /// prompt reached the host, Unix milliseconds.
    TurnRunning { since: u64 },
    /// The agent asked for permission; answer through `reply`.
    Permission {
        request: RequestPermissionRequest,
        reply: PermissionReply,
    },
    /// The agent asked the user questions — Claude Code's AskUserQuestion,
    /// which the adapter sends as a form elicitation, or an MCP server's own
    /// form; answer through `reply`.
    Elicitation {
        request: CreateElicitationRequest,
        reply: ElicitationReply,
    },
    /// The agent took back a permission request or questions it had asked
    /// (`$/cancel_request`): their `reply` is closed now, which is how the
    /// one taken back is told from the rest, and the card asking it comes
    /// down unanswered.
    Withdrawn,
    /// The prompt going out now carries this many more of the messages
    /// that waited behind the last turn, after its own (`join_waiting`):
    /// one turn for all of them, so a later turn ends after them all.
    QueuedJoined { count: usize },
    /// The last `count` prompts waiting behind the turn were dropped by a
    /// [`Command::CancelAll`], and will never be sent.
    QueuedDropped { count: usize },
    /// These prompts, by their ids, were dropped from behind the turn by a
    /// [`Command::Withdraw`] or a [`Command::Expedite`], and will never be
    /// sent.
    QueuedWithdrawn { ids: Vec<String> },
    /// This prompt, by its id, went into the turn under way
    /// (`_session/steering`, [`STEER_METHOD`]): the agent takes it at its
    /// next step and answers it within that turn, so it is delivered, and
    /// nothing is sent after the turn for it.
    Steered { id: Option<String> },
    /// This prompt, by its id, was offered to the turn under way and the
    /// agent would not take it there — no turn was running on its side
    /// any more, or it refused — so it waits behind the turn, as any
    /// prompt to an agent that does not steer.
    SteerDeclined { id: Option<String> },
    /// These prompts, by their ids, were handed to the agent's host, which
    /// sends them after the turn in the IDE's place
    /// ([`Command::HandOver`]): not sent from here.
    QueuedHandedOver { ids: Vec<String> },
    /// `session/cancel` went to the agent for the turn in flight — the
    /// user's Stop, Ctrl+Stop, or a message fast-forwarded past it — so the
    /// IDE ends that turn's own work too: its environment's IDE tool calls
    /// in flight (`taste_core::calls`). The turn itself ends with
    /// [`SessionEvent::TurnEnded`], when the agent says so.
    TurnCancelled,
    /// A turn finished, with the agent's session-cumulative token usage
    /// when it reports one.
    TurnEnded {
        reason: StopReason,
        usage: Option<Usage>,
    },
    /// A mode change was rejected (e.g. an advertised mode that this
    /// session cannot actually enter). Non-fatal.
    ModeChangeFailed {
        mode: SessionModeId,
        message: String,
    },
    /// A config/auth command failed. Non-fatal.
    CommandFailed { message: String },
    /// A select option was set, and the agent answered with every
    /// option's value now — among them the one it chose for a value given
    /// in its own words, a model preference it maps onto its list.
    ConfigSet(Vec<SessionConfigOption>),
    /// The connection ended (process exit or protocol error).
    Closed(Option<String>),
}

pub struct AgentClient {
    pub spec: AgentSpec,
    commands: async_channel::Sender<Command>,
    pub events: async_channel::Receiver<SessionEvent>,
    /// This session's client-served terminals, when the extension is served
    /// at all (container mode only — see [`crate::terminal`]).
    terminals: Option<crate::terminal::Terminals>,
    /// The agent's host, when its container's agent host runs it: dropping
    /// the client detaches and leaves the agent working; [`Self::stop`]
    /// ends it.
    hosted: Option<crate::hosted::HostedHandle>,
    /// What the session says of itself as it goes.
    live: std::sync::Arc<Live>,
    /// The session runs in the keeper, and this is a connection to it
    /// ([`crate::remote`]).
    remote: Option<RemoteHandle>,
}

/// What a session says of itself as it goes, read by its client at any
/// moment.
#[derive(Default)]
pub(crate) struct Live {
    /// Whether the agent takes a message into a running turn
    /// ([`advertises_steering`]); set once its `initialize` is answered.
    pub steers: std::sync::atomic::AtomicBool,
    /// When the running turn began, in milliseconds since the epoch; 0
    /// between turns. Cleared before the turn's end is said.
    pub turn: std::sync::atomic::AtomicU64,
    /// How far the agent has got.
    pub count: tracing_mutex::stdsync::Mutex<crate::count::Counter>,
}

impl Live {
    fn count(&self) -> tracing_mutex::stdsync::MutexGuard<'_, crate::count::Counter> {
        self.count.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A turn under way, in [`Live::turn`] for as long as this lives. Its end
/// ends the message being written.
struct TurnUnderWay<'a>(&'a Live);

impl<'a> TurnUnderWay<'a> {
    fn begin(live: &'a Live) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |since| since.as_millis() as u64);
        live.turn.store(now, std::sync::atomic::Ordering::SeqCst);
        Self(live)
    }
}

impl Drop for TurnUnderWay<'_> {
    fn drop(&mut self) {
        self.0.count().message_over();
        self.0.turn.store(0, std::sync::atomic::Ordering::SeqCst);
    }
}

/// What a client of a session in another process keeps beside its channels.
pub(crate) struct RemoteHandle {
    /// [`AgentClient::hosted`], as the session's own process says it.
    pub hosted: bool,
    /// [`AgentClient::stop`], sent there.
    pub stop: Box<dyn Fn() + Send + Sync>,
}

/// A session's terminals do not outlive it.
///
/// Each one is a `podman exec` the IDE started and nothing else will reap:
/// an agent that died cannot release its own, and a respawn (relocation, a
/// container rebuild, the user switching agents) drops this client. Both
/// ends are covered — the connection task releases when it returns, and
/// this releases when the handle goes — because a respawn is both, in
/// either order.
impl Drop for AgentClient {
    fn drop(&mut self) {
        if let Some(terminals) = &self.terminals {
            terminals.release_all();
        }
    }
}

/// Whose home this agent gets, and under whose name it spends.
///
/// The two travel together because they are the same fact from two sides:
/// the environment id is what the auth proxy attributes a request to, and
/// the volume is where that environment's agent keeps its history. Passing
/// one without the other is how a spawn ends up spending as `primary` out
/// of a clone's home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentHome {
    /// The environment id, as the auth proxy's placeholder records it.
    pub environment: String,
    /// The podman volume mounted at `policy::AGENT_HOME_IN_DEVCONTAINER`.
    pub volume: String,
}

/// A conversation to reconnect to: the agent's session, and whether this
/// machine kept its history whole. When it did and the agent offers
/// `session/resume`, the reconnect asks for no history — it is drawn from
/// what was kept — and a long conversation is no longer streamed back
/// update by update on every launch. Otherwise `session/load` replays it.
///
/// `have` is the highest number the agent host gave an update this
/// machine recorded, with the agent process it numbers in: when the agent
/// is still running under its container's host, the session attaches to
/// it rather than starting another, and asks for what lies above that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restore {
    pub session: String,
    pub history_here: bool,
    pub have: Option<taste_core::chatarchive::Numbered>,
    /// Attach to the agent running this conversation under its host, or
    /// end: never start one, resume, or load. The headless keeper's, which
    /// keeps what runs and starts nothing (docs/spikes/agent-continuity.md,
    /// phase 5).
    pub attach_only: bool,
}

impl From<String> for Restore {
    fn from(session: String) -> Self {
        Self {
            session,
            history_here: false,
            have: None,
            attach_only: false,
        }
    }
}

impl AgentClient {
    /// A client of a session that runs elsewhere, over its channels.
    pub(crate) fn remote(
        spec: AgentSpec,
        commands: async_channel::Sender<Command>,
        events: async_channel::Receiver<SessionEvent>,
        live: std::sync::Arc<Live>,
        remote: RemoteHandle,
    ) -> Self {
        Self {
            spec,
            commands,
            events,
            terminals: None,
            hosted: None,
            live,
            remote: Some(remote),
        }
    }

    pub(crate) fn send(&self, command: Command) -> Result<()> {
        self.commands
            .try_send(command)
            .map_err(|_| anyhow::anyhow!("agent connection is closed"))
    }

    /// Queue a plain-text prompt for the agent's session.
    pub fn prompt(&self, text: impl Into<String>) -> Result<()> {
        self.prompt_blocks(vec![ContentBlock::Text(TextContent::new(text.into()))])
    }

    /// Queue a prompt with attached context blocks.
    pub fn prompt_blocks(&self, blocks: Vec<ContentBlock>) -> Result<()> {
        self.send(Command::Prompt {
            blocks,
            queued: None,
            id: None,
        })
    }

    /// [`Self::prompt_blocks`] for a prompt written while a turn runs: if
    /// it waits behind that turn, it goes out after a note saying how long
    /// and where in the conversation it was written.
    /// `id` names it to [`Self::withdraw`] and [`Self::expedite`] while it
    /// waits.
    pub fn prompt_blocks_queued(
        &self,
        blocks: Vec<ContentBlock>,
        queued: taste_core::queued::Queued,
        id: Option<String>,
    ) -> Result<()> {
        self.send(Command::Prompt {
            blocks,
            queued: Some(queued),
            id,
        })
    }

    /// Hand the messages waiting behind the turn to the agent's host, which
    /// sends them as one prompt after the turn — what an IDE that is going
    /// away does with them (docs/spikes/agent-continuity.md). `None` for an
    /// agent no host runs; the future says how many prompts the host then
    /// holds, 0 when nothing waited or the host could not be told.
    pub fn hand_over_waiting(
        &self,
        session: String,
    ) -> Option<impl std::future::Future<Output = usize> + Send + 'static> {
        let hosted = self.hosted.clone()?;
        let (reply, taken) = tokio::sync::oneshot::channel();
        self.send(Command::HandOver(reply)).ok()?;
        Some(async move {
            let Ok(Some(blocks)) = taken.await else {
                return 0;
            };
            let prompt: Vec<serde_json::Value> = blocks
                .iter()
                .filter_map(|block| serde_json::to_value(block).ok())
                .collect();
            match hosted.after(session, prompt).await {
                Ok(queued) => queued,
                Err(e) => {
                    tracing::warn!("handing the waiting messages to the agent host: {e}");
                    0
                }
            }
        })
    }

    /// Drop the prompt `id` from behind the turn, if it is still waiting.
    pub fn withdraw(&self, id: &str) -> Result<()> {
        self.send(Command::Withdraw(id.to_string()))
    }

    /// Stop the turn and send the prompt `id` next, dropping the others
    /// waiting behind it — if it is still waiting.
    pub fn expedite(&self, id: &str) -> Result<()> {
        self.send(Command::Expedite(id.to_string()))
    }

    /// End the agent on purpose — a respawn, a new conversation, another
    /// agent — when its container's agent host runs it; dropping the
    /// client alone detaches and leaves it running. Nothing for an agent
    /// the IDE runs itself, which ends with its client.
    pub fn stop(&self) {
        if let Some(remote) = &self.remote {
            (remote.stop)();
        }
        if let Some(hosted) = &self.hosted {
            hosted.stop();
        }
    }

    /// Whether the agent runs under its container's agent host.
    pub fn hosted(&self) -> bool {
        self.hosted.is_some() || self.remote.as_ref().is_some_and(|remote| remote.hosted)
    }

    /// Whether a prompt sent while a turn runs goes into that turn, which
    /// the agent takes at its next step ([`SessionEvent::Steered`]), rather
    /// than waiting behind it: the agent advertised the steering extension
    /// ([`advertises_steering`]), as the pinned Claude Code adapter does.
    /// False until the agent's `initialize` is answered.
    pub fn steers(&self) -> bool {
        self.live.steers.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// When the turn under way began, in milliseconds since the epoch; none
    /// between turns.
    pub fn turn_since(&self) -> Option<u64> {
        match self.live.turn.load(std::sync::atomic::Ordering::SeqCst) {
            0 => None,
            since => Some(since),
        }
    }

    /// The session's count of the agent's messages and steps.
    pub(crate) fn progress(&self) -> taste_core::queued::Progress {
        self.live.count().progress().clone()
    }

    /// Cancel the in-flight turn (no-op when idle).
    pub fn cancel(&self) -> Result<()> {
        self.send(Command::Cancel)
    }

    /// Cancel the in-flight turn, and drop the prompts queued behind it
    /// before the agent sees them.
    pub fn cancel_all(&self) -> Result<()> {
        self.send(Command::CancelAll)
    }

    /// Authenticate with one of the methods from [`SessionEvent::AuthRequired`].
    pub fn authenticate(&self, method: AuthMethodId) -> Result<()> {
        self.send(Command::Authenticate(method))
    }

    /// Switch the agent's session mode (its permission approach).
    pub fn set_mode(&self, mode: SessionModeId) -> Result<()> {
        self.send(Command::SetMode(mode))
    }

    /// Set a session config option (model selection travels here).
    pub fn set_config_option(
        &self,
        config: SessionConfigId,
        value: SessionConfigValueId,
    ) -> Result<()> {
        self.send(Command::SetConfigOption(config, value))
    }

    /// Set a boolean session config option.
    pub fn set_config_bool(&self, config: SessionConfigId, value: bool) -> Result<()> {
        self.send(Command::SetConfigBool(config, value))
    }

    /// Spawn an agent aimed at one environment.
    ///
    /// The IDE's entry point: everything a binding decides — the checkout
    /// the agent works in, the MCP socket that tells the IDE which
    /// environment it is, and the mode it starts in — arrives together in
    /// one [`AgentAim`], so no caller can pair one environment's socket
    /// with another's working directory.
    ///
    /// The confinement is NOT part of the aim: `relocation` is. Pass
    /// `Some` when this chat's environment has a container up that can host
    /// the agent, and the process runs inside it, beside the files
    /// ([`crate::relocate`]); pass `None` and it runs outside-confined
    /// against the stand-in workspace. Every value in the aim is the same
    /// either way, which is what lets `session/load` carry a conversation
    /// across the move.
    /// `terminals` is the ACP terminal extension, served or not. It is
    /// deliberately a sibling of `relocation` rather than part of the aim:
    /// the aim is identical in both topologies, and terminals exist in
    /// exactly one of them. Callers build it from the same gate relocation
    /// passed — see `ChatPane::terminal_host` and [`crate::terminal`].
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_aimed(
        spec: AgentSpec,
        aim: crate::AgentAim,
        relocation: Option<crate::Relocation>,
        terminals: Option<crate::TerminalHost>,
        resume_session: Option<Restore>,
        ui_probe: Option<taste_core::ui_probe::UiProbe>,
    ) -> Result<Self> {
        Self::spawn(
            spec,
            aim.cwd,
            aim.files,
            aim.workspace_root,
            Some(aim.mcp_bridge),
            Some(aim.mcp_socket),
            AgentHome {
                environment: aim.environment.to_string(),
                volume: aim.home_volume,
            },
            relocation,
            terminals,
            resume_session,
            ui_probe,
        )
    }

    /// Spawn the agent subprocess and run its session on the tokio runtime.
    ///
    /// `cwd` is the checkout of the environment this agent is aimed at —
    /// the main one for the primary, that environment's clone otherwise. It
    /// bounds the agent's file reads and writes and keys its stand-in
    /// workspace, so it is the environment as far as everything below is
    /// concerned. `mcp_bridge` is the stdio-bridge command registered so the
    /// agent can reach the IDE's MCP server, over the socket that tells the
    /// IDE which environment is calling. Prefer [`Self::spawn_aimed`],
    /// which computes them from one binding.
    /// `ui_probe` is the editor's live-buffer lookup: when present, the
    /// client declares `fs.readTextFile` and serves agent reads from open
    /// buffers — the agent sees the user's unsaved truth, not stale disk.
    ///
    /// The agent always runs confined (see [`crate::sandbox`]); if
    /// bubblewrap is unavailable this returns an error instead of launching
    /// unconfined.
    ///
    /// `relocation` is the one thing that selects the topology: `Some`
    /// means the environment's container is up and hosting the agent, and
    /// the cascade below is skipped for a `podman exec` into it.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        spec: AgentSpec,
        cwd: PathBuf,
        files: taste_core::files::Files,
        workspace_root: PathBuf,
        mcp_bridge: Option<(String, Vec<String>)>,
        mcp_socket: Option<PathBuf>,
        home: AgentHome,
        relocation: Option<crate::Relocation>,
        terminals: Option<crate::TerminalHost>,
        resume_session: Option<Restore>,
        ui_probe: Option<taste_core::ui_probe::UiProbe>,
    ) -> Result<Self> {
        let git_policy = crate::sandbox::ensure_git_policy_file()?;
        let (url_script, url_dir) = crate::sandbox::ensure_url_bridge(&workspace_root)?;

        // One seam for every confinement: `spec.env` is what each path
        // below turns into process environment. Empty unless the auth
        // proxy is switched on (see `crate::authproxy`). The environment id
        // is what the placeholder is minted against, which is what makes
        // per-environment spend and per-environment revocation mean
        // anything.
        let proxy_env = crate::authproxy::spawn_env(&spec, &home.environment, &workspace_root);
        let mut spec = spec;
        spec.env.extend(proxy_env);

        // Relocation, first because it is the preferred topology whenever
        // it is available: the agent runs inside its environment's own
        // container, where the workspace is real and its native file tools
        // work. Nothing about the ADDRESS changes — same cwd, same MCP
        // socket, same home volume — so the conversation crosses over on
        // `session/load` (see `crate::relocate`).
        //
        // There is no stand-in workspace here and no `write_allowed` wall
        // around the agent's own shell: in container mode there never was
        // one (`ide_exec` is a shell with the workspace writable), and
        // pretending otherwise is what CLAUDE.md refuses to defend.
        if let Some(relocation) = &relocation {
            // Where podman is, and which podman, both come off the
            // relocation — it is the value that knows which container this
            // is and therefore which service it lives on.
            // The IDE binary's path means nothing inside a container — and
            // neither does the aim's socket path, which is a HOST socket the
            // unconfined IDE bound and a confined container may not dial.
            // What the agent dials is its environment channel's in-container
            // endpoint, which is why that address rides on the relocation
            // and not on the aim.
            let bridge = crate::sandbox::mcp_bridge_command(&relocation.mcp_socket);
            // Run by the container's agent host, which outlives the IDE,
            // when there is one to run it; `podman exec -i`'d otherwise.
            let transport = match &relocation.host {
                Some(host) => Transport::Hosted {
                    host: host.clone(),
                    start: crate::relocate::hosted_agent_start(
                        &spec,
                        &cwd,
                        relocation,
                        &mcp_flag_args(&spec, Some(&bridge)),
                    ),
                },
                None => {
                    let (program, args) =
                        crate::relocate::relocated_agent_command(&spec, &cwd, relocation);
                    Transport::Process { program, args }
                }
            };
            return Ok(Self::spawn_with_command(
                spec,
                cwd,
                files.clone(),
                Some(bridge),
                resume_session,
                ui_probe,
                terminals,
                transport,
            ));
        }

        let workspace_stub = crate::sandbox::ensure_workspace_stub(&cwd)?;

        // Self-hosting bootstrap: the IDE itself runs inside its own
        // devcontainer. bwrap cannot nest there — and the container already
        // provides the confinement contract (the user's real home is not
        // mounted). Spawn directly, keeping the env-level protections.
        if crate::sandbox::inside_container() {
            spec.env
                .push(("GIT_CONFIG_GLOBAL".into(), git_policy.display().to_string()));
            spec.env
                .push(("BROWSER".into(), url_script.display().to_string()));
            // The environment announces itself, as in every confinement.
            spec.env
                .push(("TASTE_IDE_VERSION".into(), env!("CARGO_PKG_VERSION").into()));
            spec.env
                .push(("TASTE_IDE_CONFINEMENT".into(), "direct".into()));
            let program = spec.command.clone();
            let args = spec.args.clone();
            return Ok(Self::spawn_with_command(
                spec,
                cwd,
                files.clone(),
                mcp_bridge,
                resume_session,
                ui_probe,
                terminals,
                Transport::Process { program, args },
            ));
        }

        // No container to run in: the rung below them all, confined by
        // bwrap on this machine's own OS. There is no container rung on
        // this host's podman (`sandbox::wrap`).
        crate::sandbox::runs_outside_a_container(&spec.command)?;
        // Inside the Flatpak-packaged IDE the sandbox PATH has no bwrap;
        // the host's is used via flatpak-spawn below.
        let flatpak = std::path::Path::new("/.flatpak-info").exists();
        if !flatpak && !crate::sandbox::bwrap_available() {
            anyhow::bail!(
                "bubblewrap (bwrap) not found: agents only run confined, never unconfined"
            );
        }
        let sandbox_home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()));
        // Sign-in persists in the agent's own home for this workspace,
        // never the user's (`sandbox::ensure_agent_home`).
        let agent_home = crate::sandbox::ensure_agent_home(&home.volume)?;
        let (mut program, mut args) = crate::sandbox::wrap(
            &spec,
            &cwd,
            &workspace_stub,
            &sandbox_home,
            &agent_home,
            &git_policy,
            mcp_socket.as_deref(),
            Some((&url_script, &url_dir)),
        );
        // Inside the Flatpak-packaged IDE, bwrap lives on the host.
        if flatpak {
            args.insert(0, program);
            args.insert(0, "--host".into());
            program = "flatpak-spawn".into();
        }
        Ok(Self::spawn_with_command(
            spec,
            cwd,
            files.clone(),
            mcp_bridge,
            resume_session,
            ui_probe,
            terminals,
            Transport::Process { program, args },
        ))
    }

    /// Test seam: run the agent command directly, no sandbox. Never used by
    /// the application — integration tests run inside containers where
    /// bubblewrap cannot nest.
    #[doc(hidden)]
    pub fn spawn_unconfined_for_tests(spec: AgentSpec, cwd: PathBuf) -> Self {
        let program = spec.command.clone();
        let args = spec.args.clone();
        Self::spawn_with_command(
            spec,
            cwd,
            taste_core::files::Files::Local,
            None,
            None,
            None,
            None,
            Transport::Process { program, args },
        )
    }

    /// Test seam that asks for a restore: drives the `session/load` path
    /// the IDE takes after any restart that ended the agent process — an
    /// IDE relaunch today, a devcontainer rebuild if agents ever move in
    /// there. The conversation outlives the process because the session id
    /// is persisted (`taste_core::state`) and the agent keeps its history
    /// under its own home, not in the container.
    #[doc(hidden)]
    pub fn spawn_unconfined_resuming_for_tests(
        spec: AgentSpec,
        cwd: PathBuf,
        resume_session: impl Into<Restore>,
    ) -> Self {
        let program = spec.command.clone();
        let args = spec.args.clone();
        Self::spawn_with_command(
            spec,
            cwd,
            taste_core::files::Files::Local,
            None,
            Some(resume_session.into()),
            None,
            None,
            Transport::Process { program, args },
        )
    }

    /// Test seam with the editor attached: declares `fs.readTextFile`, so
    /// the agent's file reads come back through [`read_text_file`].
    #[doc(hidden)]
    pub fn spawn_unconfined_with_ui_for_tests(
        spec: AgentSpec,
        cwd: PathBuf,
        ui_probe: taste_core::ui_probe::UiProbe,
    ) -> Self {
        let program = spec.command.clone();
        let args = spec.args.clone();
        Self::spawn_with_command(
            spec,
            cwd,
            taste_core::files::Files::Local,
            None,
            None,
            Some(ui_probe),
            None,
            Transport::Process { program, args },
        )
    }

    /// The three confinements below converge here, each having composed its
    /// own program and args; the rest is the session itself. Grouping the
    /// tail into a struct would put the confinements' shared work behind a
    /// second type that means nothing to anyone else.
    #[allow(clippy::too_many_arguments)]
    fn spawn_with_command(
        spec: AgentSpec,
        cwd: PathBuf,
        files: taste_core::files::Files,
        mcp_bridge: Option<(String, Vec<String>)>,
        resume_session: Option<Restore>,
        ui_probe: Option<taste_core::ui_probe::UiProbe>,
        terminal_host: Option<crate::TerminalHost>,
        transport: Transport,
    ) -> Self {
        let (command_tx, command_rx) = async_channel::unbounded::<Command>();
        let (event_tx, event_rx) = async_channel::unbounded::<SessionEvent>();
        let live: std::sync::Arc<Live> = Default::default();
        let live_for_session = live.clone();
        // Why a hosted agent's session ended, when the host said: its exit,
        // or the host gone. Said in `Closed` in place of the transport's
        // own reading.
        let hosted_exit: std::sync::Arc<tracing_mutex::stdsync::Mutex<Option<String>>> =
            Default::default();

        let (agent, hosting, hosted) = match transport {
            Transport::Process { program, args } => {
                // Preflight: a missing launcher must fail with its NAME, not
                // a bare ENOENT — "os error 2" cost a debugging session once.
                if resolve_program(&program).is_none() {
                    let _ = event_tx.try_send(SessionEvent::Closed(Some(format!(
                        "agent launcher '{program}' is not installed in this environment                  — self-hosting runs start via ./bootstrap.sh (inside the                  devcontainer, which provides it)"
                    ))));
                }
                let mut config = AcpAgentConfig::new(&program);
                for arg in &args {
                    config = config.arg(arg);
                }
                // An agent that takes no stdio MCP server over ACP gets the
                // IDE's bridge through its own flag, on the end of its
                // command line — which is the end of the wrapped one too,
                // whatever wraps it (`registry::AgentSpec::mcp_config_flag`).
                // The bridge here is the one for where the agent runs:
                // inside its container, that is the in-container path.
                // session/new still lists the server for the agents that
                // honour it.
                for arg in mcp_flag_args(&spec, mcp_bridge.as_ref()) {
                    config = config.arg(arg);
                }
                for (k, v) in &spec.env {
                    config = config.env(k, v);
                }
                (
                    agent_client_protocol::DynConnectTo::new(AcpAgent::new(config)),
                    None,
                    None,
                )
            }
            Transport::Hosted { host, start } => {
                let (agent, mut session, handle) = crate::hosted::connect(
                    host,
                    start,
                    resume_session.clone(),
                    hosted_exit.clone(),
                );
                // The placeholder this spawn minted, which an attach to an
                // agent already running gives back (`run_session`).
                session.minted = spec
                    .env
                    .iter()
                    .find(|(key, _)| key == "ANTHROPIC_AUTH_TOKEN")
                    .map(|(_, token)| token.clone());
                (agent, Some(session), Some(handle))
            }
        };
        let exit_for_close = hosted_exit.clone();
        // Under ACP v2 the host's bridge says it instead (`acp2.js`).
        let session_meta = (crate::relocate::is_claude_code(&spec)
            && !crate::relocate::acp_v2_asked())
        .then(crate::tasks::asked_for);

        let events_for_notify = event_tx.clone();
        let events_for_tasks = event_tx.clone();
        let live_for_notify = live.clone();
        // Weak, so the session still ends when the UI drops its client: a
        // turn the host began is followed through the command loop.
        let commands_for_notify = command_tx.downgrade();
        let events_for_perm = event_tx.clone();
        let events_for_elicit = event_tx.clone();
        let events_for_close = event_tx.clone();
        // The IDE mediates the agent's filesystem, always. Reads were
        // once gated on a UI being attached; writes cannot be, because
        // the agent's sandbox no longer binds the workspace — mediation
        // is its ONLY way to touch a file, window or no window. Without a
        // UI both paths still work, just without live-buffer awareness.
        let fs_probe = ui_probe.clone();
        let fs_files = files.clone();
        let fs_files_write = files.clone();
        let fs_probe_write = ui_probe;
        let fs_root = cwd.clone();
        let fs_root_write = cwd.clone();

        // The terminal extension, served or not. `None` is safe mode and the
        // outside-confined topology: the handlers below are still
        // registered (there is nowhere else to put them), but the
        // capability goes unadvertised, so a conforming agent never calls
        // them — and each one refuses on its own if a non-conforming one
        // does. See `crate::terminal` for why the position changed for
        // container mode and holds everywhere else.
        let terminals = terminal_host.clone().map(crate::terminal::Terminals::new);
        let serves_terminals = terminals.is_some();
        // ...and the other direction, on the same gate: terminals the AGENT
        // owns and merely reports. The pinned Claude Code adapter speaks
        // only this one — it never sends `terminal/create` — so without it
        // the default agent's commands would surface nowhere. Both land in
        // the same roster (see `crate::terminal::AgentOwnedTerminals`).
        let observed = terminal_host
            .map(crate::terminal::AgentOwnedTerminals::new)
            .map(std::sync::Arc::new);
        let observed_for_notify = observed.clone();
        let observed_for_close = observed.clone();
        let observed_for_cancel = observed.clone();
        let terminals_for_create = terminals.clone();
        let terminals_for_output = terminals.clone();
        let terminals_for_wait = terminals.clone();
        let terminals_for_kill = terminals.clone();
        let terminals_for_release = terminals.clone();
        let terminals_for_close = terminals.clone();

        tokio::spawn(async move {
            let result = agent_client_protocol::Client
                .v1()
                .name("taste-ide")
                .on_receive_request(
                    async move |request: ReadTextFileRequest,
                                responder,
                                cx: ConnectionTo<Agent>| {
                        // fs/read_text_file: the agent asks the CLIENT for
                        // file content, so open editor buffers — unsaved
                        // edits included — are what it reads. Answered
                        // out-of-band; a read must never block the
                        // dispatch loop.
                        let probe = fs_probe.clone();
                        let root = fs_root.clone();
                        let files = fs_files.clone();
                        cx.spawn(async move {
                            let content = read_text_file(
                                probe.as_ref(),
                                &files,
                                &root,
                                &request.path,
                                request.line,
                                request.limit,
                            )
                            .await;
                            match content {
                                Ok(content) => {
                                    responder.respond(ReadTextFileResponse::new(content))?
                                }
                                Err(message) => responder.respond_with_internal_error(message)?,
                            }
                            Ok(())
                        })?;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |request: WriteTextFileRequest,
                                responder,
                                cx: ConnectionTo<Agent>| {
                        // fs/write_text_file: the agent hands the CLIENT
                        // the new contents and the IDE applies them, so an
                        // open file takes the edit into the user's own
                        // buffer and undo stack instead of changing under
                        // their cursor. Answered out-of-band; a write must
                        // never block the dispatch loop.
                        let probe = fs_probe_write.clone();
                        let root = fs_root_write.clone();
                        let files = fs_files_write.clone();
                        cx.spawn(async move {
                            let written = write_text_file(
                                probe.as_ref(),
                                &files,
                                &root,
                                &request.path,
                                &request.content,
                            )
                            .await;
                            match written {
                                Ok(()) => responder.respond(WriteTextFileResponse::new())?,
                                Err(message) => responder.respond_with_internal_error(message)?,
                            }
                            Ok(())
                        })?;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_notification(
                    async move |notification: SessionNotification, _cx| {
                        // Agent-owned terminals are folded into the roster
                        // on the way past. Cheap and synchronous: it is a
                        // couple of map lookups on updates that carry one,
                        // and nothing at all on the ones that do not.
                        if let Some(observed) = &observed_for_notify {
                            observed.observe_in(
                                &notification.session_id.to_string(),
                                &notification.update,
                            );
                        }
                        // The agent host's number, which its line pump put
                        // in `_meta` on the way past (`crate::hosted`).
                        let numbered = numbered(notification.meta.as_ref());
                        // The user's message of a turn the host began itself
                        // (`crate::hosted`): followed to its end as a turn
                        // attached to mid-way is, once the message is shown.
                        let began = notification.meta.as_ref().and_then(|meta| {
                            meta.get(taste_core::agent_host::TURN_BEGAN_META)?.as_u64()
                        });
                        live_for_notify.count().hear(&notification.update);
                        let _ = events_for_notify
                            .send(SessionEvent::Update(notification.update, numbered))
                            .await;
                        if let (Some(since), Some(commands)) =
                            (began, commands_for_notify.upgrade())
                        {
                            let _ = commands.send(Command::FollowHostTurn { since }).await;
                        }
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_notification(
                    // What Claude Code says of its subagents, an update of
                    // the conversation like any other from here on.
                    async move |said: crate::tasks::SdkMessage, _cx| {
                        if let Some(update) = said.update() {
                            let _ = events_for_tasks
                                .send(SessionEvent::Update(update, numbered(said.meta.as_ref())))
                                .await;
                        }
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    async move |request: RequestPermissionRequest,
                                responder,
                                cx: ConnectionTo<Agent>| {
                        let (reply_tx, reply_rx) =
                            tokio::sync::oneshot::channel::<RequestPermissionOutcome>();
                        let forwarded = events_for_perm
                            .send(SessionEvent::Permission {
                                request,
                                reply: reply_tx,
                            })
                            .await
                            .is_ok();
                        // Answer out-of-band so the dispatch loop stays free
                        // while the user decides — or until the agent takes
                        // the question back (`$/cancel_request`), which it
                        // does when the call it asked about stopped
                        // mattering: the card then comes down rather than
                        // ask about a call that is no longer waiting on it.
                        let cancellation = responder.cancellation();
                        let events = events_for_perm.clone();
                        cx.spawn(async move {
                            let outcome = if forwarded {
                                // The receiver is gone once the select is,
                                // so the pane told after it finds this
                                // request's reply closed.
                                let answer = tokio::select! {
                                    answer = reply_rx => Some(answer),
                                    () = cancellation.cancelled() => None,
                                };
                                match answer {
                                    Some(answer) => {
                                        answer.unwrap_or(RequestPermissionOutcome::Cancelled)
                                    }
                                    None => {
                                        let _ = events.send(SessionEvent::Withdrawn).await;
                                        RequestPermissionOutcome::Cancelled
                                    }
                                }
                            } else {
                                RequestPermissionOutcome::Cancelled
                            };
                            responder.respond(RequestPermissionResponse::new(outcome))?;
                            Ok(())
                        })?;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |request: CreateElicitationRequest,
                                responder,
                                cx: ConnectionTo<Agent>| {
                        // Questions for the user. Answered out-of-band like a
                        // permission: the user may take a while, and the
                        // dispatch loop must stay free meanwhile. Anything
                        // that ends the wait without an answer — the pane
                        // gone, the turn over — goes back as `cancel`.
                        let (reply_tx, reply_rx) =
                            tokio::sync::oneshot::channel::<CreateElicitationResponse>();
                        let forwarded = events_for_elicit
                            .send(SessionEvent::Elicitation {
                                request,
                                reply: reply_tx,
                            })
                            .await
                            .is_ok();
                        // And taken back the same way a permission is.
                        let cancellation = responder.cancellation();
                        let events = events_for_elicit.clone();
                        cx.spawn(async move {
                            let cancelled =
                                || CreateElicitationResponse::new(ElicitationAction::Cancel);
                            let response = if forwarded {
                                let answer = tokio::select! {
                                    answer = reply_rx => Some(answer),
                                    () = cancellation.cancelled() => None,
                                };
                                match answer {
                                    Some(answer) => answer.unwrap_or_else(|_| cancelled()),
                                    None => {
                                        let _ = events.send(SessionEvent::Withdrawn).await;
                                        cancelled()
                                    }
                                }
                            } else {
                                cancelled()
                            };
                            responder.respond(response)?;
                            Ok(())
                        })?;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                // ---- The terminal extension (`terminal/*`), container
                // mode only. Five requests, all answered out-of-band: a
                // `wait_for_exit` on a `cargo build` parks for minutes, and
                // parking the dispatch loop would stop the whole session.
                .on_receive_request(
                    async move |request: CreateTerminalRequest,
                                responder,
                                cx: ConnectionTo<Agent>| {
                        // No permission prompt here, deliberately: creating
                        // a terminal is the exec authority the agent
                        // already holds in container mode, and a dialog per
                        // command is one whose only answer is yes. The
                        // reasoning is in `crate::terminal`'s module docs;
                        // the user's control is the Kill button on the tab.
                        let terminals = terminals_for_create.clone();
                        cx.spawn(async move {
                            let created = match terminals.as_ref() {
                                Some(terminals) => {
                                    terminals.create(&request).await.map_err(|e| e.to_string())
                                }
                                None => Err(UNSERVED.to_string()),
                            };
                            match created {
                                Ok(id) => responder.respond(CreateTerminalResponse::new(id))?,
                                Err(message) => responder.respond_with_internal_error(message)?,
                            }
                            Ok(())
                        })?;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |request: TerminalOutputRequest,
                                responder,
                                cx: ConnectionTo<Agent>| {
                        let terminals = terminals_for_output.clone();
                        cx.spawn(async move {
                            match serve_terminal(terminals.as_ref(), |t| {
                                t.output(&request.terminal_id)
                            }) {
                                Ok(response) => responder.respond(response)?,
                                Err(message) => responder.respond_with_internal_error(message)?,
                            }
                            Ok(())
                        })?;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |request: WaitForTerminalExitRequest,
                                responder,
                                cx: ConnectionTo<Agent>| {
                        let terminals = terminals_for_wait.clone();
                        cx.spawn(async move {
                            let exit = match terminals.as_ref() {
                                Some(terminals) => terminals
                                    .wait_for_exit(&request.terminal_id)
                                    .await
                                    .map_err(|e| e.to_string()),
                                None => Err(UNSERVED.to_string()),
                            };
                            match exit {
                                Ok(exit) => {
                                    responder.respond(WaitForTerminalExitResponse::new(exit))?
                                }
                                Err(message) => responder.respond_with_internal_error(message)?,
                            }
                            Ok(())
                        })?;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |request: KillTerminalRequest,
                                responder,
                                cx: ConnectionTo<Agent>| {
                        let terminals = terminals_for_kill.clone();
                        cx.spawn(async move {
                            match serve_terminal(terminals.as_ref(), |t| {
                                t.kill(&request.terminal_id)
                            }) {
                                Ok(()) => responder.respond(KillTerminalResponse::new())?,
                                Err(message) => responder.respond_with_internal_error(message)?,
                            }
                            Ok(())
                        })?;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |request: ReleaseTerminalRequest,
                                responder,
                                cx: ConnectionTo<Agent>| {
                        let terminals = terminals_for_release.clone();
                        cx.spawn(async move {
                            match serve_terminal(terminals.as_ref(), |t| {
                                t.release(&request.terminal_id)
                            }) {
                                Ok(()) => responder.respond(ReleaseTerminalResponse::new())?,
                                Err(message) => responder.respond_with_internal_error(message)?,
                            }
                            Ok(())
                        })?;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(agent, |connection: ConnectionTo<Agent>| async move {
                    // A Stop on a command the agent says it can stop is
                    // asked of the agent on this connection
                    // (`crate::terminal::AgentOwnedTerminals`).
                    if let Some(observed) = &observed_for_cancel {
                        observed.set_cancel(cancel_terminal(connection.clone()));
                    }
                    run_session(
                        connection,
                        cwd,
                        mcp_bridge,
                        session_meta,
                        resume_session,
                        command_rx,
                        event_tx,
                        serves_terminals,
                        hosting,
                        hosted_exit,
                        live_for_session,
                    )
                    .await
                })
                .await;

            // The connection is over: whatever the agent left running dies
            // with it. `AgentClient::drop` does this too — a respawn is
            // both events, and neither is guaranteed to come first.
            if let Some(terminals) = &terminals_for_close {
                terminals.release_all();
            }
            if let Some(observed) = &observed_for_close {
                observed.release_all();
            }
            let said = exit_for_close.lock().ok().and_then(|mut slot| slot.take());
            // Whole in the log, where the dead agent's own log lines are
            // some use; the reader is told only what happened.
            let error = said
                .or_else(|| result.err().map(|e| e.to_string()))
                .map(|raw| {
                    tracing::info!("agent connection ended: {raw}");
                    describe_close_error(&raw)
                });
            let _ = events_for_close.send(SessionEvent::Closed(error)).await;
        });

        Self {
            spec,
            commands: command_tx,
            events: event_rx,
            terminals,
            hosted,
            live,
            remote: None,
        }
    }
}

/// How a session reaches its agent: a process it starts, or the agent
/// host in the agent's container.
enum Transport {
    Process {
        program: String,
        args: Vec<String>,
    },
    Hosted {
        host: crate::relocate::HostAgent,
        start: crate::relocate::HostedStart,
    },
}

/// The IDE's MCP bridge on the end of an agent's command line, for an agent
/// that takes its server through a flag of its own rather than over ACP.
fn mcp_flag_args(spec: &AgentSpec, mcp_bridge: Option<&(String, Vec<String>)>) -> Vec<String> {
    match (&spec.mcp_config_flag, mcp_bridge) {
        (Some(flag), Some((command, bridge_args))) => vec![
            flag.clone(),
            crate::registry::mcp_config_json(command, bridge_args),
        ],
        _ => Vec::new(),
    }
}

/// What an agent hears when it calls a `terminal/*` method the IDE did not
/// advertise. A conforming agent never sees this — the capability is false
/// in safe mode — and one that tries anyway gets the same refusal
/// `ide_exec` gives, for the same reason.
const UNSERVED: &str = "this session does not serve terminals: its environment has no \
     devcontainer running, so there is nowhere to run a command — and agent commands \
     never fall back to the user's host. Start the devcontainer and the agent respawns \
     inside it with terminals served.";

/// Run one terminal operation, or say why there are no terminals.
fn serve_terminal<T>(
    terminals: Option<&crate::terminal::Terminals>,
    operation: impl FnOnce(&crate::terminal::Terminals) -> Result<T>,
) -> Result<T, String> {
    match terminals {
        Some(terminals) => operation(terminals).map_err(|e| e.to_string()),
        None => Err(UNSERVED.to_string()),
    }
}

/// The connection's ending, said for the person reading the transcript.
///
/// The ACP crate reports a dead child as an internal error whose data is a
/// JSON object — the source path it was spawned from, then the exit — and
/// that is what the pane printed: three lines of braces with the one fact
/// in the middle. A command the container does not have is the common
/// case (`crun: executable file `gemini` not found in $PATH`, exit 127),
/// and it deserves the sentence that says so. Anything else keeps the
/// exit's own `data`, and text that is not that shape is passed through
/// untouched.
///
/// The object is parsed, not cut out of the text: `data` is a JSON string,
/// so the agent's stderr inside it arrives with its newlines as `\n` and
/// its quotes as `\"`, and splitting on quotes printed the escapes and
/// stopped at the first quoted word.
fn describe_close_error(raw: &str) -> String {
    let data = close_error_data(raw);
    let text = data.as_deref().unwrap_or(raw);
    // The runtime names the missing program between backticks, whichever
    // runtime it is: crun and runc both say `executable file `X` not found`.
    if let Some(rest) = text.split("executable file `").nth(1) {
        if let Some((program, _)) = rest.split_once('`') {
            return format!(
                "`{program}` is not installed where this chat's agent runs — \
                 the environment's container has no such command"
            );
        }
    }
    // Ended by a signal: the signal is what happened, and the stderr after
    // it is whatever the agent had last logged. The adapter's whole log tail
    // once stood in a transcript's note for a SIGTERM (2026-12-24).
    if let Some(rest) = text.strip_prefix("Process exited with exit status: signal ") {
        let signal = rest
            .split(|c: char| c == ':' || c.is_whitespace())
            .next()
            .unwrap_or_default();
        return format!("ended by {signal}");
    }
    // The exit, then the dead process's stderr: the adapter's own log
    // lines (`[session/models] sessionId=… phase=…`) ride in it beside
    // the line that says what happened, which is podman's or the
    // runtime's `Error: …`. A notification shows one line, and it once
    // showed the adapter's timing log for a container that was gone.
    if let Some((exit, stderr)) = exit_and_stderr(text) {
        let said = stderr
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .rfind(|line| line.starts_with("Error") || line.starts_with("error"))
            .or_else(|| {
                stderr
                    .lines()
                    .map(str::trim)
                    .rfind(|line| !line.is_empty() && !line.starts_with('['))
            });
        return match said {
            Some(said) => format!("{exit}: {said}"),
            None => exit.to_string(),
        };
    }
    text.trim_end().to_string()
}

/// `Process exited with exit status: N: <stderr>` split at the stderr, N a
/// code or the agent host's `unknown` (`taste_core::agent_host::Exited`).
fn exit_and_stderr(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("Process exited with exit status: ")?;
    let (status, stderr) = rest.split_once(": ")?;
    if status != "unknown" && status.parse::<i32>().is_err() {
        return None;
    }
    let exit = &text[..text.len() - rest.len() + status.len()];
    Some((exit, stderr))
}

/// The `data` of the ACP crate's dead-process error, unescaped: the spawn
/// path beside it is the library's own and says nothing to a reader.
fn close_error_data(raw: &str) -> Option<String> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    let object: serde_json::Value = serde_json::from_str(raw.get(start..=end)?).ok()?;
    object.get("spawned_at")?;
    object.get("data")?.as_str().map(str::to_string)
}

/// PATH-style lookup so spawn failures can say which program is missing.
fn resolve_program(program: &str) -> Option<PathBuf> {
    let path = std::path::Path::new(program);
    if path.is_absolute() {
        return path.exists().then(|| path.to_path_buf());
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(program))
            .find(|candidate| candidate.exists())
    })
}

/// The session driver: initialize → (authenticate?) → session/new → serve
/// commands until the UI drops its handle.
#[allow(clippy::too_many_arguments)]
async fn run_session(
    connection: ConnectionTo<Agent>,
    cwd: PathBuf,
    mcp_bridge: Option<(String, Vec<String>)>,
    session_meta: Option<Meta>,
    resume_session: Option<Restore>,
    command_rx: async_channel::Receiver<Command>,
    event_tx: async_channel::Sender<SessionEvent>,
    serves_terminals: bool,
    hosting: Option<crate::hosted::HostedSession>,
    hosted_exit: std::sync::Arc<tracing_mutex::stdsync::Mutex<Option<String>>>,
    live: std::sync::Arc<Live>,
) -> Result<(), agent_client_protocol::Error> {
    // Under the agent host: attached to an agent already running, the
    // session takes its `initialize` and its session from the host and is
    // never initialized again; started afresh, it goes on as below, its
    // messages relayed by the host.
    if let Some(hosting) = hosting {
        match hosting.ready.await {
            Ok(Ok(found)) if found.attached => {
                // The agent spends with the placeholder of its own start;
                // the one minted for this spawn is nobody's.
                if let Some(minted) = &hosting.minted {
                    crate::authproxy::withdraw(minted);
                }
                return attach_session(
                    &connection,
                    found.answer,
                    hosting.go,
                    resume_session,
                    command_rx,
                    event_tx,
                    (cwd, mcp_bridge, session_meta),
                    &live,
                )
                .await;
            }
            Ok(Ok(_)) => {
                let _ = hosting.go.send(());
            }
            Ok(Err(message)) => {
                if let Ok(mut slot) = hosted_exit.lock() {
                    *slot = Some(message);
                }
                return Ok(());
            }
            Err(_) => return Ok(()),
        }
    }
    // First contact can include npx downloading the adapter; generous but
    // bounded, so a dead registry doesn't leave the pane spinning forever.
    let init = match tokio::time::timeout(std::time::Duration::from_secs(180), {
        let mut request = InitializeRequest::new(ProtocolVersion::V1);
        // Terminal-auth capability: the Claude Code adapter only
        // advertises sign-in methods to clients that can run the login
        // TUI in a terminal — the console can.
        request.client_capabilities.auth.terminal = true;
        // The IDE serves the agent's filesystem, both directions. Reads
        // come to us so open editor buffers answer them (unsaved edits
        // included); writes come to us so they land in the buffer the user
        // is looking at, and so `taste_core::policy::write_allowed` — not
        // the topology of a bind mount — is what decides whether a write
        // is permitted. That check is the same one the user's own edits
        // pass through, which is the point: one rule, one implementation,
        // whoever is asking.
        request.client_capabilities.fs.read_text_file = true;
        request.client_capabilities.fs.write_text_file = true;
        // The terminal extension, advertised only when this session's
        // environment can host the agent's processes — which, since the
        // agent only relocates under exactly that condition, means "the
        // agent is already inside this container".
        //
        // ACP v1 has one capability flag, sent once, in `initialize`: there
        // is no per-session advertisement and no renegotiation. That is the
        // honest mechanism here rather than a limitation, because a chat's
        // topology change IS a respawn (ENVIRONMENTS.md → Relocation: "the
        // chat never restarts; the process does"), bridged by
        // `session/load`. A session that relocates comes back advertising
        // terminals; one that drops to safe mode comes back without them.
        // The window in between — a container dying under a live session —
        // is covered by the handlers refusing per request.
        request.client_capabilities.terminal = serves_terminals;
        // Questions in a form (ACP elicitation, form mode). The pinned
        // Claude Code adapter turns its AskUserQuestion tool OFF for a
        // client that does not say this, and the model reached for it
        // anyway: a failed call in the transcript, then the question asked
        // again in prose. Said, the adapter sends the questions here and the
        // chat poses them on a card (`chat.rs`, `crate::elicit`). URL mode
        // is not offered: it opens a page in a browser, for an MCP server's
        // sign-in, and none is wired here.
        request.client_capabilities.elicitation =
            Some(ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()));
        // The same fact, in the dialect the pinned Claude Code adapter
        // actually reads. It never calls `terminal/create`; it reports the
        // Bash commands it ran itself, and only to a client that asks for
        // them with this `_meta` key. One gate, two advertisements, because
        // the ecosystem has two shapes and an IDE that supports one of them
        // shows the user nothing.
        if serves_terminals {
            let meta = request
                .client_capabilities
                .meta
                .get_or_insert_with(Default::default);
            meta.insert(
                crate::terminal::TERMINAL_OUTPUT_META.to_string(),
                serde_json::Value::Bool(true),
            );
        }
        connection.send_request(request).block_task()
    })
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            let _ = event_tx
                .send(SessionEvent::Closed(Some(
                    "agent did not respond to initialize within 3 minutes \
                     (first run downloads the adapter — check network access)"
                        .into(),
                )))
                .await;
            return Ok(());
        }
    };
    let steers = advertises_steering(&init);
    live.steers
        .store(steers, std::sync::atomic::Ordering::Relaxed);
    let auth_methods = init.auth_methods;
    let can_load = init.agent_capabilities.load_session;
    let can_resume = init
        .agent_capabilities
        .session_capabilities
        .resume
        .is_some();
    let revive = Revive {
        cwd: cwd.clone(),
        mcp_bridge: mcp_bridge.clone(),
        session_meta: session_meta.clone(),
        can_resume,
        steers,
        live: live.clone(),
    };
    // Commands that arrive before the session exists (the user's first
    // prompt racing the sign-in round-trip) are deferred, never dropped.
    let mut deferred: std::collections::VecDeque<Command> = std::collections::VecDeque::new();

    // Resumed without its history when this machine kept that history and
    // the agent offers it: the conversation is drawn from what was kept.
    // A refusal falls through to a load.
    if let (Some(previous), true) = (&resume_session, can_resume) {
        if previous.history_here {
            let mut request = ResumeSessionRequest::new(previous.session.clone(), cwd.clone());
            request.meta = session_meta.clone();
            if let Some((command, args)) = &mcp_bridge {
                request.mcp_servers.push(mcp_server_entry(command, args));
            }
            match connection.send_request(request).block_task().await {
                Ok(resumed) => {
                    let _ = event_tx
                        .send(SessionEvent::Ready {
                            session_id: previous.session.clone(),
                            restored: true,
                            replayed: false,
                            restore_failed: false,
                            modes: resumed.modes.clone(),
                            config_options: resumed.config_options.clone().unwrap_or_default(),
                        })
                        .await;
                    return serve_commands(
                        &connection,
                        previous.session.clone().into(),
                        deferred,
                        command_rx,
                        event_tx,
                        auth_methods,
                        false,
                        &revive,
                    )
                    .await;
                }
                Err(error) => {
                    tracing::info!("session/resume failed ({error}); loading instead");
                }
            }
        }
    }

    // Restore when asked and possible: `session/load` replays history as
    // ordinary session/update notifications. Any failure (expired id,
    // agent restarted) falls through to a fresh session.
    if let (Some(previous), true) = (&resume_session, can_load) {
        let previous = &previous.session;
        let mut request = LoadSessionRequest::new(previous.clone(), cwd.clone());
        request.meta = session_meta.clone();
        if let Some((command, args)) = &mcp_bridge {
            request.mcp_servers.push(mcp_server_entry(command, args));
        }
        match connection.send_request(request).block_task().await {
            Ok(loaded) => {
                let _ = event_tx
                    .send(SessionEvent::Ready {
                        session_id: previous.clone(),
                        restored: true,
                        replayed: true,
                        restore_failed: false,
                        modes: loaded.modes.clone(),
                        config_options: loaded.config_options.clone().unwrap_or_default(),
                    })
                    .await;
                return serve_commands(
                    &connection,
                    previous.clone().into(),
                    deferred,
                    command_rx,
                    event_tx,
                    auth_methods,
                    false,
                    &revive,
                )
                .await;
            }
            Err(error) => {
                tracing::info!("session/load failed ({error}); starting fresh");
            }
        }
    }

    // session/new, with an authentication round-trip if the agent wants one.
    let session = loop {
        let mut request = NewSessionRequest::new(cwd.clone());
        request.meta = session_meta.clone();
        if let Some((command, args)) = &mcp_bridge {
            request.mcp_servers.push(mcp_server_entry(command, args));
        }
        match connection.send_request(request).block_task().await {
            Ok(session) => break session,
            Err(error) => {
                if auth_methods.is_empty() {
                    return Err(error);
                }
                let _ = event_tx
                    .send(SessionEvent::AuthRequired {
                        methods: auth_methods.clone(),
                    })
                    .await;
                // Wait for the user to pick a method. Anything else that
                // arrives meanwhile (the first prompt, typically) is
                // deferred and replayed once the session is up.
                loop {
                    match command_rx.recv().await {
                        Ok(Command::Authenticate(method)) => {
                            connection
                                .send_request(AuthenticateRequest::new(method))
                                .block_task()
                                .await?;
                            break;
                        }
                        Ok(other) => deferred.push_back(other),
                        Err(_) => return Ok(()), // UI dropped the client
                    }
                }
            }
        }
    };

    let _ = event_tx
        .send(SessionEvent::Ready {
            session_id: session.session_id.to_string(),
            restored: false,
            replayed: false,
            // A wanted restore that didn't happen (load failed, or the
            // agent can't load at all) — either way the conversation the
            // user expected is not the one on screen.
            restore_failed: resume_session.is_some(),
            modes: session.modes.clone(),
            config_options: session.config_options.clone().unwrap_or_default(),
        })
        .await;
    let session_id = session.session_id;
    serve_commands(
        &connection,
        session_id,
        deferred,
        command_rx,
        event_tx,
        auth_methods,
        false,
        &revive,
    )
    .await
}

/// The attach path, beside resume and load: an agent already running under
/// its container's host, whose `initialize` and session the host kept, is
/// taken as if this session had made them — `Ready` for its conversation,
/// its modes and options as they are now, and a turn it is in the middle
/// of followed to its end. Its history is the one this machine kept, as
/// for a resume; what it said past that comes from the host's journal as
/// ordinary updates after `Ready`.
#[allow(clippy::too_many_arguments)]
async fn attach_session(
    connection: &ConnectionTo<Agent>,
    answer: taste_core::agent_host::AttachAnswer,
    go: tokio::sync::oneshot::Sender<()>,
    resume_session: Option<Restore>,
    command_rx: async_channel::Receiver<Command>,
    event_tx: async_channel::Sender<SessionEvent>,
    (cwd, mcp_bridge, session_meta): (PathBuf, Option<McpBridge>, Option<Meta>),
    live: &std::sync::Arc<Live>,
) -> Result<(), agent_client_protocol::Error> {
    let wanted = resume_session.map(|restore| restore.session);
    let Some(session) = answer
        .sessions
        .iter()
        .find(|s| Some(&s.session) == wanted.as_ref())
        .or_else(|| answer.sessions.first())
        .cloned()
    else {
        return Err(agent_client_protocol::Error::new(
            -32603,
            "the agent host attached to an agent with no session",
        ));
    };
    let init = answer
        .initialize
        .clone()
        .and_then(|init| serde_json::from_value::<InitializeResponse>(init).ok());
    // Resumed as the window that started it would have: the agent's own
    // `initialize` says whether it can, and whether it steers — the same
    // answer the window that started it was given, kept by the host.
    let steers = init.as_ref().is_some_and(advertises_steering);
    live.steers
        .store(steers, std::sync::atomic::Ordering::Relaxed);
    let revive = Revive {
        cwd,
        mcp_bridge,
        session_meta,
        can_resume: init.as_ref().is_some_and(|init| {
            init.agent_capabilities
                .session_capabilities
                .resume
                .is_some()
        }),
        steers,
        live: live.clone(),
    };
    let auth_methods = init.map(|init| init.auth_methods).unwrap_or_default();
    let modes = session
        .modes
        .clone()
        .and_then(|modes| serde_json::from_value::<SessionModeState>(modes).ok());
    let config_options = session
        .config
        .clone()
        .and_then(|config| serde_json::from_value::<Vec<SessionConfigOption>>(config).ok())
        .unwrap_or_default();
    // Said before `Ready`: the chat is reattaching, not loading, and what
    // the journal replays after it runs up to this number.
    let _ = event_tx
        .send(SessionEvent::Reattaching {
            through: answer.seq,
        })
        .await;
    let _ = event_tx
        .send(SessionEvent::Ready {
            session_id: session.session.clone(),
            restored: true,
            replayed: false,
            restore_failed: false,
            modes,
            config_options,
        })
        .await;
    // Only a turn still under way is followed. A turn that ended after
    // what this client holds (`ended`) is history the replay carries: the
    // chat numbers only the agent's updates, never a turn's end, so every
    // attach after a finished turn reports that turn, and following it
    // made the chat busy for a moment, which took the suggested replies
    // the turn had ended on (2026-12-06, a question's options gone after a
    // relaunch). The replayed end is then answered to nothing here
    // (`hosted::State::end_turn`, kept for a wait that never comes).
    let running = answer.turn.as_ref().is_some_and(|turn| !turn.ended);
    if let Some(turn) = answer.turn.as_ref().filter(|turn| !turn.ended) {
        let _ = event_tx
            .send(SessionEvent::TurnRunning { since: turn.since })
            .await;
    }
    // From here the journal's replay, and what the agent says next.
    let _ = go.send(());
    serve_commands(
        connection,
        session.session.into(),
        std::collections::VecDeque::new(),
        command_rx,
        event_tx,
        auth_methods,
        running,
        &revive,
    )
    .await
}

/// A prompt that waited behind a turn, and every prompt that waited behind
/// it, as one: each after its own note (`taste_core::queued`), in the order
/// they were written, and how many joined the first. Sent one to a turn,
/// three messages written during a long turn took three more turns, the
/// one the user asked a turn for last (David, 2026-10-17: "At least send
/// all messages so far as one big one"). Only prompts that waited join —
/// a utility prompt has its own answer to collect — and the run stops at
/// any other command, which keeps its place between them.
fn join_waiting(
    blocks: Vec<ContentBlock>,
    written: &taste_core::queued::Queued,
    queued: &mut std::collections::VecDeque<Command>,
) -> (Vec<ContentBlock>, usize) {
    let note =
        |written: &taste_core::queued::Queued| ContentBlock::Text(TextContent::new(written.note()));
    let mut out = vec![note(written)];
    out.extend(blocks);
    let mut count = 0;
    while matches!(
        queued.front(),
        Some(Command::Prompt {
            queued: Some(_),
            ..
        })
    ) {
        let Some(Command::Prompt {
            blocks,
            queued: Some(written),
            ..
        }) = queued.pop_front()
        else {
            break;
        };
        out.push(note(&written));
        out.extend(blocks);
        count += 1;
    }
    (out, count)
}

/// Whether `command` is the prompt the chat calls `id`.
fn is_prompt(command: &Command, id: &str) -> bool {
    matches!(command, Command::Prompt { id: Some(own), .. } if own == id)
}

/// The prompts waiting at the front of `queued` that the agent host can
/// send in the IDE's place, as one prompt as [`join_waiting`] makes it, and
/// their ids: those that waited behind the turn, text alone, up to the first
/// that does not — which stays, and everything behind it.
fn hand_over(
    queued: &mut std::collections::VecDeque<Command>,
) -> (Option<Vec<ContentBlock>>, Vec<String>) {
    let mut out = Vec::new();
    let mut ids = Vec::new();
    while let Some(Command::Prompt {
        blocks,
        queued: Some(_),
        ..
    }) = queued.front()
    {
        if !blocks.iter().all(|b| matches!(b, ContentBlock::Text(_))) {
            break;
        }
        let Some(Command::Prompt {
            blocks,
            queued: Some(written),
            id,
        }) = queued.pop_front()
        else {
            break;
        };
        out.push(ContentBlock::Text(TextContent::new(written.note())));
        out.extend(blocks);
        ids.extend(id);
    }
    ((!out.is_empty()).then_some(out), ids)
}

/// The post-setup command loop, shared by fresh, restored, and attached
/// sessions. Commands arriving while a turn is in flight are queued (Cancel
/// excepted), never dropped, and run in the order they came: a prompt typed
/// during a turn runs right after it, after a note that it waited
/// (`taste_core::queued`) — unless the agent steers, when it goes into the
/// turn instead ([`drive_turn`]). `running` is a turn the session attached
/// to in the middle of, followed to its end first.
#[allow(clippy::too_many_arguments)]
async fn serve_commands(
    connection: &ConnectionTo<Agent>,
    session_id: agent_client_protocol::v1::schema::SessionId,
    mut queued: std::collections::VecDeque<Command>,
    command_rx: async_channel::Receiver<Command>,
    event_tx: async_channel::Sender<SessionEvent>,
    auth_methods: Vec<AuthMethod>,
    running: bool,
    revive: &Revive,
) -> Result<(), agent_client_protocol::Error> {
    if running
        && !follow_host_turn(
            connection,
            &session_id,
            &mut queued,
            &command_rx,
            &event_tx,
            &auth_methods,
            revive,
        )
        .await?
    {
        return Ok(());
    }
    loop {
        // Whether it waited: taken from the queue rather than straight off
        // the channel to an idle loop.
        let (command, waited) = match queued.pop_front() {
            Some(command) => (command, true),
            None => match command_rx.recv().await {
                Ok(command) => (command, false),
                Err(_) => return Ok(()), // UI dropped the client
            },
        };
        match command {
            Command::Prompt {
                mut blocks,
                queued: written,
                ..
            } => {
                if let (true, Some(written)) = (waited, written) {
                    let (joined, count) = join_waiting(blocks, &written, &mut queued);
                    blocks = joined;
                    if count > 0 {
                        let _ = event_tx.send(SessionEvent::QueuedJoined { count }).await;
                    }
                }
                // Sent a second time only when the agent had lost the
                // session before this prompt reached it and gave it back.
                let mut sent_again = false;
                loop {
                    let request = connection
                        .send_request(PromptRequest::new(session_id.clone(), blocks.clone()));
                    match drive_turn(
                        connection,
                        &session_id,
                        Box::pin(request.block_task()),
                        &mut queued,
                        &command_rx,
                        &event_tx,
                        &auth_methods,
                        revive,
                    )
                    .await?
                    {
                        Turned::Ended(response) => {
                            let _ = event_tx
                                .send(SessionEvent::TurnEnded {
                                    reason: response.stop_reason,
                                    usage: response.usage,
                                })
                                .await;
                        }
                        Turned::Failed => {}
                        Turned::Over => return Ok(()),
                        Turned::Lost { why, cut_turn } => {
                            let resumed = revive_session(connection, &session_id, revive).await;
                            let again = !cut_turn && resumed.is_ok() && !sent_again;
                            let failed = match (&resumed, cut_turn) {
                                (_, true) => None,
                                (Err(error), false) => Some(format!(
                                    "{why} — and the conversation did not come back: {error}"
                                )),
                                (Ok(()), false) if sent_again => Some(why.clone()),
                                (Ok(()), false) => None,
                            };
                            let _ = event_tx
                                .send(SessionEvent::SessionLost {
                                    why,
                                    cut_turn,
                                    resumed,
                                })
                                .await;
                            if again {
                                sent_again = true;
                                continue;
                            }
                            if let Some(message) = failed {
                                let _ = event_tx.send(SessionEvent::PromptFailed { message }).await;
                            }
                        }
                    }
                    break;
                }
            }
            // Nothing in flight, so nothing waits behind it either.
            Command::Cancel | Command::CancelAll | Command::Withdraw(_) | Command::Expedite(_) => {}
            Command::HandOver(reply) => {
                let _ = reply.send(None);
            }
            // Control commands are never fatal: a rejected mode or config
            // change must not tear down a healthy conversation.
            Command::SetMode(mode) => {
                // Bounded: a catatonic adapter must not leave the mode UI
                // optimistically switched forever.
                let request = connection
                    .send_request(SetSessionModeRequest::new(session_id.clone(), mode.clone()));
                let result =
                    tokio::time::timeout(std::time::Duration::from_secs(10), request.block_task())
                        .await;
                let message = match result {
                    Ok(Ok(_)) => None,
                    Ok(Err(e)) => Some(e.to_string()),
                    Err(_) => Some("agent did not respond within 10s".into()),
                };
                if let Some(message) = message {
                    let _ = event_tx
                        .send(SessionEvent::ModeChangeFailed { mode, message })
                        .await;
                }
            }
            Command::SetConfigOption(config, value) => {
                let event = match connection
                    .send_request(SetSessionConfigOptionRequest::new(
                        session_id.clone(),
                        config,
                        value,
                    ))
                    .block_task()
                    .await
                {
                    Ok(response) => SessionEvent::ConfigSet(response.config_options),
                    Err(e) => SessionEvent::CommandFailed {
                        message: e.to_string(),
                    },
                };
                let _ = event_tx.send(event).await;
            }
            Command::SetConfigBool(config, value) => {
                use agent_client_protocol::v1::schema::SessionConfigOptionValue;
                if let Err(e) = connection
                    .send_request(SetSessionConfigOptionRequest::new(
                        session_id.clone(),
                        config,
                        SessionConfigOptionValue::Boolean { value },
                    ))
                    .block_task()
                    .await
                {
                    let _ = event_tx
                        .send(SessionEvent::CommandFailed {
                            message: e.to_string(),
                        })
                        .await;
                }
            }
            // A turn the host began itself: busy with it, as with one
            // attached to mid-way, until it ends.
            Command::FollowHostTurn { since } => {
                let _ = event_tx.send(SessionEvent::TurnRunning { since }).await;
                if !follow_host_turn(
                    connection,
                    &session_id,
                    &mut queued,
                    &command_rx,
                    &event_tx,
                    &auth_methods,
                    revive,
                )
                .await?
                {
                    return Ok(());
                }
            }
            Command::Authenticate(method) => {
                // Late re-auth (e.g. expired credentials mid-session).
                if let Err(e) = connection
                    .send_request(AuthenticateRequest::new(method))
                    .block_task()
                    .await
                {
                    let _ = event_tx
                        .send(SessionEvent::CommandFailed {
                            message: e.to_string(),
                        })
                        .await;
                }
            }
        }
    }
}

/// How a Stop reaches the agent: [`taste_core::agent_host::TERMINAL_CANCEL`]
/// on `connection`, sent from a task of its own, since the Stop is pressed on
/// the GTK thread. A refusal (the command ended meanwhile) is logged; the
/// command's own end is what the chat draws.
fn cancel_terminal(connection: ConnectionTo<Agent>) -> crate::terminal::CancelTerminal {
    let runtime = tokio::runtime::Handle::current();
    std::sync::Arc::new(move |session: &str, terminal: &str| {
        let connection = connection.clone();
        let params = serde_json::json!({ "sessionId": session, "terminalId": terminal });
        runtime.spawn(async move {
            let asked = agent_client_protocol::UntypedMessage::new(
                taste_core::agent_host::TERMINAL_CANCEL,
                params,
            )
            .map(|request| connection.send_request(request));
            let answer = match asked {
                Ok(sent) => sent.block_task().await.map(drop),
                Err(e) => Err(e),
            };
            if let Err(e) = answer {
                tracing::warn!("the agent did not stop the command: {e}");
            }
        });
    })
}

/// Follow a turn this session did not start — one running when it
/// attached, or one its host began itself — to its end, through the
/// [`taste_core::agent_host::AWAIT_TURN`] the line pump answers with that
/// turn's own `session/prompt` result (`crate::hosted`). `false` once the
/// session is over.
async fn follow_host_turn(
    connection: &ConnectionTo<Agent>,
    session_id: &agent_client_protocol::v1::schema::SessionId,
    queued: &mut std::collections::VecDeque<Command>,
    command_rx: &async_channel::Receiver<Command>,
    event_tx: &async_channel::Sender<SessionEvent>,
    auth_methods: &[AuthMethod],
    revive: &Revive,
) -> Result<bool, agent_client_protocol::Error> {
    let wait = connection.send_request(agent_client_protocol::UntypedMessage::new(
        taste_core::agent_host::AWAIT_TURN,
        serde_json::json!({}),
    )?);
    let turn = Box::pin(async move {
        let value = wait.block_task().await?;
        serde_json::from_value::<agent_client_protocol::v1::schema::PromptResponse>(value)
            .map_err(agent_client_protocol::Error::into_internal_error)
    });
    match drive_turn(
        connection,
        session_id,
        turn,
        queued,
        command_rx,
        event_tx,
        auth_methods,
        revive,
    )
    .await?
    {
        Turned::Ended(response) => {
            let _ = event_tx
                .send(SessionEvent::TurnEnded {
                    reason: response.stop_reason,
                    usage: response.usage,
                })
                .await;
            Ok(true)
        }
        Turned::Failed => Ok(true),
        Turned::Over => Ok(false),
        // Whoever sent it, the turn was delivered: it ends, and the
        // session is asked back for the next.
        Turned::Lost { why, .. } => {
            let resumed = revive_session(connection, session_id, revive).await;
            let _ = event_tx
                .send(SessionEvent::SessionLost {
                    why,
                    cut_turn: true,
                    resumed,
                })
                .await;
            Ok(true)
        }
    }
}

/// The command that reaches the IDE's MCP server, and its arguments.
type McpBridge = (String, Vec<String>);

/// What a session needs to be asked back on its own connection: where
/// it runs, the IDE's MCP server, and whether the agent resumes one at all
/// (without replaying it, which would draw the conversation twice).
///
/// And whether it takes a message into a running turn ([`advertises_steering`]),
/// which is the other thing a turn's following needs to know of its agent.
struct Revive {
    cwd: PathBuf,
    mcp_bridge: Option<McpBridge>,
    /// What a session asks of its agent as it opens (`crate::tasks`).
    session_meta: Option<Meta>,
    can_resume: bool,
    steers: bool,
    live: std::sync::Arc<Live>,
}

/// Whether `error`, answering a prompt, says the agent no longer holds
/// `session`, and if so whether it went under the turn (`true`: the prompt
/// was delivered and worked on) or before it (`false`: nothing received
/// it). The pinned Claude Code adapter evicts a session whose Claude
/// process died — an OOM kill in the container, say — failing the turn
/// with "exited unexpectedly" and every later prompt with ACP's resource
/// not found, naming the session; another end leaves a husk that answers
/// "session has ended". Its own advice is to start a new session; the
/// conversation is on disk, so it is resumed instead (2026-12-08: thirteen
/// prompts to zanjero's agent refused one after another, its process
/// killed under a conformance run).
fn session_lost(
    error: &agent_client_protocol::Error,
    session: &agent_client_protocol::v1::schema::SessionId,
) -> Option<bool> {
    if error.message.contains("process exited unexpectedly") {
        return Some(true);
    }
    if error.message.contains("session has ended") {
        return Some(false);
    }
    let named = error
        .data
        .as_ref()
        .and_then(|data| data.get("sessionId"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|named| named == session.to_string());
    (error.code == agent_client_protocol::ErrorCode::RESOURCE_NOT_FOUND && named).then_some(false)
}

/// The agent host's number for a notification, which its line pump put in
/// `_meta` on the way past (`crate::hosted`).
fn numbered(meta: Option<&Meta>) -> Option<taste_core::chatarchive::Numbered> {
    let meta = meta?;
    Some(taste_core::chatarchive::Numbered {
        seq: meta.get(taste_core::agent_host::SEQ_META)?.as_u64()?,
        epoch: meta
            .get(taste_core::agent_host::EPOCH_META)?
            .as_str()?
            .to_string(),
    })
}

/// Ask the agent for `session` back, as the window that started it would
/// resume it: its cwd and the IDE's MCP server, bounded so a wedged agent
/// cannot hold the chat. `Err` with why when it will not.
async fn revive_session(
    connection: &ConnectionTo<Agent>,
    session: &agent_client_protocol::v1::schema::SessionId,
    revive: &Revive,
) -> Result<(), String> {
    if !revive.can_resume {
        return Err("the agent does not resume a conversation".into());
    }
    let mut request = ResumeSessionRequest::new(session.clone(), revive.cwd.clone());
    request.meta = revive.session_meta.clone();
    if let Some((command, args)) = &revive.mcp_bridge {
        request.mcp_servers.push(mcp_server_entry(command, args));
    }
    let asked = connection.send_request(request).block_task();
    match tokio::time::timeout(std::time::Duration::from_secs(120), asked).await {
        Ok(Ok(_)) => {
            tracing::info!("session {session}: lost by the agent, and resumed");
            Ok(())
        }
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("the agent did not answer within two minutes".into()),
    }
}

/// How a turn [`drive_turn`] followed came out.
enum Turned {
    Ended(Box<agent_client_protocol::v1::schema::PromptResponse>),
    /// Refused or failed; the connection goes on.
    Failed,
    /// The agent lost the session ([`session_lost`]): under the turn
    /// (`cut_turn`), or before the prompt reached it.
    Lost {
        why: String,
        cut_turn: bool,
    },
    /// The session is over: the UI dropped its client, or the adapter
    /// stopped answering after an authentication failure.
    Over,
}

type TurnFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<
                    agent_client_protocol::v1::schema::PromptResponse,
                    agent_client_protocol::Error,
                >,
            > + Send
            + 'a,
    >,
>;

/// The steering extension's request: a message for the turn under way, which
/// the agent takes at its next step rather than after the turn
/// (`@agentclientprotocol/claude-agent-acp`'s `v1/steering.js`).
pub const STEER_METHOD: &str = "_session/steering";

/// Whether `init` advertises the steering extension: `_meta.steering.supported`
/// at the top of the agent's `initialize` answer, a sibling of its
/// capabilities, as the pinned Claude Code adapter puts it.
pub fn advertises_steering(init: &InitializeResponse) -> bool {
    init.meta
        .as_ref()
        .and_then(|meta| meta.get("steering"))
        .and_then(|steering| steering.get("supported"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Whether a prompt beginning with `text` may go into a running turn: not a
/// command (`/compact`, `/model`, an agent's own), which is a command only
/// as a prompt of its own, and inside a turn would be words the agent reads.
pub fn steerable(text: &str) -> bool {
    !text.trim_start().starts_with('/')
}

/// [`steerable`] for a prompt's blocks: its first text block's words.
fn steerable_blocks(blocks: &[ContentBlock]) -> bool {
    blocks
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .is_none_or(steerable)
}

/// What the agent said of a message offered to its running turn.
enum Steer {
    /// In the turn: it takes it at its next step.
    Injected,
    /// Not taken there (no turn on its side any more, a refusal, or the
    /// connection gone): it waits behind the turn, why given.
    Declined(String),
}

/// A message on its way into the running turn, by the number it was
/// offered under ([`drive_turn`]'s `offered`).
type SteerFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = (u64, Steer)> + Send + 'a>>;

/// Offer `blocks` to the turn running in `session_id`, with the
/// `promptRequired` fallback, so a turn already over on the agent's side
/// leaves the message to the IDE, which sends it as a prompt of its own.
fn steer(
    connection: &ConnectionTo<Agent>,
    session_id: &agent_client_protocol::v1::schema::SessionId,
    blocks: &[ContentBlock],
    number: u64,
) -> SteerFuture<'static> {
    let params = serde_json::json!({
        "sessionId": session_id.to_string(),
        "prompt": blocks,
        "_meta": { "steering": { "idleBehavior": "promptRequired" } },
    });
    let sent = agent_client_protocol::UntypedMessage::new(STEER_METHOD, params)
        .map(|request| connection.send_request(request));
    Box::pin(async move {
        let answer = match sent {
            Ok(sent) => sent.block_task().await,
            Err(e) => Err(e),
        };
        let steer = match answer {
            Ok(answer)
                if answer.get("outcome").and_then(serde_json::Value::as_str)
                    == Some("injected") =>
            {
                Steer::Injected
            }
            Ok(answer) => Steer::Declined(format!("the agent answered {answer}")),
            Err(e) => Steer::Declined(e.to_string()),
        };
        (number, steer)
    })
}

/// How long a turn that has ended waits for the agent's word on the
/// messages offered to it, before it takes them as declined.
const STEER_SETTLE: std::time::Duration = std::time::Duration::from_secs(10);

/// The messages offered to a running turn ([`steer`]), until the agent says
/// what it did with each.
#[derive(Default)]
struct Steering<'a> {
    answers: futures::stream::FuturesUnordered<SteerFuture<'a>>,
    offered: std::collections::HashMap<u64, Command>,
    next: u64,
    /// The turn was stopped with what waits behind it (Ctrl+Stop, or a
    /// message fast-forwarded past it): a message the agent then declines
    /// goes with the rest, never sent.
    dropping: bool,
}

impl<'a> Steering<'a> {
    fn offer(
        &mut self,
        connection: &ConnectionTo<Agent>,
        session_id: &agent_client_protocol::v1::schema::SessionId,
        prompt: Command,
    ) {
        let Command::Prompt { blocks, .. } = &prompt else {
            return;
        };
        let number = self.next;
        self.next += 1;
        self.answers
            .push(steer(connection, session_id, blocks, number));
        self.offered.insert(number, prompt);
    }

    /// Said to the chat: in the turn, or waiting behind it (or dropped, if
    /// the turn was stopped with what waits).
    async fn settle(
        &mut self,
        number: u64,
        steer: Steer,
        queued: &mut std::collections::VecDeque<Command>,
        event_tx: &async_channel::Sender<SessionEvent>,
    ) {
        let Some(prompt) = self.offered.remove(&number) else {
            return;
        };
        let id = match &prompt {
            Command::Prompt { id, .. } => id.clone(),
            _ => None,
        };
        match steer {
            Steer::Injected => {
                let _ = event_tx.send(SessionEvent::Steered { id }).await;
            }
            Steer::Declined(why) => {
                tracing::info!("a message for the running turn waits behind it instead: {why}");
                if self.dropping {
                    let _ = event_tx
                        .send(SessionEvent::QueuedWithdrawn {
                            ids: id.into_iter().collect(),
                        })
                        .await;
                } else {
                    queued.push_back(prompt);
                    let _ = event_tx.send(SessionEvent::SteerDeclined { id }).await;
                }
            }
        }
    }

    /// The turn is over: every answer still to come is waited for, a while,
    /// so the chat hears where each message went before it hears the turn
    /// end; one the agent never answers waits behind the turn.
    async fn settle_all(
        &mut self,
        queued: &mut std::collections::VecDeque<Command>,
        event_tx: &async_channel::Sender<SessionEvent>,
    ) {
        use futures::StreamExt as _;
        let deadline = tokio::time::Instant::now() + STEER_SETTLE;
        while !self.answers.is_empty() {
            match tokio::time::timeout_at(deadline, self.answers.next()).await {
                Ok(Some((number, steer))) => self.settle(number, steer, queued, event_tx).await,
                Ok(None) | Err(_) => break,
            }
        }
        self.answers = Default::default();
        let mut left: Vec<u64> = self.offered.keys().copied().collect();
        left.sort_unstable();
        for number in left {
            self.settle(
                number,
                Steer::Declined("the agent did not answer in time".into()),
                queued,
                event_tx,
            )
            .await;
        }
    }
}

/// Follow one turn to its end, serving Cancel and its kin meanwhile and
/// queuing everything else behind it — but for a prompt, which goes into
/// the turn when the agent `steers` ([`steer`]), and waits behind it only
/// if the agent will not take it there.
#[allow(clippy::too_many_arguments)]
async fn drive_turn(
    connection: &ConnectionTo<Agent>,
    session_id: &agent_client_protocol::v1::schema::SessionId,
    mut turn: TurnFuture<'_>,
    queued: &mut std::collections::VecDeque<Command>,
    command_rx: &async_channel::Receiver<Command>,
    event_tx: &async_channel::Sender<SessionEvent>,
    auth_methods: &[AuthMethod],
    revive: &Revive,
) -> Result<Turned, agent_client_protocol::Error> {
    use futures::StreamExt as _;
    let _under_way = TurnUnderWay::begin(&revive.live);
    let mut steering = Steering::default();
    // Keep serving Cancel while the turn runs; the prompt then resolves
    // with StopReason::Cancelled on its own.
    let turned = loop {
        tokio::select! {
            result = &mut turn => break match result {
                Ok(response) => Turned::Ended(Box::new(response)),
                Err(error) => {
                    if let Some(cut_turn) = session_lost(&error, session_id) {
                        steering.settle_all(queued, event_tx).await;
                        return Ok(Turned::Lost {
                            why: error.message.clone(),
                            cut_turn,
                        });
                    }
                    // A rejected prompt (auth expiry, agent hiccup) must not
                    // kill the connection.
                    let message = error.to_string();
                    let auth_failure = message.contains("Authentication required");
                    if auth_failure && !auth_methods.is_empty() {
                        let _ = event_tx
                            .send(SessionEvent::AuthRequired {
                                methods: auth_methods.to_vec(),
                            })
                            .await;
                    }
                    steering.settle_all(queued, event_tx).await;
                    let _ = event_tx
                        .send(SessionEvent::PromptFailed { message })
                        .await;
                    if auth_failure {
                        // Probed behavior: after rejecting a prompt for
                        // auth, the adapter stops answering requests
                        // entirely. End the session; the next send spawns
                        // fresh.
                        return Ok(Turned::Over);
                    }
                    return Ok(Turned::Failed);
                }
            },
            Some((number, steer)) = steering.answers.next(), if !steering.answers.is_empty() => {
                steering.settle(number, steer, queued, event_tx).await;
            }
            command = command_rx.recv() => match command {
                // A message written during the turn, to an agent that takes
                // one into it: offered there, and queued only if declined.
                Ok(prompt @ Command::Prompt { queued: Some(_), .. })
                    if revive.steers
                        && matches!(&prompt, Command::Prompt { blocks, .. } if steerable_blocks(blocks)) =>
                {
                    steering.offer(connection, session_id, prompt);
                }
                Ok(Command::Cancel) => {
                    connection.send_notification(CancelNotification::new(session_id.clone()))?;
                    let _ = event_tx.send(SessionEvent::TurnCancelled).await;
                }
                Ok(Command::CancelAll) => {
                    connection.send_notification(CancelNotification::new(session_id.clone()))?;
                    let _ = event_tx.send(SessionEvent::TurnCancelled).await;
                    // What waits behind the turn goes too; a mode or a
                    // setting changed meanwhile stays.
                    steering.dropping = true;
                    let before = queued.len();
                    queued.retain(|command| !matches!(command, Command::Prompt { .. }));
                    let count = before - queued.len();
                    if count > 0 {
                        let _ = event_tx.send(SessionEvent::QueuedDropped { count }).await;
                    }
                }
                Ok(Command::HandOver(reply)) => {
                    let (prompt, ids) = hand_over(queued);
                    if !ids.is_empty() {
                        let _ = event_tx.send(SessionEvent::QueuedHandedOver { ids }).await;
                    }
                    let _ = reply.send(prompt);
                }
                Ok(Command::Withdraw(id)) => {
                    let before = queued.len();
                    queued.retain(|command| !is_prompt(command, &id));
                    if queued.len() < before {
                        let _ = event_tx
                            .send(SessionEvent::QueuedWithdrawn { ids: vec![id] })
                            .await;
                    }
                }
                Ok(Command::Expedite(id)) => {
                    // Still waiting, or nothing: once it has gone there is
                    // no turn of its to bring forward.
                    if let Some(at) = queued.iter().position(|c| is_prompt(c, &id)) {
                        let kept = queued.remove(at);
                        let mut dropped = Vec::new();
                        queued.retain(|command| match command {
                            Command::Prompt { id, .. } => {
                                dropped.push(id.clone().unwrap_or_default());
                                false
                            }
                            _ => true,
                        });
                        if let Some(kept) = kept {
                            queued.push_front(kept);
                        }
                        steering.dropping = true;
                        connection.send_notification(CancelNotification::new(session_id.clone()))?;
                        let _ = event_tx.send(SessionEvent::TurnCancelled).await;
                        if !dropped.is_empty() {
                            let _ = event_tx
                                .send(SessionEvent::QueuedWithdrawn { ids: dropped })
                                .await;
                        }
                    }
                }
                Ok(other) => queued.push_back(other),
                Err(_) => return Ok(Turned::Over), // UI dropped the client
            },
        }
    };
    // Where each message offered to the turn went is said before the turn
    // ends, so the chat never takes a message that went into this turn for
    // the next one's.
    steering.settle_all(queued, event_tx).await;
    Ok(turned)
}

/// The IDE's MCP stdio bridge as a session mcp_servers entry.
fn mcp_server_entry(command: &str, args: &[String]) -> McpServer {
    McpServer::Stdio(McpServerStdio::new("taste-ide", command).args(args.to_vec()))
}

/// Serve `fs/read_text_file`: the editor's live buffer when the UI reports
/// one, else the disk. Confined to the workspace either way — this handler
/// runs UNCONFINED in the IDE process, so the boundary the agent's sandbox
/// enforces for its own fs must be enforced here too, not assumed.
async fn read_text_file(
    probe: Option<&taste_core::ui_probe::UiProbe>,
    files: &taste_core::files::Files,
    root: &std::path::Path,
    path: &std::path::Path,
    line: Option<u32>,
    limit: Option<u32>,
) -> Result<String, String> {
    let canonical = confine(files, root, path).await?;
    let buffered = match probe {
        Some(probe) => match tokio::time::timeout(
            std::time::Duration::from_secs(2),
            probe.request(taste_core::ui_probe::UiRequest::BufferText {
                path: canonical.clone(),
            }),
        )
        .await
        {
            Ok(Ok(taste_core::ui_probe::UiReply::BufferText(text))) => text,
            // Unattached, slow, or surprised UI: the disk answers. A read
            // must degrade to slightly-stale, never to failure.
            _ => None,
        },
        None => None,
    };
    let content = match buffered {
        Some(text) => text,
        None => {
            // Wherever the files are: this host's disk, or the keeper of
            // the VM the checkout is in. Off the reactor either way.
            let files = files.clone();
            let read_path = canonical.clone();
            tokio::task::spawn_blocking(move || {
                taste_core::textfile::read_text(&files, &read_path).map(|(text, _)| text)
            })
            .await
            .map_err(|e| format!("read task failed: {e}"))?
            .map_err(|e| format!("{}: {e}", canonical.display()))?
        }
    };
    Ok(slice_lines(&content, line, limit))
}

/// The path an agent named, confined to the workspace it is in.
///
/// On this host both sides are canonicalized, so neither `..` nor a
/// symlink steps outside. For a checkout in a VM there is nothing here to
/// canonicalize: the path is normalized lexically — `.` dropped, `..`
/// folded, never past the root — and the containment holds by
/// construction, since the keeper's container mounts the workspace's
/// directory and nothing else.
async fn confine(
    files: &taste_core::files::Files,
    root: &std::path::Path,
    path: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    if files.is_local() {
        let canonical = tokio::fs::canonicalize(path)
            .await
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let root = tokio::fs::canonicalize(root)
            .await
            .map_err(|e| format!("{}: {e}", root.display()))?;
        if !canonical.starts_with(&root) {
            return Err(format!(
                "{} is outside the workspace; agents read workspace files only",
                path.display()
            ));
        }
        return Ok(canonical);
    }
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let mut normalized = std::path::PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    if !normalized.starts_with(root) {
        return Err(format!(
            "{} is outside the workspace; agents read workspace files only",
            path.display()
        ));
    }
    Ok(normalized)
}

/// Serve `fs/write_text_file`: the agent hands over new contents and the
/// IDE applies them.
///
/// **This is the enforcement point.** The agent's sandbox no longer binds
/// the workspace, so no mount stands between the agent and a file —
/// `taste_core::policy::write_allowed` is what permits or refuses, which
/// is what CLAUDE.md has always claimed it was. It resolves symlinks
/// before deciding, because the repo is untrusted and can commit them.
///
/// With a UI attached the editor applies the write, so a file the user has
/// open takes the edit into their buffer and undo stack. Headless (tests,
/// no window) it goes through the same `taste_core::textfile` save the
/// editor would have used — same policy check, same `.editorconfig`
/// handling, same bytes.
async fn write_text_file(
    probe: Option<&taste_core::ui_probe::UiProbe>,
    files: &taste_core::files::Files,
    root: &std::path::Path,
    path: &std::path::Path,
    content: &str,
) -> Result<(), String> {
    // Refuse before bothering the UI, with the one rule there is.
    if !taste_core::policy::write_allowed(root, path) {
        return Err(format!(
            "{} is outside the writable workspace; agents write workspace files only \
             (and never .git). See ide_write_policy.",
            path.display()
        ));
    }
    // The editor applies every write it can be asked to: a file it has
    // open — on this host or in a checkout in a VM, whose tabs read it
    // through the files service — changes in its buffer, and one it has
    // not is saved by the editor's own code. Only a write with no window
    // to ask goes straight through the files service.
    let editor_applies = probe.filter(|probe| probe.is_attached());
    let Some(probe) = editor_applies else {
        // Off-thread because this is blocking IO and the caller is a
        // protocol dispatch task — the same rule the GTK side lives by.
        let (root, path, content, files) = (
            root.to_path_buf(),
            path.to_path_buf(),
            content.to_string(),
            files.clone(),
        );
        return tokio::task::spawn_blocking(move || {
            let (_, format) = taste_core::textfile::load_via(&files, &path)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            taste_core::textfile::save_via(&files, &root, &path, &content, &format.literal())
                .map(|_| ())
        })
        .await
        .map_err(|e| format!("write task failed: {e}"))?;
    };
    // A write must not silently half-land, so unlike a read this does NOT
    // fall back to the disk on timeout: the editor may have applied it
    // already, and writing again behind it could clobber the user's
    // buffer. An error is honest and the agent can retry — the request
    // carries whole file contents, so a retry is idempotent.
    match tokio::time::timeout(
        std::time::Duration::from_secs(10),
        // `fs/write_text_file` is "write this content": as sent, not as the
        // user's editor would tidy it.
        probe.request(taste_core::ui_probe::UiRequest::BufferWrite {
            path: path.to_path_buf(),
            content: content.to_string(),
            literal: true,
        }),
    )
    .await
    {
        Ok(Ok(taste_core::ui_probe::UiReply::BufferWrite(result))) => result,
        Ok(Ok(taste_core::ui_probe::UiReply::Error(message))) => Err(message),
        Ok(Ok(_)) => Err("editor answered a write with the wrong reply".into()),
        Ok(Err(e)) => Err(format!("{}: {e}", path.display())),
        Err(_) => Err(format!(
            "{}: the editor did not answer within 10s; the write may or may not have \
             landed — read the file back before retrying",
            path.display()
        )),
    }
}

/// ACP's read window: `line` is 1-based, `limit` caps the line count.
/// Untouched text passes through byte-identical (trailing newline kept).
fn slice_lines(text: &str, line: Option<u32>, limit: Option<u32>) -> String {
    if line.is_none() && limit.is_none() {
        return text.to_string();
    }
    let skip = line.map(|l| l.saturating_sub(1) as usize).unwrap_or(0);
    let take = limit.map(|l| l as usize).unwrap_or(usize::MAX);
    text.lines()
        .skip(skip)
        .take(take)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The option that says yes to this call.
///
/// Option ORDER means nothing — agents list them however they like, and a
/// reject-kinded option is regularly first. Taking `options.first()` sent a
/// refusal about as often as an approval, silently, because the caller
/// announced "approved" either way and only the failed tool call gave it
/// away. Match on the kind.
///
/// A one-shot allow beats "always": saying yes to a call means "yes, this
/// one", not "rewrite the agent's standing policy".
pub fn allow_option(options: &[PermissionOption]) -> Option<&PermissionOption> {
    find_kind(options, PermissionOptionKind::AllowOnce)
        .or_else(|| find_kind(options, PermissionOptionKind::AllowAlways))
}

/// The option that says no. Preferred over [`RequestPermissionOutcome::Cancelled`]
/// when the agent offers one: "the user declined" and "the turn was
/// cancelled" are different facts, and agents act on the difference.
pub fn reject_option(options: &[PermissionOption]) -> Option<&PermissionOption> {
    find_kind(options, PermissionOptionKind::RejectOnce)
        .or_else(|| find_kind(options, PermissionOptionKind::RejectAlways))
}

/// The option of exactly this kind — no fallback, no preference.
///
/// [`allow_option`] and [`reject_option`] answer "how do I say yes/no",
/// and their one-shot preference is right for that question. This answers
/// a different one: "which option is THIS button". A card that offered
/// "don't ask again" and sent the one-shot would be a card that lied about
/// what it did, and the user would go on being asked with no way to tell
/// why.
pub fn option_of_kind(
    options: &[PermissionOption],
    kind: PermissionOptionKind,
) -> Option<&PermissionOption> {
    find_kind(options, kind)
}

/// Every answer the agent offered, in the order a card shows them:
/// refusals on the left, approvals on the right, and each standing answer
/// just outboard of the one-shot it strengthens.
///
/// Order in the request means nothing (agents list them however they
/// like), so the card cannot simply render what it was handed. This is the
/// card's own order and there are three reasons for it. GNOME puts the
/// affirmative last, so the one-shot yes — the suggested action, and the
/// common answer — stays rightmost however many answers there are. The
/// everyday two-option card is unchanged, because the pair falls out of
/// this order as "no, yes". And a standing answer stands beside the one it
/// strengthens rather than in a group of its own, because that is the
/// relationship: "don't ask again" is a stronger yes, not a different
/// subject. Both sides grow together — a standing *no* was dropped by
/// exactly the same fallback a standing yes was.
pub fn card_options(options: &[PermissionOption]) -> Vec<&PermissionOption> {
    [
        PermissionOptionKind::RejectAlways,
        PermissionOptionKind::RejectOnce,
        PermissionOptionKind::AllowAlways,
        PermissionOptionKind::AllowOnce,
    ]
    .into_iter()
    .filter_map(|kind| find_kind(options, kind))
    .collect()
}

/// Whether this kind says yes.
pub fn kind_allows(kind: PermissionOptionKind) -> bool {
    matches!(
        kind,
        PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways
    )
}

/// Whether this kind is a standing answer — one that outlives the call it
/// was given about.
pub fn kind_stands(kind: PermissionOptionKind) -> bool {
    matches!(
        kind,
        PermissionOptionKind::AllowAlways | PermissionOptionKind::RejectAlways
    )
}

fn find_kind(
    options: &[PermissionOption],
    kind: PermissionOptionKind,
) -> Option<&PermissionOption> {
    options.iter().find(|option| option.kind == kind)
}

/// Answer a request by selecting `option`.
pub fn outcome_for(option: &PermissionOption) -> RequestPermissionOutcome {
    RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option.option_id.clone()))
}

/// Approve a request by taking its allow option. Cancels when the agent
/// offered no way to allow — callers must surface THAT as the unanswered
/// question it is, never as an approval.
pub fn first_allow_outcome(request: &RequestPermissionRequest) -> RequestPermissionOutcome {
    match allow_option(&request.options) {
        Some(option) => outcome_for(option),
        None => RequestPermissionOutcome::Cancelled,
    }
}

/// The agent's sign-in command, wrapped in the SAME confinement the agent
/// itself runs under. Credentials must land in the exact home the agent
/// reads: running the login in any other execution context (the
/// devcontainer, the host shell) signs in a different universe — the
/// original bug was `npx … auth login` failing inside the devcontainer
/// while the agent lived in its own container with `taste-agent-home`.
///
/// Mirrors [`AgentClient::spawn`]'s confinement cascade minus the MCP
/// wiring (a login needs no IDE bridge). Env is empty where the wrapper
/// already bakes it in.
pub struct LoginCommand {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// The sign-in command, run in a console tab so a login TUI gets a real
/// pty. Confinement matches a normal agent spawn — including the workspace
/// stand-in, since a sign-in flow has no business reading the project.
///
/// With a `relocation`, which is where the agent itself runs, the sign-in
/// runs there too, so the credentials land in the home the agent reads.
pub fn login_command(
    spec: &AgentSpec,
    cwd: &std::path::Path,
    workspace_root: &std::path::Path,
    home_volume: &str,
    relocation: Option<&crate::Relocation>,
    extra_args: &[String],
    extra_env: &[(String, String)],
) -> Result<LoginCommand> {
    let git_policy = crate::sandbox::ensure_git_policy_file()?;
    let (url_script, url_dir) = crate::sandbox::ensure_url_bridge(workspace_root)?;
    let workspace_stub = crate::sandbox::ensure_workspace_stub(cwd)?;
    let mut spec = spec.clone();
    spec.args.extend(extra_args.iter().cloned());
    spec.env.extend(extra_env.iter().cloned());

    // Self-hosting bootstrap: agent and IDE share this container already.
    if crate::sandbox::inside_container() {
        let mut env = spec.env.clone();
        env.push(("GIT_CONFIG_GLOBAL".into(), git_policy.display().to_string()));
        env.push(("BROWSER".into(), url_script.display().to_string()));
        return Ok(LoginCommand {
            program: spec.command.clone(),
            args: spec.args.clone(),
            env,
        });
    }

    if let Some(relocation) = relocation {
        let (program, args) = crate::relocate::relocated_login_command(&spec, cwd, relocation);
        return Ok(LoginCommand {
            program,
            args,
            env: Vec::new(),
        });
    }

    crate::sandbox::runs_outside_a_container(&spec.command)?;
    let flatpak = std::path::Path::new("/.flatpak-info").exists();
    if !flatpak && !crate::sandbox::bwrap_available() {
        anyhow::bail!("bubblewrap (bwrap) not found: agents only run confined, never unconfined");
    }
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()));
    let agent_home = crate::sandbox::ensure_agent_home(home_volume)?;
    let (mut program, mut args) = crate::sandbox::wrap(
        &spec,
        cwd,
        &workspace_stub,
        &home,
        &agent_home,
        &git_policy,
        None,
        Some((&url_script, &url_dir)),
    );
    if flatpak {
        args.insert(0, program);
        args.insert(0, "--host".into());
        program = "flatpak-spawn".into();
    }
    Ok(LoginCommand {
        program,
        args,
        env: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Steering is what the agent's `initialize` says at its top, under
    /// `_meta.steering.supported`, as the pinned Claude Code adapter puts
    /// it; an agent that says nothing, or says it elsewhere, does not steer.
    #[test]
    fn steering_is_read_from_the_initialize_answers_meta() {
        let answer = |extra: serde_json::Value| -> InitializeResponse {
            let mut value = serde_json::json!({
                "protocolVersion": 1,
                "agentCapabilities": {},
                "authMethods": [],
            });
            if let (Some(object), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
                object.extend(extra.clone());
            }
            serde_json::from_value(value).unwrap()
        };
        assert!(advertises_steering(&answer(serde_json::json!({
            "_meta": { "steering": { "supported": true }, "sessionRead": {} },
        }))));
        assert!(!advertises_steering(&answer(serde_json::json!({}))));
        assert!(!advertises_steering(&answer(serde_json::json!({
            "_meta": { "steering": { "supported": false } },
        }))));
        assert!(!advertises_steering(&answer(serde_json::json!({
            "agentCapabilities": { "_meta": { "steering": { "supported": true } } },
        }))));
    }

    /// A command waits for the turn's end, since inside a turn it would be
    /// words; anything else may go into the turn, attachments included.
    #[test]
    fn a_command_is_never_steered() {
        let text = |t: &str| ContentBlock::Text(TextContent::new(t.to_string()));
        assert!(steerable("look at the tests first"));
        assert!(!steerable("/compact"));
        assert!(!steerable("  /model opus"));
        let picture = ContentBlock::Image(agent_client_protocol::v1::schema::ImageContent::new(
            "iVBORw0KGgo=",
            "image/png",
        ));
        assert!(steerable_blocks(&[picture.clone(), text("what is this?")]));
        assert!(!steerable_blocks(&[picture.clone(), text("/review")]));
        assert!(steerable_blocks(&[picture]));
    }

    /// The messages that waited behind a turn go out as one prompt, each
    /// after its own note and in the order written; a prompt that did not
    /// wait, and anything after a command that is not a prompt, keep their
    /// own turns.
    #[test]
    fn the_messages_that_waited_go_out_together() {
        use taste_core::queued::{Queued, Reference};
        let text = |t: &str| ContentBlock::Text(TextContent::new(t.to_string()));
        let written = Queued::new(Reference::TurnStart, &Default::default());
        let prompt = |t: &str, waited: bool| Command::Prompt {
            blocks: vec![text(t)],
            queued: waited.then(|| written.clone()),
            id: None,
        };
        let mut queued: std::collections::VecDeque<Command> = [
            prompt("second", true),
            prompt("third", true),
            prompt("utility", false),
            prompt("fourth", true),
        ]
        .into_iter()
        .collect();
        let (blocks, count) = join_waiting(vec![text("first")], &written, &mut queued);
        assert_eq!(count, 2);
        let said: Vec<String> = blocks
            .iter()
            .map(|b| match b {
                ContentBlock::Text(t) => t.text.clone(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(said.len(), 6);
        for (i, message) in ["first", "second", "third"].iter().enumerate() {
            assert!(said[2 * i].starts_with("[Queued for "), "{said:?}");
            assert_eq!(said[2 * i + 1], *message);
        }
        assert_eq!(
            queued.len(),
            2,
            "the utility prompt and what follows it wait"
        );

        let mut queued: std::collections::VecDeque<Command> =
            [Command::Cancel, prompt("later", true)]
                .into_iter()
                .collect();
        let (_, count) = join_waiting(vec![text("only")], &written, &mut queued);
        assert_eq!(count, 0, "a command between them keeps its place");
    }

    fn option(id: &str, kind: PermissionOptionKind) -> PermissionOption {
        PermissionOption::new(id.to_string(), id.to_string(), kind)
    }

    #[test]
    fn a_missing_command_is_named_not_dumped() {
        // The exact shape the pane showed for Gemini CLI in a container
        // without it: the crate's internal-error JSON around a crun message.
        let raw = "Internal error: {\n  \"spawned_at\": \"/home/dev/.cargo/registry/src/x/agent-client-protocol-2.0.0/src/rpc.rs:100\",\n  \"data\": \"Process exited with exit status: 127: Error: crun: executable file `gemini` not found in $PATH\"\n}";
        let said = describe_close_error(raw);
        assert!(said.starts_with("`gemini` is not installed"), "{said}");
        assert!(!said.contains("spawned_at"));
    }

    #[test]
    fn another_exit_keeps_its_data_line_only() {
        let raw = "Internal error: {\n  \"spawned_at\": \"/x/rpc.rs:100\",\n  \"data\": \"Process exited with exit status: 1\"\n}";
        assert_eq!(
            describe_close_error(raw),
            "Process exited with exit status: 1"
        );
    }

    #[test]
    fn the_data_is_unescaped_not_cut_at_its_first_quote() {
        // A container removed under a relocated agent: podman's exit, the
        // adapter's stderr after it, a quoted word inside.
        let raw = "Internal error: {\n  \"spawned_at\": \"/x/rpc.rs:100\",\n  \"data\": \"Process exited with exit status: 125: [session/create] phase=\\\"register\\\"\\nError: no such container\\n\"\n}";
        assert_eq!(
            describe_close_error(raw),
            "Process exited with exit status: 125: Error: no such container"
        );
    }

    /// The adapter's log lines are not the reason: podman's error is, and
    /// without one, the last line that is not a log line.
    #[test]
    fn the_reason_is_the_error_line_not_the_adapters_log() {
        let raw = "Internal error: {\n  \"spawned_at\": \"/x/rpc.rs:100\",\n  \"data\": \"Process exited with exit status: 125: [session/models] sessionId=c1 phase=read-transcript durationMs=75\"\n}";
        assert_eq!(
            describe_close_error(raw),
            "Process exited with exit status: 125"
        );
        let raw = "Process exited with exit status: 1: [session/new] phase=x\nTypeError: boom\n";
        assert_eq!(
            describe_close_error(raw),
            "Process exited with exit status: 1: TypeError: boom"
        );
    }

    /// An agent ended by a signal, or with no status known, as the agent
    /// host says it: its log tail is not the reason there either.
    #[test]
    fn a_signals_end_is_the_signal_not_the_adapters_log() {
        let exited = |signal: Option<&str>, stderr: &str| {
            describe_close_error(
                &taste_core::agent_host::Exited {
                    code: None,
                    signal: signal.map(str::to_string),
                    stderr: stderr.into(),
                }
                .describe(),
            )
        };
        let log = "[session/create] sessionId=c1 phase=register durationMs=3\n\
                   [authStatus] session account carries no identity signal; keeping probe\n\
                   [idle-compaction] skip: cache TTL is 5m, not 1h";
        assert_eq!(exited(Some("SIGTERM"), log), "ended by SIGTERM");
        assert_eq!(exited(Some("SIGKILL"), ""), "ended by SIGKILL");
        assert_eq!(
            exited(None, log),
            "Process exited with exit status: unknown"
        );
    }

    #[test]
    fn text_that_is_not_that_shape_passes_through() {
        assert_eq!(describe_close_error("connection reset"), "connection reset");
    }

    #[test]
    fn approval_follows_the_kind_not_the_order() {
        // The shape that caused silent refusals: reject listed first.
        let options = [
            option("no", PermissionOptionKind::RejectOnce),
            option("yes", PermissionOptionKind::AllowOnce),
        ];
        assert_eq!(allow_option(&options).unwrap().name, "yes");
        assert_eq!(reject_option(&options).unwrap().name, "no");
    }

    #[test]
    fn once_beats_always_in_both_directions() {
        let options = [
            option("always", PermissionOptionKind::AllowAlways),
            option("once", PermissionOptionKind::AllowOnce),
            option("never", PermissionOptionKind::RejectAlways),
            option("not now", PermissionOptionKind::RejectOnce),
        ];
        assert_eq!(allow_option(&options).unwrap().name, "once");
        assert_eq!(reject_option(&options).unwrap().name, "not now");
    }

    #[test]
    fn always_is_taken_when_it_is_all_there_is() {
        let options = [option("always", PermissionOptionKind::AllowAlways)];
        assert_eq!(allow_option(&options).unwrap().name, "always");
        assert!(reject_option(&options).is_none());
    }

    #[test]
    fn no_allow_option_is_not_an_approval() {
        let options = [option("no", PermissionOptionKind::RejectOnce)];
        assert!(allow_option(&options).is_none());
    }

    /// The card shows every answer the agent offered, and sends the one the
    /// button says.
    ///
    /// This is the bug the card had: an agent offering yes, yes-and-don't-
    /// ask-again, and no had the first and the third rendered, so the
    /// user's only way to stop being asked was never on screen. Order in
    /// the request means nothing — here the reject is listed first and the
    /// always in the middle, which is a shape agents really send.
    #[test]
    fn the_card_shows_every_answer_and_sends_the_one_it_says() {
        let options = [
            option("never", PermissionOptionKind::RejectAlways),
            option("no", PermissionOptionKind::RejectOnce),
            option("always", PermissionOptionKind::AllowAlways),
            option("yes", PermissionOptionKind::AllowOnce),
        ];
        let shown: Vec<&str> = card_options(&options)
            .iter()
            .map(|o| o.name.as_str())
            .collect();
        assert_eq!(
            shown,
            vec!["never", "no", "always", "yes"],
            "refusals left, approvals right, the suggested one-shot last"
        );

        // Each button sends its OWN option id, and "always" is emphatically
        // not answered as a one-shot.
        for (kind, want) in [
            (PermissionOptionKind::AllowOnce, "yes"),
            (PermissionOptionKind::AllowAlways, "always"),
            (PermissionOptionKind::RejectOnce, "no"),
            (PermissionOptionKind::RejectAlways, "never"),
        ] {
            let chosen = option_of_kind(&options, kind).expect("offered");
            assert_eq!(chosen.name, want);
            assert_eq!(chosen.option_id.to_string(), want);
        }
        assert!(kind_allows(PermissionOptionKind::AllowAlways));
        assert!(!kind_allows(PermissionOptionKind::RejectAlways));
        assert!(kind_stands(PermissionOptionKind::AllowAlways));
        assert!(kind_stands(PermissionOptionKind::RejectAlways));
        assert!(!kind_stands(PermissionOptionKind::AllowOnce));

        // A request with only the pair every agent sends renders the pair,
        // in the order it always had — the everyday card does not move
        // because a third answer became possible — and nothing invents a
        // standing answer nobody offered.
        let plain = [
            option("yes", PermissionOptionKind::AllowOnce),
            option("no", PermissionOptionKind::RejectOnce),
        ];
        let pair: Vec<&str> = card_options(&plain)
            .iter()
            .map(|o| o.name.as_str())
            .collect();
        assert_eq!(pair, vec!["no", "yes"]);
        assert!(option_of_kind(&plain, PermissionOptionKind::AllowAlways).is_none());
    }

    /// `allow_option` must NOT grow the card's exactness: it is what the
    /// IDE's own "skip all prompts" override takes, and approving a call is
    /// not rewriting the agent's standing policy. The card asks
    /// `option_of_kind`; the override asks this.
    #[test]
    fn the_skip_prompts_override_still_takes_the_one_shot() {
        let options = [
            option("always", PermissionOptionKind::AllowAlways),
            option("once", PermissionOptionKind::AllowOnce),
            option("never", PermissionOptionKind::RejectAlways),
            option("not now", PermissionOptionKind::RejectOnce),
        ];
        assert_eq!(allow_option(&options).unwrap().name, "once");
        assert_eq!(reject_option(&options).unwrap().name, "not now");

        let request = RequestPermissionRequest::new(
            "session",
            agent_client_protocol::v1::schema::ToolCallUpdate::new(
                "call",
                agent_client_protocol::v1::schema::ToolCallUpdateFields::new(),
            ),
            options.to_vec(),
        );
        let RequestPermissionOutcome::Selected(selected) = first_allow_outcome(&request) else {
            panic!("an offered allow is an approval");
        };
        assert_eq!(
            selected.option_id.to_string(),
            "once",
            "auto-approve must not widen a standing policy"
        );
    }

    #[test]
    fn slice_lines_is_one_based_and_identity_without_params() {
        let text = "a\nb\nc\n";
        assert_eq!(slice_lines(text, None, None), "a\nb\nc\n");
        assert_eq!(slice_lines(text, Some(2), None), "b\nc");
        assert_eq!(slice_lines(text, Some(2), Some(1)), "b");
        assert_eq!(slice_lines(text, None, Some(2)), "a\nb");
        assert_eq!(slice_lines(text, Some(9), None), "");
    }

    #[tokio::test]
    async fn agent_reads_are_confined_to_the_workspace() {
        let root = tempfile::tempdir().unwrap();
        let inside = root.path().join("a.txt");
        std::fs::write(&inside, "buffered truth\n").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");
        std::fs::write(&secret, "no").unwrap();

        let content = read_text_file(
            None,
            &taste_core::files::Files::Local,
            root.path(),
            &inside,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(content, "buffered truth\n");

        // Straight path outside, and a `..` escape: both refused.
        let denied = read_text_file(
            None,
            &taste_core::files::Files::Local,
            root.path(),
            &secret,
            None,
            None,
        )
        .await;
        assert!(denied.unwrap_err().contains("outside the workspace"));
        let dotdot = root.path().join("..").join(
            secret
                .strip_prefix(outside.path().parent().unwrap())
                .unwrap(),
        );
        let denied = read_text_file(
            None,
            &taste_core::files::Files::Local,
            root.path(),
            &dotdot,
            None,
            None,
        )
        .await;
        assert!(denied.is_err());
    }

    #[tokio::test]
    async fn a_dirty_buffer_outranks_the_disk() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("a.rs");
        std::fs::write(&file, "on disk").unwrap();
        let probe = taste_core::ui_probe::UiProbe::new();
        let requests = probe.requests();
        tokio::spawn(async move {
            while let Ok((request, reply)) = requests.recv().await {
                let taste_core::ui_probe::UiRequest::BufferText { .. } = request else {
                    continue;
                };
                let _ = reply
                    .send(taste_core::ui_probe::UiReply::BufferText(Some(
                        "unsaved in the editor".into(),
                    )))
                    .await;
            }
        });
        let content = read_text_file(
            Some(&probe),
            &taste_core::files::Files::Local,
            root.path(),
            &file,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(content, "unsaved in the editor");
    }

    /// Headless (no window): the write lands through taste-core's save,
    /// creating the file if the agent is making a new one.
    #[tokio::test]
    async fn agent_writes_land_on_disk_and_can_create_files() {
        let root = tempfile::tempdir().unwrap();
        let new = root.path().join("src").join("new.rs");
        write_text_file(
            None,
            &taste_core::files::Files::Local,
            root.path(),
            &new,
            "fn main() {}\n",
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "fn main() {}\n");
    }

    /// The mount that used to stand between the agent and the disk is
    /// gone, so this check is the only thing left. It has to hold for the
    /// same escapes the read path refuses — plus the git object store,
    /// which neither mode ever opens.
    #[tokio::test]
    async fn agent_writes_are_confined_to_the_workspace() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");

        let denied = write_text_file(
            None,
            &taste_core::files::Files::Local,
            root.path(),
            &secret,
            "no",
        )
        .await;
        assert!(denied
            .unwrap_err()
            .contains("outside the writable workspace"));
        assert!(!secret.exists(), "a refused write must not have happened");

        // `..` escape, and the git object store.
        let dotdot = root.path().join("..").join("escaped");
        assert!(write_text_file(
            None,
            &taste_core::files::Files::Local,
            root.path(),
            &dotdot,
            "no"
        )
        .await
        .is_err());
        let git = root.path().join(".git").join("config");
        assert!(write_text_file(
            None,
            &taste_core::files::Files::Local,
            root.path(),
            &git,
            "no"
        )
        .await
        .is_err());
    }

    /// Safe mode binds the agent no more than container mode does: the
    /// whole workspace is writable, and only what is outside it, or its
    /// `.git`, is refused (David, 2026-12-12: "this ends the general
    /// restrictions during safe mode").
    #[tokio::test]
    async fn agent_writes_go_anywhere_in_the_workspace_but_its_git() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("src").join("main.rs");
        write_text_file(
            None,
            &taste_core::files::Files::Local,
            root.path(),
            &source,
            "yes\n",
        )
        .await
        .unwrap();
        assert!(source.exists());

        let git = root.path().join(".git").join("config");
        let denied = write_text_file(
            None,
            &taste_core::files::Files::Local,
            root.path(),
            &git,
            "no",
        )
        .await;
        let message = denied.unwrap_err();
        assert!(message.contains("never .git"), "{message}");
        assert!(message.contains("ide_write_policy"), "{message}");
    }

    /// With an editor attached the write goes THROUGH it — the agent's
    /// edit lands in the buffer the user is looking at. And when the
    /// editor refuses, that is the answer: no going around it to the disk.
    #[tokio::test]
    async fn a_write_goes_through_the_editor_and_its_refusal_is_final() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("a.rs");
        std::fs::write(&file, "original\n").unwrap();
        let seen = std::sync::Arc::new(tracing_mutex::stdsync::Mutex::new(Vec::new()));

        let probe = taste_core::ui_probe::UiProbe::new();
        let requests = probe.requests();
        let recorder = seen.clone();
        tokio::spawn(async move {
            while let Ok((request, reply)) = requests.recv().await {
                let taste_core::ui_probe::UiRequest::BufferWrite { path, content, .. } = request
                else {
                    continue;
                };
                recorder.lock().unwrap().push((path, content.clone()));
                // The editor takes the first write and refuses the second.
                let answer = if content.contains("refuse me") {
                    Err("file has unsaved changes".to_string())
                } else {
                    Ok(())
                };
                let _ = reply
                    .send(taste_core::ui_probe::UiReply::BufferWrite(answer))
                    .await;
            }
        });

        write_text_file(
            Some(&probe),
            &taste_core::files::Files::Local,
            root.path(),
            &file,
            "from the agent\n",
        )
        .await
        .unwrap();
        let refused = write_text_file(
            Some(&probe),
            &taste_core::files::Files::Local,
            root.path(),
            &file,
            "refuse me\n",
        )
        .await;
        assert_eq!(refused.unwrap_err(), "file has unsaved changes");

        // The editor owns the write both times: we never touched the disk
        // ourselves, so what is on it is still what we started with.
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "original\n");
        assert_eq!(seen.lock().unwrap().len(), 2);
    }
}
