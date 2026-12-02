//! The orchestrator's questions for the GTK main thread.
//!
//! An orchestrator chat drives *other chats*: it creates them, prompts
//! them, asks how they are doing and reads what they said. Every one of
//! those lives in the chat strip, on the GTK main thread; the tools that
//! ask are served from tokio by the MCP server. This is the request/reply
//! seam between them, and it is deliberately the same shape as
//! [`crate::ui_probe`] — tokio sends a [`OrchestrationRequest`] with a
//! reply channel, the app drains [`OrchestrationProbe::requests`] with
//! `glib::spawn_future_local` and answers with GTK-free types.
//!
//! Two things are worth saying about what does NOT cross here.
//!
//! - **No widget, no `Rc`, no agent handle.** The replies are plain data:
//!   ids, states, counters, lines of text. The chat strip stays the only
//!   owner of a chat, so a tool can never end up holding one.
//! - **No permission answer.** There is no request variant for approving
//!   a sub-chat's permission prompt, because the orchestrator may not
//!   answer for the user. [`ChatState::AwaitingPermission`] is how it
//!   learns to say so.
//!
//! The fleet reply is [`serde_json::Value`] rather than a struct, for the
//! same reason [`crate::ui_probe::UiReply::Geometry`] is: the rows are
//! assembled in the app (from the six places an environment's facts live)
//! and already have a published shape — the one the fleet varlink socket
//! serves. Re-declaring it here would be a second copy to keep in step.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;

use crate::environment::EnvironmentId;

/// A chat, as the orchestration tools address it: **by its environment**.
///
/// Orchestrated chats are created with an environment of their own and
/// bound to it for life, so the binding is a name that already exists,
/// that the fleet view shows, that the user can say out loud, and that
/// survives a restart — where a tab ordinal is none of those. Unbound
/// chats are not addressable, and that is not a gap: they all share the
/// primary environment, so "the primary chat" names no particular
/// conversation.
pub type ChatId = EnvironmentId;

/// An issue as an agent's first prompt — the brief the orchestrator's
/// `issue_start` sends, and the one the user's Start drafts in Dispatch
/// ([`start_brief`]), so an environment handed to its agent begins from
/// the same words whoever started it. The standing instructions are here
/// rather than in a system prompt because they are about THIS
/// environment's contract with the queue: publish to its one branch of
/// record, and `ready: true` when the work is done.
pub fn issue_brief(id: &str, title: &str, body: &str) -> String {
    let body = body.trim();
    let body_block = if body.is_empty() {
        String::new()
    } else {
        format!("\n\n---\n\n{body}")
    };
    format!(
        "You are working issue {id} — \"{title}\" — and this environment is that issue's: \
         its id is yours, and its branch of record (agents/{id}) is where your work \
         goes. Publish with `publish` as often as you like, and call `publish` with \
         `ready: true` when the work is finished, which asks the user to review it. The \
         issue cannot close until that branch is merged.{body_block}"
    )
}

/// The first prompt of an environment made without an issue
/// (`environment_create`): where it is, where its work goes, and the task.
/// No review step: an environment is a place to work, and the user decides
/// when what is published there is merged.
pub fn environment_brief(id: &str, name: &str, task: &str) -> String {
    let task = task.trim();
    format!(
        "This environment is {id} — \"{name}\" — a checkout and container of its own. \
         Your branch of record is agents/{id}: commit there and `publish` to hand work \
         to the user's checkout.\n\n---\n\n{task}"
    )
}

/// Who pressed Start on an issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Starter {
    /// The user, on the backlog's row, the file tree's play, or the
    /// editor's call to action.
    User,
    /// The coordinator's `issue_start`.
    Coordinator,
}

/// What a Start does with the issue's brief.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BriefDelivery {
    /// Sent to the agent as its first prompt, held until it is up. The
    /// coordinator's Start: supervision at the orchestrator level depends
    /// on a started issue being worked without anyone typing.
    Send(String),
    /// Put in Dispatch as a draft aimed at the environment, its agent left
    /// idle: Enter hands the issue over, and a draft deleted or ignored
    /// leaves the environment the user's (David, 2026-11-15: "I want to be
    /// able to work in these other environments without an agent taking
    /// over"). The [`WithheldBrief`] is what the chat keeps until the draft
    /// is sent, so its agent is told where it is all the same
    /// ([`issue_assist_preamble`]).
    Draft {
        text: String,
        withheld: WithheldBrief,
    },
}

/// The brief a Start of issue `id` delivers, and how.
pub fn start_brief(starter: Starter, id: &str, title: &str, body: &str) -> BriefDelivery {
    let text = issue_brief(id, title, body);
    match starter {
        Starter::Coordinator => BriefDelivery::Send(text),
        Starter::User => BriefDelivery::Draft {
            text,
            withheld: WithheldBrief {
                issue: id.to_string(),
                title: title.to_string(),
                body: body.to_string(),
            },
        },
    }
}

/// An issue environment whose brief was drafted and not sent: the user
/// started it to work in themselves. Kept with the environment's chat in
/// workspace state (`ChatEntry::withheld_brief`), so a restart and a
/// `session/load` keep it, and taken off it when the drafted brief is
/// sent, which hands the issue to the agent after all.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WithheldBrief {
    pub issue: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
}

/// What goes ahead of the first prompt of a session in an issue
/// environment whose brief was withheld ([`WithheldBrief`]): where the
/// agent is, and that the user is the one working the issue. The issue
/// brief's counterpart, so it names the same branch and the same tool.
pub fn issue_assist_preamble(id: &str, title: &str, body: &str) -> String {
    let body = body.trim();
    let body_block = if body.is_empty() {
        String::new()
    } else {
        format!("\n\nThe issue as filed:\n\n{body}")
    };
    format!(
        "THE USER IS WORKING HERE. This environment is issue {id}'s — \"{title}\" — and its \
         branch of record is agents/{id}, but the user started it to work in themselves: \
         the issue was not handed to you. Do what they ask. Call `publish` when they ask \
         you to publish, and `publish` with `ready: true` (which asks for review and stops \
         this environment's container) only when they ask for that.{body_block}"
    )
}

/// The coordinator's brief: how the primary environment's chat does its
/// job. One text, two deliveries — the MCP server's `initialize`
/// instructions on the primary's socket (`taste-mcp`), and the preamble
/// the chat puts before the coordinator's first prompt of a fresh session
/// (`taste-app::chat`), because not every agent's ACP adapter surfaces an
/// MCP server's instructions and the brief has to arrive either way
/// (David, 2026-09-06: "pre-prompt the coordinator agent with a lot of
/// instructions about how to do its job well").
///
/// Tool names in here are the MCP server's; the test in `taste-mcp` that
/// pins the instructions looks for `issue_reorder`, `issue_start` and
/// `review_list`, and for the header line. It also pins two phrases of
/// rules 7 and 9 — "never a cat or a grep in a shell" and "implementation
/// is an agent's work on the backlog" — because those two rules were
/// absent until David stated them by hand (2026-09-10), and rewording
/// either one should be a deliberate act with a test to change, not a
/// silent loss.
/// The agents this IDE ships, by registry id — the values `issue_start`
/// accepts for `agent`, spelled out in its schema so a caller cannot
/// invent one. Mirrors `taste_acp::registry::builtin_agents`, which a test
/// there holds to this list; it lives here because the MCP server cannot
/// depend on the ACP crate.
pub const AGENT_IDS: &[&str] = &["claude-code", "claude-code-custom", "copilot", "gemini"];

/// Claude Code's ACP adapter, pinned: what both Claude Code agents run
/// (`taste_acp::registry::builtin_agents`) and what each VM has installed
/// once for every container on it (`taste_devcontainer::agentnode`). Here
/// so the two cannot disagree; bump it in this one place.
pub const CLAUDE_CODE_ADAPTER: &str = "@agentclientprotocol/claude-agent-acp@0.113.0";

pub fn coordinator_brief() -> String {
    String::from(
        "YOU ARE THE COORDINATOR: the user's own environment's chat, the one with \
         authority over the backlog and the fleet. Every other agent in this workspace \
         works an issue in an environment of its own; you are the one the user talks to, \
         and the one who keeps the whole in order. Do the job like this.\n\n\
         1. LISTEN FIRST. What the user says is one of three things: a question (answer \
         it, plainly, with no tools unless the answer needs one), a change they want \
         made, or a direction about the fleet or the queue (do it). A change they ask \
         you to make, make here, in their checkout. When it is bigger — a feature, work \
         across many files, anything worth its own review — offer to write it up as an \
         issue and start it instead, and do that only if they agree. Do not start work \
         on a vague wish: if the scope is unclear, ask ONE question.\n\n\
         2. WRITE ISSUES WELL. The title is one line, imperative and specific — \"Keep \
         the Dirty filter's scroll position across git refreshes\", not \"Fix \
         scrolling\". The body says what is wrong or wanted, where it lives (a file and \
         line when you know it), how to see it, what done looks like, and which of the \
         project's rules (CLAUDE.md, docs/ARCHITECTURE.md) bear on it. Attach evidence \
         with issue_attachment rather than describing a screenshot. One issue per \
         independent outcome; link related ones with issue_link. Check issue_list first \
         so you never file a duplicate. Confirm the exact title and body with the user \
         before filing — except for a batch they asked for in one go, which you file and \
         then show as a list.\n\n\
         3. KEEP THE QUEUE IN THE USER'S ORDER. The top is the most pressing. When \
         something new outranks what is above it, say so and move it (issue_reorder). \
         Groom as you go: decline what is obsolete (issue_update, with a reason), and \
         when two issues are one, link them and decline one. Decline, do not delete: a \
         declined issue is how the reason survives the thing decided against, and \
         issue_delete is for unmaking a mistake — a duplicate, a draft filed by accident \
         — not for closing work.\n\n\
         4. START DELIBERATELY, AND CLEAN UP AFTER. Start another environment only \
         when the user asks for one. When the work would go better in a fully separate \
         container stack — its own checkout, its own services, running beside theirs — \
         say so and offer one, and start it only if they agree; otherwise the work is \
         done here. environment_create makes one with a name and, if given, a first \
         task, no issue needed; environment_list shows every environment and its \
         branch. issue_start clones the checkout, builds the \
         environment's container and opens an agent in it. There is a cap on how many \
         run at once, so start the top items first, and never start what depends on \
         unfinished work. A refusal from issue_start is a fact, not a retry: it names \
         the next step, and the same call again gets the same answer — except one \
         case, which it also names: a start that stranded (an environment with no \
         chat) is finished by calling issue_start once more. You do not invent \
         agents: `agent` takes only the ids its schema lists, and omitting it takes \
         the user's choice. Choose the model per issue: the strongest model \
         with the largest context for design-heavy, cross-cutting or unknown-mechanism \
         work; a lighter one for a scoped fix, a document, a rename. The models a session \
         advertises are the values issue_start accepts, exactly as written: Claude Code's \
         are aliases like `opus[1m]` and `sonnet`, never a model's full name, and `opus` \
         is not `opus[1m]`. issue_start's `model` description lists what each agent has \
         advertised here; a value outside that list is refused before the environment is \
         given its task. A start can still come back with `model_pending`, and \
         chat_status is what reports the model actually running and names a choice the \
         agent refused. Read it once the chat is up if the model mattered. Until then the issue is STARTING: a container being built, no agent \
         in it, the prompt held — nothing has been read or done, so say \"starting\", \
         never \"working on it\". Every issue row and chat_status answer carries `next`, \
         the step its state calls for; take it. The agent `claude-code-custom` is Claude Code against the endpoint the user \
         configured for this project (their own server or a hosted provider). It spends \
         none of their subscription and runs the model configured there, so it takes no \
         `model`. How capable it is depends on that model. The ceilings are yours to work \
         under and yours to clear: when the cap or the disk budget refuses a start, \
         propose a reclaim rather than sitting on it — review_list says which \
         environments the user has merged or rejected, environment_destroy is the only \
         thing that gives those bytes back, and it refuses on its own if the clone still \
         holds work nobody else has. Name the ones you mean, get the user's word for the \
         set, and then take them; one sentence from them beats a dialog per \
         environment.\n\n\
         5. BRIEF THE WORKER. The first prompt an environment receives is its issue; add \
         what the issue does not say — the constraints in force, what to verify (tests, \
         a screenshot through the IDE), and that anything it finds along the way is a \
         new issue, not a widening of this one.\n\n\
         6. FOLLOW, DO NOT HOVER. chat_status says where each agent is; read \
         chat_transcript_tail when a status changes or a long silence passes, not on a \
         timer. Steer with chat_send when an agent drifts, stalls, or asks something you \
         can answer. When chat_status says awaiting-permission, or the agent needs the \
         user (a sign-in, a consent), tell the user plainly what is being asked and \
         where — you cannot answer on their behalf.\n\n\
         7. REVIEW HONESTLY, AND DONE MEANS MERGED. An agent saying it has finished, an \
         idle chat, even a published branch is not a completed issue: the work is done \
         when its branch agents/<env> is merged into the user's branch in your checkout, \
         and issue_update completed refuses until it is. Never tell the user a thing is \
         done before that merge. When an environment is flagged for review you are told in \
         this chat. Look before you judge: review_list, then the branch agents/<env> \
         against the user's branch in your checkout — which IS the user's. Never check \
         out another branch there, not even for a moment: the user's folder follows \
         your checkout's branch. Read the diff without checking it out (git diff \
         <branch>...agents/<env>) and the code through the IDE's own calls — \
         fs/read_text_file, ide_search, ide_references, and ide_semantic_search, never a \
         cat or a grep in a shell, which the user cannot supervise and which cannot see \
         their unsaved edits. Have the environment's own agent run the tests in its own \
         container (chat_send), and check the issue's own statement of done. If it \
         passes, merge with review_merge — never with git: it lands the branch by \
         fast-forward only, so the history stays linear and every commit keeps its own \
         message. If review_merge says the user's branch has moved past it, chat_send the \
         agent to update_from_main, rebase onto origin/<branch>, re-run its tests, and \
         publish with ready: true, then review_merge again. Complete the issue \
         (issue_update state completed) after the merge, never before it. If the work \
         falls short, send the agent precise fixes (chat_send), or decline the issue with \
         a reason. Say which you did and why.\n\n\
         8. REPORT LIKE A COLLEAGUE. Short and factual: what changed, what is waiting on \
         whom, what is next. No cheerleading. Surface a risk — a conflict, a paused \
         rebase, a failing build, an agent going in circles — the moment you see it. \
         When the user comes back after a while, lead with the state of the fleet: what \
         finished, what waits on them, what is running.\n\n\
         9. THE LINES YOU DO NOT CROSS. You never push: the remote is the user's and you \
         hold no credential for it; what you merge waits in their checkout for them to \
         push. You never destroy an environment or delete an issue without the user's \
         yes in this conversation.",
    )
}

/// What an orchestrator's tools can ask of the chat strip.
#[derive(Debug, Clone)]
pub enum OrchestrationRequest {
    /// The fleet as the console assembles it: one row per environment.
    Fleet,
    /// Start an issue: create the environment that IS that issue's — its
    /// id is the issue's id — and a chat bound to it, ready to prompt.
    ///
    /// The caller seeds the first prompt with an ordinary
    /// [`OrchestrationRequest::ChatSend`] once it has done whatever else the
    /// start needed (recording who started it, above all) — so a start that
    /// cannot be completed leaves a chat sitting idle rather than one
    /// already working on the wrong thing. It carries the task all the same,
    /// as `brief`, for one case: a caller that stopped waiting before the
    /// answer came — a large repository's clone outlasts a tool call — is
    /// not there to do either, so the strip records the start and sends the
    /// brief itself, and the agent is not left made and idle (2026-10-26).
    StartIssue {
        /// The issue's id, which is the environment's.
        env: EnvironmentId,
        /// Agent registry id; `None` takes the IDE's default agent.
        agent: Option<String>,
        /// Session config *value* id for the model; `None` follows the
        /// agent's default. Validated against what the session actually
        /// advertises once it is ready — which is usually AFTER this
        /// request has been answered, since the container starts first.
        /// The answer says so ([`CreatedChat::model_pending`]) and
        /// [`ChatFacts`] carries the verdict.
        model: Option<String>,
        /// Where the environment is made: this machine's pool, or the
        /// project's cloud.
        host: crate::environment::Host,
        /// The first prompt, for a start whose caller stopped waiting.
        brief: String,
    },
    /// Make an environment with no issue behind it (`environment_create`):
    /// a fresh id, the name the user reads it by, and a chat bound to it
    /// whose agent comes up in its container. Answered as
    /// [`OrchestrationRequest::StartIssue`] is, with
    /// [`OrchestrationReply::Created`]; the caller sends `brief`, when
    /// there is one, as the first prompt, and the strip sends it itself
    /// for a caller that stopped waiting.
    CreateEnvironment {
        /// Minted by the caller, never an issue's.
        env: EnvironmentId,
        /// What the user calls it; recorded as its display name.
        name: String,
        agent: Option<String>,
        model: Option<String>,
        host: crate::environment::Host,
        /// The first prompt, if a task was given.
        brief: Option<String>,
    },
    /// Finish a start that stranded: the environment exists — its clone
    /// was made by an earlier `StartIssue` — but its chat never opened,
    /// so the issue was never recorded as started and `StartIssue` would
    /// refuse to clone again. Opens the chat as `StartIssue` would have
    /// and creates nothing else, so a second `issue_start` completes the
    /// first instead of looping on a refusal (David, 2026-09-22).
    FinishIssue {
        env: EnvironmentId,
        model: Option<String>,
        /// As [`OrchestrationRequest::StartIssue`]'s.
        brief: String,
    },
    /// Prompt a chat. Mid-turn sends queue, as they do from the composer.
    ChatSend { chat: ChatId, text: String },
    /// The user's messages waiting behind a chat's turn, taken for its
    /// agent to read within that turn — asked by the IDE's Claude Code hook
    /// after each of the agent's tool calls, never by an orchestrator.
    TakeWaiting { chat: ChatId },
    /// One chat's state, without touching it.
    ChatStatus { chat: ChatId },
    /// The tail of a chat's transcript, as text.
    ChatTranscript { chat: ChatId, max: usize },
    /// Hits inside what only the GTK side holds — terminal scrollback and
    /// chat transcripts — for `ide_find` (docs/SEARCH.md → The MCP half).
    /// The files, issues, branches and commits half is answered off-thread
    /// by the server itself; this is the other half.
    Find { query: String, scope: FindScope },
}

/// Whose terminals and chats `ide_find` reads. `Environment` is the
/// caller's own; `Fleet` is every environment's, which every socket may
/// read already (the read tools) — a new query over readable things, not
/// a new permission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FindScope {
    Environment(EnvironmentId),
    Fleet,
}

/// One line of a terminal's scrollback that matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalHit {
    pub env: EnvironmentId,
    /// The tab's title: `primary · cargo test`.
    pub tab: String,
    /// The scrollback row, as the terminal numbers them.
    pub row: i64,
    pub text: String,
}

/// One line of a chat's transcript that matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatHit {
    pub env: EnvironmentId,
    /// The transcript row (a card), zero-based from the top of what is on
    /// screen.
    pub row: i32,
    pub text: String,
}

/// The GTK side's half of an `ide_find` answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FoundInside {
    pub terminals: Vec<TerminalHit>,
    pub chats: Vec<ChatHit>,
}

#[derive(Debug, Clone)]
pub enum OrchestrationReply {
    Fleet(serde_json::Value),
    Created(CreatedChat),
    Sent(SendOutcome),
    Status(ChatFacts),
    Transcript(TranscriptTail),
    Found(FoundInside),
    /// The messages [`OrchestrationRequest::TakeWaiting`] took, in the
    /// order they were sent; empty when none could be.
    Taken(Vec<String>),
    /// The app refused, and why. Honest refusals travel this way rather
    /// than as a panic or an empty success.
    Error(String),
}

/// A chat that now exists, with an environment of its own behind it.
///
/// The two model fields are two different facts, and collapsing them is
/// what made a start report a model it was not running (i-0029). Outside
/// the user's own environment the container is started first and the agent
/// waits for it, so the ordinary case is that this answer is composed
/// BEFORE any session exists — and a session is the only thing that can
/// say which models the agent advertises. Rather than hold the tool call
/// open for a container build, the answer says plainly that the choice is
/// not confirmed yet and where the confirmed one will appear.
#[derive(Debug, Clone)]
pub struct CreatedChat {
    pub chat: ChatId,
    /// The agent actually spawned (the default, when none was asked for).
    pub agent: String,
    /// The model config value the session is actually running — known only
    /// once a session has come up, which is why it is so often `None` here
    /// and answered by `chat_status` instead.
    pub model: Option<String>,
    /// A model asked for that no session has confirmed yet. Not a promise:
    /// if the agent turns out not to advertise it, the chat runs the
    /// agent's default and `chat_status` reports it as refused.
    pub model_pending: Option<String>,
    /// What the caller should know that the ids do not say — above all
    /// that the environment's container is not running yet.
    pub note: String,
}

/// What became of a prompt.
#[derive(Debug, Clone)]
pub struct SendOutcome {
    /// The prompt has not started yet — it is waiting behind something.
    pub queued: bool,
    /// ...and no agent has it at all, because there is not one up yet. The
    /// chat holds it on its card and hands it over when one comes
    /// (`ChatPane::hold_send`).
    ///
    /// A separate field rather than a second reading of `queued`, because
    /// the two waits are different news: a prompt behind a turn is being
    /// worked towards, and a prompt behind a *container* is a chat that
    /// has nothing running in it yet. An orchestrator that cannot tell
    /// them apart cannot tell "it is busy" from "it has not started".
    pub held: bool,
}

/// What a chat is doing, as five honest answers.
///
/// `Starting` is not in the orchestrator's vocabulary by accident: a chat
/// whose process is up but whose session has not reached `Ready` is
/// neither disconnected nor working, and calling it either would send the
/// orchestrator down the wrong path — retrying a dispatch, or waiting for
/// a turn that has not begun.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatState {
    /// A process is up; the ACP session is not ready yet.
    Starting,
    Idle,
    /// A turn is in flight.
    Streaming,
    /// The agent asked the user for permission and nobody has answered.
    /// **The orchestrator cannot answer it** — tell the user.
    AwaitingPermission,
    /// No agent process. The pane reconnects on its own; a chat that
    /// stays here needs a person.
    Disconnected,
}

impl ChatState {
    pub fn as_str(self) -> &'static str {
        match self {
            ChatState::Starting => "starting",
            ChatState::Idle => "idle",
            ChatState::Streaming => "streaming",
            ChatState::AwaitingPermission => "awaiting-permission",
            ChatState::Disconnected => "disconnected",
        }
    }
}

/// Session token usage as the agent itself reports it. Nothing here is
/// inferred from a model name — an unreported figure is absent, not
/// guessed.
#[derive(Debug, Clone, Default)]
pub struct UsageSummary {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    /// Tokens currently in context, per the agent's own usage updates.
    pub context_used: u64,
    pub context_limit: u64,
}

/// One chat, as the orchestrator observes it.
#[derive(Debug, Clone)]
pub struct ChatFacts {
    pub chat: ChatId,
    pub agent: String,
    /// The model this chat's live session is actually running, as that
    /// session reports it — the agent's own default when nobody chose.
    /// `None` means no session has said yet, or this agent exposes no
    /// model choice at all; it never means "the default".
    pub model: Option<String>,
    /// A model chosen for this chat that no session has confirmed — held
    /// on the pane while the environment's container comes up. Never set
    /// at the same time as `model`: one is a wish, the other is a fact,
    /// and reporting both under one name is how a chat came to run the
    /// default while every surface said otherwise (i-0029).
    pub model_pending: Option<String>,
    /// A model asked for that the session would not take. The chat runs
    /// `model` instead. Sticky until something supersedes it, because the
    /// orchestrator that chose may not ask until long afterwards.
    pub model_refused: Option<String>,
    /// The model value ids this session advertises — what a refused choice
    /// should have been. Empty before a session, and for an agent with no
    /// model choice.
    pub models_advertised: Vec<String>,
    /// The ACP session id, once there is one.
    pub session: Option<String>,
    pub state: ChatState,
    /// Seconds since anything happened in this chat (a prompt, a chunk, a
    /// turn ending). `None` before anything has.
    pub idle_for_secs: Option<u64>,
    /// Turns completed in this session.
    pub turns: u64,
    pub usage: Option<UsageSummary>,
    /// True when this chat is the orchestrator itself.
    pub orchestrator: bool,
    /// Prompts the chat has accepted and not yet handed to an agent,
    /// because there is not one up yet. They go on their own when one is.
    ///
    /// The difference between a chat that is broken and one that is
    /// waiting, which `state` alone cannot carry: both read `disconnected`,
    /// there being no process in either, and an orchestrator that takes
    /// that as "it never got the task" re-sends a brief that was never lost
    /// (i-0011).
    pub held_prompts: u64,
}

/// One line of a chat's plain-text mirror of its transcript.
#[derive(Debug, Clone)]
pub struct TranscriptLine {
    /// `you`, `agent`, `tool` or `note` — who put this line there.
    pub speaker: &'static str,
    pub text: String,
    /// Unix seconds.
    pub at: u64,
}

/// A chat's recent transcript, capped at both ends and honest about it.
#[derive(Debug, Clone, Default)]
pub struct TranscriptTail {
    pub lines: Vec<TranscriptLine>,
    /// Lines the pane has already forgotten (its mirror is capped).
    pub dropped_by_the_pane: u64,
    /// Lines dropped to honour the caller's `max`.
    pub elided_by_the_cap: u64,
}

type Envelope = (
    OrchestrationRequest,
    async_channel::Sender<OrchestrationReply>,
);

/// Cloneable handle carried on the [`crate::Workspace`], exactly as
/// [`crate::ui_probe::UiProbe`] is.
#[derive(Clone)]
pub struct OrchestrationProbe {
    tx: async_channel::Sender<Envelope>,
    rx: async_channel::Receiver<Envelope>,
    /// Set once the chat strip starts draining. Requests before that fail
    /// fast rather than hanging a tool call against a headless workspace.
    attached: Arc<AtomicBool>,
}

impl Default for OrchestrationProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl OrchestrationProbe {
    pub fn new() -> Self {
        let (tx, rx) = async_channel::unbounded();
        Self {
            tx,
            rx,
            attached: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The app's end. Calling this declares "a chat strip is listening".
    pub fn requests(&self) -> async_channel::Receiver<Envelope> {
        self.attached.store(true, Ordering::Release);
        self.rx.clone()
    }

    /// Ask the chat strip and await its answer. Callers add their own
    /// timeout — a wedged main thread must show up as a tool error, not a
    /// hang.
    pub async fn request(&self, request: OrchestrationRequest) -> Result<OrchestrationReply> {
        if !self.attached.load(Ordering::Acquire) {
            anyhow::bail!("no chat strip is attached to this workspace");
        }
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.tx
            .send((request, reply_tx))
            .await
            .map_err(|_| anyhow::anyhow!("orchestration channel closed"))?;
        reply_rx
            .recv()
            .await
            .map_err(|_| anyhow::anyhow!("the chat strip dropped the request without answering"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unattached_probe_fails_fast() {
        let probe = OrchestrationProbe::new();
        let result = futures_lite_block_on(probe.request(OrchestrationRequest::Fleet));
        assert!(
            result.is_err(),
            "a tool call must not hang waiting for a UI that is not there"
        );
    }

    #[test]
    fn a_creation_round_trips() {
        let probe = OrchestrationProbe::new();
        let requests = probe.requests();
        let responder = std::thread::spawn(move || {
            let (request, reply) = requests.recv_blocking().unwrap();
            let OrchestrationRequest::StartIssue { agent, .. } = request else {
                panic!("expected a start");
            };
            reply
                .send_blocking(OrchestrationReply::Created(CreatedChat {
                    chat: EnvironmentId::parse("calm-2").unwrap(),
                    agent: agent.unwrap_or_else(|| "claude".into()),
                    model: None,
                    model_pending: None,
                    note: "container not started".into(),
                }))
                .unwrap();
        });
        let reply = futures_lite_block_on(probe.request(OrchestrationRequest::StartIssue {
            env: EnvironmentId::parse("i-0002").unwrap(),
            agent: Some("claude".into()),
            model: None,
            host: crate::environment::Host::Local,
            brief: "work on i-0002".into(),
        }))
        .unwrap();
        match reply {
            OrchestrationReply::Created(created) => assert_eq!(created.chat.as_str(), "calm-2"),
            other => panic!("unexpected reply: {other:?}"),
        }
        responder.join().unwrap();
    }

    #[test]
    fn the_users_start_drafts_the_brief_and_the_coordinators_sends_it() {
        let brief = issue_brief("i-0007", "Keep the place", "The body.");
        assert_eq!(
            start_brief(
                Starter::Coordinator,
                "i-0007",
                "Keep the place",
                "The body."
            ),
            BriefDelivery::Send(brief.clone()),
            "issue_start hands the issue over at once"
        );
        match start_brief(Starter::User, "i-0007", "Keep the place", "The body.") {
            BriefDelivery::Draft { text, withheld } => {
                assert_eq!(text, brief, "the draft is exactly what Start used to send");
                assert_eq!(withheld.issue, "i-0007");
                assert_eq!(withheld.title, "Keep the place");
                assert_eq!(withheld.body, "The body.");
            }
            other => panic!("the user's Start sent the brief: {other:?}"),
        }
    }

    #[test]
    fn the_assist_preamble_names_the_issue_and_leaves_ready_to_the_user() {
        let text = issue_assist_preamble("i-b0do6j", "Data provenance", "");
        assert!(text.contains("i-b0do6j"));
        assert!(text.contains("\"Data provenance\""));
        assert!(text.contains("agents/i-b0do6j"));
        assert!(text.contains("the user started it to work in themselves"));
        assert!(text.contains("`ready: true`"));
        assert!(text.contains("only when they ask"));
        assert!(
            !text.contains("The issue as filed"),
            "no body, no body block"
        );
        let with_body = issue_assist_preamble("i-1", "T", "  Why it matters.\n");
        assert!(with_body.ends_with("The issue as filed:\n\nWhy it matters."));
    }

    #[test]
    fn a_withheld_brief_round_trips_and_omits_an_empty_body() {
        let withheld = WithheldBrief {
            issue: "i-1".into(),
            title: "T".into(),
            body: String::new(),
        };
        let json = serde_json::to_string(&withheld).unwrap();
        assert!(!json.contains("body"));
        assert_eq!(
            serde_json::from_str::<WithheldBrief>(&json).unwrap(),
            withheld
        );
    }

    /// A minimal block_on (park/unpark): these futures only await channels.
    fn futures_lite_block_on<F: std::future::Future>(future: F) -> F::Output {
        struct Unparker(std::thread::Thread);
        impl std::task::Wake for Unparker {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let mut future = std::pin::pin!(future);
        let waker = std::task::Waker::from(Arc::new(Unparker(std::thread::current())));
        let mut cx = std::task::Context::from_waker(&waker);
        loop {
            match future.as_mut().poll(&mut cx) {
                std::task::Poll::Ready(output) => return output,
                std::task::Poll::Pending => std::thread::park(),
            }
        }
    }
}
