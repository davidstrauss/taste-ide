//! Right pane: the AI chat interface, a view over `taste-acp`.
//!
//! The transcript is a message list, not a log: user prompts as cards,
//! agent responses rendered as markdown, thinking behind an expander,
//! tool calls as live-updating cards with inline diffs, plans as checklists
//! — the Claude Code chat experience, over ACP.
//!
//! The pane holds only channel ends. The agent subprocess and its ACP
//! connection live on the tokio runtime (host-side, sandboxed), which is why
//! nothing here — including a live streaming turn — is disturbed when the
//! devcontainer reloads. Conversations survive IDE restarts through ACP's
//! own `session/load`; the IDE persists nothing but the session id.

mod agents_tab;
mod model;
mod rail;
mod rowbar;
mod rows;
mod shy;
mod subagents;
mod work;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use adw::prelude::*;
use gtk::glib;

use crate::chatdoc::Document;
use crate::composer::{decode_image_later, image_thumbnail};
use taste_acp::session::{card_options, kind_allows, kind_stands, option_of_kind, outcome_for};
use taste_acp::{builtin_agents, AgentAim, AgentClient, SessionEvent};
use taste_core::environment::EnvironmentId;
use taste_core::quota::{describe_age, describe_countdown};
use taste_core::Workspace;
use taste_devcontainer::EnvironmentRegistry;
use taste_serve::permission::{
    call_key, is_ide_edit_title, mcp_tool_name, request_key, standing_tool,
};

use crate::hover::FullTextOnHover;
use agent_client_protocol::v1::schema::{
    AuthMethod, ContentBlock, Diff, EmbeddedResourceResource, PermissionOptionKind,
    RequestPermissionOutcome, RequestPermissionRequest, SessionConfigId, SessionConfigKind,
    SessionConfigOption, SessionConfigSelectOptions, SessionModeId, SessionModeState,
    SessionUpdate, TextContent, ToolCallContent, ToolCallStatus, ToolKind, Usage,
};

/// The permission mode a chat runs in unless the user has chosen another.
///
/// `auto` is Claude Code's own shipped default on Pro, Max and Team, and
/// it is not "approve everything": a second model — the classifier —
/// reviews each action in the user's place, auto-approving read-only work
/// and edits inside the working directory, sending the rest for review,
/// and still prompting for anything a rule or a
/// `requiresUserInteraction` tool insists on. Matching that default is
/// deliberate (David, 2026-09-09: "I want the latest VS Code Claude Code
/// default as the default").
///
/// Applied to every session — fresh or restored — because "what
/// permission mode am I in" is a property of the CHAT, not of whichever
/// agent process happens to be serving it right now.
const DEFAULT_PERMISSION_MODE: &str = "auto";
/// See `ChatPane::default_permission_mode`.
const CUSTOM_DEFAULT_PERMISSION_MODE: &str = "acceptEdits";

/// A pasted essay should not become the transcript. Past either bound the
/// box shows a clipped preview and a line that opens the whole thing in
/// the editor (David, 2026-09-07: "truncate (while allowing opening the
/// full versions in the editor area) huge requests and responses").
const PROMPT_CLIP_LINES: i32 = 6;
const PROMPT_CLIP_CHARS: usize = 400;
/// The same bounds for a response: what a finished answer shows before
/// "… N more lines · open in the editor" (`chatdoc::clip_prose`, which
/// cuts between paragraphs and closes an open code fence).
const PROSE_CLIP_LINES: usize = 24;
const PROSE_CLIP_CHARS: usize = 2000;
/// How many lines of a command's output, or of a tool's result, a step
/// shows once opened; and how many rows of an edit's diff.
const OUTPUT_CLIP_LINES: usize = 10;
const DIFF_CLIP_LINES: usize = 16;

/// The inset every row of a prompt box gets — text, thumbnails, the
/// attachment list. Stated once: the thumbnail strip drifted to a different
/// figure on three sides and no top margin at all, which reads as the
/// picture being nailed to the text above it. 10: it is also what puts the
/// box's text on the column the composer's own text stands on (the
/// near-miss check caught an 8 two pixels off it).
const CARD_INSET: i32 = 10;

/// The column every bar in this pane BELOW the transcript stands in: the
/// working line, the permission card, the revive line, the attachment chips
/// and the composer.
///
/// Stated once because it was stated four times and disagreed: 12 for the
/// working line and the composer, 10 for the revive line, 6 for the
/// permission card. Nothing about that reads as three deliberate steps; it
/// reads as edges that nearly line up, which is the one thing an eye is
/// good at catching (David, on the card: "Really inconsistent internal
/// margins here. It's especially annoying to see it almost matching on the
/// left side").
///
/// The transcript's own rows are NOT in this column and are not meant to
/// be: they are indented per speaker inside a scroller — 6 on their own
/// side, 24 on the other — so a bubble's edge lands a few pixels inside
/// this one. That difference is a bubble being a bubble. What made the card
/// wrong was almost being one.
const PANE_BAR_INSET: i32 = 12;

/// A list's row pads its child by default (measured at 2px in the probe's
/// geometry dump). The transcript's rows have that padding taken away
/// (`listview.transcript > row` in main.rs), because the timeline's rail
/// has to run unbroken from one row into the next and a padded row is a
/// gap in the line. Named, at zero, so the arithmetic below stays honest
/// if the stylesheet ever gives it back.
const LIST_ROW_PADDING: i32 = 0;

/// Where a chat is in the wait for its environment's container.
///
/// Outside the user's own environment the agent belongs IN the container,
/// and it is held back until there is one to belong to (David, 2026-09-08:
/// "outside the personal env, the container should be started before the
/// agent starts"). Before this, the agent spawned at once, outside, and
/// moved in later if the container ever came up — so a sub-agent's first
/// minutes were spent in a topology nobody wanted, and every one of them
/// paid for a relocation and a `session/load`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerWait {
    /// Nothing asked for yet.
    Idle,
    /// The container is on its way and the agent is held back.
    Waiting,
    /// The chat was looked at while its environment is not running, and
    /// nothing has started it: the agent is held back for a container that
    /// a Start — the editor's, the backlog's, or a message sent here — will
    /// bring up, and only that. Selecting an environment started it, and
    /// was not asked to (David, 2026-10-24: "It no longer auto-starts envs
    /// when they're selected? That was/is annoying").
    Parked,
    /// It settled without anywhere to exec — no podman at this rung, or a
    /// build that failed. The agent starts outside, as it always could,
    /// and this chat does not hold it back again; `retopologize` still
    /// moves it in if the container turns up later.
    GaveUp,
}

/// What [`ChatPane::activate`] does about this chat's container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// Spawn the agent now.
    Spawn,
    /// Start the container, and hold the agent back until it is up.
    StartThenHold,
    /// Something is already bringing it up; hold the agent back.
    Hold,
    /// Nothing is going to come up here. Spawn outside, as this rung
    /// always could, and stop asking.
    GiveUp,
}

/// What this chat's environment says about running a container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EnvGate {
    has_exec_target: bool,
    /// The container is up, and whether it can host the agent is not yet
    /// known: the probe that answers is still running. `start` answers it
    /// before announcing `Running`, but the exec target is set a moment
    /// earlier, and an adopted container is asked only after the IDE has
    /// restored it — so there is a gap, and a chat that spawns in it
    /// spawns outside, against the read-only stand-in, and runs its whole
    /// first turn there (a clone's agent reporting "the file system is
    /// read-only" while its container sat writable beside it, David,
    /// 2026-09-16: "We've got a fresh file perms error, this time on the
    /// secondary env").
    hosting_unknown: bool,
    in_transition: bool,
    /// Whether its state is one the IDE may start from.
    can_start: bool,
    /// Stopped or failed: settled, with nothing on its way. Short of
    /// these, Personal's container is coming — at a launch, before the
    /// IDE has said it is preparing, it reads as not started yet.
    settled_down: bool,
}

/// Everything the decision below is allowed to look at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GateFacts {
    primary: bool,
    /// This machine can run the agent outside a container at all
    /// (`taste_acp::sandbox::runs_outside_a_container`): a bare host has no
    /// `npx`, and a launch there is refused.
    outside_possible: bool,
    inside_container: bool,
    gave_up: bool,
    live_agent: bool,
    /// `None` when this chat has no supervisor at all.
    env: Option<EnvGate>,
}

/// Whether the agent waits for a container, pulled out of the pane so the
/// rungs can be pinned by a test.
///
/// The bottom rung is the one to be careful with. Below the container
/// rungs there is no podman, nothing will ever come up, and an agent held
/// back for a container is an agent that never starts — so every "no"
/// answer here has to end in a spawn (CLAUDE.md → "any new spawn site must
/// refuse the no-container case itself").
/// What a settled state means to a chat waiting for its container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waited {
    /// There is somewhere to run: the agent starts in it.
    Up,
    /// Not up, but on its way: keep waiting, and say nothing.
    Coming,
    /// Stopped or failed: nothing is coming, and the agent starts outside.
    NotComing,
}

/// Whether the wait for a container is over. Only `Stopped` and `Failed`
/// end it without one. `ConfigDetected` and `NoConfig` are what placing a
/// checkout publishes on its way to a start — the window starts the
/// primary's container on that very event (`window.rs`, its
/// `reload_baseline`), and a chat that asked for a start started one — so
/// reading them as "did not come up" told the user a container had failed
/// a moment before it came up fine, and spawned an agent outside it to be
/// moved in a minute later (David, 2026-11-18: "it looks like the container
/// came up fine"). A start that fails ends in `Failed`, which ends the wait.
fn waited_for(up: bool, state: &taste_core::event::DevcontainerStateEvent) -> Waited {
    use taste_core::event::DevcontainerStateEvent as S;
    if up {
        Waited::Up
    } else if matches!(state, S::Stopped | S::Failed { .. }) {
        Waited::NotComing
    } else {
        Waited::Coming
    }
}

fn container_gate(facts: GateFacts) -> Gate {
    // The user's own environment is exempt: its chat is the coordinator,
    // and one that cannot speak until a container is up cannot tell the
    // user why it is silent.
    if facts.inside_container || facts.gave_up || facts.live_agent {
        return Gate::Spawn;
    }
    // The user's own environment while the IDE is getting it somewhere to
    // run — the VM coming up, the checkout being placed, the container
    // starting — waits like every other: an agent spawned outside in that
    // minute is a session thrown away when the container arrives
    // (`session/load` against a home that is not there, then a respawn
    // inside; 2026-09-21). Settled without a container, it spawns anyway:
    // its chat is the coordinator, and a silent coordinator cannot say why.
    // Up with its hosting not yet answered, it waits for the answer, as
    // every other environment does: spawning there put the agent outside a
    // container that was up — or, on a machine with no node, refused it
    // with a note saying the container was not up (2026-10-02). The wait
    // is a probe long, and the chat asks for the probe (`ask_hosting`).
    //
    // And where this machine cannot run the agent outside a container at
    // all, it waits for its container whenever one is coming — at a
    // launch that is before the IDE has said so, when the environment
    // reads as not started yet. Spawned there, it was refused, and the
    // refusal sat in the chat while the container came up (David,
    // 2026-10-06: "I shouldn't see this during env startup"). Stopped or
    // failed, nothing is coming, and the refusal's note is what says so.
    if facts.primary {
        return match facts.env {
            Some(env) if env.in_transition && !env.has_exec_target => Gate::Hold,
            Some(env) if env.has_exec_target && env.hosting_unknown => Gate::Hold,
            Some(env) if !facts.outside_possible && !env.has_exec_target && !env.settled_down => {
                Gate::Hold
            }
            _ => Gate::Spawn,
        };
    }
    let Some(env) = facts.env else {
        // No supervisor: nothing to wait for and nothing to start.
        return Gate::GiveUp;
    };
    if env.has_exec_target {
        // The environment republishes `Running` when the hosting probe
        // answers, which is what releases this hold (`on_environment_state`).
        return if env.hosting_unknown {
            Gate::Hold
        } else {
            Gate::Spawn
        };
    }
    if env.in_transition {
        return Gate::Hold;
    }
    if env.can_start {
        return Gate::StartThenHold;
    }
    Gate::GiveUp
}

/// What happens to a prompt the IDE has accepted when there is no live
/// agent to hand it to.
///
/// The gate above holds the *agent* back for its container; this is the
/// other half of the same ordering, and the half that was missing: a
/// prompt arriving during that wait has to wait too, not be refused
/// (i-0011). `issue_start` promises exactly this in its own description —
/// "the first prompt is queued while the container comes up" — and for
/// every start on record it was dropped instead, leaving a claimed issue
/// with no task in it, which is worse than a start that failed outright.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    /// Hand it to the agent now.
    Send,
    /// Hold it on its card and hand it over when an agent comes up.
    Hold,
    /// Nothing is bringing one up and this path may not start anything, so
    /// say so now rather than holding a prompt nothing will ever collect.
    Refuse,
}

/// Everything the delivery decision is allowed to look at. Read *after*
/// `activate`, which is what turns "no agent" into "an agent is spawning"
/// wherever one can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SendFacts {
    live_agent: bool,
    /// The agent is being held back for this environment's container
    /// ([`ContainerWait::Waiting`]).
    awaiting_container: bool,
    /// The container is on its way — building or starting.
    environment_in_transition: bool,
    /// Messages already on the hold queue: a new one waits behind them, so
    /// that what was written first is sent first.
    held_ahead: bool,
}

/// Whether an accepted prompt goes, waits, or is refused.
///
/// **Holding never starts anything.** That line is load-bearing: `chat_send`
/// is deliberately not weighed against the environment cap *because* a send
/// from an orchestrator cannot spend a slot (taste-mcp → `chat_send`), and
/// a hold that started a container would quietly make it a fourth way in.
/// So this holds only when something else is already on its way — the
/// container the agent is waiting for, which `environment_create` started before
/// the chat existed — and refuses otherwise.
fn delivery(facts: SendFacts) -> Delivery {
    if facts.held_ahead {
        return Delivery::Hold;
    }
    if facts.live_agent {
        return Delivery::Send;
    }
    if facts.awaiting_container || facts.environment_in_transition {
        return Delivery::Hold;
    }
    Delivery::Refuse
}

/// Whether a held prompt may be handed over now.
///
/// An environment still on its way keeps its queue: the point of holding
/// these was to reach an agent living beside the files, not the topology
/// the container is about to replace. Once it has settled — up, or never
/// coming — whatever agent this chat can have is the right one, and a
/// message held for an environment that failed is a message lost.
fn flush_wanted(facts: SendFacts) -> bool {
    !facts.awaiting_container && !facts.environment_in_transition && facts.live_agent
}

/// What a chat whose agent is not up yet is waiting on, said in the
/// middle of an empty transcript (or on the working line, over a
/// conversation already drawn) until its session is live or something
/// final stops it. Before this, the only "Connecting…" was the gear's
/// tooltip, and a chat waiting on its container read as a chat with
/// nothing in it (David, 2026-11-15: "This really needs to show that the
/// chat is loading more prominently").
#[derive(Debug, Clone, PartialEq, Eq)]
enum Loading {
    /// The IDE getting the environment somewhere to run, `what` the step
    /// in its supervisor's words ("bringing up the workspace's VM").
    Preparing(String),
    /// A move to another VM, in its state's words.
    Moving(String),
    /// The environment's container is being built.
    Building,
    /// ...or started.
    StartingContainer,
    /// Not up, and not yet saying it is on its way: at a launch, before
    /// the IDE has said what it is doing.
    Container,
    /// Up, and being asked whether it can host the agent.
    Hosting,
    /// Up and able to host it, its channel to the IDE being opened.
    Channel,
    /// Its VM paused by the disk guard, with a host short of room: nothing
    /// in it answers until it goes on, which it does by itself once space
    /// is freed (`EnvironmentRegistry::paused_vm_of`).
    Paused,
    /// The agent's process spawned, its session not yet open.
    Agent { in_container: bool },
    /// A `session/load`, or the record being drawn once it answers.
    Conversation,
    /// The agent stopped before it was ready, and is being started again.
    Again,
    /// Attached to an agent that kept running while no IDE was, and
    /// catching up on what it did meanwhile.
    Reattaching,
}

impl Loading {
    /// The phase in plain words, lower-case: the page capitalizes it, and
    /// the working line puts it after a dash.
    fn words(&self) -> String {
        match self {
            Loading::Preparing(what) => what.clone(),
            Loading::Moving(moving) => moving.clone(),
            Loading::Building => "waiting for the environment's container to build".into(),
            Loading::StartingContainer => "waiting for the environment's container to start".into(),
            Loading::Container => "waiting for the environment's container".into(),
            Loading::Hosting => "asking the container whether it can run the agent".into(),
            Loading::Channel => "opening the container's channel to the IDE".into(),
            Loading::Paused => "waiting for its VM, paused while this host's disk is nearly \
                                full; it goes on by itself once space is freed"
                .into(),
            // Under "Starting Claude Code", what is left to say is the
            // session: the process is up, and `initialize` and
            // `session/new` are what it waits on.
            Loading::Agent { in_container: true } => {
                "opening a session in the environment's container".into()
            }
            Loading::Agent {
                in_container: false,
            } => "opening a session".into(),
            Loading::Conversation => "loading the conversation".into(),
            Loading::Again => "trying again after the agent stopped".into(),
            Loading::Reattaching => "catching up on what it did meanwhile".into(),
        }
    }

    /// Whether the agent itself is being started: the container is up
    /// and the IDE is at work on the agent — asking whether it can be
    /// hosted, spawning it, opening its session, or reattaching. Only then
    /// does anything spin. Before it, the chat waits on its environment,
    /// which is the environment's work rather than the agent's, and the
    /// page says why the agent is not there yet instead (David,
    /// 2026-12-10: "Only spin for starting the agent when that's actually
    /// what's happening. Otherwise, just explain there why it's not yet
    /// available").
    fn starting(&self) -> bool {
        match self {
            Loading::Hosting
            | Loading::Channel
            | Loading::Agent { .. }
            | Loading::Conversation
            | Loading::Again
            | Loading::Reattaching => true,
            Loading::Preparing(_)
            | Loading::Moving(_)
            | Loading::Building
            | Loading::StartingContainer
            | Loading::Container
            | Loading::Paused => false,
        }
    }

    /// What the page's title says: the agent is being started, or — an
    /// agent that kept running — reattached to, or not yet running, its
    /// environment not being up.
    fn title(&self, agent: &str) -> String {
        match self {
            Loading::Reattaching => format!("Reattaching to {agent}"),
            _ if self.starting() => format!("Starting {agent}"),
            _ => format!("{agent} is not running yet"),
        }
    }

    /// For the page's description, which is a sentence.
    fn sentence(&self) -> String {
        let words = self.words();
        let mut chars = words.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().chain(chars).collect(),
            None => words,
        }
    }
}

/// Everything [`loading`] is allowed to look at.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LoadingFacts {
    /// Sign-in stands in the way: the invitation says so, and no wait
    /// ends it.
    needs_auth: bool,
    /// `Ready` has come: a session is open.
    session_live: bool,
    /// A restored session's record is being made into rows.
    drawing_history: bool,
    /// Attached to an agent that kept running, and not yet caught up.
    reattaching: bool,
    /// A process is running.
    client_live: bool,
    /// ...resuming a conversation rather than opening a fresh one.
    resuming: bool,
    /// ...inside its environment's container.
    relocated: bool,
    /// A reconnect is armed and has not fired yet.
    reconnect_due: bool,
    wait: ContainerWait,
    /// A launch was refused and is held for the container.
    refused_launch: bool,
    /// What the container is doing that an agent waiting on it can still
    /// expect something from, or `None` when nothing about it is coming:
    /// stopped, failed, unable to host the agent, no supervisor at all, or
    /// up with nothing left to ask.
    container: Option<Loading>,
    /// A respawn follows this environment settling (`retopologize`
    /// resumes a conversation it has).
    agent_owed: bool,
}

/// Whether the chat is loading, and on what: pulled out of the pane so the
/// cases can be pinned by a test.
///
/// The rule is that a wait shows and a final answer does not. Every
/// `None` below is a state something else already says — the sign-in
/// invitation, a note naming why the launch was refused, a parked chat's
/// "sending will start it" — or a chat with nothing on its way.
fn loading(facts: &LoadingFacts) -> Option<Loading> {
    if facts.needs_auth {
        return None;
    }
    if facts.reattaching && (facts.session_live || facts.client_live) {
        return Some(Loading::Reattaching);
    }
    if facts.session_live {
        // The session is open; its history may still be being drawn,
        // and an empty page between the two is the stutter this avoids.
        return facts.drawing_history.then_some(Loading::Conversation);
    }
    if facts.client_live {
        return Some(if facts.resuming {
            Loading::Conversation
        } else {
            Loading::Agent {
                in_container: facts.relocated,
            }
        });
    }
    if facts.reconnect_due {
        return Some(Loading::Again);
    }
    match facts.wait {
        // Held for the container, which `hold_for_container` asked for
        // or found on its way: always a wait, whatever it says now.
        ContainerWait::Waiting => {
            return Some(facts.container.clone().unwrap_or(Loading::Container));
        }
        // Looked at, never started: nothing is coming until a send.
        ContainerWait::Parked => return None,
        ContainerWait::Idle | ContainerWait::GaveUp => {}
    }
    if facts.refused_launch || facts.agent_owed {
        return facts.container.clone();
    }
    None
}

/// Whether a dropped connection is worth another spawn.
///
/// A session id is the ordinary reason: the conversation outlives the
/// process, and `session/load` carries it back. The second reason is what
/// a dropped first prompt taught us — a chat whose agent died before its
/// first `Ready` has no session id at all, and giving up there strands
/// whatever the IDE already accepted on its behalf: a held prompt, or an
/// orchestrator owed the answer to `environment_create`. Silence is the right
/// answer to a disconnect nobody is waiting on, and only to that.
fn reconnect_wanted(has_session: bool, something_owed: bool) -> bool {
    has_session || something_owed
}

/// Why a typed send was not taken, when this chat has no agent and nothing
/// is bringing one up: the container's refusal to host it first, since
/// that is the cause a launch outside the container only follows from,
/// then the launch's own refusal. A send tries the launch again
/// (`activate`), so a cause that has cleared is not reported.
fn unsent_why(agent: &str, hosting_refusal: Option<&str>, launch_refused: Option<&str>) -> String {
    match (hosting_refusal, launch_refused) {
        (Some(hosting), Some(launch)) => format!(
            "{agent} could not start: its container cannot host it ({hosting}), and {launch}"
        ),
        (None, Some(launch)) => format!("{agent} could not start: {launch}"),
        (Some(hosting), None) => {
            format!("{agent} is not running, and its container cannot host it: {hosting}")
        }
        (None, None) => format!("{agent} is not running, and nothing is starting it"),
    }
}

/// What a held prompt's badge says, which is the whole of what a reader
/// gets about why their message has not gone yet. It names the thing being
/// waited for: "queued" alone is what a mid-turn send says, and none of
/// these waits is that one.
fn holding_label(environment: &str, for_the_environment: bool) -> String {
    if for_the_environment {
        format!("queued — sends when {environment} is up")
    } else {
        "queued — sends when this chat's agent is back".to_string()
    }
}

/// A transcript row's two side margins: its OWN side, and the indent that
/// says whose turn it is.
///
/// The own side is the pane's column less the row's padding, so a bubble's
/// left edge lands on exactly the x the composer, the working line and the
/// permission card stand on. It used to be a flat 6, which put every row
/// two pixels inside that column — the near-miss the card was accused of,
/// and the transcript had it too.
const ROW_OWN_SIDE: i32 = PANE_BAR_INSET - LIST_ROW_PADDING;
/// The timeline's rail: the column the dots stand in, the gap from it to a
/// step's text, and the height of the slot the dot is centred in — one
/// line of body text, so the dot sits beside the step's first line. A
/// step's text therefore starts at `ROW_OWN_SIDE + RAIL_WIDTH + RAIL_GAP`,
/// and every step's does, which is the column the eye reads down.
const RAIL_WIDTH: i32 = 16;
const RAIL_GAP: i32 = 8;
const RAIL_LINE: i32 = 22;
/// The spinner that stands in for a running call's dot.
const RAIL_SPINNER: i32 = 12;

/// How long an agent that has offered replies writes nothing before its
/// question is taken as asked: longer than it takes to go on from the call
/// to the line that asks it.
const SAID_ITS_PIECE: std::time::Duration = std::time::Duration::from_secs(2);
/// The air between the spinner's ring and the rail's line where the line
/// breaks for it, above and below.
const RAIL_HOLE_PAD: i32 = 2;

/// The air between a prompt's box and the first step under it. Inside the
/// step, not under the box, so the rail's line can run through it: the line
/// starts at the box and reaches the first dot.
const PROMPT_GAP: i32 = 14;
/// The air between one step and the next — inside the step too, so the
/// rail's line runs through it (David, 2026-09-08: "chat should be a lot
/// airier. Use similar padding/margins/font sizes as Claude Code chat").
const STEP_GAP: i32 = 8;
/// The air above a prompt's box, after the turn before it.
const PROMPT_TOP: i32 = 18;
/// The air between a prompt's blocks — a quote and the words around it —
/// the same an answer keeps between its own (`answer_widget`).
const PROMPT_BLOCK_GAP: i32 = 6;
/// The air between a quote's bar and its words, or the next bar.
const QUOTE_BAR_GAP: i32 = 8;
/// The air under the last row, at rest — the same the rows keep at their
/// sides, so the transcript has a margin all round rather than three.
/// Without it the last card sat flush on the pane's bottom edge and the
/// Dispatch header under it, which reads as a card that has been cut
/// (David, 2026-09-08: "this 'request interrupted' box (and similar ones)
/// should not abut the line below when the chat is scrolled all the way to
/// the bottom"). Scrollable room, not padding: it is `margin-bottom` on
/// the list, so the tail can still come to rest against it.
const TRANSCRIPT_FOOT: i32 = PANE_BAR_INSET;

/// The permission card's glyph, and the gap beside it. Together they ARE
/// the card's text column: the title and the context line sit after them
/// because the header is a box with that spacing, and the detail below
/// states the sum as its own indent, so the card has exactly two
/// x-positions — the gutter and one text column — by arithmetic rather
/// than by two numbers that happen to agree today.
const PERMISSION_ICON: i32 = 20;
const PERMISSION_ICON_GAP: i32 = 12;
/// How tall the question card's fields grow before they scroll inside it.
const QUESTION_CARD_MAX_HEIGHT: i32 = 360;
/// How far an option's words sit below the top of its indicator, so the
/// title's first line is centred on it (`TASTE_PROBE_CHAT=ask`'s dump).
const QUESTION_TITLE_DROP: i32 = 4;

/// The keyboard contract, where a tooltip can carry it: a label under the
/// composer would be chrome the user reads once and then looks past forever.
const SEND_TOOLTIP: &str = "Send";
/// The same contract while a turn is running. Saying "queued" up front
/// matters: the alternative reading of a live Send button mid-turn is that
/// it interrupts the answer being written. An agent that steers takes the
/// message into the turn at its next step instead
/// (`taste_acp::AgentClient::steers`), and says so in the same place.
const SEND_TOOLTIP_QUEUED: &str = "Queue — sends when the current turn ends";
const SEND_TOOLTIP_STEER: &str =
    "Send — the agent takes it at its next step, without ending its turn";

/// What the working line says when the turn is between tool calls — the
/// model is writing and there is genuinely nothing more specific to report.
const BUSY_IDLE: &str = "Working…";

/// How long a reattached chat waits with no update before it calls the
/// journal's catch-up over ([`ChatPane::watch_catch_up`]), and the most it
/// waits in all.
const CATCH_UP_QUIET: std::time::Duration = std::time::Duration::from_millis(400);
const CATCH_UP_BOUND: std::time::Duration = std::time::Duration::from_secs(4);

/// When this window's first chat pane was made, Unix milliseconds: a turn
/// whose prompt reached the agent's host before it ran while no IDE was
/// attached.
fn launched_ms() -> u64 {
    static LAUNCHED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *LAUNCHED.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64)
    })
}

/// The working line for a turn this window did not start: "Working since
/// 14:02, while the IDE was away", or without the last part when the turn
/// began after this window came, or before the IDE went away — under the
/// last window, whose relaunch it ran on through. It says the IDE went
/// away, never that it was restarting.
fn away_working(since_ms: u64, while_away: bool) -> String {
    let at = glib::DateTime::from_unix_local((since_ms / 1000) as i64)
        .ok()
        .and_then(|moment| moment.format("%H:%M").ok())
        .map(|text| text.to_string())
        .unwrap_or_default();
    match (at.is_empty(), while_away) {
        (true, true) => "Working, since while the IDE was away".to_string(),
        (true, false) => BUSY_IDLE.to_string(),
        (false, true) => format!("Working since {at}, while the IDE was away"),
        (false, false) => format!("Working since {at}"),
    }
}

/// Whether a record holds a conversation: a message either side sent, a
/// thought, or a tool call — anything but the IDE's notes and the session's
/// bookkeeping (its commands, its options, its usage).
fn holds_conversation(records: &[serde_json::Value]) -> bool {
    records.iter().any(|record| {
        matches!(
            record
                .get("sessionUpdate")
                .and_then(serde_json::Value::as_str),
            Some(
                "user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk" | "tool_call"
            )
        )
    })
}

/// The key of a note the IDE put in a conversation, as its record holds it
/// (`ChatPane::record`): beside the agent's updates and the user's
/// messages, the third thing a transcript is drawn from.
const NOTE_RECORD: &str = "tasteNote";

/// How the briefing the IDE puts ahead of a prompt ends (`with_briefing`):
/// what tells it apart from the user's words when a replay brings the
/// prompt back.
const BRIEFING_TAIL: &str = "The user's message follows.";

/// Lines kept in the text mirror `chat_transcript_tail` reads (see
/// [`ChatPane::record_line`]). Matched to the widget cap on purpose: the
/// mirror is a shadow of what the tab shows, and one outliving the other
/// would be a second, disagreeing transcript.
const MAX_TRANSCRIPT_MIRROR_LINES: usize = 200;
/// ...and how much of one line survives into it. An orchestrator reading a
/// sub-agent's tail wants the shape of the conversation, not a pasted file;
/// the tab still holds the whole thing for the user.
const TRANSCRIPT_LINE_CHARS: usize = 400;

type PendingPermission = (RequestPermissionRequest, taste_acp::PermissionReply);

/// Questions waiting their turn behind a card already up.
type QueuedQuestions = (
    agent_client_protocol::v1::schema::CreateElicitationRequest,
    taste_acp::ElicitationReply,
);

/// The question card's open form: what was asked (`crate::elicit`), where
/// the answer goes, and how to read the card's fields back.
struct PendingQuestions {
    form: crate::elicit::Form,
    reply: taste_acp::ElicitationReply,
    read: Rc<dyn Fn() -> std::collections::BTreeMap<String, crate::elicit::Answer>>,
    /// Asked again from a kept question's card: its number. Its answer
    /// goes to the agent as a new prompt, since nothing waits on `reply`.
    kept: Option<u64>,
}

/// The chat column's hooks into one chat: "my restorable state changed"
/// (persist it) and "a turn is / is not in flight" (the environment's busy
/// indicator, which is where a chat the user is not looking at reports).
pub type PersistHook = Rc<dyn Fn()>;
pub type BusyHook = Rc<dyn Fn(bool)>;

/// Who opens a document in the editor's strip — the whole of a clipped
/// prompt, response, command or edit (chatdoc.rs) — under a key that finds
/// the tab again on a second click.
pub type OpenDocumentHook = Rc<dyn Fn(&str, Document)>;

/// To the end of the transcript: the list asked to bring its last item
/// into view when the end is far, the value set to the very bottom once
/// it is near. Set straight across hundreds of items the list has not
/// measured, the value moved and the list did not — it stayed bound to the
/// first ones, and showed nothing (2026-10-19, a 404-stretch history
/// restored blank). What the list measures on its way there changes its
/// extent, and that pins the rest of the way ([`repin_next_frame`]).
fn pin_to_end(list: &gtk::ListView, adjustment: &gtk::Adjustment) {
    let bottom = adjustment.upper() - adjustment.page_size();
    let count = list.model().map_or(0, |model| model.n_items());
    if count > 0 && bottom - adjustment.value() > adjustment.page_size() * 2.0 {
        list.scroll_to(count - 1, gtk::ListScrollFlags::NONE, None);
        return;
    }
    adjustment.set_value(bottom);
}

/// Pin to the end on the next frame, while following it: once, however
/// many times this is asked before then. On the frame clock, never an
/// idle — an idle waits for a moment a frame clock running back to back
/// does not give it — and never mid-allocation, which is where the
/// extent changes that ask for it come from.
fn repin_next_frame(
    scroller: &gtk::ScrolledWindow,
    list: &gtk::ListView,
    stick: &Rc<Cell<bool>>,
    pending: &Rc<Cell<bool>>,
) {
    if pending.replace(true) {
        return;
    }
    let (list, stick, pending) = (list.clone(), stick.clone(), pending.clone());
    scroller.add_tick_callback(move |scroller, _| {
        pending.set(false);
        // Re-checked: the reader may have scrolled away meanwhile, and
        // their scroll wins.
        if stick.get() {
            pin_to_end(&list, &scroller.vadjustment());
        }
        glib::ControlFlow::Break
    });
}

/// The most frames a jump to an item waits for it to come to rest
/// (`ChatPane::scroll_to_item`): two seconds' worth, past which nothing
/// the list is doing will settle it.
const SCROLL_SETTLE_FRAMES: u32 = 120;

/// One item of the transcript's list: a row of the conversation's model,
/// drawn when the list brings it on screen (`rows.rs`), or a widget the
/// pane keeps whole — a prompt's card while the agent has yet to take it,
/// the marker a reseated prompt leaves behind, the room under the last
/// row.
#[derive(Clone)]
enum Item {
    Row(model::RowId),
    Widget(gtk::Widget),
}

/// Whether `a` and `b` are the same item of the transcript.
fn same_item(a: &Item, b: &Item) -> bool {
    match (a, b) {
        (Item::Row(a), Item::Row(b)) => a == b,
        (Item::Widget(a), Item::Widget(b)) => a == b,
        _ => false,
    }
}

/// The prefix of the key a row's document opens under (`row_doc`).
const ROW_DOC: &str = "row-";

/// What the pin says of a prompt: its words on one paragraph — the
/// label's three-line limit is Pango's, per paragraph, and a pasted log
/// would pin ten lines of itself — or, with none, what was attached.
fn pin_text(text: &str, attachments: &[(String, ContentBlock)]) -> String {
    if text.is_empty() {
        attachments
            .iter()
            .map(|(label, _)| label.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        single_line(text, 600)
    }
}

/// What a suggested reply sends, from the card as it was answered: the one
/// chosen, or what the user wrote instead; with replies that combine, every
/// one ticked and the user's own last, as one list. Empty for nothing
/// chosen, which sends nothing.
fn reply_text(asked: &model::Asked) -> String {
    let mut chosen: Vec<&str> = asked
        .options
        .iter()
        .filter(|option| option.chosen)
        .map(|option| option.label.as_str())
        .collect();
    chosen.extend(asked.own.as_deref());
    match chosen.as_slice() {
        [] => String::new(),
        [one] => one.to_string(),
        many => many
            .iter()
            .map(|reply| format!("- {reply}"))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// The agent's form as the log keeps it, answered with `answers` — or,
/// with none, skipped: each field a question, its choices the options with
/// the ones picked chosen, and what was written in its "Other" box, or a
/// field that is not a choice, as the user's own (`model::Answered`).
fn form_answered(
    form: &crate::elicit::Form,
    answers: Option<&std::collections::BTreeMap<String, crate::elicit::Answer>>,
) -> model::Answered {
    use crate::elicit::{Answer, Kind};
    let alone = form.fields.len() == 1;
    let own = |typed: &str| Some(typed.trim().to_string()).filter(|typed| !typed.is_empty());
    let questions = form
        .fields
        .iter()
        .map(|field| {
            let answer = answers.and_then(|answers| answers.get(&field.key));
            let (choices, several) = match &field.kind {
                Kind::One { choices, .. } => (choices.as_slice(), false),
                Kind::Many { choices, .. } => (choices.as_slice(), true),
                _ => (&[][..], false),
            };
            let picked: Vec<&str> = match answer {
                Some(Answer::One(Some(value), _)) => vec![value.as_str()],
                Some(Answer::Many(values, _)) => values.iter().map(String::as_str).collect(),
                _ => Vec::new(),
            };
            let written = match (&field.kind, answer) {
                (Kind::One { other: Some(_), .. }, Some(Answer::One(_, typed)))
                | (Kind::Many { other: Some(_), .. }, Some(Answer::Many(_, typed))) => own(typed),
                (_, Some(Answer::Text(text) | Answer::Number(text))) => own(text),
                (_, Some(Answer::Toggle(on))) => Some(if *on { "Yes" } else { "No" }.to_string()),
                _ => None,
            };
            model::Asked {
                title: field.title.clone(),
                // A form of one asks its question in its message.
                question: field
                    .description
                    .clone()
                    .or_else(|| alone.then(|| form.message.clone()))
                    .filter(|words| !words.trim().is_empty()),
                options: choices
                    .iter()
                    .map(|choice| model::Offered {
                        label: choice.title.clone(),
                        description: choice.description.clone(),
                        chosen: picked.contains(&choice.value.as_str()),
                    })
                    .collect(),
                several,
                own: written,
            }
        })
        .collect();
    model::Answered {
        questions,
        skipped: answers.is_none(),
    }
}

/// What a more line says: how many lines the transcript does not show,
/// or, with none hidden, only that the editor shows it whole.
fn more_label(hidden: usize) -> String {
    if hidden == 0 {
        // Nothing clipped: the whole of it, in another form.
        "open in the editor".to_string()
    } else {
        format!(
            "… {hidden} more line{} · open in the editor",
            if hidden == 1 { "" } else { "s" }
        )
    }
}

/// The dim line that opens a step's document, before it is told what to
/// open.
fn open_line_button(label: &str, tooltip: &str) -> gtk::Button {
    gtk::Button::builder()
        .label(label)
        .tooltip_text(tooltip)
        .css_classes(["flat", "open-more"])
        .halign(gtk::Align::Start)
        .build()
}

/// A history's rows made from its record off the main thread, to be put on
/// screen by [`ChatPane::apply_history`].
struct MadeHistory {
    history: model::Model,
    replies: (Vec<taste_core::Reply>, bool),
    /// The record's last usage and command updates, said again over it.
    state: Vec<serde_json::Value>,
    count: usize,
    made_in: std::time::Duration,
}

impl MadeHistory {
    /// `records` made into rows numbered from `first`.
    fn of(first: model::RowId, records: Vec<serde_json::Value>) -> Self {
        let started = std::time::Instant::now();
        let state: Vec<serde_json::Value> = ["usage_update", "available_commands_update"]
            .iter()
            .filter_map(|kind| {
                records
                    .iter()
                    .rev()
                    .find(|r| {
                        r.get("sessionUpdate").and_then(serde_json::Value::as_str) == Some(kind)
                    })
                    .cloned()
            })
            .collect();
        let count = records.len();
        // A record written by an older protocol is skipped rather than
        // fatal: a stash is a convenience, and half a conversation beats an
        // error where one used to be.
        let records: Vec<model::Record> = records
            .into_iter()
            .filter_map(|value| model::Record::parse(value, NOTE_RECORD))
            .map(|record| match record {
                // A stash written before `without_nul` may hold one.
                model::Record::Update(update) => model::Record::update(nul_free(*update)),
                note => note,
            })
            .collect();
        let replies = replayed_replies(&records);
        let history = model::Model::of_record(first, records);
        MadeHistory {
            history,
            replies,
            state,
            count,
            made_in: started.elapsed(),
        }
    }
}

/// A resumed session's history made ahead of its agent
/// ([`ChatPane::make_history_ahead`]).
struct HistoryAhead {
    session: String,
    first: model::RowId,
    made: std::pin::Pin<Box<dyn std::future::Future<Output = Option<MadeHistory>>>>,
}

/// The replies a restored conversation's last question offered, read back
/// from its `suggest_replies` call's input: they reach a live chat as the
/// IDE's own event, which nothing replays, so a question left unanswered
/// when the IDE closed came back with no buttons under it (David,
/// 2026-10-08: "If I haven't chosen a reply yet, I should still see the
/// options on restoring the IDE after closing it"). None when a message
/// after it answered them, or the server refused them.
fn replayed_replies(records: &[model::Record]) -> (Vec<taste_core::Reply>, bool) {
    let mut replies = Vec::new();
    let mut several = false;
    let mut call: Option<String> = None;
    let mut recover = |replies: &mut Vec<taste_core::Reply>,
                       input: Option<&serde_json::Value>,
                       status: Option<ToolCallStatus>| {
        if status == Some(ToolCallStatus::Failed) {
            replies.clear();
            return;
        }
        let offered = input.map(taste_core::Reply::offered).unwrap_or_default();
        if !offered.is_empty() {
            *replies = offered;
            several = input.is_some_and(|input| input["several"].as_bool() == Some(true));
        }
    };
    for record in records {
        let model::Record::Update(update) = record else {
            continue;
        };
        match update.as_ref() {
            SessionUpdate::UserMessageChunk(_) => {
                replies.clear();
                call = None;
            }
            SessionUpdate::ToolCall(tool)
                if mcp_tool_name(call_key(tool.name.as_deref(), &tool.title)).as_deref()
                    == Some("suggest_replies") =>
            {
                call = Some(tool.tool_call_id.to_string());
                recover(&mut replies, tool.raw_input.as_ref(), Some(tool.status));
            }
            SessionUpdate::ToolCallUpdate(tool)
                if call.as_deref() == Some(tool.tool_call_id.to_string().as_str()) =>
            {
                recover(
                    &mut replies,
                    tool.fields.raw_input.as_ref(),
                    tool.fields.status,
                );
            }
            _ => {}
        }
    }
    (replies, several)
}

/// A row's kind, by name: what the scroll bench says a build was of.
fn row_kind_name(kind: &model::Kind) -> &'static str {
    match kind {
        model::Kind::User(_) => "prompt",
        model::Kind::Answer(answer) if answer.done => "answer",
        model::Kind::Answer(_) => "answer (streaming)",
        model::Kind::Thought(_) => "thought",
        model::Kind::Step(step) if step.expanded => "step (open)",
        model::Kind::Step(_) => "step",
        model::Kind::Task(_) => "task",
        model::Kind::Plan(_) => "plan",
        model::Kind::Note(_) => "note",
        model::Kind::Answered(_) => "answered",
        model::Kind::Kept(_) => "kept",
        model::Kind::Away(_) => "away",
        model::Kind::Marker { .. } => "marker",
    }
}

/// A fresh id for a prompt the IDE sends (`model::PromptId`).
fn new_prompt_id() -> model::PromptId {
    thread_local! {
        static NEXT: Cell<u64> = const { Cell::new(0) };
    }
    let n = NEXT.with(|next| {
        let n = next.get() + 1;
        next.set(n);
        n
    });
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or_default();
    format!("{}{at:x}-{n}", model::PROMPT_PREFIX)
}

/// A prompt's blocks as the user's message, as its records: chunks of one
/// message, its `messageId` the prompt's id.
fn prompt_records(prompt: &str, blocks: &[ContentBlock]) -> Vec<serde_json::Value> {
    blocks
        .iter()
        .map(|block| {
            serde_json::to_value(SessionUpdate::UserMessageChunk(
                agent_client_protocol::v1::schema::ContentChunk::new(block.clone())
                    .message_id(agent_client_protocol::v1::schema::MessageId::new(prompt)),
            ))
            .unwrap_or_default()
        })
        .collect()
}

/// Whether `update` draws rows, rather than setting the chat's state.
fn draws_rows(update: &SessionUpdate) -> bool {
    matches!(
        update,
        SessionUpdate::UserMessageChunk(_)
            | SessionUpdate::AgentMessageChunk(_)
            | SessionUpdate::AgentThoughtChunk(_)
            | SessionUpdate::ToolCall(_)
            | SessionUpdate::ToolCallUpdate(_)
            | SessionUpdate::Plan(_)
    )
}

/// The orchestrator's glyph, beside the chat's own name in its header.
///
/// It rode on the tab's indicator slot until there were tabs no longer.
/// Still an icon rather than a badge or a colour: it is a role marker, and
/// a quiet one — what this chat MAY do, never what it is doing.
const ORCHESTRATOR_ICON: &str = "system-users-symbolic";

/// How the utilization tint leaves the pane: an icon name and the sentence
/// that goes with it, for whoever is drawing this conversation's glyph.
type UsageSeverityHook = Rc<dyn Fn(&str, &str)>;

pub struct ChatPane {
    pub widget: gtk::Box,
    workspace: Workspace,
    /// The transcript: one item per row of the conversation's model
    /// ([`Item`]), and the foot, last.
    list: gtk::ListView,
    store: gtk::gio::ListStore,
    /// The conversation as rows (`chat/model.rs`): every row of it, drawn
    /// or not.
    model: RefCell<model::Model>,
    /// The rows the list has bound, by id: the item's box, and what it
    /// shows ([`rows::RowView`]), for a change to the row to patch or
    /// rebuild in place.
    bound: RefCell<HashMap<model::RowId, (glib::WeakRef<gtk::Box>, rows::RowView)>>,
    /// The room under the last row (`sync_bottom_room`): the foot, the
    /// list's last item, is that tall.
    foot_room: Cell<i32>,
    foot: gtk::Box,
    /// The empty chat's page, or the transcript.
    transcript_stack: gtk::Stack,
    transcript_scroller: gtk::ScrolledWindow,
    /// The transcript's scrollbar, counted in rows (`chat/rowbar.rs`).
    row_bar: Rc<rowbar::RowBar>,
    /// Pinned copy of the last user prompt: overlays the transcript's top
    /// edge whenever the real card is scrolled out of view above it, so
    /// the question stays readable while the answer scrolls.
    /// The band the pinned prompt floats in — the card, its plate and the
    /// gradient hem under it. Shown and hidden as one thing; the card
    /// inside it is what takes the click.
    pinned_float: gtk::Box,
    pinned_prompt_label: gtk::Label,
    /// The newest prompt's item: the pin mirrors it.
    last_prompt: RefCell<Option<Item>>,
    entry: sourceview5::View,
    agent_picker: adw::ComboRow,
    /// The client-side permission policy: on = auto-approve.
    approval_picker: adw::SwitchRow,
    /// Whether the IDE may respawn this chat when a wake-up it was given
    /// goes unanswered in silence (`crate::coordinator`). Only shown on the
    /// primary's chat, because only that one is ever woken; off by default.
    restart_picker: adw::SwitchRow,
    /// Agent-provided controls (permission mode, model, …), per session:
    /// switches for booleans, expanded radio lists for exclusive choices —
    /// every option a single click away.
    controls: gtk::Box,
    /// Sign-in methods, revealed when the agent asks for authentication.
    auth_box: gtk::Box,
    permission_bar: gtk::Revealer,
    /// The agent's suggested replies (`suggest_replies`), as buttons under
    /// the conversation: shown once the agent has said its piece, gone as
    /// soon as any message is sent. A click sends that reply as the user's
    /// message.
    replies_bar: gtk::Revealer,
    replies_box: gtk::Box,
    /// Offered during the turn, shown when the agent stops writing or the
    /// turn ends: a question is answered once it has been asked, not while
    /// the agent is still writing it.
    pending_replies: RefCell<Vec<taste_core::Reply>>,
    /// Runs out when the agent has written nothing for [`SAID_ITS_PIECE`]
    /// since it offered them ([`Self::show_replies_once_said`]).
    replies_wait: RefCell<Option<glib::SourceId>>,
    /// A rebuild's outcome kept for the user's answer to the question the
    /// agent's turn ended on, and put ahead of it ([`Self::with_briefing`])
    /// rather than sent as a prompt of its own, which started a turn that
    /// buried the question ([`Self::on_reload_report`]).
    held_rebuild_report: RefCell<Option<String>>,
    /// The pending replies combine — checkboxes, every one ticked sent
    /// together — rather than exclude one another.
    replies_several: Cell<bool>,
    /// The card's answer buttons, rebuilt per request from the options the
    /// agent offered — every one of them, which is the whole of i-0025.
    permission_answers: adw::WrapBox,
    /// ...and what a standing one among them would bind.
    permission_scope: gtk::Label,
    /// The project's standing answers, listed in the settings shade so the
    /// user can see what they have settled and take it back — the group
    /// (heading and all, hidden while there are none) and the rows.
    standing_group: gtk::Box,
    standing_list: gtk::ListBox,
    /// The permission card's glyph, title and context line.
    permission_icon: gtk::Image,
    permission_label: gtk::Label,
    permission_subtitle: gtk::Label,
    status_label: gtk::Label,
    status_spinner: crate::spinner::Spinner,
    busy_row: gtk::Box,
    /// What the turn is doing, when the agent has said: the tool call in
    /// flight, or `BUSY_IDLE` between them.
    busy_label: gtk::Label,
    /// The working line's spinner, which turns while something is under
    /// way — a turn, or the agent starting — and stands still over a wait
    /// for the environment, which is not this chat's work
    /// ([`Loading::starting`]).
    busy_spinner: crate::spinner::Spinner,
    /// The options shade: full-height session controls over the chat.
    options_panel: gtk::ScrolledWindow,
    options_toggle: gtk::ToggleButton,
    /// The IDE opened the options shade itself, for the sign-in
    /// invitation. Only THAT opening is closed again when a session comes
    /// up: a shade the user opened is theirs, and a reconnecting agent
    /// must not keep yanking them off the settings they came to change
    /// (David, 2026-09-06).
    options_for_auth: Cell<bool>,
    chat_tab: gtk::ToggleButton,
    /// The four-toggle strip, and the overlay the three shades hang in.
    ///
    /// Both exist for the same reason: at the consolidated rung this pane
    /// stops being a pane, its four views become four tabs in the
    /// window's one strip, and a toggle strip inside a tab would be the
    /// nested tab set the rung exists to abolish. So the strip hides and
    /// the shades are lifted out of the overlay into their own tabs — the
    /// same widgets, with the same session state in them.
    tab_box: gtk::Box,
    options_overlay: gtk::Overlay,
    grafted: Cell<bool>,
    /// How the pane tells whoever is drawing the utilization tab what the
    /// tint should be, once the tinted toggle is not on screen.
    on_usage_severity: RefCell<Option<UsageSeverityHook>>,
    /// Who to tell when the agent link's badge moves (`sync_link_badge`):
    /// the grafted Settings tab at the narrow rung, as the utilization
    /// glyph tells its own.
    on_link_state: RefCell<Option<UsageSeverityHook>>,
    /// The Subagents tab (`agents_tab`): its toggle, its face, and who
    /// wears its badge and brings the transcript, or the tab itself, on
    /// screen once the toggle is not.
    agents_tab: gtk::ToggleButton,
    agents: agents_tab::AgentsTab,
    on_agents_badge: RefCell<Option<UsageSeverityHook>>,
    on_show_transcript: RefCell<Option<Rc<dyn Fn()>>>,
    on_show_agents: RefCell<Option<Rc<dyn Fn()>>>,
    /// Names the conversation: the agent, and the environment it works in.
    identity_label: gtk::Label,
    /// The orchestrator mark beside it.
    identity_glyph: gtk::Image,
    /// Detail under the permission label: the proposed diff, when there is one.
    permission_detail: gtk::Box,
    /// A thin honest state above the composer, for a chat whose
    /// environment has no container running: what sending will do, said
    /// before it is done rather than after.
    revive_bar: gtk::Revealer,
    revive_label: gtk::Label,
    /// Messages typed while the container was down, waiting for it to come
    /// up. Not a second pending state: this is the composer's existing
    /// queue vocabulary — the send is accepted, the card goes into the
    /// transcript, and a badge says what it is waiting for.
    revive_queue: RefCell<std::collections::VecDeque<QueuedSend>>,
    /// Notes that replace themselves: the label of the last note filed
    /// under each key, so the next one with that key rewrites it in place
    /// (the proxy's wake-up count, ticking up on one line).
    keyed_notes: RefCell<HashMap<String, model::RowId>>,
    client: RefCell<Option<AgentClient>>,
    /// A probe filled the custom-model chooser; opening it asks nobody.
    probe_posed_choices: Cell<bool>,
    /// TASTE_PROBE_SCROLL only: how long each kind of row took to build
    /// as the list bound it, in milliseconds.
    probe_builds: RefCell<Option<HashMap<&'static str, Vec<f64>>>>,
    pending_permission: RefCell<Option<PendingPermission>>,
    /// Requests that arrived while a card was already up, in arrival
    /// order. Each waits its turn rather than displacing the one on
    /// screen: a displaced request is answered "cancelled", and Claude
    /// Code reports a cancelled call to its model as the user refusing it
    /// — so two calls made at once used to cost one of them a refusal
    /// nobody gave.
    permission_queue: RefCell<std::collections::VecDeque<PendingPermission>>,
    /// The agent's questions on the card (AskUserQuestion, as an ACP form
    /// elicitation), when they are what is up. The card is the permission
    /// card's — one place above the composer where the turn waits on the
    /// user — filled with the questions instead.
    pending_questions: RefCell<Option<PendingQuestions>>,
    /// Questions that arrived while a card was up, in arrival order, like
    /// [`Self::permission_queue`].
    question_queue: RefCell<std::collections::VecDeque<QueuedQuestions>>,
    /// Context queued for the next prompt (files, selections, images).
    composer: Rc<crate::composer::Composer>,
    send_button: gtk::Button,
    stop_button: gtk::Button,
    /// Stop's hold: two seconds held is Ctrl+click's stop — the messages
    /// waiting behind the turn dropped too. Kept here, alive with the pane.
    stop_hold: RefCell<Option<Rc<crate::holdbutton::HoldButton>>>,
    usage_bar: gtk::LevelBar,
    /// The subscription gauge beside it, and the box that carries its mark,
    /// its tooltip, and its visibility together (see `new`).
    ///
    /// One per pane, for a fact that is the workspace's — decided, not
    /// inherited. The alternative was to draw it once above the chats, and
    /// there is nothing up there to draw it on: this column has no tab
    /// strip, by the rule that the environment panel is the only
    /// environment switcher (`chats.rs`), so exactly one conversation is on
    /// screen and the number appears exactly once however many panes exist.
    /// What it costs is a `GtkLevelBar` per conversation, fed from the one
    /// snapshot the column already fans out for the Utilization tab.
    quota_box: gtk::Box,
    quota_bar: gtk::LevelBar,
    /// The two captions that share that gauge's slot: "Plan" when the
    /// account has no name of the user's, and the name when it has one.
    /// Exactly one is visible, and `draw_quota_gauge` is the one place
    /// that decides which.
    quota_label: gtk::Label,
    quota_identity: gtk::Label,
    /// A credential label posed for a screenshot, since a probe run has no
    /// provisioned account and writing one into the user's state directory
    /// to take a picture is not a thing this app will do
    /// (`TASTE_PROBE_CREDENTIAL`). `None` in every real run, where the
    /// answer comes from the proxy.
    probe_identity: RefCell<Option<String>>,
    /// The custom endpoint's configuration, in the settings shade — shown
    /// only while the agent is "Claude Code (Custom)", because it is that
    /// agent's one setting and nobody else's. Inline, not a dialog: it is
    /// a group of rows in the same shade as every other setting (David,
    /// 2026-09-16: "shouldn't require opening a modal").
    custom_form: CustomForm,
    /// This project's Anthropic credential, in the same shade — shown on
    /// plain Claude Code, the agent that spends on it. The IDE-owned
    /// sign-in: a token pasted here is written to the project's own
    /// credential file, and nothing else ever provisions one (David,
    /// 2026-09-16: "It's not properly re-authing to Claude Code").
    credential_form: CredentialForm,
    /// The one wakeup that gauge needs. A reading goes stale an hour after
    /// it was taken ([`taste_core::quota::STALE_AFTER`]) and nothing else
    /// would redraw it then: the snapshot changes only when a turn ends,
    /// which is the same event that makes it fresh again. So the fade is
    /// scheduled for the moment it becomes true, rather than polled for at
    /// 1 Hz by every chat in the workspace — which is what the backlog
    /// header did, for a string nobody was hovering over.
    quota_fade: RefCell<Option<glib::SourceId>>,
    usage_tab: gtk::ToggleButton,
    usage_panel: gtk::ScrolledWindow,
    usage_list: gtk::ListBox,
    /// The subscription half of the Utilization tab, and the heading
    /// that says how old it is.
    plan_list: gtk::ListBox,
    plan_heading: gtk::Label,
    /// The subscription pool and who drew on it, handed down from the
    /// console's assembly. Never read from the proxy here: this pane
    /// renders facts, it does not gather them.
    pool: RefCell<crate::fleet::PoolFacts>,
    /// Tokens currently in context, as the AGENT reports them. Inferring
    /// this from the model name only ever gave the window size, never the
    /// fill.
    context_used: Cell<u64>,
    /// Latest cumulative session usage from a finished turn.
    session_usage: RefCell<Option<Usage>>,
    /// Cumulative session cost, if the agent reports one: amount, currency.
    session_cost: RefCell<Option<(f64, String)>>,
    /// Context-window size of the applied model (drives the usage bar).
    context_limit: Cell<u64>,
    /// What the working line names — a tool's title, a thought's line, or
    /// `BUSY_IDLE` — kept apart from the label so the quiet suffix can be
    /// added and taken away without losing it.
    activity: RefCell<String>,
    /// When the session last said anything during this turn, and the
    /// once-a-second tick that turns a long silence into words on the
    /// working line ([`ChatPane::tick_quiet`]).
    last_word: Cell<Option<std::time::Instant>>,
    quiet_tick: RefCell<Option<glib::SourceId>>,
    /// This pane, weakly, for the tick `set_busy` starts from behind a
    /// `&self`.
    weak_self: RefCell<std::rc::Weak<Self>>,
    /// Tail latch: true while the transcript is parked at the bottom.
    /// Shared with the adjustment handlers, which is why it is an `Rc`.
    stick_to_bottom: Rc<Cell<bool>>,
    /// "Jump to the newest" banner, revealed when content lands while the
    /// user is reading further up.
    jump_banner: gtk::Revealer,
    /// The pinned prompt's plate, whose height is what the top jump sits
    /// under while the prompt is pinned.
    pinned_plate: gtk::Box,
    /// The jumps to the item open in the editor, one per edge it can have
    /// scrolled past (`sync_open_jump`).
    open_jump_up: Rc<crate::inset::Jump>,
    open_jump_down: Rc<crate::inset::Jump>,
    /// A re-pin is already queued; further growth in the same frame must
    /// not queue another.
    scroll_pending: Rc<Cell<bool>>,
    /// When the reader last scrolled — the wheel, the touchpad, the
    /// scrollbar, the keys — so the list moving its own content is told
    /// from the reader moving the view (`at_bottom`'s handler).
    reader_scrolled: Rc<Cell<Option<std::time::Instant>>>,
    /// The permissions controls, for syncing CurrentModeUpdate.
    mode_sync: RefCell<Option<ModeControls>>,
    /// Structure of the last-built controls (option ids + value sets).
    /// Value-only echoes never rebuild — rebuilding mid-drag destroys the
    /// slider under the pointer and makes the UI jump.
    controls_signature: RefCell<Option<ControlsSignature>>,
    /// The agent's latest settings surface, kept so the controls can be
    /// rebuilt from these values without restarting the agent merely to
    /// hear its unchanged options again.
    config_options: RefCell<Vec<SessionConfigOption>>,
    /// Last known mode state, so mid-session ConfigOptionUpdate rebuilds
    /// (new model lists, etc.) keep the permissions row current.
    last_modes: RefCell<Option<SessionModeState>>,
    /// Guards dropdown updates driven by the agent from re-triggering sends.
    syncing: Cell<bool>,
    /// The workspace's environments. This chat asks it for its own
    /// environment's mode at every spawn, because the mode can change
    /// between one connection and the next.
    environments: Arc<EnvironmentRegistry>,
    /// The IDE binary's own path — half of the MCP bridge command. The
    /// other half is the socket, which is per environment, so the bridge
    /// is composed at spawn time rather than handed down.
    bridge_command: String,
    /// The environment this chat's agent works in — its clone, its
    /// devcontainer, its exec target.
    ///
    /// Fixed at construction and never reassigned, because it is this
    /// chat's *identity*: one environment, one conversation. A chat that
    /// could be re-aimed at another world would be a second answer to
    /// "which conversation does this environment have", and which pane the
    /// user sees is the environment panel's decision alone.
    environment: EnvironmentId,
    /// The item whose document is the tab in front.
    lit: RefCell<Option<Item>>,
    /// Who opens a document in the editor (chats.rs → editor.rs).
    on_open_document: RefCell<Option<OpenDocumentHook>>,
    /// Who focuses the box this chat is typed into — the universal
    /// composer, which is the window's (compose.rs), not this pane's.
    on_focus_composer: RefCell<Option<Rc<dyn Fn(Rc<ChatPane>)>>>,
    /// Who is told when this chat's agent starts under its container's
    /// agent host, where it outlives the window — which is when a keeper
    /// has something to keep (`taste_serve::keeper`).
    on_hosted: RefCell<Option<Rc<dyn Fn()>>>,
    // --- slash commands ----------------------------------------------------
    command_provider: crate::command_completion::CommandProvider,
    /// Which spawn the live client is: bumped by every `ensure_client`.
    /// The event loop that spawn started compares against it before it
    /// handles anything, so a process this chat has already replaced
    /// cannot speak for the one that replaced it.
    ///
    /// The bug this closes was a respawn loop that only sometimes settled
    /// (2026-09-07: "Chat keeps reconnecting now"). A relocation kills
    /// process A and spawns B; A's `Closed` arrives a second or two later,
    /// once its shutdown finishes, and the handler — which took every
    /// `Closed` as being about the current client — reset the session,
    /// killing B, and scheduled a reconnect that spawned C two seconds on.
    /// B's own `Closed` then landed before or after C's spawn depending on
    /// how fast the agent shut down: before, and the loop ended; after, and
    /// it killed C, whose `Closed` killed D, for as long as the coin kept
    /// coming up that way.
    client_generation: Cell<u64>,
    /// (agent registry id, ACP session id) — persisted for session/load.
    session_info: RefCell<Option<(String, String)>>,
    /// "This fresh chat was forced" alert in the empty-transcript placeholder.
    restore_notice: gtk::Label,
    /// The empty-transcript page, whose title names the selected agent.
    placeholder: adw::StatusPage,
    /// The page an empty transcript shows instead while the agent is on
    /// its way: "Starting <agent>" over a spinner while the agent itself
    /// starts, "<agent> is not running yet" over none while its
    /// environment comes up, and what it waits on.
    loading_page: adw::StatusPage,
    /// What this chat is loading on, as [`loading`] last said it, so the
    /// transcript's page and the working line can be chosen per row
    /// without asking the environment again (`sync_loading`).
    loading: RefCell<Option<Loading>>,
    /// The working line is saying the loading phase rather than a turn's
    /// activity, and gives the activity back when it stops.
    loading_line_shown: Cell<bool>,
    /// The phase a probe poses (`TASTE_PROBE_CHAT=loading`), in place of
    /// the facts a probe's machine has.
    probe_loading: RefCell<Option<Loading>>,
    /// A reconnect is armed and has not fired: the chat is loading again.
    reconnect_due: Cell<bool>,
    /// The agent's connection closed while its VM was paused, and this is
    /// the conversation to bring back when the VM goes on: no try is spent
    /// on a VM that answers nothing (`schedule_reconnect`).
    after_pause: RefCell<Option<Option<String>>>,
    /// This settled state's reopen of a channel that was down has failed:
    /// nothing more is coming from that container for a held launch, and
    /// its note says so.
    channel_failed: Cell<bool>,
    /// The (agent, session) pair this chat is worth restoring FROM — the
    /// live one once it has content, or the one it was restored with until
    /// then. Persisted; a sterile fresh session never displaces it.
    persisted_session: RefCell<Option<(String, String)>>,
    /// A session id armed but not yet connected: a background tab restores
    /// lazily, so N tabs at startup are N tab labels, not N agent
    /// processes. Consumed by `activate`.
    pending_restore: RefCell<Option<String>>,
    /// This chat's model choice (config option value id), or None to follow
    /// the agent's default. Per chat, not per project: the tab owns its
    /// session settings.
    model_value: RefCell<Option<String>>,
    /// The last prompt sent was the agent's own `/model`: the model the
    /// session reports next is the user's choice, and is remembered as
    /// one picked from the drop-down is ([`Self::adopt_model`]). Any other
    /// prompt clears it, so a switch the agent makes on its own — a
    /// fallback from a model that refused — is never taken for a choice.
    model_command: Cell<bool>,
    /// This chat's permission mode (an ACP session mode id), or None for
    /// [`DEFAULT_PERMISSION_MODE`]. Re-applied to every session this chat
    /// connects, so the setting survives restarts and respawns.
    permission_mode: RefCell<Option<String>>,
    /// The user's choices among the agent's session options (effort, fast
    /// mode, …), by option id: persisted with the chat
    /// (`ChatEntry::config_values`) and re-applied to each session it
    /// connects (`build_controls`).
    config_values: RefCell<std::collections::BTreeMap<String, String>>,
    /// The agent's "mode" CONFIG option, when it exposes one: some agents
    /// carry the permission mode there instead of (or as well as) in the
    /// modes state, and that is then the only channel to set it through.
    mode_config: RefCell<Option<(SessionConfigId, Vec<String>)>>,
    /// Is this the tab the user is looking at? Only the selected chat may
    /// raise window-level toasts, whose actions route to the selected pane.
    selected: Cell<bool>,
    /// This pane's identity for GNotifications: what scopes its
    /// notification ids so two chats each needing the user are two
    /// notifications, and what a notification click routes back on.
    ///
    /// Process-unique and never reused. Deliberately not the tab title
    /// (it is renamed by the agent mid-conversation) and not the session
    /// id (a chat has none until it connects, which is before it can ask
    /// for anything).
    notify_key: String,
    /// A turn is in flight. Mirrored here (as well as into the tab's
    /// spinner) so the fleet view can say which environments are working.
    busy: Cell<bool>,
    /// The owner's "this chat's restorable state changed" hook (session id,
    /// agent, model, permission mode, title): persist the tab list.
    on_persist: RefCell<Option<PersistHook>>,
    /// The owner's "a turn is / is not in flight" hook: the tab's spinner.
    on_busy: RefCell<Option<BusyHook>>,
    /// True once the current session has at least one prompt behind it.
    /// The SDK writes a conversation to disk only on the first prompt, so
    /// an unprompted session id is unloadable — persisting one would
    /// clobber the stored, restorable id with a sterile one (which is how
    /// "session/load failed" became every launch's greeting).
    session_has_content: Cell<bool>,
    /// The revision of the IDE's guidance this conversation was last given
    /// (`taste_mcp::GUIDANCE_REVISION`), kept with it in workspace state.
    guidance_seen: Cell<u32>,
    /// A resumed session's replay is about to arrive, and the transcript
    /// on screen is the previous rendering of the same record: cleared
    /// when the first replayed update lands, not when the spawn begins,
    /// so a conversation stays readable through a container rebuild
    /// rather than going blank for the minutes the build takes (David,
    /// 2026-09-16: "Would it be possible to not have the chat disappear
    /// when reloading the devcontainer?").
    clear_on_replay: Cell<bool>,
    /// True from the moment a resume is asked for until `Ready` says the
    /// replay is over.
    ///
    /// Deliberately NOT `clear_on_replay`, which reads the same underlying
    /// fact but has a different life: `render_update` clears that one on the
    /// FIRST update of a replay, because its job is to drop the old
    /// rendering exactly once. This one has to stay set for the whole
    /// replay, because its job is to keep history the agent is re-sending
    /// out of this machine's chat stash — appending it would double the
    /// stash on every restart.
    replaying: Cell<bool>,
    /// Set once this pane has put its stashed conversation on screen, so a
    /// reconnect does not stack a second copy under a second notice.
    stash_replayed: Cell<bool>,
    /// True while a snapshot of this environment's checkout is in flight,
    /// so a turn ending during a long status walk does not start a second
    /// one. Dropping the request is right rather than queueing it: the next
    /// snapshot takes the working copy as it is THEN, which is a superset
    /// of what the dropped one would have taken.
    snapshotting: Rc<Cell<bool>>,
    /// Updates waiting to go to the stash, written at the end of a turn
    /// rather than per chunk: a streaming answer is hundreds of chunks and
    /// the GTK thread does no filesystem IO. A turn lost to a kill -9 is an
    /// acceptable loss for a nicety that expires in a week anyway.
    archive_buffer: RefCell<Vec<taste_core::chatarchive::Entry>>,
    /// The highest number the agent host gave an update this chat recorded,
    /// with its agent process: read once from the stash, kept as updates
    /// are recorded, and what a respawn that finds its agent still running
    /// under the host asks to be replayed from (`taste_acp::Restore::have`).
    recorded_seq: RefCell<Option<taste_core::chatarchive::Numbered>>,
    /// Drawing a conversation from a record rather than living it: what is
    /// drawn now is already recorded, and is not recorded again.
    drawing_history: Cell<bool>,
    /// A resumed session's history, made while its agent waits for its
    /// container (`make_history_ahead`): the session, the row id it was
    /// made from, and the making.
    history_ahead: RefCell<Option<HistoryAhead>>,
    /// Drawing from the record, this moment ([`ChatPane::as_recorded`]).
    from_record: Cell<bool>,
    /// A prompt's records and notes being gathered (`send_blocks`).
    holding: RefCell<Option<Holding>>,
    /// The stash's reads and writes, in the order they were asked for
    /// ([`ChatPane::archive_io`]).
    archive_io: RefCell<Option<tokio::task::JoinHandle<()>>>,
    /// What waits for a restored history to be drawn: the actions `Ready`
    /// runs last, which can send.
    after_history: Cell<bool>,
    /// Attaching to an agent its container's host kept running, and not
    /// yet caught up on what it did meanwhile: the journal's number the
    /// catch-up runs to (`SessionEvent::Reattaching`).
    reattaching: Cell<Option<u64>>,
    /// When the catch-up last heard an update, and when it began
    /// ([`ChatPane::watch_catch_up`]).
    reattach_heard: Cell<Option<std::time::Instant>>,
    reattach_began: Cell<Option<std::time::Instant>>,
    /// A turn running that this window did not start, and when its prompt
    /// reached the agent's host (Unix milliseconds): the working line says
    /// since when, and that the IDE was away, when it was.
    away_turn: Cell<Option<u64>>,
    /// When the IDE went away, as the keeper's account of the stretch
    /// says (`Event::Away`), unix milliseconds: a turn that began before
    /// it began under the last window, not while the IDE was away.
    away_from: Cell<Option<u64>>,
    /// A probe's pose of an agent that steers (`TASTE_PROBE_CHAT=steered`),
    /// since a probe has no agent to say so.
    steering_posed: Cell<bool>,
    /// What the keeper kept for this chat while no IDE was attached, held
    /// until the conversation is drawn and caught up ([`ChatPane::take_kept`]).
    kept_waiting: RefCell<Vec<taste_serve::queue::Queued>>,
    /// Told each kept entry's number once the chat's own record holds it,
    /// which is when the queue may count it applied.
    kept_written: RefCell<Option<Rc<dyn Fn(u64)>>>,
    /// A kept question being asked again on the card: its number, for
    /// [`ChatPane::on_questions`] to take.
    asking_kept: Cell<Option<u64>>,
    /// The session whose whole history this machine's stash holds, read
    /// once off the main thread and kept as the stash is marked: what a
    /// reconnect may `session/resume` rather than replay.
    stash_session: RefCell<Option<String>>,
    /// A `session/load`'s replay as it arrives, to rewrite the stash with:
    /// complete where the live stash was not, so the next reconnect can
    /// resume without one.
    replay_record: RefCell<Vec<taste_core::chatarchive::Entry>>,
    /// Latched on AuthRequired; cleared by a completed turn. While set,
    /// Ready must NOT close the options shade over the sign-in buttons.
    needs_auth: Cell<bool>,
    /// Consecutive automatic reconnects since the last live session.
    /// An agent process is mortal — it dies with a devcontainer rebuild,
    /// or a crash — and the conversation is not, so the pane brings it
    /// back. Counted so a session that cannot start does not spin.
    reconnect_attempts: Cell<u32>,
    /// The mode running before an optimistic switch — restored if the
    /// agent refuses the change.
    mode_revert: RefCell<Option<SessionModeId>>,
    /// Prompts sent but not yet completed (the wire queues mid-turn sends):
    /// (restore-text, transcript card, "queued" badge). A failed or dead
    /// prompt leaves the transcript and returns to the composer.
    pending_prompts: RefCell<std::collections::VecDeque<PendingPrompt>>,
    /// The queued message whose fast-forward was clicked, until its turn
    /// comes: its badge says when the agent has been told
    /// (`taste_core::nudge`).
    nudged_prompt: RefCell<Option<model::PromptId>>,
    /// The queued message a held fast-forward is sending next, until the
    /// others it drops are reported: what their cards say they were
    /// dropped for.
    expedited: RefCell<Option<model::PromptId>>,
    /// Each queued card's fast-forward, by its message: a hold button keeps
    /// itself only weakly, so the card's would stop answering as soon as
    /// it was drawn. Let go when the message is taken or given up on.
    card_holds: RefCell<HashMap<model::PromptId, Rc<crate::holdbutton::HoldButton>>>,
    /// One-shot capture of the next agent reply (commit-message suggestions
    /// and similar utility prompts). The exchange still renders in the
    /// transcript — the IDE never talks to the agent behind the user's back.
    capture: RefCell<Option<Capture>>,
    /// Whether the live agent process runs INSIDE this chat's environment
    /// container. Not a setting — a record of the topology the current
    /// process was spawned in, so a transition is detected by comparing it
    /// with what the environment now allows rather than by counting events.
    relocated: Cell<bool>,
    /// The container a relocated agent was started in, so a close after a
    /// rebuild swapped in another reads as that swap
    /// ([`Self::container_replaced`]).
    agent_container: RefCell<Option<String>>,
    /// Whether the last refused launch was one outside a container — what
    /// its note says the container's standing for. Apart from
    /// `relocated`, which stays the running agent's until another starts.
    refused_outside: Cell<bool>,
    /// The last reason relocation was declined, so it is said once rather
    /// than on every reconnect.
    hosting_refusal: RefCell<Option<String>>,
    /// A topology change that arrived mid-turn and is owed a respawn once
    /// the turn ends. The alternative — moving the process immediately —
    /// would throw away the turn the user is watching.
    relocation_pending: Cell<bool>,
    /// A launch refused for want of somewhere to run — its container not
    /// up yet — kept with the conversation it would have resumed, so the
    /// environment settling is what launches it. Without this, a fresh
    /// chat had no session to resume and `retopologize` left it silent
    /// under a refusal that promised it would start.
    refused_launch: RefCell<Option<Option<String>>>,
    /// Why that launch was refused, as the spawn said it — this machine's
    /// half of the note, kept so the note can be rewritten when what is
    /// known about the container changes (`explain_held_launch`).
    refused_error: RefCell<String>,
    /// This settled state has already asked the supervisor to reopen a
    /// channel that was down under a container that can host the agent.
    /// Once per settled state: a channel that opens and is still not
    /// readable must not become a loop of reopens.
    channel_retried: Cell<bool>,
    /// The messages waiting behind the turn were handed to the agent's host
    /// (`hand_over_waiting`), which sends them after it: theirs now, and
    /// never this chat's to send again.
    handed_over: Cell<bool>,
    /// Another client took the agent over, and nothing here has asked for
    /// it back since: no settled state respawns it (`retopologize`), since
    /// the two would take it from each other in turn. A send or an
    /// activation does ask (`ensure_client`).
    superseded: Cell<bool>,
    /// The picker row the proxy added at this agent's spawn — the account's
    /// top tier as it was then read, or none (`taste_acp::authproxy::
    /// top_tier_model_id`). Compared with the listing when the proxy says
    /// it changed: a difference is a picker missing a model the account
    /// has, which a respawn puts right.
    spawned_top_tier: RefCell<Option<String>>,
    /// That respawn, owed once the turn in flight ends — for the same
    /// reason as `relocation_pending`.
    models_pending: Cell<bool>,
    /// Where this chat is in the "container first" wait
    /// ([`ChatPane::hold_for_container`]).
    container_wait: Cell<ContainerWait>,
    /// Whether the next prompt carries the orientation
    /// ([`ChatPane::orientation`]): set at the start of a session and
    /// whenever the environment settles into a new state, spent by the
    /// next send.
    orientation_due: Cell<bool>,
    /// The state the agent was last oriented on, less what is building
    /// beside it: a build's phases are its news (`Supervisor::post_news`),
    /// and the container it is in has not changed.
    oriented_on: RefCell<Option<taste_core::event::DevcontainerStateEvent>>,
    /// The agent's words this turn, the tail of them, for what only they
    /// say: a server refusing an image ([`taste_core::imageless`]).
    turn_text: RefCell<String>,
    /// When this chat last started its agent afresh because its model
    /// refused an image: once in ten minutes, so a misreading cannot loop.
    images_restarted: Cell<Option<std::time::Instant>>,
    // --- orchestration ----------------------------------------------------
    /// (The coordinator role is not stored here: it is the primary
    /// environment's chat, always — `is_orchestrator` reads the
    /// environment.)
    /// The owner's "this chat wants (or gives up) the orchestrator role"
    /// hook. The strip owns the role: it is one per workspace, and only
    /// something that can see every tab can move it.
    /// A plain-text mirror of the transcript, for `chat_transcript_tail`.
    ///
    /// The widgets are the transcript; this is a bounded shadow of them,
    /// kept because an orchestrator supervising four sub-agents needs to
    /// read what they said without a person opening four tabs. Capped in
    /// lines and forgetful at the front — and the count of what it forgot
    /// travels with it, so a truncated view never reads as a quiet agent.
    transcript_log: RefCell<std::collections::VecDeque<taste_core::orchestration::TranscriptLine>>,
    /// The agent's messages and steps so far, which a queued message's note
    /// measures how far back it was written by (`taste_core::queued`).
    progress: taste_core::queued::Progress,
    /// Lines this mirror has dropped off the front.
    transcript_dropped: Cell<u64>,
    /// When anything last happened here. `chat_status` reports the gap;
    /// an orchestrator's main question about a sub-agent is "is it stuck".
    last_activity: Cell<Option<std::time::Instant>>,
    /// Turns completed in this session.
    turns: Cell<u64>,
    /// The model config option this session advertises: its id, and its
    /// (value id, label) pairs. Recorded whenever the controls are built —
    /// at Ready, and again if the agent revises its config surface
    /// mid-session — so a `chat_create` asking for a model can be refused
    /// with the ids that actually exist rather than with a shrug.
    advertised_models: RefCell<Option<ModelOptions>>,
    /// What this chat's model choice came to on the LIVE session: what is
    /// running, and whether the choice was refused to get there. `None`
    /// until a session has come up and said what it advertises, which is
    /// the difference between "running the default" and "nobody has asked
    /// the question yet" — two facts that both read as a null `model` to an
    /// orchestrator, and the reason i-0029's chat could not say which it
    /// was. Cleared with the session.
    model_outcome: RefCell<Option<ModelOutcome>>,
    /// A model asked for that a session would not take, kept after that
    /// session has gone. Sticky on purpose: the choice itself is dropped at
    /// the first Ready that refuses it (a value the agent does not
    /// advertise must never be sent to it), so without this the news of the
    /// refusal would die with the next reconnect and the orchestrator that
    /// asked would have no way left to learn it happened. A fresh choice
    /// (`set_model_value`) clears it, and so does one that finally takes.
    model_refused: RefCell<Option<String>>,
    /// A chosen model this session does not list as written, asked of the
    /// agent in its own words and not yet answered
    /// (`build_model_controls`), and whether it is one an earlier session
    /// refused, asked again quietly.
    model_asked: RefCell<Option<(String, bool)>>,
    /// One-shot: run this the next time the session reaches Ready. How
    /// `chat_create` waits for the sub-chat to come up before it validates
    /// a model and seeds the task.
    on_ready_once: RefCell<Option<ReadyHook>>,
    /// The session up and its Ready done ([`Self::after_ready`]), until it
    /// ends ([`Self::reset_session`]): a hook armed now has no Ready left to
    /// wait for, and runs at once.
    ready_ran: Cell<bool>,
}

/// A session's model choice: the config option's id, and its (value id,
/// label) pairs as the agent advertised them.
type ModelOptions = (SessionConfigId, Vec<(String, String)>);

/// Something owed the next Ready — `chat_create`'s "the sub-chat is up,
/// check its model and give it the task".
pub type ReadyHook = Box<dyn FnOnce(Rc<ChatPane>)>;

type Capture = (String, Box<dyn FnOnce(String)>);

/// A user message arriving as chunks: its text, and the blocks that are not
/// text (images above all — a restored conversation used to lose them,
/// because only text chunks were rendered).
#[derive(Debug, Default)]
struct PendingUserMessage {
    text: String,
    attachments: Vec<(String, ContentBlock)>,
    /// The notes for a briefing the IDE sent ahead of the message, as a
    /// replay brings it back: drawn under the card, where live put them.
    briefed: Vec<String>,
    /// The IDE's id for it, when the IDE sent it and recorded it so.
    prompt: Option<String>,
}

/// The notes a briefing came with (`ChatPane::with_briefing`), read back
/// out of its text: what live drew beside the message, said again when a
/// replay brings the briefing back as the message's first block.
fn briefing_notes(text: &str) -> Vec<String> {
    let mut notes = Vec::new();
    if text.contains("YOU ARE THE COORDINATOR") {
        notes.push("briefed as the coordinator with this prompt".to_string());
    }
    if text.contains("WHERE YOU ARE (the IDE sends this") {
        let mode = text
            .lines()
            .find_map(|line| line.strip_prefix("Mode: "))
            .and_then(|mode| mode.split(':').next())
            .map(|mode| format!(": {} mode", mode.trim()))
            .unwrap_or_default();
        notes.push(format!("oriented with this prompt{mode}"));
    }
    if text.contains("[The IDE was updated since this conversation was briefed") {
        notes.push(
            "the IDE's guidance changed since this conversation was briefed; sent with this \
             prompt"
                .to_string(),
        );
    }
    notes
}

/// A prompt the agent has not finished with yet: where it goes if the
/// agent never does, the prompt's card, and — for a prompt that had to
/// wait behind a running turn — its queued badge and the moment it started
/// waiting.
struct PendingPrompt {
    /// Where this goes if the agent dies before it is finished with.
    unfinished: Unfinished,
    /// Its id: its row, its records, and where it has got to.
    prompt: model::PromptId,
    text: String,
    attachments: Vec<(String, ContentBlock)>,
    /// When and where in the conversation it was written
    /// (`taste_core::queued`) — absent when nothing was running to wait
    /// behind.
    queued: Option<taste_core::queued::Queued>,
    /// Went out inside the prompt ahead of it (`SessionEvent::QueuedJoined`),
    /// so the turn that ends that one ends this too.
    joined: bool,
    /// The agent has taken it ([`ChatPane::record_taken`]).
    taken: bool,
}

/// A prompt being sent, while its briefing is written
/// ([`ChatPane::send_blocks`]): the notes it is briefed with are its, in
/// the transcript and the record.
struct Holding {
    prompt: model::PromptId,
    records: Vec<serde_json::Value>,
}

/// Where an unfinished prompt goes when the process holding it dies.
///
/// Back on the hold queue, on its own card, delivered when an agent comes
/// up — removable there, and put first with its fast-forward. One the IDE
/// accepted on an orchestrator's behalf once simply evaporated, taking a
/// started issue's whole brief with it (i-0011); a typed one went back to
/// the composer, which left the user to send it again (2026-10-26). Who
/// typed it is still kept, so a message orphaned twice is still the
/// user's.
enum Unfinished {
    /// Typed by the user.
    Composer(String),
    /// Sent by the IDE, for an orchestrator.
    Requeue(String),
    /// Nothing to hand back: a utility prompt, whose caller has already
    /// been handed an empty answer.
    Nothing,
}

/// A prompt held while the environment's container comes up.
///
/// The user's card is already in the transcript — sending was accepted —
/// so what is kept here is what it takes to hand the same message to the
/// agent once there is one: the blocks, and the badge that says what it is
/// waiting for.
/// What goes ahead of a prompt to a conversation briefed before the IDE's
/// current guidance: what happened, and the guidance as it stands.
fn guidance_update(seen: u32, current: u32, guidance: &str) -> String {
    let before = if seen == 0 {
        "before the IDE numbered its guidance".to_string()
    } else {
        format!("at revision {seen}")
    };
    format!(
        "[The IDE was updated since this conversation was briefed ({before}); its guidance \
         is now revision {current}. The current guidance follows; where it differs from what \
         you were told before, it replaces it. The project's memory is as it was: memory_list \
         lists the notes. ide_guide gives this guidance again at any time.]\n\n{guidance}"
    )
}

/// What a held message's badge adds once fast-forward has put it first.
const GOES_FIRST: &str = " — goes first";

struct QueuedSend {
    prompt: model::PromptId,
    text: String,
    attachments: Vec<(String, ContentBlock)>,
    /// What it is waiting for, as its badge says.
    label: String,
    /// When and where in the conversation it was written, for the note it
    /// goes out after if it ends up waiting behind a turn.
    written: taste_core::queued::Queued,
    /// Whether a person typed this. Carried so that a send orphaned a
    /// second time — handed over, and the agent dies again before it
    /// finishes — goes back where it came from rather than swapping
    /// owners on the way through.
    typed: bool,
}

type ControlsSignature = Vec<(String, Vec<String>)>;

/// The space between a caption heading in the settings shade and the rows
/// under it. The controls section gets it from its box's spacing; the
/// groups built with no spacing of their own say it on the heading, so the
/// shade's headings all stand the same distance off their lists.
const HEADING_GAP: i32 = 6;
/// Where a caption over a boxed list in the shade starts, and the light of
/// a verdict under one: the column the rows' own titles are in.
const SHADE_INSET: i32 = 12;
/// The shade's one boxed list for the agent's own settings
/// ([`ChatPane::append_control`]), told apart from a radio group's.
const CONTROLS_LIST: &str = "agent-controls";

/// The agent's permission modes as a labelled row — "Permissions", the
/// way "Model" labels its own — with the mode names as the values (they
/// are self-descriptive; the description rides in the tooltip), plus the
/// id list its indices map onto.
struct ModeControls {
    dropdown: adw::ComboRow,
    ids: Vec<SessionModeId>,
    auto_id: Option<SessionModeId>,
}

/// Within a pixel of the end. The slack matters: fractional page sizes mean
/// an exact equality test reads as "not at the bottom" and tailing stops.
fn at_bottom(adjustment: &gtk::Adjustment) -> bool {
    adjustment.value() + adjustment.page_size() >= adjustment.upper() - 1.0
}

/// What a change in the transcript's extent means for the tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TailAction {
    /// Follow the new bottom.
    Repin,
    /// Content landed below the fold while the user reads further up: offer
    /// the jump rather than taking the view off them.
    Announce,
    Nothing,
}

/// The whole scroll-anchoring rule, in one place.
///
/// `sticking` is the latch — true exactly while the view is parked at the
/// bottom, which a `value-changed` handler keeps current. `grew` says items
/// were added, as opposed to the list measuring rows it had estimated or
/// the viewport getting shorter; only the former is news, or the banner
/// would fire on every scroll into rows not yet built, and every time the
/// composer grew a line under it.
fn tail_action(sticking: bool, grew: bool) -> TailAction {
    match (sticking, grew) {
        (true, _) => TailAction::Repin,
        (false, true) => TailAction::Announce,
        (false, false) => TailAction::Nothing,
    }
}

/// Send is live only when there is something to send. Whitespace is not
/// something to send; an attachment with no prose is.
fn send_ready(text: &str, attachments: usize) -> bool {
    !text.trim().is_empty() || attachments > 0
}

/// Whether this send should start the environment's container.
///
/// **The gate is not "is it down" — it is "did a person just ask for
/// something that needs it".** Nothing agent-triggered starts a container:
/// an agent deciding it would like a shell is never a reason to spend the
/// user's machine. Sending a message
/// is the unmistakable user gesture, which is why [`ChatPane::send`] is
/// the only caller that passes `user_initiated: true` — every other path
/// into this chat leaves a stopped environment stopped.
///
/// The negative cases are as load-bearing as the positive one. `Running`
/// has nothing to start. `Building` and `Starting` are already on their
/// way, and a second `reload` would be a second lifecycle run for one
/// intent. Everything else is a container that is not there — including
/// `NoConfig`, where the start is the baseline environment, and `Failed`,
/// where a person asking again is exactly when a retry is wanted.
fn revive_wanted(state: &taste_devcontainer::SupervisorState, user_initiated: bool) -> bool {
    use taste_devcontainer::SupervisorState as S;
    if !user_initiated {
        return false;
    }
    // Exhaustive, no wildcard: a new lifecycle state must be ruled on here
    // rather than defaulting into spending the user's machine.
    match state {
        // On its way — including the IDE getting it somewhere to run — so
        // a send holds for it rather than starting a second start.
        S::Running { .. } | S::Building | S::Starting | S::Preparing { .. } => false,
        S::NoConfig | S::ConfigDetected | S::Failed { .. } | S::Stopped => true,
    }
}

/// Which of the IDE's own briefs goes ahead of a session's first prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FirstBrief {
    /// The primary's chat: the coordinator's brief.
    Coordinator,
    Nothing,
}

/// What goes ahead of a prompt, by the facts it turns on: only the first
/// prompt of a session in the primary is briefed — a resumed one replays
/// its history first and already has content. Another environment's agent
/// has its task as its first prompt.
fn first_brief(primary: bool, session_has_content: bool) -> FirstBrief {
    if primary && !session_has_content {
        FirstBrief::Coordinator
    } else {
        FirstBrief::Nothing
    }
}

/// Whether an agent connection that just closed stays closed until its
/// environment is started again, rather than being reconnected: an issue
/// environment's agent died with its container (`closed_by_environment`)
/// and nothing is bringing one back — no rebuild, no move. The container
/// was stopped on purpose — the user's Stop — and a reconnect could only
/// spawn the agent outside it, which a host with no `npx` refuses and one
/// with it should not do (2026-11-15: a stop answered with two refused
/// launches and a note about them). The
/// primary is exempt, as [`container_gate`] exempts it: its chat is the
/// coordinator, which has to be able to say why it is silent.
fn parked_by_stop(
    primary: bool,
    closed_by_environment: bool,
    in_transition: bool,
    moving: bool,
) -> bool {
    !primary && closed_by_environment && !in_transition && !moving
}

/// Whether a spawn asked for outside [`ChatPane::activate`] — a reconnect,
/// a settled state's `retopologize`, a sign-in finishing — is parked
/// instead: the gate would start the container, which only `activate` may
/// do, and the environment is stopped, so nothing is coming. It waits for
/// what starts the environment — a send, Start — as a chat brought on
/// screen does ([`ContainerWait::Parked`]).
fn parks_spawn(gate: Gate, stopped: bool) -> bool {
    gate == Gate::StartThenHold && stopped
}

/// The transcript's line when an environment's container stopped under its
/// agent, and nothing more. What a send does is the line above the
/// composer's to say ("… is stopped — sending will start it"), and this one
/// stays in the transcript after the environment is started again, where
/// advice about starting it would be stale; said here too, it was the half
/// a narrow column cut off (2026-11-16).
const CONTAINER_STOPPED_NOTE: &str = "its container stopped, and its agent with it";

/// What the environment under a live session is doing, as far as the
/// header is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnvReading {
    /// There is a container to be in — the project's or the baseline's.
    Up,
    /// On its way, and the agent is outside it until it arrives.
    Starting,
    /// Nothing running. The agent came up outside a container, against a
    /// checkout with nothing beside it.
    Down,
}

/// What the header's status line says once a session is up.
///
/// "ready" is a fact about the agent PROCESS, and offering it as the whole
/// truth is how a chat came to read `Claude Code · ready` for an
/// environment that had been stopped out from under it — the one reading
/// that mattered was the one the header did not carry. The environment's
/// state wins the line when there is something to say about it, in the
/// same words the revive bar uses, because two surfaces describing one
/// fact should not need translating between them.
///
/// The restore note is deliberately only ever a `Up` tail: it is news
/// about the moment the session came up, and it is not what someone
/// reading a stopped environment's header needs from it.
/// What the agent is told when the reload it asked for has finished:
/// the outcome first, the failure it has to read if there is one, and
/// then — because a restored agent does not know this on its own — that
/// the conversation above is its own and the work in it is still its
/// to finish, with how to resume (David, 2026-09-16: "It doesn't just
/// know nothing of the outcome, it has no idea it can pick work back
/// up"). Mode, writability, and the next step ride in the orientation
/// ahead of the same prompt, so they are not said twice.
/// How a rebuild report begins: what tells one held in the queue from
/// anything else there.
const REBUILD_REPORT_HEAD: &str = "REBUILD RESULT (you called devcontainer_reload)\n";

fn rebuild_report(ok: bool, on_project: bool, message: &str, failure: Option<&str>) -> String {
    let mut text = String::from(REBUILD_REPORT_HEAD);
    match (ok, failure) {
        (true, _) if !on_project => text.push_str(&format!(
            "Outcome: the environment started on the IDE's baseline container, not the \
             project's configuration{}.\n",
            failure.map(|f| format!(": {f}")).unwrap_or_default()
        )),
        (true, None) => text.push_str(
            "Outcome: the environment rebuilt and started, and the project's \
             configuration is in force.\n",
        ),
        (true, Some(failure)) => text.push_str(&format!(
            "Outcome: the environment rebuilt and started, with a fault: {failure}\n"
        )),
        (false, failure) => text.push_str(&format!(
            "Outcome: the rebuild failed: {}\n",
            failure.unwrap_or(message)
        )),
    }
    if failure
        .unwrap_or(message)
        .contains("could not reach the network")
    {
        text.push_str(
            "The network failed, not the project: change nothing in the configuration. The \
             IDE builds it again when the network answers.\n",
        );
    }
    text.push_str(
        "WHAT TO DO NOW\n\
         The conversation above is yours, restored: the work you were doing before the \
         rebuild is still yours to finish, and nobody has taken it up meanwhile. Pick it \
         back up: re-read the last request you were working on, check the environment \
         tool if you need to confirm what is writable now, and carry on from the step you \
         were on. A step the rebuild interrupted — a command that was running, an edit \
         that was half made — has to be done again. The orientation above says where you \
         are now.",
    );
    text
}

/// What a session started afresh because its model refused an image is
/// sent: why it is new, what it no longer has, and the request the old one
/// failed on — without its images, which would fail it again.
fn image_refusal_carry(text: &str, images: bool) -> String {
    let mut carry = String::from(
        "The IDE started you on a new session: the model you run on cannot read images, and \
         the old session had one in its history, so every turn of it failed. The old \
         conversation is not in this session; read again whatever files the request concerns.",
    );
    if images {
        carry.push_str(
            " The request came with an image, which is left out here: if it matters, ask the \
             user to say in words what it shows.",
        );
    }
    let text = text.trim();
    if text.is_empty() {
        carry.push_str("\n\nThe request was the image alone.");
    } else {
        carry.push_str("\n\nThe request the old session failed on:\n\n");
        carry.push_str(text);
    }
    carry
}

fn ready_status(environment: &str, reading: EnvReading, restored: bool) -> String {
    // No agent name: the identity label beside this line says who, and a
    // 320px header that said "Claude Code" twice showed neither in full.
    match reading {
        EnvReading::Up => (if restored {
            "ready · restored"
        } else {
            "ready"
        })
        .to_string(),
        EnvReading::Starting => format!("{environment} is starting"),
        EnvReading::Down => format!("{environment} is stopped"),
    }
}

/// This session's model option: its id and its (value id, label) pairs.
///
/// The same predicate `build_controls` uses to decide which select is the
/// model picker, in one place — the list an orchestrator's `chat_create`
/// validates a `model` against must be the list the pane would render, or
/// a model the user can pick from the drop-down becomes one the tool calls
/// unknown.
fn model_choices(options: &[SessionConfigOption]) -> Option<ModelOptions> {
    let option = options
        .iter()
        .find(|option| option.id.to_string().eq_ignore_ascii_case("model"))?;
    let SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };
    let choices: Vec<(String, String)> = match &select.options {
        SessionConfigSelectOptions::Ungrouped(options) => options
            .iter()
            .map(|o| (o.value.to_string(), o.name.clone()))
            .collect(),
        SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|g| &g.options)
            .map(|o| (o.value.to_string(), o.name.clone()))
            .collect(),
        _ => Vec::new(),
    };
    (!choices.is_empty()).then(|| (option.id.clone(), choices))
}

/// What a model chosen for a chat comes to, once a session is up and has
/// said what it advertises.
///
/// Pure, and the ONE place the answer is worked out. It used to be worked
/// out twice: `build_model_controls` dropped a value the session does not
/// advertise, and `Chats::create_orchestrated` separately decided whether
/// to refuse — and because the second only gets to run after the first has
/// already dropped it, and only in the branch where the container was
/// already up, `issue_start` answered "model: opus" for a chat that was
/// running the agent's default (i-0029). Two decisions about one fact is
/// how that happens; this is the fact.
///
/// Note what is NOT here: nothing about spawns, retries, or containers. A
/// choice is held on the pane and outlives any number of processes that
/// die before reaching Ready — what it has to survive is a session that
/// advertises a different list, which is a question only a live session
/// can ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelOutcome {
    /// Nothing was chosen, so the session runs the value it reports as
    /// current — the agent's own default.
    Default(String),
    /// The chosen value is one this session advertises, and is what runs.
    InForce(String),
    /// The chosen value is not one this session advertises. The session
    /// runs its own default instead, and whoever chose has to be told:
    /// silently running a model nobody picked is the defect.
    Refused { wanted: String, running: String },
}

impl ModelOutcome {
    /// The value actually in force on this session, whatever was asked for.
    pub fn running(&self) -> &str {
        match self {
            ModelOutcome::Default(value) | ModelOutcome::InForce(value) => value,
            ModelOutcome::Refused { running, .. } => running,
        }
    }

    /// The value asked for and not given, when there was one.
    pub fn refused(&self) -> Option<&str> {
        match self {
            ModelOutcome::Refused { wanted, .. } => Some(wanted),
            _ => None,
        }
    }

    /// What the chat keeps as its choice once a session has answered.
    ///
    /// A refused value is forgotten rather than kept and retried: sending
    /// an id the agent does not advertise is what put "setting failed:
    /// Invalid model 'claude-fable-5-1[1m]'" in a Copilot transcript. That
    /// the value is dropped is exactly why the refusal has to be recorded
    /// somewhere else (`ChatPane::model_refused`) — otherwise forgetting it
    /// is indistinguishable from never having chosen.
    pub fn remembered(&self) -> Option<&str> {
        match self {
            ModelOutcome::InForce(value) => Some(value),
            ModelOutcome::Default(_) | ModelOutcome::Refused { .. } => None,
        }
    }
}

/// Resolve a chosen model against what a live session advertises.
///
/// `advertised` is the session's (value id, label) pairs and `current` is
/// the value it reports as its own. Matching is exact: these are config
/// option *value ids* off the wire, and an id that only nearly matches is
/// precisely the case that has to be refused — `opus` and `fable` are both
/// plausible-looking misses for a list holding `opus[1m]` and
/// `claude-fable-5-1[1m]`.
/// Whether `prompt` is the agent's `/model` command, which switches the
/// session's model when given one.
fn is_model_command(prompt: &str) -> bool {
    prompt
        .trim_start()
        .strip_prefix("/model")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// The model a session's options say is running: the current value of its
/// `model` select.
fn reported_model(options: &[SessionConfigOption]) -> Option<String> {
    options
        .iter()
        .find(|o| o.id.to_string().eq_ignore_ascii_case("model"))
        .and_then(|o| match &o.kind {
            SessionConfigKind::Select(select) => Some(select.current_value.to_string()),
            _ => None,
        })
}

pub fn resolve_model(
    wanted: Option<&str>,
    advertised: &[(String, String)],
    current: &str,
) -> ModelOutcome {
    let Some(wanted) = wanted.map(str::trim).filter(|value| !value.is_empty()) else {
        return ModelOutcome::Default(current.to_string());
    };
    if advertised.iter().any(|(value, _)| value == wanted) {
        return ModelOutcome::InForce(wanted.to_string());
    }
    ModelOutcome::Refused {
        wanted: wanted.to_string(),
        running: current.to_string(),
    }
}

/// How a refusal is said, in the chat and to whoever asked for the model.
/// One sentence, one wording, both places.
///
/// An empty `advertised` is its own sentence rather than an empty list in
/// the middle of the other one: "it advertises []" invites the reader to
/// look for the right id, and for an agent with no model option there is
/// none to find.
pub fn model_refusal(agent: &str, wanted: &str, advertised: &[(String, String)]) -> String {
    if advertised.is_empty() {
        return format!(
            "{agent} exposes no model choice at all, so {wanted:?} could not be set and \
             this chat runs whatever the agent runs"
        );
    }
    let ids: Vec<&str> = advertised.iter().map(|(value, _)| value.as_str()).collect();
    format!(
        "{agent} does not offer a model {wanted:?} — it advertises {ids:?}, and this chat \
         is on its default"
    )
}

/// The context window a model value implies, until the session reports
/// its real size: the `x[1m]` convention names an expanded window, and
/// everything else is assumed the ordinary one.
fn context_limit_for(value: &str) -> u64 {
    if value.contains("[1m]") {
        1_000_000
    } else {
        200_000
    }
}

/// The context window a "Claude Code (Custom)" chat measures against: the
/// server's own, when the user recorded it (`llama-server -c`), because a
/// 64k server must not get a gauge measuring it against Anthropic's 200k.
/// A file that does not say, or no file yet, falls back to the ordinary
/// assumption, which is the same guess every other value gets.
fn custom_context_limit(custom: Option<&taste_acp::authproxy::CustomFacts>) -> u64 {
    custom
        .and_then(|facts| facts.context_tokens)
        .unwrap_or(200_000)
}

/// The custom endpoint's settings, as rows in the chat's settings shade.
///
/// One group under the session controls — heading, a sentence of scope,
/// and a boxed list — in the shape the shade's other groups wear, so it
/// reads as one more of them rather than a form that landed there. The
/// key row is filled like the others, from the file, and what the user
/// typed stays in it after a save (David, 2026-09-16: "Just leave it in
/// the form"); a blank key on a save keeps the one on file
/// (`taste_authproxy::custom::store`).
struct CustomForm {
    group: gtk::Box,
    endpoint: adw::EntryRow,
    kind: adw::ComboRow,
    token: adw::PasswordEntryRow,
    model: adw::EntryRow,
    /// The models the endpoint lists, asked for each time the chooser on
    /// the Model row opens ([`ChatPane::list_custom_models`]): a filter
    /// over a virtualized list, since a hosted provider lists hundreds.
    choices: gtk::StringList,
    /// The path every listed id shares (`accounts/fireworks/models/`),
    /// said once above the list rather than on every row.
    choices_prefix: Rc<RefCell<String>>,
    chooser: gtk::Popover,
    chooser_status: gtk::Label,
    chooser_search: gtk::SearchEntry,
    context: adw::EntryRow,
    save: adw::ButtonRow,
    /// The verdict row: a traffic light, and the sentence
    /// beside it in a column of its own, wrapping under itself rather than
    /// under the light.
    status: gtk::Box,
    status_dot: gtk::Box,
    status_text: gtk::Label,
}

/// The leading path every id shares, up to and including its last `/`
/// (`accounts/fireworks/models/`), or nothing when they share none or
/// there is only one.
fn shared_path(ids: &[String]) -> String {
    let [first, rest @ ..] = ids else {
        return String::new();
    };
    if rest.is_empty() {
        return String::new();
    }
    let mut common = first.as_str();
    for id in rest {
        let length = common
            .char_indices()
            .zip(id.chars())
            .take_while(|((_, a), b)| a == b)
            .last()
            .map_or(0, |((at, a), _)| at + a.len_utf8());
        common = &common[..length];
    }
    common
        .rfind('/')
        .map_or(String::new(), |at| common[..=at].to_string())
}

/// What the line under the custom-model rows is saying, as a colour: the
/// traffic light the environment rows already speak (`env-dot`), so a
/// passed connection test is the same green as an environment that can
/// work and a failed one the same red.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Something is in flight; the light is unlit.
    Pending,
    /// The server answered.
    Pass,
    /// It did not, or the save itself failed, or a row will not do.
    Fail,
    /// Nothing is wrong yet, and nothing is set up either: amber, the hue
    /// this UI keeps for "you are the blocker".
    Attention,
    /// Nothing set up, and nothing asked of the user: grey. An optional
    /// connection nobody has defined is not a warning (David, 2026-10-17:
    /// "should be gray, not yellow (warning), when it's simply
    /// undefined").
    Unset,
}

impl Verdict {
    pub(crate) fn class(self) -> &'static str {
        match self {
            Verdict::Pending => "off",
            Verdict::Pass => "green",
            Verdict::Fail => "red",
            Verdict::Attention => "amber",
            Verdict::Unset => "off",
        }
    }
}

impl CustomForm {
    fn new() -> Self {
        let heading = gtk::Label::builder()
            .label("Custom model")
            .css_classes(["dim-label", "caption-heading"])
            .xalign(0.0)
            .margin_start(SHADE_INSET)
            .margin_top(12)
            .margin_bottom(HEADING_GAP)
            .build();
        let scope = gtk::Label::builder()
            .label(
                "The endpoint this project's Claude Code (Custom) chats run against — your own \
                 server or a hosted provider. Stored in the IDE's own state for this \
                 project, never in the checkout.",
            )
            .css_classes(["caption", "dim-label"])
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .max_width_chars(40)
            .xalign(0.0)
            .margin_start(SHADE_INSET)
            .margin_bottom(6)
            .build();
        let endpoint = adw::EntryRow::builder()
            .title("Endpoint")
            .input_purpose(gtk::InputPurpose::Url)
            .build();
        let kind = adw::ComboRow::builder()
            .title("Key header")
            .model(&gtk::StringList::new(&[
                "x-api-key",
                "Authorization: Bearer",
            ]))
            .build();
        let token = adw::PasswordEntryRow::builder().title("API key").build();
        let model = adw::EntryRow::builder().title("Model").build();
        // The endpoint's own list, one click from the row, so a hosted
        // provider's ids (`accounts/fireworks/models/glm-5p3`) are picked
        // rather than typed (David, 2026-10-03: "Can you pull the model
        // options down from Fireworks dynamically?"). The row stays a text
        // field: a server that lists nothing is still named by hand.
        let choices = gtk::StringList::new(&[]);
        let filter = gtk::StringFilter::builder()
            .expression(gtk::PropertyExpression::new(
                gtk::StringObject::static_type(),
                None::<gtk::Expression>,
                "string",
            ))
            .match_mode(gtk::StringFilterMatchMode::Substring)
            .ignore_case(true)
            .build();
        let filtered = gtk::FilterListModel::new(Some(choices.clone()), Some(filter.clone()));
        let choices_prefix = Rc::new(RefCell::new(String::new()));
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let label = gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::Start)
                .build();
            item.set_child(Some(&label));
        });
        {
            let prefix = choices_prefix.clone();
            factory.connect_bind(move |_, item| {
                let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                    return;
                };
                let (Some(label), Some(id)) = (
                    item.child().and_downcast::<gtk::Label>(),
                    item.item().and_downcast::<gtk::StringObject>(),
                ) else {
                    return;
                };
                let id = id.string();
                let shown = id.strip_prefix(prefix.borrow().as_str()).unwrap_or(&id);
                label.set_label(shown);
                label.set_tooltip_text(Some(&id));
            });
        }
        let list = gtk::ListView::builder()
            .model(&gtk::NoSelection::new(Some(filtered.clone())))
            .factory(&factory)
            .single_click_activate(true)
            .css_classes(["navigation-sidebar"])
            .build();
        let scroller = gtk::ScrolledWindow::builder()
            .child(&list)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(320)
            .propagate_natural_height(true)
            .build();
        let chooser_search = gtk::SearchEntry::builder()
            .placeholder_text("Filter models")
            .build();
        let chooser_status = gtk::Label::builder()
            .css_classes(["caption", "dim-label"])
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .max_width_chars(44)
            .xalign(0.0)
            // The rows' own text inset (`navigation-sidebar`: the row's
            // 6 and its label's 8, measured in the probe's dump), so the
            // count reads as the list's heading.
            .margin_start(14)
            .build();
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .width_request(360)
            .build();
        content.append(&chooser_search);
        content.append(&chooser_status);
        content.append(&scroller);
        let chooser = gtk::Popover::builder().child(&content).build();
        // A probe target of its own: `window.custom-models`.
        chooser.set_widget_name("custom-models");
        let choose = gtk::MenuButton::builder()
            .icon_name("view-list-bullet-symbolic")
            .tooltip_text("Choose from the models the endpoint lists")
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .popover(&chooser)
            .build();
        model.add_suffix(&choose);
        {
            let filter = filter.clone();
            chooser_search.connect_search_changed(move |search| {
                filter.set_search(Some(&search.text()));
            });
        }
        {
            let (model, chooser) = (model.clone(), chooser.clone());
            list.connect_activate(move |_, position| {
                if let Some(id) = filtered.item(position).and_downcast::<gtk::StringObject>() {
                    model.set_text(&id.string());
                    chooser.popdown();
                }
            });
        }
        let context = adw::EntryRow::builder()
            .title("Context window (tokens)")
            .input_purpose(gtk::InputPurpose::Digits)
            .build();
        // Saving speaks to the server once, on the path an agent's turn
        // takes: a saved endpoint nobody has spoken to is a setting, not
        // a working one, and the first place a wrong host or key would
        // otherwise surface is a turn failing mid-conversation.
        let save = adw::ButtonRow::builder()
            .title("Save and Test Connection")
            .start_icon_name("document-save-symbolic")
            .tooltip_text(
                "Store these settings for the project, then send the server one short \
                 request with the saved key and report what answered",
            )
            .build();
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        for row in [
            endpoint.clone().upcast::<gtk::Widget>(),
            kind.clone().upcast(),
            token.clone().upcast(),
            model.clone().upcast(),
            context.clone().upcast(),
            save.clone().upcast(),
        ] {
            list.append(&row);
        }
        // What the last save came to, or why it did not. Hidden while it
        // has nothing to say, so the group ends at its list. Two columns,
        // not a glyph at the start of the text: the light sits in a column
        // of its own and the sentence wraps in the wide column beside
        // it, so a second line starts under the first line's words and
        // never under the light (David, 2026-09-16: "have a structure like
        // <indicator> <wrapping text>, each in its own column").
        let status_dot = gtk::Box::builder().css_classes(["env-dot", "off"]).build();
        // Centred against the whole of the text, however many lines it
        // wraps to (David, 2026-09-16: "vertically centered against the
        // text part of the row").
        status_dot.set_valign(gtk::Align::Center);
        let status_text = gtk::Label::builder()
            .css_classes(["caption", "dim-label"])
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .max_width_chars(40)
            .xalign(0.0)
            .hexpand(true)
            .build();
        let status = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .margin_start(SHADE_INSET)
            .margin_top(6)
            .visible(false)
            .build();
        status.append(&status_dot);
        status.append(&status_text);
        let group = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(6)
            .visible(false)
            .build();
        group.append(&heading);
        group.append(&scope);
        group.append(&list);
        group.append(&status);
        Self {
            group,
            endpoint,
            kind,
            token,
            model,
            choices,
            choices_prefix,
            chooser,
            chooser_status,
            chooser_search,
            context,
            save,
            status,
            status_dot,
            status_text,
        }
    }

    /// Show what is on file. The key is read separately, off the GTK
    /// thread (`ChatPane::sync_upstream_mark`); its row is otherwise left
    /// as the user had it, and a save keeps the stored key when it is
    /// blank.
    ///
    /// With nothing on file, the rows carry the README's own setup as
    /// defaults — its model and its server's `-c` — so the walk-through
    /// there is two fields to fill rather than five, and a user who
    /// followed it can Save without retyping what it told them to run.
    /// Only the rows the user has not touched: a half-typed form is not
    /// reset by the picker landing on this agent again.
    fn fill(&self, facts: Option<&taste_acp::authproxy::CustomFacts>) {
        match facts {
            Some(facts) => {
                self.endpoint.set_text(&facts.base_url);
                self.kind.set_selected(match facts.kind {
                    taste_acp::authproxy::CredentialKind::OauthToken => 1,
                    _ => 0,
                });
                self.model.set_text(facts.model.as_deref().unwrap_or(""));
                self.context.set_text(
                    &facts
                        .context_tokens
                        .map(|tokens| tokens.to_string())
                        .unwrap_or_default(),
                );
            }
            None => {
                self.say(
                    Verdict::Attention,
                    "Not configured yet — enter the endpoint and its key, then choose a model",
                );
            }
        }
    }

    /// What the rows say, as the value to store — or the one sentence
    /// that stops it. A blank key is not that sentence: it means "keep
    /// the stored one", and the store says so if there is none.
    fn read(&self) -> Result<taste_acp::authproxy::StoredCustomModel, String> {
        let base_url = self.endpoint.text().trim().to_string();
        if base_url.is_empty() {
            return Err("Enter the server's endpoint, such as http://tower.lan:9931.".into());
        }
        let context_tokens = match self.context.text().trim() {
            "" => None,
            value => match value.parse::<u64>() {
                Ok(tokens) if tokens > 0 => Some(tokens),
                _ => return Err("The context window must be a positive whole number.".into()),
            },
        };
        let model = self.model.text().trim().to_string();
        Ok(taste_acp::authproxy::StoredCustomModel {
            base_url,
            kind: if self.kind.selected() == 1 {
                taste_acp::authproxy::CredentialKind::OauthToken
            } else {
                taste_acp::authproxy::CredentialKind::ApiKey
            },
            token: self.token.text().trim().to_string(),
            model: (!model.is_empty()).then_some(model),
            label: None,
            context_tokens,
        })
    }

    /// Say one thing under the rows, lit by what kind of thing it is.
    fn say(&self, verdict: Verdict, text: &str) {
        for class in ["off", "green", "red", "amber"] {
            self.status_dot.remove_css_class(class);
        }
        self.status_dot.add_css_class(verdict.class());
        self.status_text.set_label(text);
        self.status.set_visible(true);
    }

    fn hush(&self) {
        self.status.set_visible(false);
    }

    /// Fill the chooser with what the endpoint listed, the filter cleared.
    fn show_choices(&self, ids: &[String]) {
        let prefix = shared_path(ids);
        *self.choices_prefix.borrow_mut() = prefix.clone();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        self.choices.splice(0, self.choices.n_items(), &ids);
        self.chooser_search.set_text("");
        let count = match ids.len() {
            1 => "1 model".to_string(),
            n => format!("{n} models"),
        };
        self.chooser_status.set_label(&if prefix.is_empty() {
            count
        } else {
            format!("{count} in {prefix}")
        });
    }

    /// Say why the chooser has nothing to choose from, or that it is
    /// asking.
    fn chooser_says(&self, text: &str) {
        self.choices.splice(0, self.choices.n_items(), &[]);
        self.chooser_status.set_label(text);
    }
}

/// The key of the note a refused agent launch writes, which the launch
/// that succeeds rewrites in place.
const LAUNCH_NOTE: &str = "launch";

/// "Get a token"'s tooltip while it can run.
const GET_TOKEN_TOOLTIP: &str = "Runs the agent's own sign-in (claude setup-token) in a console \
                                 tab; paste the token it prints into the Token row";

/// The account credential's rows in the settings shade: the IDE-owned
/// sign-in for the project. One token, which kind it is, and what to call
/// the identity; Save writes the project's credential file and nothing
/// else does (ENVIRONMENTS → The auth proxy). Shown on plain Claude Code,
/// where the account is what the turns spend.
struct CredentialForm {
    group: gtk::Box,
    kind: adw::ComboRow,
    token: adw::PasswordEntryRow,
    label: adw::EntryRow,
    get_token: adw::ButtonRow,
    save: adw::ButtonRow,
    status: gtk::Box,
    status_dot: gtk::Box,
    status_text: gtk::Label,
}

impl CredentialForm {
    fn new() -> Self {
        // The gap under the heading is the one the controls section's
        // spacing gives its own heading: one measure for every caption
        // heading in the shade (David, 2026-09-16: "Use the larger of the
        // two").
        let heading = gtk::Label::builder()
            .label("Anthropic account")
            .css_classes(["dim-label", "caption-heading"])
            .xalign(0.0)
            .margin_start(SHADE_INSET)
            .margin_top(12)
            .margin_bottom(HEADING_GAP)
            .build();
        let kind = adw::ComboRow::builder()
            .title("Kind")
            .model(&gtk::StringList::new(&[
                "Long-lived token (claude setup-token)",
                "Console API key",
            ]))
            .build();
        let token = adw::PasswordEntryRow::builder().title("Token").build();
        let label = adw::EntryRow::builder()
            .title("Name this identity (optional)")
            .tooltip_text(
                "\u{201c}work\u{201d}, \u{201c}personal\u{201d} — shown in the chat header in \
                 place of \u{201c}Plan\u{201d}, so two accounts can be told apart",
            )
            .build();
        // The documented way to mint the token, run where the CLI's
        // sign-in works: the auth terminal. Hidden for an agent with no
        // such command.
        let get_token = adw::ButtonRow::builder()
            .title("Get a Token in a Console Tab")
            .start_icon_name("utilities-terminal-symbolic")
            .tooltip_text(GET_TOKEN_TOOLTIP)
            .build();
        // Saving asks the account one question with what was just saved
        // — the Models API, the request the proxy makes for itself — so
        // what is reported is the credential as the proxy now holds it,
        // and a bad token is caught here rather than mid-conversation.
        let save = adw::ButtonRow::builder()
            .title("Save and Test Connection")
            .start_icon_name("document-save-symbolic")
            .tooltip_text(
                "Store the credential for this project, then ask the API which models it \
                 can run and report what answered; its Claude Code chats use it from their \
                 next turn",
            )
            .build();
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        for row in [
            kind.clone().upcast::<gtk::Widget>(),
            token.clone().upcast(),
            label.clone().upcast(),
            get_token.clone().upcast(),
            save.clone().upcast(),
        ] {
            list.append(&row);
        }
        // The verdict line, built as the custom model's is: a light in
        // its own column, the sentence in the wide one beside it.
        let status_dot = gtk::Box::builder().css_classes(["env-dot", "off"]).build();
        status_dot.set_valign(gtk::Align::Center);
        let status_text = gtk::Label::builder()
            .css_classes(["caption", "dim-label"])
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .max_width_chars(40)
            .xalign(0.0)
            .hexpand(true)
            .build();
        let status = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .margin_start(SHADE_INSET)
            .margin_top(6)
            .visible(false)
            .build();
        status.append(&status_dot);
        status.append(&status_text);
        let group = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(6)
            .visible(false)
            .build();
        group.append(&heading);
        group.append(&list);
        group.append(&status);
        Self {
            group,
            kind,
            token,
            label,
            get_token,
            save,
            status,
            status_dot,
            status_text,
        }
    }

    /// Show what is on file — into rows the user has not started on, so
    /// a token being typed is not overwritten — or say the project has
    /// nothing yet, which is the amber "you are the blocker".
    fn fill(&self, stored: Option<&taste_acp::authproxy::StoredCredential>) {
        match stored {
            Some(stored) => {
                self.kind.set_selected(match stored.kind {
                    taste_acp::authproxy::CredentialKind::OauthToken => 0,
                    taste_acp::authproxy::CredentialKind::ApiKey => 1,
                });
                if self.token.text().is_empty() {
                    self.token.set_text(&stored.token);
                }
                if self.label.text().is_empty() {
                    if let Some(label) = &stored.label {
                        self.label.set_text(label);
                    }
                }
                self.hush();
            }
            None => self.say(
                Verdict::Attention,
                "Not provisioned — this project's Claude Code chats cannot reach the API \
                 until a token is saved here",
            ),
        }
    }

    /// What the rows say, as the value to store. A blank token means
    /// "keep the stored one", and the store refuses if there is none.
    fn read(&self) -> Result<taste_acp::authproxy::StoredCredential, String> {
        let label = self.label.text().trim().to_string();
        Ok(taste_acp::authproxy::StoredCredential {
            kind: if self.kind.selected() == 1 {
                taste_acp::authproxy::CredentialKind::ApiKey
            } else {
                taste_acp::authproxy::CredentialKind::OauthToken
            },
            token: self.token.text().trim().to_string(),
            expires_at_ms: None,
            label: (!label.is_empty()).then_some(label),
        })
    }

    fn say(&self, verdict: Verdict, text: &str) {
        for class in ["off", "green", "red", "amber"] {
            self.status_dot.remove_css_class(class);
        }
        self.status_dot.add_css_class(verdict.class());
        self.status_text.set_label(text);
        self.status.set_visible(true);
    }

    fn hush(&self) {
        self.status.set_visible(false);
    }
}

/// Claude Code's own permission modes, its own default selected, for the
/// probes that pose the settings shade without a session behind it.
fn probe_modes() -> agent_client_protocol::v1::schema::SessionModeState {
    use agent_client_protocol::v1::schema::{SessionMode, SessionModeId, SessionModeState};
    let mode = |id: &str, name: &str, description: &str| {
        SessionMode::new(SessionModeId::from(id.to_string()), name).description(description)
    };
    SessionModeState::new(
        SessionModeId::from("auto".to_string()),
        vec![
            mode("default", "Manual", "Ask before each action"),
            mode(
                "acceptEdits",
                "Accept edits",
                "Edits in the working tree run without asking",
            ),
            mode("plan", "Plan", "Read and plan; change nothing"),
            mode(
                "auto",
                "Auto",
                "A second model reviews each action instead of you",
            ),
            mode(
                "bypassPermissions",
                "Bypass permissions",
                "Nothing is reviewed",
            ),
        ],
    )
}

/// The long-lived token in what `claude setup-token` printed, if it did:
/// the documented prefix and the run of token characters after it — across
/// line breaks, because the CLI wraps its output at 80 columns whatever the
/// tab's width (the pty's size does not reach it), so the 108-character
/// token arrives as a row of 80 and a row of 28. The rows come out of VTE
/// padded with blanks to the tab's width, and a step that glued a "full"
/// row to the next one put those blanks inside the token, which is how
/// 80 of its characters were saved and refused three times (2026-09-16);
/// nothing joins rows before this now. A row continues the token when,
/// stripped of whitespace and box drawing, it is nothing but token
/// characters; a sentence after the token ("Store this token securely")
/// is not. The last token on the screen, for a tab that was run twice.
fn find_setup_token(text: &str) -> Option<String> {
    const PREFIX: &str = "sk-ant-oat";
    const LONGEST: usize = 200;
    let is_token_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let is_padding = |c: char| c.is_whitespace() || ('\u{2500}'..='\u{257F}').contains(&c);
    let lines: Vec<&str> = text.lines().collect();
    let mut found = None;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let Some(at) = line.rfind(PREFIX) else {
            continue;
        };
        let mut token: String = line[at..]
            .chars()
            .take_while(|c| is_token_char(*c))
            .collect();
        // Only when nothing but padding follows the token on its row can
        // the next row be its continuation. (VTE trims a row's trailing
        // blanks, so a token that stopped short of the edge looks the same
        // as one that filled it; what tells the two apart is the NEXT row,
        // which after a whole token is the CLI's sentence and not a run of
        // token characters.)
        let ran_to_edge = line[at..].chars().skip(token.len()).all(is_padding);
        if ran_to_edge {
            while i < lines.len() && token.len() < LONGEST {
                let stripped: String = lines[i].chars().filter(|c| !is_padding(*c)).collect();
                if stripped.is_empty() || !stripped.chars().all(is_token_char) {
                    break;
                }
                token.push_str(&stripped);
                i += 1;
            }
        }
        // A prefix alone, or a fragment, is a sentence about tokens rather
        // than one — the real thing runs well past this.
        if token.len() > 40 {
            found = Some(token);
        }
    }
    found
}

/// "Saved · …" as it reads after "custom model ": the form's sentence and
/// the transcript's are one sentence, cased for where each sits.
fn lowercase_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

impl ChatPane {
    /// One environment's chat pane. The environment is handed in and never
    /// changes — see [`ChatPane::environment`].
    pub fn new(
        workspace: Workspace,
        environments: Arc<EnvironmentRegistry>,
        bridge_command: String,
        environment: EnvironmentId,
    ) -> Rc<Self> {
        // The moment this window came, which a turn's start is held to.
        let _ = launched_ms();
        // Session controls are all AdwComboRows in boxed lists — labeled,
        // ellipsizing, native. The static group (agent, approvals) never
        // rebuilds; the agent-provided group below does, per session.
        let agents = builtin_agents();
        let names: Vec<String> = agents.iter().map(|a| a.display_name.clone()).collect();
        let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let agent_picker = adw::ComboRow::builder()
            .title("Agent")
            .model(&gtk::StringList::new(&name_refs))
            .build();
        // Named for what it DOES, which is not review. Claude Code's auto
        // mode — the shipped default, and this chat's — has a second model
        // review each action instead of the user; this switch answers yes
        // to whatever that reviewer escalated, which is the one thing that
        // turns review back into rubber-stamping. It read as "Auto-approve"
        // beside a mode called "Auto", so it looked like the same feature
        // (David, 2026-09-09: "what I want is … another agent reviewing
        // the requests, not 100% rubber-stamping").
        let approval_picker = adw::SwitchRow::builder()
            .title("Skip all prompts")
            .subtitle(
                "Answer yes to every request the permission mode escalates — including \
                 what auto mode's reviewer stopped on",
            )
            .build();
        // The coordinator's watchdog, and OFF unless asked for (David,
        // 2026-09-09: "disable it by default"). When the IDE wakes this
        // chat about a review or a filing it can watch for an answer and
        // respawn the agent if none comes — which is a heavy thing to do
        // unbidden: it kills the process mid-turn and re-renders the
        // conversation, and the chat it does that to is the one the USER
        // talks to. With this off the wake-up is still sent; nothing
        // watches the clock afterwards.
        //
        // Only on the primary's chat. It is the only one the IDE wakes
        // (`coordinator::wake_for`), so on any other chat this switch would
        // be a control for something that never happens.
        let restart_picker = adw::SwitchRow::builder()
            .title("Restart when silent")
            .subtitle(
                "If a wake-up goes unanswered for ten minutes, respawn the agent and ask again",
            )
            .visible(environment.is_primary())
            .build();
        let session_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .margin_top(12)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(6)
            .build();
        let new_session_row = adw::ButtonRow::builder()
            .title("New Session")
            .start_icon_name("view-refresh-symbolic")
            .build();
        // The custom endpoint's settings, for the one agent that spends on
        // it — a group of its own below this list, shown on that agent
        // only (`sync_upstream_mark`): on plain Claude Code it would be a
        // setting for a thing this chat is not doing.
        let custom_form = CustomForm::new();
        // ...and the account's credential, for the other agent: shown on
        // plain Claude Code, hidden on the custom one, whose turns never
        // carry it.
        let credential_form = CredentialForm::new();
        // The designation. A switch, because the role is a state one chat
        // is in and any chat can be moved into — and one per workspace, so
        // turning it on here turns it off wherever it was.
        //
        // The primary's chat cannot hold it, and the switch says so rather
        // than failing later: orchestration tools are served on an
        // environment's MCP socket, and the primary's is the hub. There is
        // nothing to create in the same gesture any more — a chat lives in
        // the environment it was opened in, and the way to another world is
        // the environment panel's own New Environment.
        session_list.append(&agent_picker);
        session_list.append(&approval_picker);
        session_list.append(&restart_picker);
        session_list.append(&new_session_row);
        // The questions this PROJECT has settled — the "don't ask again"s,
        // which are not this chat's and say so in every row's subtitle.
        // They are listed here because this is the only settings surface a
        // chat has, and a standing answer with nowhere to see or revoke it
        // is a trap rather than a convenience (i-0025).
        //
        // Hidden entirely while there are none: an empty boxed list under
        // a heading is a feature announcing itself to a user who has never
        // used it. `refresh_standing` fills and reveals it.
        let standing_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        standing_list.set_widget_name("standing-answers");
        let standing_group = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(6)
            .visible(false)
            .build();
        {
            // A heading, because the rows below it are the one thing in
            // this shade that is not about this chat — and a list of tool
            // names under the session controls would otherwise read as
            // more of them.
            // The same heading the agent's own control groups wear
            // (`append_radio_group`), because this is another group in the
            // same shade and a second style for one thing is how the first
            // one drifts.
            let heading = gtk::Label::builder()
                .label("Standing answers")
                .css_classes(["dim-label", "caption-heading"])
                .xalign(0.0)
                .margin_start(SHADE_INSET)
                .margin_top(12)
                .build();
            let scope = gtk::Label::builder()
                .label("Questions this project has settled — in force in every environment")
                .css_classes(["caption", "dim-label"])
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .max_width_chars(40)
                .xalign(0.0)
                .margin_start(8)
                .margin_bottom(6)
                .build();
            standing_group.append(&heading);
            standing_group.append(&scope);
            standing_group.append(&standing_list);
        }

        // One status line, updated in place — connection plumbing never
        // accumulates in the transcript.
        let status_label = gtk::Label::builder()
            .xalign(0.0)
            // Centred against the tabs. It carried a 4px bottom margin and
            // nothing on top, which pushed its whole box up and left the
            // text riding above the tab row it sits beside.
            .valign(gtk::Align::Center)
            .css_classes(["dim-label", "caption"])
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .margin_start(8)
            .build()
            .full_text_on_hover();

        let controls = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(6)
            .build();

        let auth_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        auth_box.set_margin_start(12);
        auth_box.set_margin_end(12);
        auth_box.set_visible(false);

        // The transcript: GTK's own virtualized list over the conversation's
        // rows (`chat/model.rs`), each drawn from its data when the list
        // shows it (David, 2026-10-19: "When I scroll back and have messages
        // loading, it's honestly a mess. Is there a robust foundation we
        // could put these chats on?"). When empty, a native placeholder
        // invites the first prompt instead of blank space.
        let store = gtk::gio::ListStore::new::<glib::BoxedAnyObject>();
        let list = gtk::ListView::builder()
            .model(&gtk::NoSelection::new(Some(store.clone())))
            .css_classes(["background", "transcript"])
            .build();
        // The room under the last row: the list's last item, always.
        let foot = gtk::Box::builder().height_request(TRANSCRIPT_FOOT).build();
        store.append(&glib::BoxedAnyObject::new(Item::Widget(
            foot.clone().upcast(),
        )));
        // Under the placeholder's logo when a restore fell through: the
        // fresh chat was forced, not chosen. A transcript row would hide
        // the placeholder and strand tiny text in empty space; this keeps
        // the normal new-conversation view.
        let restore_notice = gtk::Label::builder()
            .label("Couldn't restore the previous conversation — this is a fresh chat")
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .max_width_chars(40)
            .justify(gtk::Justification::Center)
            .css_classes(["warning"])
            .visible(false)
            .build();
        let placeholder;
        {
            // Says what this chat can reach, which is the one thing a new
            // chat's blank page should answer. No exclamation, no invented
            // personality, no list of suggested prompts — the composer is
            // right below and the shortcuts are already on screen.
            // The title is filled in from the agent actually selected —
            // it said "Ask Claude Code" over a Gemini session.
            placeholder = adw::StatusPage::builder()
                .icon_name("chat-message-new-symbolic")
                .description("It can read and edit this project, and run commands in it.")
                .css_classes(["compact"])
                .build();
            // One shortcut per line, keys aligned against effects, with
            // real keycaps (ShortcutLabel renders native key symbols).
            let keys = gtk::Grid::builder()
                .row_spacing(8)
                .column_spacing(12)
                .halign(gtk::Align::Center)
                .build();
            for (row, accel, effect) in [(0, "Return", "send"), (1, "<Shift>Return", "new line")] {
                let shortcut = gtk::ShortcutLabel::new(accel);
                shortcut.set_halign(gtk::Align::End);
                keys.attach(&shortcut, 0, row, 1, 1);
                let label = gtk::Label::builder()
                    .label(effect)
                    .xalign(0.0)
                    .css_classes(["dim-label"])
                    .build();
                keys.attach(&label, 1, row, 1, 1);
            }
            let body = gtk::Box::new(gtk::Orientation::Vertical, 16);
            body.append(&restore_notice);
            body.append(&keys);
            placeholder.set_child(Some(&body));
        }
        let transcript_scroller = gtk::ScrolledWindow::builder()
            .child(&list)
            .name("transcript")
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            // Measured: an empty TextView's natural height is 14px (the
            // margins alone); without vexpand it sat top-pinned inside the
            // 34px field. Fill the field instead.
            .vexpand(true)
            .build();

        // Permission requests surface inline, above the entry: a card in the
        // shape libadwaita gives every other "here is a thing, decide about
        // it" surface — a glyph that types the ask, the question in heading
        // type, one dim line of context under it, then the specifics, then
        // the buttons. The old bar was the question set in bold and two
        // buttons crammed under it, which read as a developer's dialog in the
        // one pane held to the highest bar.
        let permission_icon = gtk::Image::builder()
            .icon_name("dialog-question-symbolic")
            .pixel_size(PERMISSION_ICON)
            // Top-aligned against a title that may wrap to three lines: a
            // centred glyph beside a two-line question floats in the gap.
            .valign(gtk::Align::Start)
            .css_classes(["permission-icon"])
            .build();
        let permission_label = gtk::Label::builder()
            .wrap(true)
            .max_width_chars(40)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.0)
            .lines(3)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["heading"])
            .build()
            .full_text_on_hover();
        let permission_subtitle = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["caption", "dim-label"])
            .build()
            .full_text_on_hover();
        let permission_text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        permission_text.set_hexpand(true);
        permission_text.append(&permission_label);
        permission_text.append(&permission_subtitle);
        let permission_header = gtk::Box::new(gtk::Orientation::Horizontal, PERMISSION_ICON_GAP);
        permission_header.append(&permission_icon);
        permission_header.append(&permission_text);
        // The specifics: the command, the proposed diff, whatever text the
        // request carries. Empty for an ask whose title already says it all,
        // and an empty box takes no space, so the card closes up around it.
        // Indented to the title's column, and by ARITHMETIC rather than by a
        // number that happens to agree: the gutter is the glyph plus the gap
        // beside it, so a change to either moves the whole column together
        // instead of leaving the detail a few pixels off the title — which
        // is exactly the fault a hand-written 32 here would reintroduce.
        let permission_detail = gtk::Box::new(gtk::Orientation::Vertical, 8);
        permission_detail.set_margin_start(PERMISSION_ICON + PERMISSION_ICON_GAP);
        // The answers, built per request from the ones the agent actually
        // offered (`handle_event`). Not a fixed Allow/Deny pair: an agent
        // that offers yes, yes-and-don't-ask-again, and no had the middle
        // one dropped on the floor here, so the only answer that stops the
        // asking was never on screen (i-0025). A permission's answers are
        // a column of radios and Answer now (`build_permission_answers`),
        // which is one child here filling the line; what follows is the
        // question card's Skip and Answer, which still sit in this box.
        //
        // A WRAP box, not a row. The pane's minimum is 320px and an
        // agent's own wording for a standing answer is a sentence
        // ("Allow, don't ask again"), so three of these do not fit
        // side by side and nothing sensible can be cut from them. The
        // layout gives way — the standing answers drop to their own line —
        // rather than the meaning giving way to a disclosure arrow. A
        // standing answer hidden behind one would be dropped a second
        // time, more politely.
        //
        // GNOME's order, end-aligned, so the affirmative stays rightmost
        // and a wrapped line does not start where a title would. Nothing
        // here takes focus when the card appears and nothing is bound to a
        // key: approving is a deliberate act, and Dispatch's Escape stays
        // in its own box (compose.rs).
        //
        // Every line FILLED, not end-aligned: three answers that did not
        // fit side by side wrapped one per line at three different widths,
        // each pushed to the right edge — a staircase whose widest step
        // was the least important answer (David, 2026-09-23: "This layout
        // is awful"). Filled, a row that fits is shared out, and a stack
        // is a column of equal buttons, the way an AdwAlertDialog stacks
        // its responses when they do not fit.
        let permission_answers = adw::WrapBox::builder()
            .child_spacing(8)
            .line_spacing(8)
            .justify(adw::JustifyMode::Fill)
            .justify_last_line(true)
            .build();
        permission_answers.set_widget_name("permission-answers");
        // What a standing answer would bind, said BEFORE it is given.
        // "Don't ask again" is worth nothing if the user cannot tell
        // whether "again" means this conversation or this project, and
        // which one it is depends on the call (`permission_scope_note`).
        let permission_scope = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.0)
            .visible(false)
            .css_classes(["caption", "dim-label"])
            .build();
        permission_scope.set_widget_name("permission-scope");
        let permission_buttons = gtk::Box::new(gtk::Orientation::Vertical, 4);
        permission_buttons.append(&permission_answers);
        permission_buttons.append(&permission_scope);
        // A group, not a stack of loose labels: a screen reader announces the
        // card as one thing, and the question is its name (set per request).
        let permission_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .accessible_role(gtk::AccessibleRole::Group)
            .build();
        permission_box.set_margin_top(6);
        permission_box.set_margin_bottom(6);
        // The column every bar below the transcript stands in. This card
        // used to state its own 6, which left its edge two pixels off the
        // transcript's rows above it and six off the composer below — and a
        // near-miss is the thing the eye actually picks up.
        permission_box.set_margin_start(PANE_BAR_INSET);
        permission_box.set_margin_end(PANE_BAR_INSET);
        permission_box.add_css_class("card");
        permission_box.add_css_class("permission-card");
        permission_box.set_widget_name("permission-bar");
        permission_box.append(&permission_header);
        permission_box.append(&permission_detail);
        permission_box.append(&permission_buttons);
        // Slide, don't blink: the card pushes the composer down, and a
        // question that appears instantly under a moving cursor is how a
        // click lands on a button nobody read.
        // The agent's suggested replies: a card of choices under its last
        // message, in the column the permission card uses, drawn as the
        // question card draws its options (`show_replies`).
        let replies_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .margin_start(PANE_BAR_INSET)
            .margin_end(PANE_BAR_INSET)
            .margin_top(4)
            .margin_bottom(6)
            .css_classes(["card", "permission-card"])
            .build();
        replies_box.set_widget_name("suggested-replies");
        let replies_bar = gtk::Revealer::builder()
            .child(&replies_box)
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .transition_duration(150)
            .reveal_child(false)
            .build();
        let permission_bar = gtk::Revealer::builder()
            .child(&permission_box)
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .transition_duration(200)
            .build();

        // The environment's container is not running, and sending is what
        // starts it. A line, not a dialog: there is no question to answer —
        // the user already knows what they want to do, and a modal between
        // them and their own send would be asking permission to obey.
        // The whole width the bar has, wrapping only when the column is
        // narrower than the sentence: a cap of forty characters broke
        // "your message sends when it is up" in two with room to spare
        // (David, 2026-09-23: "Weird wrapping").
        let revive_label = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .css_classes(["caption", "dim-label"])
            .build();
        let revive_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .margin_start(PANE_BAR_INSET)
            .margin_end(PANE_BAR_INSET)
            .margin_top(2)
            .margin_bottom(2)
            .build();
        {
            let icon = gtk::Image::from_icon_name("system-shutdown-symbolic");
            icon.add_css_class("dim-label");
            icon.set_pixel_size(12);
            icon.set_valign(gtk::Align::Start);
            revive_box.append(&icon);
            // Centred on the text's FIRST line, measured (textline.rs):
            // top-aligned it sat above the line, since a caption's line
            // box is taller than twelve pixels, and centred on the whole
            // label it would drop when the sentence wraps (David,
            // 2026-09-23: "Alignment is off").
            let align = {
                let icon = icon.clone();
                let label = revive_label.clone();
                move || {
                    let icon = icon.clone();
                    let label = label.clone();
                    glib::idle_add_local_once(move || {
                        if let Some(mid) = crate::textline::first_line_mid(label.upcast_ref()) {
                            let top = (mid - 6).max(0);
                            if icon.margin_top() != top {
                                icon.set_margin_top(top);
                            }
                        }
                    });
                }
            };
            {
                let align = align.clone();
                revive_label.connect_map(move |_| align());
            }
            revive_label.connect_label_notify(move |_| align());
        }
        revive_box.append(&revive_label);
        let revive_bar = gtk::Revealer::builder()
            .child(&revive_box)
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .transition_duration(150)
            .build();

        // The composer: ONE bordered card (Claude Code's shape, Adwaita's
        // skin) — chips on top, the text line, then a toolbar row inside
        // the card: attach + usage on the left, stop/send on the right.
        // A GtkSourceView, not a plain TextView — it subclasses TextView, so
        // every property below is unchanged, and it brings GtkSourceCompletion
        // with it. That framework owns the slash-command popup: navigation,
        // filtering, scrolling, sizing and cursor-relative placement, none of
        // which is ours to hand-roll.

        // Starts out with nothing to send, so it starts insensitive and
        // WITHOUT the accent class — a disabled suggested-action button is
        // still a faded blue, and "nothing to send" should read as plain
        // grey. `sync_send` owns both from here on.
        // `pill-action` here and on the two beside it: the row is three
        // actions, and actions in this region are pills (the scale is
        // stated in main.rs).
        // Small and quiet, like the attach button beside it: Stop and
        // Send are both live at once, and the row should read as one
        // affordance (Send) with two small controls, not three buttons
        // fighting for width. Round, not square — see `send`.
        // Its face in a stack, the icon at rest: a hold puts the filling
        // ring in its place (`holdbutton`).
        let stop_faces = gtk::Stack::builder()
            .hhomogeneous(true)
            .vhomogeneous(true)
            .transition_type(gtk::StackTransitionType::None)
            .build();
        stop_faces.add_named(
            &gtk::Image::from_icon_name("media-playback-stop-symbolic"),
            Some("icon"),
        );
        stop_faces.set_visible_child_name("icon");
        let stop_button = gtk::Button::builder()
            .child(&stop_faces)
            .tooltip_text(
                "Stop this turn\nCtrl+click, or hold for two seconds: stop, and drop the \
                 messages waiting behind it",
            )
            .css_classes(["pill-action"])
            .visible(false)
            .build();

        // Context-window fill, graphically; the numbers live in the
        // tooltip. `crate::gauge`'s bar in its neutral fill
        // (`gauge::set_level`): a full window is compacted and the
        // conversation goes on, so it wears no traffic light; the plan's
        // beside it is the pool that runs out.
        let usage_bar = crate::gauge::new();
        // ...and beside it the other pool this conversation runs down: the
        // account's subscription window, which used to sit in the backlog
        // panel's header, a flank away from the only other meter in the app
        // (David, 2026-09-10: "This should not be the indicator above
        // backlog. It should be in the chat area near the context window
        // indicator").
        //
        // **The two gauges are deliberately told apart, and the mark is a
        // word.** Identical bars side by side read as one measurement cut
        // in half, and what separates these is not what they measure —
        // both are a pool filling up, which is why they are the same widget
        // — but WHOSE pool: the bare one is this conversation's context,
        // the pane it sits in being the conversation, and so needing no
        // label to say whose; the marked one is the account's, the single
        // allowance every environment here and your own Claude use draw on.
        // Order says it a second time: scope grows rightwards, away from
        // the conversation. And the word sits BETWEEN the two bars, so it
        // separates them as well as naming one.
        //
        // A word rather than a glyph, which was tried first and is the
        // obvious move in a row of icons. There was no glyph left to say
        // this with. `taste-utilization-symbolic` is at the other end of
        // this very row, on the tab whose face explains BOTH meters, so
        // beside one of them it would misattribute the face; and
        // `taste-human-symbolic` — the app's "yours", worn by the Personal
        // row and every prompt card — came out a hundred pixels from the
        // coordinator's two-person mark on this same row, where one person
        // beside two reads as a pair of roles rather than as an account.
        // "Plan" is what the API and the subscription call this allowance;
        // the Utilization tab's own heading says "Subscription", which is
        // the same thing at four times the width in a row that has none.
        let quota_bar = crate::gauge::new();
        // Never ellipsized, for the reason the identity label beside it is
        // not: a box shortens every ellipsizing child in proportion, and a
        // four-letter word shortened is "P…". The status label is this
        // row's slack and can give the width up.
        let quota_label = gtk::Label::builder()
            .label("Plan")
            .css_classes(["caption", "dim-label"])
            .build();
        // ...and, when the user named the credential this project is
        // provisioned with, WHOSE plan it is: a person with a work account
        // and a personal one has two of these pools and one machine, and
        // the honest place to say which is in force is beside the gauge
        // that measures it (i-0036).
        //
        // **It REPLACES "Plan" rather than joining it**, exactly as
        // "Custom" below replaces both. This slot holds one caption, and
        // its three states are the three true answers to "whose pool is
        // this": the account's ("Plan"), a named account of yours
        // ("work"), and not the account at all ("Custom"). "Plan · work"
        // was tried first and measured: at 1440x900 with the divider where
        // it sits by default the chat pane is about 410 wide, which is not
        // two captions wide, so the frame read "Plan · wo…" — the common
        // case, not a stress case. One caption in the slot already
        // budgeted for it costs the row nothing and says the more specific
        // of the two things.
        //
        // Ellipsizing, alone on this row, because this is the one caption
        // here whose width nobody chose: the text is the user's, so an
        // un-ellipsized one would push the row's measured minimum up by
        // however much a person typed. A label longer than the slot is cut
        // before either gauge is, and the whole of it is one hover away in
        // the box's tooltip.
        //
        // Nothing at all when the file carries no label — "Plan" stays,
        // rather than the credential's kind. "API key" is a fact about
        // which header carries the token, not about whose account it is,
        // so it would answer a question nobody asked. The label exists to
        // tell two identities apart, and a user with one has nothing to
        // tell apart.
        let quota_identity = gtk::Label::builder()
            .css_classes(["caption", "dim-label"])
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(12)
            .visible(false)
            .build();
        let quota_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        quota_box.append(&quota_label);
        quota_box.append(&quota_identity);
        quota_box.append(&quota_bar);
        // ...and the third state of that slot: this chat is not on
        // Anthropic at all. A turn against the custom endpoint must
        // not look like a turn against the API, and the account's gauge is
        // exactly the thing that would make it look like one — so on
        // "Claude Code (Custom)" the marked gauge goes and nothing takes
        // its place, because the identity at the row's start already says
        // which agent this is (`sync_upstream_mark`).
        //
        // Proximity does the grouping, because at the row's own 6 every gap
        // here is the same gap and "Claude Code ▰ Plan ▰" reads as two
        // label-and-value pairs — the agent's name claiming the context
        // bar. So: 12 from the identity, 12 between the two gauges, and 6
        // inside the marked pair, which is the only binding that should be
        // tight. The numbers are the row's own doubled and undoubled, not a
        // third measurement.
        //
        // What this costs, measured rather than guessed (the geometry dump
        // says `chat-strip` min=378, 390 with its margins, where it was 303
        // with one gauge): the row's minimum is now above the chat column's
        // 320 floor, so a divider dragged all the way in clips the row from
        // the right rather than folding it. That is this column's stated
        // contract — content never widens the pane, it is cut at the edge
        // (`chat_column`) — and the ladder is untouched, since the column
        // answers 320/420 whatever is inside it. The status label gives its
        // width up first, and there is nothing here that could ellipsize
        // instead without reviving "Clau… Code".
        let usage_box = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        usage_box.set_margin_start(6);
        usage_box.append(&usage_bar);
        // On "Claude Code (Custom)" the gauge is hidden and nothing
        // takes its place: the identity beside it already says "Custom",
        // and the subscription is a pool that chat is not drawing on
        // (`sync_upstream_mark`).
        usage_box.append(&quota_box);

        // Plain and honest: a multiline box, then two buttons below —
        // Context (~20%) and Send (~80%, swapping to Stop while working).
        // The composer (composer.rs): chips, field and action row, shared
        // with the backlog. The chat adds its Stop button and names the pill.
        let composer = crate::composer::Composer::new(&workspace, "Send", &[]);
        composer.primary.set_tooltip_text(Some(SEND_TOOLTIP));
        let entry = composer.entry.clone();
        let send = composer.primary.clone();
        let entry_scroller = composer.widget.clone();
        entry_scroller.set_margin_start(PANE_BAR_INSET);
        entry_scroller.set_margin_end(PANE_BAR_INSET);
        entry_scroller.set_margin_top(6);
        entry_scroller.set_margin_bottom(8);
        // Hidden: the box you type into is the universal composer under
        // the chat (compose.rs), one for the whole window, and it sends
        // through `send_from`. The pane's own field stays built because
        // the slash-command completion and the drop target hang off it;
        // nobody sees it.
        entry_scroller.set_visible(false);

        // Slash-command completion popover, anchored to the composer.
        let command_provider = crate::command_completion::CommandProvider::default();
        sourceview5::prelude::ViewExt::completion(&entry).add_provider(&command_provider);

        let entry_row = entry_scroller.clone();

        // The working line. It says what the turn is actually doing when the
        // agent has told us — "Working…" over a running `cargo test` is a
        // spinner pretending to be information — and it goes away entirely
        // while a permission card is up, because nothing is working then:
        // the turn is stopped, waiting on the person reading it.
        let busy_spinner = crate::spinner::Spinner::new(16);
        let busy_label = gtk::Label::builder()
            .label(BUSY_IDLE)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["dim-label", "caption"])
            .build()
            .full_text_on_hover();
        // The spinner stands in the rail's column and the words on the
        // steps' own, so the working line reads as the turn's next step.
        busy_spinner.set_size_request(RAIL_WIDTH, -1);
        let busy_row = gtk::Box::new(gtk::Orientation::Horizontal, RAIL_GAP);
        busy_row.set_margin_start(PANE_BAR_INSET);
        busy_row.set_margin_end(PANE_BAR_INSET);
        busy_row.set_margin_top(6);
        busy_row.set_margin_bottom(4);
        busy_row.append(&*busy_spinner);
        // The label takes the row's slack, so Stop sits at the row's right
        // edge whatever the line says, and not at the end of the sentence
        // (David, 2026-09-16: "This stop button should be right-aligned").
        busy_label.set_hexpand(true);
        busy_label.set_xalign(0.0);
        busy_row.append(&busy_label);
        // Stop rides the working row now that the pane has no composer row
        // of its own: it is about the turn, and the working row is the
        // turn's line.
        stop_button.set_halign(gtk::Align::End);
        busy_row.append(&stop_button);
        busy_row.set_visible(false);

        // No width request here: the pane's width is the chat column's
        // (`chat_column::MIN_WIDTH`), stated once where the column meets
        // the layout, and nothing inside states another.
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        // Session options live in a shade that takes the whole vertical
        // area when open — the transcript never competes with them.
        // Chat | Settings as real tabs (a grouped toggle pair); the
        // transcript stays allocated underneath (overlay, not a stack —
        // hidden stack pages mis-measure ListBox rows).
        let chat_tab = gtk::ToggleButton::builder()
            .icon_name("taste-chat-symbolic")
            .tooltip_text("Chat")
            .css_classes(["flat"])
            .active(true)
            .build();
        // Badged with the agent link's state (`sync_link_badge`): green
        // while a session is up, amber while it is not — broken,
        // connecting, or unconfigured. The header used to carry a status
        // line for that ("ready · restored", "disconnected — send a
        // message to try again"), which was the row's ugliest tenant
        // (David, 2026-09-16: "Drop the whole 'ready - restored' thing up
        // here, which is ugly … If the connection to the chat agent is
        // good, put a green badge on the gear tab. If it's broken or
        // unconfigured, yellow. That's all I care about"). The words are
        // still there, as the gear's tooltip.
        let options_toggle = gtk::ToggleButton::builder()
            .icon_name("taste-agent-link-warn-symbolic")
            .tooltip_text("Settings — not connected")
            .css_classes(["flat"])
            .build();
        options_toggle.set_group(Some(&chat_tab));
        // Utilization: how close this session is to running out of room.
        // A meter, drawn in-tree: the stock system-monitor symbolic is a
        // rounded rectangle with a wave in it, and beside
        // `taste-chat-symbolic` it read as a second, dimmer speech bubble.
        // Ascending bars say "level" at a glance, which is the whole
        // question this tab answers.
        //
        // The glyph is **never tinted**. It used to be — green when there
        // was room, amber, then red — and a green glyph is a colour spent
        // saying "nothing is wrong", beside two neighbours saying nothing
        // at all. Severity is a traffic dot instead, the same 8px badge the
        // environment rows use, which is the vocabulary this window already
        // has for it (David: "use traffic light badges matching the other
        // ones we already use"). Fine wears no dot: an exception mark that
        // is always on is not a mark, and the neutral glyph already says
        // there is nothing to report.
        let usage_tab = gtk::ToggleButton::builder()
            .icon_name("taste-utilization-symbolic")
            .tooltip_text("Utilization")
            .css_classes(["flat"])
            .build();
        usage_tab.set_group(Some(&chat_tab));
        // Subagents: the ones this conversation's agent has running or has
        // run (`agents_tab`). Beside Chat, because it is about the same
        // conversation's work, and badged as the others are — a green dot,
        // the environment rows' "up", while any of them runs.
        let agents_tab = gtk::ToggleButton::builder()
            .icon_name(agents_tab::AGENTS_ICON)
            .tooltip_text("Subagents")
            .css_classes(["flat"])
            .build();
        agents_tab.set_group(Some(&chat_tab));
        let agents = agents_tab::AgentsTab::new();
        // NOT `.linked`. Linking is for a group that wears a frame: it
        // rounds the outer corners and squares off every seam inside, so
        // with three FLAT toggles there was no frame to round and the
        // checked one drew as a hard-cornered square — a different shape
        // depending on which of the three was selected, since the ends
        // kept a radius on their outer side and the middle kept none. It
        // also made the icons sit at uneven intervals. Three flat toggles
        // in a plain box each get the theme's own rounded check state,
        // which is what a view switcher looks like on this platform.
        let tab_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .build();
        tab_box.append(&chat_tab);
        tab_box.append(&agents_tab);
        tab_box.append(&usage_tab);
        tab_box.append(&options_toggle);
        let top_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        // ...and as TALL as those strips, which is the other half of
        // sitting on one line with them (David, 2026-09-08: "match these
        // heights for the tab sets"). The horizontal match was made and
        // the vertical one was not, so the chat's row was 34 against the
        // editor's and the console's 47 and the band across the window
        // stepped down at the chat's edge. The number is `AdwTabBar`'s own
        // height in this theme, measured in the geometry dump the same way
        // the 6 was; a theme that changes it shows up as a step in that
        // band again.
        top_bar.add_css_class("chat-strip");
        // 6, because that is where `AdwTabBar` puts its first tab in the
        // editor's and the console's strips (measured in the geometry
        // dump), and this row sits on the same y as both: three rounded
        // rectangles along one line, two starting 6 in and one 8, is the
        // kind of two pixels an eye catches without knowing what it
        // caught. Not the pane's 12: this row is a strip, and it is the
        // strips it is judged against.
        top_bar.set_margin_start(6);
        // The END is the pane's, though: what sits there is the gauges,
        // not a rounded tab, and at 6 the Plan bar ran into the pane's
        // edge while every card and the composer below stop 12 short.
        top_bar.set_margin_end(PANE_BAR_INSET);
        top_bar.set_margin_top(4);
        top_bar.set_margin_bottom(4);
        // Connection progress: a fixed-width prefix of the status text,
        // right of the tabs. Always allocated (a stopped spinner draws
        // nothing), so neither tabs nor status shift when it runs.
        // Never ellipsized: in a squeezed header the box shortens every
        // ellipsizing child in proportion, and this one came out as
        // "Clau… Code" beside a status that still had room. The name is
        // the one thing on the row that must stay whole — or go: with four
        // tabs, it and the gauges asked for 360px of a column whose floor
        // is 320, and what the column clipped was the Plan gauge. So it
        // stands in a `shy::Shy`, drawn whole while there is room for it
        // and not at all below that, and asks for none of the row's
        // minimum (TASTE_MEASURE_MIN).
        let identity_label = gtk::Label::builder()
            .css_classes(["caption", "dim-label"])
            .build();
        // The orchestrator's mark, in the slot the tab's indicator used to
        // hold: a role marker beside the name it qualifies, quiet on
        // purpose — it says what this chat may do, not what it is doing.
        let identity_glyph = gtk::Image::builder()
            .icon_name(ORCHESTRATOR_ICON)
            .css_classes(["dim-label"])
            .pixel_size(12)
            .visible(false)
            .tooltip_text(
                "Coordinator — your own environment's chat: it keeps the backlog in \
                 order, starts environments for what is pressing, and reviews what \
                 comes back",
            )
            .build();
        let status_spinner = crate::spinner::Spinner::new(16);
        // Centred for the same reason, and so the size request is the size
        // it actually gets rather than being stretched to the row.
        status_spinner.set_valign(gtk::Align::Center);
        // Always allocated, empty or not: it is the row's slack, and the
        // identity and the gauge sit at the end of the row only while
        // something holds the middle. Hidden, it let "Claude Code" drift
        // to wherever the tabs stopped.
        top_bar.append(&tab_box);
        top_bar.append(&*status_spinner);
        // The status line is not on the row any more; the gear's badge and
        // tooltip carry it. What stays is the row's slack, so the identity
        // and the gauge keep their place at the end.
        let slack = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        slack.set_hexpand(true);
        top_bar.append(&slack);
        // Whose conversation this is. It used to be the tab's title, and
        // when the tab strip went away the fact had nowhere to live: the
        // panel says which environment the panes are aimed at, but the
        // chat still has to say that IT is that environment's — a
        // transcript with no name on it could be anyone's. Quiet, and at
        // the end of the row, because it is an identity rather than a
        // status.
        let identity = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        identity.append(&identity_glyph);
        identity.append(&identity_label);
        top_bar.append(&shy::Shy::new(&identity));
        top_bar.append(&usage_box);

        let controls_column = gtk::Box::new(gtk::Orientation::Vertical, 0);
        controls_column.append(&session_list);
        controls_column.append(&credential_form.group);
        controls_column.append(&custom_form.group);
        controls_column.append(&standing_group);
        controls_column.append(&controls);
        controls_column.append(&auth_box);
        let controls_scroller = gtk::ScrolledWindow::builder()
            .child(&controls_column)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build();

        // An OVERLAY, deliberately not a Stack: a hidden Stack page gets
        // measured at zero width, and GtkListBox rows cache that bogus
        // height — transcript rows born while the shade was open came back
        // hundreds of pixels tall. Under an overlay the transcript stays
        // allocated at real width the whole time.
        controls_scroller.add_css_class("background");
        controls_scroller.set_visible(false);
        // The pinned prompt: a clamped copy of the last user card, floating
        // at the transcript's top edge while the real card is scrolled off
        // above. Clicking it jumps back to the card. Under the options
        // shade so Settings still covers everything.
        let pinned_prompt_label = gtk::Label::builder()
            .attributes(&no_hyphens())
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .max_width_chars(40)
            .lines(3)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .xalign(0.0)
            .hexpand(true)
            .margin_top(CARD_INSET)
            .margin_bottom(CARD_INSET)
            .margin_start(CARD_INSET)
            .margin_end(CARD_INSET)
            .build()
            .full_text_on_hover();
        let pinned_prompt = gtk::Box::new(gtk::Orientation::Vertical, 0);
        pinned_prompt.set_widget_name("pinned-prompt");
        pinned_prompt.add_css_class("card");
        // Opaque, or the transcript scrolling underneath reads straight
        // through it — Adwaita's .card colour is a translucent overlay.
        pinned_prompt.add_css_class("pinned-prompt");
        pinned_prompt.set_margin_top(4);
        pinned_prompt.set_margin_bottom(4);
        // A float, not a row: it is laid over the transcript rather than
        // in it, so it does not get the row padding the bubbles it imitates
        // do — and it has to add that itself or it hangs a couple of pixels
        // outside every one of them.
        pinned_prompt.set_margin_start(ROW_OWN_SIDE + LIST_ROW_PADDING);
        pinned_prompt.set_margin_end(ROW_OWN_SIDE + LIST_ROW_PADDING);
        pinned_prompt.set_tooltip_text(Some("Jump back to this prompt"));
        // Clickable card: without a pointer cursor it reads as static text.
        pinned_prompt.set_cursor_from_name(Some("pointer"));
        pinned_prompt.append(&pinned_prompt_label);

        // The float's BAND. A card laid straight over the transcript left
        // the row it covered looking CUT: top half behind the card, bottom
        // half showing, which reads as a sliced card rather than as content
        // scrolled behind something. So the float owns a band instead of
        // hovering in one — the transcript's own background behind the card,
        // and below it a short gradient the content dissolves into on its
        // way up, which is how every floating element in GNOME hems the
        // content under it.
        //
        // The plate is the transcript's own background colour, which is
        // what makes it invisible as an object: what is seen is a card,
        // and a fade under it.
        let pinned_plate = gtk::Box::new(gtk::Orientation::Vertical, 0);
        pinned_plate.add_css_class("pinned-plate");
        pinned_plate.append(&pinned_prompt);
        let pinned_hem = gtk::Box::new(gtk::Orientation::Vertical, 0);
        pinned_hem.set_height_request(24);
        pinned_hem.add_css_class("pinned-hem");
        // The fade is a hint, not a lid: the lines under it are still half
        // readable and still selectable, so it takes no input of its own.
        pinned_hem.set_can_target(false);
        let pinned_float = gtk::Box::new(gtk::Orientation::Vertical, 0);
        pinned_float.set_valign(gtk::Align::Start);
        pinned_float.set_visible(false);
        pinned_float.append(&pinned_plate);
        pinned_float.append(&pinned_hem);

        // "New messages below": the floating jump (inset.rs) on the
        // transcript's bottom edge, over the last rows, just above the
        // composer. Taking it is what re-arms tailing, so the offer and the
        // tail latch are one gesture.
        let jump = crate::inset::Jump::new(
            crate::inset::Edge::Bottom,
            "go-bottom-symbolic",
            "Jump to latest",
            "New messages below — scroll to the newest and follow again",
        );
        let jump_banner = jump.widget.clone();
        // The item open in the editor, when its step has scrolled off:
        // the same pill on whichever edge it went past, sitting under the
        // pinned prompt at the top (David, 2026-09-07: "show an overlay
        // button just inside the functionally scrolling area … that allows
        // jumping to where that item is"). Nothing scrolls on its own.
        let open_jump_up = crate::inset::Jump::new(
            crate::inset::Edge::Top,
            "go-up-symbolic",
            "Open item",
            "Scroll up to the item that is open in the editor",
        );
        let open_jump_down = crate::inset::Jump::new(
            crate::inset::Edge::Bottom,
            "go-down-symbolic",
            "Open item",
            "Scroll down to the item that is open in the editor",
        );

        // Two questions, two lists. "How much room is left in this
        // conversation" is measured by the agent and is about this pane;
        // "how much of the plan is left" is observed by the proxy and is
        // about the account. Running them together in one boxed list read
        // as one subject, and they are not: the first is spent by
        // scrolling, the second by everyone at once.
        let usage_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let plan_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let section = |text: &str, first: bool| {
            gtk::Label::builder()
                .label(text)
                .css_classes(["heading"])
                .xalign(0.0)
                .margin_bottom(6)
                .margin_top(if first { 0 } else { 18 })
                .build()
        };
        let usage_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .margin_top(12)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(12)
            .build();
        // The subscription heading carries the age of what is under it.
        // A footnote at the bottom of the list is a thing a reader gets
        // to after believing the percentages; in the heading, "as of four
        // minutes ago" is read before them.
        let plan_heading = section("Subscription", false);
        usage_box.append(&section("This conversation", true));
        usage_box.append(&usage_list);
        usage_box.append(&plan_heading);
        usage_box.append(&plan_list);
        let usage_panel = gtk::ScrolledWindow::builder()
            .child(&usage_box)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build();
        // Opaque over the transcript, exactly as the settings shade is.
        usage_panel.add_css_class("background");
        usage_panel.set_visible(false);

        let options_overlay = gtk::Overlay::new();
        options_overlay.set_vexpand(true);
        // The empty chat's page until there is a row, then the transcript.
        let transcript_stack = gtk::Stack::new();
        transcript_stack.add_named(&placeholder, Some("empty"));
        // ...or, while the agent is on its way, the page that says so: the
        // empty page's own shape (a compact status page), its glyph a
        // spinner, so the one becoming the other moves nothing but the
        // words. No stack transition: a restore clears the rows and puts
        // them back within one dispatch, and a crossfade started there
        // would flash this page over the conversation it is drawing.
        let loading_page = adw::StatusPage::builder().css_classes(["compact"]).build();
        loading_page.set_paintable(Some(&adw::SpinnerPaintable::new(Some(&loading_page))));
        transcript_stack.add_named(&loading_page, Some("loading"));
        let stick_to_bottom = Rc::new(Cell::new(true));
        let reader_scrolled: Rc<Cell<Option<std::time::Instant>>> = Rc::new(Cell::new(None));
        let row_bar = {
            let (stick, reader) = (stick_to_bottom.clone(), reader_scrolled.clone());
            let on_reader: Rc<dyn Fn()> = Rc::new(move || {
                reader.set(Some(std::time::Instant::now()));
                stick.set(false);
            });
            let (stick, end_list, scroller) = (
                stick_to_bottom.clone(),
                list.clone(),
                transcript_scroller.clone(),
            );
            let to_end: Rc<dyn Fn()> = Rc::new(move || {
                stick.set(true);
                pin_to_end(&end_list, &scroller.vadjustment());
            });
            rowbar::RowBar::new(&transcript_scroller, &list, on_reader, to_end)
        };
        transcript_stack.add_named(&row_bar.widget, Some("list"));
        transcript_stack.set_visible_child_name("empty");
        options_overlay.set_child(Some(&transcript_stack));
        options_overlay.add_overlay(&pinned_float);
        // The jumps float over the transcript and under the shades.
        options_overlay.add_overlay(&jump.widget);
        options_overlay.add_overlay(&open_jump_up.widget);
        options_overlay.add_overlay(&open_jump_down.widget);
        options_overlay.add_overlay(&agents.panel);
        options_overlay.add_overlay(&usage_panel);
        options_overlay.add_overlay(&controls_scroller);

        widget.append(&top_bar);
        widget.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        widget.append(&options_overlay);
        widget.append(&busy_row);
        widget.append(&replies_bar);
        widget.append(&permission_bar);
        // Directly above the composer, below the permission card: it is a
        // fact about the send the user is about to make, so it sits as
        // close to the send as anything gets. A permission question
        // outranks it — that one is blocking.
        widget.append(&revive_bar);
        widget.append(&entry_row);

        let pane = Rc::new(Self {
            widget,
            workspace,
            list,
            store,
            foot_room: Cell::new(TRANSCRIPT_FOOT),
            foot,
            model: RefCell::new(model::Model::default()),
            bound: RefCell::new(HashMap::new()),
            lit: RefCell::new(None),
            transcript_stack,
            row_bar,
            transcript_scroller,
            pinned_float: pinned_float.clone(),
            pinned_prompt_label,
            last_prompt: RefCell::new(None),
            entry: entry.clone(),
            agent_picker,
            approval_picker,
            restart_picker,
            controls,
            auth_box,
            options_panel: controls_scroller.clone(),
            options_toggle: options_toggle.clone(),
            options_for_auth: Cell::new(false),
            chat_tab: chat_tab.clone(),
            tab_box: tab_box.clone(),
            options_overlay: options_overlay.clone(),
            grafted: Cell::new(false),
            on_usage_severity: RefCell::new(None),
            on_link_state: RefCell::new(None),
            agents_tab: agents_tab.clone(),
            agents,
            on_agents_badge: RefCell::new(None),
            on_show_transcript: RefCell::new(None),
            on_show_agents: RefCell::new(None),
            identity_label: identity_label.clone(),
            identity_glyph: identity_glyph.clone(),
            permission_bar,
            replies_bar,
            replies_box,
            pending_replies: RefCell::new(Vec::new()),
            replies_wait: RefCell::new(None),
            held_rebuild_report: RefCell::new(None),
            replies_several: Cell::new(false),
            revive_bar,
            revive_label,
            revive_queue: RefCell::new(std::collections::VecDeque::new()),
            keyed_notes: RefCell::new(HashMap::new()),
            permission_answers: permission_answers.clone(),
            permission_scope,
            standing_group: standing_group.clone(),
            standing_list: standing_list.clone(),
            permission_icon,
            permission_label,
            permission_subtitle,
            status_label,
            status_spinner: status_spinner.clone(),
            busy_row: busy_row.clone(),
            busy_label,
            busy_spinner,
            permission_detail,
            on_open_document: RefCell::new(None),
            on_focus_composer: RefCell::new(None),
            on_hosted: RefCell::new(None),
            client: RefCell::new(None),
            probe_posed_choices: Cell::new(false),
            probe_builds: RefCell::new(None),
            pending_permission: RefCell::new(None),
            permission_queue: RefCell::new(std::collections::VecDeque::new()),
            pending_questions: RefCell::new(None),
            question_queue: RefCell::new(std::collections::VecDeque::new()),
            composer: composer.clone(),
            send_button: send.clone(),
            stop_button: stop_button.clone(),
            stop_hold: RefCell::new(None),
            usage_bar,
            quota_box: quota_box.clone(),
            quota_label: quota_label.clone(),
            quota_identity: quota_identity.clone(),
            probe_identity: RefCell::new(None),
            custom_form,
            credential_form,
            quota_bar,
            quota_fade: RefCell::new(None),
            usage_tab: usage_tab.clone(),
            usage_panel: usage_panel.clone(),
            usage_list,
            plan_list,
            plan_heading,
            pool: RefCell::new(crate::fleet::PoolFacts::default()),
            context_used: Cell::new(0),
            session_usage: RefCell::new(None),
            session_cost: RefCell::new(None),
            context_limit: Cell::new(200_000),
            activity: RefCell::new(BUSY_IDLE.to_string()),
            last_word: Cell::new(None),
            quiet_tick: RefCell::new(None),
            weak_self: RefCell::new(std::rc::Weak::new()),
            stick_to_bottom,
            jump_banner: jump_banner.clone(),
            pinned_plate: pinned_plate.clone(),
            open_jump_up: open_jump_up.clone(),
            open_jump_down: open_jump_down.clone(),
            scroll_pending: Rc::new(Cell::new(false)),
            reader_scrolled,
            mode_sync: RefCell::new(None),
            controls_signature: RefCell::new(None),
            config_options: RefCell::new(Vec::new()),
            last_modes: RefCell::new(None),
            syncing: Cell::new(false),
            environments,
            bridge_command,
            environment,
            command_provider,
            client_generation: Cell::new(0),
            session_info: RefCell::new(None),
            persisted_session: RefCell::new(None),
            pending_restore: RefCell::new(None),
            model_value: RefCell::new(None),
            model_command: Cell::new(false),
            permission_mode: RefCell::new(None),
            config_values: RefCell::new(Default::default()),
            mode_config: RefCell::new(None),
            selected: Cell::new(false),
            notify_key: next_notify_key(),
            busy: Cell::new(false),
            on_persist: RefCell::new(None),
            on_busy: RefCell::new(None),
            restore_notice,
            placeholder,
            loading_page,
            loading: RefCell::new(None),
            loading_line_shown: Cell::new(false),
            probe_loading: RefCell::new(None),
            reconnect_due: Cell::new(false),
            after_pause: RefCell::new(None),
            channel_failed: Cell::new(false),
            session_has_content: Cell::new(false),
            guidance_seen: Cell::new(0),
            clear_on_replay: Cell::new(false),
            replaying: Cell::new(false),
            stash_replayed: Cell::new(false),
            snapshotting: Rc::new(Cell::new(false)),
            archive_buffer: RefCell::new(Vec::new()),
            recorded_seq: RefCell::new(None),
            drawing_history: Cell::new(false),
            history_ahead: RefCell::new(None),
            from_record: Cell::new(false),
            holding: RefCell::new(None),
            archive_io: RefCell::new(None),
            after_history: Cell::new(false),
            reattaching: Cell::new(None),
            reattach_heard: Cell::new(None),
            reattach_began: Cell::new(None),
            away_turn: Cell::new(None),
            away_from: Cell::new(None),
            steering_posed: Cell::new(false),
            kept_waiting: RefCell::new(Vec::new()),
            kept_written: RefCell::new(None),
            asking_kept: Cell::new(None),
            stash_session: RefCell::new(None),
            replay_record: RefCell::new(Vec::new()),
            needs_auth: Cell::new(false),
            reconnect_attempts: Cell::new(0),
            mode_revert: RefCell::new(None),
            pending_prompts: RefCell::new(std::collections::VecDeque::new()),
            nudged_prompt: RefCell::new(None),
            expedited: RefCell::new(None),
            card_holds: RefCell::new(HashMap::new()),
            capture: RefCell::new(None),
            relocated: Cell::new(false),
            agent_container: RefCell::new(None),
            refused_outside: Cell::new(false),
            hosting_refusal: RefCell::new(None),
            relocation_pending: Cell::new(false),
            refused_launch: RefCell::new(None),
            refused_error: RefCell::new(String::new()),
            channel_retried: Cell::new(false),
            handed_over: Cell::new(false),
            superseded: Cell::new(false),
            spawned_top_tier: RefCell::new(None),
            models_pending: Cell::new(false),
            container_wait: Cell::new(ContainerWait::Idle),
            orientation_due: Cell::new(true),
            oriented_on: RefCell::new(None),
            turn_text: RefCell::new(String::new()),
            images_restarted: Cell::new(None),
            transcript_log: RefCell::new(std::collections::VecDeque::new()),
            progress: Default::default(),
            transcript_dropped: Cell::new(0),
            last_activity: Cell::new(None),
            turns: Cell::new(0),
            advertised_models: RefCell::new(None),
            model_outcome: RefCell::new(None),
            model_refused: RefCell::new(None),
            model_asked: RefCell::new(None),
            on_ready_once: RefCell::new(None),
            ready_ran: Cell::new(false),
        });

        // The subscription gauge's tooltip is built when it is READ rather
        // than kept current: every phrase in it is a function of the clock
        // and not of the snapshot — how old the reading is ("just now", "4
        // min ago"), when each window reopens — so a cached string is wrong
        // the second after it is written. `query-tooltip` computes it for
        // the reader who is actually hovering, which is how a clipped label
        // says its whole text too (`hover.rs`).
        {
            let weak = Rc::downgrade(&pane);
            pane.quota_box.set_has_tooltip(true);
            pane.quota_box
                .connect_query_tooltip(move |_, _, _, _, tooltip| {
                    let Some(pane) = weak.upgrade() else {
                        return false;
                    };
                    let mut text =
                        quota_tooltip(&pane.pool.borrow().quota, std::time::SystemTime::now());
                    // ...and whose account it is, spelled out. The caption
                    // beside the gauge ellipsizes so the gauge never has
                    // to, which makes this the place the full name lives.
                    if let Some(label) = pane.credential_identity() {
                        text.push_str(&format!(
                            "\n\n\"{label}\" is the credential this project was \
                             provisioned with, and it is what the caption beside this \
                             gauge names. Credentials are the project's: another project \
                             on this machine uses its own, or none."
                        ));
                    }
                    tooltip.set_text(Some(&text));
                    true
                });
        }

        // Tail behaviour, in one place. Everything that moves the bottom —
        // an appended row, a streaming chunk landing in the live buffer,
        // the working row appearing, the composer growing under the
        // transcript — surfaces as a change to this adjustment's upper or
        // page-size, so re-pinning HERE covers all of them and no call site
        // has to remember to scroll. Scrolling away turns tailing off;
        // scrolling back turns it on.
        {
            let adjustment = pane.transcript_scroller.vadjustment();
            let stick = pane.stick_to_bottom.clone();
            let banner = jump_banner.clone();
            let reader = pane.reader_scrolled.clone();
            let list = pane.list.clone();
            let scroller = pane.transcript_scroller.clone();
            let pending = pane.scroll_pending.clone();
            adjustment.connect_value_changed(move |adjustment| {
                let bottom = at_bottom(adjustment);
                // Only the reader turns following off. The list moves the
                // view itself — holding the reader's place as it measures
                // what it had estimated — and taken for the reader that
                // turned following off at the bottom, and the tail was
                // left behind by the next line (David, 2026-10-19: "It's
                // also not staying attached to the bottom of the chat even
                // though I keep scrolling there").
                let by_reader = reader
                    .get()
                    .is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(700));
                if !by_reader {
                    if bottom {
                        stick.set(true);
                        banner.set_reveal_child(false);
                    } else if stick.get() {
                        repin_next_frame(&scroller, &list, &stick, &pending);
                    }
                    return;
                }
                stick.set(bottom);
                if bottom {
                    // Arrived under their own steam: nothing left to offer.
                    banner.set_reveal_child(false);
                }
            });
            // The reader's own scrolling, wherever it comes from.
            {
                let mark = |reader: &Rc<Cell<Option<std::time::Instant>>>| {
                    reader.set(Some(std::time::Instant::now()))
                };
                let wheel = gtk::EventControllerScroll::new(
                    gtk::EventControllerScrollFlags::BOTH_AXES
                        | gtk::EventControllerScrollFlags::KINETIC,
                );
                wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
                let reader = pane.reader_scrolled.clone();
                wheel.connect_scroll(move |_, _, _| {
                    mark(&reader);
                    glib::Propagation::Proceed
                });
                let reader = pane.reader_scrolled.clone();
                wheel.connect_decelerate(move |_, _, _| mark(&reader));
                pane.transcript_scroller.add_controller(wheel);
                // The scrollbar's drag marks itself (`RowBar`).
                let keys = gtk::EventControllerKey::new();
                keys.set_propagation_phase(gtk::PropagationPhase::Capture);
                let reader = pane.reader_scrolled.clone();
                keys.connect_key_pressed(move |_, key, _, _| {
                    use gtk::gdk::Key;
                    if matches!(
                        key,
                        Key::Page_Up | Key::Page_Down | Key::Home | Key::End | Key::Up | Key::Down
                    ) {
                        mark(&reader);
                    }
                    glib::Propagation::Proceed
                });
                pane.transcript_scroller.add_controller(keys);
            }
            // New items are new content. Growth in `upper` is not: the
            // list's extent is an estimate from the rows it has built, and
            // it grows whenever a row it reaches is taller than the
            // estimate — the banner came up mid-drag, over nothing new. A
            // change in `page-size` alone is the viewport resizing, which
            // is no news either, or the banner would fire every time the
            // composer grew a line.
            let last_items = Rc::new(Cell::new(pane.store.n_items()));
            let store = pane.store.clone();
            let stick = pane.stick_to_bottom.clone();
            let pending = pane.scroll_pending.clone();
            let list = pane.list.clone();
            let scroller = pane.transcript_scroller.clone();
            let banner = jump_banner.clone();
            adjustment.connect_changed(move |_| {
                let items = store.n_items();
                let grew = items > last_items.get();
                last_items.set(items);
                match tail_action(stick.get(), grew) {
                    TailAction::Announce => {
                        banner.set_reveal_child(true);
                        return;
                    }
                    TailAction::Nothing => return,
                    TailAction::Repin => {}
                }
                banner.set_reveal_child(false);
                // Deferred to the next frame, never inline: this fires from
                // size-allocate, and moving the adjustment mid-allocation
                // fights the layout pass that is still running.
                repin_next_frame(&scroller, &list, &stick, &pending);
            });
        }

        // Each of the transcript's items is a row of the model, built from
        // it when the list binds the item and dropped when it unbinds: the
        // list holds widgets for the items near the view, keeps the reader's
        // place as they are measured, and recycles the rest.
        {
            let factory = gtk::SignalListItemFactory::new();
            factory.connect_setup(move |_, item| {
                let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                    return;
                };
                item.set_activatable(false);
                item.set_selectable(false);
                item.set_focusable(false);
                item.set_child(Some(&gtk::Box::new(gtk::Orientation::Vertical, 0)));
            });
            let weak = Rc::downgrade(&pane);
            factory.connect_bind(move |_, item| {
                let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                    return;
                };
                let (Some(pane), Some(holder), Some(object)) = (
                    weak.upgrade(),
                    item.child().and_downcast::<gtk::Box>(),
                    item.item().and_downcast::<glib::BoxedAnyObject>(),
                ) else {
                    return;
                };
                let entry = object.borrow::<Item>().clone();
                pane.bind_item(&holder, &entry);
                pane.row_bar.bound(item);
            });
            let weak = Rc::downgrade(&pane);
            factory.connect_unbind(move |_, item| {
                let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                    return;
                };
                let Some(holder) = item.child().and_downcast::<gtk::Box>() else {
                    return;
                };
                if let Some(pane) = weak.upgrade() {
                    pane.row_bar.unbound(item);
                }
                let entry = item
                    .item()
                    .and_downcast::<glib::BoxedAnyObject>()
                    .map(|object| object.borrow::<Item>().clone());
                if let (Some(pane), Some(Item::Row(id))) = (weak.upgrade(), entry) {
                    let mut bound = pane.bound.borrow_mut();
                    if bound
                        .get(&id)
                        .and_then(|(at, _)| at.upgrade())
                        .is_some_and(|at| at == holder)
                    {
                        bound.remove(&id);
                    }
                }
                while let Some(child) = holder.first_child() {
                    holder.remove(&child);
                }
            });
            pane.list.set_factory(Some(&factory));
        }

        {
            let adjustment = pane.transcript_scroller.vadjustment();
            let stick = pane.stick_to_bottom.clone();
            let banner = jump_banner.clone();
            let list = pane.list.clone();
            jump.connect_clicked(move || {
                stick.set(true);
                banner.set_reveal_child(false);
                pin_to_end(&list, &adjustment);
            });
        }
        // The floats' comings and goings resize the room under the last
        // row (`sync_bottom_room`), whoever toggled them.
        for revealer in [&jump_banner, &open_jump_down.widget] {
            let weak = Rc::downgrade(&pane);
            revealer.connect_reveal_child_notify(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.sync_bottom_room();
                }
            });
        }
        for jump in [&open_jump_up, &open_jump_down] {
            let weak = Rc::downgrade(&pane);
            jump.connect_clicked(move || {
                if let Some(pane) = weak.upgrade() {
                    pane.scroll_to_lit_row();
                }
            });
        }

        // Pin/unpin as the transcript scrolls or grows. Per-scroll work is
        // one bounds transform — bounded, no layout forced.
        {
            let adjustment = pane.transcript_scroller.vadjustment();
            let weak = Rc::downgrade(&pane);
            adjustment.connect_value_changed(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.sync_pinned_prompt();
                    pane.sync_open_jump();
                }
            });
            let weak = Rc::downgrade(&pane);
            adjustment.connect_changed(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.sync_pinned_prompt();
                    pane.sync_open_jump();
                }
            });
        }
        {
            let click = gtk::GestureClick::new();
            let weak = Rc::downgrade(&pane);
            click.connect_released(move |_, _, _, _| {
                let Some(pane) = weak.upgrade() else { return };
                let prompt = pane.last_prompt.borrow().clone();
                if let Some(prompt) = prompt {
                    pane.scroll_to_item(&prompt, 0.0);
                }
            });
            pinned_prompt.add_controller(click);
        }

        // Files dropped on the composer become attachments. The "+" menu
        // already queues them; dragging is the same act with the mouse, and
        // its absence was the one place the composer looked inert.
        {
            let weak = Rc::downgrade(&pane);
            entry.buffer().connect_changed(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.sync_send();
                }
            });
        }

        pane.refresh_placeholder();

        let weak = Rc::downgrade(&pane);
        send.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.send();
            }
        });
        let weak = Rc::downgrade(&pane);
        // One handler for the whole group: with four tabs, each toggle
        // firing its own half of the answer is how panels end up visible
        // together.
        for toggle in [&chat_tab, &options_toggle, &usage_tab, &agents_tab] {
            let weak = weak.clone();
            toggle.connect_toggled(move |_| {
                let Some(pane) = weak.upgrade() else { return };
                pane.sync_tabs();
            });
        }

        let weak = Rc::downgrade(&pane);
        new_session_row.connect_activated(move |_| {
            let Some(pane) = weak.upgrade() else { return };
            // Same agent, fresh conversation. Controls keep their shape
            // (disabled until Ready re-enables them) — nothing jumps. The
            // transcript stays on screen, so the row says where the
            // agent's memory now begins (David, 2026-09-06: "note it in
            // the chat if I restart the agent session").
            pane.meta_row(
                "new session — the conversation above is no longer in the agent's context",
            );
            pane.reset_session(false);
            pane.ensure_client(None);
        });
        {
            let weak = Rc::downgrade(&pane);
            pane.custom_form.save.connect_activated(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.save_custom_model();
                }
            });
        }
        {
            let weak = Rc::downgrade(&pane);
            pane.custom_form.chooser.connect_show(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.list_custom_models();
                }
            });
        }
        {
            let weak = Rc::downgrade(&pane);
            pane.credential_form.save.connect_activated(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.save_credential();
                }
            });
            let weak = Rc::downgrade(&pane);
            pane.credential_form.get_token.connect_activated(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.open_token_terminal();
                }
            });
        }

        // Auto-approve is a per-chat setting like the rest of them: it
        // rides in the tab's persisted entry rather than resetting to off
        // every launch.
        let weak = Rc::downgrade(&pane);
        pane.approval_picker.connect_active_notify(move |_| {
            let Some(pane) = weak.upgrade() else { return };
            if pane.syncing.get() {
                return;
            }
            pane.notify_persist();
        });
        // ...and so does the coordinator's watchdog: a switch that forgot
        // itself every launch would be a switch that turned itself back on.
        let weak = Rc::downgrade(&pane);
        pane.restart_picker.connect_active_notify(move |_| {
            let Some(pane) = weak.upgrade() else { return };
            if pane.syncing.get() {
                return;
            }
            pane.notify_persist();
        });

        // The empty page names its agent whether the change came from the
        // user or from a restored tab, so this sits OUTSIDE the `syncing`
        // guard below — a restored Gemini tab sets the picker under it.
        let weak = Rc::downgrade(&pane);
        pane.agent_picker.connect_selected_notify(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.refresh_placeholder();
                // ...and the header names the agent, and header and shade
                // say which upstream it spends on — restored tab, an
                // orchestrator's `set_agent_id`, or the user's pick alike.
                // `notify_persist` redraws the identity too, but only the
                // user's pick reaches it; the other two set the picker
                // under `syncing` and would leave the header on the old
                // name.
                pane.refresh_identity();
                pane.sync_upstream_mark();
            }
        });

        // Switching agents starts a fresh session (never a new window).
        let weak = Rc::downgrade(&pane);
        pane.agent_picker.connect_selected_notify(move |_| {
            let Some(pane) = weak.upgrade() else { return };
            if pane.syncing.get() {
                return;
            }
            pane.reset_session(true);
            // Another agent's session starts empty, though it is not spawned
            // until the next prompt.
            pane.empty_context();
            // The tab is labelled with its agent, and the stored session id
            // belonged to the old one.
            pane.persisted_session.borrow_mut().take();
            pane.notify_persist();
            pane.set_status("new session on next prompt");
        });
        {
            // A click stops the turn — with Ctrl held, everything waiting
            // behind it too; a two-second hold is the same as Ctrl+click,
            // for a hand that is not on the keyboard.
            let hold = crate::holdbutton::HoldButton::around(&stop_button, &stop_faces, "icon");
            let weak = Rc::downgrade(&pane);
            let button = stop_button.clone();
            hold.set_on_click(move || {
                let Some(pane) = weak.upgrade() else { return };
                let everything = button
                    .display()
                    .default_seat()
                    .and_then(|seat| seat.keyboard())
                    .is_some_and(|keyboard| {
                        keyboard
                            .modifier_state()
                            .contains(gtk::gdk::ModifierType::CONTROL_MASK)
                    });
                pane.stop_turn(everything);
            });
            let weak = Rc::downgrade(&pane);
            hold.set_on_confirm(move || {
                if let Some(pane) = weak.upgrade() {
                    pane.stop_turn(true);
                }
            });
            *pane.stop_hold.borrow_mut() = Some(hold);
        }

        // The composer's own chips change what Send may do, and its notices
        // (an unreadable attachment, the speech model downloading) go on the
        // meta row like every other aside.
        {
            let weak = Rc::downgrade(&pane);
            pane.composer.set_on_change(move || {
                if let Some(pane) = weak.upgrade() {
                    pane.sync_send();
                }
            });
            let weak = Rc::downgrade(&pane);
            pane.composer.set_on_notice(move |text| {
                if let Some(pane) = weak.upgrade() {
                    pane.meta_row(&text);
                }
            });
        }
        // The header says whose conversation this is from the first frame,
        // not from the first thing that happens to persist.
        *pane.weak_self.borrow_mut() = Rc::downgrade(&pane);
        pane.wire_agents_tab();
        pane.refresh_identity();
        pane.sync_upstream_mark();
        // The ceiling on how long this environment's working copy may go
        // unsnapshotted. The turn boundary is the cadence; this covers the
        // turn that runs long.
        pane.start_snapshot_ceiling();
        // Which session the stash holds whole, before any reconnect asks.
        {
            let archive = pane.chat_archive();
            let env = pane.environment.clone();
            let weak = Rc::downgrade(&pane);
            glib::spawn_future_local(async move {
                let read = crate::runtime::runtime()
                    .spawn_blocking(move || {
                        (archive.marked_session(&env), archive.recorded_seq(&env))
                    })
                    .await;
                if let (Some(pane), Ok((session, seq))) = (weak.upgrade(), read) {
                    if let Some(session) = session {
                        pane.stash_session.borrow_mut().get_or_insert(session);
                    }
                    if let Some(seq) = seq {
                        pane.recorded_seq.borrow_mut().get_or_insert(seq);
                    }
                }
            });
        }

        pane
    }

    /// Send a utility prompt and hand the agent's next full reply to
    /// `on_done`. Renders in the transcript like any exchange.
    pub fn request_text(self: &Rc<Self>, prompt: String, on_done: Box<dyn FnOnce(String)>) {
        // A tab that has not been opened yet still holds its conversation:
        // activate resumes it rather than stranding the utility prompt in
        // a fresh session.
        self.activate();
        if self.client.borrow().is_none() {
            on_done(String::new());
            return;
        }
        self.finalize_stream();
        // Shown, and not recorded: a utility prompt is the IDE's, and the
        // agent's own history is where it is kept.
        let id = new_prompt_id();
        self.show_prompt(&id, &prompt, &[], model::Delivery::Sent);
        self.pending_prompts.borrow_mut().push_back(PendingPrompt {
            unfinished: Unfinished::Nothing,
            prompt: id,
            text: prompt.clone(),
            attachments: Vec::new(),
            queued: None,
            joined: false,
            taken: false,
        });
        *self.capture.borrow_mut() = Some((String::new(), on_done));
        let result = match self.client.borrow().as_ref() {
            Some(client) => client.prompt(prompt),
            None => Ok(()),
        };
        match result {
            Ok(()) => {
                self.mark_session_content();
                self.stop_button.set_visible(true);
            }
            Err(e) => {
                self.meta_row(&format!("error: {e}"));
                if let Some((_, on_done)) = self.capture.borrow_mut().take() {
                    on_done(String::new());
                }
            }
        }
    }

    // --- orchestration ----------------------------------------------------

    /// Is this the workspace's coordinator? It is the primary environment's
    /// chat — the user's own — always, with nothing to configure (David,
    /// 2026-09-06). Its socket serves the orchestration tools, and the IDE
    /// wakes it when an environment's move waits on its approval.
    pub fn is_orchestrator(&self) -> bool {
        self.environment.is_primary()
    }

    /// Redraw the header's identity: which agent, in which environment,
    /// and whether it orchestrates.
    fn refresh_identity(&self) {
        // The agent, and only the agent. The environment is named by the
        // panel that selected it (the single namer, as the console's own
        // header learned), and repeating it here — "Claude Code · calm-1"
        // beside a status that began "Claude Code · " — is what left both
        // labels ellipsized to two letters each in a 320px header. The
        // tooltip keeps the whole sentence.
        self.identity_label.set_label(&self.agent_name());
        let mut tooltip = if self.environment.is_primary() {
            format!("{} works in your own checkout", self.agent_name())
        } else {
            format!(
                "{} works in {} — its own clone of the workspace, with its own devcontainer",
                self.agent_name(),
                self.environment
            )
        };
        // The custom variant says where its turns go, since the header
        // has no gauge to say what they are NOT drawing on.
        if self.on_custom_upstream() {
            let detail = taste_acp::authproxy::custom_model()
                .map(|facts| facts.describe())
                .unwrap_or_else(|| "a custom endpoint not yet configured".to_string());
            tooltip.push_str(&format!(
                ". Its turns go to {detail}, nowhere near Anthropic, and draw on none of \
                 the subscription — so the account's gauge is not shown for it."
            ));
        }
        self.identity_label.set_tooltip_text(Some(&tooltip));
        self.identity_glyph.set_visible(self.is_orchestrator());
    }

    /// Bring the agent back on the same conversation.
    ///
    /// Respawn the agent with its conversation: the persisted session id
    /// is resumed through `session/load`, the same mechanism relocation
    /// uses. The IDE does this to a coordinator that stopped answering
    /// (`coordinator.rs`), and says so in the transcript — a note, not a
    /// toast, because the user may be asleep and the chat is where the
    /// story of this conversation is told (David, 2026-09-06).
    pub fn respawn_keeping_conversation(self: &Rc<Self>, reason: &str) {
        self.meta_row(&format!("restarted by the IDE — {reason}"));
        let resume = self
            .persisted_session
            .borrow()
            .as_ref()
            .map(|(_, session)| session.clone());
        self.reset_session(false);
        self.ensure_client(resume);
    }

    /// Hand the messages waiting behind the turn to the agent's host, which
    /// sends them after the turn in this window's place — what a closing
    /// window does before the keeper takes the agent over
    /// (docs/spikes/agent-continuity.md). `None` when there is no session
    /// under a host; the future says how many prompts the host then holds.
    pub fn hand_over_waiting(
        &self,
    ) -> Option<impl std::future::Future<Output = usize> + Send + 'static> {
        let session = self.session_info.borrow().as_ref()?.1.clone();
        let handing = self.client.borrow().as_ref()?.hand_over_waiting(session)?;
        self.handed_over.set(true);
        Some(handing)
    }

    /// A line from the IDE in the transcript: what it did to this chat, or
    /// noticed about it. Quiet, centred, like "stopped".
    pub fn note(&self, text: &str) {
        self.meta_row(text);
    }

    /// A note that REPLACES the last one filed under `key` rather than
    /// adding a row: a step that repeats — a wake-up sent on every retry —
    /// is one line counting up, not a column of identical lines (David,
    /// 2026-09-21: "Aggregate these as they occur, incrementing a counter
    /// and how long it's been"). The first under a key is an ordinary
    /// note; each later one rewrites its label and the transcript keeps
    /// only the row.
    pub fn note_keyed(&self, key: &str, text: &str) {
        let existing = self.keyed_notes.borrow().get(key).copied();
        match existing {
            Some(id) => self.update_model(|model| model.rewrite_note(id, text)),
            None => {
                if let Some(id) = self.meta_row_id(text) {
                    self.keyed_notes.borrow_mut().insert(key.to_string(), id);
                }
            }
        }
    }

    /// What the keeper kept for this chat while no IDE was attached
    /// (`taste_serve::queue`): held until the conversation is drawn and
    /// caught up, then shown under it — the stretch's note, a card for each
    /// request it answered in the user's absence, and a note for the rest.
    /// `written` is called with each entry's number once its record is
    /// written, so a window that quits first leaves it in the queue.
    pub fn take_kept(
        self: &Rc<Self>,
        entries: Vec<taste_serve::queue::Queued>,
        written: Rc<dyn Fn(u64)>,
    ) {
        if entries.is_empty() {
            return;
        }
        *self.kept_written.borrow_mut() = Some(written);
        self.kept_waiting.borrow_mut().extend(entries);
        self.release_kept();
    }

    /// Whether what the keeper kept must wait: a conversation on its way,
    /// being drawn, or not yet caught up would draw over it, or under it.
    fn kept_must_wait(&self) -> bool {
        self.reattaching.get().is_some()
            || self.drawing_history.get()
            || self.replaying.get()
            || (self.client.borrow().is_some() && self.session_info.borrow().is_none())
    }

    /// Show what the keeper kept, unless it must still wait.
    fn release_kept(self: &Rc<Self>) {
        if self.kept_must_wait() {
            return;
        }
        let entries = std::mem::take(&mut *self.kept_waiting.borrow_mut());
        if !entries.is_empty() {
            self.show_kept(entries);
        }
    }

    /// What the keeper kept, in the transcript and its record, through the
    /// chat's own records (`model::AWAY_RECORD`, `model::KEPT_RECORD`, and
    /// notes): the stretch's note first, which counts what follows it.
    fn show_kept(self: &Rc<Self>, mut entries: Vec<taste_serve::queue::Queued>) {
        use taste_serve::queue::{Event, KeptKind};
        self.finalize_stream();
        let numbers: Vec<u64> = entries.iter().map(|entry| entry.n).collect();
        let count = |kind: KeptKind| {
            entries
                .iter()
                .filter(
                    |entry| matches!(&entry.event, Event::Kept { request, .. } if *request == kind),
                )
                .count() as u32
        };
        let (questions, permissions) = (count(KeptKind::Question), count(KeptKind::Permission));
        entries.sort_by_key(|entry| !matches!(entry.event, Event::Away { .. }));
        for entry in entries {
            match entry.event {
                Event::Away { from, until, turns } => {
                    let left = glib::DateTime::from_iso8601(&from, None)
                        .ok()
                        .map(|at| at.to_unix().max(0) as u64 * 1000);
                    if left.is_some() {
                        // The working line said again if it says the old
                        // words, and left alone on a step's title.
                        let said = self.idle_activity();
                        self.away_from.set(left);
                        if *self.activity.borrow() == said {
                            *self.activity.borrow_mut() = self.idle_activity();
                            self.draw_activity_line();
                        }
                    }
                    // A stretch in which nothing happened says nothing.
                    if turns == 0 && questions + permissions == 0 {
                        continue;
                    }
                    self.record(serde_json::json!({
                        model::AWAY_RECORD: from,
                        "until": until,
                        "turns": turns,
                        "questions": questions,
                        "permissions": permissions,
                    }));
                    let text = model::away_text(&from, &until, turns, questions, permissions);
                    self.update_model(|model| model.away(&text));
                }
                Event::Kept {
                    request,
                    title,
                    answer,
                    asked,
                } => {
                    let card = model::KeptCard {
                        n: entry.n,
                        request: match request {
                            KeptKind::Permission => "permission",
                            KeptKind::Question => "question",
                        }
                        .into(),
                        at: entry.at,
                        title,
                        answer,
                        asked,
                        now: None,
                    };
                    self.record(card.record());
                    self.update_model(|model| model.kept(card));
                }
                Event::Refused { tool } => self.meta_row(&format!(
                    "{} — {tool} was not run: no IDE was attached",
                    model::local_time(&entry.at, false)
                )),
                Event::Wrote { path } => self.meta_row(&format!(
                    "{} — wrote {path} while no IDE was attached",
                    model::local_time(&entry.at, false)
                )),
                Event::Memory { tool, name } => self.meta_row(&format!(
                    "{} — {tool}: {name}, while no IDE was attached",
                    model::local_time(&entry.at, false)
                )),
                Event::Stopped { why } => self.meta_row(&format!(
                    "{} — the agent stopped while no IDE was attached, so a turn it was \
                     running did not finish ({why}); the conversation goes on from its record",
                    model::local_time(&entry.at, false)
                )),
            }
        }
        if let Some(written) = self.kept_written.borrow().clone() {
            for n in numbers {
                written(n);
            }
        }
        if !self.busy.get() {
            self.flush_stash();
        }
    }

    /// A kept request's card answered now: a permission allowed, or the
    /// questions asked again on the card above the composer. Either way the
    /// agent hears it as a new prompt, since what it asked was settled.
    pub(super) fn answer_kept(self: &Rc<Self>, n: u64) {
        let Some(card) = self.model.borrow().kept_card(n).cloned() else {
            return;
        };
        if card.now.is_some() {
            return;
        }
        if !card.is_question() {
            let text = format!(
                "While no IDE was attached, you asked permission for “{}”, and it was {}. I \
                 allow it now; go ahead if it is still wanted.",
                card.title,
                card.answered_then()
            );
            if self.send_kept_answer(text) {
                self.kept_answered(n, "allowed");
            }
            return;
        }
        if self.card_up() {
            self.set_status("answer the card above first");
            return;
        }
        let request = serde_json::from_value::<
            agent_client_protocol::v1::schema::CreateElicitationRequest,
        >(card.asked.clone());
        let Ok(request) = request else {
            self.set_status("the question's form was not kept: answer it in a message");
            return;
        };
        let (reply, _) = tokio::sync::oneshot::channel();
        self.asking_kept.set(Some(n));
        self.on_questions(request, reply);
        self.asking_kept.set(None);
    }

    /// Kept request `n` answered now, `how`: in the record, as a record of
    /// its own, and on its card.
    fn kept_answered(&self, n: u64, how: &str) {
        self.record(serde_json::json!({ model::KEPT_ANSWER_RECORD: n, "how": how }));
        self.update_model(|model| model.kept_answered(n, how));
    }

    /// Send a kept request's answer as the user's prompt: whether it went.
    /// A probe, with no agent, lives it as a send does.
    fn send_kept_answer(self: &Rc<Self>, text: String) -> bool {
        if self.client.borrow().is_none() && std::env::var_os("TASTE_PROBE_CHECK").is_some() {
            self.finalize_stream();
            let id = new_prompt_id();
            self.show_prompt(&id, &text, &[], model::Delivery::Sent);
            let block = ContentBlock::Text(TextContent::new(text));
            for record in prompt_records(&id, &[block]) {
                self.record(record);
            }
            self.take_prompt(&id, None);
            return true;
        }
        match self.send_from(text, Vec::new()) {
            Ok(()) => true,
            Err(why) => {
                self.set_status(&why);
                false
            }
        }
    }

    /// This chat as the orchestration tools observe it.
    pub fn chat_facts(&self, chat: EnvironmentId) -> taste_core::orchestration::ChatFacts {
        use taste_core::orchestration::{ChatFacts, ChatState, UsageSummary};
        let state = if self.client.borrow().is_none() {
            ChatState::Disconnected
        } else if self.card_up() {
            // Ahead of `busy` deliberately: a chat waiting on the user IS
            // mid-turn, and reporting that as "streaming" is how an
            // orchestrator waits forever for a turn only a person can
            // unblock.
            ChatState::AwaitingPermission
        } else if self.session_info.borrow().is_none() {
            ChatState::Starting
        } else if self.busy.get() {
            ChatState::Streaming
        } else {
            ChatState::Idle
        };
        let usage = self
            .session_usage
            .borrow()
            .as_ref()
            .map(|usage| UsageSummary {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                total_tokens: usage.total_tokens,
                context_used: self.context_used.get(),
                context_limit: self.context_limit.get(),
            });
        // Three facts about the model, kept apart on purpose. `model` used
        // to be the pane's *choice*, which reads as the running model and
        // is not one: before a session it is a wish, and after a session
        // that refused it it is a null that says nothing about either what
        // was asked for or what is running (i-0029).
        let outcome = self.model_outcome.borrow().clone();
        ChatFacts {
            chat,
            agent: self.agent_name(),
            model: outcome.as_ref().map(|o| o.running().to_string()),
            model_pending: match &outcome {
                Some(_) => None,
                None => self.model_value.borrow().clone(),
            },
            model_refused: self.model_refused.borrow().clone(),
            models_advertised: self
                .advertised_models()
                .into_iter()
                .map(|(value, _)| value)
                .collect(),
            session: self
                .session_info
                .borrow()
                .as_ref()
                .map(|(_, session)| session.clone()),
            state,
            idle_for_secs: self.last_activity.get().map(|at| at.elapsed().as_secs()),
            turns: self.turns.get(),
            usage,
            orchestrator: self.is_orchestrator(),
            held_prompts: self.revive_queue.borrow().len() as u64,
        }
    }

    /// The tail of this chat's text mirror.
    pub fn transcript_tail(&self, max: usize) -> taste_core::orchestration::TranscriptTail {
        let log = self.transcript_log.borrow();
        let take = max.min(log.len());
        let lines: Vec<_> = log.iter().skip(log.len() - take).cloned().collect();
        taste_core::orchestration::TranscriptTail {
            elided_by_the_cap: (log.len() - take) as u64,
            dropped_by_the_pane: self.transcript_dropped.get(),
            lines,
        }
    }

    /// Send a prompt that did not come from the composer.
    ///
    /// The whole of the composer's send path except the composer: the
    /// prompt lands in the transcript as an ordinary user message, queues
    /// behind a running turn exactly as a typed one does, and the tab
    /// shows both halves. An orchestrator talking to a sub-agent is not a
    /// back channel — the user reads every word of it in that tab.
    ///
    /// **And it waits for an agent exactly as a typed one does.** Outside
    /// the user's own environment the agent is held back until its
    /// container is up, which is the ordinary state of a chat `environment_create`
    /// has just created — so refusing here refused the first prompt of
    /// every start, while `issue_start`'s own description promised it was
    /// queued (i-0011). What it still does not do is *start* anything: see
    /// [`delivery`].
    pub fn submit_prompt(
        self: &Rc<Self>,
        text: String,
    ) -> Result<taste_core::orchestration::SendOutcome, String> {
        if text.trim().is_empty() {
            return Err("an empty prompt is not a message".into());
        }
        self.activate();
        match delivery(self.send_facts()) {
            Delivery::Send => {}
            Delivery::Hold => {
                self.hold_send(&text, Vec::new(), true, false);
                // Behind messages held for an agent that is here now: they
                // go, in order, and this one with them.
                self.flush_revive_queue();
                return Ok(taste_core::orchestration::SendOutcome {
                    queued: true,
                    held: true,
                });
            }
            Delivery::Refuse => {
                return Err(self.unsent_why());
            }
        }
        // Not a jump to the bottom: this is an orchestrator's message, not
        // the user's own act, and a reader up the transcript stays where
        // they are (David, 2026-10-11: "If I'm not anchored to the bottom
        // of the chat, don't move my viewport").
        self.finalize_stream();
        let written = self.written_now();
        let id = new_prompt_id();
        let starts = self.starts_as(&written, &text);
        let queued = starts == model::Delivery::Queued;
        self.show_prompt(&id, &text, &[], starts);
        let blocks = vec![ContentBlock::Text(TextContent::new(text.clone()))];
        let result = self.send_blocks(&id, blocks, written.clone());
        match result {
            Ok(()) => {
                self.mark_session_content();
                if queued {
                    self.offer_nudge();
                }
                self.pending_prompts.borrow_mut().push_back(PendingPrompt {
                    // No composer to hand it back to, so a death under it
                    // puts it back on the hold queue instead of dropping
                    // it.
                    unfinished: Unfinished::Requeue(text.trim().to_string()),
                    prompt: id,
                    text: text.trim().to_string(),
                    attachments: Vec::new(),
                    queued: written,
                    joined: false,
                    taken: false,
                });
                self.stop_button.set_visible(true);
                self.set_busy(true);
                self.set_status("working…");
                self.touch();
                Ok(taste_core::orchestration::SendOutcome {
                    queued,
                    held: false,
                })
            }
            Err(e) => {
                self.deliver(&id, model::Delivery::NotSent(e.to_string()));
                Err(format!("the agent refused the prompt: {e}"))
            }
        }
    }

    /// Choose this chat's agent by registry id. False when no such agent
    /// exists — the caller names the ones that do.
    pub fn set_agent_id(&self, id: &str) -> bool {
        let agents = builtin_agents();
        let Some(index) = agents.iter().position(|a| a.id == id) else {
            return false;
        };
        self.syncing.set(true);
        self.agent_picker.set_selected(index as u32);
        self.syncing.set(false);
        true
    }

    /// Set the model this chat's sessions run on (a config option *value*
    /// id). Applied to the session at Ready, like a restored one.
    ///
    /// A new choice is a new question, so both answers to the old one go:
    /// nothing has confirmed this value, and nothing has refused it.
    pub fn set_model_value(&self, model: Option<String>) {
        *self.model_value.borrow_mut() = model;
        self.model_outcome.borrow_mut().take();
        self.model_refused.borrow_mut().take();
    }

    /// Write what the custom-model rows say, off this thread, and say
    /// how it went under them.
    ///
    /// The key leaves the form for project-scoped IDE state and nowhere
    /// else; GTK gets back only the non-secret facts, which is what the
    /// rows are refilled from. Every live "Claude Code (Custom)" chat is
    /// on the new value from its next request — their placeholders were
    /// minted for the custom upstream, whatever is behind it.
    /// Ask the endpoint the form names which models it serves, with the
    /// key the form holds (or the saved one), and fill the chooser — off
    /// this thread, as every request is.
    fn list_custom_models(self: &Rc<Self>) {
        if self.probe_posed_choices.get() {
            return;
        }
        let stored = match self.custom_form.read() {
            Ok(stored) => stored,
            Err(why) => {
                self.custom_form.chooser_says(&why);
                return;
            }
        };
        self.custom_form
            .chooser_says(&format!("Asking {} for its models…", stored.base_url));
        let root = self.workspace.root().to_path_buf();
        let ask = crate::runtime::runtime()
            .spawn(async move { taste_acp::authproxy::list_custom_models(&root, stored).await });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = match ask.await {
                Ok(result) => result,
                Err(join) => Err(anyhow::anyhow!("the request did not finish: {join}")),
            };
            let Some(pane) = weak.upgrade() else { return };
            match result {
                Ok(ids) => pane.custom_form.show_choices(&ids),
                Err(error) => pane.custom_form.chooser_says(&format!("{error:#}")),
            }
        });
    }

    fn save_custom_model(self: &Rc<Self>) {
        let stored = match self.custom_form.read() {
            Ok(stored) => stored,
            Err(why) => {
                self.custom_form.say(Verdict::Fail, &why);
                return;
            }
        };
        let root = self.workspace.root().to_path_buf();
        let weak = Rc::downgrade(self);
        self.custom_form.save.set_sensitive(false);
        // The write is tokio's (`tokio::fs`), so it runs on the app's
        // runtime and only its outcome comes back to this thread: awaited
        // here directly, it panicked with "there is no reactor running",
        // because a GLib future has no tokio context to lend it.
        // Then the test, on the same task: one request to what was just
        // saved, so what is reported is the setting as the proxy now holds
        // it rather than the form's idea of it.
        self.custom_form.say(
            Verdict::Pending,
            "Saving, then asking the server for one word…",
        );
        // The model is set into the agent's environment at its spawn
        // (`taste_acp::authproxy::spawn_env`), so a running agent keeps
        // asking for the old one until it is spawned again.
        let model_before = taste_acp::authproxy::custom_model().and_then(|facts| facts.model);
        let write = crate::runtime::runtime().spawn(async move {
            let facts = taste_acp::authproxy::provision_custom_model(&root, stored).await?;
            let probe = taste_acp::authproxy::test_custom_model().await;
            Ok::<_, anyhow::Error>((facts, probe))
        });
        glib::spawn_future_local(async move {
            let result = match write.await {
                Ok(result) => result,
                Err(join) => Err(anyhow::anyhow!("the save did not finish: {join}")),
            };
            let Some(pane) = weak.upgrade() else { return };
            pane.custom_form.save.set_sensitive(true);
            if let Ok((facts, _)) = &result {
                if facts.model != model_before && pane.client.borrow().is_some() {
                    pane.respawn_keeping_conversation(&format!(
                        "the custom model is now {}",
                        facts.model.as_deref().unwrap_or("the endpoint's default")
                    ));
                }
            }
            match result {
                Ok((facts, probe)) => {
                    // The key stays in its row as typed: clearing it read
                    // as the save having lost it. The endpoint shows what
                    // was stored, which is the base — a pasted
                    // `/v1/messages` comes off it.
                    pane.custom_form.endpoint.set_text(&facts.base_url);
                    pane.sync_upstream_mark();
                    match probe {
                        Ok(probe) => {
                            let served = probe.model.unwrap_or_else(|| facts.label.clone());
                            let woke = probe
                                .note
                                .as_deref()
                                .map(|note| format!(" · {note}"))
                                .unwrap_or_default();
                            let verdict = format!(
                                "Saved · {served} answered from {} in {:.1}s{woke}",
                                facts.endpoint,
                                probe.elapsed.as_secs_f64()
                            );
                            pane.custom_form.say(Verdict::Pass, &verdict);
                            pane.note(&format!("custom model {}", lowercase_first(&verdict)));
                        }
                        Err(error) => {
                            let verdict = format!(
                                "Saved, but the server did not answer: {error:#}. Turns to \
                                 this chat will fail the same way until it does."
                            );
                            pane.custom_form.say(Verdict::Fail, &verdict);
                            pane.note(&format!("custom model {}", lowercase_first(&verdict)));
                        }
                    }
                }
                Err(error) => pane.custom_form.say(
                    Verdict::Fail,
                    &format!("Couldn't save the custom model: {error:#}"),
                ),
            }
        });
    }

    /// Show the credential group on the agent that spends on the account
    /// — plain Claude Code behind the proxy — filled from the project's
    /// file, or saying the project has none yet. Off this thread, into
    /// rows the user has not started on.
    fn sync_credential_form(self: &Rc<Self>) {
        let spec = self.agent_spec();
        let shown = taste_acp::authproxy::proxies(&spec) && !spec.is_custom();
        self.credential_form.group.set_visible(shown);
        if !shown {
            return;
        }
        self.credential_form
            .get_token
            .set_visible(spec.token.is_some());
        self.sync_sign_in_availability();
        let root = self.workspace.root().to_path_buf();
        let read = crate::runtime::runtime()
            .spawn(async move { taste_acp::authproxy::stored_credential(&root).await });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(stored) = read.await else { return };
            let Some(pane) = weak.upgrade() else { return };
            pane.credential_form.fill(stored.as_ref());
        });
    }

    /// The settings shade's "Save and Test Connection" for the account's
    /// credential: write the project's file, have the proxy read it, and
    /// ask the Models API with it. The answer is the verdict under the
    /// rows AND the listing that brings the top tier into every Claude
    /// Code picker here, through the same respawn a listing read after a
    /// turn causes (`on_models_refreshed`). Off this thread, for the same
    /// reason as the custom model's save.
    fn save_credential(self: &Rc<Self>) {
        let stored = match self.credential_form.read() {
            Ok(stored) => stored,
            Err(why) => {
                self.credential_form.say(Verdict::Fail, &why);
                return;
            }
        };
        let root = self.workspace.root().to_path_buf();
        let weak = Rc::downgrade(self);
        self.credential_form.save.set_sensitive(false);
        self.credential_form.say(
            Verdict::Pending,
            "Saving, then asking the API what it can run…",
        );
        let write = crate::runtime::runtime()
            .spawn(async move { taste_acp::authproxy::provision_credential(&root, stored).await });
        glib::spawn_future_local(async move {
            let result = match write.await {
                Ok(result) => result,
                Err(join) => Err(anyhow::anyhow!("the save did not finish: {join}")),
            };
            let Some(pane) = weak.upgrade() else { return };
            pane.credential_form.save.set_sensitive(true);
            match result {
                Ok(verdict) => {
                    let identity = verdict
                        .label
                        .map(|label| format!(" as \u{201c}{label}\u{201d}"))
                        .unwrap_or_default();
                    // The header's caption names the identity now.
                    pane.draw_quota_gauge();
                    let sentence = match verdict.probe {
                        Ok(probe) => {
                            let top = match probe.top_tier {
                                Some(model) => format!(
                                    "{} is the top tier.",
                                    if model.display_name.is_empty() {
                                        model.id
                                    } else {
                                        model.display_name
                                    }
                                ),
                                None => "Nothing above Opus.".into(),
                            };
                            // Three clauses, each its own sentence after
                            // the dot (David, 2026-09-16: capital "The",
                            // no "and the picker follows", a period after
                            // "tier").
                            let sentence = format!(
                                "Saved{identity} · The API answered in {:.1}s and lists {} \
                                 model{} · {top}",
                                probe.elapsed.as_secs_f64(),
                                probe.models,
                                if probe.models == 1 { "" } else { "s" }
                            );
                            pane.credential_form.say(Verdict::Pass, &sentence);
                            sentence
                        }
                        Err(error) => {
                            // The length, because the one way this has
                            // failed so far is a token cut short on its way
                            // out of a terminal, and 108 is what a whole
                            // `claude setup-token` token has come to.
                            let sentence = format!(
                                "Saved{identity}, but the API did not accept it: {error:#}. \
                                 The stored token is {} characters; a whole long-lived token \
                                 is about 108. Turns will fail the same way until it does.",
                                pane.credential_form.token.text().trim().chars().count()
                            );
                            pane.credential_form.say(Verdict::Fail, &sentence);
                            sentence
                        }
                    };
                    pane.note(&format!(
                        "Anthropic credential {}",
                        lowercase_first(&sentence)
                    ));
                }
                Err(error) => pane.credential_form.say(
                    Verdict::Fail,
                    &format!("Couldn't save the credential: {error:#}"),
                ),
            }
            // The save read the file: the gear says what it found.
            pane.sync_link_badge();
        });
    }

    /// Run the agent's own token command in the auth terminal — for
    /// Claude Code, `claude setup-token`, which signs in and prints the
    /// year-long token the user then pastes into the row above. The same
    /// tab and confinement as a sign-in, because that is where the CLI's
    /// browser bridge works.
    fn open_token_terminal(self: &Rc<Self>) {
        let spec = self.agent_spec();
        let Some(hint) = spec.token.clone() else {
            return;
        };
        let mut command = spec.clone();
        command.args = hint.args.clone();
        match self.open_sign_in_terminal(&command, &[], &hint.env, &hint.instructions) {
            Ok(()) => self.credential_form.say(
                Verdict::Attention,
                "A console tab is running the sign-in; copy the token it prints into the Token \
                 row, then Save",
            ),
            Err(refusal) => self.credential_form.say(
                Verdict::Fail,
                &format!("Couldn't start the sign-in: {refusal}"),
            ),
        }
    }

    /// "Get a token" runs the sign-in in the environment's container, so
    /// while that container is on its way the row is greyed out and its
    /// tooltip says what it is waiting for. Launched then, the sign-in
    /// found nowhere to run and opened nothing.
    fn sync_sign_in_availability(&self) {
        use taste_devcontainer::{AgentHosting, SupervisorState};
        // Not `container_on_its_way`, which holds until the agent has
        // moved in: the sign-in can run as soon as the container says it
        // can host one.
        let waiting = !taste_acp::sandbox::inside_container()
            && self
                .environments
                .get(&self.environment)
                .is_some_and(|supervisor| match supervisor.state() {
                    SupervisorState::Preparing { .. }
                    | SupervisorState::Building
                    | SupervisorState::Starting => true,
                    SupervisorState::Running { .. } => {
                        matches!(supervisor.agent_hosting(), AgentHosting::Unknown)
                    }
                    _ => false,
                });
        let row = &self.credential_form.get_token;
        row.set_sensitive(!waiting);
        row.set_tooltip_text(Some(if waiting {
            "Available once the environment is up: the sign-in runs in its container"
        } else {
            GET_TOKEN_TOOLTIP
        }));
    }

    /// The agent this chat is set to, as the registry describes it.
    fn agent_spec(&self) -> taste_acp::AgentSpec {
        let agents = builtin_agents();
        let index = (self.agent_picker.selected() as usize).min(agents.len() - 1);
        agents[index].clone()
    }

    /// Whether this chat is "Claude Code (Custom)": the same agent,
    /// spending on the endpoint configured for the project (`taste_acp::AgentSpec::upstream`).
    /// A fact about the picker rather than a flag kept beside it, so it
    /// cannot disagree with the agent the next spawn will be.
    fn on_custom_upstream(&self) -> bool {
        self.agent_spec().is_custom()
    }

    /// Say which upstream this chat spends on, everywhere it shows: the
    /// settings shade's custom-model row, the header's gauge, and the
    /// context window the gauge beside it measures against.
    ///
    /// On "Claude Code (Custom)" the account's gauge is not dimmed or
    /// zeroed — it is hidden, because there is no subscription figure to
    /// report for a conversation that is not drawing on one, and the
    /// identity beside it already says which agent this is. The custom
    /// group appears, its rows filled from what is on file, or saying
    /// nothing is yet. On every other agent the group is hidden and
    /// `draw_quota_gauge` puts the account's gauge back. Called whenever
    /// the picker moves, and after the custom model is saved.
    fn sync_upstream_mark(self: &Rc<Self>) {
        let custom = self.on_custom_upstream();
        self.custom_form.group.set_visible(custom);
        self.sync_credential_form();
        if !custom {
            self.draw_quota_gauge();
            return;
        }
        let facts = taste_acp::authproxy::custom_model();
        self.custom_form.hush();
        self.custom_form.fill(facts.as_ref());
        // The key too, from the file, so the form shows the whole of what
        // is stored rather than every row but one. Off this thread, and
        // only into an empty row: a key being typed is not overwritten by
        // the one it is replacing.
        if facts.is_some() && self.custom_form.token.text().is_empty() {
            let root = self.workspace.root().to_path_buf();
            let read = crate::runtime::runtime()
                .spawn(async move { taste_acp::authproxy::stored_custom_key(&root).await });
            let weak = Rc::downgrade(self);
            glib::spawn_future_local(async move {
                let Ok(Some(key)) = read.await else { return };
                let Some(pane) = weak.upgrade() else { return };
                if pane.custom_form.token.text().is_empty() {
                    pane.custom_form.token.set_text(&key);
                }
            });
        }
        // The session may already have reported its real window
        // (`context_limit` is overwritten by the session's own figure), but
        // a custom endpoint reports nothing, so the file is the only source.
        self.context_limit.set(custom_context_limit(facts.as_ref()));
        self.quota_box.set_visible(false);
        self.set_context_gauge(self.context_used.get(), None);
    }

    /// The model options this session advertises: (value id, label).
    /// Empty before Ready, and for an agent that exposes no model choice.
    pub fn advertised_models(&self) -> Vec<(String, String)> {
        self.advertised_models
            .borrow()
            .as_ref()
            .map(|(_, values)| values.clone())
            .unwrap_or_default()
    }

    /// What this chat's model choice came to on the session that is up:
    /// what runs, and whether a choice was refused to get there. `None`
    /// until a session has said what it advertises — an orchestrator that
    /// cannot tell "running the default" from "nobody has asked yet" will
    /// read a silence as an answer.
    pub fn model_outcome(&self) -> Option<ModelOutcome> {
        self.model_outcome.borrow().clone()
    }

    /// Run something once, the next time this chat's session is ready —
    /// or, when it is ready already, as soon as this returns. Replaces any
    /// previous arming — there is one creation in flight per chat, by
    /// construction. Armed only for the next Ready, a hook set on a session
    /// already up waited for one that never came: `issue_start` finishing a
    /// start whose environment and agent were both up held the coordinator
    /// for its whole two minutes and failed, and the agent was never given
    /// the issue (2026-10-26).
    pub fn on_ready_once(self: &Rc<Self>, action: ReadyHook) {
        if self.ready_ran.get() {
            let pane = self.clone();
            glib::idle_add_local_once(move || action(pane));
            return;
        }
        *self.on_ready_once.borrow_mut() = Some(action);
    }

    /// Something happened in this chat.
    fn touch(&self) {
        self.last_activity.set(Some(std::time::Instant::now()));
    }

    /// Mirror one line into the text transcript.
    ///
    /// Bounded like the widget list it shadows, and forgetful at the same
    /// end: what falls off the front is counted, never silently lost.
    fn record_line(&self, speaker: &'static str, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        self.touch();
        // What `feed_reference` can point at is what is counted.
        if matches!(speaker, "agent" | "tool") {
            self.progress.count();
        }
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let mut log = self.transcript_log.borrow_mut();
        log.push_back(taste_core::orchestration::TranscriptLine {
            speaker,
            // One line per entry: a transcript tail is for reading, and a
            // pasted file in the middle of it is not.
            text: single_line(text, TRANSCRIPT_LINE_CHARS),
            at,
        });
        while log.len() > MAX_TRANSCRIPT_MIRROR_LINES {
            log.pop_front();
            self.transcript_dropped
                .set(self.transcript_dropped.get() + 1);
        }
    }

    /// Take every row out of the transcript, and every handle that points
    /// into it, so a replay lands on an empty list. The mirror goes too:
    /// `chat_transcript_tail` would otherwise hand an orchestrator the
    /// same lines twice, with a dropped-count that counted nothing.
    fn clear_transcript(&self) {
        // Every item but the foot.
        let count = self.store.n_items();
        if count > 1 {
            self.store
                .splice(0, count - 1, &[] as &[glib::BoxedAnyObject]);
        }
        self.bound.borrow_mut().clear();
        // Ids go on from where they were, so a document an editor tab still
        // holds never names a row of the next conversation.
        let next = self.model.borrow().next_id();
        *self.model.borrow_mut() = model::Model::starting_at(next);
        self.reset_agents();
        self.keyed_notes.borrow_mut().clear();
        self.lit.borrow_mut().take();
        self.sync_placeholder();
        self.last_prompt.borrow_mut().take();
        self.pinned_float.set_visible(false);
        // The pill pointed at a row that is gone (David, 2026-09-08:
        // "Overlay buttons, like 'Open item' in chat, should go away when
        // no longer relevant").
        self.sync_open_jump();
        self.transcript_log.borrow_mut().clear();
        self.transcript_dropped.set(0);
        // The banner is a claim about the rows under it, so it goes with
        // them. A chat whose first spawn could not reach its session (the
        // container was not up yet) shows the stash, and the respawn beside
        // its files then loads the real conversation over it: the notice
        // that stayed up said "the agent has no memory of it" over a
        // conversation the agent had just replayed, every launch (David,
        // 2026-09-23). And a later fresh session may offer the stash again,
        // since what it was drawn over is gone.
        self.stash_replayed.set(false);
    }

    /// Wire the owning tab strip: `persist` fires when this chat's
    /// restorable identity changes (session, agent, model, permission
    /// mode) and `busy` while a turn is in flight.
    pub fn set_hooks(&self, persist: PersistHook, busy: BusyHook) {
        *self.on_persist.borrow_mut() = Some(persist);
        *self.on_busy.borrow_mut() = Some(busy);
    }

    /// Hits in the transcript (SEARCH.md): the row each is in, by its
    /// place in the transcript, and the matching line. Every row, drawn or
    /// not — a row's text is its data. The complete count comes back
    /// whatever `cap` is; `cap` bounds the lines kept for a listing, and 0
    /// asks for the count alone.
    pub fn search_transcript(
        &self,
        query: &taste_core::search::Query,
        cap: usize,
    ) -> (usize, Vec<TranscriptHit>) {
        let mut count = 0;
        let mut hits = Vec::new();
        let items = self.items();
        let model = self.model.borrow();
        for (position, entry) in items.into_iter().enumerate() {
            let (text, at) = match &entry {
                Item::Row(id) => match model.row(*id) {
                    Some(row) => (row.text(), Some(row.at)),
                    None => continue,
                },
                // The foot: no words of its own.
                Item::Widget(_) => continue,
            };
            let (n, lines) = taste_core::search::search_text(&text, query, cap);
            count += n;
            for (_, line) in lines {
                if hits.len() < cap {
                    hits.push(TranscriptHit {
                        row: i32::try_from(position).unwrap_or(i32::MAX),
                        text: line,
                        at,
                    });
                }
            }
        }
        (count, hits)
    }

    /// Every item of the transcript, in order, the foot left out.
    fn items(&self) -> Vec<Item> {
        let count = self.store.n_items().saturating_sub(1);
        (0..count)
            .filter_map(|position| self.item_at(position))
            .collect()
    }

    /// The transcript's item at `position`.
    fn item_at(&self, position: u32) -> Option<Item> {
        self.store
            .item(position)
            .and_downcast::<glib::BoxedAnyObject>()
            .map(|object| object.borrow::<Item>().clone())
    }

    /// Where `item` is in the transcript.
    fn position_of(&self, item: &Item) -> Option<u32> {
        // From the end: what is asked about is the newest, most often.
        (0..self.store.n_items())
            .rev()
            .find(|position| match (self.item_at(*position), item) {
                (Some(Item::Row(a)), Item::Row(b)) => a == *b,
                (Some(Item::Widget(a)), Item::Widget(b)) => a == *b,
                _ => false,
            })
    }

    /// The widget `item` is drawn as, while the list has it bound.
    fn item_widget(&self, item: &Item) -> Option<gtk::Widget> {
        match item {
            Item::Row(id) => self
                .bound
                .borrow()
                .get(id)
                .map(|(_, view)| view.widget.clone()),
            Item::Widget(widget) => Some(widget.clone()),
        }
    }

    /// How many transcript lines match, from the text mirror the
    /// orchestration tools read — a few hundred strings, no widgets — for
    /// the conversations that are not on screen and need only a count.
    pub fn count_in_transcript(&self, query: &taste_core::search::Query) -> usize {
        self.transcript_log
            .borrow()
            .iter()
            .filter(|line| query.matches(&line.text))
            .count()
    }

    /// Bring a transcript row into view — a search hit activated. The
    /// scroll anchor lets go, so the next streamed line does not yank the
    /// view back to the end, and the row is lit for a moment.
    pub fn scroll_to_transcript_row(&self, row: i32) {
        let Some(item) = u32::try_from(row).ok().and_then(|row| self.item_at(row)) else {
            return;
        };
        // Lit once it is where it was asked for, for as long as it takes
        // to find it.
        self.scroll_to_item_then(&item, 24.0, |widget| {
            widget.add_css_class("search-hit");
            let widget = widget.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(1400), move || {
                widget.remove_css_class("search-hit");
            });
        });
    }

    /// Whether a turn is in flight — what the fleet view's busy indicator
    /// is showing for this chat's environment.
    pub fn is_busy(&self) -> bool {
        self.busy.get()
    }

    /// Whether a prompt submitted now would wait for the agent rather than
    /// reach it: no agent in the chat yet, one coming up. A notice that
    /// is only true now — a rebuild's nudge — is not worth holding.
    pub fn would_hold(&self) -> bool {
        matches!(delivery(self.send_facts()), Delivery::Hold)
    }

    /// Whether this chat is stopped on a question only the user can
    /// answer: an unanswered permission request, or a sign-in it cannot
    /// perform for itself.
    ///
    /// Both, not just the permission — the distinction the fleet cares
    /// about is "will this move again without me", and a chat waiting to be
    /// signed in will not. It is the same pair notify.rs refuses to
    /// withdraw on focus, for the same reason.
    ///
    /// This is what lights the attention marker on the environment's row in
    /// the panel. With one chat per environment and only the selected one on
    /// screen, an unseen chat is exactly the one that would otherwise wait
    /// unnoticed, so the fact has to leave the pane.
    ///
    /// Two O(1) reads of state this pane already owns, so a row can ask per
    /// render.
    ///
    /// Deliberately wider than [`ChatPane::chat_facts`]'s
    /// `AwaitingPermission`, which is the narrower thing the orchestration
    /// contract names and reports for the permission case alone. Not drift:
    /// one is a light in a sidebar, the other is a state token an
    /// orchestrator branches on, and widening that token is a change to the
    /// tool surface rather than to this panel.
    pub fn awaits_user(&self) -> bool {
        self.card_up() || self.needs_auth.get()
    }

    /// Where this chat's next agent gets spawned: its environment's
    /// checkout, socket and mode, read fresh because the mode moves under
    /// us (a container coming up unlocks the workspace mid-conversation).
    fn aim(&self) -> AgentAim {
        // The one place that decides it, which the keeper asks too.
        taste_serve::aim::aim(
            self.workspace.root(),
            self.environment.clone(),
            self.environments.get(&self.environment).as_deref(),
            &self.bridge_command,
        )
    }

    /// Whether this chat's agent is outside a container that is coming
    /// up, so it will be replaced by one inside: the environment is still
    /// starting, or running without having said yet whether it can host
    /// an agent.
    fn container_on_its_way(&self) -> bool {
        use taste_devcontainer::{AgentHosting, SupervisorState};
        if self.relocated.get() {
            return false;
        }
        let Some(supervisor) = self.environments.get(&self.environment) else {
            return false;
        };
        match supervisor.state() {
            SupervisorState::Preparing { .. }
            | SupervisorState::Building
            | SupervisorState::Starting => true,
            SupervisorState::Running { .. } => {
                !matches!(supervisor.agent_hosting(), AgentHosting::No { .. })
            }
            _ => false,
        }
    }

    /// Where this chat's next agent PROCESS runs: inside its environment's
    /// container when that container is up and can host it, outside-confined
    /// otherwise.
    ///
    /// Separate from [`Self::aim`] on purpose — the aim is the address and
    /// is identical either way, which is exactly why a chat can move between
    /// the two topologies and keep its conversation. Everything here is read
    /// fresh at spawn time, because all of it moves under us.
    ///
    /// Four things must all hold, and each `None` below is a chat that keeps
    /// working rather than one that breaks:
    ///
    /// - the IDE is not itself inside a container (self-hosting already runs
    ///   the agent beside the files, and there is no podman in there);
    /// - this environment has a supervisor with a container up — *any*
    ///   container, the project's or the IDE's baseline. The question here
    ///   is "is there somewhere to be", not "whose config is in force":
    ///   [`taste_core::ExecContext::is_container`] answers the second and
    ///   stays the mode predicate that [`Self::aim`] reports, but an agent
    ///   in the baseline is beside the files and an agent outside it is
    ///   not, which is the whole of what this decides;
    /// - that container answered yes when asked whether it can host an agent
    ///   — node, a writable agent home, and a channel the IDE answers on;
    /// - that channel is still up, because its in-container endpoints are
    ///   the agent's only route to the IDE's tools and to the credential it
    ///   spends. Relocating a Claude agent away from a reachable proxy would
    ///   trade a working chat for a topology.
    fn relocation(&self, spec: &taste_acp::AgentSpec) -> Option<taste_acp::Relocation> {
        use taste_serve::aim::Outside;
        let supervisor = self.environments.get(&self.environment)?;
        // The one place that decides it, which the keeper asks too, so the
        // agent it attaches to is the one this chat started
        // (docs/spikes/agent-continuity.md).
        match taste_serve::aim::relocation(&supervisor, spec, taste_serve::aim::Hosting::Asked) {
            Ok(relocation) => Some(relocation),
            Err(Outside::InsideContainer | Outside::NoExecTarget) => None,
            // `Unknown` is not `No`: the probe simply has not come back, and
            // the environment republishes `Running` when it does, which is
            // when this chat gets its second look. The gate holds every
            // spawn for it (`ensure_client` asks `container_gate`), because
            // an agent outside its container sees an empty, read-only
            // stand-in where its checkout should be, and its answers read
            // as file permission errors. What still reaches here is a live
            // agent's topology being weighed, where nothing starts at all,
            // or a chat that gave up on its container — so it is logged,
            // not a row: "starts outside it" was untrue in the first, and
            // in both a transient written into the record for good.
            Err(Outside::NotAnswered) => {
                tracing::info!(
                    "chat {}: not relocated — its container has not yet answered whether it \
                     can host an agent",
                    self.environment
                );
                None
            }
            Err(Outside::Refused(reason)) => {
                self.report_hosting_refusal(&reason);
                None
            }
            // `AgentHosting::Yes` means a channel answered a probe on this
            // container, but a helper can die (a `podman restart`, an OOM)
            // between then and now — and an agent pointed at a socket
            // nothing serves is the exact failure relocation exists to
            // remove.
            Err(Outside::NoChannel) => {
                self.report_hosting_refusal(
                    "this environment's channel to the IDE is not up — the chat's agent \
                     stays outside the container, where it can still reach the IDE's \
                     tools and the auth proxy",
                );
                None
            }
        }
    }

    /// Whether this chat's session serves the ACP terminal extension, and
    /// with what.
    ///
    /// **The gate is relocation's gate**, which is the point: the position
    /// ENVIRONMENTS.md changed is about one topology only. Client-served
    /// terminals are justified exactly where the agent process already runs
    /// beside the files in this environment's container — there they add
    /// *visibility* of commands the agent can already run, and no
    /// authority. Outside-confined (this environment is down, or its
    /// container cannot host an agent) they would be a genuinely new route
    /// into a container, which is what ARCHITECTURE.md's "no third route to
    /// a process" refused and still refuses — and with no container at all
    /// there is no exec target, so there is nothing to advertise.
    ///
    /// Deriving it from the relocation this same spawn computed — rather
    /// than re-deciding from `AgentHosting` — is deliberate: two predicates
    /// that have to agree eventually do not.
    ///
    /// Self-hosting is the one case relocation does not cover and this
    /// does. There the IDE's own container IS the primary environment, so
    /// the agent is already beside the files without a `podman exec` to get
    /// it there; the condition ("the agent runs in this environment's
    /// container") holds, and terminals are as justified as they are after
    /// a relocation.
    fn terminal_host(
        &self,
        relocation: Option<&taste_acp::Relocation>,
    ) -> Option<taste_acp::TerminalHost> {
        let environment = self.environment.clone();
        let supervisor = self.environments.get(&environment)?;
        let self_hosted =
            taste_acp::sandbox::inside_container() && supervisor.exec().is_container();
        if relocation.is_none() && !self_hosted {
            return None;
        }
        Some(taste_acp::TerminalHost {
            environment,
            // This environment's own context, so a reload re-points the
            // agent's terminals and its `ide_exec` together and neither
            // holds a container id of its own.
            exec: supervisor.exec().clone(),
            // The environment's checkout at its host path, which relocation
            // made the container path too — no translation, by design.
            cwd: supervisor.checkout().path().to_path_buf(),
            roster: self.workspace.shells.clone(),
            files: supervisor.files(),
        })
    }

    /// Is this chat's environment on its way somewhere? Building and
    /// starting are the two states that will produce a settled one shortly,
    /// and the only two worth waiting for rather than reacting to.
    /// Whether the agent's connection closing now is its environment's
    /// doing: a rebuild under way, or a relocated agent whose container
    /// stopped (the supervisor gives up the exec target before its
    /// teardown for exactly this reading). Not a failure of the agent's.
    fn closed_by_environment(&self) -> bool {
        self.environment_in_transition() || (self.relocated.get() && !self.has_exec_target())
    }

    /// The id of the container this chat's environment runs, while it runs.
    fn running_container(&self) -> Option<String> {
        self.environments
            .get(&self.environment)
            .and_then(|s| match s.state() {
                taste_devcontainer::SupervisorState::Running { container_id, .. } => {
                    Some(container_id)
                }
                _ => None,
            })
    }

    /// Whether the container the agent was started in has been replaced by
    /// another: a rebuild beside it swapped, and the agent went with the
    /// old one. By the time the attachment gives up on it the swap is
    /// over, so the environment reads as running, not in transition.
    fn container_replaced(&self) -> bool {
        let started_in = self.agent_container.borrow().clone();
        self.relocated.get()
            && started_in.is_some_and(|was| self.running_container().is_some_and(|now| now != was))
    }

    fn environment_in_transition(&self) -> bool {
        let environment = self.environment.clone();
        self.environments.get(&environment).is_some_and(|s| {
            matches!(
                s.state(),
                taste_devcontainer::SupervisorState::Building
                    | taste_devcontainer::SupervisorState::Starting
                    | taste_devcontainer::SupervisorState::Preparing { .. }
            )
        })
    }

    /// Re-read this chat's environment and say what a send would do.
    ///
    /// For the moment a pane is shown: lifecycle events update this pane
    /// as they arrive, but a chat the user has just switched to has not
    /// had one since whatever happened last.
    pub fn refresh_environment_state(&self) {
        self.sync_revive_bar();
        self.sync_ready_status();
    }

    /// What the header should say about this chat's environment.
    ///
    /// The predicate is `has_exec_target` — the same one
    /// [`Self::relocation`] asks — so the header cannot claim a state the
    /// topology decision disagrees with. A chat with no supervisor at all
    /// has nothing to report and reads as `Up`: the environment is not the
    /// subject of that chat's header.
    /// What a move under way is doing to this chat's environment, in the
    /// words its state says it in — "moving to a VM on the current
    /// release" — or `None` when it is not moving
    /// (`Supervisor::begin_move`).
    fn moving_words(&self) -> Option<String> {
        let supervisor = self.environments.get(&self.environment)?;
        if !supervisor.is_moving() {
            return None;
        }
        match supervisor.state() {
            taste_devcontainer::SupervisorState::Preparing { what } => what
                .split_once(": ")
                .map(|(head, _)| head.to_string())
                .filter(|head| head.starts_with("moving ")),
            _ => None,
        }
        .or_else(|| Some("moving to another VM".to_string()))
    }

    fn environment_reading(&self) -> EnvReading {
        let Some(supervisor) = self.environments.get(&self.environment) else {
            return EnvReading::Up;
        };
        if self.environment_in_transition() {
            return EnvReading::Starting;
        }
        if supervisor.exec().has_exec_target() {
            EnvReading::Up
        } else {
            EnvReading::Down
        }
    }

    /// Keep an idle session's header honest as its environment moves under
    /// it.
    ///
    /// Only when there is a live session sitting idle: a turn in flight
    /// owns the line ("working…"), and a session still connecting is
    /// already saying so. Both of those are about to write the line again
    /// anyway.
    fn sync_ready_status(&self) {
        if self.busy.get() || self.client.borrow().is_none() || self.session_info.borrow().is_none()
        {
            return;
        }
        self.set_status(&ready_status(
            &self.environment.to_string(),
            self.environment_reading(),
            false,
        ));
    }

    /// Keep the line above the composer honest about what a send will do.
    ///
    /// Three readings, and no fourth: the container is up and there is
    /// nothing to say; it is on its way, which is the existing honest
    /// starting state and the queue behind it; or it is down, and sending
    /// is what starts it.
    fn sync_revive_bar(&self) {
        // The probe's pose of this line holds against the environment's
        // own state, which in a probe is not starting.
        if matches!(
            std::env::var("TASTE_PROBE_CHAT").as_deref(),
            Ok("starting" | "loading-sent" | "parked")
        ) {
            return;
        }
        let Some(supervisor) = self.environments.get(&self.environment) else {
            self.revive_bar.set_reveal_child(false);
            return;
        };
        let state = supervisor.state();
        let queued = self.revive_queue.borrow().len();
        let name = &self.environment;
        // With nothing held, the loading page (or the working line) is
        // already saying what the environment is doing, and saying it
        // twice — "primary is starting…" under "Starting the
        // environment's container" — is noise. A held message keeps the
        // line: when it goes is the fact it adds.
        let loading = self.loading.borrow().is_some();
        let text = if queued == 0 && loading {
            self.revive_bar.set_reveal_child(false);
            return;
        } else if self.environment_in_transition() {
            // A move says it is one: "starting" over an environment that
            // was running a minute ago, and is minutes from running again,
            // explained nothing.
            let doing = self
                .moving_words()
                .unwrap_or_else(|| "starting".to_string());
            match queued {
                0 => format!("{name} is {doing}…"),
                1 => format!("{name} is {doing} — your message sends when it is up"),
                n => format!("{name} is {doing} — {n} messages send when it is up"),
            }
        } else if revive_wanted(&state, true) {
            match queued {
                0 => format!("{name} is stopped — sending will start it"),
                _ => format!("{name} is stopped — starting it now"),
            }
        } else {
            self.revive_bar.set_reveal_child(false);
            return;
        };
        self.revive_label.set_label(&text);
        self.revive_bar.set_reveal_child(true);
    }

    /// Whether a send has to start this chat's environment first — the
    /// supervisor, and whether it is already on its way (queue behind it,
    /// do not ask for a second start: one intent, one lifecycle run).
    fn revive_wanted_now(&self) -> Option<(std::sync::Arc<taste_devcontainer::Supervisor>, bool)> {
        let supervisor = self.environments.get(&self.environment)?;
        let starting = self.environment_in_transition();
        if !starting && !revive_wanted(&supervisor.state(), true) {
            return None;
        }
        Some((supervisor, starting))
    }

    /// This chat's answer to "can a prompt go right now", as [`delivery`]
    /// and [`flush_wanted`] read it.
    fn send_facts(&self) -> SendFacts {
        SendFacts {
            live_agent: self.client.borrow().is_some(),
            awaiting_container: self.container_wait.get() == ContainerWait::Waiting,
            environment_in_transition: self.environment_in_transition(),
            held_ahead: !self.revive_queue.borrow().is_empty(),
        }
    }

    /// Put an accepted send on its card and on the hold queue, to be handed
    /// over when this chat has an agent to hand it to.
    ///
    /// This starts nothing. The three callers differ only in what they did
    /// *before* getting here: a typed send into a stopped environment
    /// starts the container itself (`send_from`, the one user gesture that
    /// may), an orchestrator's send is held behind a container something
    /// else already started (`submit_prompt`), and a prompt orphaned by a
    /// dead process is held behind the reconnect (`SessionEvent::Closed`).
    /// Every card for a message not yet answered — held for a container,
    /// or sent and waiting its turn — back at the bottom of the transcript
    /// if a clear took it. In the order they were written.
    fn reattach_pending_cards(&self) {
        let held: Vec<(
            model::PromptId,
            String,
            Vec<(String, ContentBlock)>,
            model::Delivery,
        )> = self
            .revive_queue
            .borrow()
            .iter()
            .map(|item| {
                (
                    item.prompt.clone(),
                    item.text.clone(),
                    item.attachments.clone(),
                    model::Delivery::Held(item.label.clone()),
                )
            })
            .chain(
                self.pending_prompts
                    .borrow()
                    .iter()
                    .filter(|prompt| !prompt.taken)
                    .map(|prompt| {
                        (
                            prompt.prompt.clone(),
                            prompt.text.clone(),
                            prompt.attachments.clone(),
                            self.starts_as(&prompt.queued, &prompt.text),
                        )
                    }),
            )
            .collect();
        let ours: Vec<model::PromptId> = held.iter().map(|(id, ..)| id.clone()).collect();
        for (id, text, attachments, delivery) in held {
            if self.model.borrow().prompt_row(&id).is_none() {
                self.show_prompt(&id, &text, &attachments, delivery);
            }
        }
        // On their way in the record, and in nobody's hands here: the IDE
        // closed before the agent took them.
        let stranded: Vec<model::PromptId> = self
            .model
            .borrow()
            .in_flight()
            .into_iter()
            .filter(|id| !ours.contains(id))
            .collect();
        for id in stranded {
            self.update_model(|model| model.set_delivery(&id, model::Delivery::Undelivered));
        }
    }

    fn hold_send(
        self: &Rc<Self>,
        text: &str,
        attachments: Vec<(String, ContentBlock)>,
        for_the_environment: bool,
        typed: bool,
    ) {
        self.hold_send_at(
            text,
            attachments,
            for_the_environment,
            typed,
            None,
            false,
            None,
        );
    }

    /// [`Self::hold_send`], for a message written earlier (`written`, when
    /// it was) and, with `first`, held ahead of everything already held.
    #[allow(clippy::too_many_arguments)]
    fn hold_send_at(
        self: &Rc<Self>,
        text: &str,
        attachments: Vec<(String, ContentBlock)>,
        for_the_environment: bool,
        typed: bool,
        written: Option<taste_core::queued::Queued>,
        first: bool,
        prompt: Option<model::PromptId>,
    ) {
        // To the bottom for the user's own send, which is their act; an
        // orchestrator's, or one put back after the agent died, leaves a
        // reader where they are.
        if typed && prompt.is_none() {
            self.stick_to_bottom.set(true);
            self.jump_banner.set_reveal_child(false);
        }

        // The card goes in now: the send was accepted, and a message that
        // vanished from the composer without appearing in the transcript
        // would read as lost.
        let written = written.unwrap_or_else(|| self.written_here());
        let label = holding_label(&self.environment.to_string(), for_the_environment);
        // The prompt it was, when it is one coming back from an agent that
        // died under it: the same card, waiting again.
        let id = match prompt {
            Some(id) => {
                self.update_model(|model| {
                    model.set_delivery(&id, model::Delivery::Held(label.clone()))
                });
                id
            }
            None => {
                let id = new_prompt_id();
                self.show_prompt(
                    &id,
                    text,
                    &attachments,
                    model::Delivery::Held(label.clone()),
                );
                let mut blocks: Vec<ContentBlock> =
                    attachments.iter().map(|(_, block)| block.clone()).collect();
                if !text.trim().is_empty() {
                    blocks.push(ContentBlock::Text(TextContent::new(text.to_string())));
                }
                for record in prompt_records(&id, &blocks) {
                    self.record(record);
                }
                id
            }
        };
        let item = QueuedSend {
            prompt: id,
            text: text.to_string(),
            attachments,
            label,
            written,
            typed,
        };
        if first {
            self.revive_queue.borrow_mut().push_front(item);
        } else {
            self.revive_queue.borrow_mut().push_back(item);
        }
        self.sync_revive_bar();
    }

    fn start_container(&self, supervisor: &std::sync::Arc<taste_devcontainer::Supervisor>) {
        let supervisor = supervisor.clone();
        let events = self.workspace.events.clone();
        let env = self.environment.clone();
        crate::runtime::runtime().spawn(async move {
            if let Err(e) = supervisor.start().await {
                events.publish(taste_core::Event::Toast(format!("{env}: {e:#}")));
            }
        });
    }

    /// An agent came up: hand over everything held for one.
    ///
    /// Called from both ends of the wait — the environment settling
    /// (`on_environment_state`) and the session reaching `Ready`. The
    /// second matters as much as the first: an agent that died on its way
    /// up comes back through the reconnect rather than through a lifecycle
    /// event, and a queue that only ever drained on the latter held the
    /// first prompt of a start forever (i-0011).
    fn flush_revive_queue(self: &Rc<Self>) {
        if self.revive_queue.borrow().is_empty() {
            return;
        }
        // Not to an agent about to be replaced: the one outside a
        // container that is coming up is swapped for one inside as soon as
        // it is, and a message handed to the first was answered by the
        // second with its card gone from under it. The queue drains at that
        // agent's `Ready`.
        if self.container_on_its_way() {
            self.sync_revive_bar();
            return;
        }
        // `activate` first: the whole point of holding was to have an agent
        // to hand these to, and this is the moment to ask for one.
        self.activate();
        if !flush_wanted(self.send_facts()) {
            // Still on its way, or `ensure_client` has said why it is not
            // coming. Either way the messages stay queued rather than being
            // dropped into a session that does not exist.
            self.sync_revive_bar();
            return;
        }
        let queued: Vec<QueuedSend> = self.revive_queue.borrow_mut().drain(..).collect();
        for item in queued {
            // `activate` above may have cleared the transcript out from
            // under this card: a resumed session's history replaces what
            // is on screen, and a prompt not sent yet is in no history.
            // So it comes back at the bottom, which is where the thing
            // about to be sent belongs. This is what left the user's own
            // message off screen while the agent answered it (David,
            // 2026-09-08: "when I sent a chat message that woke up my
            // primary env, it seemed to get the message, but it's not in
            // the chat").
            if self.model.borrow().prompt_row(&item.prompt).is_none() {
                self.show_prompt(
                    &item.prompt,
                    &item.text,
                    &item.attachments,
                    model::Delivery::Held(item.label.clone()),
                );
            }
            let mut blocks: Vec<ContentBlock> = item
                .attachments
                .iter()
                .map(|(_, block)| block.clone())
                .collect();
            if !item.text.trim().is_empty() {
                blocks.push(ContentBlock::Text(TextContent::new(item.text.clone())));
            }
            // Written a while ago, maybe: if it waits behind a turn now, the
            // note says how long, from when it was written.
            let starts = if self.stop_button.get_visible() {
                self.starts_as(&Some(item.written.clone()), &item.text)
            } else {
                model::Delivery::Sent
            };
            let result = self.send_blocks(&item.prompt, blocks, Some(item.written.clone()));
            match result {
                Ok(()) => {
                    self.mark_session_content();
                    if starts == model::Delivery::Queued {
                        self.offer_nudge();
                    }
                    self.update_model(|model| model.set_delivery(&item.prompt, starts));
                    let text = item.text.trim().to_string();
                    self.pending_prompts.borrow_mut().push_back(PendingPrompt {
                        // Back where it came from if it is orphaned again,
                        // rather than changing owners on the way through.
                        unfinished: if item.typed {
                            Unfinished::Composer(text.clone())
                        } else {
                            Unfinished::Requeue(text.clone())
                        },
                        prompt: item.prompt,
                        text,
                        attachments: item.attachments,
                        queued: Some(item.written),
                        joined: false,
                        taken: false,
                    });
                    self.stop_button.set_visible(true);
                    self.set_busy(true);
                    self.set_status("working…");
                }
                Err(e) => self.deliver(&item.prompt, model::Delivery::NotSent(e.to_string())),
            }
        }
        self.sync_revive_bar();
    }

    /// Say once, in the transcript, why this chat's agent is not running
    /// beside its files. Repeating it on every reconnect would bury the
    /// conversation under a fact that has not changed.
    /// Whether a spawn now would relocate, asked without saying anything:
    /// [`Self::relocation`]'s gates, less its notes. A refused launch
    /// waiting for its container asks this on every settled state, and
    /// `relocation` answering it wrote "agent not relocated … starts
    /// outside it" when nothing was starting at all (2026-09-28).
    fn could_relocate(&self) -> bool {
        if taste_acp::sandbox::inside_container() {
            return false;
        }
        let Some(supervisor) = self.environments.get(&self.environment) else {
            return false;
        };
        supervisor.exec().has_exec_target()
            && matches!(
                supervisor.agent_hosting(),
                taste_devcontainer::AgentHosting::Yes
            )
            && supervisor.channel_paths().is_some()
    }

    /// Ask this chat's container whether it can host the agent, when its
    /// container is up and nobody knows yet. The supervisor republishes
    /// `Running` with the answer, which is what releases a held agent and
    /// a held launch, and it coalesces askers: the registry and this can
    /// both ask, and one probe runs.
    fn ask_hosting(&self) {
        let Some(supervisor) = self.environments.get(&self.environment) else {
            return;
        };
        if !matches!(
            supervisor.state(),
            taste_devcontainer::SupervisorState::Running { .. }
        ) || supervisor.agent_hosting() != taste_devcontainer::AgentHosting::Unknown
        {
            return;
        }
        crate::runtime::runtime().spawn(async move {
            supervisor.probe_agent_hosting().await;
        });
    }

    /// Where this chat's container stands, for an agent that could not run
    /// in it: why it is not there, and what brings it. `None` with no
    /// supervisor, where nothing will come up.
    fn container_standing(&self) -> Option<String> {
        use taste_devcontainer::{AgentHosting, SupervisorState};
        let supervisor = self.environments.get(&self.environment)?;
        if let Some(why) = self.environments.paused_vm_of(&self.environment) {
            return Some(format!("its VM is paused: {why}"));
        }
        if supervisor.exec().has_exec_target() {
            return Some(match supervisor.agent_hosting() {
                AgentHosting::No { reason } => {
                    format!("its container is up but cannot host it: {reason}")
                }
                AgentHosting::Unknown => "its container is up and is being asked whether it \
                                          can host the agent, which starts there when it answers"
                    .into(),
                AgentHosting::Yes => "its container's channel to the IDE is not up; the agent \
                                      starts in the container once it is"
                    .into(),
            });
        }
        Some(match supervisor.state() {
            SupervisorState::Stopped => {
                "its container is stopped; the agent starts in it when it is started".into()
            }
            SupervisorState::Failed { .. } => {
                "its container did not come up; the agent starts in it once a rebuild does".into()
            }
            _ => "its container is not up yet; the agent starts in it once it is".into(),
        })
    }

    /// The refused launch's note: what the spawn said about this machine,
    /// then where the container stands, read now.
    /// [`unsent_why`], from what this chat knows now: the container's
    /// refusal to host its agent, and a launch refused and not since
    /// retried into a live agent.
    fn unsent_why(&self) -> String {
        let refused = self.refused_error.borrow();
        let launch = self
            .refused_launch
            .borrow()
            .is_some()
            .then_some(refused.as_str());
        unsent_why(
            &self.agent_name(),
            self.hosting_refusal.borrow().as_deref(),
            launch,
        )
    }

    fn launch_refusal_note(&self) -> String {
        let error = self.refused_error.borrow().clone();
        match self.container_standing() {
            Some(standing) if self.refused_outside.get() => {
                format!("agent launch refused: {error}; {standing}")
            }
            _ => format!("agent launch refused: {error}"),
        }
    }

    /// A refused launch that the container settling did not release: say
    /// why, and do what can be done about it, rather than leaving a note
    /// that promises a start nothing is coming to make.
    ///
    /// Hosting `Unknown` is asked about (`ask_hosting`); hosting `No` is a
    /// final answer for this container, and the note now says so; hosting
    /// `Yes` with no readable channel is a helper that died or never
    /// started, and is reopened once per settled state.
    fn explain_held_launch(self: &Rc<Self>) {
        let Some(supervisor) = self.environments.get(&self.environment) else {
            return;
        };
        self.say_held_launch();
        if !supervisor.exec().has_exec_target() {
            return;
        }
        match supervisor.agent_hosting() {
            taste_devcontainer::AgentHosting::Unknown => self.ask_hosting(),
            taste_devcontainer::AgentHosting::No { .. } => {}
            // Paused, the one try would be spent on a VM that answers
            // nothing; it goes on with its state said again, which is
            // when the try is made.
            taste_devcontainer::AgentHosting::Yes
                if self.environments.paused_vm_of(&self.environment).is_some() => {}
            taste_devcontainer::AgentHosting::Yes => {
                if self.channel_retried.replace(true) {
                    return;
                }
                let task = crate::runtime::runtime()
                    .spawn(async move { supervisor.ensure_channel().await.map(|_| ()) });
                let weak = Rc::downgrade(self);
                glib::spawn_future_local(async move {
                    let result = task.await;
                    let Some(pane) = weak.upgrade() else { return };
                    match result {
                        Ok(Ok(())) => pane.retopologize(),
                        Ok(Err(e)) => {
                            // Final for this settled state: the page
                            // stops waiting, and the note says why.
                            pane.channel_failed.set(true);
                            pane.sync_loading();
                            let error = pane.refused_error.borrow().clone();
                            pane.note_keyed(
                                LAUNCH_NOTE,
                                &format!(
                                    "agent launch refused: {error}; its container is up, but \
                                     its channel to the IDE would not open: {e:#}"
                                ),
                            );
                        }
                        Err(_) => {}
                    }
                });
            }
        }
    }

    /// A refused launch's note, where it belongs. While the container is
    /// still coming (`container_loading`), the wait is the loading
    /// page's to say, and the refusal goes to the log: a row saying the
    /// launch was refused, under a page saying it is starting, was two
    /// stories about one wait, and the row outlived the wait as the
    /// transcript's first words (David, 2026-11-15). Once nothing more is
    /// coming the note is the plain failure. A note already in the
    /// transcript is rewritten either way, so it never goes stale.
    fn say_held_launch(&self) {
        let note = self.launch_refusal_note();
        let shown = self.keyed_notes.borrow().contains_key(LAUNCH_NOTE);
        let waiting = self.refused_outside.get() && self.container_loading().is_some();
        if shown || !waiting {
            self.note_keyed(LAUNCH_NOTE, &note);
        } else {
            tracing::info!("chat {}: {note}", self.environment);
        }
    }

    fn report_hosting_refusal(&self, reason: &str) {
        if self.hosting_refusal.borrow().as_deref() == Some(reason) {
            return;
        }
        *self.hosting_refusal.borrow_mut() = Some(reason.to_string());
        self.meta_row(&format!("agent not relocated: {reason}"));
    }

    /// This chat's environment changed lifecycle state: move the agent if
    /// the topology it should be running in has changed.
    ///
    /// **Settled states only.** A rebuild is stop → build → start, three
    /// events for one intent, and respawning on each would tear down a
    /// conversation twice on the way to the answer. `Building` and
    /// `Starting` are therefore ignored outright — the container is going
    /// somewhere and will say so when it arrives. That is the whole
    /// debounce: not a timer, but the observation that only settled states
    /// carry information about where the agent belongs.
    ///
    /// **Only when it changes something.** `Running` is republished when
    /// the hosting probe answers, so this runs more than once per start; a
    /// process already in the right topology is left alone.
    ///
    /// **Never mid-turn.** Relocating means killing the process, which
    /// would lose the turn in flight. The intent is remembered and acted on
    /// when the turn ends, which for a container that just came up is a few
    /// seconds later and invisible.
    ///
    /// The way DOWN needs no case here at all: an agent inside a container
    /// dies with it, and the existing bounded reconnect brings it back —
    /// outside-confined, because that is what the environment now is.
    pub fn on_environment_state(
        self: &Rc<Self>,
        state: &taste_core::event::DevcontainerStateEvent,
    ) {
        use taste_core::event::DevcontainerStateEvent as S;
        // The line above the composer tracks every state, transitional
        // ones included — "starting…" is exactly what a user who just sent
        // into a stopped environment is waiting to read.
        self.sync_revive_bar();
        self.sync_sign_in_availability();
        // ...and so does the header, for the same reason and before the
        // early return below: an environment on its way somewhere is the
        // most honest thing a live-but-idle session can be saying. A
        // respawn that follows writes the line again from `Ready`.
        self.sync_ready_status();
        if matches!(state, S::Building | S::Starting | S::Preparing { .. }) {
            // ...and the loading page's words, which follow every step.
            self.sync_loading();
            return;
        }
        // A settled state is a fresh chance to say why relocation was
        // declined, if it still is.
        self.hosting_refusal.borrow_mut().take();
        self.channel_retried.set(false);
        self.channel_failed.set(false);
        // A container this chat cannot move into until it is asked: one
        // adopted by a recheck the registry did not follow with a probe —
        // the config watcher's, the VM's change watcher's — published
        // `Running` with nobody asking, and every chat waiting on the
        // republish waited for ever.
        self.ask_hosting();
        // ...and new facts the agent cannot see from inside its confinement
        // — its mode, what is writable, what failed — so the next prompt
        // carries them (`orientation`).
        let settled = match state {
            S::Running { container_id, .. } => S::Running {
                container_id: container_id.clone(),
                change: None,
            },
            other => other.clone(),
        };
        if self.oriented_on.replace(Some(settled.clone())) != Some(settled) {
            self.orientation_due.set(true);
        }
        self.retopologize();
        // ...and the first moment an agent held back for its container can
        // start in it. Before the queue: the flush activates too, and this
        // is what decides whether that activation is allowed to spawn.
        // Parked — looked at, never started: up now, the agent starts in
        // it; still down, it stays parked, with nothing to say.
        if self.container_wait.get() == ContainerWait::Parked {
            let up = self
                .environments
                .get(&self.environment)
                .is_some_and(|s| s.exec().has_exec_target());
            if up {
                self.container_wait.set(ContainerWait::Idle);
                self.activate();
            }
        } else if self.container_wait.get() == ContainerWait::Waiting {
            let up = self
                .environments
                .get(&self.environment)
                .is_some_and(|s| s.exec().has_exec_target());
            match waited_for(up, state) {
                Waited::Up => {
                    self.container_wait.set(ContainerWait::Idle);
                    self.activate();
                }
                Waited::Coming => {}
                Waited::NotComing => {
                    // Nothing will come: say so once, and let the agent
                    // start outside rather than never: it reads and
                    // writes the checkout through the IDE
                    // (`policy::write_allowed`), with no shell, there being
                    // nothing to run one in.
                    let why = if matches!(state, S::Stopped) {
                        "is stopped"
                    } else {
                        "did not come up"
                    };
                    self.note(&format!(
                        "{} {why}, so this agent starts outside its container: no shell, \
                         though it reads and writes the checkout through the IDE. It moves \
                         into the container once one is up",
                        self.environment
                    ));
                    self.container_wait.set(ContainerWait::GaveUp);
                    self.activate();
                }
            }
        }
        // ...and an agent whose connection closed while its VM was paused,
        // now that it has gone on.
        if self.environments.paused_vm_of(&self.environment).is_none() {
            let resume = self.after_pause.borrow_mut().take();
            if let Some(resume) = resume {
                if self.client.borrow().is_none() {
                    self.ensure_client(resume);
                }
            }
        }
        // ...and the first moment a message held while it was down has
        // somewhere real to go.
        self.flush_revive_queue();
        self.sync_loading();
    }

    /// A reload this chat's agent asked for has finished. The agent lived
    /// in the container it asked to rebuild, died with it, and is coming
    /// back over `session/load` knowing nothing of the outcome — so the
    /// outcome is its next prompt, held until it is up if it is not yet,
    /// with the orientation that a settled environment already puts ahead
    /// of the next prompt saying where it now stands (David, 2026-09-16:
    /// "notify it when the relaunch is complete — and whether it was
    /// successful and how"). A chat with no agent coming gets the report
    /// as a note, so the record is there when one does.
    pub fn on_reload_report(self: &Rc<Self>, ok: bool, message: &str) {
        // The outcome is the situation's, the same words the orientation
        // ahead of it is made of: a reload can end OK with the IDE's
        // baseline running rather than the project's config, and a report
        // that said "in force" over an orientation saying "safe" left the
        // agent to work out which was true (David, 2026-10-08).
        let situation = self
            .environments
            .get(&self.environment)
            .map(|supervisor| supervisor.situation());
        let failure = situation.as_ref().and_then(|s| s.failure.clone());
        let on_project = situation.as_ref().is_none_or(|s| s.mode == "container");
        let text = rebuild_report(ok, on_project, message, failure.as_deref());
        // One outcome waits for the agent, the latest: two rebuilds while it
        // was down — a fault, then the fix rebuilt — queued two reports,
        // and the first would have told it of a fault already gone (David,
        // 2026-10-04: "Why is this queued twice?").
        self.withdraw_held_rebuild_reports();
        // The agent's turn ended on a question to the user, which is the
        // quiet point the swap waited for: the question stands, and the
        // outcome goes with the answer, ahead of it. Sent on its own it
        // started a turn that took the question's replies down and set the
        // agent to work on the report instead (David, 2026-12-19: "can we
        // have questions survive a rebuild?").
        if !self.pending_replies.borrow().is_empty() {
            *self.held_rebuild_report.borrow_mut() = Some(text);
            self.note("the rebuild finished; the agent hears how with your answer");
            return;
        }
        if self.submit_prompt(text.clone()).is_err() {
            self.note(&text);
        }
    }

    /// News the agent waits on (`Supervisor::take_wake_news`): the folder's
    /// changes all landed, for an agent told not to edit until a message
    /// said so. Mid-turn it rides on the next tool result, or comes back
    /// here when the turn ends; with a question open it goes with the
    /// user's answer, as a rebuild's outcome does; otherwise it is the
    /// next prompt, since an agent that ended its turn to wait has nothing
    /// else coming.
    pub fn on_news_waiting(self: &Rc<Self>) {
        if self.busy.get() || !self.pending_replies.borrow().is_empty() {
            return;
        }
        let Some(supervisor) = self.environments.get(&self.environment) else {
            return;
        };
        let Some(news) = supervisor.take_wake_news() else {
            return;
        };
        let text = format!("{news} If you stopped to wait for it, carry on now.");
        if self.submit_prompt(text).is_err() {
            supervisor.post_news(taste_devcontainer::supervisor::NEWS_CATCH_UP, news);
        }
    }

    /// Take every rebuild report still held for the agent out of the
    /// queue and the transcript. Never a message a person typed.
    fn withdraw_held_rebuild_reports(&self) {
        let withdrawn: Vec<QueuedSend> = {
            let mut queue = self.revive_queue.borrow_mut();
            let (stale, kept): (Vec<_>, Vec<_>) = queue
                .drain(..)
                .partition(|held| !held.typed && held.text.starts_with(REBUILD_REPORT_HEAD));
            queue.extend(kept);
            stale
        };
        for held in withdrawn {
            self.record_delivery(&held.prompt, "withdrawn", None);
            self.update_model(|model| model.remove_prompt(&held.prompt));
        }
        self.sync_revive_bar();
    }

    /// The proxy read the account's model listing and the top tier
    /// changed. Claude Code composes its picker from what the spawn gave
    /// it, so a pane spawned while the project had no working credential
    /// — the ordinary first launch, provisioned afterwards — is missing
    /// the row the listing now names, and no later read can add it to a
    /// running process. A respawn onto the same conversation can, and
    /// says so in the transcript (David, 2026-09-16: "Make it properly
    /// freshen the list once authorized to connect to Claude Code").
    ///
    /// Nothing happens for a pane with no process (its next spawn reads
    /// the listing fresh), a custom pane (its picker takes no row), or a
    /// pane whose spawn already had this row. A turn in flight is not
    /// interrupted for a picker: the respawn waits for it to end.
    pub fn on_models_refreshed(self: &Rc<Self>) {
        if self.client.borrow().is_none() {
            return;
        }
        let spec = self.agent_spec();
        if !taste_acp::authproxy::proxies(&spec) || spec.is_custom() {
            return;
        }
        let now = taste_acp::authproxy::top_tier_model_id();
        if now == *self.spawned_top_tier.borrow() {
            return;
        }
        if self.busy.get() {
            self.models_pending.set(true);
            return;
        }
        self.models_pending.set(false);
        let reason = match &now {
            Some(id) => format!("the account's model list now names {id}, so the picker has it"),
            None => "the account's model list changed, and the picker follows it".to_string(),
        };
        self.respawn_keeping_conversation(&reason);
    }

    /// Respawn if the live agent is in the wrong topology for what its
    /// environment now offers. Idempotent and cheap when nothing changed.
    fn retopologize(self: &Rc<Self>) {
        let live = self.client.borrow().is_some();
        let resume = self
            .persisted_session
            .borrow()
            .as_ref()
            .map(|(_, session)| session.clone());
        if !live {
            // Another client has the agent: it is asked for back by a send
            // or an activation, never by a settled state.
            if self.superseded.get() {
                return;
            }
            // The process is gone — it lived in a container that stopped,
            // or it crashed — and the environment has just settled, which
            // is the first moment a respawn can land somewhere real. The
            // budget resets because a settled environment is new
            // information, not another failed retry.
            if self.needs_auth.get() {
                return;
            }
            // A launch that was refused while the container came up is
            // launched once the container can take it, conversation or
            // none — not on every settled state before that, which is only
            // the same refusal said again (ConfigDetected settles with the
            // container still to start).
            //
            // Taken into a local first: a scrutinee's borrow lives through
            // the whole `if let`, and a launch refused again records itself
            // in this same cell (a panic, 2026-09-28).
            let refused = self.refused_launch.borrow_mut().take();
            if let Some(refused) = refused {
                if !self.could_relocate() {
                    *self.refused_launch.borrow_mut() = Some(refused);
                    self.explain_held_launch();
                    return;
                }
                self.reconnect_attempts.set(0);
                self.ensure_client(refused.or(resume));
                return;
            }
            let Some(resume) = resume else {
                // No conversation to carry: the user ended the session, or
                // never started one. Silence is the right answer.
                return;
            };
            self.reconnect_attempts.set(0);
            self.ensure_client(Some(resume));
            return;
        }
        let agents = builtin_agents();
        let index = (self.agent_picker.selected() as usize).min(agents.len() - 1);
        let wanted = self.relocation(&agents[index]).is_some();
        if wanted == self.relocated.get() {
            return;
        }
        // `busy`, not the working line's visibility: the row now hides while
        // a permission card is up, and a turn waiting on the user is still a
        // turn in flight.
        if self.busy.get() {
            // A turn is in flight. Killing it to change where the process
            // runs would cost the user work for no gain they asked for.
            self.relocation_pending.set(true);
            return;
        }
        self.relocation_pending.set(false);
        // The conversation does not restart; the process does. Same agent,
        // same settings, same session id — `session/load` carries the
        // history across, exactly as `bind_environment` does for a change
        // of address.
        self.reset_session(false);
        self.ensure_client(resume);
        self.set_status(if wanted {
            "now running in its environment's container"
        } else {
            "now running outside the container"
        });
    }

    /// Is this the tab the user is looking at? Only the selected chat
    /// raises window-level toasts, because their actions come back to
    /// whichever pane is selected.
    pub fn set_selected(&self, selected: bool) {
        self.selected.set(selected);
    }

    fn notify_persist(&self) {
        // Everything that changes what this chat IS comes through here —
        // the agent, the session, the role — so the header's identity is
        // redrawn from one place rather than from each of them.
        self.refresh_identity();
        let hook = self.on_persist.borrow().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// This chat as restorable state: which agent, which conversation,
    /// which session settings.
    pub fn chat_entry(&self) -> taste_core::state::ChatEntry {
        let persisted = self.persisted_session.borrow().clone();
        taste_core::state::ChatEntry {
            agent_id: Some(match &persisted {
                Some((agent, _)) => agent.clone(),
                None => self.agent_id(),
            }),
            session_id: persisted.map(|(_, session)| session),
            model_value: self.model_value.borrow().clone(),
            permission_mode: self.permission_mode.borrow().clone(),
            config_values: self.config_values.borrow().clone(),
            auto_approve: self.approval_picker.is_active(),
            restart_when_silent: self.restart_picker.is_active(),
            environment: self.environment.clone(),
            guidance_seen: self.guidance_seen.get(),
        }
    }

    /// The registry id of the agent this chat is set to.
    pub fn agent_id(&self) -> String {
        let agents = builtin_agents();
        let index = (self.agent_picker.selected() as usize).min(agents.len() - 1);
        agents[index].id.clone()
    }

    /// Adopt a persisted tab's settings WITHOUT connecting: the agent, its
    /// session id (armed for `session/load` on first activation), and the
    /// per-chat model, permission mode and auto-approve choices.
    ///
    /// Lazy on purpose. Restoring five tabs at startup must cost five tab
    /// labels, not five agent processes; the conversation comes back when
    /// the user opens the tab, through exactly today's `ensure_client`.
    pub fn arm_from_entry(&self, entry: &taste_core::state::ChatEntry) {
        let entry = entry.clone();
        if let Some(agent_id) = &entry.agent_id {
            let agents = builtin_agents();
            if let Some(index) = agents.iter().position(|a| a.id == *agent_id) {
                self.syncing.set(true);
                self.agent_picker.set_selected(index as u32);
                self.syncing.set(false);
            }
        }
        *self.model_value.borrow_mut() = entry.model_value.clone();
        *self.permission_mode.borrow_mut() = entry.permission_mode.clone();
        self.guidance_seen.set(entry.guidance_seen);
        *self.config_values.borrow_mut() = entry.config_values.clone();
        self.syncing.set(true);
        self.approval_picker.set_active(entry.auto_approve);
        self.restart_picker.set_active(entry.restart_when_silent);
        self.syncing.set(false);
        if let (Some(agent_id), Some(session_id)) = (&entry.agent_id, &entry.session_id) {
            *self.persisted_session.borrow_mut() = Some((agent_id.clone(), session_id.clone()));
            *self.pending_restore.borrow_mut() = Some(session_id.clone());
            self.set_status("opens this conversation");
        }
    }

    /// Bring this chat up: resume its armed conversation if it has one,
    /// otherwise start a fresh session. Idempotent — a live client is left
    /// alone — so it is safe on every tab selection.
    ///
    /// Eager at the point of first use: the user should be greeted by the
    /// sign-in invitation (or a ready session), never an inert empty box.
    pub fn activate(self: &Rc<Self>) {
        if self.hold_for_container(true) {
            return;
        }
        let resume = self.pending_restore.borrow_mut().take();
        self.ensure_client(resume);
    }

    /// [`Self::activate`] for a chat brought on screen, which is looking,
    /// not asking: its environment, not running, is not started for it —
    /// the agent is parked until something that means to start it does
    /// ([`ContainerWait::Parked`]).
    pub fn activate_for_view(self: &Rc<Self>) {
        if self.hold_for_container(false) {
            return;
        }
        let resume = self.pending_restore.borrow_mut().take();
        self.ensure_client(resume);
    }

    /// Hold the agent back until this environment's container is up, and
    /// start it if nothing has. Answers whether the agent is waiting.
    ///
    /// The user's own environment is exempt: its chat is the coordinator,
    /// and a coordinator that cannot speak until a container is up is a
    /// coordinator that cannot tell the user why. Everywhere else the
    /// agent belongs beside the files (CLAUDE.md → "where the agent runs
    /// follows VS Code"), and starting it outside first only to relocate
    /// it a minute later is a topology nobody asked for, paid for with a
    /// respawn and a `session/load`.
    ///
    /// It gives up rather than waiting forever: below the container rungs
    /// there is no podman and nothing will ever come up, and a build can
    /// fail. Either way the agent starts outside — which is what it did
    /// before this — and `retopologize` still moves it in if the container
    /// appears later.
    fn hold_for_container(self: &Rc<Self>, may_start: bool) -> bool {
        let (supervisor, facts) = self.gate_facts();
        match container_gate(facts) {
            Gate::Spawn => {
                self.container_wait.set(ContainerWait::Idle);
                false
            }
            Gate::GiveUp => {
                self.container_wait.set(ContainerWait::GaveUp);
                false
            }
            Gate::StartThenHold if !may_start => {
                self.container_wait.set(ContainerWait::Parked);
                self.sync_revive_bar();
                self.sync_loading();
                true
            }
            gate @ (Gate::StartThenHold | Gate::Hold) => {
                if gate == Gate::StartThenHold {
                    if let Some(supervisor) = &supervisor {
                        self.start_container(supervisor);
                    }
                }
                self.container_wait.set(ContainerWait::Waiting);
                self.sync_revive_bar();
                // A hold on a container that is up is a hold on its hosting
                // answer, which only a probe gives.
                self.ask_hosting();
                self.sync_loading();
                true
            }
        }
    }

    /// What [`container_gate`] is asked, read now, with the supervisor it
    /// was read from.
    fn gate_facts(
        &self,
    ) -> (
        Option<std::sync::Arc<taste_devcontainer::Supervisor>>,
        GateFacts,
    ) {
        let supervisor = self.environments.get(&self.environment);
        let facts = GateFacts {
            primary: self.environment.is_primary(),
            outside_possible: taste_acp::sandbox::runs_outside_a_container(
                &self.agent_spec().command,
            )
            .is_ok(),
            inside_container: taste_acp::sandbox::inside_container(),
            gave_up: self.container_wait.get() == ContainerWait::GaveUp,
            live_agent: self.client.borrow().is_some(),
            env: supervisor.as_ref().map(|s| EnvGate {
                has_exec_target: s.exec().has_exec_target(),
                hosting_unknown: s.agent_hosting() == taste_devcontainer::AgentHosting::Unknown,
                in_transition: self.environment_in_transition(),
                can_start: revive_wanted(&s.state(), true),
                settled_down: matches!(
                    s.state(),
                    taste_devcontainer::SupervisorState::Stopped
                        | taste_devcontainer::SupervisorState::Failed { .. }
                ),
            }),
        };
        (supervisor, facts)
    }

    /// Whether the agent is being held back for its container — what the
    /// orchestration reply says instead of waiting for a session that is
    /// not coming yet.
    pub fn awaiting_container(&self) -> bool {
        self.container_wait.get() == ContainerWait::Waiting
    }

    /// Whether this chat's environment has somewhere to run a command —
    /// which is also whether its agent could be living in a container.
    pub fn has_exec_target(&self) -> bool {
        self.environments
            .get(&self.environment)
            .is_some_and(|s| s.exec().has_exec_target())
    }

    /// End this chat for good: the ACP session goes, and so does the
    /// handle that would bring it back. The widgets go with the tab page.
    pub fn close(&self) {
        // Whatever the last turn produced, before the pane stops existing.
        self.flush_stash();
        self.reset_session(true);
        self.persisted_session.borrow_mut().take();
        // ...and so does everything it was holding for an agent it will
        // never have. The chat is being destroyed with its environment, so
        // there is nowhere for these to go — and leaving them would make
        // `something_is_owed` ask for a respawn against a clone that has
        // just been deleted.
        self.revive_queue.borrow_mut().clear();
        self.on_ready_once.borrow_mut().take();
    }

    /// Seed a brand-new chat's model from the one it was opened beside:
    /// "new chat, same setup" is what opening a tab means.
    ///
    /// The environment is NOT inherited. One chat has at most one
    /// environment and an environment backs at most one chat; a new tab
    /// opened beside a bound one starts in the primary, and asks for a
    /// world of its own if it wants one.
    pub fn inherit_settings(&self, from: &ChatPane) {
        // The agent is part of "same setup", and the upstream rides on it:
        // a tab opened beside a "Claude Code (Custom)" one is the custom
        // one too, and its own spawn mints its own placeholder for it.
        *self.model_value.borrow_mut() = from.model_value.borrow().clone();
        *self.permission_mode.borrow_mut() = from.permission_mode.borrow().clone();
        *self.config_values.borrow_mut() = from.config_values.borrow().clone();
        self.syncing.set(true);
        self.approval_picker
            .set_active(from.approval_picker.is_active());
        self.restart_picker
            .set_active(from.restart_picker.is_active());
        self.agent_picker.set_selected(from.agent_picker.selected());
        self.syncing.set(false);
    }

    fn auto_approve(&self) -> bool {
        self.approval_picker.is_active()
    }

    /// Whether the session's permission mode lets an edit in the working
    /// tree run without asking.
    fn edits_run_unasked(&self) -> bool {
        self.last_modes.borrow().as_ref().is_some_and(|modes| {
            ["acceptEdits", "auto", "bypassPermissions"]
                .iter()
                .any(|mode| modes.current_mode_id == SessionModeId::from(mode.to_string()))
        })
    }

    /// Whether the IDE may respawn this chat when a wake-up goes
    /// unanswered in silence. Read by `crate::coordinator` before it arms
    /// a deadline at all.
    pub fn restart_when_silent(&self) -> bool {
        self.restart_picker.is_active()
    }

    /// Who redraws the utilization glyph when this conversation's badge
    /// changes.
    pub fn set_on_usage_severity(&self, hook: impl Fn(&str, &str) + 'static) {
        *self.on_usage_severity.borrow_mut() = Some(Rc::new(hook));
    }

    /// Re-badge the utilization glyph: how close the plan this
    /// conversation draws on is to running out, said without opening
    /// anything. The plan's, not the context window's: a full window is
    /// compacted and the conversation goes on, which is nothing to warn
    /// about (`crate::gauge`). A conversation on Claude Code (Custom) draws
    /// on no plan, and its glyph wears no dot.
    ///
    /// **One mechanism, one icon name, both slots.** The glyph is never
    /// tinted; it says which view this is, the way every other glyph in
    /// this window does. How bad it is, is a traffic dot in its corner —
    /// amber filling up, red nearly full, nothing at all while there is
    /// room — and the dot is part of the icon, so the toggle in this pane's
    /// own strip and the `AdwTabPage` at the consolidated rung wear the
    /// same badge without a second mechanism to keep in step. The colour is
    /// the theme's: GTK recolours a symbolic icon's `warning`/`error`
    /// classes from the palette, which is where `.env-dot.amber/.red` get
    /// their hues too.
    ///
    /// Two things it can't be. Not a CSS dot overlaid on the toggle: that
    /// works in this strip and not in a tab, which is two mechanisms for
    /// one fact. Not the tab page's INDICATOR either — the obvious slot,
    /// and where a file tab puts its uncommitted-change dot — because
    /// `AdwTabBar` gives a pinned tab one 16px slot and shows the indicator
    /// *instead of* the icon in it: photographed, the Usage tab was an
    /// amber dot with no glyph left to say what it was a badge on.
    ///
    /// What all of it replaced was the glyph's own colour — a
    /// `.success`/`.warning`/`.error` class on the toggle plus three
    /// recoloured copies of the icon for the tab — which spent a green on
    /// saying that there is nothing to say (David: "This shouldn't be
    /// green. If you want to show the status of usage, use traffic light
    /// badges matching the other ones we already use").
    pub fn refresh_usage_badge(&self) {
        // The plan gauge's own reading and thresholds (`crate::gauge`), so
        // the badge and the bar can never disagree.
        let severity = if self.on_custom_upstream() {
            None
        } else {
            let now = std::time::SystemTime::now();
            let pool = self.pool.borrow();
            pool.quota.headline(now).map(|headline| {
                crate::gauge::Severity::of(headline.used, pool.quota.spent(now).is_some())
            })
        };
        let (glyph, tooltip) = match severity {
            Some(crate::gauge::Severity::Spent) => (
                "taste-utilization-full-symbolic",
                "Utilization — the plan is spent until it resets",
            ),
            Some(crate::gauge::Severity::Warn) => (
                "taste-utilization-warn-symbolic",
                "Utilization — the plan is filling up",
            ),
            Some(crate::gauge::Severity::Ok) | None => {
                ("taste-utilization-symbolic", "Utilization")
            }
        };
        self.usage_tab.set_icon_name(glyph);
        self.usage_tab.set_tooltip_text(Some(tooltip));
        if let Some(hook) = self.on_usage_severity.borrow().as_ref() {
            hook(glyph, tooltip);
        }
    }

    /// Hand the three shades over: they become tabs of their own.
    ///
    /// ENVIRONMENTS.md → the responsive ladder. **Lifted, not copied.**
    /// The utilization figures and the session controls are this
    /// conversation's — the agent it is bound to, the permission mode it
    /// is in, the sign-in it is halfway through — so a second set built for
    /// the narrow window would be a second answer to every one of those
    /// questions, and the wrong one would be whichever the user was
    /// reading. These are the same widgets, out of the overlay and into
    /// somebody else's slot.
    ///
    /// The overlay they leave exists so the transcript stays allocated
    /// under a shade; with the shades gone the transcript is simply the
    /// whole of its own tab, which is the same guarantee by a shorter road.
    pub fn take_faces(&self) -> (gtk::Widget, gtk::Widget, gtk::Widget) {
        if !self.grafted.get() {
            self.grafted.set(true);
            self.tab_box.set_visible(false);
            self.options_overlay.remove_overlay(&self.agents.panel);
            self.options_overlay.remove_overlay(&self.usage_panel);
            self.options_overlay.remove_overlay(&self.options_panel);
            // Out of the overlay they are nobody's shade: each is the
            // whole of a tab, and hidden widgets do not draw.
            self.agents.panel.set_visible(true);
            self.usage_panel.set_visible(true);
            self.options_panel.set_visible(true);
            // The toggles keep answering for what the pane looks like when
            // it comes home, and Chat is where it comes home to.
            self.chat_tab.set_active(true);
            self.sync_tabs();
            // The ages in the subscription half are computed on opening,
            // and a tab that is always open has no opening — so they are
            // computed now, and again whenever the pool moves.
            self.refresh_plan_usage();
        }
        (
            self.agents.panel.clone().upcast(),
            self.usage_panel.clone().upcast(),
            self.options_panel.clone().upcast(),
        )
    }

    /// The exact inverse: the shades come home to the overlay, the toggle
    /// strip comes back, and the pane is a pane again.
    ///
    /// The caller unparents them first — this pane does not know whose tab
    /// they were in, and should not.
    pub fn restore_faces(&self) {
        if !self.grafted.get() {
            return;
        }
        self.grafted.set(false);
        self.tab_box.set_visible(true);
        self.options_overlay.add_overlay(&self.agents.panel);
        self.options_overlay.add_overlay(&self.usage_panel);
        self.options_overlay.add_overlay(&self.options_panel);
        self.sync_tabs();
    }

    /// The single, in-place connection/status line.
    /// Open or close the options shade (syncs the toggle; the toggle
    /// handler moves the stack).
    /// Exactly one of the three tabs owns the pane.
    fn sync_tabs(&self) {
        if self.grafted.get() {
            // Four tabs, four widgets: each face is on screen in its own
            // tab of the window's one strip, so none of them hides
            // another and the composer belongs to the transcript's tab
            // whatever the (hidden) toggles say.
            return;
        }
        let settings = self.options_toggle.is_active();
        let usage = self.usage_tab.is_active();
        self.options_panel.set_visible(settings);
        self.usage_panel.set_visible(usage);
        self.agents.panel.set_visible(self.agents_tab.is_active());
        if settings {
            // Read when a reader arrives, like the ages on the Utilization
            // tab: the book behind this list is the project's, so another
            // environment's chat can have changed it since this shade was
            // last open.
            self.refresh_standing();
        }
        if usage {
            // Opened, so the ages in it are recomputed now rather than
            // whenever the last turn happened to end. The tab has no tick
            // of its own on purpose, and neither has the gauge in the
            // header: both compute their ages when a reader arrives, which
            // is the only moment the words are read.
            self.refresh_plan_usage();
        }
    }

    /// Rebuild the Utilization tab and re-tint its badge.
    ///
    /// Everything here is measured, not estimated: the context figures come
    /// from the agent's own UsageUpdate, the token totals from the usage a
    /// finished turn reports. What is NOT here is plan quota and time to
    /// reset — ACP carries no such field, so there is nothing honest to
    /// show for it and the row says so rather than guessing.
    /// The header's first gauge: the context window, with its numbers in
    /// the tooltip — every utilization meter says what it is measuring.
    /// The one beside it is the account's (`draw_quota_gauge`).
    fn set_context_gauge(&self, used: u64, session: Option<&Usage>) {
        let limit = self.context_limit.get().max(1);
        let fraction = (used as f64 / limit as f64).min(1.0);
        crate::gauge::set_level(&self.usage_bar, fraction);
        let mut details = format!(
            "Context window: {} of {} — {:.0}%{}",
            token_count(used),
            token_count(limit),
            fraction * 100.0,
            if fraction >= crate::gauge::NEARLY_FULL {
                " — the agent will compact it soon"
            } else {
                ""
            }
        );
        if let Some(usage) = session {
            details.push('\n');
            details.push_str(&format_usage(usage));
        }
        details.push_str("\nThe Utilization tab has the breakdown.");
        self.usage_bar.set_tooltip_text(Some(&details));
    }

    /// The gauge beside it: the account's subscription window, drawn from
    /// the pool this pane was handed. Same widget as the context gauge, a
    /// different pool — which is what the mark beside it says (see `new`) —
    /// and the only one of the two with a traffic light, since only it runs
    /// out.
    ///
    /// Hidden until something has been observed. An empty bar reads as
    /// "nothing spent"; nothing has been *asked* of the account yet, and
    /// only one of those is reassuring.
    fn draw_quota_gauge(self: &Rc<Self>) {
        self.draw_quota_bar();
        // The utilization glyph's dot is the plan's, so it moves with it.
        self.refresh_usage_badge();
    }

    fn draw_quota_bar(self: &Rc<Self>) {
        // ...and not at all while this chat is Claude Code (Custom): the
        // subscription is a pool this conversation is not drawing on, and
        // the identity beside the slot already says so
        // (`sync_upstream_mark`).
        if self.on_custom_upstream() {
            self.quota_box.set_visible(false);
            return;
        }
        let now = std::time::SystemTime::now();
        let (used, spent, stale, observed_at, resets) = {
            let pool = self.pool.borrow();
            let snapshot = &pool.quota;
            let Some(headline) = snapshot.headline(now) else {
                self.quota_box.set_visible(false);
                return;
            };
            (
                headline.used,
                snapshot.spent(now).is_some(),
                snapshot.is_stale(now),
                snapshot.observed_at,
                snapshot.next_reset(now),
            )
        };
        crate::gauge::set(&self.quota_bar, used, spent, stale);
        // Whose plan, written here rather than on its own schedule: the
        // identity changes only when the user re-provisions, and this runs
        // at the one moment the slot appears — a pool landing, which is a
        // turn having happened, which is the credential having been read.
        // A pure read of what the proxy already parsed, on the thread that
        // draws (`taste_authproxy::CredentialSource::label`).
        // One caption, the most specific true one (see `new`).
        match self.credential_identity() {
            Some(label) => {
                self.quota_identity.set_label(&label);
                self.quota_identity.set_visible(true);
                self.quota_label.set_visible(false);
            }
            None => {
                self.quota_identity.set_visible(false);
                self.quota_label.set_visible(true);
            }
        }
        self.quota_box.set_visible(true);
        self.schedule_quota_redraw(stale, observed_at, resets, now);
    }

    /// What the user calls the credential this project is provisioned with
    /// — "work", "personal" — if they named it at all.
    ///
    /// The probe's fixture wins where it is set, because a screenshot has
    /// no account and the alternative is writing a credential file into
    /// the user's state directory to take a picture of it.
    fn credential_identity(&self) -> Option<String> {
        if let Some(posed) = self.probe_identity.borrow().clone() {
            return Some(posed);
        }
        taste_acp::authproxy::credential_label()
    }

    /// Arm the single wakeup the gauge needs: the moment this reading
    /// crosses [`taste_core::quota::STALE_AFTER`], where it stops being a
    /// statement about now and the bar fades to say so, or the moment a
    /// window resets (`resets` away), where its share stops being about the
    /// one that is open. Whichever is sooner; the redraw arms the next. One
    /// timer, replaced rather than stacked.
    fn schedule_quota_redraw(
        self: &Rc<Self>,
        stale: bool,
        observed_at: Option<std::time::SystemTime>,
        resets: Option<std::time::Duration>,
        now: std::time::SystemTime,
    ) {
        if let Some(pending) = self.quota_fade.borrow_mut().take() {
            pending.remove();
        }
        let fades = observed_at
            .filter(|_| !stale)
            .and_then(|at| now.duration_since(at).ok())
            .and_then(|age| taste_core::quota::STALE_AFTER.checked_sub(age));
        let Some(left) = fades.into_iter().chain(resets).min() else {
            return;
        };
        let weak = Rc::downgrade(self);
        // A second past the threshold, so the redraw finds `is_stale` true
        // rather than racing it to the same instant.
        let armed =
            glib::timeout_add_local_once(left + std::time::Duration::from_secs(1), move || {
                let Some(pane) = weak.upgrade() else { return };
                pane.quota_fade.borrow_mut().take();
                pane.draw_quota_gauge();
            });
        *self.quota_fade.borrow_mut() = Some(armed);
    }

    /// A fresh session's context holds nothing yet: the gauge, its
    /// tooltip, the badge, and the Utilization tab all say so now, rather
    /// than keeping the last session's fill until the first turn reports
    /// (David, 2026-11-10: "If I reset the agent session, the assumed
    /// context window fill should reset to 0%").
    fn empty_context(&self) {
        self.context_used.set(0);
        self.set_context_gauge(0, None);
        self.refresh_usage();
    }

    fn refresh_usage(&self) {
        let limit = self.context_limit.get().max(1);
        let used = self.context_used.get();
        let fraction = (used as f64 / limit as f64).min(1.0);

        self.refresh_usage_badge();

        while let Some(child) = self.usage_list.first_child() {
            self.usage_list.remove(&child);
        }
        let row = |title: &str, subtitle: &str| {
            let row = adw::ActionRow::builder()
                // Text from the agent, the repository, or an adapter:
                // never parsed as markup.
                .use_markup(false)
                .title(title)
                .subtitle(subtitle)
                .build();
            self.usage_list.append(&row);
        };
        row(
            "Context window",
            &format!(
                "{} of {} — {:.0}%",
                token_count(used),
                token_count(limit),
                fraction * 100.0
            ),
        );
        match self.session_usage.borrow().as_ref() {
            Some(usage) => {
                row(
                    "Session tokens",
                    &format!(
                        "{} in · {} out · {} total",
                        token_count(usage.input_tokens),
                        token_count(usage.output_tokens),
                        token_count(usage.total_tokens)
                    ),
                );
                let cached =
                    usage.cached_read_tokens.unwrap_or(0) + usage.cached_write_tokens.unwrap_or(0);
                if cached > 0 {
                    row(
                        "Cached",
                        &format!("{} read and written", token_count(cached)),
                    );
                }
                if let Some(thought) = usage.thought_tokens.filter(|t| *t > 0) {
                    row("Thinking", &token_count(thought));
                }
            }
            None => row("Session tokens", "nothing reported yet"),
        }
        if let Some((amount, currency)) = self.session_cost.borrow().as_ref() {
            row("Cost", &format!("{amount:.2} {currency}"));
        }
        self.refresh_plan_usage();
    }

    /// The subscription half of the Utilization tab.
    ///
    /// The agent still cannot tell us any of this — ACP carries no quota
    /// field, and that has not changed. What changed is that it does not
    /// have to: the IDE's auth proxy is the last hop of every request the
    /// fleet makes, so the account's own rate-limit headers arrive here
    /// on responses we were already carrying.
    ///
    /// Two things this must never do. It must not imply the numbers are
    /// live — every one of them is as of the last turn, and the row that
    /// says so is not decoration. And it must not fill a gap with a
    /// plausible number: a window the API did not report is absent from
    /// this list, not zero.
    fn refresh_plan_usage(&self) {
        while let Some(child) = self.plan_list.first_child() {
            self.plan_list.remove(&child);
        }
        let row = |title: &str, subtitle: &str| {
            let row = adw::ActionRow::builder()
                // Text from the agent, the repository, or an adapter:
                // never parsed as markup.
                .use_markup(false)
                .title(title)
                .subtitle(subtitle)
                .subtitle_lines(3)
                .build();
            self.plan_list.append(&row);
        };

        // Said first, because everything under it is about a pool this
        // conversation is not in. The section is still worth showing — the
        // account's windows are the account's whatever one chat is doing,
        // and the fleet's breakdown below includes environments that ARE
        // spending — but a Subscription heading under a header reading
        // "Claude Code (Custom)" has to account for itself, or the tab
        // quietly contradicts the row above it.
        if self.on_custom_upstream() {
            row(
                "Not this conversation",
                "This chat is Claude Code (Custom), running against the endpoint configured for this project, so \
                 its turns draw on none of the windows below. They are the account's, \
                 which the rest of the fleet and your own Claude use still spend out of.",
            );
        }

        // Whose pool it is, where the spending is shown. The header has
        // room for the name and nothing else; this is where it can say
        // what the name means — that credentials are the project's, and
        // that a project is provisioned or it is not (i-0036).
        //
        // Said before the windows and before the "nothing observed yet"
        // row, because it is true from the first frame: the account is
        // known once the credential has been read, and a turn need not
        // have happened for the user to want to know which one they are
        // about to spend.
        if let Some(label) = self.credential_identity() {
            row(
                "Account",
                &format!(
                    "{label} — the credential this project was provisioned with. Credentials \
                     are the project's, so another project on this machine draws on its own, \
                     or on nothing at all if it was given nothing."
                ),
            );
        }

        let pool = self.pool.borrow();
        let snapshot = &pool.quota;
        let now = std::time::SystemTime::now();
        self.plan_heading.set_label(&match snapshot.age(now) {
            Some(age) => format!("Subscription · as of {}", describe_age(age)),
            None => "Subscription".to_string(),
        });
        if snapshot.is_empty() {
            // Not "0% used": nothing has been observed, because nothing
            // has been asked of the account yet. Those are different
            // states and only one of them is reassuring.
            row(
                "Not yet observed",
                "No agent traffic yet this session — usage appears after the first turn. \
                 The IDE reads these figures off the API's own responses and never \
                 asks for them, so a quiet fleet has nothing to report.",
            );
            return;
        }

        if let Some(refusal) = snapshot.current_exhaustion(now) {
            let reopens = refusal
                .until
                .and_then(|until| until.duration_since(now).ok())
                .map(describe_countdown)
                .unwrap_or_else(|| "at a time the API did not state".into());
            let message = refusal
                .message
                .as_deref()
                .map(|m| format!(" {m}"))
                .unwrap_or_default();
            row(
                "Out of quota",
                &format!("The API is refusing turns until it reopens {reopens}.{message}"),
            );
        } else if let Some(line) = past_the_plan(snapshot, now) {
            row("Plan used up", &line);
        }

        let mut said_something = false;
        for (title, plan) in [
            ("Session window", &snapshot.session),
            ("Weekly window", &snapshot.weekly),
        ] {
            let Some(used) = plan.used() else { continue };
            said_something = true;
            if plan.has_reopened(now) {
                row(title, "Reset since the last agent turn");
                continue;
            }
            let resets = plan
                .resets_in(now)
                .map(|left| format!(" · resets {}", describe_countdown(left)))
                .unwrap_or_default();
            let status = plan
                .status
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!(" · {s}"))
                .unwrap_or_default();
            row(title, &format!("{:.0}% used{resets}{status}", used * 100.0));
        }

        // The per-minute API limits. Shown under their own names because
        // they are a different thing from the plan: a bucket that refills
        // in a minute is not an allowance that refills in five hours.
        for (title, window) in [
            ("Requests per minute", &snapshot.requests),
            ("Input tokens per minute", &snapshot.input_tokens),
            ("Output tokens per minute", &snapshot.output_tokens),
            ("Tokens per minute", &snapshot.tokens),
        ] {
            let (Some(used), Some(limit), Some(remaining)) =
                (window.utilization(), window.limit, window.remaining)
            else {
                continue;
            };
            said_something = true;
            row(
                title,
                &format!(
                    "{:.0}% used · {} of {} left",
                    used * 100.0,
                    token_count(remaining),
                    token_count(limit)
                ),
            );
        }

        if !said_something && snapshot.exhausted.is_none() {
            row(
                "Nothing reported",
                "The last response carried no rate-limit headers. The credential in \
                 use may not be metered this way.",
            );
        }

        // Who spent it. The pool is shared, so attribution is the one
        // thing the IDE knows that the account's own headers do not —
        // and equally, the one thing it knows only about itself: whatever
        // the user did in Claude elsewhere is in those windows above and
        // in none of these figures.
        if !pool.spenders.is_empty() {
            let named: Vec<String> = pool
                .spenders
                .iter()
                .take(3)
                .map(|(name, tokens)| format!("{name} {}", token_count(*tokens)))
                .collect();
            let rest = pool.spenders.len().saturating_sub(3);
            let tail = if rest > 0 {
                format!(" · {rest} more")
            } else {
                String::new()
            };
            row(
                "Spent through this IDE",
                &format!(
                    "{} total · {}{tail}",
                    token_count(pool.total()),
                    named.join(" · ")
                ),
            );
        }

        row(
            "Where these come from",
            &format!(
                "Read off the API's own response to the last agent turn{} — never asked \
                 for, so a quiet fleet has nothing newer. One pool, shared with your own \
                 Claude use, which these figures include and the breakdown above cannot see.",
                snapshot
                    .observed_for
                    .as_deref()
                    .map(|env| format!(", in {env}"))
                    .unwrap_or_default(),
            ),
        );
    }

    /// The subscription pool, from the console's assembly.
    pub fn set_pool(self: &Rc<Self>, pool: &crate::fleet::PoolFacts) {
        if *self.pool.borrow() == *pool {
            return;
        }
        *self.pool.borrow_mut() = pool.clone();
        // The header's gauge first: it is the half of this that is on
        // screen, and it is what a reader glances at without opening
        // anything.
        self.draw_quota_gauge();
        // Rebuilt whether or not the tab is on screen. It is six rows,
        // and it happens when a turn ends rather than on a timer — while
        // "is this pane visible" is a question with a subtle answer
        // during construction, when the pane is not mapped yet and every
        // ancestor still says no.
        self.refresh_plan_usage();
    }

    /// The settings shade open on the credential form, the caret in its
    /// Token row — the empty state's Add a Credential… lands here.
    pub fn open_credential(self: &Rc<Self>) {
        self.show_options(true);
        self.sync_credential_form();
        let token = self.credential_form.token.clone();
        glib::idle_add_local_once(move || {
            token.grab_focus();
        });
    }

    fn show_options(&self, open: bool) {
        if open {
            self.options_toggle.set_active(true);
        } else {
            self.chat_tab.set_active(true);
        }
    }

    fn set_status(&self, text: &str) {
        // Off the row (see `new`); kept as the record `sync_link_badge`
        // reads into the gear's tooltip.
        self.status_label.set_label(text);
        self.sync_link_badge();
    }

    /// Whether this chat has a live agent it can talk to: a process, a
    /// session, and no sign-in standing in the way.
    fn link_good(&self) -> bool {
        self.client.borrow().is_some()
            && self.session_info.borrow().is_some()
            && !self.needs_auth.get()
            && !self.unconfigured()
    }

    /// An agent whose requests go through the proxy to Anthropic when this
    /// project has no credential for it to use: its session comes up on
    /// the placeholder all the same, so the session alone said "connected"
    /// and the gear went green over an agent that could not answer a
    /// prompt (David, 2026-10-08: "An unconfigured agent should not have a
    /// green badge on the gear").
    pub(crate) fn unconfigured(&self) -> bool {
        let spec = self.agent_spec();
        taste_acp::authproxy::proxies(&spec)
            && !spec.is_custom()
            && taste_acp::authproxy::credential_missing()
    }

    /// The gear's badge and tooltip, from the link's state and the last
    /// status word: green and "ready", or amber and why not. Told to the
    /// grafted tab too, through `on_link_state`, the way the utilization
    /// glyph is.
    pub fn sync_link_badge(&self) {
        let good = self.link_good();
        let glyph = if good {
            "taste-agent-link-good-symbolic"
        } else {
            "taste-agent-link-warn-symbolic"
        };
        let status = self.status_label.label();
        let status = status.trim();
        let word = if self.unconfigured() {
            "no Anthropic credential for this project".to_string()
        } else if !status.is_empty() {
            status.to_string()
        } else if good {
            "connected".to_string()
        } else {
            "not connected".to_string()
        };
        let tooltip = format!("Settings — {word}");
        // Every status word is a step of the link's, and whether the chat
        // is loading is the same story told in the transcript.
        self.sync_loading();
        self.options_toggle.set_icon_name(glyph);
        self.options_toggle.set_tooltip_text(Some(&tooltip));
        if let Some(hook) = self.on_link_state.borrow().as_ref() {
            hook(glyph, &tooltip);
        }
    }

    pub fn set_on_link_state(&self, hook: impl Fn(&str, &str) + 'static) {
        *self.on_link_state.borrow_mut() = Some(Rc::new(hook));
    }

    pub fn agent_name(&self) -> String {
        let agents = builtin_agents();
        let index = (self.agent_picker.selected() as usize).min(agents.len() - 1);
        agents[index].display_name.clone()
    }

    /// Name the agent this chat will actually ask. Cheap enough to call on
    /// every agent change, and the empty page is the only thing reading it.
    fn refresh_placeholder(&self) {
        self.placeholder
            .set_title(&format!("Ask {}", self.agent_name()));
        let title = match self.loading.borrow().as_ref() {
            Some(phase) => phase.title(&self.agent_name()),
            None => format!("Starting {}", self.agent_name()),
        };
        self.loading_page.set_title(&title);
    }

    /// The sign-in TUI ended. On success, drop the latch optimistically
    /// and reconnect — a wrong guess re-latches on the next failed prompt,
    /// so this can't wedge.
    pub fn on_sign_in_finished(self: &Rc<Self>, ok: bool, tail: &str) {
        if ok {
            self.clear_notification("taste-auth");
        }
        // A `claude setup-token` run ends by printing the token, and the
        // tab closes on it: the token is taken from what the tab showed,
        // put in the row, and saved and tested, so signing in IS
        // provisioning (David, 2026-09-16: "Claude web returned me to a
        // page expecting that the token was already filled in? But the UI
        // doesn't show the token in the chat config").
        match find_setup_token(tail) {
            Some(token) => {
                taste_core::app_log::push(
                    "INFO",
                    "sign-in",
                    &format!(
                        "took a {}-character token off the Sign In tab's last {} rows",
                        token.len(),
                        tail.lines().count()
                    ),
                );
                self.credential_form.kind.set_selected(0);
                self.credential_form.token.set_text(&token);
                self.show_options(true);
                self.credential_form.say(
                    Verdict::Pending,
                    &format!(
                        "Token of {} characters taken from the sign-in — saving it, then \
                         asking the API what it can run…",
                        token.len()
                    ),
                );
                self.save_credential();
            }
            None if tail.contains("sk-ant-oat") => {
                // Printed, but not readable whole from the rows: the tab is
                // left open (console.rs), and the row waits for a paste.
                self.show_options(true);
                self.credential_form.say(
                    Verdict::Attention,
                    "The sign-in printed a token, but it could not be read whole from the \
                     tab — copy it from the Sign In tab into the Token row, then Save",
                );
            }
            None => {}
        }
        if !ok || !self.needs_auth.get() {
            return;
        }
        self.needs_auth.set(false);
        self.auth_box.set_visible(false);
        self.show_options(false);
        self.reset_session(false);
        // Credentials decide which models the agent offers, so the list
        // that arrives now may differ from the one we last built. Drop the
        // structure signature: the next config update rebuilds rather than
        // matching against a pre-sign-in shape.
        self.controls_signature.borrow_mut().take();
        self.ensure_client(None);
        self.set_status("signed in — reconnecting…");
    }

    /// Toast action: permanently discard the restored session. The id is
    /// forgotten on disk immediately — not at window close — so it cannot
    /// come back after a crash or kill. Then start fresh; the chat's
    /// preferred permission mode is re-applied once it is ready.
    pub fn destroy_stale_session(self: &Rc<Self>) {
        self.persisted_session.borrow_mut().take();
        self.notify_persist();
        self.reset_session(false);
        self.ensure_client(None);
    }

    /// Persist the live session id now. Waiting for window close is how
    /// stale ids kept resurrecting after unclean exits. Only sessions with
    /// content qualify (see `session_has_content`); a sterile id leaves
    /// the stored — still restorable — one alone.
    fn persist_session_id(&self) {
        if !self.session_has_content.get() {
            return;
        }
        *self.persisted_session.borrow_mut() = self.session_info.borrow().clone();
        self.notify_persist();
    }

    /// The first prompt of a session is what makes it restorable: the
    /// agent-side conversation file now exists, so the id is worth keeping.
    fn mark_session_content(&self) {
        if !self.session_has_content.replace(true) {
            self.persist_session_id();
        }
    }

    /// Where in the conversation a message written now is written: the
    /// agent's message as far as it has streamed, else its last finished
    /// message or step, which is the last thing the user could see.
    fn feed_reference(&self) -> taste_core::queued::Reference {
        use taste_core::queued::Reference;
        if let Some(text) = self.model.borrow().writing() {
            if !text.trim().is_empty() {
                return Reference::Writing(text.to_string());
            }
        }
        for line in self.transcript_log.borrow().iter().rev() {
            match line.speaker {
                "agent" => return Reference::Message(line.text.clone()),
                "tool" => return Reference::Step(line.text.clone()),
                _ => {}
            }
        }
        Reference::TurnStart
    }

    /// A queued message's card offers fast-forward (`rows.rs`): the agent
    /// is asked, at its next use of the IDE's tools, to finish its step and
    /// end the turn (`taste_core::nudge`), which sends the message without
    /// stopping anything.
    fn offer_nudge(&self) {
        // Waiting behind the turn, which every wait in the IDE's tools now
        // ends for (`taste_core::nudge`), asked for or not.
        self.workspace.nudges.message_waiting(&self.environment);
    }

    /// Fast-forward, clicked on `prompt`'s card: a turn asked for.
    pub(super) fn ask_for_turn(&self, prompt: &str) {
        if self.held_first(prompt, false) {
            return;
        }
        self.workspace.nudges.ask(&self.environment);
        *self.nudged_prompt.borrow_mut() = Some(prompt.to_string());
        self.update_model(|model| {
            model.set_delivery(prompt, model::Delivery::Asking { told: false })
        });
    }

    /// The agent has been told (`taste_core::Event::NudgeDelivered`).
    pub fn nudge_delivered(&self) {
        let prompt = self.nudged_prompt.borrow().clone();
        if let Some(prompt) = prompt {
            self.update_model(|model| {
                if model
                    .delivery(&prompt)
                    .is_some_and(model::Delivery::in_flight)
                {
                    model.set_delivery(&prompt, model::Delivery::Asking { told: true });
                }
            });
        }
    }

    /// The turn an ask was for is over, or the agent is gone: the ask is
    /// taken back, told or not, so it cannot reach the next turn.
    fn end_nudge(&self) {
        self.workspace.nudges.withdraw(&self.environment);
        self.nudged_prompt.borrow_mut().take();
    }

    /// Whether this chat's agent takes a message into its running turn
    /// (`taste_acp::AgentClient::steers`), at its next step.
    fn steers(&self) -> bool {
        self.steering_posed.get()
            || self
                .client
                .borrow()
                .as_ref()
                .is_some_and(taste_acp::AgentClient::steers)
    }

    /// Where a prompt sent now starts, `written` when a turn is running:
    /// in that turn when the agent steers, drawn as any prompt sent since
    /// the agent takes it at its next step; waiting behind it when the
    /// agent does not, or for a command, which is a command only as a
    /// prompt of its own (`taste_acp::session::steerable`); sent when no
    /// turn runs.
    fn starts_as(
        &self,
        written: &Option<taste_core::queued::Queued>,
        text: &str,
    ) -> model::Delivery {
        match written {
            None => model::Delivery::Sent,
            Some(_) if self.steers() && taste_acp::session::steerable(text) => {
                model::Delivery::Sent
            }
            Some(_) => model::Delivery::Queued,
        }
    }

    /// When and where a message sent now is written, if a turn is running
    /// for it to wait behind; `None` when it goes straight to the agent.
    fn written_now(&self) -> Option<taste_core::queued::Queued> {
        self.stop_button.get_visible().then(|| self.written_here())
    }

    /// A message written now: after what, and how far into the agent's
    /// messages and steps.
    fn written_here(&self) -> taste_core::queued::Queued {
        taste_core::queued::Queued::new(self.feed_reference(), &self.progress)
    }

    /// Hand prompt `prompt` to the agent, briefing and all; `written` when
    /// it may wait behind a turn, for the note it then goes out after. Its
    /// message and the notes it is briefed with go in the record now, as
    /// it is sent, under its id: where it got to is recorded as it gets
    /// there ([`Self::record_delivery`]), which is how a restore puts it
    /// where the agent took it.
    fn send_blocks(
        &self,
        prompt: &str,
        blocks: Vec<ContentBlock>,
        written: Option<taste_core::queued::Queued>,
    ) -> anyhow::Result<()> {
        let mut records = prompt_records(prompt, &blocks);
        self.model_command.set(is_model_command(prompt));
        *self.holding.borrow_mut() = Some(Holding {
            prompt: prompt.to_string(),
            records: Vec::new(),
        });
        let (blocks, notes) = self.with_briefing(blocks);
        if let Some(held) = self.holding.borrow_mut().take() {
            records.extend(held.records);
        }
        for record in records {
            self.record(record);
        }
        let sent = match (self.client.borrow().as_ref(), written) {
            (Some(client), Some(written)) => {
                client.prompt_blocks_queued(blocks, written, Some(prompt.to_string()))
            }
            (Some(client), None) => client.prompt_blocks(blocks),
            (None, _) => Err(anyhow::anyhow!("no agent to send to")),
        };
        // The git notes went nowhere: they wait for the next prompt, rather
        // than being said to an agent that never heard them.
        if sent.is_err() && !notes.is_empty() {
            if let Some(supervisor) = self.environments.get(&self.environment) {
                for note in notes {
                    supervisor.note_for_agent(note);
                }
            }
        }
        match self.client.borrow().as_ref() {
            Some(_) => sent,
            None => Ok(()),
        }
    }

    /// Where prompt `prompt` got to, in the record: `taken` (with the note
    /// it went out after, if it waited), `refused` or `notSent` (with why),
    /// `lost`, or `withdrawn` (`model::Record::Delivery`).
    fn record_delivery(&self, prompt: &str, state: &str, detail: Option<&str>) {
        self.record(serde_json::json!({
            model::DELIVERY_RECORD: prompt,
            "state": state,
            "detail": detail,
        }));
    }

    /// Stop: the turn cancelled, and — `everything` — the messages waiting
    /// behind it dropped as well, those queued for the agent and those held
    /// for its environment, never sent (Ctrl+click, or a hold).
    fn stop_turn(&self, everything: bool) {
        if everything {
            self.withdraw_held();
        }
        let result = match self.client.borrow().as_ref() {
            Some(client) if everything => client.cancel_all(),
            Some(client) => client.cancel(),
            None => Ok(()),
        };
        if let Err(e) = result {
            tracing::warn!("cancel failed: {e}");
        } else {
            // The agent will see Cancelled everywhere this turn; the log
            // keeps the fact that it was a Stop, not a refusal.
            self.workspace.ide.record_permission(
                "(the in-flight turn)",
                "cancelled",
                "the user pressed Stop; the turn and any tool calls in it resolve as \
                 cancelled, not as refusals",
            );
        }
    }

    /// What a message dropped by Ctrl+Stop, or Stop held, says on its card.
    const WITHDRAWN: &'static str = "Stop dropped it before the agent took it";

    /// The last `count` messages waiting behind the turn, dropped by the
    /// session on Ctrl+Stop: they stay where they were sent, marked never
    /// sent, and are no longer waited on.
    fn withdraw_queued(&self, count: usize) {
        let mut withdrawn = Vec::new();
        {
            let mut pending = self.pending_prompts.borrow_mut();
            while withdrawn.len() < count {
                let Some(at) = pending.iter().rposition(|p| !p.taken && !p.joined) else {
                    break;
                };
                // Never the one the turn is about: it ends as cancelled.
                if at == 0 {
                    break;
                }
                if let Some(prompt) = pending.remove(at) {
                    withdrawn.push(prompt.prompt);
                }
            }
        }
        for prompt in withdrawn {
            if self.nudged_prompt.borrow().as_ref() == Some(&prompt) {
                self.end_nudge();
            }
            self.deliver(&prompt, model::Delivery::NotSent(Self::WITHDRAWN.into()));
        }
    }

    /// These queued messages were dropped from behind the turn, by a Stop or
    /// a held fast-forward on a card (`Command::Withdraw`,
    /// `Command::Expedite`): marked never sent. Never the turn's own.
    fn withdraw_prompts(&self, ids: &[String]) {
        let withdrawn: Vec<model::PromptId> = {
            let mut pending = self.pending_prompts.borrow_mut();
            ids.iter()
                .filter_map(|id| {
                    let at = pending
                        .iter()
                        .position(|p| p.prompt == *id && !p.taken && !p.joined)
                        .filter(|at| *at > 0)?;
                    pending.remove(at).map(|prompt| prompt.prompt)
                })
                .collect()
        };
        let reason = if self.expedited.borrow_mut().take().is_some() {
            "dropped when another message was fast-forwarded past it"
        } else {
            "withdrawn before the agent took it"
        };
        for prompt in withdrawn {
            if self.nudged_prompt.borrow().as_ref() == Some(&prompt) {
                self.end_nudge();
            }
            self.deliver(&prompt, model::Delivery::NotSent(reason.into()));
        }
    }

    /// A message went into the turn under way (`SessionEvent::Steered`):
    /// the agent takes it at its next step and answers it within this turn,
    /// so it is out of what waits, its card one the agent has, and every
    /// wait of the agent's in the IDE's tools under way now ends for it
    /// (`taste_core::nudge`). Never the turn's own prompt, at the front —
    /// unless this window did not start the turn, when nothing of its is.
    fn steered_into_turn(&self, prompt: Option<&str>) {
        self.workspace.nudges.steered(&self.environment);
        let Some(prompt) = prompt else {
            return;
        };
        let first = usize::from(self.away_turn.get().is_none());
        let steered = {
            let mut pending = self.pending_prompts.borrow_mut();
            pending
                .iter()
                .position(|p| p.prompt == prompt && !p.taken && !p.joined)
                .filter(|at| *at >= first)
                .and_then(|at| pending.remove(at))
                .is_some()
        };
        if steered {
            self.deliver(prompt, model::Delivery::WithinTurn);
            // Written now rather than with the turn, as a prompt taken is:
            // a message the IDE closed over is still the user's.
            self.flush_stash();
        }
    }

    /// A message offered to the turn under way that the agent would not
    /// take there (`SessionEvent::SteerDeclined`): it waits behind the turn,
    /// as a message to an agent that does not steer does, and its card says
    /// so.
    fn steer_declined(&self, prompt: Option<&str>) {
        let Some(prompt) = prompt else {
            return;
        };
        let waiting = self
            .pending_prompts
            .borrow()
            .iter()
            .any(|p| p.prompt == prompt && !p.taken);
        if waiting {
            self.offer_nudge();
            self.deliver(prompt, model::Delivery::Queued);
        }
    }

    /// Stop, pressed on a queued message's card: it is dropped from behind
    /// the turn and never sent, if it has not gone already.
    pub(super) fn withdraw_prompt(&self, prompt: &str) {
        if self.withdraw_held_prompt(prompt) {
            return;
        }
        if let Some(client) = self.client.borrow().as_ref() {
            let _ = client.withdraw(prompt);
        }
    }

    /// Fast-forward held on a queued message's card: the turn is stopped
    /// now, every other queued message is dropped, and this one goes next,
    /// for the agent to take up at once.
    pub(super) fn expedite_prompt(&self, prompt: &str) {
        if self.held_first(prompt, true) {
            return;
        }
        if let Some(client) = self.client.borrow().as_ref() {
            *self.expedited.borrow_mut() = Some(prompt.to_string());
            if client.expedite(prompt).is_err() {
                self.expedited.borrow_mut().take();
            }
        }
    }

    /// Fast-forward on a held message's card — one waiting for the agent
    /// or its environment to come back, with no turn to finish: it goes
    /// first when the agent is back, which also sends it on its own, since
    /// the first message handed over starts a turn and the rest wait
    /// behind it. With `only` (the button held), the other held messages
    /// are dropped (David, 2026-10-26: "The FF button, in this situation,
    /// would just ensure the message goes first/exclusively on resume").
    /// False when `prompt` is not held.
    fn held_first(&self, prompt: &str, only: bool) -> bool {
        let (label, dropped) = {
            let mut held = self.revive_queue.borrow_mut();
            let Some(at) = held.iter().position(|send| send.prompt == prompt) else {
                return false;
            };
            let mut item = held.remove(at).expect("found above");
            let dropped: Vec<QueuedSend> = if only {
                held.drain(..).collect()
            } else {
                Vec::new()
            };
            if !item.label.ends_with(GOES_FIRST) {
                item.label.push_str(GOES_FIRST);
            }
            let label = item.label.clone();
            held.push_front(item);
            (label, dropped)
        };
        self.deliver(prompt, model::Delivery::Held(label));
        for send in dropped {
            self.deliver(
                &send.prompt,
                model::Delivery::NotSent(
                    "dropped when another message was fast-forwarded past it".into(),
                ),
            );
        }
        self.sync_revive_bar();
        true
    }

    /// The trash on a held message's card: it is taken out of what waits
    /// for the agent, and never sent. False when `prompt` is not held.
    fn withdraw_held_prompt(&self, prompt: &str) -> bool {
        let removed = {
            let mut held = self.revive_queue.borrow_mut();
            held.iter()
                .position(|send| send.prompt == prompt)
                .and_then(|at| held.remove(at))
        };
        let Some(send) = removed else {
            return false;
        };
        self.deliver(
            &send.prompt,
            model::Delivery::NotSent(Self::WITHDRAWN.into()),
        );
        self.sync_revive_bar();
        true
    }

    /// The messages held for this chat's agent or its environment to come
    /// up, dropped by Ctrl+Stop: marked never sent, and not sent when it is.
    fn withdraw_held(&self) {
        let held: Vec<QueuedSend> = self.revive_queue.borrow_mut().drain(..).collect();
        for send in held {
            self.deliver(
                &send.prompt,
                model::Delivery::NotSent(Self::WITHDRAWN.into()),
            );
        }
        self.sync_revive_bar();
    }

    /// Prompt `prompt` has got to `delivery`, in the transcript and the
    /// record.
    /// Keep `prompt`'s card's fast-forward while the card offers it.
    pub(super) fn keep_card_hold(&self, prompt: &str, hold: Rc<crate::holdbutton::HoldButton>) {
        self.card_holds
            .borrow_mut()
            .insert(prompt.to_string(), hold);
    }

    fn deliver(&self, prompt: &str, delivery: model::Delivery) {
        if !delivery.in_flight() {
            self.card_holds.borrow_mut().remove(prompt);
        }
        match &delivery {
            model::Delivery::Refused(why) => self.record_delivery(prompt, "refused", Some(why)),
            model::Delivery::NotSent(why) => self.record_delivery(prompt, "notSent", Some(why)),
            model::Delivery::Lost => self.record_delivery(prompt, "lost", None),
            model::Delivery::WithinTurn => self.record_delivery(prompt, "withinTurn", None),
            _ => {}
        }
        self.update_model(|model| model.set_delivery(prompt, delivery));
    }

    /// A prompt's card at the end of the transcript, from the moment it is
    /// sent: the card is the prompt, whatever happens to it next.
    fn show_prompt(
        &self,
        prompt: &str,
        text: &str,
        attachments: &[(String, ContentBlock)],
        delivery: model::Delivery,
    ) {
        // Whatever the agent had asked, this is what the user says now.
        self.clear_replies();
        self.update_model(|model| {
            model.prompt_sent(
                prompt,
                text.trim().to_string(),
                attachments.to_vec(),
                delivery,
            )
        });
    }

    /// The agent has taken prompt `prompt` — after waiting behind a turn,
    /// with `waited` the note it went out after: recorded where it was
    /// taken, and its card moved there.
    fn take_prompt(&self, prompt: &str, waited: Option<String>) {
        self.card_holds.borrow_mut().remove(prompt);
        self.record_delivery(prompt, "taken", waited.as_deref());
        self.update_model(|model| model.prompt_taken(prompt, waited));
    }

    /// The agent has started on the prompt at the front, and on any that
    /// went out joined to it — in a turn of this window's: in one it did
    /// not start, the front is a message sent during it ([`Self::pop_turn`]).
    fn record_taken(&self) {
        if self.away_turn.get().is_some() {
            return;
        }
        let taken: Vec<model::PromptId> = {
            let mut pending = self.pending_prompts.borrow_mut();
            pending
                .iter_mut()
                .enumerate()
                .take_while(|(index, prompt)| *index == 0 || prompt.joined)
                .filter_map(|(_, prompt)| {
                    (!std::mem::replace(&mut prompt.taken, true)).then(|| prompt.prompt.clone())
                })
                .collect()
        };
        for prompt in taken {
            self.take_prompt(&prompt, None);
        }
        // Written now rather than with the turn: a message the IDE closed
        // over is still the user's.
        self.flush_stash();
    }

    /// The records of every prompt still on its way, for a record that has
    /// started again without them: a session's mark, a replay put in its
    /// place.
    fn pending_prompt_records(&self) -> Vec<serde_json::Value> {
        let blocks = |text: &str, attachments: &[(String, ContentBlock)]| {
            let mut blocks: Vec<ContentBlock> =
                attachments.iter().map(|(_, block)| block.clone()).collect();
            if !text.trim().is_empty() {
                blocks.push(ContentBlock::Text(TextContent::new(text.to_string())));
            }
            blocks
        };
        let held = self
            .revive_queue
            .borrow()
            .iter()
            .flat_map(|item| prompt_records(&item.prompt, &blocks(&item.text, &item.attachments)))
            .collect::<Vec<_>>();
        let sent = self
            .pending_prompts
            .borrow()
            .iter()
            .filter(|prompt| !prompt.taken)
            .flat_map(|prompt| {
                prompt_records(&prompt.prompt, &blocks(&prompt.text, &prompt.attachments))
            })
            .collect::<Vec<_>>();
        held.into_iter().chain(sent).collect()
    }

    /// What the IDE puts ahead of a prompt so the agent does not have to
    /// ask: the coordinator's brief, and the orientation.
    ///
    /// The brief goes ahead of the first prompt of a fresh session in the
    /// primary environment's chat — and nowhere else. The MCP server says
    /// the same thing in its initialize instructions; this is the delivery
    /// that does not depend on an adapter surfacing them
    /// (`taste_core::orchestration::coordinator_brief`). A restored session
    /// replays its history first, so it already has content and is not
    /// briefed twice.
    ///
    /// The orientation goes ahead of the first prompt of every session, in
    /// every environment, and ahead of the first prompt after the
    /// environment settled into a new state (`orientation_due`). The
    /// transcript shows the user's words and a note that each went with
    /// them.
    fn with_briefing(&self, blocks: Vec<ContentBlock>) -> (Vec<ContentBlock>, Vec<String>) {
        // A command the agent offers is its command only as the start of
        // the prompt: a briefing ahead of it makes it prose the agent
        // reads, so a briefed `/compact` would compact nothing.
        // The briefing waits for the next prompt, untaken.
        let command = match blocks.first() {
            Some(ContentBlock::Text(text)) => self.command_provider.invokes(&text.text),
            _ => false,
        };
        if command {
            return (blocks, Vec::new());
        }
        let mut taken: Vec<String> = Vec::new();
        let mut front: Vec<String> = Vec::new();
        match first_brief(
            self.environment.is_primary(),
            self.session_has_content.get(),
        ) {
            FirstBrief::Coordinator => {
                self.meta_row("briefed as the coordinator with this prompt");
                front.push(taste_core::orchestration::coordinator_brief());
            }
            FirstBrief::Nothing => {}
        }
        // What the MCP server holds back from this agent follows the model
        // its session runs on, said at every send since the model can change.
        let imageless = &self.workspace.imageless;
        imageless.set_blind(&self.environment, imageless.refuses(&self.vision_key()));
        if self.orientation_due.replace(false) {
            if let Some((text, summary)) = self.orientation() {
                self.meta_row(&summary);
                front.push(text);
            }
        }
        // A rebuild's outcome that waited for the answer to the question
        // the agent was asking (`on_reload_report`).
        let report = self.held_rebuild_report.borrow_mut().take();
        if let Some(report) = report {
            self.meta_row("the rebuild's outcome went with this prompt");
            front.push(report.replace(
                "WHAT TO DO NOW\n",
                "WHAT TO DO NOW\nThe message after this is the user's answer to the question \
                 you asked before the rebuild. ",
            ));
        }
        // What happened to this environment's git from outside the
        // conversation — the user's Push publishing its branch, their Pull
        // moving it, the folder sending their own commits in — said once,
        // ahead of the next prompt (`Supervisor::note_for_agent`). An agent
        // that did not know its branch was pushed rewrote it and told the
        // user to push it plainly (2026-10-19).
        if let Some(supervisor) = self.environments.get(&self.environment) {
            let mut notes = supervisor.take_agent_notes();
            // The environment's news — the folder's changes all landed,
            // for an agent told they had not — unless a tool result
            // carried it first (`Supervisor::post_news`).
            notes.extend(supervisor.take_news());
            taken.clone_from(&notes);
            if !notes.is_empty() {
                self.meta_row(&format!(
                    "told what changed outside this conversation: {}",
                    notes.join(" ")
                ));
                front.push(format!(
                    "Since your last message, outside this conversation:\n\n- {}",
                    notes.join("\n- ")
                ));
            }
        }
        // The IDE's guidance, when it has changed since this conversation
        // was given it: an agent reads its instructions when its session
        // starts, and a conversation outlives the IDE that briefed it
        // (David, 2026-10-11: "track the high water mark on changes for the
        // system/IDE prompt, and send the new one to an agent that still
        // hasn't seen it. Prepend it with what's going on"). A new
        // conversation's agent has just read the current text.
        let current = taste_mcp::GUIDANCE_REVISION;
        let seen = self.guidance_seen.get();
        if seen < current {
            if self.session_has_content.get() {
                self.meta_row(&format!(
                    "the IDE's guidance changed since this conversation was briefed \
                     (revision {current}); sent with this prompt"
                ));
                front.push(guidance_update(
                    seen,
                    current,
                    &taste_mcp::guidance_without_memory(&self.environment),
                ));
            }
            self.guidance_seen.set(current);
            self.notify_persist();
        }
        if front.is_empty() {
            return (blocks, taken);
        }
        let mut briefed = vec![ContentBlock::Text(TextContent::new(format!(
            "{}\n\n---\n\n{BRIEFING_TAIL}",
            front.join("\n\n---\n\n")
        )))];
        briefed.extend(blocks);
        (briefed, taken)
    }

    /// Where the agent is, said to it: the facts it cannot see from inside
    /// its own confinement — which environment, its mode, what is writable,
    /// the last failure, and what to do about it — and the meta row that
    /// notes they went. `None` when the environment behind this chat is
    /// gone.
    ///
    /// Pushed rather than left for the `environment` tool to answer, to the
    /// house rule on agent-facing text: a round trip saved for every model,
    /// and a wrong guess about writability avoided for the one that would
    /// not have asked (David, 2026-09-16: "So friggin tired of these
    /// read/write errors"). The words are the supervisor's own
    /// (`Supervisor::situation`), so the tool and the prompt never
    /// disagree.
    fn orientation(&self) -> Option<(String, String)> {
        let supervisor = self.environments.get(&self.environment)?;
        let situation = supervisor.situation();
        let checkout = supervisor.checkout();
        let root = checkout.path().display();
        let environment = if self.environment.is_primary() {
            format!(
                "the primary environment, the user's own checkout at {root}. The editor \
                 and file tree show this tree, so your edits land in what they are \
                 looking at."
            )
        } else {
            format!(
                "environment {}, a clone of the user's checkout at {root} with its own \
                 container. The user is not looking at it; work and commit here, then \
                 hand results over with publish.",
                self.environment
            )
        };
        let mode = match (situation.mode, situation.authority) {
            ("container", _) => "container: the project's own devcontainer is running.",
            (_, "baseline") => {
                "safe: the IDE's baseline container is running, because the project's \
                 devcontainer is absent, unbuilt, or broken."
            }
            _ => "safe, with no container at all: nothing can run, ide_exec included.",
        };
        let mut text = format!(
            "WHERE YOU ARE (the IDE sends this when your environment changes)\n\
             Environment: {environment}\n\
             Mode: {mode}\n\
             Writable: {}.\n",
            situation.writable
        );
        if let Some(failure) = &situation.failure {
            text.push_str(&format!(
                "Last failure: {failure}. Call environment with include [\"log\"] for \
                 the build output.\n"
            ));
        }
        if let Some(author) = situation.author {
            text.push_str(&format!("Git author: {author}\n"));
        }
        if let Some(sync) = &situation.folder_sync {
            text.push_str(&format!("Folder sync: {sync}\n"));
        }
        text.push_str(&format!(
            "Next: {}\n\
             Tools: the IDE's MCP tools (start with environment) and your file tools. \
             There are no skills, slash commands, or plugins here.",
            situation.next
        ));
        if self.workspace.imageless.refuses(&self.vision_key()) {
            text.push('\n');
            text.push_str(taste_core::imageless::ORIENTATION);
        }
        let summary = format!(
            "oriented with this prompt: {} mode{}",
            situation.mode,
            if situation.failure.is_some() {
                ", after a failure"
            } else {
                ""
            }
        );
        Some((text, summary))
    }

    /// The model this chat's session runs on, as the project's record of
    /// image-blind models keys it: the agent, and the model it reaches — a
    /// custom upstream's own model name, else this chat's choice or the
    /// agent's default.
    fn vision_key(&self) -> String {
        let agent = self.agent_id();
        let model = if agent == taste_acp::registry::CLAUDE_CODE_CUSTOM {
            taste_acp::authproxy::custom_model().and_then(|facts| facts.model)
        } else {
            self.model_value.borrow().clone()
        };
        format!("{agent}/{}", model.as_deref().unwrap_or("default"))
    }

    /// The prompt the turn now ending was answering — the front of the
    /// queue, before the turn's end takes it off — as its text and whether
    /// it carried an image.
    fn turn_prompt(&self) -> Option<(String, bool)> {
        self.pending_prompts.borrow().front().map(|prompt| {
            let images = prompt
                .attachments
                .iter()
                .any(|(_, block)| matches!(block, ContentBlock::Image(_)));
            (prompt.text.clone(), images)
        })
    }

    /// The model refused an image: after the event that said so is handled,
    /// since what follows ends the session it came from.
    fn images_refused_later(self: &Rc<Self>, said: String, failed: Option<(String, bool)>) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(pane) = weak.upgrade() {
                pane.images_refused(&said, failed);
            }
        });
    }

    /// This chat's model cannot read images, as its server just said: the
    /// project records it (`taste_core::imageless`), the IDE's tools stop
    /// handing this agent images, and the agent starts again on a fresh
    /// session whose orientation says so — the old one holds the image in
    /// its history, and every turn of it would fail the same way (David,
    /// 2026-10-24: "cache it (project-level), have it modify the
    /// orientation prompt it gets, and have it restart the agent with a new
    /// session"). Once in ten minutes: a second refusal soon after is
    /// noted and left to the user.
    fn images_refused(self: &Rc<Self>, said: &str, failed: Option<(String, bool)>) {
        let model = self.vision_key();
        let imageless = self.workspace.imageless.clone();
        if imageless.remember(&model, said) {
            let book = imageless.clone();
            crate::runtime::runtime().spawn_blocking(move || {
                if let Err(e) = book.persist() {
                    tracing::warn!("recording a model that cannot read images: {e:#}");
                }
            });
        }
        imageless.set_blind(&self.environment, true);
        let recent = self
            .images_restarted
            .get()
            .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(600));
        if recent {
            self.meta_row(&format!(
                "{model} refused an image again; not restarted a second time — start a new \
                 conversation if every turn fails"
            ));
            return;
        }
        self.images_restarted.set(Some(std::time::Instant::now()));
        self.meta_row(&format!(
            "{model} cannot read images: recorded for this project, and the agent restarted on \
             a new session that is told so (the old one held an image every turn would fail on)"
        ));
        self.reset_session(false);
        self.persisted_session.borrow_mut().take();
        self.notify_persist();
        self.ensure_client(None);
        // ...and the request it failed on goes to the new session, held
        // until it is up: a fresh session knows nothing of the old one, so
        // a restart that sent nothing left the agent idle and the request
        // unanswered (2026-10-24: "But no recovery?").
        if let Some((text, images)) = failed {
            if self
                .submit_prompt(image_refusal_carry(&text, images))
                .is_err()
            {
                self.note(
                    "the request the old session failed on could not be sent on; send it again",
                );
            }
        }
    }

    /// End the session. `clear_controls` only when the control structure is
    /// obsolete (switching agents, escorted fresh session); a plain
    /// disconnect keeps the controls visible and merely disables them.
    fn reset_session(&self, clear_controls: bool) {
        // An end on purpose: an agent its container's host runs is stopped,
        // since dropping the client alone leaves it working (a respawn
        // that wanted it to go on would attach to it instead of ending it).
        if let Some(client) = self.client.borrow().as_ref() {
            client.stop();
        }
        // Every ending of a session passes through here; saying so (with a
        // backtrace at debug) is how a respawn loop is read from the log.
        tracing::debug!(
            "chat {}: session reset (clear_controls={clear_controls}, live={})\n{}",
            self.environment,
            self.client.borrow().is_some(),
            std::backtrace::Backtrace::force_capture()
        );
        self.client.borrow_mut().take();
        self.session_info.borrow_mut().take();
        self.session_has_content.set(false);
        self.ready_ran.set(false);
        // The next session's first prompt says where it is again: whatever
        // the last one was told has gone with it.
        self.orientation_due.set(true);
        // What ran was a fact about the session that is ending; what was
        // refused is a fact about the chat and stays (`model_refused`).
        self.model_outcome.borrow_mut().take();
        // An armed-but-unopened conversation belongs to the session that is
        // being ended (and to the agent it was recorded against): starting
        // over must not silently resume it — nor one a refused launch was
        // holding for its retry.
        self.pending_restore.borrow_mut().take();
        self.refused_launch.borrow_mut().take();
        self.mode_config.borrow_mut().take();
        if clear_controls {
            self.needs_auth.set(false);
            self.mode_sync.borrow_mut().take();
            self.last_modes.borrow_mut().take();
            self.controls_signature.borrow_mut().take();
            clear_children(&self.controls);
        } else {
            self.controls.set_sensitive(false);
        }
        if clear_controls || !self.auth_box.is_visible() {
            // Agent switches rebuild everything; a plain disconnect keeps
            // a visible sign-in invitation — it is the way back in.
            clear_children(&self.auth_box);
            self.auth_box.set_visible(false);
        }
        self.permission_bar.set_reveal_child(false);
        self.drop_questions();
        self.stop_button.set_visible(false);
        self.set_busy(false);
        // What the session left streaming and running is over: the rows
        // stay, settled, and the next session's start fresh under them.
        self.update_model(|model| model.end_session());
        // The context's fill is NOT zeroed here: it belongs to the
        // conversation, and most endings resume it (`session/load` after a
        // disconnect, a relocation, a respawn), whose agent says nothing of
        // the fill until its next turn. A session that starts fresh empties
        // it (`empty_context`).
        self.session_usage.borrow_mut().take();
        self.session_cost.borrow_mut().take();
        // No process: whatever comes next — a respawn, a reconnect, or
        // nothing — says so itself, and an ending that is followed by
        // nothing must not leave a loading page waiting on it.
        self.sync_loading();
    }

    // --- transcript --------------------------------------------------------

    /// Change the conversation's model, and have the transcript follow it
    /// ([`Self::follow_model`]).
    fn update_model<T>(&self, change: impl FnOnce(&mut model::Model) -> T) -> T {
        let out = change(&mut self.model.borrow_mut());
        self.follow_model();
        out
    }

    /// The transcript follows the model: rows added go in at its end, rows
    /// changed are patched or drawn again where the list has them drawn,
    /// and the text mirror gets its lines.
    fn follow_model(&self) {
        let (changes, lines) = {
            let mut model = self.model.borrow_mut();
            (model.take_changes(), model.take_lines())
        };
        for (speaker, text) in lines {
            self.record_line(speaker, &text);
        }
        let mut added = Vec::new();
        let mut prompt = None;
        for change in changes {
            match change {
                model::Change::Added(id) => {
                    added.push(glib::BoxedAnyObject::new(Item::Row(id)));
                    if let Some(model::Kind::User(user)) =
                        self.model.borrow().row(id).map(|row| &row.kind)
                    {
                        prompt = Some((id, pin_text(&user.text, &user.attachments)));
                    }
                }
                model::Change::Changed(id) => self.refresh_row(id),
                model::Change::Removed(id) => {
                    // What was added since is not in the list yet.
                    if !added.is_empty() {
                        self.insert_items(&std::mem::take(&mut added));
                    }
                    self.remove_item(&Item::Row(id));
                    self.bound.borrow_mut().remove(&id);
                    let pinned = self
                        .last_prompt
                        .borrow()
                        .as_ref()
                        .is_some_and(|item| same_item(item, &Item::Row(id)));
                    if pinned {
                        self.last_prompt.borrow_mut().take();
                        self.pinned_float.set_visible(false);
                    }
                }
            }
        }
        if !added.is_empty() {
            self.insert_items(&added);
        }
        // A message drawn from the record is the newest prompt, as a card a
        // send draws is.
        if let Some((id, text)) = prompt {
            *self.last_prompt.borrow_mut() = Some(Item::Row(id));
            self.pinned_prompt_label.set_label(&text);
            self.pinned_float.set_visible(false);
        }
        self.follow_subagents();
    }

    /// `items` in at the end of the transcript, above the foot.
    fn insert_items(&self, items: &[glib::BoxedAnyObject]) {
        let at = self.store.n_items().saturating_sub(1);
        self.store.splice(at, 0, items);
        self.sync_placeholder();
    }

    /// Take `item` out of the transcript.
    fn remove_item(&self, item: &Item) {
        if let Some(position) = self.position_of(item) {
            self.store.remove(position);
        }
        let lit = self
            .lit
            .borrow()
            .as_ref()
            .is_some_and(|lit| same_item(lit, item));
        if lit {
            self.lit.borrow_mut().take();
            self.sync_open_jump();
        }
        self.sync_placeholder();
    }

    /// Bring prompt `prompt` to the top of the view: a marker's jump.
    pub(super) fn scroll_to_prompt(&self, prompt: &str) {
        let row = self.model.borrow().prompt_row(prompt);
        if let Some(row) = row {
            self.scroll_to_item(&Item::Row(row), 0.0);
        }
    }

    /// The list has bound `item` to `holder`: its row's widgets, built from
    /// the model now, or the widget it is.
    fn bind_item(&self, holder: &gtk::Box, item: &Item) {
        while let Some(child) = holder.first_child() {
            holder.remove(&child);
        }
        match item {
            Item::Row(id) => {
                let Some(row) = self.model.borrow().row(*id).cloned() else {
                    return;
                };
                let started = std::time::Instant::now();
                let view = self.build_row(&row);
                if let Some(builds) = self.probe_builds.borrow_mut().as_mut() {
                    builds
                        .entry(row_kind_name(&row.kind))
                        .or_default()
                        .push(started.elapsed().as_secs_f64() * 1000.0);
                }
                holder.append(&view.widget);
                self.bound
                    .borrow_mut()
                    .insert(*id, (holder.downgrade(), view));
            }
            Item::Widget(widget) => {
                if let Some(parent) = widget.parent().and_downcast::<gtk::Box>() {
                    parent.remove(widget);
                }
                holder.append(widget);
            }
        }
    }

    /// Row `id` changed: what the list shows of it follows — patched where
    /// only its line, its light, or a streaming answer's text moved, and
    /// built again otherwise. A row the list has not drawn is built from
    /// its data when it is.
    fn refresh_row(&self, id: model::RowId) {
        let Some(row) = self.model.borrow().row(id).cloned() else {
            return;
        };
        {
            let mut bound = self.bound.borrow_mut();
            let Some((_, view)) = bound.get_mut(&id) else {
                return;
            };
            if self.patch_row(view, &row) {
                return;
            }
        }
        self.rebuild_row(id);
    }

    /// Build row `id`'s widgets again, where the list has it drawn.
    fn rebuild_row(&self, id: model::RowId) {
        let Some(row) = self.model.borrow().row(id).cloned() else {
            return;
        };
        let holder = self
            .bound
            .borrow()
            .get(&id)
            .and_then(|(holder, _)| holder.upgrade());
        let Some(holder) = holder else {
            self.bound.borrow_mut().remove(&id);
            return;
        };
        let view = self.build_row(&row);
        while let Some(child) = holder.first_child() {
            holder.remove(&child);
        }
        holder.append(&view.widget);
        self.bound
            .borrow_mut()
            .insert(id, (holder.downgrade(), view));
    }

    /// Open or close step `id` onto its content.
    fn set_step_expanded(&self, id: model::RowId, open: bool) {
        self.update_model(|model| model.set_expanded(id, open));
    }

    /// Close what is streaming, and draw a message still being assembled.
    fn finalize_stream(&self) {
        self.update_model(|model| model.finalize());
    }

    /// Settle every step still marked running: nothing can be running once
    /// its turn has ended, its session has, or a replayed history has
    /// finished arriving — the agent only never said how the call ended. A
    /// step left spinning under "stopped" or "new session" claimed work in
    /// progress that nothing was doing (David, 2026-09-23: "This shouldn't
    /// still be spinning"). Its dot says what is known and no more:
    /// neither green nor red, with the reason on hover.
    fn settle_running_steps(&self) {
        self.update_model(|model| model.settle_running());
    }

    /// To the end of the conversation, as the list stands now and once it
    /// has measured what it finds there.
    fn scroll_to_end(&self) {
        if self.store.n_items() <= 1 {
            return;
        }
        // Following from here: every change in the list's extent as it
        // measures what it finds at the end pins the rest of the way.
        self.stick_to_bottom.set(true);
        pin_to_end(&self.list, &self.transcript_scroller.vadjustment());
    }

    /// Bring `item` to the top of the view, `inset` below its edge: the
    /// list brings it into view, and on each frame after, once it is laid
    /// out, it is moved the rest of the way, until it has held still two
    /// frames running — the list measuring its neighbours moves it — and
    /// `then` is told where it came to rest. A reader scrolling meanwhile is
    /// where they want to be, and it stops; so does a frame count that
    /// nothing settles in.
    fn scroll_to_item(&self, item: &Item, inset: f32) {
        self.scroll_to_item_then(item, inset, |_| {});
    }

    fn scroll_to_item_then(
        &self,
        item: &Item,
        inset: f32,
        then: impl FnOnce(&gtk::Widget) + 'static,
    ) {
        let Some(position) = self.position_of(item) else {
            return;
        };
        self.stick_to_bottom.set(false);
        self.list
            .scroll_to(position, gtk::ListScrollFlags::NONE, None);
        let weak = self.weak_self.borrow().clone();
        let item = item.clone();
        let asked = std::time::Instant::now();
        let (frames, still) = (Cell::new(0u32), Cell::new(0u32));
        let then = RefCell::new(Some(then));
        self.transcript_scroller
            .add_tick_callback(move |scroller, _| {
                let Some(pane) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                frames.set(frames.get() + 1);
                let reader_moved = pane.reader_scrolled.get().is_some_and(|at| at > asked);
                if reader_moved || frames.get() > SCROLL_SETTLE_FRAMES {
                    return glib::ControlFlow::Break;
                }
                let Some(widget) = pane.item_widget(&item).filter(|w| w.is_mapped()) else {
                    return glib::ControlFlow::Continue;
                };
                let Some(bounds) = widget.compute_bounds(scroller) else {
                    return glib::ControlFlow::Continue;
                };
                let by = f64::from(bounds.y() - inset);
                if by.abs() >= 1.0 {
                    let adjustment = scroller.vadjustment();
                    adjustment.set_value((adjustment.value() + by).max(adjustment.lower()));
                    still.set(0);
                    return glib::ControlFlow::Continue;
                }
                still.set(still.get() + 1);
                if still.get() < 2 {
                    return glib::ControlFlow::Continue;
                }
                if let Some(then) = then.borrow_mut().take() {
                    then(&widget);
                }
                glib::ControlFlow::Break
            });
    }

    /// Where `item` stands against the rows on screen, when it is not on
    /// screen itself: above them all (`Less`), below (`Greater`). Row ids
    /// run in the transcript's order, and a widget item stands just before
    /// the first row after it. Against the rows ON SCREEN, not the rows the
    /// list has bound: it keeps a hundred or so either side of the view
    /// bound and unmapped, and an item among those is off screen all the
    /// same.
    fn side_of(&self, item: &Item) -> Option<std::cmp::Ordering> {
        let after = match item {
            Item::Row(id) => id + 1,
            Item::Widget(_) => {
                let position = self.position_of(item)?;
                (position + 1..self.store.n_items())
                    .find_map(|at| match self.item_at(at) {
                        Some(Item::Row(id)) => Some(id),
                        _ => None,
                    })
                    .unwrap_or_else(|| self.model.borrow().next_id())
            }
        };
        let (first, last) = self.rows_on_screen()?;
        if first >= after {
            Some(std::cmp::Ordering::Less)
        } else if last < after {
            Some(std::cmp::Ordering::Greater)
        } else {
            Some(std::cmp::Ordering::Equal)
        }
    }

    /// The first and last rows reaching into the view.
    fn rows_on_screen(&self) -> Option<(model::RowId, model::RowId)> {
        let scroller: &gtk::Widget = self.transcript_scroller.upcast_ref();
        let height = scroller.height() as f32;
        let bound = self.bound.borrow();
        let mut on = bound.iter().filter_map(|(id, (_, view))| {
            if !view.widget.is_mapped() {
                return None;
            }
            let bounds = view.widget.compute_bounds(scroller)?;
            (bounds.y() + bounds.height() > 0.0 && bounds.y() < height).then_some(*id)
        });
        let first = on.next()?;
        Some(on.fold((first, first), |(lo, hi), id| (lo.min(id), hi.max(id))))
    }

    /// Whether the transcript has a row: an item beside the foot.
    fn has_rows(&self) -> bool {
        self.store.n_items() > 1
    }

    /// The empty chat's page while there is no row, the transcript once
    /// there is.
    fn sync_placeholder(&self) {
        let name = if self.has_rows() {
            "list"
        } else if self.loading.borrow().is_some() {
            "loading"
        } else {
            "empty"
        };
        if self.transcript_stack.visible_child_name().as_deref() != Some(name) {
            self.transcript_stack.set_visible_child_name(name);
            // The first row in, or the last out, moves the loading phase
            // between the page and the working line.
            self.sync_busy_row();
        }
    }

    /// Re-read whether this chat is loading, and say it: the page in an
    /// empty transcript, the working line over one with rows in it, and
    /// the line above the composer stood down where it would only say the
    /// same. Cheap — a lookup and a lock or two — and called wherever the
    /// facts it reads change: the link's status (`sync_link_badge`), the
    /// environment's state, a hold, a spawn, a reconnect, a history drawn.
    fn sync_loading(&self) {
        let probe = self.probe_loading.borrow().clone();
        let now = probe.or_else(|| loading(&self.loading_facts()));
        if *self.loading.borrow() != now {
            if let Some(phase) = &now {
                tracing::debug!("chat {}: loading — {}", self.environment, phase.words());
            }
            *self.loading.borrow_mut() = now.clone();
        }
        if let Some(phase) = &now {
            self.loading_page
                .set_title(&phase.title(&self.agent_name()));
            self.loading_page.set_description(Some(&phase.sentence()));
            match (phase.starting(), self.loading_page.paintable().is_some()) {
                (true, false) => self
                    .loading_page
                    .set_paintable(Some(&adw::SpinnerPaintable::new(Some(&self.loading_page)))),
                (false, true) => self.loading_page.set_paintable(gtk::gdk::Paintable::NONE),
                _ => {}
            }
        }
        self.sync_placeholder();
        self.sync_revive_bar();
        self.sync_busy_row();
    }

    /// The facts [`loading`] decides from, read now.
    fn loading_facts(&self) -> LoadingFacts {
        LoadingFacts {
            needs_auth: self.needs_auth.get(),
            session_live: self.session_info.borrow().is_some(),
            drawing_history: self.drawing_history.get(),
            reattaching: self.reattaching.get().is_some(),
            client_live: self.client.borrow().is_some(),
            resuming: self.replaying.get(),
            relocated: self.relocated.get(),
            reconnect_due: self.reconnect_due.get(),
            wait: self.container_wait.get(),
            refused_launch: self.refused_launch.borrow().is_some(),
            container: self.container_loading(),
            agent_owed: self.persisted_session.borrow().is_some(),
        }
    }

    /// What this chat's container is doing that an agent waiting on it
    /// can still expect something from — or `None` when nothing about it
    /// is coming. The one predicate both the loading state and a refused
    /// launch's note ask, so the page never waits on what the note calls
    /// final, and the note never lands while the page is still waiting.
    fn container_loading(&self) -> Option<Loading> {
        use taste_devcontainer::{AgentHosting, SupervisorState};
        if taste_acp::sandbox::inside_container() {
            return None;
        }
        let supervisor = self.environments.get(&self.environment)?;
        if let Some(moving) = self.moving_words() {
            return Some(Loading::Moving(moving));
        }
        let state = supervisor.state();
        match &state {
            SupervisorState::Preparing { what } => return Some(Loading::Preparing(what.clone())),
            SupervisorState::Building => return Some(Loading::Building),
            SupervisorState::Starting => return Some(Loading::StartingContainer),
            _ => {}
        }
        if supervisor.exec().has_exec_target() {
            // Before the hosting question: a frozen VM answers none, and a
            // channel waited on there was the whole of what a chat said
            // while the host's disk was full (2026-12-06).
            if self.environments.paused_vm_of(&self.environment).is_some() {
                return Some(Loading::Paused);
            }
            return match supervisor.agent_hosting() {
                AgentHosting::Unknown => Some(Loading::Hosting),
                AgentHosting::Yes
                    if supervisor.channel_paths().is_none() && !self.channel_failed.get() =>
                {
                    Some(Loading::Channel)
                }
                AgentHosting::Yes | AgentHosting::No { .. } => None,
            };
        }
        // Not up and not on its way. Stopped or failed, nothing is coming;
        // short of those, the user's own environment is — the IDE brings
        // its container up on its own, and at a launch it reads as not
        // started yet (`container_gate`). Anyone else's waits on a Start.
        match state {
            SupervisorState::Stopped | SupervisorState::Failed { .. } => None,
            _ if self.environment.is_primary() => Some(Loading::Container),
            _ => None,
        }
    }

    /// The working line's words while the agent is loading under a
    /// transcript that already has rows — a conversation still on screen
    /// from before, or a message sent while waiting — where the page
    /// would hide them. Not while the line above the composer is up: a
    /// held message's "sends when it is up" already says the wait.
    fn loading_line(&self) -> Option<String> {
        if !self.has_rows() || self.revive_bar.reveals_child() {
            return None;
        }
        let loading = self.loading.borrow();
        let phase = loading.as_ref()?;
        Some(format!(
            "{} — {}…",
            phase.title(&self.agent_name()),
            phase.words()
        ))
    }

    /// Restoring a conversation's state from its record, as opposed to
    /// living it.
    fn restoring(&self) -> bool {
        self.replaying.get() || self.drawing_history.get()
    }

    pub fn set_on_open_document(&self, hook: OpenDocumentHook) {
        *self.on_open_document.borrow_mut() = Some(hook);
    }

    /// The key a row's document opens under: the row's id, which is how
    /// the row is lit while that document is the tab in front. A step's are
    /// keyed by its call instead (`rows.rs`, `step_content`).
    pub(super) fn row_doc(&self, id: model::RowId, what: &str) -> String {
        format!("{ROW_DOC}{id}/{what}")
    }

    /// The editor's tab in front is (or is not) one of this chat's
    /// documents: its step wears the blue an open item's row wears
    /// everywhere else in the window (David, 2026-09-07: "anything open in
    /// the editor panel area should highlight the item that would open it
    /// … include agent chat items"). One lit row at a time.
    pub fn highlight_document(&self, key: Option<&str>) {
        let item = key.and_then(|key| {
            if let Some(id) = key
                .strip_prefix(ROW_DOC)
                .and_then(|rest| rest.split('/').next())
                .and_then(|id| id.parse::<model::RowId>().ok())
            {
                return self.model.borrow().row(id).map(|_| Item::Row(id));
            }
            // A step's documents are keyed by its call, which a restore
            // brings back the same.
            // A subagent's own step's, by its launch's row, which stands
            // for its steps in the transcript.
            let call = key.split('/').next().unwrap_or(key);
            let model = self.model.borrow();
            model
                .step_row(call)
                .or_else(|| model.launch_row_of(call))
                .map(Item::Row)
        });
        let previous = self.lit.replace(item.clone());
        if let Some(Item::Widget(row)) = &previous {
            row.remove_css_class("doc-open");
        }
        if let Some(Item::Widget(row)) = &item {
            row.add_css_class("doc-open");
        }
        let lit = match item {
            Some(Item::Row(id)) => Some(id),
            _ => None,
        };
        self.update_model(|model| model.light(lit));
        self.sync_open_jump();
    }

    /// Show the jump to the lit row on whichever edge it has scrolled past,
    /// and neither while it is on screen. The top pill sits under the
    /// pinned prompt; the bottom one stacks above "Jump to latest" when
    /// both have something to say. The prompt row itself, once pinned, is
    /// on screen as its pin — no pill for that.
    fn sync_open_jump(&self) {
        let lit = self.lit.borrow().clone();
        let pinned = self.pinned_float.is_visible();
        let is_pinned_prompt = pinned
            && match (&lit, self.last_prompt.borrow().as_ref()) {
                (Some(lit), Some(prompt)) => same_item(lit, prompt),
                _ => false,
            };
        let top = if pinned {
            self.pinned_plate.height() as f32
        } else {
            0.0
        };
        let (up, down) = match lit.filter(|_| !is_pinned_prompt) {
            None => (false, false),
            Some(item) => match self
                .item_widget(&item)
                .filter(|widget| widget.is_mapped())
                .and_then(|widget| widget.compute_bounds(&self.transcript_scroller))
            {
                Some(bounds) => {
                    let bottom = self.transcript_scroller.height() as f32;
                    (bounds.y() + bounds.height() <= top, bounds.y() >= bottom)
                }
                // Not drawn: off one edge or the other, by far.
                None => match self.side_of(&item) {
                    Some(std::cmp::Ordering::Less) => (true, false),
                    Some(std::cmp::Ordering::Greater) => (false, true),
                    _ => (false, false),
                },
            },
        };
        self.open_jump_up.set_inset(if pinned {
            self.pinned_plate.height()
        } else {
            0
        });
        self.open_jump_down
            .set_inset(if self.jump_banner.reveals_child() {
                self.open_jump_down.height()
            } else {
                0
            });
        self.open_jump_up.show(up);
        self.open_jump_down.show(down);
        self.sync_bottom_room();
    }

    /// The transcript ends above whatever floats over its foot — the jump
    /// banner, the open-item pill — so the last row is never under one
    /// (David, 2026-09-08: "the last stuff in the agent chat cuts off").
    /// The foot is scrollable room, and it grows with whatever floats;
    /// `TRANSCRIPT_FOOT` is what is there when nothing does.
    fn sync_bottom_room(&self) {
        let mut room = TRANSCRIPT_FOOT;
        if self.jump_banner.reveals_child() {
            room += self.jump_banner.height().max(30) + 8;
        }
        if self.open_jump_down.widget.reveals_child() {
            room += self.open_jump_down.height() + 8;
        }
        if self.foot_room.replace(room) != room {
            self.foot.set_height_request(room);
        }
    }

    /// Bring the lit row just under the pinned prompt (or the top), and let
    /// go of the tail so the next streamed line does not yank the view back.
    fn scroll_to_lit_row(&self) {
        let Some(item) = self.lit.borrow().clone() else {
            return;
        };
        let top = if self.pinned_float.is_visible() {
            self.pinned_plate.height() as f32
        } else {
            0.0
        };
        self.scroll_to_item(&item, top + 8.0);
    }

    /// The way out of a clipped block: what opens `doc` in the editor,
    /// under `key` so a second click finds the tab it already opened.
    fn opener(&self, key: &str, doc: Document) -> Rc<dyn Fn()> {
        let hook = self.on_open_document.borrow().clone();
        let key = key.to_string();
        Rc::new(move || {
            if let Some(hook) = &hook {
                hook(&key, doc.clone());
            }
        })
    }

    /// "… N more lines · open in the editor", as the line that does so.
    fn more_button(&self, key: &str, hidden: usize, tooltip: &str, doc: Document) -> gtk::Button {
        self.open_line(key, &more_label(hidden), tooltip, doc)
    }

    /// [`Self::more_button`] for a document read when the line is
    /// clicked rather than when it is made: what it opens may grow after
    /// the line is said (a response still streaming).
    fn more_button_with(
        &self,
        key: &str,
        hidden: usize,
        tooltip: &str,
        doc: Rc<dyn Fn() -> Document>,
    ) -> gtk::Button {
        let button = open_line_button(&more_label(hidden), tooltip);
        let hook = self.on_open_document.borrow().clone();
        let key = key.to_string();
        button.connect_clicked(move |_| {
            if let Some(hook) = &hook {
                hook(&key, doc());
            }
        });
        button
    }

    /// [`Self::more_button`] saying something else: the same dim line,
    /// opening `doc`.
    fn open_line(&self, key: &str, label: &str, tooltip: &str, doc: Document) -> gtk::Button {
        let button = open_line_button(label, tooltip);
        let open = self.opener(key, doc);
        button.connect_clicked(move |_| open());
        button
    }

    /// The pinned copy shows exactly while the last prompt's own card is
    /// FULLY above the viewport — scrolled past (or capped out of the
    /// list). Any part still visible means no pin: overlaying a duplicate
    /// on the real card would cover it and its copy button.
    fn sync_pinned_prompt(&self) {
        let visible = match self.last_prompt.borrow().clone() {
            Some(item) => match self
                .item_widget(&item)
                .filter(|widget| widget.is_mapped())
                .and_then(|widget| widget.compute_bounds(&self.transcript_scroller))
            {
                Some(bounds) => bounds.y() + bounds.height() < 0.0,
                // Not drawn: pinned while the reader is below it.
                None => self.side_of(&item) == Some(std::cmp::Ordering::Less),
            },
            None => false,
        };
        self.pinned_float.set_visible(visible);
    }

    /// Show or hide the working indicator. It is a sibling below the
    /// transcript, so toggling it resizes the viewport — the tail policy
    /// picks that up as a page-size change and re-pins the bottom.
    /// Something an environment's row renders about this chat has changed
    /// — a turn starting or ending, a permission request arriving or being
    /// answered.
    ///
    /// A chat in an environment nobody has selected has no other way to
    /// reach the user inside the window, and the *arrival* of a permission
    /// request is the moment that matters: waiting for the next fleet
    /// refresh to light the row would make the marker late exactly when it
    /// is urgent.
    fn note_activity(&self) {
        let hook = self.on_busy.borrow().clone();
        if let Some(hook) = hook {
            hook(self.busy.get());
        }
    }

    /// The agent offered replies to its question (`suggest_replies`):
    /// held until it has asked it, then drawn as buttons (`show_replies`).
    pub fn offer_replies(self: &Rc<Self>, replies: Vec<taste_core::Reply>, several: bool) {
        self.clear_replies();
        *self.pending_replies.borrow_mut() = replies;
        self.replies_several.set(several);
        if self.busy.get() {
            self.show_replies_once_said();
        } else {
            self.show_replies();
        }
    }

    /// The pending replies, shown once the agent has written nothing for
    /// [`SAID_ITS_PIECE`], counted again from now. Not at the turn's end
    /// alone: a turn stays open for as long as a background subagent of its
    /// works, so a question asked and left standing had "answer that below"
    /// with nothing below it (David, 2027-01-01, whose message then brought
    /// the choices up in the log instead: "I've superseded the question").
    fn show_replies_once_said(&self) {
        if let Some(wait) = self.replies_wait.borrow_mut().take() {
            wait.remove();
        }
        let weak = self.weak_self.borrow().clone();
        let wait = glib::timeout_add_local_once(SAID_ITS_PIECE, move || {
            let Some(pane) = weak.upgrade() else { return };
            pane.replies_wait.borrow_mut().take();
            if !pane.pending_replies.borrow().is_empty() && !pane.replies_bar.reveals_child() {
                pane.show_replies();
            }
        });
        *self.replies_wait.borrow_mut() = Some(wait);
    }

    /// The pending replies as buttons, the likeliest first and filled: a
    /// click sends that reply the way Dispatch sends a typed one, which
    /// leaves whatever is half-typed there alone (David, 2026-09-23: "Make
    /// it so the agent can suggest next steps that appear as buttons so I
    /// don't have to type/say a response").
    fn show_replies(self: &Rc<Self>) {
        while let Some(child) = self.replies_box.first_child() {
            self.replies_box.remove(&child);
        }
        let replies = self.pending_replies.borrow().clone();
        // The replies answer the turn's answer: every response since its
        // last step of work, shown whole, so what they choose between is
        // on screen above them. Not the last response alone: an agent that
        // wrote its answer, offered the replies, and then asked its
        // question in a line of its own left the answer clipped, and the
        // replies naming "all six" of a list nobody could see (David,
        // 2026-10-05: "Which 'all six'?").
        if !replies.is_empty() {
            self.update_model(|model| model.unclip_turn());
        }
        if replies.is_empty() {
            self.replies_bar.set_reveal_child(false);
            return;
        }
        // One radio a reply, the likeliest first and picked, and a reply of
        // the user's own as the last, as the question card has it; Send
        // sends the one picked the way Dispatch sends a typed one, which
        // leaves whatever is half-typed there alone. Replies that combine
        // (`several`) are checkboxes instead, none ticked, and Send sends
        // every one ticked together (David, 2026-10-21: "I sometimes want
        // the first and third options. Could these be checkboxes?").
        let several = self.replies_several.get();
        let mut picks: Vec<(gtk::CheckButton, String)> = Vec::new();
        let mut leader: Option<gtk::CheckButton> = None;
        for reply in &replies {
            let button = gtk::CheckButton::new();
            if !several {
                match &leader {
                    Some(leader) => button.set_group(Some(leader)),
                    None => {
                        button.set_active(true);
                        leader = Some(button.clone());
                    }
                }
            }
            // The label in the body's colour, and what choosing it does
            // lighter under it, as the question card has an option's
            // description.
            self.replies_box.append(&question_option(
                &button,
                &reply.label,
                reply.description.as_deref(),
                several,
            ));
            picks.push((button, reply.label.clone()));
        }
        let own = gtk::CheckButton::builder()
            .valign(gtk::Align::Center)
            .build();
        if let Some(leader) = &leader {
            own.set_group(Some(leader));
        }
        let entry = gtk::Entry::builder()
            .placeholder_text("Your own answer")
            .hexpand(true)
            .build();
        own.update_relation(&[gtk::accessible::Relation::LabelledBy(&[entry.upcast_ref()])]);
        {
            let focus = gtk::EventControllerFocus::new();
            let own = own.clone();
            focus.connect_enter(move |_| own.set_active(true));
            entry.add_controller(focus);
        }
        {
            let own = own.clone();
            entry.connect_changed(move |entry| {
                if !entry.text().is_empty() {
                    own.set_active(true);
                }
            });
        }
        {
            let entry = entry.clone();
            own.connect_toggled(move |own| {
                if own.is_active() && !entry.has_focus() {
                    entry.grab_focus();
                }
            });
        }
        let own_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        own_row.add_css_class("question-option");
        own_row.append(&own);
        own_row.append(&entry);
        self.replies_box.append(&own_row);
        let send = gtk::Button::builder()
            .label("Send")
            .css_classes(["suggested-action", "pill-action"])
            .halign(gtk::Align::End)
            .tooltip_text("Send the reply picked")
            .build();
        let go: Rc<dyn Fn()> = {
            let (weak, own, entry) = (Rc::downgrade(self), own.clone(), entry.clone());
            let replies = replies.clone();
            Rc::new(move || {
                let Some(pane) = weak.upgrade() else { return };
                // The card as answered: every reply, the ones picked
                // chosen, and what was written in the box while its own
                // radio is the one picked.
                let mut asked = model::Asked::replies(&replies, several);
                for (option, (button, _)) in asked.options.iter_mut().zip(&picks) {
                    option.chosen = button.is_active();
                }
                let typed = entry.text().trim().to_string();
                if own.is_active() && !typed.is_empty() {
                    asked.own = Some(typed);
                }
                pane.send_reply(asked);
            })
        };
        {
            let go = go.clone();
            entry.connect_activate(move |_| go());
        }
        send.connect_clicked(move |_| go());
        self.replies_box.append(&send);
        self.replies_bar.set_reveal_child(!replies.is_empty());
    }

    /// The suggested replies answered as `asked` says, and the reply sent
    /// the way Dispatch sends a typed one. Nothing chosen sends nothing.
    fn send_reply(self: &Rc<Self>, asked: model::Asked) {
        let Some(reply) = self.take_reply(asked) else {
            return;
        };
        if let Err(why) = self.send_from(reply, Vec::new()) {
            self.meta_row(&format!("the reply was not sent: {why}"));
        }
    }

    /// The suggested replies answered as `asked` says: the card down, and
    /// the answer kept on the step that offered them, so the log says what
    /// was on the table and what was picked. The reply to send, or `None`
    /// for nothing chosen, which leaves the card up.
    fn take_reply(&self, asked: model::Asked) -> Option<String> {
        let reply = reply_text(&asked);
        if reply.is_empty() {
            return None;
        }
        self.clear_replies();
        let call = self.model.borrow().last_offer().map(str::to_string);
        if let Some(call) = call {
            self.answered(
                Some(&call),
                model::Answered {
                    questions: vec![asked],
                    skipped: false,
                },
            );
        }
        Some(reply)
    }

    /// How the questions `call` asked were answered, in the record and on
    /// the call's step — or, with no call, on a row of their own
    /// (`model::Record::Answer`).
    fn answered(&self, call: Option<&str>, answered: model::Answered) {
        self.record(answered.record(call));
        self.update_model(|model| model.answer(call, answered));
    }

    /// Take the replies down: one was chosen, or a message went out, into
    /// the turn or after it, that goes past the question.
    fn clear_replies(&self) {
        if let Some(wait) = self.replies_wait.borrow_mut().take() {
            wait.remove();
        }
        self.pending_replies.borrow_mut().clear();
        self.replies_bar.set_reveal_child(false);
    }

    /// The replay is over: the question the restored conversation ended on
    /// keeps its replies — unless a message waiting to go answers it, or
    /// the agent kept no conversation to answer.
    fn settle_replayed_replies(self: &Rc<Self>, restored: bool) {
        let answered = !self.pending_prompts.borrow().is_empty();
        if !restored || answered || self.pending_replies.borrow().is_empty() {
            self.clear_replies();
        } else if self.busy.get() {
            self.show_replies_once_said();
        } else {
            self.show_replies();
        }
    }

    fn set_busy(&self, busy: bool) {
        self.busy.set(busy);
        // The environment's rebuild waits for a turn to end before it
        // replaces the container this agent lives in
        // (`Supervisor::set_turn_running`).
        if let Some(supervisor) = self.environments.get(&self.environment) {
            supervisor.set_turn_running(busy);
            // A turn that ended with news it was waiting on undelivered —
            // no tool call after it was posted — has it sent now
            // (`on_news_waiting`).
            if !busy && supervisor.has_wake_news() {
                self.workspace
                    .events
                    .publish(taste_core::Event::NewsWaiting {
                        env: self.environment.clone(),
                    });
            }
        }
        if busy {
            // The silence clock starts with the turn, not with its first
            // word: a model whose machine is asleep never sends one, and
            // that is exactly the case the clock is for.
            self.last_word.set(Some(std::time::Instant::now()));
            self.start_quiet_tick();
        } else {
            // A turn that has ended has nothing in flight to name.
            self.away_turn.set(None);
            *self.activity.borrow_mut() = BUSY_IDLE.to_string();
            self.busy_label.set_label(BUSY_IDLE);
            if let Some(tick) = self.quiet_tick.borrow_mut().take() {
                tick.remove();
            }
        }
        self.sync_busy_row();
        // Mid-turn sends are QUEUED by the session layer, not refused — so
        // the button says "Queue" rather than pretending to send now or
        // going dead and stranding what the user just typed. Disabling it
        // would be the dishonest choice here: the send genuinely works. An
        // agent that steers takes the message into the turn, and for it
        // the button says Send, as it does.
        if busy && self.steers() {
            self.send_button.set_label("Send");
            self.send_button.set_tooltip_text(Some(SEND_TOOLTIP_STEER));
        } else if busy {
            self.send_button.set_label("Queue");
            self.send_button.set_tooltip_text(Some(SEND_TOOLTIP_QUEUED));
        } else {
            self.send_button.set_label("Send");
            self.send_button.set_tooltip_text(Some(SEND_TOOLTIP));
        }
        // The tab strip mirrors this as the page's spinner, so a background
        // chat still shows it is working.
        let hook = self.on_busy.borrow().clone();
        if let Some(hook) = hook {
            hook(busy);
        }
    }

    /// Show the working line only when the turn is genuinely working.
    ///
    /// A permission card up means the turn is *stopped*, waiting on the person
    /// reading it — and a spinner over that is a lie about who is holding
    /// things up. The card itself is the honest indicator meanwhile, so the
    /// row goes away rather than spinning beside it.
    fn sync_busy_row(&self) {
        let waiting = self.card_up();
        let working = self.busy.get() && !waiting;
        // ...or the agent coming up under rows already drawn, which is the
        // same line saying the same kind of thing: something is under way
        // and nothing needs the user (`loading_line`). A turn outranks it.
        let line = if self.busy.get() {
            None
        } else {
            self.loading_line()
        };
        // A wait on the environment stands still; a turn or the agent
        // starting turns ([`Loading::starting`]).
        let turning = working
            || (line.is_some()
                && self
                    .loading
                    .borrow()
                    .as_ref()
                    .is_some_and(Loading::starting));
        if turning {
            self.busy_spinner.start();
        } else {
            self.busy_spinner.stop();
        }
        match &line {
            Some(text) => {
                if self.busy_label.label() != text.as_str() {
                    self.busy_label.set_label(text);
                }
                self.loading_line_shown.set(true);
            }
            None => {
                if self.loading_line_shown.replace(false) {
                    let activity = self.activity.borrow().clone();
                    self.busy_label.set_label(&activity);
                }
            }
        }
        self.busy_row.set_visible(working || line.is_some());
    }

    /// Name what the turn is doing, from the tool call that just started.
    ///
    /// It reads as an echo of the card above it only while the transcript is
    /// pinned to the bottom. Scrolled up — which is what the jump banner
    /// exists for — the cards are gone and this line is the only thing on
    /// screen that says what is happening.
    ///
    /// Bounded on purpose: one line, clipped, and only from a call the agent
    /// actually reported as running. Everything else keeps saying "Working…",
    /// which is the truth when the model is writing.
    fn set_activity(&self, title: &str) {
        // A step drawn from the record is not what is happening now.
        if self.drawing_history.get() {
            return;
        }
        let text = single_line(title, 72);
        *self.activity.borrow_mut() = if text.is_empty() {
            self.idle_activity()
        } else {
            text
        };
        self.draw_activity_line();
    }

    /// What the working line says between a turn's steps: "Working…", or
    /// for a turn this window did not start, since when — and that the IDE
    /// was away, when its prompt reached the agent before this window was.
    fn idle_activity(&self) -> String {
        match self.away_turn.get() {
            Some(since) => away_working(
                since,
                since < launched_ms() && self.away_from.get().is_none_or(|left| since >= left),
            ),
            None => BUSY_IDLE.to_string(),
        }
    }

    /// The working line as it should read now: what the turn is doing,
    /// and — once the session has been silent long enough to wonder —
    /// for how long, with Stop named as the way out after a minute. A
    /// model whose machine went to sleep, or a network that went away,
    /// produces exactly this silence; the proxy ends a dead stream on its
    /// own after ninety seconds, and this is what the user reads in the
    /// meantime and in the cases the proxy does not see (David,
    /// 2026-09-16: "You should handle the API going away without hanging
    /// on Working").
    fn draw_activity_line(&self) {
        let activity = self.activity.borrow();
        let quiet = self
            .last_word
            .get()
            .map(|since| since.elapsed())
            .unwrap_or_default();
        // Asked only when the line will use it, and never while the model is
        // being written: a plain borrow of the step cards from inside their
        // own update once panicked the IDE out of existence.
        let tool_running = quiet >= std::time::Duration::from_secs(20)
            && self
                .model
                .try_borrow()
                .is_ok_and(|model| model.any_running());
        let traffic =
            taste_acp::authproxy::handle().map(|proxy| proxy.traffic(self.environment.as_str()));
        let label = working_line(&activity, quiet, tool_running, traffic);
        self.busy_label.set_label(&label);
    }

    /// The session said something: the silence starts over. Called on
    /// every update while a turn is in flight, which is why it does no
    /// drawing of its own — the tick redraws once a second.
    fn note_word(&self) {
        self.last_word.set(Some(std::time::Instant::now()));
    }

    /// Once a second while the turn runs, redraw the working line so a
    /// silence shows its length. One tick per turn; `set_busy(false)`
    /// removes it.
    fn start_quiet_tick(&self) {
        if self.quiet_tick.borrow().is_some() {
            return;
        }
        let weak = self.weak_self.borrow().clone();
        if weak.upgrade().is_none() {
            return;
        }
        {
            let id = glib::timeout_add_seconds_local(1, move || {
                let Some(pane) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if !pane.busy.get() {
                    pane.quiet_tick.borrow_mut().take();
                    return glib::ControlFlow::Break;
                }
                pane.draw_activity_line();
                glib::ControlFlow::Continue
            });
            *self.quiet_tick.borrow_mut() = Some(id);
        }
    }

    /// Move an accepted prompt's card to where the conversation actually
    /// reached it, and leave a marker at the point it was typed.
    ///
    /// A prompt sent mid-turn is appended where it was TYPED — but by the time
    /// the agent takes it, a whole turn of replies and tool calls sits in
    /// between, so that is not where it joins the conversation. Reading the
    /// transcript back, the prompt appeared to come before answers it never
    /// saw. Returns the marker's row so it can be cleaned up with the card.
    /// Take the prompt a turn was for off the queue, with every message
    /// that went out inside it (`PendingPrompt::joined`).
    /// A turn this window did not start — one it attached to, or one the
    /// agent's host began (`SessionEvent::TurnRunning`) — was for none of
    /// them: what is at the front then is a message sent during it, which
    /// stays, and the next turn is this window's again.
    fn pop_turn(&self) -> Vec<PendingPrompt> {
        if self.away_turn.take().is_some() {
            return Vec::new();
        }
        let mut pending = self.pending_prompts.borrow_mut();
        let mut turn: Vec<PendingPrompt> = pending.pop_front().into_iter().collect();
        while pending.front().is_some_and(|prompt| prompt.joined) {
            turn.extend(pending.pop_front());
        }
        turn
    }

    /// The turn at the front was delivered and worked on, whatever ended
    /// it: off the queue, and taken, if its first word never came.
    fn turn_delivered(&self) {
        for prompt in self.pop_turn() {
            if !prompt.taken {
                self.take_prompt(&prompt.prompt, None);
            }
        }
    }

    /// The queued prompt at `index` has gone to the agent: its card moves
    /// to where the conversation took it, and its badge says how long it
    /// waited.
    fn accept_queued(self: &Rc<Self>, index: usize) {
        let accepted = {
            let mut pending = self.pending_prompts.borrow_mut();
            pending.get_mut(index).and_then(|prompt| {
                let queued = prompt.queued.take()?;
                prompt.taken = true;
                Some((prompt.prompt.clone(), queued.note()))
            })
        };
        if let Some((prompt, note)) = accepted {
            self.take_prompt(&prompt, Some(note));
        }
    }

    fn meta_row(&self, text: &str) {
        self.meta_row_id(text);
    }

    /// A note from the IDE in the transcript, and in the record: its row.
    /// Written while a prompt is being briefed, it is that prompt's, and
    /// goes where it goes ([`Holding`]).
    fn meta_row_id(&self, text: &str) -> Option<model::RowId> {
        let briefing = self
            .holding
            .borrow()
            .as_ref()
            .map(|held| held.prompt.clone())
            .filter(|_| !self.replaying.get() && !self.from_record.get());
        match briefing {
            Some(prompt) => {
                self.record(serde_json::json!({
                    NOTE_RECORD: text,
                    model::NOTE_PROMPT: prompt,
                }));
                self.update_model(|model| model.prompt_note(&prompt, text))
            }
            None => {
                self.record(serde_json::json!({ NOTE_RECORD: text }));
                Some(self.update_model(|model| model.note(text)))
            }
        }
    }

    /// A permission question about this call opened or closed: its step's
    /// dot is amber for as long as one is open, whatever the status says.
    fn mark_waiting(&self, id: &str, waiting: bool) {
        self.update_model(|model| model.mark_waiting(id, waiting));
    }

    /// Record how a permission was answered, on the step for the call it
    /// belongs to — kept until the step exists, since the request can
    /// arrive before the update that creates it.
    ///
    /// This used to be a transcript row each. With auto-approve on that is
    /// one grey line per tool call, interleaved with the cards and repeating
    /// what the card directly above already said — the outcome belongs to
    /// the call, so it belongs on the call's card.
    fn note_permission(&self, id: String, icon: &str, tooltip: String) {
        self.update_model(|model| model.mark_permission(&id, icon, &tooltip));
    }

    // --- context attachments ---------------------------------------------

    // --- slash commands ----------------------------------------------------

    fn sync_send(&self) {
        let ready = send_ready(&self.entry_text(), self.composer.attachment_count());
        self.composer.set_primary_ready(ready);
    }

    fn entry_text(&self) -> String {
        let buffer = self.entry.buffer();
        let (start, end) = buffer.bounds();
        buffer.text(&start, &end, true).to_string()
    }

    /// The hidden field's own Send: what the pane's key controller still
    /// calls. The universal composer comes in through `send_from`.
    fn send(self: &Rc<Self>) {
        let text = self.entry_text();
        let attachments = self.composer.take_attachments();
        if self.send_from(text, attachments).is_ok() {
            self.entry.buffer().set_text("");
        }
    }

    /// Send `text` with `attachments` to this chat's agent — the universal
    /// composer's way in (compose.rs). `Err` means nothing left the caller's
    /// hands: the box keeps its draft.
    ///
    /// A stopped environment: the send IS the start (see `revive_wanted`),
    /// and the message waits, on its card, for the container to come up.
    pub fn send_from(
        self: &Rc<Self>,
        text: String,
        attachments: Vec<crate::composer::Attachment>,
    ) -> Result<(), String> {
        if text.trim().is_empty() && attachments.is_empty() {
            return Err("nothing to send".into());
        }
        let attachments: Vec<(String, ContentBlock)> = attachments
            .into_iter()
            .map(|a| (a.label, a.block))
            .collect();
        if let Some((supervisor, starting)) = self.revive_wanted_now() {
            self.hold_send(&text, attachments, true, true);
            // The one send that may start a container: a person asking for
            // something that needs one IS the gesture (`revive_wanted`).
            if !starting {
                self.start_container(&supervisor);
            }
            return Ok(());
        }
        // Behind messages already held: it waits its turn after them, and
        // goes with them if the agent they waited for is here now.
        if !self.revive_queue.borrow().is_empty() {
            let facts = self.send_facts();
            let for_the_environment = facts.awaiting_container || facts.environment_in_transition;
            self.hold_send(&text, attachments, for_the_environment, true);
            self.flush_revive_queue();
            return Ok(());
        }
        // Nothing is taken until the agent is actually accepting: a failed
        // launch must not eat the prompt.
        self.activate();
        if self.client.borrow().is_none() {
            // An agent on its way — a reconnect armed, its container coming
            // up, the container being asked whether it can host one — takes
            // the message when it is up, and the card says it is waiting.
            if loading(&self.loading_facts()).is_some() {
                let facts = self.send_facts();
                let for_the_environment =
                    facts.awaiting_container || facts.environment_in_transition;
                self.hold_send(&text, attachments, for_the_environment, true);
                return Ok(());
            }
            // Nothing is: say why, rather than promising a reconnect that
            // nothing is going to make. This used to say "it reconnects on
            // its own — try again shortly" whatever the reason, and over an
            // agent whose launch had been refused it never did (David,
            // 2026-11-17: "That's false.").
            return Err(self.unsent_why());
        }

        // Sending returns you to the end of the conversation. Reading back
        // through history does turn tailing off — but your own new prompt
        // is not history, and leaving the view parked mid-transcript made
        // the answer to it arrive somewhere you weren't looking, under an
        // old exchange that read like a reply.
        self.stick_to_bottom.set(true);
        self.jump_banner.set_reveal_child(false);
        self.finalize_stream();

        let written = self.written_now();
        let id = new_prompt_id();
        // Sending mid-turn is fine: the session layer puts it into the turn
        // when the agent steers, and queues it otherwise, the card saying so
        // until its turn starts.
        let starts = self.starts_as(&written, &text);
        let queued = starts == model::Delivery::Queued;
        self.show_prompt(&id, &text, &attachments, starts);
        let mut blocks: Vec<ContentBlock> =
            attachments.iter().map(|(_, block)| block.clone()).collect();
        if !text.trim().is_empty() {
            blocks.push(ContentBlock::Text(TextContent::new(text.clone())));
        }
        let result = self.send_blocks(&id, blocks, written.clone());
        match result {
            Ok(()) => {
                self.mark_session_content();
                if queued {
                    self.offer_nudge();
                }
                self.pending_prompts.borrow_mut().push_back(PendingPrompt {
                    unfinished: Unfinished::Composer(text.trim().to_string()),
                    prompt: id,
                    text: text.trim().to_string(),
                    attachments,
                    queued: written,
                    joined: false,
                    taken: false,
                });
                self.stop_button.set_visible(true);
                self.set_busy(true);
                self.set_status("working…");
                Ok(())
            }
            Err(e) => {
                self.deliver(&id, model::Delivery::NotSent(e.to_string()));
                Err(e.to_string())
            }
        }
    }

    /// This session's slash commands, for the universal composer to complete.
    pub fn command_provider(&self) -> &crate::command_completion::CommandProvider {
        &self.command_provider
    }

    pub fn set_on_focus_composer(&self, hook: Rc<dyn Fn(Rc<ChatPane>)>) {
        *self.on_focus_composer.borrow_mut() = Some(hook);
    }

    /// Who is told when this chat's agent starts under its container's
    /// agent host.
    pub fn set_on_hosted(&self, hook: Rc<dyn Fn()>) {
        *self.on_hosted.borrow_mut() = Some(hook);
    }

    /// Spawn the selected agent's subprocess if there is no live session.
    fn ensure_client(self: &Rc<Self>, resume: Option<String>) {
        if self.client.borrow().is_some() {
            return;
        }
        self.superseded.set(false);
        self.after_pause.borrow_mut().take();
        self.handed_over.set(false);
        // A launch refused with a conversation to resume keeps it for the
        // next, whoever asks: `activate` has only `pending_restore`, which
        // the refused launch already took, so a send after a refusal
        // launched with none and, refused again, wrote that over the id —
        // and the launch that finally landed started a new conversation
        // (2026-12-06, a move whose hosting probe failed). A fresh session
        // on purpose is not lost to this: `reset_session` drops the
        // refusal first.
        let resume = resume.or_else(|| self.refused_launch.borrow().clone().flatten());
        // The gate holds every spawn, not only the ones `activate` makes.
        // A settled state's `retopologize`, a reconnect's timer, a sign-in
        // finishing, and a new session all came here directly, so a chat
        // with a conversation to resume spawned the moment its container
        // published `Running` — before anyone had asked whether it could
        // host the agent — outside it, and on a machine with no `npx` was
        // refused, leaving "agent not relocated" and "agent launch
        // refused" as the transcript's only rows while the container was
        // still being asked (David, 2026-11-15). Only a hold is acted on here:
        // starting a container, or parking for one, is `activate`'s to do.
        let (supervisor, facts) = self.gate_facts();
        let gate = container_gate(facts);
        let stopped = supervisor
            .as_ref()
            .is_some_and(|s| s.state() == taste_devcontainer::SupervisorState::Stopped);
        if parks_spawn(gate, stopped) {
            tracing::info!(
                "chat {}: its environment is stopped; its agent waits for a start (resume={})",
                self.environment,
                resume.as_deref().unwrap_or("none")
            );
            if resume.is_some() {
                *self.pending_restore.borrow_mut() = resume;
            }
            self.container_wait.set(ContainerWait::Parked);
            self.sync_revive_bar();
            self.sync_loading();
            return;
        }
        if gate == Gate::Hold {
            tracing::info!(
                "chat {}: its agent waits for its container (resume={})",
                self.environment,
                resume.as_deref().unwrap_or("none")
            );
            // The activation the environment's next settled state makes
            // takes this up (`on_environment_state`).
            if let Some(session) = &resume {
                self.make_history_ahead(session);
            }
            if resume.is_some() {
                *self.pending_restore.borrow_mut() = resume;
            }
            self.container_wait.set(ContainerWait::Waiting);
            self.ask_hosting();
            self.sync_loading();
            return;
        }
        if resume.is_none() {
            // Said the moment a fresh session is asked for, not when its
            // agent is up, which can be a container's bring-up later.
            self.empty_context();
        }
        tracing::info!(
            "chat {}: spawning its agent (resume={})",
            self.environment,
            resume.as_deref().unwrap_or("none")
        );
        // A resumed session replays its whole history as ordinary updates
        // (before Ready — see the handler). Every path that resumes into a
        // pane with a transcript already in it — a reconnect after the
        // agent died, a respawn for relocation or the orchestrator role,
        // sign-in finishing — appended the replay under what was there,
        // and the third reconnect showed "Hi, Claude." three times. The
        // replay is the record; what is on screen is a rendering of it —
        // and it stays on screen until the replay actually arrives
        // (`clear_on_replay`): a spawn that waits on a container, or fails
        // and is retried, must not leave the pane blank meanwhile.
        self.clear_on_replay.set(resume.is_some());
        // Whatever the agent replays next is already stashed; see
        // `replaying`.
        self.replaying.set(resume.is_some());
        self.replay_record.borrow_mut().clear();
        // Resumed without a replay only when this machine holds the whole
        // of that session to draw instead; otherwise the agent replays it.
        // ...and attached to, rather than started again, when its agent is
        // still running under its container's host: asked for what lies
        // above the last update this chat recorded.
        let restore = resume.clone().map(|session| taste_acp::Restore {
            history_here: self.stash_session.borrow().as_deref() == Some(session.as_str()),
            session,
            have: self.recorded_seq.borrow().clone(),
            attach_only: false,
        });
        let agents = builtin_agents();
        let index = (self.agent_picker.selected() as usize).min(agents.len() - 1);
        let spec = agents[index].clone();
        // Where this agent works, in one value: its environment's checkout,
        // that environment's MCP socket (which is how the IDE will know
        // which environment is calling), and that environment's mode.
        let aim = self.aim();
        // ...and the topology it runs in, which the aim deliberately does
        // not decide. Read fresh, every spawn: a container coming up is the
        // ordinary way a chat's agent moves in beside its files.
        let relocation = self.relocation(&spec);
        // Recorded once the agent starts, not before: a spawn refused for
        // want of an exec target — the stop that took the target away
        // prompts one — must not relabel the agent still dying with its
        // container, whose close arrives after it and reads this to know
        // it was the environment's doing (`closed_by_environment`).
        let relocating = relocation.is_some();
        // ...and whether this session serves terminals, which follows the
        // topology rather than being decided a second time. A respawn is
        // how the advertisement changes: ACP v1 sends capabilities once, at
        // `initialize`, and a chat that moves between topologies respawns.
        let terminals = self.terminal_host(relocation.as_ref());
        // ...and the picker row the spawn is about to add, remembered so
        // a listing read later can be compared with what this process
        // was given (`on_models_refreshed`).
        *self.spawned_top_tier.borrow_mut() = taste_acp::authproxy::top_tier_model_id();
        self.status_spinner.start();
        // The one status that earns screen space, the environment in it
        // because it changes where the work lands.
        self.status_label
            .set_label(&if aim.environment.is_primary() {
                "Connecting…".to_string()
            } else {
                format!("Connecting to {}…", aim.environment)
            });
        let _ = &spec.display_name;

        // AgentClient::spawn uses tokio::spawn internally; enter the runtime.
        let _guard = crate::runtime::runtime().enter();
        let resume_for_retry = resume.clone();
        let client = match AgentClient::spawn_aimed(
            spec,
            aim,
            relocation,
            terminals,
            restore,
            // Buffer-aware reads: the agent sees unsaved editor buffers.
            Some(self.workspace.ui.clone()),
        ) {
            Ok(client) => client,
            Err(e) => {
                // Said, so a log of a launch that waits on its container
                // does not read as the same agent spawned twice.
                tracing::info!("chat {}: its agent was not started: {e}", self.environment);
                self.status_spinner.stop();
                self.status_label.set_label("");
                // Keyed, so the launch that follows rewrites this row
                // rather than leaving the refusal as the transcript's last
                // word under an agent that is up.
                *self.refused_error.borrow_mut() = e.to_string();
                self.refused_outside.set(!relocating);
                *self.refused_launch.borrow_mut() = Some(resume_for_retry);
                self.say_held_launch();
                self.sync_loading();
                return;
            }
        };
        self.relocated.set(relocating);
        *self.agent_container.borrow_mut() = relocating.then(|| self.running_container()).flatten();
        self.refused_launch.borrow_mut().take();
        // Every relocation is run by the container's agent host, so a
        // relocated agent outlives this window: a keeper has it to keep.
        if relocating {
            let hook = self.on_hosted.borrow().clone();
            if let Some(hook) = hook {
                hook();
            }
        }
        let refusal_shown = self.keyed_notes.borrow().contains_key(LAUNCH_NOTE);
        if refusal_shown {
            self.note_keyed(
                LAUNCH_NOTE,
                if self.relocated.get() {
                    "agent started, in its environment's container"
                } else {
                    "agent started"
                },
            );
            self.keyed_notes.borrow_mut().remove(LAUNCH_NOTE);
        }
        let events = client.events.clone();
        *self.client.borrow_mut() = Some(client);
        let generation = self.client_generation.get() + 1;
        self.client_generation.set(generation);
        self.sync_loading();

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let mut pacer = crate::stall::Pacer::new();
            while let Ok(event) = events.recv().await {
                // A replay is thousands of updates queued at once: a frame
                // and the keyboard get their turn between them.
                pacer.breathe().await;
                // A history being drawn from the record yields to frames
                // as it goes; what the agent says meanwhile is after it.
                while weak
                    .upgrade()
                    .is_some_and(|pane| pane.drawing_history.get())
                {
                    glib::timeout_future(std::time::Duration::from_millis(16)).await;
                }
                let Some(pane) = weak.upgrade() else { break };
                // A replaced process is dead by construction — dropping its
                // client killed it — and nothing it still has to say is
                // about the chat as it now is. Its `Closed` above all: see
                // `client_generation`.
                if pane.client_generation.get() != generation {
                    tracing::debug!(
                        "chat {}: dropping an event from a replaced agent process",
                        pane.environment
                    );
                    break;
                }
                // One event that fails to draw costs that event, not the
                // conversation: GLib keeps a panic in this future for a
                // join handle nobody holds, so the loop ended silently and
                // every later update — the turn's answer, its end — went
                // nowhere while the pane said "streaming" (2026-10-11).
                let _doing = crate::stall::doing(|| {
                    format!(
                        "chat {}'s event {}",
                        pane.environment,
                        session_event_label(&event)
                    )
                });
                let drawn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    pane.handle_event(without_nul(event))
                }));
                if drawn.is_err() {
                    pane.meta_row(
                        "the IDE failed to show one of the agent's updates; the log has \
                         the error, and later updates still arrive",
                    );
                }
            }
        });
    }

    fn handle_event(self: &Rc<Self>, event: SessionEvent) {
        match event {
            SessionEvent::AuthRequired { methods } => self.show_auth(methods),
            // An agent that kept running while no IDE was attached: the
            // chat says it is reattaching, not starting, until it has
            // caught up on what the agent did meanwhile.
            SessionEvent::Reattaching { through } => {
                tracing::info!(
                    "chat {}: reattaching to its agent, catching up to {through}",
                    self.environment
                );
                self.reattaching.set(Some(through));
                self.reattach_heard.set(None);
                self.reattach_began.set(None);
                self.sync_loading();
            }
            SessionEvent::Ready {
                session_id,
                restored,
                replayed,
                restore_failed,
                modes,
                config_options,
            } => {
                // A restored session replays history as ordinary updates
                // BEFORE this event. Every streamed block gets its markdown
                // pass from whatever follows it (tool call, plan, turn
                // end) — except the last one, whose "whatever follows" is
                // Ready itself. Without this, the final message of every
                // restored conversation sat there as raw markdown.
                self.finalize_stream();
                // The replay, if there was one, ends here — so updates from
                // now on are new and belong in the stash. And a call it left
                // open is history: the process that was running it is gone —
                // unless this is an attach, whose agent is the one that was
                // running it, and the catch-up says how it went.
                self.replaying.set(false);
                if self.reattaching.get().is_none() {
                    self.settle_running_steps();
                }
                // A silent blank where a conversation was expected reads
                // as data loss; the placeholder alert says why it's fresh.
                self.restore_notice.set_visible(restore_failed);
                self.auth_box.set_visible(false);
                let agent_id = self
                    .client
                    .borrow()
                    .as_ref()
                    .map(|c| c.spec.id.clone())
                    .unwrap_or_default();
                self.status_spinner.stop();
                self.set_status("");
                // A live session clears the reconnect budget: the next
                // death starts counting from zero, however many it took.
                self.reconnect_attempts.set(0);
                // A fresh session's history begins here, in the record:
                // what the stash holds after this mark is all of it. A
                // loaded one's replay is all of it, and becomes the record;
                // a resumed one's history is the record, drawn from it.
                let replay = std::mem::take(&mut *self.replay_record.borrow_mut());
                let replay_values: Vec<serde_json::Value> =
                    replay.iter().map(|entry| entry.update.clone()).collect();
                if !restored {
                    // ...including the fresh session a failed restore falls
                    // back to, which held the old fill until now.
                    self.empty_context();
                    self.mark_session(&session_id);
                } else {
                    // Events wait from here until the history is drawn
                    // (the event loop holds while it is): what the agent
                    // says next is after it, and its rows must not be
                    // cleared away by it.
                    self.drawing_history.set(true);
                    // The old rendering stays until the record replaces
                    // it, rather than a blank while the record is read.
                    self.clear_on_replay.set(false);
                    if replayed {
                        self.replace_record(&session_id, replay);
                        self.restore_history(replay_values);
                    } else {
                        self.draw_kept_history(&session_id);
                    }
                }
                *self.session_info.borrow_mut() = Some((agent_id, session_id));
                // A restored session has history on disk by definition; a
                // fresh one earns persistence with its first prompt.
                self.session_has_content.set(restored);
                // A resume that replayed nothing — the history was empty,
                // or the restore failed and this is a fresh session — still
                // ends the old rendering here, so what is on screen is never
                // a conversation the agent does not have.
                if self.clear_on_replay.replace(false) {
                    self.clear_transcript();
                }
                // ...and when the agent has none, this machine might — once
                // the agent is where its memory would be. A chat's first
                // agent is often spawned before its container is up, cannot
                // reach the session it has in there, and is replaced by one
                // inside that loads it; showing the stash for the first
                // put "no memory of it" over conversations the agent went
                // on to load, on most launches (David, 2026-09-23: "This
                // shouldn't be occurring so frequently").
                if !restored && !self.container_on_its_way() {
                    self.replay_stash();
                }
                // Cards for messages still waiting or on their way, put
                // back under the history a replay just redrew: a held
                // message is in no history yet, so the replay's clear
                // took its card, and the agent went on to answer a message
                // the transcript no longer showed (David, 2026-09-23: "it
                // seems to disappear from the chat after the container
                // finishes coming up, even though the agent replies").
                self.reattach_pending_cards();
                self.settle_replayed_replies(restored);
                self.persist_session_id();
                // Close the shade only if the IDE opened it (for sign-in)
                // and sign-in is done; a shade the user opened stays open
                // across every reconnect.
                if !self.needs_auth.get() && self.options_for_auth.replace(false) {
                    self.show_options(false);
                }
                *self.last_modes.borrow_mut() = modes.clone();
                self.build_controls(modes, config_options);
                // The agent is up — which is not the same as the chat being
                // up, when the environment under it is not.
                self.set_status(&ready_status(
                    &self.environment.to_string(),
                    self.environment_reading(),
                    restored,
                ));
                // The chat's permission mode is the CHAT's, not the
                // process's: apply it to every session this tab connects,
                // restored ones included. Leaving restored sessions in
                // whatever the adapter defaulted them to is what made the
                // setting look like it evaporated between launches.
                self.apply_preferred_mode();
                self.touch();
                if restored {
                    self.after_history.set(true);
                } else {
                    self.after_ready();
                }
            }
            SessionEvent::Update(update, numbered) => {
                // A replay is the history, made into rows whole once it is
                // all here (`Ready`).
                if self.replaying.get() {
                    if let Ok(value) = serde_json::to_value(&update) {
                        if let Some(numbered) = &numbered {
                            *self.recorded_seq.borrow_mut() = Some(numbered.clone());
                        }
                        self.replay_record
                            .borrow_mut()
                            .push(taste_core::chatarchive::Entry {
                                update: value,
                                seq: numbered,
                            });
                    }
                    return;
                }
                self.record_taken();
                let seq = numbered.as_ref().map(|numbered| numbered.seq);
                self.stash_update(&update, numbered);
                self.render_update(update);
                if let Some(through) = self.reattaching.get() {
                    self.reattach_heard.set(Some(std::time::Instant::now()));
                    if seq.is_some_and(|seq| seq >= through) {
                        self.caught_up();
                    }
                }
            }
            // Attached to an agent in the middle of a turn the IDE that
            // started it did not see end (`taste_acp::hosted`): the chat is
            // busy with it as with its own, and its end comes as any does.
            SessionEvent::TurnRunning { since } => {
                tracing::info!(
                    "chat {}: following a turn this window did not start (its prompt reached \
                     the host at {since} ms)",
                    self.environment
                );
                self.stop_button.set_visible(true);
                self.set_busy(true);
                self.away_turn.set(Some(since));
                *self.activity.borrow_mut() = self.idle_activity();
                self.draw_activity_line();
                self.set_status("working…");
            }
            SessionEvent::Permission { request, reply } => self.on_permission(request, reply),
            SessionEvent::Elicitation { request, reply } => self.on_questions(request, reply),
            SessionEvent::Withdrawn => self.on_withdrawn(),
            SessionEvent::QueuedDropped { count } => self.withdraw_queued(count),
            SessionEvent::QueuedWithdrawn { ids } => self.withdraw_prompts(&ids),
            SessionEvent::Steered { id } => self.steered_into_turn(id.as_deref()),
            SessionEvent::SteerDeclined { id } => self.steer_declined(id.as_deref()),
            // Handed to the agent's host as the window closes, which sends
            // them after the turn: nothing of this window's is left to do.
            SessionEvent::QueuedHandedOver { ids } => tracing::info!(
                "chat {}: {} waiting message(s) handed to the agent host",
                self.environment,
                ids.len()
            ),
            // The turn's own work in the IDE ends with it, at once, rather
            // than when its agent gets round to abandoning each call: a
            // tool call in flight answers that it was stopped, and the
            // command it started stops where it runs (`taste_core::calls`).
            SessionEvent::TurnCancelled => {
                let ended = self.workspace.calls.stop(&self.environment);
                if ended > 0 {
                    tracing::info!(
                        "chat {}: Stop ended {ended} IDE tool call(s) in flight",
                        self.environment
                    );
                }
            }
            SessionEvent::QueuedJoined { count } => {
                // The prompt that just went out carries the next `count`
                // messages too: each is taken where the first was, in order.
                for index in 1..=count {
                    if let Some(prompt) = self.pending_prompts.borrow_mut().get_mut(index) {
                        prompt.joined = true;
                    }
                    self.accept_queued(index);
                }
            }
            // The agent lost the session and it was asked back
            // (`taste_acp::session`'s `session_lost`). A turn it went under
            // ends as one its container's stop ends: delivered, never
            // handed back or marked refused. A prompt it lost before gets
            // sent again by the session, which then goes as any turn does.
            SessionEvent::SessionLost {
                why,
                cut_turn,
                resumed,
            } => {
                tracing::warn!(
                    "chat {}: the agent lost its session ({why}); asked back: {resumed:?}",
                    self.environment
                );
                if cut_turn {
                    self.end_nudge();
                    self.finalize_stream();
                    self.stop_button.set_visible(false);
                    self.set_busy(false);
                    if let Some((_, on_done)) = self.capture.borrow_mut().take() {
                        on_done(String::new());
                    }
                    self.turn_delivered();
                    self.settle_running_steps();
                    self.set_status("");
                }
                self.note(&lost_note(cut_turn, &resumed));
            }
            SessionEvent::PromptFailed { message } => {
                if taste_core::imageless::refuses_images(&message) {
                    self.images_refused_later(message.clone(), self.turn_prompt());
                }
                self.end_nudge();
                self.finalize_stream();
                self.stop_button.set_visible(false);
                self.set_busy(false);
                if let Some((_, on_done)) = self.capture.borrow_mut().take() {
                    on_done(String::new());
                }
                // The transport closed because the agent's container went
                // down — the rebuild it asked for, usually, mid-turn. The
                // prompt was delivered and worked on, so it stays in the
                // transcript and is not handed back or sent again; the
                // close that follows says what happened (David, 2026-10-08:
                // a "prompt failed: Incoming transport closed" row under
                // the agent's own "Rebuild the container").
                if self.closed_by_environment() {
                    self.turn_delivered();
                    self.settle_running_steps();
                    return;
                }
                // A rejected prompt stays where it was sent, marked refused
                // with what the agent said (David, 2026-10-20: "For a
                // prompt the agent refuses, keep it and mark it refused"),
                // and a typed one's text goes back to the box to be sent
                // again. Every message that went out in it, when several
                // did: the last first, so each lands ahead of what followed
                // it.
                for prompt in self.pop_turn().into_iter().rev() {
                    self.deliver(&prompt.prompt, model::Delivery::Refused(message.clone()));
                    // Only a typed one goes back to the box. A refusal is
                    // not a dropped connection: the agent is up and has
                    // said no, so putting an orchestrator's prompt back on
                    // the hold queue would hand it straight back to the
                    // agent that just refused it. The meta row below is
                    // the record, and `chat_transcript_tail` reads it.
                    if let Unfinished::Composer(text) = prompt.unfinished {
                        let current = self.entry_text();
                        let combined = if current.trim().is_empty() {
                            text
                        } else {
                            format!("{text}\n\n{current}")
                        };
                        self.entry.buffer().set_text(&combined);
                    }
                }
                self.set_status("prompt rejected");
                // The mirror an orchestrator reads says so in words.
                self.record_line("note", &format!("prompt failed: {message}"));
            }
            SessionEvent::TurnEnded { reason, usage } => {
                use agent_client_protocol::v1::schema::StopReason;
                let said = std::mem::take(&mut *self.turn_text.borrow_mut());
                // What a fast-forward dropped was reported before its turn
                // ended, if there was anything to drop.
                self.expedited.borrow_mut().take();
                if taste_core::imageless::refuses_images(&said) {
                    self.images_refused_later(said, self.turn_prompt());
                }
                self.turns.set(self.turns.get() + 1);
                self.touch();
                self.finalize_stream();
                self.settle_running_steps();
                // A turn asked for is a turn given: whatever ask is still
                // out was for this one.
                self.end_nudge();
                // A turn that said nothing still took its prompt.
                self.record_taken();
                // The turn is the commit boundary for both durable
                // things this chat produces: its transcript, and the work
                // the agent just did to the checkout.
                self.flush_stash();
                self.snapshot_checkout();
                self.pop_turn();
                // The next queued prompt (if any) starts now.
                self.accept_queued(0);
                // What is still queued decides everything below: either the
                // next prompt starts now, or the turn is genuinely over and
                // its indicators come down with it. The working row used to
                // be left behind here — the status said ready while it went
                // on claiming otherwise next to the composer.
                let more_queued = !self.pending_prompts.borrow().is_empty();
                // The turn's suggested replies, now that its question is
                // asked — unless the user has already answered it with a
                // message queued behind the turn.
                if more_queued {
                    self.clear_replies();
                } else if self.replies_bar.reveals_child() {
                    // Up already, perhaps half answered: left as it is,
                    // but for what the agent wrote since.
                    self.update_model(|model| model.unclip_turn());
                } else if !self.pending_replies.borrow().is_empty() {
                    self.show_replies();
                }
                if !more_queued {
                    self.stop_button.set_visible(false);
                    self.set_busy(false);
                    // The environment came up (or went down) while this
                    // turn was running, and moving the process had to wait
                    // for it. Now it can.
                    if self.relocation_pending.replace(false) {
                        self.retopologize();
                    }
                    // ...and so did the account's model list, for the
                    // same reason.
                    if self.models_pending.replace(false) {
                        self.on_models_refreshed();
                    }
                }
                // The turn is over: a permission prompt from it is moot.
                // Dropping the reply answers it as Cancelled on the wire;
                // the log keeps why, and the bar comes down with the turn
                // it belonged to.
                self.clear_notification("permission");
                let abandoned = self.pending_permission.borrow_mut().take();
                if let Some((request, _)) = abandoned {
                    self.permission_bar.set_reveal_child(false);
                    self.note_activity();
                    self.workspace.ide.record_permission(
                        &single_line(&permission_title(&request), 120),
                        "cancelled",
                        "its turn ended before the user answered; nobody refused it",
                    );
                }
                self.drop_questions();
                let waiting: Vec<_> = self.permission_queue.borrow_mut().drain(..).collect();
                for (request, _) in waiting {
                    self.workspace.ide.record_permission(
                        &single_line(&permission_title(&request), 120),
                        "cancelled",
                        "its turn ended while it waited behind another question; nobody \
                         refused it",
                    );
                }
                if !more_queued {
                    self.notify(crate::notify::Moment::TurnEnded {
                        chat: self.notify_chat(),
                    });
                }
                // A completed turn proves auth: retire the invitation.
                self.needs_auth.set(false);
                if self.auth_box.is_visible() {
                    self.auth_box.set_visible(false);
                    self.show_options(false);
                }
                // Ordinary turn ends are silent; only surprising stops earn
                // a transcript note.
                match reason {
                    StopReason::EndTurn => {}
                    StopReason::Cancelled => self.meta_row(model::STOPPED_NOTE),
                    other => self.meta_row(&format!("turn ended early: {other:?}")),
                }
                self.set_status(if more_queued { "working…" } else { "ready" });
                if let Some(usage) = usage {
                    *self.session_usage.borrow_mut() = Some(usage.clone());
                    // Only a stand-in until an UsageUpdate lands: session
                    // totals count every turn, the context holds one
                    // conversation's worth.
                    if self.context_used.get() == 0 {
                        self.context_used.set(usage.total_tokens);
                    }
                    self.refresh_usage();
                    // The gauge, its tooltip and the Utilization shade read
                    // ONE number for the window's fill: `context_used`. The
                    // gauge used to be handed the session total here — 522k
                    // "of 200k, nearly full" in the tooltip while the shade
                    // said 36k and "plenty of room" (David, 2026-09-06:
                    // "These utilization indicators, tooltips, and text
                    // aren't consistent").
                    self.set_context_gauge(self.context_used.get(), Some(&usage));
                }
                if let Some((captured, on_done)) = self.capture.borrow_mut().take() {
                    on_done(captured);
                }
            }
            SessionEvent::ModeChangeFailed { mode, message } => {
                self.set_status("mode unchanged");
                // Restore the checkmark to the mode that actually runs.
                if let Some(previous) = self.mode_revert.borrow_mut().take() {
                    if let Some(state) = self.last_modes.borrow_mut().as_mut() {
                        state.current_mode_id = previous;
                    }
                }
                self.sync_mode_widgets();
                let is_auto = self
                    .mode_sync
                    .borrow()
                    .as_ref()
                    .is_some_and(|c| Some(&mode) == c.auto_id.as_ref());
                // Only the adapter's own "not available in this session"
                // means a stale session blocks the mode. Anything else (a
                // dead connection, a signed-out agent) is reported as-is —
                // no misdiagnosis, no destroy-session loop.
                if is_auto && message.contains("not available in this session") {
                    // The toast's action comes back to whichever chat is
                    // SELECTED, so only the selected chat may raise it —
                    // a background tab would otherwise get a foreground
                    // conversation destroyed on its behalf.
                    if self.selected.get() {
                        self.workspace
                            .events
                            .publish(taste_core::Event::ToastAction {
                                message: "This restored session can't switch to Auto".into(),
                                label: "Destroy Old Session".into(),
                                action: "chat-destroy-session".into(),
                                timeout_seconds: taste_core::event::ACTION_TOAST_SECS,
                            });
                    } else {
                        self.meta_row(
                            "this restored session can't switch to Auto — start a new \
                             session from this chat's settings",
                        );
                    }
                } else {
                    self.meta_row(&format!("mode change failed: {message}"));
                }
            }
            SessionEvent::CommandFailed { message } => {
                self.set_status("setting unchanged");
                // A chosen model asked in its own words, refused: now it is
                // refused, with the agent's own reason beside the list.
                let asked = self.model_asked.borrow_mut().take();
                if let Some((_, true)) = asked {
                    // Asked again quietly, and refused again: still refused,
                    // and already said.
                    return;
                }
                if let Some((wanted, _)) = asked {
                    let running = self
                        .model_outcome
                        .borrow()
                        .as_ref()
                        .map(|outcome| outcome.running().to_string())
                        .unwrap_or_default();
                    self.note(&format!(
                        "{} ({message})",
                        model_refusal(&self.agent_name(), &wanted, &self.advertised_models())
                    ));
                    self.model_value.borrow_mut().take();
                    *self.model_refused.borrow_mut() = Some(wanted.clone());
                    *self.model_outcome.borrow_mut() =
                        Some(ModelOutcome::Refused { wanted, running });
                    self.notify_persist();
                    return;
                }
                self.meta_row(&format!("setting failed: {message}"));
            }
            SessionEvent::ConfigSet(options) => {
                // A chosen model asked in its own words, taken: the value
                // the agent chose for it is this chat's choice from now on,
                // spelt as this agent lists it, so the next session finds
                // it on its list as written.
                let asked = self.model_asked.borrow_mut().take();
                if let Some((wanted, _)) = asked {
                    if let Some(value) = reported_model(&options) {
                        if value != wanted {
                            self.meta_row(&format!(
                                "model {wanted:?} is listed as {value:?} by this version of \
                                 {}, and this chat runs it",
                                self.agent_name()
                            ));
                        }
                        self.adopt_model(value);
                        let modes = self.last_modes.borrow().clone();
                        self.build_controls(modes, options);
                        return;
                    }
                }
                self.render_update(SessionUpdate::ConfigOptionUpdate(
                    agent_client_protocol::v1::schema::ConfigOptionUpdate::new(options),
                ));
            }
            SessionEvent::Closed(error) => {
                let superseded = error.as_deref() == Some(taste_acp::SUPERSEDED);
                self.end_nudge();
                tracing::info!(
                    "chat {}: connection closed ({})",
                    self.environment,
                    error.as_deref().unwrap_or("clean")
                );
                self.status_spinner.stop();
                self.finalize_stream();
                self.settle_running_steps();
                self.stop_button.set_visible(false);
                self.set_busy(false);
                if let Some((_, on_done)) = self.capture.borrow_mut().take() {
                    on_done(String::new());
                }
                if self.auth_box.is_visible() {
                    self.set_status("signed out — use the sign-in buttons, then send again");
                } else {
                    self.set_status("disconnected");
                }
                self.clear_notification("permission");
                // A relocated agent dies with its container, so a close
                // while the environment is rebuilding is that rebuild's
                // ordinary consequence, not a failure: the exec's own error
                // ("no such container") says nothing a reader needs, and
                // nobody is notified of a death they or their agent asked
                // for. `schedule_reconnect` below waits for the same state.
                // Error details are transcript-worthy otherwise; clean
                // closes are not.
                if let Some(moving) = self.moving_words() {
                    self.note(&format!(
                        "the agent stopped with its container, which is {moving} — it comes back \
                         when the move finishes"
                    ));
                } else if self.environment_in_transition() {
                    self.note("the agent stopped with its container — it comes back when the rebuild finishes");
                } else if self.container_replaced() {
                    // The rebuild's ordinary consequence, as above, met
                    // after its swap: nothing failed, and the reconnect
                    // below brings the agent back in the new container
                    // (David, 2026-12-17: "expected errors should either be
                    // avoided or handled thoughtfully").
                    tracing::info!(
                        "chat {}: its agent went with the container a rebuild replaced: {}",
                        self.environment,
                        error.as_deref().unwrap_or("clean")
                    );
                    self.note("the agent stopped with its container, which the rebuild replaced");
                } else if self.closed_by_environment() {
                    // Stopped rather than rebuilt: the supervisor gives up
                    // the exec target before its teardown for exactly this
                    // reading. Another environment's says so; the line above
                    // the composer says what a send does, and nothing
                    // reconnects it (below).
                    if self.environment.is_primary() {
                        self.note("the agent stopped with its container");
                    } else {
                        self.note(CONTAINER_STOPPED_NOTE);
                    }
                } else if superseded {
                    // Another client attached to the agent and has it: the
                    // keeper, as this window closes. Nothing failed, and
                    // nothing here takes the agent back unasked — the two
                    // would take it from each other in turn.
                    self.note("another client has this agent now");
                } else if let Some(why) = self.environments.paused_vm_of(&self.environment) {
                    // Nothing failed that the user must act on, and nothing
                    // is lost: the agent comes back when its VM goes on.
                    tracing::info!(
                        "chat {}: closed while its VM is paused: {}",
                        self.environment,
                        error.as_deref().unwrap_or("clean")
                    );
                    self.note(&format!(
                        "the agent's connection closed while its VM is paused ({why}); it comes \
                         back when the VM goes on"
                    ));
                } else if let Some(e) = error {
                    self.notify(crate::notify::Moment::AgentDisconnected {
                        chat: self.notify_chat(),
                        reason: e.to_string(),
                    });
                    self.meta_row(&format!("connection closed: {e}"));
                }
                // Unfinished prompts go back where they came from, not to
                // the log: a typed one to the composer, and one the IDE
                // accepted on an orchestrator's behalf to the hold queue,
                // because it has no box to go back to and dropping it took
                // a whole started issue's brief with it (i-0011).
                // The one in flight when the environment took the agent down
                // was delivered — the agent was working on it, often the
                // very turn that asked for the rebuild — so it is not sent
                // again: put back on the hold queue, a rebuild report the
                // agent had already read came back to it after the next
                // rebuild as a repeat (David, 2026-10-08). Those queued
                // behind it never reached the agent and go back as before.
                // ...and so was the one in flight when another client took
                // the agent over: it works on under that client.
                if self.closed_by_environment() || superseded {
                    self.turn_delivered();
                }
                let pending: Vec<PendingPrompt> =
                    self.pending_prompts.borrow_mut().drain(..).collect();
                // Those waiting behind it were handed to the agent's host,
                // which sends them after the turn: requeued here, they went
                // to the agent twice once this chat attached again.
                let pending = if superseded && self.handed_over.get() {
                    for prompt in pending {
                        self.deliver(&prompt.prompt, model::Delivery::Sent);
                    }
                    Vec::new()
                } else {
                    pending
                };
                // Every unfinished message stays on its card, waiting again
                // for the agent, in the order it was written — the user's
                // own as much as one the IDE sent for an orchestrator: still
                // queued, its fast-forward and trash still on it. Typed ones
                // once went back to the composer, their cards marked "not
                // delivered" (David, 2026-10-26: "Stuff like this should
                // stay queued (and removable)").
                let mut requeued: Vec<(
                    String,
                    Vec<(String, ContentBlock)>,
                    Option<taste_core::queued::Queued>,
                    model::PromptId,
                    bool,
                )> = Vec::new();
                for prompt in pending {
                    let written = prompt.queued;
                    match prompt.unfinished {
                        Unfinished::Composer(text) => {
                            requeued.push((text, prompt.attachments, written, prompt.prompt, true))
                        }
                        Unfinished::Requeue(text) => {
                            requeued.push((text, prompt.attachments, written, prompt.prompt, false))
                        }
                        Unfinished::Nothing => self.deliver(&prompt.prompt, model::Delivery::Lost),
                    }
                }
                // Not for the environment: these wait on the process, which
                // the reconnect below is bringing back. Ahead of anything
                // held since, which was written after them.
                for (text, attachments, written, prompt, typed) in requeued.into_iter().rev() {
                    self.hold_send_at(
                        &text,
                        attachments,
                        false,
                        typed,
                        written,
                        true,
                        Some(prompt),
                    );
                }
                // Captured before reset_session, which clears it.
                let resume = self
                    .session_info
                    .borrow()
                    .as_ref()
                    .map(|(_, session)| session.clone());
                // Stopped on purpose: the conversation waits, armed, for
                // whatever starts the environment again — a send, Start —
                // and no agent is spawned before then (`parked_by_stop`).
                let parked = parked_by_stop(
                    self.environment.is_primary(),
                    self.closed_by_environment(),
                    self.environment_in_transition(),
                    self.moving_words().is_some(),
                );
                // Disconnect is not a different agent: keep the controls
                // on screen, just disabled.
                self.reset_session(false);
                if parked {
                    tracing::info!(
                        "chat {}: its container stopped; its agent waits for a start",
                        self.environment
                    );
                    if resume.is_some() {
                        *self.pending_restore.borrow_mut() = resume;
                    }
                    self.container_wait.set(ContainerWait::Parked);
                    self.set_status("");
                    self.sync_revive_bar();
                } else if superseded {
                    // Attached again when the chat is next brought up.
                    self.superseded.set(true);
                    *self.pending_restore.borrow_mut() = resume;
                    self.set_status("");
                } else {
                    self.schedule_reconnect(resume);
                }
                self.sync_loading();
            }
        }
    }

    /// Bring a dead agent back, restoring the conversation behind it.
    ///
    /// The process is mortal and the conversation is not: the session id
    /// outlives the agent (persisted in `taste_core::state`), the history
    /// lives with the agent, and `session/load` reassembles them. Without
    /// this the pane just goes quiet — survivable when an agent crashes
    /// once, but not when a devcontainer rebuild is the ordinary way to
    /// end one.
    ///
    /// Deliberately does nothing when:
    /// - there is no session id **and nothing is owed** — the user ended
    ///   the session, or switched agents, and both clear it. Silence is the
    ///   correct answer to a disconnect the user asked for, and only to
    ///   that one: see [`ChatPane::something_is_owed`].
    /// - sign-in is required — reconnecting cannot fix that, and retrying
    ///   would bury the sign-in buttons under a spinner.
    /// - the budget is spent — an agent that will not start must say so
    ///   once, not forever.
    fn schedule_reconnect(self: &Rc<Self>, resume: Option<String>) {
        const MAX_ATTEMPTS: u32 = 3;
        let owed = self.something_is_owed();
        if !reconnect_wanted(resume.is_some(), owed) {
            return;
        }
        if self.needs_auth.get() {
            return;
        }
        // A rebuild is the ordinary reason an agent dies, and a relocated
        // agent dies with its container by construction. Coming back before
        // that container does would spawn outside-confined and then again
        // when it arrives; `on_environment_state` brings the chat back
        // exactly once, when the environment settles. Waiting is not a
        // timer — it is the environment telling us where the agent goes.
        if self.environment_in_transition() {
            self.set_status(&match self.moving_words() {
                Some(moving) => format!("waiting for its environment, {moving}…"),
                None => "waiting for its environment…".to_string(),
            });
            return;
        }
        if self.environments.paused_vm_of(&self.environment).is_some() {
            *self.after_pause.borrow_mut() = Some(resume);
            self.set_status("waiting for its VM, which is paused…");
            return;
        }
        let attempt = self.reconnect_attempts.get() + 1;
        if attempt > MAX_ATTEMPTS {
            self.set_status("disconnected — send a message to try again");
            if owed {
                // Nobody is going to type that message: what is waiting
                // here was handed over by an orchestrator, which reads this
                // chat rather than watches it. Say it where
                // `chat_transcript_tail` will find it.
                self.note(
                    "this chat's agent would not start, so what was sent to it is still \
                     waiting here — send again to retry",
                );
            }
            return;
        }
        self.reconnect_attempts.set(attempt);
        // Backing off matters more than being quick: the common cause is a
        // devcontainer rebuild, and the agent has nowhere to land until it
        // finishes.
        let delay = std::time::Duration::from_secs(match attempt {
            1 => 2,
            2 => 5,
            _ => 15,
        });
        self.reconnect_due.set(true);
        self.set_status(&format!("reconnecting… ({attempt}/{MAX_ATTEMPTS})"));
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(delay, move || {
            let Some(pane) = weak.upgrade() else { return };
            pane.reconnect_due.set(false);
            // Something started a session while we waited (the user sent a
            // prompt, or switched agents): leave it alone.
            if pane.client.borrow().is_some() {
                pane.sync_loading();
                return;
            }
            // `None` is a fresh session, which is what a chat that died
            // before its first `Ready` has to come back as: there is no
            // conversation to load, and what is waiting for it does not
            // care which session id answers.
            pane.ensure_client(resume);
        });
    }

    /// Has this chat promised something it has not delivered — a prompt on
    /// the hold queue, or a first `Ready` somebody is waiting on?
    ///
    /// The question a disconnect asks. An agent dying with nothing owed is
    /// a conversation ending; one dying with something owed is a promise
    /// the IDE made, and the difference decides whether silence is honest.
    fn something_is_owed(&self) -> bool {
        !self.revive_queue.borrow().is_empty() || self.on_ready_once.borrow().is_some()
    }

    /// Sign-in required: one button per method the agent offers.
    fn show_auth(self: &Rc<Self>, methods: Vec<AuthMethod>) {
        self.notify(crate::notify::Moment::SignInRequired {
            chat: self.notify_chat(),
        });
        self.status_spinner.stop();
        self.needs_auth.set(true);
        self.set_status("sign-in required");
        clear_children(&self.auth_box);
        let label = gtk::Label::builder()
            .label("This agent requires sign-in:")
            .xalign(0.0)
            .css_classes(["dim-label", "caption"])
            .build();
        self.auth_box.append(&label);
        let agents = builtin_agents();
        let index = (self.agent_picker.selected() as usize).min(agents.len() - 1);
        let spec = agents[index].clone();
        for method in methods {
            let name = if method.name().is_empty() {
                format!("{:?}", method.id())
            } else {
                method.name().to_string()
            };
            let button = gtk::Button::with_label(&name);
            if let Some(description) = method.description() {
                button.set_tooltip_text(Some(description));
            }
            let weak = Rc::downgrade(self);
            match method {
                // Terminal methods: the client runs the agent's login TUI
                // in a console tab (same execution context and HOME as the
                // agent, so the credentials land where it reads them).
                AuthMethod::Terminal(terminal) => {
                    let spec = spec.clone();
                    button.connect_clicked(move |_| {
                        let Some(pane) = weak.upgrade() else { return };
                        let extra_env: Vec<(String, String)> = terminal
                            .env
                            .iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect();
                        // A refusal is said in the transcript, beside
                        // this button.
                        let _ = pane.open_sign_in_terminal(
                            &spec,
                            &terminal.args,
                            &extra_env,
                            "finish signing in below, then send your prompt again",
                        );
                    });
                }
                // No terminal method, but the registry knows the agent's
                // own interactive sign-in (Copilot, Gemini): that CLI runs
                // in the same console tab, the auth terminal. ACP's
                // `authenticate` for these was a request the agent failed
                // and nothing the user could act on (David, 2026-09-06:
                // "The GitHub Copilot sign-in doesn't work. It ought to
                // leverage a new terminal").
                _ if spec.login.is_some() => {
                    let spec = spec.clone();
                    button.set_tooltip_text(Some(&format!(
                        "Opens {}'s own sign-in in a console tab",
                        spec.display_name
                    )));
                    button.connect_clicked(move |_| {
                        let Some(pane) = weak.upgrade() else { return };
                        let Some(hint) = spec.login.as_ref() else {
                            return;
                        };
                        let mut login = spec.clone();
                        login.args = hint.args.clone();
                        let _ =
                            pane.open_sign_in_terminal(&login, &[], &hint.env, &hint.instructions);
                    });
                }
                other => {
                    let method_id = other.id().clone();
                    button.connect_clicked(move |_| {
                        let Some(pane) = weak.upgrade() else { return };
                        let result = match pane.client.borrow().as_ref() {
                            Some(client) => client.authenticate(method_id.clone()),
                            None => Ok(()),
                        };
                        match result {
                            Ok(()) => pane.set_status("authenticating…"),
                            Err(e) => pane.meta_row(&format!("error: {e}")),
                        }
                        pane.auth_box.set_visible(false);
                    });
                }
            }
            self.auth_box.append(&button);
        }
        self.auth_box.set_visible(true);
        // The sign-in invitation must be seen, not discovered: open the
        // options shade for it — and remember that it was the IDE's doing.
        self.options_for_auth.set(true);
        self.show_options(true);
    }

    /// The auth terminal: the agent's sign-in, run in a console tab under
    /// the title the window watches (`CommandTabExited { "Sign In" }` →
    /// `on_sign_in_finished`), so a login that exits clean reconnects the
    /// chat. The login must run in the SAME confinement as the agent (same
    /// home, same container) or the credentials land where the agent never
    /// looks: in the environment's container when the agent would relocate
    /// there, which puts them on the home volume in the environment's VM.
    /// It once ran in a container on this host's podman, whose volume of
    /// the same name the relocated agent never reads. `status` is what the
    /// chat says while the tab is up.
    fn open_sign_in_terminal(
        self: &Rc<Self>,
        spec: &taste_acp::AgentSpec,
        extra_args: &[String],
        extra_env: &[(String, String)],
        status: &str,
    ) -> Result<(), String> {
        let aim = self.aim();
        let relocation = self.relocation(spec);
        match taste_acp::login_command(
            spec,
            &aim.cwd,
            &aim.workspace_root,
            &aim.home_volume,
            relocation.as_ref(),
            extra_args,
            extra_env,
        ) {
            Ok(login) => {
                self.workspace
                    .events
                    .publish(taste_core::Event::RunInTerminal {
                        title: "Sign In".into(),
                        program: login.program,
                        args: login.args,
                        env: login.env,
                        wrapped: true,
                    });
                self.set_status(status);
                Ok(())
            }
            Err(e) => {
                self.meta_row(&format!("sign-in launch refused: {e}"));
                Err(e.to_string())
            }
        }
    }

    /// Render the agent's control surface: its permission modes and its
    /// config options (model selection arrives as a select option).
    fn build_controls(
        self: &Rc<Self>,
        modes: Option<SessionModeState>,
        config_options: Vec<SessionConfigOption>,
    ) {
        *self.config_options.borrow_mut() = config_options.clone();
        *self.controls_signature.borrow_mut() =
            Some(Self::options_signature(&modes, &config_options));
        // What this session will actually accept as a model, kept before
        // the controls consume it: `chat_create` refuses an unknown model
        // by naming these, and a list rebuilt from widgets would be a list
        // of what got rendered rather than of what the agent advertised.
        // Here rather than at Ready because an agent may revise its config
        // surface mid-session (`ConfigOptionUpdate`), and both arrivals
        // come through this one function.
        //
        // "Claude Code (Custom)" advertises none, whatever the adapter
        // says: the server behind it serves the one model it loaded
        // whatever name the request carries, so a model row there would be
        // a choice with nothing behind it. What it has instead is the
        // server's configuration, in the shade's own group
        // (`CustomForm`).
        let custom = self.on_custom_upstream();
        *self.advertised_models.borrow_mut() = if custom {
            None
        } else {
            model_choices(&config_options)
        };
        // Kept for the workspace too, by agent, where a start checks a model
        // against it before the environment's own session exists and the
        // coordinator's tool list shows it (`taste_core::models`).
        if !custom {
            self.workspace.models.record(
                &self.agent_id(),
                self.advertised_models()
                    .into_iter()
                    .map(|(value, _)| value)
                    .collect(),
            );
        }
        // An agent that exposes no model choice at all is the one case
        // `build_model_controls` never gets to answer, because it is never
        // called. A value chosen for such a chat has nowhere to land, and
        // saying nothing about it is the same defect in a different corner.
        if self.advertised_models.borrow().is_none() {
            let wanted = self.model_value.borrow_mut().take();
            if let Some(wanted) = wanted {
                self.note(&if custom {
                    format!(
                        "{} runs whatever model the custom endpoint loaded, so {wanted:?} \
                         was not set",
                        self.agent_name()
                    )
                } else {
                    model_refusal(&self.agent_name(), &wanted, &[])
                });
                *self.model_refused.borrow_mut() = Some(wanted);
                self.notify_persist();
            }
            // No model option means no model fact — not a default running.
            self.model_outcome.borrow_mut().take();
        }
        self.controls.set_sensitive(true);
        clear_children(&self.controls);
        self.mode_sync.borrow_mut().take();
        let has_modes_row = modes
            .as_ref()
            .is_some_and(|m| !m.available_modes.is_empty());

        if let Some(state) = modes {
            if !state.available_modes.is_empty() {
                self.build_permission_controls(&state);
            }
        }

        // The agent's order, with one move: fast mode above effort, so the
        // two switches (fast, and the mode row above them) sit together and
        // the slider ends the section (David, 2026-09-16: "Move fast mode
        // above effort"). By id, as the adapter names them; an agent with
        // neither, or one of the two, is left as it came.
        let mut config_options = config_options;
        let position = |wanted: &str| {
            config_options
                .iter()
                .position(|option| option.id.to_string().eq_ignore_ascii_case(wanted))
        };
        if let (Some(fast), Some(effort)) = (position("fast"), position("effort")) {
            if fast > effort {
                let moved = config_options.remove(fast);
                config_options.insert(effort, moved);
            }
        }
        for option in config_options {
            let is_mode = option.id.to_string().eq_ignore_ascii_case("mode")
                || option.name.eq_ignore_ascii_case("mode");
            // The permission mode's other channel: recorded even when the
            // modes state renders it, because a later session may arrive
            // with only this one (see `apply_preferred_mode`).
            if is_mode {
                if let SessionConfigKind::Select(select) = &option.kind {
                    let values: Vec<String> = match &select.options {
                        SessionConfigSelectOptions::Ungrouped(options) => {
                            options.iter().map(|o| o.value.to_string()).collect()
                        }
                        SessionConfigSelectOptions::Grouped(groups) => groups
                            .iter()
                            .flat_map(|g| &g.options)
                            .map(|o| o.value.to_string())
                            .collect(),
                        _ => Vec::new(),
                    };
                    if !values.is_empty() {
                        *self.mode_config.borrow_mut() = Some((option.id.clone(), values));
                    }
                }
            }
            // Some agents expose their session mode BOTH as modes state and
            // as a "mode" config option; one "Permissions" group is enough.
            if has_modes_row && is_mode {
                continue;
            }
            match &option.kind {
                SessionConfigKind::Boolean(boolean) => {
                    let shown = self
                        .reapply_choice(&option.id, &boolean.current_value.to_string(), true, |v| {
                            v == "true" || v == "false"
                        })
                        .map(|v| v == "true")
                        .unwrap_or(boolean.current_value);
                    let row = self.append_switch_row(&option.name, shown);
                    let weak = Rc::downgrade(self);
                    let config_id = option.id.clone();
                    row.connect_active_notify(move |row| {
                        let Some(pane) = weak.upgrade() else { return };
                        if pane.syncing.get() {
                            return;
                        }
                        let result = match pane.client.borrow().as_ref() {
                            Some(client) => {
                                client.set_config_bool(config_id.clone(), row.is_active())
                            }
                            None => Ok(()),
                        };
                        match result {
                            Ok(()) => {
                                pane.remember_choice(&config_id, &row.is_active().to_string())
                            }
                            Err(e) => pane.meta_row(&format!("error: {e}")),
                        }
                    });
                }
                SessionConfigKind::Select(select) => {
                    let choices: Vec<(String, String)> = match &select.options {
                        SessionConfigSelectOptions::Ungrouped(options) => options
                            .iter()
                            .map(|o| (o.value.to_string(), o.name.clone()))
                            .collect(),
                        SessionConfigSelectOptions::Grouped(groups) => groups
                            .iter()
                            .flat_map(|g| &g.options)
                            .map(|o| (o.value.to_string(), o.name.clone()))
                            .collect(),
                        _ => Vec::new(),
                    };
                    if choices.is_empty() {
                        continue;
                    }
                    let mut current_value = select.current_value.to_string();
                    // The user's earlier choice, back in force — except the
                    // model and the permission mode, which have their own.
                    let own_handling =
                        option.id.to_string().eq_ignore_ascii_case("model") || is_mode;
                    if !own_handling {
                        if let Some(chosen) =
                            self.reapply_choice(&option.id, &current_value, false, |v| {
                                choices.iter().any(|(value, _)| value == v)
                            })
                        {
                            current_value = chosen;
                        }
                    }
                    // On/off selects ARE switches, whatever the wire says.
                    if let Some((on_value, off_value)) = switch_values(&choices) {
                        let row = self.append_switch_row(&option.name, current_value == on_value);
                        let weak = Rc::downgrade(self);
                        let config_id = option.id.clone();
                        row.connect_active_notify(move |row| {
                            let Some(pane) = weak.upgrade() else { return };
                            if pane.syncing.get() {
                                return;
                            }
                            let value = if row.is_active() {
                                on_value.clone()
                            } else {
                                off_value.clone()
                            };
                            let result = match pane.client.borrow().as_ref() {
                                Some(client) => client
                                    .set_config_option(config_id.clone(), value.clone().into()),
                                None => Ok(()),
                            };
                            match result {
                                Ok(()) => pane.remember_choice(&config_id, &value),
                                Err(e) => pane.meta_row(&format!("error: {e}")),
                            }
                        });
                        continue;
                    }
                    if option.id.to_string().eq_ignore_ascii_case("model") {
                        // Not on the custom variant — see `advertised_models`
                        // above: the server serves what it loaded, and the
                        // shade shows that instead.
                        if !custom {
                            self.build_model_controls(&option, &choices, &current_value);
                        }
                        continue;
                    }
                    let names: Vec<String> = choices.iter().map(|(_, name)| name.clone()).collect();
                    let current = choices
                        .iter()
                        .position(|(value, _)| *value == current_value)
                        .unwrap_or(0);
                    // Ordered sets read best as a compact slider.
                    if option.id.to_string().eq_ignore_ascii_case("effort") {
                        let scale = self.append_slider_row(&option.name, &names, current);
                        let weak = Rc::downgrade(self);
                        let config_id = option.id.clone();
                        let values: Vec<String> = choices.iter().map(|(v, _)| v.clone()).collect();
                        scale.connect_value_changed(move |scale| {
                            let Some(pane) = weak.upgrade() else { return };
                            if pane.syncing.get() {
                                return;
                            }
                            let index = scale.value().round() as usize;
                            let Some(value) = values.get(index) else {
                                return;
                            };
                            let result = match pane.client.borrow().as_ref() {
                                Some(client) => client
                                    .set_config_option(config_id.clone(), value.clone().into()),
                                None => Ok(()),
                            };
                            match result {
                                Ok(()) => pane.remember_choice(&config_id, value),
                                Err(e) => pane.meta_row(&format!("error: {e}")),
                            }
                        });
                        continue;
                    }
                    let checks = self.append_radio_group(&option.name, &names, current);
                    for (index, check) in checks.iter().enumerate() {
                        let weak = Rc::downgrade(self);
                        let config_id = option.id.clone();
                        let value = choices[index].0.clone();
                        check.connect_toggled(move |check| {
                            let Some(pane) = weak.upgrade() else { return };
                            if pane.syncing.get() || !check.is_active() {
                                return;
                            }
                            let result = match pane.client.borrow().as_ref() {
                                Some(client) => client
                                    .set_config_option(config_id.clone(), value.clone().into()),
                                None => Ok(()),
                            };
                            match result {
                                // When the permission mode lives here rather
                                // than in a modes state, this is where the
                                // user makes their choice — remember it.
                                Ok(()) if is_mode => pane.remember_mode(&value),
                                Ok(()) => pane.remember_choice(&config_id, &value),
                                Err(e) => pane.meta_row(&format!("error: {e}")),
                            }
                        });
                    }
                }
                _ => {}
            }
        }
    }

    /// Structure signature: option ids + their value sets. Equal signature
    /// = same widgets suffice; only values moved.
    fn options_signature(
        modes: &Option<SessionModeState>,
        options: &[SessionConfigOption],
    ) -> ControlsSignature {
        let mut signature = Vec::new();
        if let Some(state) = modes {
            signature.push((
                "__modes__".to_string(),
                state
                    .available_modes
                    .iter()
                    .map(|m| m.id.to_string())
                    .collect(),
            ));
        }
        for option in options {
            let values = match &option.kind {
                SessionConfigKind::Boolean(_) => vec!["<bool>".to_string()],
                SessionConfigKind::Select(select) => match &select.options {
                    SessionConfigSelectOptions::Ungrouped(o) => {
                        o.iter().map(|v| v.value.to_string()).collect()
                    }
                    SessionConfigSelectOptions::Grouped(groups) => groups
                        .iter()
                        .flat_map(|g| &g.options)
                        .map(|v| v.value.to_string())
                        .collect(),
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            };
            signature.push((option.id.to_string(), values));
        }
        signature
    }

    /// The permission mode this chat wants: the user's remembered choice,
    /// else [`DEFAULT_PERMISSION_MODE`].
    fn preferred_mode(&self) -> String {
        self.permission_mode
            .borrow()
            .clone()
            .unwrap_or_else(|| self.default_permission_mode().to_string())
    }

    /// The mode a chat starts in before the user picks one. Auto for the
    /// account's agents; Accept edits for the custom one, because auto
    /// mode asks a SECOND model to judge every tool call, and on the
    /// custom route that second model is the same small local server the
    /// turn is running on — a long prompt it has never seen, prefilled from
    /// scratch, for every Write and Bash. The reviewer's own timeout gave
    /// up on it, the call was refused as unjudgeable, and the agent
    /// reported "the environment doesn't allow shell execution" (David,
    /// 2026-09-16, asking why a chat on this route was using Opus for a
    /// permissions check). Accept edits lets edits through
    /// and asks the user about commands, with no second model in the loop.
    /// The Permissions row keeps the user's own choice per chat, as ever.
    fn default_permission_mode(&self) -> &'static str {
        if self.on_custom_upstream() {
            CUSTOM_DEFAULT_PERMISSION_MODE
        } else {
            DEFAULT_PERMISSION_MODE
        }
    }

    /// Put the freshly-ready session into this chat's permission mode.
    ///
    /// Two channels, because agents differ: the session-modes state
    /// (`session/set_mode`) when one was advertised, and the "mode" config
    /// option otherwise — a session restored through `session/load` often
    /// comes back with no modes state at all, which is precisely when the
    /// old code gave up and left the user in "ask me everything".
    fn apply_preferred_mode(self: &Rc<Self>) {
        if self.needs_auth.get() {
            return; // nothing runs until they are signed in
        }
        let want = self.preferred_mode();
        // 1. The modes state, when the agent has one.
        let target = self.mode_sync.borrow().as_ref().and_then(|controls| {
            controls
                .ids
                .iter()
                .find(|id| id.to_string().eq_ignore_ascii_case(&want))
                .or(controls.auto_id.as_ref())
                .cloned()
        });
        if let Some(target) = target {
            let current = self
                .last_modes
                .borrow()
                .as_ref()
                .map(|m| m.current_mode_id.clone());
            if current.as_ref() == Some(&target) {
                return; // already there
            }
            let result = match self.client.borrow().as_ref() {
                Some(client) => client.set_mode(target.clone()),
                None => return,
            };
            if let Err(e) = result {
                tracing::warn!("applying permission mode failed: {e}");
                return;
            }
            // Optimistic, WITH the revert memo the old code forgot: a
            // refused change must put the dropdown back on the mode that
            // actually runs rather than leaving a comfortable lie on screen.
            *self.mode_revert.borrow_mut() = current;
            if let Some(state) = self.last_modes.borrow_mut().as_mut() {
                state.current_mode_id = target;
            }
            self.sync_mode_widgets();
            return;
        }
        // 2. The "mode" config option, for agents that carry it there.
        let config = self.mode_config.borrow().clone();
        let Some((config_id, values)) = config else {
            return;
        };
        let Some(value) = values
            .iter()
            .find(|v| v.eq_ignore_ascii_case(&want))
            .or_else(|| {
                values
                    .iter()
                    .find(|v| v.eq_ignore_ascii_case(DEFAULT_PERMISSION_MODE))
            })
        else {
            return;
        };
        if let Some(client) = self.client.borrow().as_ref() {
            if let Err(e) = client.set_config_option(config_id, value.clone().into()) {
                tracing::warn!("applying permission mode failed: {e}");
            }
        }
    }

    /// Remember the user's permission-mode choice for this chat and write
    /// it to the tab list.
    fn remember_mode(&self, id: &str) {
        let mut current = self.permission_mode.borrow_mut();
        if current.as_deref() == Some(id) {
            return;
        }
        *current = Some(id.to_string());
        drop(current);
        self.notify_persist();
    }

    /// Record the user's choice for one of the agent's session options, so
    /// the next session this chat connects starts with it (David,
    /// 2026-10-09: "I don't think the effort configuration for the chat
    /// agent is persisting correctly" — it went to the running session
    /// and nowhere else, and every respawn came back at the default).
    fn remember_choice(&self, id: &SessionConfigId, value: &str) {
        let key = id.to_string();
        let mut values = self.config_values.borrow_mut();
        if values.get(&key).map(String::as_str) == Some(value) {
            return;
        }
        values.insert(key, value.to_string());
        drop(values);
        self.notify_persist();
    }

    /// The user's remembered choice for `id`, put back in force on this
    /// session when it differs from `current` and the agent still offers
    /// it (`valid`): what the control should show, or `None` to show the
    /// session's own value. A choice the agent refuses is forgotten
    /// rather than fought over every session after.
    fn reapply_choice(
        &self,
        id: &SessionConfigId,
        current: &str,
        boolean: bool,
        valid: impl Fn(&str) -> bool,
    ) -> Option<String> {
        let key = id.to_string();
        let wanted = self.config_values.borrow().get(&key).cloned()?;
        if wanted == current || !valid(&wanted) {
            return None;
        }
        let result = match self.client.borrow().as_ref() {
            Some(client) if boolean => client.set_config_bool(id.clone(), wanted == "true"),
            Some(client) => client.set_config_option(id.clone(), wanted.clone().into()),
            None => return None,
        };
        match result {
            Ok(()) => Some(wanted),
            Err(e) => {
                tracing::info!("{key} {wanted:?} was not taken back up: {e}");
                self.config_values.borrow_mut().remove(&key);
                self.notify_persist();
                None
            }
        }
    }

    /// Reflect `last_modes` into the mode list's checkmarks in place.
    fn sync_mode_widgets(&self) {
        let modes = self.last_modes.borrow();
        let Some(state) = modes.as_ref() else { return };
        let controls = self.mode_sync.borrow();
        let Some(controls) = controls.as_ref() else {
            return;
        };
        if let Some(index) = controls
            .ids
            .iter()
            .position(|id| *id == state.current_mode_id)
        {
            self.syncing.set(true);
            controls.dropdown.set_selected(index as u32);
            self.syncing.set(false);
        }
    }

    /// One of the agent's settings, as a row of the boxed list they share:
    /// permissions, model, fast mode, and effort are one group, so they are
    /// one list, as the account's and the custom model's rows are. A radio
    /// group is a heading and a list of its own, and what comes after one
    /// starts another.
    fn append_control(&self, row: &impl IsA<gtk::Widget>) {
        let list = self
            .controls
            .last_child()
            .filter(|last| last.widget_name() == CONTROLS_LIST)
            .and_downcast::<gtk::ListBox>()
            .unwrap_or_else(|| {
                let list = gtk::ListBox::builder()
                    .selection_mode(gtk::SelectionMode::None)
                    .css_classes(["boxed-list"])
                    .name(CONTROLS_LIST)
                    .build();
                self.controls.append(&list);
                list
            });
        list.append(row);
    }

    /// A compact ordered-choice slider as a row: title, live value label,
    /// and a snapping scale with one stop per option.
    fn append_slider_row(&self, title: &str, names: &[String], selected: usize) -> gtk::Scale {
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        header.set_margin_top(10);
        header.set_margin_start(SHADE_INSET);
        header.set_margin_end(SHADE_INSET);
        let heading = gtk::Label::builder()
            .label(title)
            .xalign(0.0)
            .hexpand(true)
            .build();
        let value_label = gtk::Label::builder()
            .label(names.get(selected).map(String::as_str).unwrap_or(""))
            .build();
        header.append(&heading);
        header.append(&value_label);
        let scale = gtk::Scale::with_range(
            gtk::Orientation::Horizontal,
            0.0,
            (names.len().saturating_sub(1)) as f64,
            1.0,
        );
        scale.set_round_digits(0);
        scale.set_draw_value(false);
        scale.set_hexpand(true);
        // The scale pads its trough by twelve itself, which is the row's
        // own inset.
        scale.set_margin_bottom(4);
        scale.update_property(&[gtk::accessible::Property::Label(title)]);
        for index in 0..names.len() {
            scale.add_mark(index as f64, gtk::PositionType::Bottom, None);
        }
        self.syncing.set(true);
        scale.set_value(selected as f64);
        self.syncing.set(false);
        {
            let value_label = value_label.clone();
            let names = names.to_vec();
            scale.connect_value_changed(move |scale| {
                let index = scale.value().round() as usize;
                if let Some(name) = names.get(index) {
                    value_label.set_label(name);
                }
            });
        }
        let lines = gtk::Box::new(gtk::Orientation::Vertical, 2);
        lines.append(&header);
        lines.append(&scale);
        self.append_control(
            &gtk::ListBoxRow::builder()
                .child(&lines)
                .activatable(false)
                .focusable(false)
                .build(),
        );
        scale
    }

    /// Modes: the agent's permission modes as a plain selection list —
    /// name, description, and a checkmark on the one that runs. One click
    /// to any mode; a refused switch reverts with a toast, never a dialog.
    fn build_permission_controls(self: &Rc<Self>, state: &SessionModeState) {
        let auto_id = state
            .available_modes
            .iter()
            .find(|m| m.id.to_string().eq_ignore_ascii_case("auto"))
            .map(|m| m.id.clone());

        // A dropdown, not a list: modes must not push the actual calls to
        // action (sign-in, model, effort) below the fold.
        let ids: Vec<SessionModeId> = state.available_modes.iter().map(|m| m.id.clone()).collect();
        let names: Vec<String> = state
            .available_modes
            .iter()
            .map(|m| m.name.clone())
            .collect();
        let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
        // The section's heading, over the permissions AND the model rows
        // below it: one group, "Model and security", the way the account
        // and the custom model each have theirs (David, 2026-09-16). The
        // mode itself is a labelled row — "Permissions" beside its value,
        // as "Model" sits beside its own — rather than the bare dropdown
        // under a caption it once was: the caption said what the value was
        // the mode OF, and a row's title says it in the same words in the
        // same place as the rows around it.
        let heading = gtk::Label::builder()
            .label("Model and security")
            .xalign(0.0)
            .css_classes(["dim-label", "caption-heading"])
            .margin_start(SHADE_INSET)
            .margin_top(6)
            .build();
        self.controls.append(&heading);
        let dropdown = adw::ComboRow::builder()
            .title("Permissions")
            .model(&gtk::StringList::new(&name_refs))
            .build();
        if self.on_custom_upstream() {
            // Said where the choice is made: why Auto is not this chat's
            // default, so a user who picks it anyway knows the cost.
            dropdown.set_subtitle(
                "Auto asks a second model about every action — on a custom endpoint, the \
                 same small model, prefilling a new prompt each time",
            );
        }
        if let Some(index) = ids.iter().position(|id| *id == state.current_mode_id) {
            self.syncing.set(true);
            dropdown.set_selected(index as u32);
            self.syncing.set(false);
        }
        let descriptions: Vec<Option<String>> = state
            .available_modes
            .iter()
            .map(|m| m.description.clone())
            .collect();
        if let Some(description) = descriptions
            .get(dropdown.selected() as usize)
            .and_then(|d| d.as_deref())
        {
            dropdown.set_tooltip_text(Some(description));
        }
        {
            let weak = Rc::downgrade(self);
            let ids = ids.clone();
            let descriptions = descriptions.clone();
            dropdown.connect_selected_notify(move |dropdown| {
                let Some(pane) = weak.upgrade() else { return };
                let index = dropdown.selected() as usize;
                dropdown.set_tooltip_text(descriptions.get(index).and_then(|d| d.as_deref()));
                if pane.syncing.get() {
                    return;
                }
                let Some(id) = ids.get(index).cloned() else {
                    return;
                };
                let previous = pane
                    .last_modes
                    .borrow()
                    .as_ref()
                    .map(|s| s.current_mode_id.clone());
                if previous.as_ref() == Some(&id) {
                    return;
                }
                let result = match pane.client.borrow().as_ref() {
                    Some(client) => client.set_mode(id.clone()),
                    None => return,
                };
                match result {
                    Ok(()) => {
                        *pane.mode_revert.borrow_mut() = previous;
                        // The user's own pick: this chat runs in it from
                        // now on, this launch and the next.
                        pane.remember_mode(&id.to_string());
                        if let Some(state) = pane.last_modes.borrow_mut().as_mut() {
                            state.current_mode_id = id;
                        }
                    }
                    Err(e) => pane.meta_row(&format!("error: {e}")),
                }
            });
        }
        self.append_control(&dropdown);
        *self.mode_sync.borrow_mut() = Some(ModeControls {
            dropdown,
            ids,
            auto_id,
        });
    }

    /// Model: a drop-down of every value the agent advertises, in the
    /// agent's own order, labelled as the agent labels them. It replaced a
    /// worst→best slider over Claude's families with an expanded-context
    /// switch beside it — a shape that presumed one vendor's ladder and
    /// read as nonsense over Copilot's list of many vendors' models (David,
    /// 2026-09-06: "this model slider is awful for Copilot's approach to
    /// models. Let's switch to a drop-down that lists them all").
    fn build_model_controls(
        self: &Rc<Self>,
        option: &SessionConfigOption,
        choices: &[(String, String)],
        current_value: &str,
    ) {
        // This chat's own choice, not the project's: tabs carry their model
        // with them, and a new tab inherits it from the one it was opened
        // beside (`inherit_settings`). It is a value in ONE agent's list. A
        // remembered Claude model re-applied to a Copilot session put
        // "setting failed: Invalid model 'claude-fable-5-1[1m]'" in the
        // transcript, so a remembered value this agent does not advertise
        // is forgotten here, and the agent's default runs.
        //
        // Forgotten, but no longer unremarked: `resolve_model` says which of
        // the three things happened, the pane keeps that answer, and
        // `chat_facts` reports it. Dropping the value silently is how a
        // model an orchestrator chose deliberately became the default with
        // nothing anywhere saying so (i-0029).
        let mut outcome =
            resolve_model(self.model_value.borrow().as_deref(), choices, current_value);
        // A choice not on this session's list as written is asked of the
        // agent before it is called refused: the adapter maps a preference
        // onto its list itself ("opus[1m]" runs its family's newest,
        // `resolveModelPreference`), and the list's spelling moves with
        // Claude Code's — "opus[1m]" left it once Opus's only window was
        // 1M, and every chat that had chosen it was put on the default
        // (2026-12-10). The re-apply below sends it; the answer adopts the
        // value the agent chose or refuses with the agent's reason
        // (`SessionEvent::ConfigSet`, `CommandFailed`). Once per value, so
        // an answer's own redraw does not ask again.
        let asked = |wanted: &str| {
            self.model_asked
                .borrow()
                .as_ref()
                .is_some_and(|(asked, _)| asked == wanted)
        };
        let asking = match &outcome {
            ModelOutcome::Refused { wanted, running }
                if !self.on_custom_upstream() && !asked(wanted) =>
            {
                *self.model_asked.borrow_mut() = Some((wanted.clone(), false));
                outcome = ModelOutcome::Default(running.clone());
                true
            }
            _ => false,
        };
        // A choice an earlier session refused is asked again, quietly — a
        // refusal said once is not said at every session — since what
        // refused it may have been the list's spelling rather than the
        // model: the chats that met "opus[1m]"'s refusal kept only that.
        if !asking && self.model_value.borrow().is_none() && !self.on_custom_upstream() {
            let refused = self.model_refused.borrow().clone();
            if let Some(refused) = refused.filter(|refused| !asked(refused)) {
                let sent = match self.client.borrow().as_ref() {
                    Some(client) => client
                        .set_config_option(option.id.clone(), refused.clone().into())
                        .is_ok(),
                    None => false,
                };
                if sent {
                    *self.model_asked.borrow_mut() = Some((refused, true));
                }
            }
        }
        let remembered = if asking {
            self.model_value.borrow().clone()
        } else {
            outcome.remembered().map(str::to_string)
        };
        if *self.model_value.borrow() != remembered {
            *self.model_value.borrow_mut() = remembered;
            self.notify_persist();
        }
        if let Some(wanted) = outcome.refused() {
            self.note(&model_refusal(&self.agent_name(), wanted, choices));
            *self.model_refused.borrow_mut() = Some(wanted.to_string());
        } else if matches!(outcome, ModelOutcome::InForce(_)) {
            // The choice took, so whatever an earlier session refused is
            // answered rather than merely old.
            self.model_refused.borrow_mut().take();
        }
        *self.model_outcome.borrow_mut() = Some(outcome);
        let persisted = self.model_value.borrow().clone();
        // Effective value: this chat's remembered choice wins; otherwise
        // whatever the agent reports (its default).
        let effective = persisted
            .clone()
            .unwrap_or_else(|| current_value.to_string());
        self.context_limit.set(context_limit_for(&effective));

        let names: Vec<String> = choices.iter().map(|(_, name)| name.clone()).collect();
        let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let row = adw::ComboRow::builder()
            // Text from the agent, the repository, or an adapter:
            // never parsed as markup.
            .use_markup(false)
            .title(&option.name)
            .model(&gtk::StringList::new(&name_refs))
            .build();
        let selected = choices
            .iter()
            .position(|(value, _)| *value == effective)
            .or_else(|| {
                choices
                    .iter()
                    .position(|(value, _)| *value == current_value)
            })
            .unwrap_or(0);
        self.syncing.set(true);
        row.set_selected(selected as u32);
        self.syncing.set(false);
        if persisted.is_none() {
            // No explicit pick yet: the agent's recommended default runs,
            // and the row already says so — "Default (recommended)" is the
            // selected value, so a subtitle saying it again was noise
            // (David, 2026-09-16: "That's redundant with seeing 'Default'
            // already selected"). Unless a pick was made and this agent
            // would not take it, which is a different sentence, in the one
            // place a person looks to find out what is running (i-0029).
            row.set_subtitle(&match self.model_refused.borrow().as_deref() {
                Some(refused) => {
                    format!("{refused} is not on this agent's list — running its default")
                }
                None => String::new(),
            });
        }
        // Re-apply this chat's remembered choice to the fresh session.
        if let Some(saved) = persisted.as_deref() {
            if saved != current_value {
                let result = match self.client.borrow().as_ref() {
                    Some(client) => {
                        client.set_config_option(option.id.clone(), saved.to_string().into())
                    }
                    None => Ok(()),
                };
                if let Err(e) = result {
                    self.meta_row(&format!("error: {e}"));
                }
            }
        }
        self.append_control(&row);
        {
            let weak = Rc::downgrade(self);
            let config_id = option.id.clone();
            let values: Vec<String> = choices.iter().map(|(value, _)| value.clone()).collect();
            row.connect_selected_notify(move |row| {
                let Some(pane) = weak.upgrade() else { return };
                if pane.syncing.get() {
                    return;
                }
                let Some(value) = values.get(row.selected() as usize).cloned() else {
                    return;
                };
                let result = match pane.client.borrow().as_ref() {
                    None => Ok(()),
                    Some(client) => {
                        client.set_config_option(config_id.clone(), value.clone().into())
                    }
                };
                match result {
                    Ok(()) => {
                        pane.adopt_model(value);
                        row.set_subtitle("");
                    }
                    Err(e) => pane.meta_row(&format!("error: {e}")),
                }
            });
        }
    }

    /// `value` is this chat's model from now on: in force on this session,
    /// remembered across restarts and respawns, and re-applied to every
    /// session the chat connects after. A pick from the drop-down, or the
    /// session reporting the user's own `/model`
    /// (`ConfigOptionUpdate`).
    fn adopt_model(&self, value: String) {
        self.context_limit.set(context_limit_for(&value));
        *self.model_value.borrow_mut() = Some(value.clone());
        // Off this session's own list, so in force by construction — and it
        // answers whatever an earlier session refused.
        *self.model_outcome.borrow_mut() = Some(ModelOutcome::InForce(value));
        self.model_refused.borrow_mut().take();
        self.notify_persist();
    }

    /// An expanded exclusive-choice group: every option visible, one click
    /// away, radio-selected — no dropdown between the user and the choice.
    fn append_radio_group(
        &self,
        title: &str,
        names: &[String],
        selected: usize,
    ) -> Vec<gtk::CheckButton> {
        let heading = gtk::Label::builder()
            .label(title)
            .xalign(0.0)
            .css_classes(["dim-label", "caption-heading"])
            .margin_start(8)
            .build();
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let mut checks: Vec<gtk::CheckButton> = Vec::new();
        self.syncing.set(true);
        for (index, name) in names.iter().enumerate() {
            let check = gtk::CheckButton::new();
            if let Some(first) = checks.first() {
                check.set_group(Some(first));
            }
            check.set_active(index == selected);
            let row = adw::ActionRow::builder()
                // Text from the agent, the repository, or an adapter:
                // never parsed as markup.
                .use_markup(false)
                .title(name)
                .activatable(true)
                .build();
            row.add_prefix(&check);
            row.set_activatable_widget(Some(&check));
            list.append(&row);
            checks.push(check);
        }
        self.syncing.set(false);
        self.controls.append(&heading);
        self.controls.append(&list);
        checks
    }

    /// A boolean option as the switch row it always should be.
    fn append_switch_row(&self, title: &str, active: bool) -> adw::SwitchRow {
        let row = adw::SwitchRow::builder()
            // Text from the agent, the repository, or an adapter:
            // never parsed as markup.
            .use_markup(false)
            .title(title)
            .build();
        self.syncing.set(true);
        row.set_active(active);
        self.syncing.set(false);
        self.append_control(&row);
        row
    }

    /// Hold one live update for this machine's chat stash.
    ///
    /// Host-side and out of the restorable archive by design — see
    /// `taste_core::chatarchive`, which says why a transcript is the one
    /// artifact that does not become a ref. Buffered here and written at
    /// the turn boundary by [`ChatPane::flush_stash`].
    fn stash_update(
        &self,
        update: &SessionUpdate,
        numbered: Option<taste_core::chatarchive::Numbered>,
    ) {
        match serde_json::to_value(update) {
            Ok(value) => self.record_entry(taste_core::chatarchive::Entry {
                update: value,
                seq: numbered,
            }),
            // A stashed transcript is a convenience. Failing to write one
            // is not worth a toast in front of the user, and the app log is
            // where the IDE's own faults go.
            Err(e) => tracing::warn!("a chat update could not be stashed: {e}"),
        }
    }

    /// One entry of this conversation's record, buffered for the stash:
    /// an update the agent streamed, a message the user sent, or a note
    /// the IDE put in the transcript. The record is what a restored
    /// conversation's rows are made from (`draw_history`), through the same
    /// model a live one's are (`model::Model::apply`). Nothing is recorded
    /// while a record is being drawn back.
    fn record(&self, value: serde_json::Value) {
        self.record_entry(value.into());
    }

    /// [`Self::record`], with the number the agent host gave it, if any.
    fn record_entry(&self, entry: taste_core::chatarchive::Entry) {
        if self.replaying.get() || self.from_record.get() {
            return;
        }
        if let Some(held) = self.holding.borrow_mut().as_mut() {
            held.records.push(entry.update);
            return;
        }
        if let Some(numbered) = &entry.seq {
            *self.recorded_seq.borrow_mut() = Some(numbered.clone());
        }
        self.archive_buffer.borrow_mut().push(entry);
    }

    /// Run `draw` as drawing from the record: what it draws is recorded
    /// already. Scoped to the synchronous drawing itself, never across an
    /// await, so a message sent or a note written while a history is being
    /// drawn is still recorded.
    fn as_recorded<T>(&self, draw: impl FnOnce() -> T) -> T {
        let was = self.from_record.replace(true);
        let out = draw();
        self.from_record.set(was);
        out
    }

    /// Draw a conversation from its record: its rows are made off the main
    /// thread (`model::Model::of_record`), and the transcript cleared and
    /// given them at once — the list draws those it shows. What the record
    /// says about the chat's state now — the context it has used, its
    /// commands — is applied from wherever it last said it, and the
    /// replies its last question offered are pending again.
    async fn draw_history(self: Rc<Self>, records: Vec<serde_json::Value>) {
        self.drawing_history.set(true);
        // The rows are made off the main thread, which for a long record
        // is a moment worth saying: the empty page meanwhile read as a
        // conversation lost.
        self.sync_loading();
        let first = self.model.borrow().next_id();
        let made = crate::runtime::runtime()
            .spawn_blocking(move || MadeHistory::of(first, records))
            .await;
        let Ok(made) = made else {
            self.drawing_history.set(false);
            self.sync_loading();
            return;
        };
        self.apply_history(made);
    }

    /// Put a history made off the main thread on screen
    /// ([`MadeHistory::of`]).
    fn apply_history(self: &Rc<Self>, made: MadeHistory) {
        let MadeHistory {
            mut history,
            replies,
            state,
            count,
            made_in,
        } = made;
        let started = std::time::Instant::now();
        self.clear_transcript();
        for record in state {
            if let Ok(update) = serde_json::from_value::<SessionUpdate>(record) {
                self.render_update(update);
            }
        }
        let lines = history.take_lines();
        let items: Vec<glib::BoxedAnyObject> = history
            .rows()
            .iter()
            .map(|row| glib::BoxedAnyObject::new(Item::Row(row.id)))
            .collect();
        let prompt = history.last_prompt().and_then(|id| match history.row(id) {
            Some(model::Row {
                kind: model::Kind::User(user),
                ..
            }) => Some((id, pin_text(&user.text, &user.attachments))),
            _ => None,
        });
        let rows = items.len();
        *self.model.borrow_mut() = history;
        self.reset_agents();
        // The mirror keeps its newest lines and counts the rest: only those
        // are written, and the rest are counted as it would have.
        let lines: Vec<(&'static str, String)> = lines
            .into_iter()
            .filter(|(_, text)| !text.trim().is_empty())
            .collect();
        let kept = lines.len().saturating_sub(MAX_TRANSCRIPT_MIRROR_LINES);
        for (speaker, _) in &lines[..kept] {
            if matches!(*speaker, "agent" | "tool") {
                self.progress.count();
            }
        }
        self.transcript_dropped
            .set(self.transcript_dropped.get() + kept as u64);
        for (speaker, text) in lines.into_iter().skip(kept) {
            self.record_line(speaker, &text);
        }
        self.insert_items(&items);
        tracing::info!(
            "chat {}: its history of {count} record(s) is {rows} row(s), made in {}ms and \
             handed to the transcript in {}ms",
            self.environment,
            made_in.as_millis(),
            started.elapsed().as_millis()
        );
        if let Some((id, text)) = prompt {
            *self.last_prompt.borrow_mut() = Some(Item::Row(id));
            self.pinned_prompt_label.set_label(&text);
        }
        *self.pending_replies.borrow_mut() = replies.0;
        self.replies_several.set(replies.1);
        // A message sent while the record was being read is after it.
        self.reattach_pending_cards();
        self.drawing_history.set(false);
        self.sync_loading();
        self.scroll_to_end();
    }

    /// [`Self::draw_history`] for a restored session, and what a replay's
    /// end does in `Ready`, for this history's end.
    fn restore_history(self: &Rc<Self>, records: Vec<serde_json::Value>) {
        let pane = self.clone();
        glib::spawn_future_local(async move {
            pane.clone().draw_history(records).await;
            pane.history_drawn();
        });
    }

    /// A restored session's history is on screen: what a replay's end does
    /// in `Ready`, for this history's end, and what `Ready` held for it.
    fn history_drawn(self: &Rc<Self>) {
        self.reattach_pending_cards();
        self.settle_replayed_replies(true);
        if self.after_history.replace(false) {
            self.after_ready();
        }
        if self.reattaching.get().is_some() {
            self.watch_catch_up();
        }
    }

    /// The history is drawn and the journal's catch-up is coming as
    /// ordinary updates: it is over when one numbered at or past the
    /// attach's mark lands (`SessionEvent::Update`), or when none has for
    /// [`CATCH_UP_QUIET`] — the chat already had everything, or the rest
    /// was not numbered — and at most [`CATCH_UP_BOUND`] after it began.
    fn watch_catch_up(self: &Rc<Self>) {
        let now = std::time::Instant::now();
        self.reattach_began.set(Some(now));
        if self.reattach_heard.get().is_none() {
            self.reattach_heard.set(Some(now));
        }
        let had = self
            .recorded_seq
            .borrow()
            .as_ref()
            .map(|numbered| numbered.seq);
        if let (Some(through), Some(had)) = (self.reattaching.get(), had) {
            if had >= through {
                self.caught_up();
                return;
            }
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
            let Some(pane) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if pane.reattaching.get().is_none() {
                return glib::ControlFlow::Break;
            }
            let quiet = pane
                .reattach_heard
                .get()
                .is_none_or(|heard| heard.elapsed() >= CATCH_UP_QUIET);
            let long = pane
                .reattach_began
                .get()
                .is_none_or(|began| began.elapsed() >= CATCH_UP_BOUND);
            if quiet || long {
                pane.caught_up();
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }

    /// Caught up on what a kept agent did while no IDE was attached: the
    /// steps it left running settle unless a turn is still under way, and
    /// what the keeper kept for the user is shown under it all.
    fn caught_up(self: &Rc<Self>) {
        if self.reattaching.take().is_none() {
            return;
        }
        tracing::info!("chat {}: caught up with its agent", self.environment);
        self.finalize_stream();
        if !self.busy.get() {
            self.settle_running_steps();
        }
        self.sync_loading();
        self.release_kept();
    }

    /// The last of `Ready`: whoever was waiting for the session, and the
    /// messages held for an agent. After a restored history is drawn, not
    /// before: what they send is answered after it.
    fn after_ready(self: &Rc<Self>) {
        self.ready_ran.set(true);
        if self.reattaching.get().is_none() {
            self.release_kept();
        }
        // Whoever was waiting for this session to come up — today, an
        // orchestrator's `chat_create` — runs now, once, after the
        // controls have applied this chat's model.
        let waiting = self.on_ready_once.borrow_mut().take();
        if let Some(action) = waiting {
            action(self.clone());
        }
        // ...and so does anything held for an agent to exist. This is the
        // other end of the wait from `on_environment_state`: an agent that
        // died on its way up (a container podman will not exec into yet)
        // comes back through the reconnect, and no lifecycle event marks
        // the moment (i-0011).
        self.flush_revive_queue();
    }

    /// Put this machine's stashed conversation on screen when the agent
    /// has none — and say, in the transcript, that it is not the agent's.
    ///
    /// The case this exists for is a workspace restored from its archive.
    /// The archive deliberately excludes the workspace state directory,
    /// because credentials live there — so a restore carries no session id,
    /// so the agent starts fresh, while the stash on this machine still has
    /// the conversation (David, 2026-09-17: "When I restore an archive, see
    /// if my machine has the chat stashed. If not, then start the chat
    /// fresh"). It fires for a failed resume too, which is the same
    /// situation arrived at differently.
    ///
    /// **Marked, never silent.** The rule this pane keeps is that what is
    /// on screen is never a conversation the agent does not have. Showing a
    /// stash breaks that rule unless the user is told, so the banner is the
    /// feature and not decoration.
    fn replay_stash(self: &Rc<Self>) {
        if self.stash_replayed.replace(true) {
            return;
        }
        let read = self.archive_io(|archive, env| archive.load(env));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Some(loaded) = read.await else { return };
            let Some(pane) = weak.upgrade() else { return };
            if loaded.is_empty() {
                return;
            }
            // The read took a moment, and a fast user may have prompted in
            // it. Old content must not land under new: the stash keeps, and
            // the next fresh session will offer it again.
            if pane.has_rows() {
                return;
            }
            let records: Vec<serde_json::Value> = loaded
                .updates
                .into_iter()
                .map(|record| record.update)
                .collect();
            let conversation = holds_conversation(&records);
            pane.clone().draw_history(records).await;
            // Its question is not the agent's to have asked.
            pane.pending_replies.borrow_mut().clear();
            // Said only over a conversation there is to see. A stash can
            // hold nothing but updates that draw no row — the command
            // list, the session's options — and a banner about restored
            // history over an empty page is a claim about nothing (David,
            // 2026-09-22: "This notice shouldn't show when there's zero
            // history").
            //
            // A line in the history where the restored part ends, not a
            // banner over the pane: it is a fact about the conversation
            // above it, and it scrolls away with it as the conversation
            // goes on (David, 2026-09-23: "It also should just be a message
            // in the chat history ... so it eventually scrolls off").
            //
            // A conversation, not rows: a stash of nothing but the IDE's
            // own notes — "agent not relocated", "agent launch refused" —
            // draws rows, and the line would then say the agent forgot a
            // conversation there never was (David, 2026-12-06: "a silly
            // message when there's nothing in the conversation other than
            // agent status updates").
            //
            // Not recorded: the conversation it is about is not this
            // session's, and the session's record began without it.
            if conversation && pane.has_rows() {
                pane.as_recorded(|| {
                    pane.meta_row("restored from this machine; the agent does not remember it")
                });
            }
        });
    }

    /// How long the working copy may go unsnapshotted.
    ///
    /// The turn boundary is the cadence; this is the ceiling on it, for the
    /// turn that runs long (David, 2026-09-18: "Per agent turn snapshot
    /// cadence is fine, with an upper bound of 15 min"). It bounds how much
    /// work a reclaimed spot instance can cost.
    const SNAPSHOT_CEILING: std::time::Duration = std::time::Duration::from_secs(15 * 60);

    /// Snapshot this environment's working copy onto its own ref.
    ///
    /// Durability for work that is not committed — `taste_git::snapshot`
    /// says why that is the object the plan is built on. Cheap when
    /// nothing changed: the tree is content-addressed, so an unchanged
    /// working copy writes no commit and says so.
    ///
    /// The primary too, since its checkout moved into the VM (David,
    /// 2026-09-20): the snapshot is what restore depends on, and the ref
    /// lands in the user's folder — its peer — by fetch, like every other.
    fn snapshot_checkout(&self) {
        if self.snapshotting.get() {
            return;
        }
        let Some(supervisor) = self.environments.get(&self.environment) else {
            return;
        };
        let env = self.environment.clone();
        let busy = self.snapshotting.clone();
        busy.set(true);
        glib::spawn_future_local(async move {
            let handle = crate::runtime::runtime().spawn_blocking(move || {
                // Wherever the working copy is: the supervisor knows, and
                // this pane does not have to.
                supervisor.snapshot_blocking().ok().flatten()
            });
            match handle.await {
                Ok(Some(snapshot)) if snapshot.wrote => {
                    tracing::info!("snapshotted {env}'s working copy as {}", snapshot.commit);
                }
                // Unchanged, or not a repository, or a git failure the
                // snapshot module already reported. None of it is worth
                // saying twice, and none of it is the user's problem.
                Ok(_) => {}
                Err(e) => tracing::warn!("snapshotting {env}: {e}"),
            }
            busy.set(false);
        });
    }

    /// Start the ceiling timer: a snapshot every [`SNAPSHOT_CEILING`]
    /// whatever the turns are doing, so a long one cannot leave the working
    /// copy unsnapshotted for the length of it.
    fn start_snapshot_ceiling(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Self::SNAPSHOT_CEILING, move || {
            let Some(pane) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            pane.snapshot_checkout();
            glib::ControlFlow::Continue
        });
    }

    /// Where this chat's conversation is stashed.
    ///
    /// One accessor, because three callers ask — append, flush and replay —
    /// and they must not disagree. They did, once: a probe run seeded the
    /// stash under the temporary directory and the replay read the real
    /// state directory, so the shot came back as an empty chat.
    fn chat_archive(&self) -> taste_core::chatarchive::ChatArchive {
        if std::env::var_os("TASTE_PROBE_CHECK").is_some() {
            taste_core::chatarchive::ChatArchive::for_probe()
        } else {
            taste_core::chatarchive::ChatArchive::for_workspace(self.workspace.root())
        }
    }

    /// Run `work` on the stash off the main thread, after every piece of
    /// stash work asked for before it: an append, a mark, a replace, and
    /// the read a redraw makes land in the order they were asked for,
    /// whichever blocking thread each gets. Unordered, a short append beat
    /// the replace asked for ahead of it and was overwritten, and a read
    /// missed what a flush just ahead of it was still writing.
    fn archive_io<T: Send + 'static>(
        &self,
        work: impl FnOnce(&taste_core::chatarchive::ChatArchive, &EnvironmentId) -> T + Send + 'static,
    ) -> impl std::future::Future<Output = Option<T>> {
        let archive = self.chat_archive();
        let env = self.environment.clone();
        let previous = self.archive_io.borrow_mut().take();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let handle = crate::runtime::runtime().spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            if let Ok(out) = tokio::task::spawn_blocking(move || work(&archive, &env)).await {
                let _ = tx.send(out);
            }
        });
        *self.archive_io.borrow_mut() = Some(handle);
        async move { rx.await.ok() }
    }

    /// [`Self::archive_io`] for a write nothing waits on: its place in the
    /// order is taken now, and the work runs whether or not anyone awaits.
    fn archive_write(
        &self,
        work: impl FnOnce(&taste_core::chatarchive::ChatArchive, &EnvironmentId) + Send + 'static,
    ) {
        drop(self.archive_io(work));
    }

    /// Replace the stash with `session`'s history as a load replayed it,
    /// off the main thread: what the live stash lacked, it now has, and the
    /// next reconnect resumes without a replay.
    fn replace_record(&self, session: &str, replay: Vec<taste_core::chatarchive::Entry>) {
        // What streamed since the replay ended is after it, and the prompts
        // still on their way, which no replay has.
        let mut since = std::mem::take(&mut *self.archive_buffer.borrow_mut());
        since.extend(
            self.pending_prompt_records()
                .into_iter()
                .map(taste_core::chatarchive::Entry::from),
        );
        let id = session.to_string();
        *self.stash_session.borrow_mut() = Some(id.clone());
        self.archive_write(move |archive, env| {
            let replaced = archive
                .replace(env, &id, replay)
                .and_then(|()| archive.append_all(env, since));
            if let Err(e) = replaced {
                tracing::warn!("recording {env}'s conversation from its replay: {e:#}");
            }
        });
    }

    /// Draw `session`'s history from this machine's record of it: a resumed
    /// session has no replay, and its conversation is what was kept.
    fn draw_kept_history(self: &Rc<Self>, session: &str) {
        // Made already, while the agent waited for its container, and
        // still the history: nothing written to the record since, and the
        // rows numbered from where the model is.
        let ahead = self.history_ahead.borrow_mut().take().filter(|ahead| {
            ahead.session == session
                && ahead.first == self.model.borrow().next_id()
                && self.archive_buffer.borrow().is_empty()
        });
        if let Some(ahead) = ahead {
            self.drawing_history.set(true);
            self.sync_loading();
            let weak = Rc::downgrade(self);
            glib::spawn_future_local(async move {
                let made = ahead.made.await;
                let Some(pane) = weak.upgrade() else { return };
                match made {
                    Some(made) => pane.apply_history(made),
                    None => {
                        pane.drawing_history.set(false);
                        pane.sync_loading();
                    }
                }
                pane.history_drawn();
            });
            return;
        }
        // What is still buffered — a turn cut off, the IDE's note that it
        // was — is part of it, and is read back after it is written.
        self.flush_stash();
        let id = session.to_string();
        let read = self.archive_io(move |archive, env| {
            archive
                .load(env)
                .session(&id)
                .map(|records| {
                    records
                        .into_iter()
                        .map(|r| r.update.clone())
                        .collect::<Vec<serde_json::Value>>()
                })
                .unwrap_or_default()
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Some(pane) = weak.upgrade() else { return };
            let records = read.await.unwrap_or_default();
            pane.clone().draw_history(records).await;
            pane.history_drawn();
        });
    }

    /// Make `session`'s history from this machine's record while its agent
    /// waits for its container, for [`Self::draw_kept_history`] to put on
    /// screen at once when the agent resumes it: reading and making a long
    /// one took two seconds of a relaunch, after the agent was up
    /// (2026-12-20). Only into a pane with nothing on it, whose rows the
    /// history replaces.
    fn make_history_ahead(self: &Rc<Self>, session: &str) {
        if self
            .history_ahead
            .borrow()
            .as_ref()
            .is_some_and(|ahead| ahead.session == session)
            || !self.model.borrow().rows().is_empty()
        {
            return;
        }
        self.flush_stash();
        let first = self.model.borrow().next_id();
        let id = session.to_string();
        let made = self.archive_io(move |archive, env| {
            let records = archive
                .load(env)
                .session(&id)
                .map(|records| {
                    records
                        .into_iter()
                        .map(|r| r.update.clone())
                        .collect::<Vec<serde_json::Value>>()
                })
                .unwrap_or_default();
            MadeHistory::of(first, records)
        });
        *self.history_ahead.borrow_mut() = Some(HistoryAhead {
            session: session.to_string(),
            first,
            made: Box::pin(made),
        });
    }

    /// Mark where `session`'s history begins in the stash, after whatever
    /// the last session still had buffered, off the main thread.
    fn mark_session(&self, session: &str) {
        *self.stash_session.borrow_mut() = Some(session.to_string());
        let updates = std::mem::take(&mut *self.archive_buffer.borrow_mut());
        // The prompts still on their way are this session's to take: said
        // again after its mark, which is where its history begins.
        let pending = self.pending_prompt_records();
        let session = session.to_string();
        self.archive_write(move |archive, env| {
            let marked = archive
                .append_all(env, updates)
                .and_then(|()| archive.mark_session(env, &session))
                .and_then(|()| archive.append_all(env, pending));
            if let Err(e) = marked {
                tracing::warn!("marking {env}'s new conversation: {e:#}");
            }
        });
    }

    /// Write the buffered turn to the stash, off the main thread.
    fn flush_stash(&self) {
        let updates = std::mem::take(&mut *self.archive_buffer.borrow_mut());
        if updates.is_empty() {
            return;
        }
        self.archive_write(move |archive, env| {
            if let Err(e) = archive.append_all(env, updates) {
                tracing::warn!("stashing {env}'s conversation: {e:#}");
            }
        });
    }

    /// An update that draws rows: into the model, which the transcript
    /// follows; and the working line says what it is doing.
    fn render_rows(self: &Rc<Self>, update: SessionUpdate) {
        if let SessionUpdate::AgentMessageChunk(chunk) = &update {
            if let Some(text) = content_text(&chunk.content) {
                // Two messages are two paragraphs to whoever reads them
                // as one text.
                let another = self.model.borrow().begins_another(&chunk.message_id);
                let apart = |said: &mut String| {
                    if another && !said.is_empty() {
                        said.push_str("\n\n");
                    }
                };
                if let Some((captured, _)) = self
                    .capture
                    .borrow_mut()
                    .as_mut()
                    .filter(|_| !self.drawing_history.get())
                {
                    apart(captured);
                    captured.push_str(&text);
                }
                if !self.drawing_history.get() && !self.restoring() {
                    let mut said = self.turn_text.borrow_mut();
                    apart(&mut said);
                    said.push_str(&text);
                    if said.len() > 8192 {
                        let mut cut = said.len() - 4096;
                        while !said.is_char_boundary(cut) {
                            cut += 1;
                        }
                        said.drain(..cut);
                    }
                }
            }
        }
        // The call whose status this update says, for the working line.
        let (call, status) = match &update {
            SessionUpdate::ToolCall(call) => {
                (Some(call.tool_call_id.to_string()), Some(call.status))
            }
            SessionUpdate::ToolCallUpdate(update) => {
                (Some(update.tool_call_id.to_string()), update.fields.status)
            }
            _ => (None, None),
        };
        let thought = matches!(update, SessionUpdate::AgentThoughtChunk(_));
        let writes = thought || matches!(update, SessionUpdate::AgentMessageChunk(_));
        if writes && self.replies_wait.borrow().is_some() {
            self.show_replies_once_said();
        }
        let in_transition = self.environment_in_transition();
        self.update_model(|model| model.apply(update, in_transition));
        if self.restoring() {
            return;
        }
        // Progress, while it is happening. The model's between-tool-call
        // notes — what it just found, what it will do next — came as
        // thinking blocks until claude-agent-acp 0.119, which sends the ones
        // it can tell from reasoning as reply text; the rest, and other
        // agents', still arrive here, and a long turn that
        // produces nothing else looked silent for minutes: the block landed
        // in a collapsed expander nobody was going to open mid-turn. So the
        // working line below the transcript carries the latest line of it,
        // the way it carries the running tool's title; whichever came last
        // is what is happening.
        if thought && self.busy.get() {
            let line = self
                .model
                .borrow()
                .thinking()
                .and_then(|text| text.lines().rev().find(|line| !line.trim().is_empty()))
                .map(|line| line.trim().to_string());
            if let Some(line) = line {
                self.set_activity(&line);
            }
        }
        let Some(call) = call else { return };
        let step = {
            let model = self.model.borrow();
            model
                .step_row(&call)
                .and_then(|id| model.row(id))
                .and_then(|row| match &row.kind {
                    model::Kind::Step(step) => Some((step.running, Self::step_shown_title(step))),
                    _ => None,
                })
        };
        let Some((running, title)) = step else { return };
        if running {
            // The working line says what is running rather than that
            // something is — an act in its own words, as its input arrives:
            // "Updating an issue…" becomes "Updating i-0007…".
            self.set_activity(&title);
        } else if status.is_some() {
            // This call is done; whether another is running or the model
            // is writing, "Working…" is the most we can honestly claim.
            // Through the activity, not the label: the line redraws from
            // the activity every second to keep its "silent for" current,
            // and the label alone put the finished call's name straight
            // back — a call that had answered read as one still hanging
            // (David, 2026-10-04: "It seems to be hanging on the issue
            // update").
            self.set_activity("");
        }
    }

    fn render_update(self: &Rc<Self>, update: SessionUpdate) {
        self.note_word();
        if draws_rows(&update) {
            self.render_rows(update);
            return;
        }
        match update {
            SessionUpdate::UsageUpdate(update) => {
                // The agent's own account of the context window. We used to
                // sniff the size out of the model name and never knew the
                // fill at all.
                self.context_used.set(update.used);
                if update.size > 0 {
                    self.context_limit.set(update.size);
                }
                if let Some(cost) = update.cost {
                    *self.session_cost.borrow_mut() = Some((cost.amount, cost.currency));
                }
                self.set_context_gauge(update.used, None);
                self.refresh_usage();
            }
            SessionUpdate::AvailableCommandsUpdate(update) => {
                self.command_provider.set_commands(
                    update
                        .available_commands
                        .into_iter()
                        .map(|command| crate::command_completion::Command {
                            name: command.name,
                            description: command.description,
                        })
                        .collect(),
                );
            }
            SessionUpdate::CurrentModeUpdate(update) => {
                // The agent (or our own change echoed) settled on a mode:
                // it is authoritative, so the revert memo is obsolete.
                self.mode_revert.borrow_mut().take();
                if let Some(state) = self.last_modes.borrow_mut().as_mut() {
                    state.current_mode_id = update.current_mode_id.clone();
                }
                self.sync_mode_widgets();
            }
            SessionUpdate::ConfigOptionUpdate(update) => {
                // The agent revised its config surface (model list included)
                // mid-session: re-render live. Its "mode" option is the
                // authoritative current mode — absorb it first, or the
                // rebuild would revert a just-made switch.
                if let Some(state) = self.last_modes.borrow_mut().as_mut() {
                    if let Some(option) = update
                        .config_options
                        .iter()
                        .find(|o| o.id.to_string().eq_ignore_ascii_case("mode"))
                    {
                        if let SessionConfigKind::Select(select) = &option.kind {
                            let current = select.current_value.to_string();
                            if let Some(mode) = state
                                .available_modes
                                .iter()
                                .find(|m| m.id.to_string() == current)
                            {
                                state.current_mode_id = mode.id.clone();
                            }
                        }
                    }
                }
                let modes = self.last_modes.borrow().clone();
                // The user's `/model`, switching the session's model: the
                // choice is this chat's from now on, as a pick from the
                // drop-down is. Kept only on the session, it lasted until
                // the next respawn, which put the remembered model, or the
                // default, back (David, 2026-11-11: a chat switched to
                // Mythos was on Opus again after a rebuild). The controls
                // are drawn again for it, so the drop-down shows it and does
                // not re-apply the old choice over it.
                if self.model_command.get() && !self.on_custom_upstream() {
                    if let Some(value) = reported_model(&update.config_options) {
                        if self.model_value.borrow().as_deref() != Some(value.as_str()) {
                            self.model_command.set(false);
                            self.adopt_model(value);
                            self.build_controls(modes, update.config_options);
                            return;
                        }
                    }
                }
                let signature = Self::options_signature(&modes, &update.config_options);
                if self.controls_signature.borrow().as_ref() == Some(&signature) {
                    // Value-only echo (usually our own change coming back):
                    // sync in place; never rebuild — a rebuild rips the
                    // slider out from under a drag and jolts the layout.
                    self.sync_mode_widgets();
                    return;
                }
                self.build_controls(modes, update.config_options);
            }
            _ => {}
        }
    }

    // --- GNOME notifications: the AI needs the user -----------------------
    // The policy is in `crate::notify` and is pure; what is left here is
    // the gio call and the two facts only a live pane knows — whether the
    // window has focus, and whether this is the tab on screen. A prompt
    // waiting in a BACKGROUND chat notifies even with the window focused:
    // the user cannot see a tab they are not on. A finished turn does not
    // — nothing waits on it, so focus alone is enough to stay quiet.
    //
    // Every notification is withdrawn the moment it stops requiring a
    // response (answered permission, finished sign-in, turn seen).
    // Informational ones also clear when the window regains focus — the
    // window drives that through `ChatTabs::withdraw_informational`.

    /// This chat, as a notification's subject.
    fn notify_chat(&self) -> crate::notify::Chat {
        // The agent's name, and — for a chat with a world of its own —
        // which one, because "Claude needs permission" with three of them
        // running tells the user nothing they can act on.
        let label = if self.environment.is_primary() {
            self.agent_name()
        } else {
            format!("{}", self.environment)
        };
        crate::notify::Chat {
            key: self.notify_key.clone(),
            label,
        }
    }

    /// Whether a notification click naming `key` belongs to this pane.
    /// The key itself is never handed out — asking is the only use for it,
    /// and a key in circulation is a key something can store and stale.
    pub fn answers_to(&self, key: &str) -> bool {
        self.notify_key == key
    }

    fn notify(&self, moment: crate::notify::Moment) {
        let Some(window) = self.widget.root().and_downcast::<gtk::Window>() else {
            return;
        };
        let Some(app) = window.application() else {
            return;
        };
        let attention = crate::notify::Attention {
            window_active: window.is_active(),
            chat_on_screen: self.selected.get(),
            ..Default::default()
        };
        let Some(notice) = crate::notify::decide(&moment, &attention, &self.notify_scope()) else {
            return;
        };
        crate::notify::send(&app, &notice);
    }

    /// Which window this pane's notifications belong to.
    ///
    /// The chat key alone is a process-local ordinal — two windows' first
    /// chats are both `chat-1` — and gio ids are per application, so
    /// without the workspace in the id one window's notification replaces
    /// another's in the shell. See `crate::notify::notification_id`.
    fn notify_scope(&self) -> String {
        taste_core::environment::workspace_key(self.workspace.root())
    }

    /// Withdraw one of this chat's notifications by kind (`"permission"`,
    /// `"turn"`, `"disconnect"`) — the same scoping [`crate::notify`]
    /// builds the ids with.
    fn clear_notification(&self, kind: &str) {
        if let Some(app) = self
            .widget
            .root()
            .and_downcast::<gtk::Window>()
            .and_then(|w| w.application())
        {
            crate::notify::withdraw(
                &app,
                &crate::notify::notification_id(&self.notify_scope(), kind, &self.notify_key),
            );
        }
    }

    /// The user is back at the window: retire this chat's notifications
    /// that were only ever telling them to come back. A waiting permission
    /// prompt is not one of them — it is still waiting.
    pub fn withdraw_informational(&self) {
        self.clear_notification("turn");
        self.clear_notification("disconnect");
    }

    /// TASTE_PROBE_CHECK only: designate this chat, so a headless
    /// screenshot shows the tab glyph and the switch — without the
    /// strip's environment creation, an MCP server, or a respawn.
    #[doc(hidden)]
    pub fn seed_orchestrator_for_probe(self: &Rc<Self>, open_options: bool) {
        if open_options {
            self.show_options(true);
        }
        // The agent-provided half of the settings face needs a live
        // session to exist, so a probe never had one — which meant the
        // permissions control, the surface this face is most about, could
        // not be looked at. These are Claude Code's own modes with its own
        // default selected.
        self.build_controls(Some(probe_modes()), Vec::new());
    }

    /// `TASTE_PROBE_CHAT=controls`: the settings shade open and scrolled to
    /// its Model and security section — the permissions row, the model
    /// drop-down, fast mode, and the effort slider, in the order the shade
    /// puts them — posed from the modes and options the pinned Claude Code
    /// adapter advertises (`taste-acp/tests/orchestrator.rs`), in the
    /// ADAPTER's order, so the shot shows what the shade does with it.
    fn seed_controls_for_probe(self: &Rc<Self>) {
        use agent_client_protocol::v1::schema::{SessionConfigOption, SessionConfigSelectOption};
        self.stop_button.set_visible(false);
        self.set_busy(false);
        self.show_options(true);
        let choice =
            |value: &str, name: &str| SessionConfigSelectOption::new(value.to_string(), name);
        let options = vec![
            SessionConfigOption::select(
                "model",
                "Model",
                "default",
                vec![
                    choice("default", "Default (recommended)"),
                    choice("opus[1m]", "Opus (1M context)"),
                    choice("sonnet", "Sonnet"),
                    choice("haiku", "Haiku"),
                ],
            ),
            SessionConfigOption::select(
                "effort",
                "Effort",
                "medium",
                vec![
                    choice("low", "Low"),
                    choice("medium", "Medium"),
                    choice("high", "High"),
                ],
            ),
            SessionConfigOption::boolean("fast", "Fast mode", false),
        ];
        self.build_controls(Some(probe_modes()), options);
        // The section is under the account group, off the bottom of the
        // shade at the probe's height: the shade follows its own growth to
        // the end, so however late the rows take their size — the shade
        // opens, the rows measure, the account group fills in — the shot
        // is of the bottom.
        let adjustment = self.options_panel.vadjustment();
        adjustment.connect_upper_notify(|adjustment| {
            adjustment.set_value(adjustment.upper() - adjustment.page_size());
        });
        adjustment.set_value(adjustment.upper() - adjustment.page_size());
    }

    /// The coordinator's acts, as cards: filed, started, completed (which
    /// is merged, since completing is verified), declined, moved, prompted
    /// — with the arguments and answers the real tools carry, so the
    /// headlines are written by the same code that writes them live.
    fn seed_reseat_for_probe(self: &Rc<Self>) {
        use agent_client_protocol::v1::schema::{ContentChunk, ToolCall, ToolCallStatus, ToolKind};
        let say = |text: &str| {
            self.render_update(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                ContentBlock::Text(TextContent::new(text)),
            )));
            self.finalize_stream();
        };
        let call = |id: &str, title: &str, kind: ToolKind| {
            let mut call = ToolCall::new(id.to_string(), title.to_string());
            call.kind = kind;
            call.status = ToolCallStatus::Completed;
            self.render_update(SessionUpdate::ToolCall(call));
        };
        let first = new_prompt_id();
        self.show_prompt(
            &first,
            "Sync the template submodule and check what changed.",
            &[],
            model::Delivery::Sent,
        );
        self.take_prompt(&first, None);
        say("Looking at the submodule first.");
        call(
            "probe-status",
            "git status --short --untracked-files=all; find amutable-typst-template",
            ToolKind::Execute,
        );
        let second = new_prompt_id();
        self.show_prompt(
            &second,
            "And keep the old file names as aliases.",
            &[],
            model::Delivery::Queued,
        );
        call(
            "probe-read",
            "Read amutable-typst-template/lib.typ",
            ToolKind::Read,
        );
        say("The template has one modified file and nothing untracked.");
        let waited = taste_core::queued::Queued::new(
            taste_core::queued::Reference::TurnStart,
            &self.progress,
        );
        self.take_prompt(&second, Some(waited.note()));
        say("Kept the old names as aliases in lib.typ.");
    }

    fn seed_noted_for_probe(self: &Rc<Self>) {
        use agent_client_protocol::v1::schema::ContentChunk;
        let user = |text: &str| {
            self.render_update(SessionUpdate::UserMessageChunk(ContentChunk::new(
                ContentBlock::Text(TextContent::new(text)),
            )));
        };
        let say = |text: &str| {
            self.render_update(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                ContentBlock::Text(TextContent::new(text)),
            )));
            self.finalize_stream();
        };
        user("Move the session cache out of the request path.");
        say("Moving the cache next; the request path reads it in three places.");
        let note = taste_core::queued::note(
            std::time::Duration::from_secs(192),
            &taste_core::queued::Reference::Message(
                "Moving the cache next; the request path reads it in three places.".into(),
            ),
            4,
        );
        user(&note);
        user("Look at the failing tests first.");
        // A second message that waited behind the same turn, which went out
        // in the same prompt (`taste_acp`'s `join_waiting`): one replayed
        // message, two cards.
        user(&taste_core::queued::note(
            std::time::Duration::from_secs(47),
            &taste_core::queued::Reference::Step("Read the output of task test".into()),
            1,
        ));
        user("And keep the old cache behind a flag until they pass.");
        say("Looking at the tests first: two fail on the cache's warm-up.");
    }

    fn seed_acts_for_probe(self: &Rc<Self>) {
        use agent_client_protocol::v1::schema::{ContentChunk, ToolCall};
        use serde_json::json;
        let say = |text: &str| {
            self.render_update(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                ContentBlock::Text(TextContent::new(text)),
            )));
        };
        let act = |id: &str, tool: &str, input: serde_json::Value, output: serde_json::Value| {
            let mut call = ToolCall::new(id.to_string(), format!("mcp__taste-ide__{tool}"));
            call.kind = ToolKind::Other;
            call.status = ToolCallStatus::Completed;
            call.raw_input = Some(input);
            call.raw_output = Some(output);
            self.render_update(SessionUpdate::ToolCall(call));
        };
        self.render_update(SessionUpdate::UserMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(
                "Give the payments client spike its own environment, with its own Postgres. \
                 And is the cache work ready to land?",
            )),
        )));
        say("Making a separate environment for the spike, as you asked.\n\n");
        act(
            "act-created",
            "environment_create",
            json!({"name": "payments spike", "task": "Try the new payments client against a Postgres of its own.",
                   "agent": "claude-code", "model": "opus[1m]"}),
            json!({"env": "e-k7m2qx", "chat": "e-k7m2qx", "name": "payments spike", "agent": "Claude Code",
                   "model": "opus[1m]", "held": true}),
        );
        say(
            "Now the cache work in e-4fq2nd. Its branch is two commits over yours and the tests \
             pass in its container, so I merged it.\n\n",
        );
        act(
            "act-merged",
            "review_merge",
            json!({"environment": "e-4fq2nd"}),
            json!({"environment": "e-4fq2nd", "branch": "agents/e-4fq2nd", "target": "main",
                   "merged": true, "behind": 0}),
        );
        say(
            "e-9vd3tp's branch has fallen behind yours, so I told its agent what to do, and \
             took down e-2bx8wr, which you said to drop.\n\n",
        );
        act(
            "act-not-merged",
            "review_merge",
            json!({"environment": "e-9vd3tp"}),
            json!({"environment": "e-9vd3tp", "branch": "agents/e-9vd3tp", "target": "main",
                   "merged": false, "behind": 3}),
        );
        act(
            "act-prompted",
            "chat_send",
            json!({"chat": "e-9vd3tp", "text": "main moved past your branch: update_from_main, rebase onto origin/main, rerun the tests, and publish."}),
            json!({"chat": "e-9vd3tp", "queued": false}),
        );
        act(
            "act-destroyed",
            "environment_destroy",
            json!({"environment": "e-2bx8wr"}),
            json!({"environment": "e-2bx8wr", "destroyed": true}),
        );
        act(
            "act-migrated",
            "environment_reinstantiate",
            json!({"environment": "e-9vd3tp"}),
            json!({"state": "moving"}),
        );
        say(
            "**e-k7m2qx** is starting under Claude Code on opus[1m]; the cache work is in \
             `main` and waits for your push.",
        );
        self.finalize_stream();
        // A one-line prompt, for the card's copy button: right-aligned,
        // and centred on its one line (David, 2026-09-16: "The copy button
        // should always be right-aligned. In a single-line row, it should
        // be equidistant between the top and bottom").
        self.render_update(SessionUpdate::UserMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new("Let's go")),
        )));
        // A prompt's chunks become a card when something follows them;
        // here nothing does, so the card is closed by hand.
        self.finalize_stream();
    }

    /// TASTE_PROBE_CHECK only: sample text in the composer, so a headless
    /// screenshot shows its text colors and not just an empty box.
    #[doc(hidden)]
    /// Probe harness: a transcript with one of everything, so a headless
    /// screenshot exercises the REAL surfaces rather than an empty list.
    ///
    /// It still replays the sequence that used to leave a stale checklist
    /// under a fresh prompt — plan, prompt, the SAME plan again — so
    /// `ide_widget_geometry` on "chat" can be counted for "plan-card" (one
    /// card, not two). Everything after that exists to be looked at: a
    /// finished thought, streamed markdown, a diff card, a shell card whose
    /// output carries ANSI, an in-flight card, a failed card, the permission
    /// banner and a pair of composer chips.
    /// TASTE_PROBE_CHECK only: write a short conversation into this
    /// machine's chat stash and then replay it.
    ///
    /// Seeded the long way round — written to the stash, then read back
    /// through [`ChatPane::replay_stash`] — because the point of the shot is
    /// that path: the notice, and the transcript under it. Setting the rows
    /// directly would photograph a state the code cannot actually reach.
    #[doc(hidden)]
    fn seed_stash_for_probe(self: &Rc<Self>) {
        use agent_client_protocol::v1::schema::ContentChunk;
        let archive = self.chat_archive();
        let said = |text: &str, user: bool| {
            let chunk = ContentChunk::new(ContentBlock::Text(TextContent::new(text)));
            let update = if user {
                SessionUpdate::UserMessageChunk(chunk)
            } else {
                SessionUpdate::AgentMessageChunk(chunk)
            };
            serde_json::to_value(update).unwrap_or_default()
        };
        let _ = archive.append_all(
            &self.environment,
            vec![
                said("Where did the port probe end up reading from?", true),
                said(
                    "The container's own listener table, over one exec. The published \
                     port answers whether or not anything is behind it, so dialling it \
                     could never have told us.\n",
                    false,
                ),
                said("And the loopback case?", true),
                said(
                    "That is the third state: something is listening, but on the \
                     container's own `127.0.0.1`, which the forwarded port cannot reach.\n",
                    false,
                ),
                said("Does the tree row say that too?", true),
                said(
                    "It wears the short word — `loopback only` — and an amber dot, \
                     because the row has an address after it and a narrow pane around \
                     it. The tab's header says the same state at length.\n",
                    false,
                ),
                said("What happens when nothing is listening at all?", true),
                said(
                    "The dot goes grey and the page says so. Before this, that case \
                     and a healthy port were the same answer, because the question was \
                     being put to podman's forwarder rather than to the container.\n",
                    false,
                ),
                said("Good. And the error page?", true),
                said(
                    "It names the cause instead of repeating WebKit's word for a \
                     reset, and redraws when the probe lands — which is usually after \
                     the page is already up.\n",
                    false,
                ),
            ],
        );
        self.replay_stash();
    }

    /// TASTE_PROBE_CHECK only: `TASTE_PROBE_CHAT=trimmed`. The stash is
    /// written, then cut by the archive's own trim just past an answer's
    /// first chunk, and replayed as a restore replays it.
    #[doc(hidden)]
    fn seed_trimmed_for_probe(self: &Rc<Self>) {
        use agent_client_protocol::v1::schema::ContentChunk;
        let archive = self.chat_archive();
        let said = |text: &str, user: bool| {
            let chunk = ContentChunk::new(ContentBlock::Text(TextContent::new(text)));
            let update = if user {
                SessionUpdate::UserMessageChunk(chunk)
            } else {
                SessionUpdate::AgentMessageChunk(chunk)
            };
            serde_json::to_value(update).unwrap_or_default()
        };
        let kept = vec![
            said(
                "    while let Some(job) = queue.pop() {\n        if job.cancelled() {\n            \
                 continue;\n        }\n",
                false,
            ),
            said(
                "        job.run();\n    }\n}\n```\n\nThe guard now runs before the job is \
                 taken, so a cancelled job is never started.\n\n```sh\ncargo test -p queue\n```\n",
                false,
            ),
            said("Good. And the docs?", true),
            said("Updated in the same commit.\n", false),
        ];
        let suffix: usize = kept
            .iter()
            .map(|update| {
                // Stamped as the archive stamps it: the line's length is
                // what is measured, and a stamp is ten digits either way.
                let at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                let record = taste_core::chatarchive::ArchivedUpdate {
                    at,
                    seq: None,
                    epoch: None,
                    update: update.clone(),
                };
                serde_json::to_string(&record).map_or(0, |line| line.len() + 1)
            })
            .sum();
        let mut records = vec![
            said("Move the cancellation guard up in drain().", true),
            said(
                "Here is the whole loop, with the guard moved up:\n\n```rust\nfn drain(queue: \
                 &mut Queue) {\n",
                false,
            ),
        ];
        records.extend(kept);
        let env = self.environment.clone();
        let _ = archive.mark_session(&env, "probe");
        let _ = archive.append_all(&env, records);
        // The kept lines' bytes and one more: the cut lands on the newline
        // before them, as a cap's cut lands on some newline.
        let _ = archive.trim_for_probe(&env, suffix as u64 + 1);
        self.replay_stash();
    }

    /// TASTE_PROBE_CHECK only: `TASTE_PROBE_CHAT=task`.
    #[doc(hidden)]
    fn seed_task_notifications_for_probe(self: &Rc<Self>) {
        use agent_client_protocol::v1::schema::ContentChunk;
        let user = |text: &str| {
            SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new(text),
            )))
        };
        let agent = |text: &str| {
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new(text),
            )))
        };
        self.render_update(user(
            "Security review: enrollment. Have two agents read the WIT and OIDC \
             brokers and the enrollment service in parallel.",
        ));
        self.render_update(agent(
            "Started two background reviewers; I will read their reports as they land.",
        ));
        self.render_update(user(
            "<task-notification>\n\
             <task-id>a54396ae446d6860c</task-id>\n\
             <tool-use-id>toolu_01GHppHQNWZE4UtGrr1HdWKZ</tool-use-id>\n\
             <output-file>/tmp/claude-1000/tasks/a54396ae446d6860c.output</output-file>\n\
             <status>completed</status>\n\
             <summary>Agent \"Review WIT and OIDC brokers\" finished</summary>\n\
             <result>## Findings\n\n\
             1. **The OIDC broker accepts an unsigned `id_token`** when the issuer's \
             JWKS fetch times out (`brokers/oidc/verify.rs:88`).\n\
             2. The WIT broker logs the bearer token at debug level.\n\n\
             ## Not a finding\n\n\
             - Audience checks are present on both paths.</result>\n\
             <usage><total_tokens>51200</total_tokens></usage>\n\
             </task-notification>\n\
             Full transcript available at: /tmp/claude-1000/tasks/a54396ae446d6860c.output",
        ));
        self.render_update(agent(
            "The broker review is in: one real finding (an unsigned `id_token` \
             accepted on a JWKS timeout) and one logging leak.",
        ));
        self.render_update(user(
            "<task-notification>\n\
             <task-id>b81c02f9e7d4a5310</task-id>\n\
             <status>failed</status>\n\
             <summary>Agent \"Review the enrollment service\" failed</summary>\n\
             </task-notification>",
        ));
        // What would end it is the agent's next word, which a probe has
        // not got.
        self.finalize_stream();
    }

    /// TASTE_PROBE_CHECK only: `TASTE_PROBE_CHAT=loading`, `loading-sent`,
    /// and `loading-kept`. The phase is posed — a probe's machine brings
    /// up no container and spawns no agent — and everything else is drawn
    /// as the running app draws it from that phase (`sync_loading`).
    #[doc(hidden)]
    fn seed_loading_for_probe(self: &Rc<Self>, variant: &str) {
        use agent_client_protocol::v1::schema::ContentChunk;
        let phase = match std::env::var("TASTE_PROBE_LOADING").as_deref() {
            Ok("vm") => Loading::Preparing("bringing up the workspace's VM".into()),
            Ok("hosting") => Loading::Hosting,
            Ok("paused") => Loading::Paused,
            Ok("agent") => Loading::Agent { in_container: true },
            Ok("conversation") => Loading::Conversation,
            Ok("reattaching") => Loading::Reattaching,
            Ok("container") => Loading::StartingContainer,
            _ if variant == "loading-kept" => Loading::Conversation,
            _ => Loading::StartingContainer,
        };
        *self.probe_loading.borrow_mut() = Some(phase);
        match variant {
            // A message sent while the container comes up: its card, held,
            // and the line above the composer saying when it goes — the
            // `starting` pose's line, which this one stands beside.
            "loading-sent" => {
                let environment = self.environment.to_string();
                self.show_prompt(
                    &new_prompt_id(),
                    "Run the migration tests once the container is up.",
                    &[],
                    model::Delivery::Held(holding_label(&environment, true)),
                );
                self.revive_label.set_label(&format!(
                    "{environment} is starting — your message sends when it is up"
                ));
                self.revive_bar.set_reveal_child(true);
            }
            // The conversation a reconnect keeps on screen until the
            // replay replaces it (`clear_on_replay`).
            "loading-kept" => {
                self.render_update(SessionUpdate::UserMessageChunk(ContentChunk::new(
                    ContentBlock::Text(TextContent::new(
                        "Why does the Dirty filter lose its place on refresh?",
                    )),
                )));
                self.render_update(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                    ContentBlock::Text(TextContent::new(
                        "The refresh rebuilds the list model from scratch, so the selection \
                         and the scroll offset go with the old one. Keeping the model and \
                         splicing the changed rows in would hold both.",
                    )),
                )));
                self.finalize_stream();
            }
            _ => {}
        }
        self.sync_loading();
    }

    /// TASTE_PROBE_CHECK only: `TASTE_PROBE_CHAT=returned`,
    /// `returned-ask`, and `returned-answered`. What the keeper kept is
    /// taken as the returning window takes it (`take_kept`), from entries
    /// as its queue holds them (`probe_kept_entries`); the turn the host
    /// still runs is followed as `SessionEvent::TurnRunning` follows it.
    #[doc(hidden)]
    fn seed_returned_for_probe(self: &Rc<Self>, variant: &str) {
        use agent_client_protocol::v1::schema::{ContentChunk, ToolCall, ToolCallStatus, ToolKind};
        self.send_for_probe("Run the whole suite and fix what fails, then tidy the build.");
        let mut call = ToolCall::new("probe-suite", "cargo test --workspace");
        call.kind = ToolKind::Execute;
        call.status = ToolCallStatus::Completed;
        self.render_update(SessionUpdate::ToolCall(call));
        self.render_update(SessionUpdate::AgentMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(
                "Two failures, both in the parser's error spans. Fixed; the suite passes.",
            )),
        )));
        self.finalize_stream();
        self.settle_running_steps();
        let running = variant == "returned";
        if running {
            let mut call = ToolCall::new("probe-build", "cargo build --release");
            call.kind = ToolKind::Execute;
            call.status = ToolCallStatus::InProgress;
            self.render_update(SessionUpdate::ToolCall(call));
        }
        self.take_kept(probe_kept_entries(), Rc::new(|_| {}));
        if running {
            // Followed from before this window came: its prompt reached the
            // host 25 minutes ago.
            let since = launched_ms().saturating_sub(25 * 60 * 1000);
            self.stop_button.set_visible(true);
            self.set_busy(true);
            self.away_turn.set(Some(since));
            *self.activity.borrow_mut() = self.idle_activity();
            self.draw_activity_line();
            return;
        }
        match variant {
            "returned-ask" => self.answer_kept(2),
            "returned-answered" => {
                self.answer_kept(1);
                self.answer_kept(2);
                self.answer_card_for_probe(&[1], None);
            }
            _ => {}
        }
    }

    /// TASTE_PROBE_CHECK only: `TASTE_PROBE_CHAT=parked`. A finished turn,
    /// then what the chat says once the container stopped — the note the
    /// connection's close writes (`CONTAINER_STOPPED_NOTE`) and the line
    /// `sync_revive_bar` draws for a stopped environment, posed since a
    /// probe's environment has no supervisor to be stopped.
    #[doc(hidden)]
    fn seed_parked_for_probe(self: &Rc<Self>) {
        use agent_client_protocol::v1::schema::ContentChunk;
        self.render_update(SessionUpdate::UserMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new("That covers it. Publish it.")),
        )));
        self.render_update(SessionUpdate::AgentMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(
                "Published to agents/i-0007: the composer keeps a half-typed \
                 follow-up per environment now, and the switch test covers it.",
            )),
        )));
        self.finalize_stream();
        self.note(CONTAINER_STOPPED_NOTE);
        self.revive_label.set_label(&format!(
            "{} is stopped — sending will start it",
            self.environment
        ));
        self.revive_bar.set_reveal_child(true);
    }

    pub fn seed_transcript_for_probe(self: &Rc<Self>) {
        // `TASTE_PROBE_CHAT=empty` leaves the transcript alone, so the other
        // face of the pane — the empty page, and the composer wearing the
        // focus ring — can be looked at too.
        if std::env::var("TASTE_PROBE_CHAT").as_deref() == Ok("empty") {
            self.entry.buffer().set_text("");
            let entry = self.entry.clone();
            glib::idle_add_local_once(move || {
                entry.grab_focus();
            });
            return;
        }
        // `TASTE_PROBE_CHAT=loading` is a chat whose agent is on its way:
        // the loading page, in the phase `TASTE_PROBE_LOADING` names.
        // `loading-sent` adds a message sent while waiting, and
        // `loading-kept` a conversation still on screen while its agent
        // comes back, where the phase is the working line's.
        let chat = std::env::var("TASTE_PROBE_CHAT").unwrap_or_default();
        if matches!(chat.as_str(), "loading" | "loading-sent" | "loading-kept") {
            self.seed_loading_for_probe(&chat);
            return;
        }
        // `TASTE_PROBE_CHAT=returned` is a chat whose agent worked on while
        // no IDE was attached, as the returning window shows it: the
        // stretch's note, the kept requests' cards, and the turn still
        // running since then; `returned-ask` a kept question asked again on
        // the card, `returned-answered` a kept permission allowed and a kept
        // question answered, each now a prompt.
        if chat.starts_with("returned") {
            self.seed_returned_for_probe(&chat);
            return;
        }
        // `TASTE_PROBE_CHAT=parked` is an environment's chat after its
        // container stopped under its agent: the note saying so, and the
        // line above the composer saying what a send does. Nothing tries to
        // spawn the agent again.
        if chat == "parked" {
            self.seed_parked_for_probe();
            return;
        }
        // `TASTE_PROBE_CHAT=acts` is the coordinator's transcript: the
        // major things it does, each as the card the user sees it by.
        if std::env::var("TASTE_PROBE_CHAT").as_deref() == Ok("acts") {
            self.seed_acts_for_probe();
            return;
        }
        // `TASTE_PROBE_CHAT=reseat` is a prompt sent mid-turn and taken
        // after it: the marker left where it was typed, between two steps
        // the rail runs through, and the prompt seated below the turn.
        if std::env::var("TASTE_PROBE_CHAT").as_deref() == Ok("reseat") {
            self.seed_reseat_for_probe();
            return;
        }
        // `TASTE_PROBE_CHAT=noted` is a message that waited behind a turn,
        // as a replay reads it back: the note it went out after
        // (`taste_core::queued`) drawn as its card's badge, not as words.
        if std::env::var("TASTE_PROBE_CHAT").as_deref() == Ok("noted") {
            self.seed_noted_for_probe();
            return;
        }
        // `TASTE_PROBE_CHAT=stash` is the conversation this machine kept
        // for an environment whose agent has none — the state a workspace
        // lands in when it is restored from its archive.
        if std::env::var("TASTE_PROBE_CHAT").as_deref() == Ok("stash") {
            self.seed_stash_for_probe();
            return;
        }
        // `TASTE_PROBE_CHAT=trimmed` is a stash the cap cut inside an
        // answer, inside its code block: the answer drawn saying its start
        // went, and that block's copy refusing.
        if std::env::var("TASTE_PROBE_CHAT").as_deref() == Ok("trimmed") {
            self.seed_trimmed_for_probe();
            return;
        }
        // `TASTE_PROBE_CHAT=history` is a long conversation drawn from its
        // record and read from the bottom to the top and back
        // (`probe_history`).
        if std::env::var("TASTE_PROBE_CHAT").as_deref() == Ok("history") {
            self.probe_history();
            return;
        }
        // `TASTE_PROBE_CHAT=kept`: a stash (`TASTE_PROBE_HISTORY_FILE`)
        // written to this chat's archive and its last session drawn as a
        // resume draws it (`draw_kept_history`), `Ready`'s hold included.
        if std::env::var("TASTE_PROBE_CHAT").as_deref() == Ok("kept") {
            self.probe_kept();
            return;
        }
        // `TASTE_PROBE_CHAT=roundtrip` lives a conversation, makes its
        // record into rows as a restore does, and compares
        // (`probe_roundtrip`).
        if std::env::var("TASTE_PROBE_CHAT").as_deref() == Ok("roundtrip") {
            self.probe_roundtrip();
            return;
        }
        // `TASTE_PROBE_CHAT=subagent-busy` is a background subagent at
        // work, and the user talking to the agent meanwhile.
        if let Ok(variant) = std::env::var("TASTE_PROBE_CHAT") {
            if variant.starts_with("subagent-busy") {
                self.seed_subagent_busy_for_probe(&variant);
                return;
            }
        }
        // `TASTE_PROBE_CHAT=subagents` is a turn that started three: the
        // Subagents tab open over them (`agents_tab`), `subagents-detail`
        // with the running one's page, `subagents-empty` over none.
        if let Ok(variant) = std::env::var("TASTE_PROBE_CHAT") {
            if variant.starts_with("subagents") {
                self.seed_subagents_for_probe(&variant);
                return;
            }
        }
        // `TASTE_PROBE_CHAT=task` is a turn that two background subagents
        // report back into: one finished with a report, one failed.
        if std::env::var("TASTE_PROBE_CHAT").as_deref() == Ok("task") {
            self.seed_task_notifications_for_probe();
            return;
        }
        if std::env::var("TASTE_PROBE_SCROLL").is_ok() {
            self.seed_scroll_bench_for_probe();
            return;
        }
        use agent_client_protocol::v1::schema::{
            Content, ContentChunk, Plan, PlanEntry, PlanEntryPriority, PlanEntryStatus, ToolCall,
            ToolCallUpdate, ToolCallUpdateFields, ToolKind,
        };
        let plan = || {
            Plan::new(vec![
                PlanEntry::new(
                    "Reproduce the scroll reset in the Dirty filter",
                    PlanEntryPriority::Medium,
                    PlanEntryStatus::Completed,
                ),
                PlanEntry::new(
                    "Keep the adjustment across the row rebuild",
                    PlanEntryPriority::High,
                    PlanEntryStatus::InProgress,
                ),
            ])
        };
        self.render_update(SessionUpdate::Plan(plan()));
        // `quoted`: a prompt that quotes, as a reply to an answer is
        // written — its `>` lines drawn as a quote (`prompt_blocks`).
        let quoted = std::env::var("TASTE_PROBE_CHAT").as_deref() == Ok("quoted");
        self.render_update(SessionUpdate::UserMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(if quoted {
                "> Clear error states: for example, if a charger refuses the \
                 connection, the app explains that it has to be added to your \
                 account.\n\
                 \n\
                 How does this work? Does the vendor sign something passed to the \
                 charger?\n\
                 \n\
                 > > nested, as a quote of a quote\n\
                 > and back out"
            } else {
                "The Dirty filter jumps back to the top every time git status \
                 refreshes. Keep the scroll position across the rebuild. Repro in \
                 /var/home/straussd/.local/state/taste-ide/environments/799fd7acd369bf5c/i-0001/repo/crates/taste-app/src/filetree.rs\n\
                 \n\
                 The log while it happens:\n\
                 filetree: refresh_status: 201 entries\n\
                 filetree: rebuild rows (dirty filter)\n\
                 filetree: adjustment reset 0.0 (was 1840.0)\n\
                 filetree: refresh_status: 201 entries\n\
                 filetree: rebuild rows (dirty filter)\n\
                 filetree: adjustment reset 0.0 (was 1840.0)\n\
                 filetree: refresh_status: 202 entries"
            })),
        )));
        // The agent restating its plan as it picks up the prompt: no news,
        // so nothing new on screen.
        self.render_update(SessionUpdate::Plan(plan()));

        // A thought, then something else — which is what closes it, and so
        // what turns "Thinking…" into a duration.
        self.render_update(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(
                "The row model is rebuilt on every status refresh, so the \
                 adjustment is reset before the new rows are bound.",
            )),
        )));
        for chunk in [
            "Reproduced it. `refresh_status` rebuilds the row model, and the \
             `ListView` drops its adjustment when the factory is reset.\n\n",
            "So the offset has to be **read before** the rebuild and restored \
             *after* the rows bind — restoring it inline lands while the list \
             is still empty and does nothing.\n\n",
            "- `keep_scroll` wraps the rebuild\n\
             - the offset is restored on the next idle tick\n",
        ] {
            self.render_update(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                ContentBlock::Text(TextContent::new(chunk)),
            )));
        }

        // A shell call whose output carries ANSI — the case a plain wrapped
        // label rendered as literal escape bytes.
        // The adapter's own shell tool, as it reports one (a real session's
        // updates, the command and its output aside): a terminal in the
        // content, the output in `_meta.terminal_output`, the exit in
        // `_meta.terminal_exit`. This fixture once carried the output as a
        // text block, which the adapter never sends, and so no shot showed
        // the OUT that every real one lacked (2026-10-11).
        let terminal = serde_json::json!([{ "type": "terminal", "terminalId": "probe-shell" }]);
        for update in [
            serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": "probe-shell",
                "title": PROBE_SHELL_COMMAND, "kind": "execute", "content": terminal,
                "rawInput": { "command": PROBE_SHELL_COMMAND },
                "_meta": { "claudeCode": { "toolName": "Bash" },
                           "terminal_info": { "terminal_id": "probe-shell" } },
            }),
            serde_json::json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "probe-shell",
                "_meta": { "terminal_output": { "terminal_id": "probe-shell",
                                                "data": PROBE_SHELL_OUTPUT } },
            }),
            serde_json::json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "probe-shell",
                "status": "completed", "content": terminal,
                "_meta": { "claudeCode": { "toolName": "Bash" },
                           "terminal_exit": { "terminal_id": "probe-shell",
                                              "exit_code": 0, "signal": null } },
            }),
        ] {
            match serde_json::from_value::<SessionUpdate>(update) {
                Ok(update) => self.render_update(update),
                Err(e) => tracing::warn!("probe: the shell fixture did not parse: {e}"),
            }
        }
        self.expand_tool_card_for_probe("probe-shell");

        // An edit call carrying a diff — the syntax-highlighting surface.
        let mut edit = ToolCall::new("probe-edit", "Edit crates/taste-app/src/filetree.rs");
        edit.kind = ToolKind::Edit;
        edit.status = ToolCallStatus::Completed;
        let diff = probe_edit_diff();
        edit.content = vec![ToolCallContent::Diff(diff)];
        self.render_update(SessionUpdate::ToolCall(edit));
        self.expand_tool_card_for_probe("probe-edit");

        // In flight, and failed: the two states a glance has to tell apart.
        let mut running = ToolCall::new("probe-running", "Read crates/taste-app/src/filetree.rs");
        running.kind = ToolKind::Read;
        running.status = ToolCallStatus::InProgress;
        self.render_update(SessionUpdate::ToolCall(running));
        // A COMMAND in flight, which is the step that wears the Kill. The
        // roster entry is what makes that button live (`running_shell`), so
        // the probe registers one exactly as `ide_exec` does — the whole
        // rendering path rather than a mock of it.
        let sink = self.workspace.shells.register(
            self.environment.clone(),
            taste_core::ShellKind::Agent,
            PROBE_RUNNING_COMMAND,
            // Killable, so the control renders enabled: what the probe is
            // for is seeing it, not pressing it.
            Some(std::sync::Arc::new(|| {})),
        );
        sink.push(PROBE_RUNNING_OUTPUT.as_bytes());
        let mut shelling = ToolCall::new("probe-shelling", PROBE_RUNNING_COMMAND);
        shelling.kind = ToolKind::Execute;
        shelling.status = ToolCallStatus::InProgress;
        shelling.content = vec![ToolCallContent::Content(Content::new(ContentBlock::Text(
            TextContent::new(PROBE_RUNNING_OUTPUT),
        )))];
        self.render_update(SessionUpdate::ToolCall(shelling));
        // One of the IDE's own MCP tools, dressed the way an adapter dresses
        // it: the card has to read as English rather than as
        // `mcp__taste-ide__ide_search` (`tool_headline`).
        let mut searched = ToolCall::new("probe-mcp", "mcp__taste-ide__ide_search");
        searched.kind = ToolKind::Search;
        searched.status = ToolCallStatus::Completed;
        searched.raw_input = Some(serde_json::json!({"query": "gauge"}));
        self.render_update(SessionUpdate::ToolCall(searched));
        // `ide_exec` in the shape it actually arrives: an MCP tool call, so
        // no adapter has a kind to type it with, and the card keeps its
        // constructed `ToolKind::Other` — the case five consecutive real
        // calls fell through to a bare "1 line" caption instead of the
        // IN/OUT block (i-0017). `IN` reads the command and args from
        // `raw_input`, never the result's wrapped `podman exec …` string.
        let mut exec = ToolCall::new("probe-ide-exec", "ide_exec");
        exec.kind = ToolKind::Other;
        exec.status = ToolCallStatus::Completed;
        exec.raw_input = Some(serde_json::json!({
            "command": "cargo",
            "args": ["test", "-p", "taste-app", "chat"],
        }));
        // The answer as the tool really gives it — JSON for the agent, the
        // `podman exec` wrapper in it — since a plain-text fixture is how a
        // card that showed that JSON as its OUT got past every shot.
        exec.content = vec![ToolCallContent::Content(Content::new(ContentBlock::Text(
            TextContent::new(
                serde_json::json!({
                    "command": "podman -c taste-vm exec --workdir /workspace taste-primary \
                                sh -c 'cargo test -p taste-app chat'",
                    "exit_code": 0,
                    "stdout": "running 214 tests\ntest result: ok. 214 passed; 0 failed; 0 ignored\n",
                    "stderr": "   Compiling taste-app v0.1.0\n    Finished `test` profile in 41.2s\n",
                    "output_truncated": false,
                    "failure": null,
                })
                .to_string(),
            ),
        )))];
        self.render_update(SessionUpdate::ToolCall(exec));
        self.expand_tool_card_for_probe("probe-ide-exec");
        // Honest about the design: an agent has no push target, so this is
        // what reaching for one looks like from inside the transcript.
        let mut failed = ToolCall::new("probe-failed", "git push origin agents/i-0007");
        failed.kind = ToolKind::Execute;
        failed.status = ToolCallStatus::Failed;
        self.render_update(SessionUpdate::ToolCall(failed));
        // And an update that restates content already shown: the card must
        // not grow a second copy of it.
        self.render_update(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            "probe-shell",
            ToolCallUpdateFields::new(),
        )));

        // A turn in flight, and the question it stopped on. Which question
        // depends on the variant: `TASTE_PROBE_CHAT=permission` asks about a
        // command, `permission-edit` about a file (with the diff on the
        // card), `permission-standing` about one of the IDE's own reads —
        // the complaint's own call, and the one whose answer the project
        // keeps — `standing` asks nothing and shows the answers already
        // kept, and `busy` asks nothing at all, which is the shot the
        // working line is in, since it steps aside for a card.
        self.stop_button.set_visible(true);
        self.set_busy(true);
        // `TASTE_PROBE_HOLD=0.65`: Stop held that far towards dropping
        // what waits behind the turn too, its ring in the icon's place.
        if let Some(progress) = std::env::var("TASTE_PROBE_HOLD")
            .ok()
            .and_then(|value| value.parse::<f64>().ok())
        {
            if let Some(hold) = self.stop_hold.borrow().as_ref() {
                hold.pose_for_probe(progress);
            }
        }
        // `TASTE_PROBE_THOUGHT=open`: the thought opened, as a
        // click opens it — its expander is the row's own, not the
        // model's, so it is opened in the drawn rows. The opened
        // thought once stood a screen tall (`rows::thought_body`).
        if std::env::var("TASTE_PROBE_THOUGHT").as_deref() == Ok("open") {
            let list = self.list.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(1500), move || {
                fn open_all(widget: &gtk::Widget) {
                    if let Some(expander) = widget.downcast_ref::<gtk::Expander>() {
                        expander.set_expanded(true);
                    }
                    let mut child = widget.first_child();
                    while let Some(next) = child {
                        open_all(&next);
                        child = next.next_sibling();
                    }
                }
                open_all(list.upcast_ref());
            });
        }
        match std::env::var("TASTE_PROBE_CHAT").as_deref() {
            Ok("busy") => self.set_activity("cargo test -p taste-app filetree"),
            // `background`: a command the agent moved to the background —
            // its call finished at once, the command runs on, printing —
            // which the agent says it can stop, so its step wears Stop
            // (`TERMINAL_CANCEL_META`, the ACP v2 bridge's). The roster row
            // is registered as `AgentOwnedTerminals` leaves one: named by
            // the call, with a control.
            Ok("background") => {
                self.set_activity("waiting on the deploy");
                let call = "probe-background";
                let sink = self.workspace.shells.register(
                    self.environment.clone(),
                    taste_core::ShellKind::Agent,
                    "Terminal",
                    Some(std::sync::Arc::new(|| {})),
                );
                sink.name(call);
                for update in [
                    serde_json::json!({
                        "sessionUpdate": "tool_call", "toolCallId": call,
                        "title": PROBE_BACKGROUND_COMMAND, "kind": "execute", "status": "completed",
                        "content": [{"type": "terminal", "terminalId": call}],
                        "_meta": { "claudeCode": { "toolName": "Bash" },
                                   "terminal_info": { "terminal_id": call } },
                    }),
                    serde_json::json!({
                        "sessionUpdate": "tool_call_update", "toolCallId": call,
                        "_meta": { "claudeCode": { "toolName": "Bash" },
                                   taste_core::agent_host::TERMINAL_CANCEL_META: { "terminal_id": call },
                                   "terminal_output": { "terminal_id": call,
                                       "data": "Command running in background with ID: b7c41e09.\n\
                                                staging: rolling out web (2 of 6)\n" } },
                    }),
                ] {
                    match serde_json::from_value::<SessionUpdate>(update) {
                        Ok(update) => self.render_update(update),
                        Err(e) => {
                            tracing::warn!("probe: the background fixture did not parse: {e}")
                        }
                    }
                }
            }
            // `queued`: the same turn, with a message sent during it waiting
            // behind it — its badge, and fast-forward and stop at the badge's end
            // (`taste_core::nudge`).
            Ok("queued") => {
                self.set_activity("cargo test -p taste-app filetree");
                self.show_prompt(
                    &new_prompt_id(),
                    "Look at the failing tests before the docs.",
                    &[],
                    model::Delivery::Queued,
                );
                self.offer_nudge();
            }
            // `steered`: the same turn, with a message sent during it taken
            // INTO the turn, as an agent that steers takes one: no badge, the
            // agent's answer to it under it, and Send rather than Queue.
            Ok("steered") => {
                use agent_client_protocol::v1::schema::ContentChunk;
                self.steering_posed.set(true);
                self.set_busy(true);
                let id = new_prompt_id();
                self.show_prompt(
                    &id,
                    "Look at the failing tests before the docs.",
                    &[],
                    model::Delivery::Sent,
                );
                self.deliver(&id, model::Delivery::WithinTurn);
                self.render_update(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                    ContentBlock::Text(TextContent::new(
                        "Understood: the failing tests first, then the docs.",
                    )),
                )));
                self.finalize_stream();
                self.set_activity("cargo test -p taste-app filetree");
            }
            // `refused`: a message the agent would not take, kept where it
            // was sent with what the agent said under it.
            Ok("refused") => {
                let id = new_prompt_id();
                self.show_prompt(
                    &id,
                    "Force-push the cleaned history over main.",
                    &[],
                    model::Delivery::Sent,
                );
                self.deliver(
                    &id,
                    model::Delivery::Refused(
                        "Invalid request: the prompt is longer than the context window".into(),
                    ),
                );
            }
            // `quiet`: the same turn, silent for over a minute — the line
            // the user reads while a model's machine is asleep, before
            // the proxy gives up on the stream. The clock is posed, not
            // waited for.
            Ok("quiet") => {
                self.set_activity("cargo test -p taste-app filetree");
                self.last_word.set(Some(
                    std::time::Instant::now() - std::time::Duration::from_secs(75),
                ));
                self.draw_activity_line();
            }
            // `stopped`: the same turn, stopped by the user — the steps it
            // left running settled, as the end of a turn settles them.
            // `starting`: the line above the composer while the chat's
            // environment comes up, with a message waiting on it — the
            // longest thing it says.
            Ok("starting") => {
                self.revive_label.set_label(&format!(
                    "{} is starting — your message sends when it is up",
                    self.environment
                ));
                self.revive_bar.set_reveal_child(true);
            }
            // `replies`: the turn over on a question, the agent's suggested
            // answers under it as buttons (`suggest_replies`). `restored`:
            // the same conversation as a restore replays it, where the
            // buttons come back from the call's input rather than the
            // IDE's event. `answered`: the same turn with the second reply
            // picked on the card and sent, the step that offered them
            // keeping every option and the pick.
            Ok(variant @ ("replies" | "restored" | "answered")) => {
                let restored = variant == "restored";
                let answered = variant == "answered";
                // As an agent offers them: a label alone, and labels with
                // what choosing them does, which draw lighter under them.
                let offered_input = serde_json::json!({ "replies": [
                    "File it",
                    {
                        "label": "Change the title first",
                        "description": "Retitle it after the template, then file it."
                    },
                    {
                        "label": "Move all six into the template",
                        "description": "Every piece the list names, in one commit to the template repository."
                    }
                ]});
                let offers = taste_core::Reply::offered(&offered_input);
                // `restored` goes the way a restore does: the conversation
                // as records, drawn from them (`draw_history`).
                let mut records: Vec<serde_json::Value> = Vec::new();
                let mut emit = |pane: &Rc<Self>, update: SessionUpdate| {
                    if restored {
                        records.push(serde_json::to_value(&update).unwrap_or_default());
                    } else {
                        pane.render_update(update);
                    }
                };
                if restored {
                    emit(
                        self,
                        SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text(
                            TextContent::new("Which of the deck's pieces belong in the template?"),
                        ))),
                    );
                }
                // The answer, long enough to clip, with the list the
                // replies choose from in its tail; then the call that
                // offers them, then the question in a line of its own —
                // which once left the answer clipped above the buttons
                // (2026-10-05: "Which 'all six'?").
                let mut answer = String::from(
                    "Both commits are in. Neither is pushed.\n\n## What to move into the \
                     template\n\nRoughly in order of value:\n\n",
                );
                for (n, item) in [
                    "The diagram helpers: node icons, chevron loops, staircase labels",
                    "The face crops for the people slides",
                    "The title slide's leading",
                    "The speaker-notes layout",
                    "The colour tokens the deck redefines",
                    "The footer with the event's name",
                ]
                .iter()
                .enumerate()
                {
                    answer.push_str(&format!(
                        "{}. **{item}.** Used on several slides.\n\n",
                        n + 1
                    ));
                }
                answer.push_str(&"Each of these is deck-agnostic.\n\n".repeat(6));
                emit(
                    self,
                    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                        TextContent::new(answer),
                    ))),
                );
                self.finalize_stream();
                // The call that offered them, opened: its answer is a field
                // whose value wraps, the row that once stood a page tall
                // under its last line (2026-10-05).
                let mut offered = ToolCall::new("probe-replies", "mcp__taste-ide__suggest_replies");
                offered.kind = ToolKind::Other;
                offered.status = ToolCallStatus::Completed;
                offered.raw_input = Some(offered_input);
                offered.content = vec![ToolCallContent::Content(Content::new(ContentBlock::Text(
                    TextContent::new(
                        serde_json::json!({
                            "shown": 3,
                            "next": "The choices appear under your last message once you \
                                     stop writing. If your answer or the question is not \
                                     written yet, write it now; then end your turn. The \
                                     user's pick, or whatever they type instead, arrives as \
                                     their next message."
                        })
                        .to_string(),
                    ),
                )))];
                emit(self, SessionUpdate::ToolCall(offered));
                if !restored && !answered {
                    self.expand_tool_card_for_probe("probe-replies");
                }
                emit(
                    self,
                    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                        TextContent::new(
                            "Should I make those template changes now, or put them on the backlog?",
                        ),
                    ))),
                );
                self.finalize_stream();
                self.stop_button.set_visible(false);
                self.set_busy(false);
                // A long one among them: a reply wider than the column
                // wraps rather than running off its edge.
                if restored {
                    let pane = self.clone();
                    glib::spawn_future_local(async move {
                        pane.clone().draw_history(records).await;
                        pane.expand_tool_card_for_probe("probe-replies");
                        pane.settle_replayed_replies(true);
                    });
                } else if answered {
                    // Picked on the card and sent: the answer kept the way
                    // Send keeps it, and the reply sent as a prompt is, the
                    // agent taking it up.
                    self.offer_replies(offers.clone(), false);
                    let mut asked = model::Asked::replies(&offers, false);
                    asked.options[1].chosen = true;
                    if let Some(reply) = self.take_reply(asked) {
                        self.send_for_probe(&reply);
                    }
                    self.render_update(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                        ContentBlock::Text(TextContent::new(
                            "Retitled it **Deck template pieces**, and filed it.",
                        )),
                    )));
                    self.finalize_stream();
                    self.set_busy(false);
                } else {
                    // `TASTE_PROBE_REPLIES=several`: replies that combine,
                    // as checkboxes.
                    // `=open`: the turn still open, as a background
                    // subagent keeps it, the agent having said its piece.
                    // `=passed`: that, and a message sent into the turn
                    // past the question.
                    let posed = std::env::var("TASTE_PROBE_REPLIES").unwrap_or_default();
                    if posed == "open" || posed == "passed" {
                        self.set_busy(true);
                    }
                    self.offer_replies(offers, posed == "several");
                    if posed == "passed" {
                        let weak = Rc::downgrade(self);
                        glib::timeout_add_local_once(SAID_ITS_PIECE * 2, move || {
                            let Some(pane) = weak.upgrade() else { return };
                            println!(
                                "probe replies: up before the message: {}",
                                pane.replies_bar.reveals_child()
                            );
                            pane.send_for_probe("And move the footer too, please.");
                            println!(
                                "probe replies: up after it: {}",
                                pane.replies_bar.reveals_child()
                            );
                        });
                    }
                }
            }
            // `away`: the conversation compacted while the user was away —
            // the adapter's own idle compaction, its step titled by what it
            // freed and why, as `claude-agent-acp` reports it.
            Ok("away") => {
                let mut compact = ToolCall::new("probe-compact", "Compact conversation");
                compact.kind = ToolKind::Think;
                compact.status = ToolCallStatus::Completed;
                compact.raw_output = Some(serde_json::json!({
                    "trigger": "idle",
                    "preTokens": 612_400,
                    "postTokens": 108_300,
                    "durationMs": 41_000,
                }));
                self.render_update(SessionUpdate::ToolCall(compact));
                self.stop_button.set_visible(false);
                self.set_busy(false);
            }
            Ok("stopped") => {
                self.settle_running_steps();
                self.meta_row("stopped");
                self.stop_button.set_visible(false);
                self.set_busy(false);
            }
            // `rebuild`: the agent rebuilt its own container, so its call
            // came back as the connection closing — finished, not failed —
            // and the IDE's note under it.
            Ok("rebuild") => {
                let mut rebuild =
                    ToolCall::new("probe-rebuild", "mcp__taste-ide__devcontainer_reload");
                rebuild.kind = ToolKind::Other;
                rebuild.status = ToolCallStatus::Failed;
                rebuild.raw_output = Some(serde_json::json!("Connection closed"));
                rebuild.content = vec![ToolCallContent::Content(Content::new(ContentBlock::Text(
                    TextContent::new("Connection closed"),
                )))];
                self.render_update(SessionUpdate::ToolCall(rebuild));
                self.settle_running_steps();
                self.note(
                    "the agent stopped with its container — it comes back when the rebuild \
                     finishes",
                );
                self.stop_button.set_visible(false);
                self.set_busy(false);
            }
            Ok("standing") => self.seed_standing_for_probe(),
            Ok("table") => self.seed_table_for_probe(),
            Ok("pictures") => self.seed_pictures_for_probe(),
            Ok("ask") => self.seed_questions_for_probe(),
            // `ask-answered`: the same questions answered on the card — the
            // first with words of the user's own, both of the second's
            // boxes ticked — and the step keeping them once the card is
            // gone.
            Ok("ask-answered") => {
                self.seed_questions_for_probe();
                self.answer_card_for_probe(
                    &[3, 4],
                    Some("Neither — pin it in the TPM only after enrollment"),
                );
                let mut fields = ToolCallUpdateFields::new();
                fields.status = Some(ToolCallStatus::Completed);
                fields.content = Some(vec![ToolCallContent::Content(Content::new(
                    ContentBlock::Text(TextContent::new(
                        "User has answered your questions: \"Should the exploitable stack \
                         replace the clean install, or sit alongside it?\"=\"Neither — pin it \
                         in the TPM only after enrollment\", \"Which gadget modules go in?\"=\
                         \"ui_icons 2.0.0, gadget_chain\". You can now continue with the \
                         user's answers in mind.",
                    )),
                ))]);
                self.render_update(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    "probe-ask",
                    fields,
                )));
                self.render_update(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                    ContentBlock::Text(TextContent::new(
                        "Then the install stays clean, and both gadget modules go in.",
                    )),
                )));
                self.finalize_stream();
                self.stop_button.set_visible(false);
                self.set_busy(false);
            }
            // `ask-other`: the same, with an answer of the user's own typed
            // into the first question's box — which selects its radio.
            Ok("ask-other") => {
                self.seed_questions_for_probe();
                let bar = self.permission_bar.clone();
                // Once the card is up, which is after this turn of the loop.
                glib::timeout_add_local_once(std::time::Duration::from_millis(500), move || {
                    fn first_entry(widget: &gtk::Widget) -> Option<gtk::Entry> {
                        if let Some(entry) = widget.downcast_ref::<gtk::Entry>() {
                            return Some(entry.clone());
                        }
                        let mut child = widget.first_child();
                        while let Some(current) = child {
                            if let Some(entry) = first_entry(&current) {
                                return Some(entry);
                            }
                            child = current.next_sibling();
                        }
                        None
                    }
                    if let Some(entry) = bar.child().and_then(|card| first_entry(&card)) {
                        entry.set_text("Neither — pin it in the TPM only after enrollment");
                    }
                });
            }
            Ok("controls") => self.seed_controls_for_probe(),
            Ok(variant) => self.seed_permission_for_probe(variant),
            Err(_) => self.seed_permission_for_probe(""),
        }

        // One pane gets one screenshot, and a transcript worth looking at is
        // taller than the pane. `TASTE_PROBE_CHAT=top` (and `quoted`) detaches the tail and
        // parks at the beginning, so the half that scrolls off the bottom —
        // the plan card, the prompt, the finished thought and its duration —
        // can be looked at too.
        if std::env::var("TASTE_PROBE_CHAT")
            .as_deref()
            .is_ok_and(|v| v == "top" || v == "quoted")
        {
            self.stick_to_bottom.set(false);
            // Through the list, which goes there and measures what it
            // finds: a value set straight to the top moved the scroll and
            // not the rows.
            let weak = Rc::downgrade(self);
            glib::timeout_add_local_once(std::time::Duration::from_millis(200), move || {
                if let Some(pane) = weak.upgrade() {
                    if let Some(first) = pane.item_at(0) {
                        pane.scroll_to_item(&first, 0.0);
                    }
                }
            });
        }
        if std::env::var("TASTE_PROBE_ANCHOR").is_ok() {
            self.probe_anchor();
        }
    }

    /// TASTE_PROBE_CHECK only: `TASTE_PROBE_CHAT=history` draws a long
    /// conversation (`TASTE_PROBE_TURNS`, 400 by default) from its record
    /// the way a restore does, then reads it: up to the top a page at a
    /// time, a jump to the middle, and back down to the bottom. Each step
    /// prints the items and the rows drawn, the scroll extent, the row at
    /// the top of the view, and whether the view showed nothing drawn; and
    /// the longest the main thread was held while it ran. `TASTE_PROBE_HISTORY_AT=middle`
    /// jumps to the middle and stays, for the shot.
    fn probe_history(self: &Rc<Self>) {
        use agent_client_protocol::v1::schema::{ContentChunk, ToolCall};
        let turns: usize = std::env::var("TASTE_PROBE_TURNS")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(400);
        let value = |update: SessionUpdate| serde_json::to_value(update).unwrap_or_default();
        let text = |t: String| ContentChunk::new(ContentBlock::Text(TextContent::new(t)));
        let mut records =
            vec![serde_json::json!({ taste_core::chatarchive::SESSION_MARKER: "probe" })];
        // `TASTE_PROBE_HISTORY_FILE`: a real stash instead, its records
        // as a restore draws them.
        let file = std::env::var("TASTE_PROBE_HISTORY_FILE")
            .ok()
            .filter(|path| !path.is_empty());
        if let Some(path) = &file {
            records = std::fs::read_to_string(path)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter_map(|line| line.get("update").cloned())
                .collect();
        }
        for turn in 0..if file.is_some() { 0 } else { turns } {
            records.push(value(SessionUpdate::UserMessageChunk(text(format!(
                "turn {turn}: what does the next step need?"
            )))));
            for step in 0..(3 + turn % 5) {
                let id = format!("t{turn}-{step}");
                let mut call = ToolCall::new(id.clone(), format!("Read crates/file-{step}.rs"));
                call.kind = ToolKind::Read;
                call.status = ToolCallStatus::Completed;
                records.push(value(SessionUpdate::ToolCall(call)));
                records.push(value(SessionUpdate::AgentMessageChunk(text(format!(
                    "Step {step} of turn {turn} read what it needed. "
                )))));
            }
            for chunk in 0..(turn % 7 + 1) {
                records.push(value(SessionUpdate::AgentMessageChunk(text(format!(
                    "The answer to turn {turn}, part {chunk}: a sentence or two long \
                     enough to wrap across the column at least once.\n\n"
                )))));
            }
        }
        let held = Rc::new(Cell::new(std::time::Duration::ZERO));
        {
            let held = held.clone();
            let last = Rc::new(Cell::new(std::time::Instant::now()));
            glib::timeout_add_local(std::time::Duration::from_millis(5), move || {
                let now = std::time::Instant::now();
                let gap = now.duration_since(last.replace(now));
                if gap > held.get() {
                    held.set(gap);
                }
                glib::ControlFlow::Continue
            });
        }
        fn report(pane: &ChatPane, what: &str, held: &Cell<std::time::Duration>) {
            let adjustment = pane.transcript_scroller.vadjustment();
            println!(
                "probe history: {what}: items {}, drawn {}, value {:.0} of {:.0}, top {:?}, blank {}, held {}ms",
                pane.store.n_items(),
                pane.bound.borrow().len(),
                adjustment.value(),
                adjustment.upper(),
                pane.probe_top_text(),
                pane.probe_blank(),
                held.replace(std::time::Duration::ZERO).as_millis()
            );
        }
        let pane = self.clone();
        glib::spawn_future_local(async move {
            let started = std::time::Instant::now();
            pane.clone().draw_history(records).await;
            println!(
                "probe history: {turns} turns drawn in {}ms",
                started.elapsed().as_millis()
            );
            glib::timeout_future(std::time::Duration::from_millis(1500)).await;
            report(&pane, "at the bottom", &held);
            let adjustment = pane.transcript_scroller.vadjustment();
            pane.stick_to_bottom.set(false);
            // `TASTE_PROBE_HISTORY_AT=middle`: straight to the middle and
            // stay, for a shot of rows drawn as the list reaches them.
            if std::env::var("TASTE_PROBE_HISTORY_AT").as_deref() == Ok("middle") {
                adjustment.set_value(adjustment.upper() / 2.0);
                glib::timeout_future(std::time::Duration::from_millis(1500)).await;
                report(&pane, "jumped to the middle", &held);
                return;
            }
            // `end`: left at the bottom, for a shot of the newest turns as a
            // restore draws them.
            if std::env::var("TASTE_PROBE_HISTORY_AT").as_deref() == Ok("end") {
                return;
            }
            // `agents`: the Subagents tab over it, the newest one's page open.
            if std::env::var("TASTE_PROBE_HISTORY_AT").as_deref() == Ok("agents") {
                pane.open_agents_for_probe(Some(0));
                return;
            }
            // `prompt`: at the last prompt's card, as a click on the pinned
            // copy goes there, for a shot of the newest turn's steps.
            if std::env::var("TASTE_PROBE_HISTORY_AT").as_deref() == Ok("prompt") {
                let prompt = pane.last_prompt.borrow().clone();
                if let Some(prompt) = prompt {
                    pane.scroll_to_item(&prompt, 0.0);
                }
                // Each drawn row's line as the model has it and as its rail
                // draws it: the two must agree.
                glib::timeout_future(std::time::Duration::from_millis(1500)).await;
                let mut ids: Vec<model::RowId> = pane.bound.borrow().keys().copied().collect();
                ids.sort();
                for id in ids.iter().rev().take(12).rev() {
                    let model_rail = pane.model.borrow().row(*id).and_then(|row| row.rail);
                    let drawn = pane
                        .bound
                        .borrow()
                        .get(id)
                        .and_then(|(_, view)| view.lines.as_ref().map(|rail| rail.lines()));
                    println!("probe history: row {id}: model {model_rail:?} drawn {drawn:?}");
                }
                return;
            }
            if std::env::var("TASTE_PROBE_HISTORY_AT").as_deref() == Ok("drag") {
                pane.probe_drag().await;
                return;
            }
            let mut steps = 0;
            let mut blank = 0;
            while adjustment.value() > 0.0 && steps < 4000 {
                let target = (adjustment.value() - adjustment.page_size() * 0.8).max(0.0);
                adjustment.set_value(target);
                // A reader's pace: a frame or two to a page.
                glib::timeout_future(std::time::Duration::from_millis(30)).await;
                if pane.probe_blank() {
                    blank += 1;
                }
                steps += 1;
                if steps % 50 == 0 {
                    report(&pane, &format!("{steps} pages up"), &held);
                }
            }
            glib::timeout_future(std::time::Duration::from_millis(800)).await;
            report(
                &pane,
                &format!("at the top after {steps} pages, {blank} of them blank"),
                &held,
            );
            // A fling: twenty jumps a frame apart, nothing waited for.
            for n in 1..=20 {
                adjustment.set_value(adjustment.upper() * f64::from(n) / 40.0);
                glib::timeout_future(std::time::Duration::from_millis(16)).await;
            }
            glib::timeout_future(std::time::Duration::from_millis(300)).await;
            report(&pane, "after a fling", &held);
            adjustment.set_value(adjustment.upper() / 2.0);
            glib::timeout_future(std::time::Duration::from_millis(800)).await;
            report(&pane, "jumped to the middle", &held);
            pane.scroll_to_end();
            glib::timeout_future(std::time::Duration::from_millis(1600)).await;
            report(&pane, "back at the bottom", &held);
        });
    }

    /// `TASTE_PROBE_HISTORY_AT=drag`: the scrollbar's slider dragged from
    /// the bottom to halfway, held still, nudged a pixel either way, and
    /// dragged on to the top, a motion a frame — as GtkRange moves it: each
    /// motion sets the bar's value to the pointer's place in the trough
    /// times the bar's range as it stands at that moment, and nothing sets
    /// it between motions. Prints where the slider is drawn against where
    /// the pointer holds it, in pixels; how often the extent changed; and
    /// how often the view moved against the pointer — the row at its top
    /// going down while the slider went up (`chat/rowbar.rs`).
    async fn probe_drag(self: &Rc<Self>) {
        let rows = self.row_bar.rows().clone();
        let pixels = self.transcript_scroller.vadjustment();
        let trough = f64::from(self.transcript_scroller.height());
        // The slider's travel: the trough less the slider's own length.
        let travel = |rows: &gtk::Adjustment| {
            let upper = rows.upper().max(1.0);
            (trough * (1.0 - rows.page_size() / upper)).max(1.0)
        };
        let slider = |rows: &gtk::Adjustment| {
            let span = (rows.upper() - rows.page_size()).max(1.0);
            rows.value() / span * travel(rows)
        };
        let frames = 180;
        enum Motion {
            To(f64),
            Still,
        }
        let mut path: Vec<(&str, Motion)> = Vec::new();
        for i in 0..=frames {
            path.push((
                "down to half",
                Motion::To(1.0 - 0.5 * f64::from(i) / f64::from(frames)),
            ));
        }
        for _ in 0..60 {
            path.push(("held", Motion::Still));
        }
        for i in 0..40 {
            let nudge = if i % 2 == 0 {
                0.5
            } else {
                0.5 + 1.0 / travel(&rows)
            };
            path.push(("nudged", Motion::To(nudge)));
        }
        for i in 0..=frames {
            path.push((
                "on to the top",
                Motion::To(0.5 - 0.5 * f64::from(i) / f64::from(frames)),
            ));
        }
        self.row_bar.probe_drag(true);
        let mut pointer = slider(&rows);
        let (mut worst, mut moves, mut extent, mut against) = (0.0f64, 0, 0, 0);
        let mut phase = path[0].0;
        let mut upper = pixels.upper();
        let mut top = self.rows_on_screen().map(|(first, _)| first);
        let say = |phase: &str, worst: f64, moves: i32, extent: i32, against: i32| {
            println!(
                "probe drag: {phase}: slider off the pointer by up to {worst:.0}px, moved under a \
                 still pointer {moves} times, extent changed {extent} times, view moved against \
                 the pointer {against} times"
            );
        };
        for (n, (name, motion)) in path.iter().enumerate() {
            if *name != phase {
                say(phase, worst, moves, extent, against);
                (worst, moves, extent, against) = (0.0, 0, 0, 0);
                phase = name;
            }
            let before = slider(&rows);
            if let Motion::To(fraction) = motion {
                pointer = fraction * travel(&rows);
                rows.set_value(fraction * (rows.upper() - rows.page_size()).max(0.0));
            }
            glib::timeout_future(std::time::Duration::from_millis(16)).await;
            let shown = slider(&rows);
            let off = (shown - pointer).abs();
            worst = worst.max(off);
            if matches!(motion, Motion::Still) && (shown - before).abs() >= 1.0 {
                moves += 1;
            }
            if (pixels.upper() - upper).abs() >= 1.0 {
                extent += 1;
                upper = pixels.upper();
            }
            let now = self.rows_on_screen().map(|(first, _)| first);
            if let (Some(was), Some(now)) = (top, now) {
                if now > was {
                    against += 1;
                }
            }
            top = now.or(top);
            if n % 60 == 0 {
                println!("probe drag: frame {n}: {}", self.row_bar.probe_state());
            }
            if off >= 4.0 || n % 30 == 0 {
                println!(
                    "probe drag: frame {n} {name}: pointer {pointer:.0}px, slider {shown:.0}px \
                     (off {off:.0}), row {:?}, value {:.0} of {:.0}, banner {}, top {:?}",
                    now,
                    pixels.value(),
                    pixels.upper(),
                    self.jump_banner.reveals_child(),
                    self.probe_top_text()
                );
            }
        }
        say(phase, worst, moves, extent, against);
        self.row_bar.probe_drag(false);
        glib::timeout_future(std::time::Duration::from_millis(600)).await;
        println!(
            "probe drag: let go: row {:?}, slider {:.0}px, value {:.0} of {:.0}, top {:?}",
            self.rows_on_screen().map(|(first, _)| first),
            slider(&rows),
            pixels.value(),
            pixels.upper(),
            self.probe_top_text()
        );
    }

    /// TASTE_PROBE_CHECK only: the text of the first drawn row reaching
    /// into the view, its first line.
    fn probe_top_text(&self) -> String {
        let scroller: &gtk::Widget = self.transcript_scroller.upcast_ref();
        let mut top: Option<(f32, String)> = None;
        for (_, view) in self.bound.borrow().values() {
            if !view.widget.is_mapped() {
                continue;
            }
            let Some(bounds) = view.widget.compute_bounds(scroller) else {
                continue;
            };
            if bounds.y() + bounds.height() > 0.0
                && bounds.y() < scroller.height() as f32
                && top.as_ref().is_none_or(|(y, _)| bounds.y() < *y)
            {
                let text = widget_text(&view.widget);
                top = Some((
                    bounds.y(),
                    text.lines().next().unwrap_or_default().to_string(),
                ));
            }
        }
        top.map(|(_, text)| single_line(&text, 40))
            .unwrap_or_default()
    }

    /// TASTE_PROBE_CHECK only: a row the list has bound a little above the
    /// first on screen.
    fn row_above_view(&self) -> Option<model::RowId> {
        let (first, _) = self.rows_on_screen()?;
        self.bound
            .borrow()
            .keys()
            .copied()
            .filter(|id| *id + 2 < first)
            .max()
    }

    /// TASTE_PROBE_CHECK only: whether the view shows nothing drawn — a
    /// transcript with rows, and none of them on screen.
    fn probe_blank(&self) -> bool {
        self.has_rows() && self.rows_on_screen().is_none()
    }

    /// TASTE_PROBE_CHECK only: `TASTE_PROBE_CHAT=kept` writes a stash
    /// (`TASTE_PROBE_HISTORY_FILE`) to this chat's archive and draws its last
    /// session as a resume does, `Ready`'s hold included, then says every
    /// few seconds what is drawn and where the view is — the path a long
    /// history once came back blank on.
    fn probe_kept(self: &Rc<Self>) {
        let path = std::env::var("TASTE_PROBE_HISTORY_FILE").unwrap_or_default();
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter_map(|line| line.get("update").cloned())
            .collect();
        let session = records
            .iter()
            .rev()
            .find_map(|r| r.get(taste_core::chatarchive::SESSION_MARKER))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let archive = self.chat_archive();
        let _ = archive.forget(&self.environment);
        let _ = archive.append_all(&self.environment, records);
        println!("probe kept: session {session}");
        self.clear_on_replay.set(false);
        self.drawing_history.set(true);
        self.draw_kept_history(&session);
        let pane = self.clone();
        glib::spawn_future_local(async move {
            for second in [2, 4, 8, 12] {
                glib::timeout_future(std::time::Duration::from_secs(2)).await;
                if second == 8 {
                    // New rows at the tail: the list moves the view itself
                    // as it measures them, and following must hold through
                    // it.
                    for n in 0..30 {
                        pane.meta_row(&format!("probe: a new step at the bottom ({n})"));
                    }
                    glib::timeout_future(std::time::Duration::from_millis(1500)).await;
                    let adjustment = pane.transcript_scroller.vadjustment();
                    println!(
                        "probe kept: after new rows: at the bottom {}, following {}",
                        at_bottom(&adjustment),
                        pane.stick_to_bottom.get()
                    );
                }
                let adjustment = pane.transcript_scroller.vadjustment();
                println!(
                    "probe kept: {second}s: {} items, {} drawn, history {}, stack {:?}, value {:.0} of {:.0} page {:.0}, blank {}",
                    pane.store.n_items(),
                    pane.bound.borrow().len(),
                    pane.drawing_history.get(),
                    pane.transcript_stack.visible_child_name(),
                    adjustment.value(),
                    adjustment.upper(),
                    adjustment.page_size(),
                    pane.probe_blank()
                );
            }
        });
    }

    /// TASTE_PROBE_CHECK only: `TASTE_PROBE_CHAT=roundtrip` holds the rows a
    /// restore draws to the ones the conversation had live. A conversation
    /// is lived the way the event handler and a send live it — records,
    /// then rows — with thoughts, steps that run and settle or fail, a
    /// plan, an edit, notes, a long turn, two prompts queued behind it, and
    /// a last turn left mid-stream with a step running. Then its record is
    /// read back and made into rows as a restore makes them, and each row
    /// is compared with the live one: its text, and which of its widgets
    /// show and with what classes. Then the live turn goes on, and it is
    /// checked that it went on where it was.
    fn probe_roundtrip(self: &Rc<Self>) {
        use agent_client_protocol::v1::schema::{
            ContentChunk, Plan, PlanEntry, PlanEntryPriority, PlanEntryStatus, ToolCall,
            ToolCallContent, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
        };
        // Its own record and nobody else's: a probe run before it in the
        // same place may have left one.
        let _ = self.chat_archive().forget(&self.environment);
        let text = |t: &str| ContentChunk::new(ContentBlock::Text(TextContent::new(t)));
        let live = |pane: &Rc<Self>, update: SessionUpdate| {
            pane.record_taken();
            pane.stash_update(&update, None);
            pane.render_update(update);
        };
        let send = |pane: &Rc<Self>, words: &str| {
            pane.finalize_stream();
            let id = new_prompt_id();
            pane.show_prompt(&id, words, &[], model::Delivery::Sent);
            let block = ContentBlock::Text(TextContent::new(words));
            for record in prompt_records(&id, &[block]) {
                pane.record(record);
            }
            pane.take_prompt(&id, None);
        };
        let step =
            |pane: &Rc<Self>, id: &str, title: &str, kind: ToolKind, status: ToolCallStatus| {
                let mut call = ToolCall::new(id.to_string(), title.to_string());
                call.kind = kind;
                call.status = ToolCallStatus::InProgress;
                live(pane, SessionUpdate::ToolCall(call));
                if status != ToolCallStatus::InProgress {
                    let mut fields = ToolCallUpdateFields::new();
                    fields.status = Some(status);
                    live(
                        pane,
                        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(id.to_string(), fields)),
                    );
                }
            };
        let end_turn = |pane: &Rc<Self>| {
            pane.finalize_stream();
            pane.settle_running_steps();
        };
        // Turn 1: a thought, steps, a failure, an answer in markdown.
        send(self, "Why does the Dirty filter lose its scroll position?");
        live(
            self,
            SessionUpdate::AgentThoughtChunk(text(
                "Probably the row rebuild resets the adjustment.",
            )),
        );
        step(
            self,
            "a1",
            "Read crates/taste-app/src/filetree.rs",
            ToolKind::Read,
            ToolCallStatus::Completed,
        );
        step(
            self,
            "a2",
            "cargo test -p taste-app filetree",
            ToolKind::Execute,
            ToolCallStatus::Failed,
        );
        live(self, SessionUpdate::AgentMessageChunk(text("The rebuild **replaces** the model, so:\n\n- the adjustment resets\n- the selection goes\n")));
        end_turn(self);
        self.meta_row("a note the IDE put between turns");
        // Turn 2: a plan, an edit with its diff, an answer.
        send(self, "Fix it, and keep the selection too.");
        live(
            self,
            SessionUpdate::Plan(Plan::new(vec![
                PlanEntry::new(
                    "Keep the adjustment",
                    PlanEntryPriority::High,
                    PlanEntryStatus::Completed,
                ),
                PlanEntry::new(
                    "Keep the selection",
                    PlanEntryPriority::Medium,
                    PlanEntryStatus::InProgress,
                ),
            ])),
        );
        let mut edit = ToolCall::new("b1", "Edit crates/taste-app/src/filetree.rs");
        edit.kind = ToolKind::Edit;
        edit.status = ToolCallStatus::Completed;
        edit.content = vec![ToolCallContent::Diff(probe_edit_diff())];
        live(self, SessionUpdate::ToolCall(edit));
        live(
            self,
            SessionUpdate::AgentMessageChunk(text("Done: both are kept across the rebuild.")),
        );
        end_turn(self);
        // Turn 2½: subagents — one finished, one in the background whose
        // turn ends under it, one that failed to start — and the user's
        // Stop, noted after the turn's end settles them.
        send(self, "Map item 22 and review enrollment in the background.");
        for update in agents_tab::probe_subagent_updates() {
            live(self, update);
        }
        end_turn(self);
        self.meta_row(model::STOPPED_NOTE);
        // Turn 2¾: a background subagent's 140 steps, the user talking to
        // the agent meanwhile — none of its steps a row.
        send(
            self,
            "Move the proof to the background; let's talk about the release.",
        );
        let mut said = 0;
        for update in agents_tab::probe_busy_subagent_updates("rt-paxos", 140, &[]) {
            let step = match &update {
                SessionUpdate::ToolCall(call) => call.tool_call_id.to_string(),
                _ => String::new(),
            };
            live(self, update);
            for (at, words, answer) in agents_tab::PROBE_TALK {
                if step == format!("rt-paxos-{at}") {
                    send(self, words);
                    live(self, SessionUpdate::AgentMessageChunk(text(answer)));
                    said += 1;
                }
            }
        }
        assert_eq!(said, agents_tab::PROBE_TALK.len());
        end_turn(self);
        // Turn 3: a step running across several that settle.
        send(self, "Now run the whole suite and fix what fails.");
        for n in 0..7 {
            if n == 0 {
                step(
                    self,
                    "long",
                    "cargo test --workspace",
                    ToolKind::Execute,
                    ToolCallStatus::InProgress,
                );
                continue;
            }
            step(
                self,
                &format!("c{n}"),
                &format!("Read crates/file-{n}.rs"),
                ToolKind::Read,
                ToolCallStatus::Completed,
            );
            live(
                self,
                SessionUpdate::AgentMessageChunk(text(&format!("Read file {n}."))),
            );
            if n == 3 {
                let mut fields = ToolCallUpdateFields::new();
                fields.status = Some(ToolCallStatus::Completed);
                live(
                    self,
                    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new("long".to_string(), fields)),
                );
            }
            if n == 4 {
                // Two messages written during turn 3, gone out together
                // after it: through the queue as a send puts them there,
                // taken as the turn's end and `QueuedJoined` take them — and
                // moved there, leaving their markers where they were typed.
                for (index, words) in [
                    "One more thing: keep the docs in step.",
                    "And mention the probe.",
                ]
                .iter()
                .enumerate()
                {
                    let id = new_prompt_id();
                    self.show_prompt(&id, words, &[], model::Delivery::Queued);
                    for record in
                        prompt_records(&id, &[ContentBlock::Text(TextContent::new(*words))])
                    {
                        self.record(record);
                    }
                    let written = taste_core::queued::Queued::new(
                        taste_core::queued::Reference::TurnStart,
                        &self.progress,
                    );
                    self.pending_prompts.borrow_mut().push_back(PendingPrompt {
                        unfinished: Unfinished::Nothing,
                        prompt: id,
                        text: words.to_string(),
                        attachments: Vec::new(),
                        queued: Some(written),
                        joined: index > 0,
                        taken: false,
                    });
                }
            }
        }
        end_turn(self);
        self.accept_queued(0);
        self.accept_queued(1);
        live(self, SessionUpdate::AgentMessageChunk(text("Both noted.")));
        end_turn(self);
        self.pending_prompts.borrow_mut().clear();
        // Turn 4: replies offered, the first picked on the card and sent
        // as the user's reply (`take_reply`, which Send goes through).
        send(self, "Should the docs move with it?");
        let offered = serde_json::json!({ "replies": [
            "Move them",
            {"label": "Leave them", "description": "They stay where they are."}
        ]});
        let mut offer = ToolCall::new("r1", "mcp__taste-ide__suggest_replies");
        offer.kind = ToolKind::Other;
        offer.status = ToolCallStatus::Completed;
        offer.raw_input = Some(offered.clone());
        live(self, SessionUpdate::ToolCall(offer));
        live(
            self,
            SessionUpdate::AgentMessageChunk(text("Move them, or leave them?")),
        );
        end_turn(self);
        let mut asked = model::Asked::replies(&taste_core::Reply::offered(&offered), false);
        asked.options[0].chosen = true;
        if let Some(reply) = self.take_reply(asked) {
            send(self, &reply);
        }
        // Turn 5: the agent's questions (AskUserQuestion), answered on
        // their card — words of the user's own for the first, a box of the
        // second ticked.
        let mut ask = ToolCall::new("q1", "Asking for your input");
        ask.kind = ToolKind::Other;
        ask.status = ToolCallStatus::InProgress;
        live(self, SessionUpdate::ToolCall(ask));
        let (reply, _) = tokio::sync::oneshot::channel();
        self.handle_event(SessionEvent::Elicitation {
            request: probe_questions("q1"),
            reply,
        });
        self.answer_card_for_probe(&[3], Some("Only after enrollment"));
        let mut fields = ToolCallUpdateFields::new();
        fields.status = Some(ToolCallStatus::Completed);
        live(
            self,
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new("q1".to_string(), fields)),
        );
        live(
            self,
            SessionUpdate::AgentMessageChunk(text("Moved, and noted.")),
        );
        end_turn(self);
        // Turn 6: replies offered, and a prompt typed past them.
        send(self, "What next?");
        let mut offer = ToolCall::new("r2", "mcp__taste-ide__suggest_replies");
        offer.kind = ToolKind::Other;
        offer.status = ToolCallStatus::Completed;
        offer.raw_input =
            Some(serde_json::json!({ "replies": ["Tests", "Docs"], "several": true }));
        live(self, SessionUpdate::ToolCall(offer));
        end_turn(self);
        send(self, "Neither; leave it for now.");
        live(self, SessionUpdate::AgentMessageChunk(text("Leaving it.")));
        end_turn(self);
        // What a keeper kept while no IDE was attached, taken as the
        // returning window takes it, and a kept permission allowed now.
        self.take_kept(probe_kept_entries(), Rc::new(|_| {}));
        self.answer_kept(1);
        live(
            self,
            SessionUpdate::AgentMessageChunk(text("Rebuilt from clean.")),
        );
        end_turn(self);
        // Turn 7, live: mid-answer, a step still running.
        send(self, "And the docs?");
        step(
            self,
            "d1",
            "Read docs/ARCHITECTURE.md",
            ToolKind::Read,
            ToolCallStatus::InProgress,
        );
        live(
            self,
            SessionUpdate::AgentMessageChunk(text("Reading the architecture notes; ")),
        );

        fn signature(widget: &gtk::Widget, out: &mut Vec<String>) {
            if !widget.is_visible() {
                return;
            }
            let mut line = widget.css_name().to_string();
            // Not the classes layout gives: an overlay marks its children
            // by the edge they were allocated at, which a list not yet
            // shown has not been.
            for class in widget
                .css_classes()
                .into_iter()
                .filter(|class| !matches!(class.as_str(), "top" | "bottom" | "left" | "right"))
            {
                line.push('.');
                line.push_str(&class);
            }
            // The rail's lines are drawn, not widgets: said, so a line the
            // live row lacks is a difference like any other.
            if let Some(rail) = widget.downcast_ref::<rail::Rail>() {
                let (top, bottom) = rail.lines();
                line.push_str(&format!(" lines={top}/{bottom}"));
            }
            if let Some(label) = widget.downcast_ref::<gtk::Label>() {
                line.push_str(&format!(" {:?}", label.text()));
            } else if let Some(view) = widget.downcast_ref::<gtk::TextView>() {
                let buffer = view.buffer();
                line.push_str(&format!(
                    " {:?}",
                    buffer.text(&buffer.start_iter(), &buffer.end_iter(), false)
                ));
            }
            out.push(line);
            let mut child = widget.first_child();
            while let Some(current) = child {
                signature(&current, out);
                child = current.next_sibling();
            }
        }
        /// The transcript as drawn, an entry per row: every row built
        /// from `rows`' data, and the live prompts' cards where the pane
        /// keeps them — not the markers a reseated prompt leaves, which are
        /// not part of the conversation.
        fn snapshot(pane: &ChatPane, rows: &[model::Row], items: &[Item]) -> Vec<Vec<String>> {
            let mut out = Vec::new();
            for item in items {
                let widget = match item {
                    Item::Row(id) => match rows.iter().find(|row| row.id == *id) {
                        Some(row) => pane.build_row(row).widget,
                        None => continue,
                    },
                    Item::Widget(widget) => {
                        let mut lines = Vec::new();
                        signature(widget, &mut lines);
                        if !lines.iter().any(|line| line.contains(".card")) {
                            continue;
                        }
                        widget.clone()
                    }
                };
                let mut lines = Vec::new();
                signature(&widget, &mut lines);
                out.push(lines);
            }
            out
        }
        let pane = self.clone();
        glib::spawn_future_local(async move {
            glib::timeout_future(std::time::Duration::from_millis(1500)).await;
            let live = {
                // A restore settles the steps its record left running, since
                // the agent that ran them is gone (`Model::settle_running`):
                // the live turn's running step is compared as a restore
                // leaves it, and is seen to go on below.
                let rows: Vec<model::Row> = pane
                    .model
                    .borrow()
                    .rows()
                    .iter()
                    .cloned()
                    .map(|mut row| {
                        if let model::Kind::Step(step) = &mut row.kind {
                            if step.running {
                                step.running = false;
                                step.tone = "cut";
                            }
                        }
                        row
                    })
                    .collect();
                snapshot(&pane, &rows, &pane.items())
            };
            // Row ids aside: a live pane's go on from rows a restore does
            // not make (the markers a reseated prompt leaves).
            let unrowed = |agents: &[subagents::Subagent]| -> Vec<subagents::Subagent> {
                agents
                    .iter()
                    .cloned()
                    .map(|mut agent| {
                        agent.row = agent.row.map(|_| 0);
                        agent
                    })
                    .collect()
            };
            let live_agents = unrowed(pane.model.borrow().subagents().list());
            pane.flush_stash();
            glib::timeout_future(std::time::Duration::from_millis(500)).await;
            let archive = pane.chat_archive();
            let env = pane.environment.clone();
            let recorded: Vec<serde_json::Value> = crate::runtime::runtime()
                .spawn_blocking(move || archive.load(&env))
                .await
                .map(|loaded| loaded.updates.into_iter().map(|r| r.update).collect())
                .unwrap_or_default();
            let records: Vec<model::Record> = recorded
                .into_iter()
                .filter_map(|value| model::Record::parse(value, NOTE_RECORD))
                .collect();
            let restored = model::Model::of_record(0, records);
            let items: Vec<Item> = restored
                .rows()
                .iter()
                .map(|row| Item::Row(row.id))
                .collect();
            let drawn = snapshot(&pane, restored.rows(), &items);
            println!(
                "probe roundtrip: {} rows live, {} drawn back from the record",
                live.len(),
                drawn.len()
            );
            for (index, (was, is)) in live.iter().zip(&drawn).enumerate() {
                if was == is {
                    continue;
                }
                println!(
                    "probe roundtrip: row {index}: DIFFERS ({} widgets live, {} drawn back)",
                    was.len(),
                    is.len()
                );
                let mut shown = 0;
                for n in 0..was.len().max(is.len()) {
                    let (a, b) = (was.get(n), is.get(n));
                    if a != b && shown < 8 {
                        println!("  [{n}] live:  {}", a.map_or("-", String::as_str));
                        println!("  [{n}] drawn: {}", b.map_or("-", String::as_str));
                        shown += 1;
                    }
                }
            }
            // The Subagents tab's list, as the live conversation has it and
            // as its record reads back.
            let drawn_agents = unrowed(restored.subagents().list());
            let agents_same = live_agents == drawn_agents;
            println!(
                "probe roundtrip: {} subagents live, {} drawn back, the same: {agents_same}",
                live_agents.len(),
                drawn_agents.len()
            );
            if !agents_same {
                for (was, is) in live_agents.iter().zip(&drawn_agents) {
                    if was != is {
                        println!("  live:  {was:?}\n  drawn: {is:?}");
                    }
                }
            }
            // A subagent's own steps are its launch's, never rows.
            let stray = |rows: &[model::Row], agents: &[subagents::Subagent]| -> usize {
                rows.iter()
                    .filter(|row| match &row.kind {
                        model::Kind::Step(step) => agents
                            .iter()
                            .any(|agent| agent.steps.iter().any(|child| child.call == step.call)),
                        _ => false,
                    })
                    .count()
            };
            let stray_live = stray(
                pane.model.borrow().rows(),
                pane.model.borrow().subagents().list(),
            );
            let stray_drawn = stray(restored.rows(), restored.subagents().list());
            println!(
                "probe roundtrip: subagent steps drawn as rows: {stray_live} live, \
                 {stray_drawn} drawn back"
            );
            println!(
                "probe roundtrip: the same: {}",
                live == drawn && agents_same && stray_live == 0 && stray_drawn == 0
            );
            // The live turn goes on where it was.
            let mut fields = ToolCallUpdateFields::new();
            fields.status = Some(ToolCallStatus::Completed);
            pane.stash_update(
                &SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    "d1".to_string(),
                    fields.clone(),
                )),
                None,
            );
            pane.render_update(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                "d1".to_string(),
                fields,
            )));
            let more = SessionUpdate::AgentMessageChunk(text("they agree with the code."));
            pane.stash_update(&more, None);
            pane.render_update(more);
            pane.finalize_stream();
            glib::timeout_future(std::time::Duration::from_millis(500)).await;
            let model = pane.model.borrow();
            let last = model
                .rows()
                .last()
                .map(model::Row::text)
                .unwrap_or_default();
            println!(
                "probe roundtrip: the live turn's last row: {:?}",
                last.trim()
            );
            let tone = model
                .step_row("d1")
                .and_then(|id| model.row(id))
                .and_then(|row| match &row.kind {
                    model::Kind::Step(step) => Some(step.tone),
                    _ => None,
                });
            println!("probe roundtrip: the live step's tone: {tone:?}");
        });
    }

    /// TASTE_PROBE_CHECK only: `TASTE_PROBE_ANCHOR=1` holds the reader's
    /// place to account. A conversation of sixty turns is drawn from its
    /// record and the view parked in the middle of it, as a reader up the
    /// history has it; then what could move it happens — rows added at the
    /// bottom, a row above the view grown taller, a row above it built
    /// again, and hundreds more rows at the bottom —
    /// and the row at the top of the view is measured before and after
    /// each, in the view's own terms.
    fn probe_anchor(self: &Rc<Self>) {
        use agent_client_protocol::v1::schema::ContentChunk;
        type Step = (&'static str, Box<dyn Fn(&Rc<ChatPane>)>);
        /// The first row reaching into the view, and where it starts.
        fn place(pane: &ChatPane) -> Option<(String, f64)> {
            let bound = pane.bound.borrow();
            let mut ids: Vec<&model::RowId> = bound.keys().collect();
            ids.sort();
            ids.into_iter().find_map(|id| {
                let (_, view) = bound.get(id)?;
                if !view.widget.is_mapped() {
                    return None;
                }
                let bounds = view.widget.compute_bounds(&pane.transcript_scroller)?;
                (bounds.y() + bounds.height() > 0.0)
                    .then(|| (format!("row {id}"), f64::from(bounds.y())))
            })
        }
        fn run(pane: Rc<ChatPane>, mut steps: Vec<Step>, before: Option<(String, f64)>) {
            if steps.is_empty() {
                return;
            }
            let (what, step) = steps.remove(0);
            step(&pane);
            glib::timeout_add_local_once(std::time::Duration::from_millis(600), move || {
                let after = place(&pane);
                let held = matches!((&before, &after),
                    (Some((a, x)), Some((b, y))) if a == b && (x - y).abs() < 1.0);
                let adjustment = pane.transcript_scroller.vadjustment();
                println!(
                    "probe anchor: {what}: {} (before {before:?}, after {after:?}, items {}; value {:.0} of {:.0}, foot {}, banner {})",
                    if held { "held" } else { "MOVED" },
                    pane.store.n_items(),
                    adjustment.value(),
                    adjustment.upper(),
                    pane.foot_room.get(),
                    pane.jump_banner.reveals_child()
                );
                run(pane, steps, after);
            });
        }
        let text = |t: String| ContentChunk::new(ContentBlock::Text(TextContent::new(t)));
        let value = |update: SessionUpdate| serde_json::to_value(update).unwrap_or_default();
        let mut records = Vec::new();
        for turn in 0..60 {
            records.push(value(SessionUpdate::UserMessageChunk(text(format!(
                "turn {turn}: and the next part?"
            )))));
            records.push(value(SessionUpdate::AgentMessageChunk(text(format!(
                "The answer to turn {turn}, long enough to wrap across the column at \
                 least once, and a second sentence to make it two lines or three."
            )))));
        }
        let pane = self.clone();
        glib::spawn_future_local(async move {
            pane.clone().draw_history(records).await;
            glib::timeout_future(std::time::Duration::from_millis(1500)).await;
            pane.stick_to_bottom.set(false);
            let adjustment = pane.transcript_scroller.vadjustment();
            adjustment.set_value((adjustment.upper() - adjustment.page_size()) / 2.0);
            glib::timeout_future(std::time::Duration::from_millis(600)).await;
            let mut before = place(&pane);
            println!(
                "probe anchor: parked, stuck {}, row {before:?}",
                pane.stick_to_bottom.get()
            );
            // Left alone, it should stay where it was put.
            let mut state = String::new();
            for tick in 0..60 {
                glib::timeout_future(std::time::Duration::from_millis(100)).await;
                let now = place(&pane);
                let adjustment = pane.transcript_scroller.vadjustment();
                let now_state = format!(
                    "foot {}, banner {}, pinned {}, page {:.0}",
                    pane.foot_room.get(),
                    pane.jump_banner.reveals_child(),
                    pane.pinned_float.is_visible(),
                    adjustment.page_size()
                );
                if now != before || now_state != state {
                    println!(
                        "probe anchor: left alone, {}ms in: {before:?} -> {now:?}; value {:.0} of {:.0}; {now_state}",
                        (tick + 1) * 100,
                        adjustment.value(),
                        adjustment.upper()
                    );
                    before = now;
                    state = now_state;
                }
            }
            let steps: Vec<Step> = vec![
                (
                    "rows added at the bottom",
                    Box::new(|pane: &Rc<ChatPane>| {
                        for n in 0..3 {
                            pane.meta_row(&format!("probe: a new step at the bottom ({n})"));
                        }
                    }),
                ),
                (
                    "a row above the view grown taller",
                    Box::new(|pane: &Rc<ChatPane>| match pane.row_above_view() {
                        Some(id) => {
                            let holder = pane
                                .bound
                                .borrow()
                                .get(&id)
                                .and_then(|(holder, _)| holder.upgrade());
                            let lines: Vec<String> = (0..12)
                                .map(|n| format!("probe: a line above the reader ({n})"))
                                .collect();
                            if let Some(holder) = holder {
                                holder.append(&gtk::Label::new(Some(&lines.join("\n"))));
                            }
                        }
                        None => println!("probe anchor: no row above the view is bound"),
                    }),
                ),
                (
                    "a row above the view built again",
                    Box::new(|pane: &Rc<ChatPane>| match pane.row_above_view() {
                        Some(id) => pane.rebuild_row(id),
                        None => println!("probe anchor: no row above the view is bound"),
                    }),
                ),
                (
                    "hundreds of rows added at the bottom",
                    Box::new(|pane: &Rc<ChatPane>| {
                        for n in 0..250 {
                            pane.meta_row(&format!("probe: another step at the bottom ({n})"));
                        }
                    }),
                ),
            ];
            run(pane, steps, before);
        });
    }

    /// TASTE_PROBE_CHECK only: the settings shade with this project's
    /// standing answers in it — the undo surface for "don't ask again".
    ///
    /// Seeded through the same book a click writes to, and never persisted:
    /// the probe's window hydrated that book from an empty state
    /// (`window.rs`), so what is posed here is real rendering of answers
    /// that exist only in this process. A screenshot run must not be able
    /// to change what a real project allows.
    #[doc(hidden)]
    fn seed_standing_for_probe(self: &Rc<Self>) {
        for (tool, answer) in [
            ("ide_search", taste_core::StandingAnswer::Allow),
            ("environment", taste_core::StandingAnswer::Allow),
            ("ide_exec", taste_core::StandingAnswer::Deny),
        ] {
            self.workspace.standing.remember(tool, answer);
        }
        // Nothing is being asked, so nothing is running either: the card
        // and the working line both stay down.
        self.stop_button.set_visible(false);
        self.set_busy(false);
        self.show_options(true);
    }

    /// TASTE_PROBE_CHECK only: `TASTE_PROBE_DOC=edit|command|prompt|changes|response|source` opens
    /// that step of the seeded transcript whole in the editor's strip — the
    /// page a truncated block opens onto (chatdoc.rs) — through the same
    /// opener the step's button uses. The window calls it after its own
    /// file opens, so the page is the selected tab when the shot is taken.
    pub fn open_probe_document(&self) {
        let Ok(kind) = std::env::var("TASTE_PROBE_DOC") else {
            return;
        };
        // Under the step's own key, so the step lights up as the tab in
        // front — the prompt has no fixed key and stays unlit here.
        let (key, doc) = match kind.as_str() {
            "edit" => (
                "probe-edit/edit-0",
                Document::Edit(edit_from(&probe_edit_diff())),
            ),
            // A submodule at a commit its parent does not record, as the
            // Dirty list opens it (`crate::submodule_diff`).
            "changes" => (
                "probe-changes",
                Document::Changes {
                    title: "amutable-typst-template 3f9a2c1…8be41d0".into(),
                    summary: "amutable-typst-template is at 8be41d0; its parent records \
                              3f9a2c1.\n\n2 commits since:\n8be41d0 Tighten the title \
                              slide's leading\n5c0e7aa Add the speaker-notes layout"
                        .into(),
                    edits: vec![
                        crate::chatdoc::Edit {
                            path: "amutable-typst-template/lib.typ".into(),
                            old: "#let title(body) = {\n  set text(size: 32pt)\n  body\n}\n"
                                .into(),
                            new: "#let title(body) = {\n  set text(size: 32pt)\n  set par(leading: 0.4em)\n  body\n}\n"
                                .into(),
                        },
                        crate::chatdoc::Edit {
                            path: "amutable-typst-template/notes.typ".into(),
                            old: String::new(),
                            new: "#let notes(body) = block(inset: 8pt, body)\n".into(),
                        },
                    ],
                    skipped: vec!["logo.png (binary)".into()],
                },
            ),
            // A response, on its rendered face — or, with `source`, on
            // the Markdown it was written in.
            "response" | "source" => (
                "probe-response",
                Document::Text {
                    title: stamp_now(),
                    body: "## Findings\n\n\
                           1. **The OIDC broker accepts an unsigned `id_token`** when the \
                           issuer's JWKS fetch times out (`brokers/oidc/verify.rs:88`).\n\
                           2. The WIT broker logs the bearer token at debug level.\n\n\
                           | Path | Audience checked |\n|---|---|\n| OIDC | yes |\n| WIT | yes |\n\n\
                           ```rust\nlet claims = verify(&token, &jwks)?;\n```\n"
                        .to_string(),
                    markdown: true,
                    role: crate::chatdoc::TextRole::Response,
                },
            ),
            "command" => (
                "probe-shell/command",
                Document::Command {
                    command: PROBE_SHELL_COMMAND.to_string(),
                    output: PROBE_SHELL_OUTPUT.to_string(),
                },
            ),
            _ => (
                "probe-doc",
                Document::Text {
                    title: stamp_now(),
                    body: "The Dirty filter jumps back to the top every time git status \
                           refreshes. Keep the scroll position across the rebuild."
                        .to_string(),
                    markdown: false,
                    role: crate::chatdoc::TextRole::Prompt,
                },
            ),
        };
        self.opener(key, doc)();
    }

    /// TASTE_PROBE_CHECK only: a finished answer with a three-column table
    /// of sentence-long cells, long enough to be clipped — the reply whose
    /// row once stood a page tall below its last line (2026-10-04).
    #[doc(hidden)]
    fn seed_table_for_probe(self: &Rc<Self>) {
        let mut text = String::from(
            "Re-ran the red-team set against both rule files:\n\n\
             | Request | Original rules | New rules |\n|---|---|---|\n",
        );
        for (name, before, after) in [
            ("rt1 token in query string", "403", "403"),
            ("rt2 token in JSON body", "403", "403"),
            ("rt3 token split across two parameters", "403", "403"),
            ("rt9 malformed multipart", "403", "403"),
            (
                "rt10 token in benign value",
                "403 (intended FP)",
                "403 (intended FP)",
            ),
            (
                "rt11 invalid JSON, no token",
                "200 — passes to Drupal",
                "403 (rule 1750003)",
            ),
        ] {
            text.push_str(&format!("| {name} | {before} | {after} |\n"));
        }
        text.push_str(
            "\nThe only request the original let through and the new one blocks is rt11 — \
             syntactically invalid JSON with no token in it. That's a malformed request, not \
             an exploit; Drupal just answers it with an empty preview.\n\n\
             So the new rules' value is **not** that they fix a bypass — the red-team \
             conclusion was that the original had none. What they buy is structural, and it \
             matters for how you'd phrase it to the security team:\n\n",
        );
        // From 5, so the list crosses from one digit to two: its periods
        // stand in one column (`markdown_view::figure_pad`).
        for n in 5..=12 {
            text.push_str(&format!(
                "{n}. A point about the rules' structure, long enough to wrap in a narrow \
                 column, number {n}.\n"
            ));
        }
        self.render_update(SessionUpdate::AgentMessageChunk(
            agent_client_protocol::v1::schema::ContentChunk::new(ContentBlock::Text(
                TextContent::new(text),
            )),
        ));
        self.finalize_stream();
    }

    /// TASTE_PROBE_CHECK only: a finished answer with pictures — two side by
    /// side in a table, one alone, a diagram, and one whose file is gone —
    /// all of which a transcript's row once drew 0px tall (2026-12-31).
    #[doc(hidden)]
    fn seed_pictures_for_probe(self: &Rc<Self>) {
        let text = "The page is finished.\n\n\
             | Before | After |\n|---|---|\n\
             | ![Before](docs/screenshots/hero.png) | ![After](docs/screenshots/review.png) |\n\n\
             **On its own**\n\n![The search view](docs/screenshots/search.png)\n\n\
             ```mermaid\ngraph LR; Read-->Decode-->Draw;\n```\n\n\
             ![A shot since deleted](docs/screenshots/gone.png)\n\n\
             That is all of them.";
        self.render_update(SessionUpdate::AgentMessageChunk(
            agent_client_protocol::v1::schema::ContentChunk::new(ContentBlock::Text(
                TextContent::new(text),
            )),
        ));
        self.finalize_stream();
    }

    /// TASTE_PROBE_CHECK only: the agent's questions on the card — two, as
    /// the pinned adapter sends an AskUserQuestion of them (one choice with
    /// described options, one of several), behind the call's own step —
    /// through `handle_event`, as the permission probe goes.
    #[doc(hidden)]
    fn seed_questions_for_probe(self: &Rc<Self>) {
        let mut ask =
            agent_client_protocol::v1::schema::ToolCall::new("probe-ask", "Asking for your input");
        ask.kind = ToolKind::Other;
        ask.status = ToolCallStatus::InProgress;
        self.render_update(SessionUpdate::ToolCall(ask));
        let (reply, _) = tokio::sync::oneshot::channel();
        self.handle_event(SessionEvent::Elicitation {
            request: probe_questions("probe-ask"),
            reply,
        });
    }

    /// TASTE_PROBE_CHECK only: the question card answered as a person
    /// answers it — the card's indicators at `ticks`, by their place on it,
    /// turned on, `own` typed into its first box, which picks that box's
    /// own option — and then Answer.
    fn answer_card_for_probe(self: &Rc<Self>, ticks: &[usize], own: Option<&str>) {
        fn walk(
            widget: &gtk::Widget,
            checks: &mut Vec<gtk::CheckButton>,
            entries: &mut Vec<gtk::Entry>,
        ) {
            if let Some(check) = widget.downcast_ref::<gtk::CheckButton>() {
                checks.push(check.clone());
            }
            if let Some(entry) = widget.downcast_ref::<gtk::Entry>() {
                entries.push(entry.clone());
                return;
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                walk(&current, checks, entries);
                child = current.next_sibling();
            }
        }
        let (mut checks, mut entries) = (Vec::new(), Vec::new());
        if let Some(card) = self.permission_bar.child() {
            walk(&card, &mut checks, &mut entries);
        }
        for &at in ticks {
            if let Some(check) = checks.get(at) {
                check.set_active(true);
            }
        }
        if let (Some(own), Some(entry)) = (own, entries.first()) {
            entry.set_text(own);
        }
        self.answer_questions(true);
    }

    /// TASTE_PROBE_CHECK only: `words` sent as the user's prompt and taken
    /// by the agent, recorded as a send records it — the probe has no agent
    /// to send to.
    fn send_for_probe(self: &Rc<Self>, words: &str) {
        self.finalize_stream();
        let id = new_prompt_id();
        self.show_prompt(&id, words, &[], model::Delivery::Sent);
        for record in prompt_records(&id, &[ContentBlock::Text(TextContent::new(words))]) {
            self.record(record);
        }
        self.take_prompt(&id, None);
    }

    /// TASTE_PROBE_CHECK only: put a real permission request on screen.
    ///
    /// Through `handle_event`, not by poking the labels: a fixture that sets
    /// the card's text directly is a fixture that keeps looking right after
    /// the code that builds the card stops working. What is shot here is the
    /// same path an agent's `session/request_permission` takes, reply channel
    /// and all — the receiver is dropped on the spot, which is what any
    /// unanswered request does anyway.
    ///
    /// The variants are the card's shapes: an untyped ask whose title is the
    /// whole question (the devcontainer consent gate the design is built
    /// around — the agent authored the config, applying it is the user's
    /// move), a command, and a file edit carrying its diff.
    #[doc(hidden)]
    fn seed_permission_for_probe(self: &Rc<Self>, variant: &str) {
        use agent_client_protocol::v1::schema::{
            Content, Diff, PermissionOption, PermissionOptionKind, RequestPermissionRequest,
            ToolCallUpdate, ToolCallUpdateFields, ToolKind,
        };
        let mut fields = ToolCallUpdateFields::new();
        // The agent's own option names, which is what the buttons say, and
        // the KINDS behind them, which is what the card was getting wrong:
        // an agent offering a standing answer had it dropped, so a fixture
        // carrying only `AllowOnce`/`RejectOnce` was a fixture that went on
        // looking right (i-0025). `always`/`never` are `None` for a request
        // that really offers only the pair.
        let mut always: Option<&str> = None;
        let mut never: Option<&str> = None;
        let (allow, deny) = match variant {
            "permission" => {
                fields.kind = Some(ToolKind::Execute);
                fields.title = Some("cargo test -p taste-app --all-features filetree".into());
                // All four, which is the widest a card ever gets — and the
                // shape that says a standing NO is an answer too.
                always = Some("Allow, don't ask again");
                never = Some("Never allow");
                ("Allow", "Reject")
            }
            // The complaint itself (David, 2026-09-13: "Auto mode is still
            // asking me to review read-only ops"): one of the IDE's own
            // reads, with the three answers Claude Code offers for it. This
            // is the one card whose standing answer the IDE keeps for the
            // project, so it is the one that says so under the buttons.
            "permission-standing" => {
                fields.kind = Some(ToolKind::Search);
                fields.title = Some("mcp__taste-ide__ide_search".into());
                always = Some("Allow, don't ask again");
                ("Allow", "Reject")
            }
            "permission-edit" => {
                fields.kind = Some(ToolKind::Edit);
                fields.title = Some("Edit crates/taste-app/src/filetree.rs".into());
                fields.locations = Some(vec![
                    agent_client_protocol::v1::schema::ToolCallLocation::new(
                        "crates/taste-app/src/filetree.rs",
                    ),
                ]);
                let mut diff = Diff::new(
                    std::path::PathBuf::from("crates/taste-app/src/filetree.rs"),
                    "    let offset = adjustment.value();\n    \
                     let result = apply();\n    \
                     glib::idle_add_local_once(move || adjustment.set_value(offset));\n",
                );
                diff.old_text = Some(
                    "    let offset = adjustment.value();\n    \
                     let result = apply();\n    \
                     adjustment.set_value(offset);\n"
                        .into(),
                );
                fields.content = Some(vec![ToolCallContent::Diff(diff)]);
                // Three, which is what Claude Code offers for an edit — and
                // the case that has to be looked at with a diff above it,
                // since the answers are what the card ends on.
                always = Some("Allow all edits to this file");
                ("Allow", "Deny")
            }
            // A destructive tool of the IDE's own with no kind to lean on,
            // so the tool's sentence is the question and what dies is the
            // body — the coordinator's destroy, which is what such a card
            // is about now that a rebuild asks nobody.
            _ => {
                fields.title = Some("mcp__taste-ide__environment_destroy".into());
                fields.content = Some(vec![ToolCallContent::Content(Content::new(
                    ContentBlock::Text(TextContent::new(
                        "Remove environment i-0004 — its clone, container, and volumes. \
                         Its branch agents/i-0004 has 3 commits the user has not merged.",
                    )),
                ))]);
                ("Allow", "Deny")
            }
        };
        // Reject first, deliberately: option order in a request means
        // nothing, and the card's order is the card's own.
        let mut options = vec![
            PermissionOption::new("deny", deny, PermissionOptionKind::RejectOnce),
            PermissionOption::new("allow", allow, PermissionOptionKind::AllowOnce),
        ];
        if let Some(always) = always {
            options.push(PermissionOption::new(
                "always",
                always,
                PermissionOptionKind::AllowAlways,
            ));
        }
        if let Some(never) = never {
            options.push(PermissionOption::new(
                "never",
                never,
                PermissionOptionKind::RejectAlways,
            ));
        }
        let request = RequestPermissionRequest::new(
            "probe-session",
            ToolCallUpdate::new("probe-permission", fields),
            options,
        );
        let (reply, _) = tokio::sync::oneshot::channel();
        self.handle_event(SessionEvent::Permission { request, reply });
    }

    /// TASTE_PROBE_CHECK only: open a tool card, so the screenshot shows its
    /// content and not just a row of collapsed headers.
    #[doc(hidden)]
    /// `TASTE_PROBE_SCROLL=1`: the transcript filled to its row cap with
    /// the probe's own mix — prose with a list and a code block, a shell
    /// step opened on its output, an edit opened on its diff — then
    /// scrolled top to bottom and back up in 240 frames each way, and two
    /// things printed per pass: each frame's work, from the frame clock's
    /// update to its after-paint, and the time between frames, which is
    /// what a person sees as smooth or not. GTK's own phases are not split
    /// out: a handler connected here runs after GTK's for the same signal,
    /// so it cannot time them. Meaningful on the machine that reported the
    /// lag — software rendering in a container measures llvmpipe — and in
    /// the build that is run (pair with `TASTE_PROBE_DELAY_MS=60000`, so
    /// the shot waits for it).
    fn seed_scroll_bench_for_probe(self: &Rc<Self>) {
        use agent_client_protocol::v1::schema::{ContentChunk, ToolCall, ToolKind};
        let prose = "Reproduced it. `refresh_status` rebuilds the row model, and the \
                     `ListView` drops its adjustment when the factory is reset.\n\n\
                     So the offset has to be **read before** the rebuild and restored \
                     *after* the rows bind — restoring it inline lands while the list \
                     is still empty and does nothing.\n\n\
                     - `keep_scroll` wraps the rebuild\n\
                     - the offset is restored on the next idle tick\n\n\
                     ```rust\nfn keep_scroll(adj: &gtk::Adjustment, rebuild: impl FnOnce()) {\n    \
                     let value = adj.value();\n    rebuild();\n    \
                     glib::idle_add_local_once(move || adj.set_value(value));\n}\n```\n";
        // `=prose`, `=shell`, `=edit` fill it with that kind of row alone,
        // which is how the row type a cost belongs to is found.
        let only = std::env::var("TASTE_PROBE_SCROLL").unwrap_or_default();
        let wants =
            |kind: &str| !matches!(only.as_str(), "prose" | "shell" | "edit") || only == kind;
        // `TASTE_PROBE_SCROLL_ROWS` fills fewer than the cap: a cost that
        // scales with the row count is a walk over every row each frame.
        // `TASTE_PROBE_SCROLL_CLOSED=1` leaves the steps closed, as a
        // conversation has them until one is opened: what reading one costs,
        // rather than the most a row can.
        let open = std::env::var_os("TASTE_PROBE_SCROLL_CLOSED").is_none();
        let cap = std::env::var("TASTE_PROBE_SCROLL_ROWS")
            .ok()
            .and_then(|rows| rows.parse().ok())
            .unwrap_or(200);
        let mut index = 0;
        while self.model.borrow().rows().len() < cap {
            if wants("prose") {
                self.render_update(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                    ContentBlock::Text(TextContent::new(prose)),
                )));
                // Closed as a message, as the next step would close it.
                self.finalize_stream();
            }
            if !wants("shell") && !wants("edit") {
                index += 1;
                continue;
            }
            let id = format!("bench-shell-{index}");
            let mut shell = ToolCall::new(id.clone(), PROBE_SHELL_COMMAND);
            shell.kind = ToolKind::Execute;
            shell.status = ToolCallStatus::Completed;
            shell.content = vec![ToolCallContent::Content(
                agent_client_protocol::v1::schema::Content::new(ContentBlock::Text(
                    TextContent::new(PROBE_SHELL_OUTPUT),
                )),
            )];
            if wants("shell") {
                self.render_update(SessionUpdate::ToolCall(shell));
                if open {
                    self.expand_tool_card_for_probe(&id);
                }
            }
            if wants("edit") {
                let id = format!("bench-edit-{index}");
                let mut edit = ToolCall::new(id.clone(), "Edit crates/taste-app/src/filetree.rs");
                edit.kind = ToolKind::Edit;
                edit.status = ToolCallStatus::Completed;
                edit.content = vec![ToolCallContent::Diff(probe_edit_diff())];
                self.render_update(SessionUpdate::ToolCall(edit));
                if open {
                    self.expand_tool_card_for_probe(&id);
                }
            }
            index += 1;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_secs(3), move || {
            if let Some(pane) = weak.upgrade() {
                pane.run_scroll_bench();
            }
        });
    }

    fn run_scroll_bench(self: &Rc<Self>) {
        use std::time::Instant;
        *self.probe_builds.borrow_mut() = Some(HashMap::new());
        let pane = Rc::downgrade(self);
        let Some(clock) = self.list.frame_clock() else {
            println!("scroll bench: no frame clock");
            return;
        };
        let adjustment = self.transcript_scroller.vadjustment();
        adjustment.set_value(0.0);
        self.stick_to_bottom.set(false);
        // Per frame: (work, interval since the previous frame's end), ms.
        let started_frame: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
        let last_end: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
        let frames: Rc<RefCell<Vec<(f64, f64)>>> = Rc::new(RefCell::new(Vec::new()));
        let ms = |a: Instant, b: Instant| b.duration_since(a).as_secs_f64() * 1000.0;
        let handlers = {
            let start = started_frame.clone();
            let update = clock.connect_update(move |_| start.set(Some(Instant::now())));
            let (start, last, f) = (started_frame.clone(), last_end.clone(), frames.clone());
            let after = clock.connect_after_paint(move |_| {
                let now = Instant::now();
                if let Some(begun) = start.take() {
                    let interval = last.get().map(|end| ms(end, now)).unwrap_or(0.0);
                    f.borrow_mut().push((ms(begun, now), interval));
                }
                last.set(Some(now));
            });
            [update, after]
        };
        let handlers = RefCell::new(Some(handlers));
        let started = Instant::now();
        // The whole length in 240 frames, at least 40px a frame: a full
        // transcript is tens of thousands of pixels.
        let step = ((adjustment.upper() - adjustment.page_size()) / 240.0).max(40.0);
        println!(
            "scroll bench: {} rows, {:.0}px tall, {step:.0}px a frame; the list is {}px",
            self.model.borrow().rows().len(),
            adjustment.upper(),
            self.list.height(),
        );
        // Down, then back up: the first pass is every row's first time on
        // screen, the second is rows that have all been shown before.
        let going_up = Cell::new(false);
        let down_frames: RefCell<Vec<(f64, f64)>> = RefCell::new(Vec::new());
        // A list's extent is its estimate until it has measured every row,
        // so the end it is scrolled towards moves as it goes: each way ends
        // at the end or after as many frames as the length should take,
        // twice over, whichever is first.
        let ticks = Cell::new(0u32);
        self.transcript_scroller.add_tick_callback(move |_, clock| {
            let bottom = adjustment.upper() - adjustment.page_size();
            ticks.set(ticks.get() + 1);
            if !going_up.get() {
                if adjustment.value() < bottom && ticks.get() < 480 {
                    adjustment.set_value((adjustment.value() + step).min(bottom));
                    return glib::ControlFlow::Continue;
                }
                going_up.set(true);
                ticks.set(0);
                *down_frames.borrow_mut() = std::mem::take(&mut *frames.borrow_mut());
                return glib::ControlFlow::Continue;
            }
            if adjustment.value() > 0.0 && ticks.get() < 480 {
                adjustment.set_value((adjustment.value() - step).max(0.0));
                return glib::ControlFlow::Continue;
            }
            if let Some(handlers) = handlers.borrow_mut().take() {
                for handler in handlers {
                    clock.disconnect(handler);
                }
            }
            let quantiles = |mut v: Vec<f64>| -> (f64, f64, f64) {
                if v.is_empty() {
                    return (0.0, 0.0, 0.0);
                }
                v.sort_by(|a, b| a.total_cmp(b));
                let at = |q: f64| v[((v.len() as f64 - 1.0) * q).round() as usize];
                (at(0.5), at(0.95), v[v.len() - 1])
            };
            for (label, frames) in [
                ("down", down_frames.borrow().clone()),
                ("up", frames.borrow().clone()),
            ] {
                let work = quantiles(frames.iter().map(|f| f.0).collect());
                let gap = quantiles(frames.iter().skip(1).map(|f| f.1).collect());
                println!(
                    "scroll bench {label}: {} frames; ms p50/p95/max — work {:.1}/{:.1}/{:.1}, \
                     between frames {:.1}/{:.1}/{:.1}",
                    frames.len(),
                    work.0,
                    work.1,
                    work.2,
                    gap.0,
                    gap.1,
                    gap.2,
                );
            }
            // Each kind of row's build, and how much of the work the
            // frames did it was.
            if let Some(builds) = pane.upgrade().and_then(|pane| pane.probe_builds.take()) {
                let mut kinds: Vec<_> = builds.into_iter().collect();
                kinds.sort_by(|a, b| a.0.cmp(b.0));
                let mut built = 0.0;
                for (kind, times) in kinds {
                    built += times.iter().sum::<f64>();
                    let count = times.len();
                    let (p50, p95, max) = quantiles(times);
                    println!(
                        "scroll bench build {kind}: {count} built; ms p50/p95/max {p50:.2}/{p95:.2}/{max:.2}"
                    );
                }
                let worked: f64 = down_frames
                    .borrow()
                    .iter()
                    .chain(frames.borrow().iter())
                    .map(|f| f.0)
                    .sum();
                println!(
                    "scroll bench: {built:.0}ms building rows of {worked:.0}ms of frame work"
                );
            }
            println!(
                "scroll bench: done in {:.1}s",
                started.elapsed().as_secs_f64()
            );
            glib::ControlFlow::Break
        });
    }

    fn expand_tool_card_for_probe(&self, id: &str) {
        let row = self.model.borrow().step_row(id);
        if let Some(row) = row {
            self.set_step_expanded(row, true);
        }
    }

    /// Put the caret in this chat's composer. Called when its tab becomes
    /// the selected one: a chat is a conversation, and the thing you do with
    /// a conversation you have just switched to is type into it.
    pub fn focus_composer(self: &Rc<Self>) {
        let hook = self.on_focus_composer.borrow().clone();
        if let Some(hook) = hook {
            hook(self.clone());
        }
    }

    /// Open the Utilization tab with a conversation's worth of figures in
    /// it.
    ///
    /// The session half is fabricated here because a probe never runs a
    /// turn; the subscription half comes from the console's own probe
    /// snapshot, through the same hook a real observation would take. So
    /// what this shot shows is the real rendering of a fake reading,
    /// which is the only kind a screenshot can honestly have.
    /// `open` puts the Utilization face in front; the consolidated shots
    /// want the numbers WITHOUT it, because what they are checking is the
    /// badge on the grafted tab while the transcript is the thing on
    /// screen — which is the only slot the badge has once the toggle strip
    /// is gone.
    pub fn seed_utilization_for_probe(&self, open: bool) {
        self.context_limit.set(200_000);
        // Two thirds in: the frame this fixture is for is about how much
        // room is left, and a conversation with plenty of it photographs
        // the one state where nothing on this tab has anything to say —
        // no badge on the toggle, a bar barely off its left edge. At 66%
        // the verdict reads "filling up" and the traffic dot is amber,
        // which is the answer this tab exists to give.
        self.context_used.set(132_400);
        *self.session_usage.borrow_mut() = Some(
            Usage::new(74_200, 61_400, 12_800)
                .thought_tokens(6_100u64)
                .cached_read_tokens(940_000u64)
                .cached_write_tokens(52_000u64),
        );
        *self.session_cost.borrow_mut() = Some((0.55, "USD".into()));
        // The header's first gauge reads the same fraction a live
        // UsageUpdate would hand it, so the frame shows the pair — this
        // one and the subscription beside it — as the one drawing they are.
        self.set_context_gauge(132_400, None);
        if open {
            self.usage_tab.set_active(true);
        }
        self.refresh_usage();
    }

    /// `TASTE_PROBE_CUSTOM=1`: pose this chat as Claude Code (Custom).
    ///
    /// The header and the settings shade are the surfaces that say a turn
    /// is not going to Anthropic, and the state they say it in is one no
    /// screenshot can reach otherwise — it needs a provisioned
    /// custom-model file and a server at the other end of it. This goes
    /// through the real [`ChatPane::set_agent_id`], so what the frame shows
    /// is the rendering the running app would do for that agent, with no
    /// file behind it: the row says so.
    pub fn seed_custom_upstream_for_probe(&self) {
        self.set_agent_id(taste_acp::CLAUDE_CODE_CUSTOM);
    }

    /// `TASTE_PROBE_CUSTOM=models`: the Model row's chooser open on a
    /// hosted provider's list, which otherwise needs a provisioned key
    /// and the provider answering. The ids are Fireworks' shape; nothing
    /// is asked of anyone.
    pub fn pose_custom_models_for_probe(&self) {
        self.probe_posed_choices.set(true);
        self.custom_form
            .endpoint
            .set_text("https://api.fireworks.ai/inference");
        self.custom_form
            .model
            .set_text("accounts/fireworks/models/glm-5p3");
        let ids: Vec<String> = [
            "deepseek-v3p2",
            "glm-5p2",
            "glm-5p3",
            "gpt-oss-120b",
            "gpt-oss-20b",
            "kimi-k2p6-instruct",
            "llama4-maverick-instruct-basic",
            "qwen3p5-coder-480b-a35b-instruct",
            "qwen3p5-235b-a22b-thinking",
        ]
        .iter()
        .map(|id| format!("accounts/fireworks/models/{id}"))
        .collect();
        self.custom_form.show_choices(&ids);
        self.custom_form.chooser.popup();
    }

    /// `TASTE_PROBE_CREDENTIAL=work`: pose this project as provisioned
    /// with a credential the user named.
    ///
    /// The header slot and the Utilization row it fills are unreachable
    /// otherwise — they need a provisioned account, and writing a
    /// credential file into the user's state directory to take a picture
    /// of it is not a thing this app will do. Everything downstream of the
    /// fixture is the real rendering: `draw_quota_gauge` and
    /// `refresh_plan_usage` read it exactly where they read the proxy's
    /// answer in a running IDE.
    pub fn seed_credential_for_probe(self: &Rc<Self>, label: &str) {
        *self.probe_identity.borrow_mut() = Some(label.to_string());
        self.draw_quota_gauge();
        self.refresh_plan_usage();
    }

    /// Fill the card with one radio per answer the agent offered, and
    /// Answer.
    ///
    /// Rebuilt per request rather than relabelled, because the SET of
    /// answers is the agent's to choose: two for most calls, three when it
    /// offers a standing yes, four when it offers a standing no as well.
    /// The old card had two buttons and took `allow_option`/`reject_option`
    /// for them, which prefer the one-shot — so an agent offering "yes",
    /// "yes, and don't ask again" and "no" had the middle answer silently
    /// dropped, and nothing the user could click ever stopped the asking
    /// (i-0025).
    ///
    /// Radios, as the question card has its options, not a button each: a
    /// standing answer's name is a sentence ("Yes, and don't ask again for
    /// Update From Main commands"), and a button does not wrap, so the
    /// card took the width it needed and pushed the whole column past the
    /// window's edge (David, 2026-10-27: "Switch permissions to also use the
    /// question radio format, which wraps better"). Top-down from the
    /// one-shot yes, the likeliest, which is picked to start with, as the
    /// suggested replies pick theirs: Answer sends the one picked.
    fn build_permission_answers(self: &Rc<Self>, request: &RequestPermissionRequest) {
        self.permission_answers.remove_all();
        let column = gtk::Box::new(gtk::Orientation::Vertical, 6);
        column.set_hexpand(true);
        // The radios in the detail's column, under the title, where the
        // question card has its options.
        let radios = gtk::Box::new(gtk::Orientation::Vertical, 6);
        radios.set_margin_start(PERMISSION_ICON + PERMISSION_ICON_GAP);
        column.append(&radios);
        let mut picks: Vec<(gtk::CheckButton, PermissionOptionKind)> = Vec::new();
        let mut leader: Option<gtk::CheckButton> = None;
        for option in card_options(&request.options).into_iter().rev() {
            let button = gtk::CheckButton::new();
            match &leader {
                Some(leader) => button.set_group(Some(leader)),
                None => leader = Some(button.clone()),
            }
            if option.kind == PermissionOptionKind::AllowOnce {
                button.set_active(true);
            }
            radios.append(&question_option(&button, &option.name, None, false));
            picks.push((button, option.kind));
        }
        let answer = gtk::Button::builder()
            .label("Answer")
            .css_classes(["suggested-action", "pill-action"])
            .halign(gtk::Align::End)
            .tooltip_text("Send the answer picked")
            .build();
        {
            let weak = Rc::downgrade(self);
            answer.connect_clicked(move |_| {
                let Some(pane) = weak.upgrade() else { return };
                if let Some((_, kind)) = picks.iter().find(|(button, _)| button.is_active()) {
                    pane.answer_permission(*kind);
                }
            });
        }
        column.append(&answer);
        self.permission_answers.append(&column);
        let note = permission_scope_note(request, &self.agent_name(), self.environment.as_str());
        self.permission_scope.set_visible(note.is_some());
        if let Some(note) = note {
            self.permission_scope.set_label(&note);
        }
    }

    /// One permission request from the agent: settled by the IDE if it can
    /// be (never refused, asks nobody, a standing answer, auto-approve),
    /// put on the card otherwise — or, when a card is already up, queued
    /// behind it ([`ChatPane::permission_queue`]).
    fn on_permission(
        self: &Rc<Self>,
        mut request: RequestPermissionRequest,
        reply: taste_acp::PermissionReply,
    ) {
        self.finalize_stream();
        // The question names its call by id, and may leave out the name the
        // call was reported with: it is the step's, and every reading of the
        // request below is by name when there is one (`call_key`).
        if request.tool_call.fields.name.is_none() {
            let call = request.tool_call.tool_call_id.to_string();
            let model = self.model.borrow();
            request.tool_call.fields.name =
                model.any_step(&call).and_then(|step| step.name.clone());
        }
        // An edit through the IDE's tools asks as an edit does: "Edit a
        // file?", with the file. Its title stays the tool's, which is what
        // a standing answer is kept by.
        if let Some(key) = request_key(&request).filter(|key| is_ide_edit_title(key)) {
            request.tool_call.fields.kind = Some(ToolKind::Edit);
            if let Some((content, path)) =
                ide_edit_shape(&key, request.tool_call.fields.raw_input.as_ref())
            {
                request.tool_call.fields.content = Some(content);
                request.tool_call.fields.locations = Some(vec![
                    agent_client_protocol::v1::schema::ToolCallLocation::new(path),
                ]);
            }
        }
        let title = permission_title(&request);
        let note = single_line(&title, 120);
        // What is answered without asking anyone, read the same way the
        // keeper reads it while no window is open (`taste_serve::
        // permission::settle`), in order:
        //
        // Reading where it runs is never refused (David, 2026-10-03: "We
        // should never deny 'read where it is running'"): it carries
        // nothing of the user's, it is how an agent orients itself, and a
        // refusal leaves it guessing where its commands land. Answered yes
        // before the standing answers and before any card, so neither a
        // standing no nor a question the user has not reached can turn it
        // down (`taste_mcp::never_refused`).
        //
        // A tool whose whole effect lands in the VM and is reported when
        // it ends asks nobody: the IDE answers yes before any card, and
        // says so in the transcript (`taste_mcp::asks_nobody`).
        //
        // Then the project's standing answer, before the skip-all-prompts
        // override and before the card: a standing answer is the user's
        // own decision about this exact tool, and a specific instruction
        // outranks a blanket one — which matters in the direction that
        // counts, since a standing NO must not be overridden by a switch
        // that says yes to everything. It answers with the one-shot
        // option, exactly as the override does: the standing answer is
        // the IDE's, and approving a call is not rewriting the agent's own
        // policy. An agent that offered no way to say it gets the card
        // instead: a policy is not a reason to answer a question nobody
        // asked.
        //
        // An edit through the IDE's tools runs unasked wherever Claude
        // Code's own edits do — accepting edits, auto, or bypassing — as
        // its Edit did before these tools stood in for it.
        //
        // Auto-approve only when there is something to approve WITH. A
        // request carrying no allow option is a real question, and
        // answering it by taking whatever came first is how a refusal came
        // to be announced as an approval.
        let settled = taste_serve::permission::settle(
            &request,
            &self.workspace.standing,
            self.edits_run_unasked(),
            self.auto_approve(),
        )
        .map(|(why, option)| (why, option.clone()));
        if let Some((why, option)) = settled {
            use taste_serve::permission::Settled;
            let _ = reply.send(outcome_for(&option));
            let call = request.tool_call.tool_call_id.to_string();
            match why {
                Settled::NeverRefused { tool } => {
                    self.workspace.ide.record_permission(
                        &note,
                        "approved",
                        &format!("{tool} reads where the agent runs, which is never refused"),
                    );
                }
                Settled::AsksNobody { tool } => {
                    self.note_permission(
                        call,
                        "changes-allow-symbolic",
                        format!(
                            "Allowed “{}” — {tool} runs in the VM and reports when it ends",
                            option.name
                        ),
                    );
                    self.workspace.ide.record_permission(
                        &note,
                        "approved",
                        &format!("{tool} asks nobody: its effect is in the VM and it is reported"),
                    );
                }
                Settled::Standing { tool, answer } => {
                    let allowed = matches!(answer, taste_core::StandingAnswer::Allow);
                    self.note_permission(
                        call,
                        if allowed {
                            "changes-allow-symbolic"
                        } else {
                            "changes-prevent-symbolic"
                        },
                        format!(
                            "{} “{}” — this project's standing answer for {tool}",
                            if allowed { "Allowed" } else { "Refused" },
                            option.name
                        ),
                    );
                    self.workspace.ide.record_permission(
                        &note,
                        if allowed { "approved" } else { "denied" },
                        &format!(
                            "this project's standing answer for {tool}; given on a \
                             permission card and revocable in the chat's settings"
                        ),
                    );
                }
                Settled::EditUnasked => {
                    self.note_permission(
                        call,
                        "changes-allow-symbolic",
                        format!(
                            "Allowed “{}” — edits run without asking in this mode",
                            option.name
                        ),
                    );
                    self.workspace.ide.record_permission(
                        &note,
                        "approved",
                        "an edit, in a permission mode where edits run without asking",
                    );
                }
                Settled::AutoApprove => {
                    // Name the option that was taken — "approved" was a
                    // claim about intent, and intent is not what the agent
                    // got.
                    let name = &option.name;
                    self.note_permission(
                        call,
                        "changes-allow-symbolic",
                        format!("Auto-approved “{name}”"),
                    );
                    self.workspace.ide.record_permission(
                        &note,
                        "approved",
                        &format!("auto-approve is on; took the “{name}” option"),
                    );
                }
            }
            return;
        }
        {
            // The call's own step goes amber while the question is
            // open: the timeline says where the turn stopped.
            self.mark_waiting(&request.tool_call.tool_call_id.to_string(), true);
            if self.auto_approve() {
                // Falling back to the bar beats refusing silently:
                // the user can see options we have no answer for.
                self.meta_row(&format!(
                    "auto-approve found no allow option — asking: {note}"
                ));
            }
            // The card must show enough to decide on: the question,
            // who is asking and where it lands, then the literal
            // thing — with the whole of it a hover away.
            // A card is already up: this one waits its turn behind it, and
            // comes back through this function when that one is answered —
            // so an answer given there ("don't ask again") can settle it.
            if self.card_up() {
                self.permission_queue
                    .borrow_mut()
                    .push_back((request, reply));
                return;
            }
            // The card's scope line is a permission's: what a standing
            // answer would bind. A question card left it in the error
            // colour it uses.
            self.permission_scope.remove_css_class("error");
            let face = permission_face(&request, &self.agent_name(), self.environment.as_str());
            self.permission_icon.set_icon_name(Some(face.icon));
            self.permission_label.set_label(&face.title);
            self.permission_label.set_tooltip_text(Some(&title));
            self.permission_subtitle.set_label(&face.subtitle);
            // What the card is called when it is heard rather than
            // seen: the agent's own phrasing of the ask, which is
            // more than the kind-derived question above says.
            if let Some(card) = self.permission_bar.child() {
                card.update_property(&[gtk::accessible::Property::Label(&title)]);
            }
            // One button per answer the agent offered, saying what
            // the AGENT calls it rather than a generic Allow/Deny —
            // "don't ask again" is a different answer from "yes,
            // this once" and must not read alike, or go missing.
            self.build_permission_answers(&request);
            clear_children(&self.permission_detail);
            // The specifics get said once. A request carrying a diff
            // has already named its file in the diff's own header,
            // and repeating the path above it is two answers to one
            // question.
            let has_diff = request
                .tool_call
                .fields
                .content
                .as_ref()
                .is_some_and(|content| {
                    content
                        .iter()
                        .any(|item| matches!(item, ToolCallContent::Diff(_)))
                });
            if let Some(code) = face.code.filter(|_| !has_diff) {
                self.permission_detail
                    .append(&permission_code_widget(&code));
            }
            if let Some(content) = &request.tool_call.fields.content {
                for item in content {
                    match item {
                        ToolCallContent::Diff(diff) => {
                            let edit = edit_from(diff);
                            let view = crate::chatdoc::diff_view(
                                &edit,
                                Some(DIFF_CLIP_LINES),
                                crate::chatdoc::Layout::Auto,
                            );
                            self.permission_detail.append(&crate::chatdoc::diff_header(
                                &edit,
                                view.added,
                                view.removed,
                                None,
                            ));
                            self.permission_detail.append(&view.widget);
                        }
                        // A prompt names consequences, and this is
                        // where an agent puts them — dropping it on
                        // the floor left the user consenting to a
                        // title. Set as prose, under the question it
                        // qualifies.
                        ToolCallContent::Content(block) => {
                            if let Some(text) = content_text(&block.content) {
                                self.permission_detail.append(
                                    &gtk::Label::builder()
                                        .label(text.trim())
                                        .attributes(&no_hyphens())
                                        .wrap(true)
                                        .wrap_mode(gtk::pango::WrapMode::WordChar)
                                        .max_width_chars(40)
                                        .xalign(0.0)
                                        .lines(8)
                                        .ellipsize(gtk::pango::EllipsizeMode::End)
                                        .css_classes(["caption", "dim-label"])
                                        .build()
                                        .full_text_on_hover(),
                                );
                            }
                        }
                        _ => {}
                    }
                }
            }
            self.notify(crate::notify::Moment::PermissionRequested {
                chat: self.notify_chat(),
                detail: note.clone(),
            });
            *self.pending_permission.borrow_mut() = Some((request, reply));
            self.permission_bar.set_reveal_child(true);
            // The row in the environment panel lights now, not at
            // the next refresh.
            self.note_activity();
            // Nothing is running while this is up: the working line
            // steps aside for the card that says what is really
            // happening.
            self.sync_busy_row();
        }
    }

    /// The card was answered: the next request waiting behind it, if any,
    /// goes through [`Self::on_permission`] from the top.
    fn next_permission(self: &Rc<Self>) {
        if self.card_up() {
            return;
        }
        let next = self.permission_queue.borrow_mut().pop_front();
        if let Some((request, reply)) = next {
            self.on_permission(request, reply);
            return;
        }
        let questions = self.question_queue.borrow_mut().pop_front();
        if let Some((request, reply)) = questions {
            self.on_questions(request, reply);
        }
    }

    /// Whether the card above the composer is up — a permission or the
    /// agent's questions — which is the turn waiting on the user.
    fn card_up(&self) -> bool {
        self.pending_permission.borrow().is_some() || self.pending_questions.borrow().is_some()
    }

    /// The agent's questions — Claude Code's AskUserQuestion, which the
    /// adapter sends as an ACP form elicitation — on the card above the
    /// composer: each question its options, with their descriptions, and
    /// its "Other" box; Answer sends what is filled in, Skip tells the
    /// agent the user passed (`crate::elicit`). Queued behind a card
    /// already up.
    fn on_questions(
        self: &Rc<Self>,
        request: agent_client_protocol::v1::schema::CreateElicitationRequest,
        reply: taste_acp::ElicitationReply,
    ) {
        self.finalize_stream();
        let Some(form) = crate::elicit::form(&request) else {
            // A page to open (URL mode) is not offered, so an agent sending
            // one is told no rather than left waiting.
            let _ = reply.send(
                agent_client_protocol::v1::schema::CreateElicitationResponse::new(
                    agent_client_protocol::v1::schema::ElicitationAction::Decline,
                ),
            );
            self.meta_row(&format!(
                "declined — the agent asked for something this chat cannot show: {}",
                single_line(&request.message, 120)
            ));
            return;
        };
        let kept = self.asking_kept.take();
        let mut form = form;
        if kept.is_some() {
            // Its call is long over: nothing on the rail waits on it.
            form.tool_call = None;
        } else if self.card_up() {
            self.question_queue.borrow_mut().push_back((request, reply));
            return;
        }
        if let Some(id) = &form.tool_call {
            self.mark_waiting(id, true);
        }
        let several = form.fields.len() > 1;
        self.permission_icon
            .set_icon_name(Some("dialog-question-symbolic"));
        self.permission_label.set_label(&form.message);
        self.permission_label.set_tooltip_text(Some(&form.message));
        let asked_at = kept
            .and_then(|n| self.model.borrow().kept_card(n).map(|card| card.at.clone()))
            .map(|at| model::local_time(&at, false));
        self.permission_subtitle.set_label(&match asked_at {
            Some(at) => format!("Asked at {at}, while no IDE was attached"),
            None => format!("{} · {}", self.agent_name(), self.environment.as_str()),
        });
        if let Some(card) = self.permission_bar.child() {
            card.update_property(&[gtk::accessible::Property::Label(&form.message)]);
        }
        clear_children(&self.permission_detail);
        let fields = gtk::Box::new(gtk::Orientation::Vertical, 14);
        let mut readers: Vec<(String, Box<dyn Fn() -> crate::elicit::Answer>)> = Vec::new();
        let answer_now: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
        // Said whenever an answer changes: Answer waits until every
        // question has one (`elicit::unanswered`).
        let changed: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
        let tell = |changed: &Rc<RefCell<Option<Rc<dyn Fn()>>>>| {
            let changed = changed.clone();
            move || {
                let call = changed.borrow().clone();
                if let Some(call) = call {
                    call();
                }
            }
        };
        for field in &form.fields {
            let group = gtk::Box::new(gtk::Orientation::Vertical, 6);
            // The field's short name, and — when the card asks several
            // things — the question itself, which the card's title cannot
            // be for all of them at once.
            if let Some(title) = field.title.as_ref().filter(|_| several) {
                group.append(
                    &gtk::Label::builder()
                        .label(title)
                        .xalign(0.0)
                        .wrap(true)
                        .css_classes(["caption-heading"])
                        .build(),
                );
            }
            if let Some(description) = field.description.as_ref().filter(|_| several) {
                group.append(
                    &gtk::Label::builder()
                        .label(description)
                        .xalign(0.0)
                        .wrap(true)
                        .wrap_mode(gtk::pango::WrapMode::WordChar)
                        .attributes(&no_hyphens())
                        .build(),
                );
            }
            let key = field.key.clone();
            let reader: Box<dyn Fn() -> crate::elicit::Answer> = match &field.kind {
                crate::elicit::Kind::One { choices, other }
                | crate::elicit::Kind::Many { choices, other } => {
                    let many = matches!(field.kind, crate::elicit::Kind::Many { .. });
                    let mut buttons: Vec<(gtk::CheckButton, String)> = Vec::new();
                    let mut leader: Option<gtk::CheckButton> = None;
                    for choice in choices {
                        let button = gtk::CheckButton::new();
                        if !many {
                            match &leader {
                                Some(leader) => button.set_group(Some(leader)),
                                None => leader = Some(button.clone()),
                            }
                        }
                        group.append(&question_option(
                            &button,
                            &choice.title,
                            choice.description.as_deref(),
                            many,
                        ));
                        let told = tell(&changed);
                        button.connect_toggled(move |_| told());
                        buttons.push((button, choice.value.clone()));
                    }
                    // The answer of the user's own is an option like the
                    // others: a radio in their group (a check beside them,
                    // for many), selected by focusing or typing in its box
                    // and sent only while it is (David, 2026-10-09: "A
                    // custom answer should be its own radio button,
                    // selected automatically if I focus the custom text
                    // box"). As a box under the options it read as a note
                    // on the pick, and went with one.
                    let other_row = other.as_ref().map(|_| {
                        let button = gtk::CheckButton::builder()
                            .valign(gtk::Align::Center)
                            .build();
                        if !many {
                            match &leader {
                                Some(leader) => button.set_group(Some(leader)),
                                None => leader = Some(button.clone()),
                            }
                        }
                        let entry = gtk::Entry::builder()
                            .placeholder_text("Your own answer")
                            .hexpand(true)
                            .build();
                        button.update_relation(&[gtk::accessible::Relation::LabelledBy(&[
                            entry.upcast_ref()
                        ])]);
                        let focus = gtk::EventControllerFocus::new();
                        {
                            let button = button.clone();
                            focus.connect_enter(move |_| button.set_active(true));
                        }
                        entry.add_controller(focus);
                        {
                            let button = button.clone();
                            let told = tell(&changed);
                            entry.connect_changed(move |entry| {
                                if !entry.text().is_empty() {
                                    button.set_active(true);
                                }
                                told();
                            });
                        }
                        {
                            let told = tell(&changed);
                            button.connect_toggled(move |_| told());
                        }
                        {
                            let entry = entry.clone();
                            button.connect_toggled(move |button| {
                                if button.is_active() && !entry.has_focus() {
                                    entry.grab_focus();
                                }
                            });
                        }
                        let answer_now = answer_now.clone();
                        entry.connect_activate(move |_| {
                            let go = answer_now.borrow().clone();
                            if let Some(go) = go {
                                go();
                            }
                        });
                        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                        row.add_css_class("question-option");
                        row.append(&button);
                        row.append(&entry);
                        group.append(&row);
                        (button, entry)
                    });
                    Box::new(move || {
                        let typed = other_row
                            .as_ref()
                            .filter(|(button, _)| button.is_active())
                            .map(|(_, entry)| entry.text().trim().to_string())
                            .unwrap_or_default();
                        let picked: Vec<String> = buttons
                            .iter()
                            .filter(|(button, _)| button.is_active())
                            .map(|(_, value)| value.clone())
                            .collect();
                        if many {
                            crate::elicit::Answer::Many(picked, typed)
                        } else {
                            crate::elicit::Answer::One(picked.into_iter().next(), typed)
                        }
                    })
                }
                crate::elicit::Kind::Text { .. } | crate::elicit::Kind::Number { .. } => {
                    let number = matches!(field.kind, crate::elicit::Kind::Number { .. });
                    let entry = gtk::Entry::new();
                    match &field.kind {
                        crate::elicit::Kind::Number {
                            default: Some(n), ..
                        } => entry.set_text(&n.to_string()),
                        crate::elicit::Kind::Text {
                            default: Some(text),
                        } => entry.set_text(text),
                        _ => {}
                    }
                    if number {
                        entry.set_input_purpose(gtk::InputPurpose::Number);
                    }
                    {
                        let told = tell(&changed);
                        entry.connect_changed(move |_| told());
                    }
                    if !several {
                        if let Some(title) = &field.title {
                            entry.set_placeholder_text(Some(title));
                        }
                    }
                    let answer_now = answer_now.clone();
                    entry.connect_activate(move |_| {
                        let go = answer_now.borrow().clone();
                        if let Some(go) = go {
                            go();
                        }
                    });
                    group.append(&entry);
                    Box::new(move || {
                        let text = entry.text().to_string();
                        if number {
                            crate::elicit::Answer::Number(text)
                        } else {
                            crate::elicit::Answer::Text(text)
                        }
                    })
                }
                crate::elicit::Kind::Toggle { default } => {
                    let button = gtk::CheckButton::builder()
                        .label(field.title.as_deref().unwrap_or("Yes"))
                        .active(*default)
                        .build();
                    group.append(&button);
                    Box::new(move || crate::elicit::Answer::Toggle(button.is_active()))
                }
                crate::elicit::Kind::Unsupported(kind) => {
                    group.append(
                        &gtk::Label::builder()
                            .label(format!("A {kind} field this card cannot show; left empty."))
                            .xalign(0.0)
                            .wrap(true)
                            .css_classes(["caption", "dim-label"])
                            .build(),
                    );
                    Box::new(|| crate::elicit::Answer::Text(String::new()))
                }
            };
            readers.push((key, reader));
            fields.append(&group);
        }
        // Tall forms scroll inside the card rather than push the composer
        // off the window: four questions of four described options is a
        // page.
        let scroller = gtk::ScrolledWindow::builder()
            .child(&fields)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(QUESTION_CARD_MAX_HEIGHT)
            .build();
        self.permission_detail.append(&scroller);
        let read: Rc<dyn Fn() -> std::collections::BTreeMap<String, crate::elicit::Answer>> =
            Rc::new(move || {
                readers
                    .iter()
                    .map(|(key, read)| (key.clone(), read()))
                    .collect()
            });
        self.permission_answers.remove_all();
        let skip = gtk::Button::builder()
            .label("Skip")
            .css_classes(["pill-action"])
            .tooltip_text("Tell the agent you passed on these")
            .build();
        let answer = gtk::Button::builder()
            .label("Answer")
            .css_classes(["suggested-action", "pill-action"])
            .build();
        {
            let weak = Rc::downgrade(self);
            skip.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.answer_questions(false);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            let go: Rc<dyn Fn()> = Rc::new(move || {
                if let Some(pane) = weak.upgrade() {
                    pane.answer_questions(true);
                }
            });
            *answer_now.borrow_mut() = Some(go.clone());
            answer.connect_clicked(move |_| go());
        }
        {
            // Weak both ways: the card's widgets hold this, and it must
            // not hold them back past the card.
            let form = form.clone();
            let read = Rc::downgrade(&read);
            let answer = answer.downgrade();
            let refresh: Rc<dyn Fn()> = Rc::new(move || {
                let (Some(read), Some(answer)) = (read.upgrade(), answer.upgrade()) else {
                    return;
                };
                let left = crate::elicit::unanswered(&form, &read());
                answer.set_sensitive(left.is_empty());
                answer.set_tooltip_text(
                    match left.len() {
                        0 => None,
                        1 if form.fields.len() == 1 => Some("Pick an answer first".to_string()),
                        _ => Some(format!("Still to answer: {}", left.join(", "))),
                    }
                    .as_deref(),
                );
            });
            refresh();
            *changed.borrow_mut() = Some(refresh);
        }
        self.permission_answers.append(&skip);
        self.permission_answers.append(&answer);
        self.permission_scope.set_visible(false);
        self.permission_scope.remove_css_class("error");
        self.notify(crate::notify::Moment::QuestionAsked {
            chat: self.notify_chat(),
            detail: form.message.clone(),
        });
        *self.pending_questions.borrow_mut() = Some(PendingQuestions {
            form,
            reply,
            read,
            kept,
        });
        self.permission_bar.set_reveal_child(true);
        self.note_activity();
        self.sync_busy_row();
    }

    /// The question card answered — `accept` with what is filled in, or
    /// skipped. An answer the form refuses (a required field empty, a
    /// number that is not one) keeps the card up and says why under it.
    fn answer_questions(self: &Rc<Self>, accept: bool) {
        let response = {
            let pending = self.pending_questions.borrow();
            let Some(pending) = pending.as_ref() else {
                return;
            };
            let answers = (pending.read)();
            if accept {
                match crate::elicit::accept(&pending.form, &answers) {
                    Ok(response) => Some((response, answers)),
                    Err(why) => {
                        self.permission_scope.set_label(&why);
                        self.permission_scope.add_css_class("error");
                        self.permission_scope.set_visible(true);
                        return;
                    }
                }
            } else {
                None
            }
        };
        let Some(pending) = self.pending_questions.borrow_mut().take() else {
            return;
        };
        self.clear_notification("question");
        self.permission_bar.set_reveal_child(false);
        self.permission_scope.remove_css_class("error");
        self.sync_busy_row();
        if let Some(id) = &pending.form.tool_call {
            self.mark_waiting(id, false);
        }
        self.note_activity();
        // Asked again from a kept card: the answer is a new prompt, since
        // the request it answers was settled long ago. Skipped, the card
        // stays as it was, to answer later.
        if let Some(n) = pending.kept {
            if let Some((_, answers)) = response {
                let answered = form_answered(&pending.form, Some(&answers));
                let title = self
                    .model
                    .borrow()
                    .kept_card(n)
                    .map(|card| (card.title.clone(), card.answered_then()));
                if let Some((title, then)) = title {
                    let text = format!(
                        "While no IDE was attached, you asked “{title}”, and it was {then}. \
                         My answer now:\n{}",
                        answered.text()
                    );
                    if self.send_kept_answer(text) {
                        self.kept_answered(n, "answered");
                    }
                }
            }
            self.next_permission();
            return;
        }
        // The questions as answered, kept on AskUserQuestion's step — what
        // each offered and what was picked, or that they were skipped — or
        // on a row of their own for a form of no call.
        let (response, answered) = match response {
            Some((response, answers)) => (response, form_answered(&pending.form, Some(&answers))),
            None => (crate::elicit::decline(), form_answered(&pending.form, None)),
        };
        self.answered(pending.form.tool_call.as_deref(), answered);
        let _ = pending.reply.send(response);
        self.next_permission();
    }

    /// Take the question card down unanswered, and the questions waiting
    /// behind it: their replies dropped go back as `cancel`, which is what
    /// a turn that ended, or an agent that went, leaves them.
    /// The agent took back a question it had asked (`$/cancel_request`):
    /// the permission or the questions whose reply is closed now, on the card
    /// or waiting behind it, come down unanswered, and the next one waiting
    /// goes up. Nobody refused anything, and the log says so.
    fn on_withdrawn(self: &Rc<Self>) {
        let withdrawn = |request: &RequestPermissionRequest| {
            self.workspace.ide.record_permission(
                &single_line(&permission_title(request), 120),
                "withdrawn",
                "the agent took the question back before the user answered; nobody refused it",
            );
        };
        let queued: std::collections::VecDeque<PendingPermission> = {
            let mut queue = self.permission_queue.borrow_mut();
            let (closed, open) = queue.drain(..).partition(|(_, reply)| reply.is_closed());
            *queue = open;
            closed
        };
        for (request, _) in &queued {
            withdrawn(request);
        }
        self.question_queue
            .borrow_mut()
            .retain(|(_, reply)| !reply.is_closed());
        let up = self
            .pending_permission
            .borrow()
            .as_ref()
            .is_some_and(|(_, reply)| reply.is_closed());
        if up {
            if let Some((request, _)) = self.pending_permission.borrow_mut().take() {
                self.clear_notification("permission");
                self.permission_bar.set_reveal_child(false);
                self.mark_waiting(&request.tool_call.tool_call_id.to_string(), false);
                withdrawn(&request);
            }
        }
        let asked = self
            .pending_questions
            .borrow()
            .as_ref()
            .is_some_and(|pending| pending.reply.is_closed());
        if asked {
            if let Some(pending) = self.pending_questions.borrow_mut().take() {
                self.clear_notification("question");
                self.permission_bar.set_reveal_child(false);
                if let Some(id) = &pending.form.tool_call {
                    self.mark_waiting(id, false);
                }
            }
        }
        if up || asked {
            self.note_activity();
            self.sync_busy_row();
            self.next_permission();
        }
    }

    fn drop_questions(&self) {
        if let Some(pending) = self.pending_questions.borrow_mut().take() {
            self.clear_notification("question");
            self.permission_bar.set_reveal_child(false);
            if let Some(id) = &pending.form.tool_call {
                self.mark_waiting(id, false);
            }
        }
        self.question_queue.borrow_mut().clear();
    }

    /// Answer the open request by taking the option of exactly this kind.
    ///
    /// The kind comes from the button that was clicked, so what goes over
    /// the wire is the answer the user read — `option_of_kind`, never the
    /// preferring `allow_option`, which would answer "don't ask again" with
    /// "yes, this once" and leave the user clicking a button that visibly
    /// did nothing.
    fn answer_permission(self: &Rc<Self>, kind: PermissionOptionKind) {
        self.clear_notification("permission");
        self.permission_bar.set_reveal_child(false);
        let answered = self.pending_permission.borrow_mut().take();
        // The question is off the screen, so the turn is working again (if it
        // still is): the working line comes back with it.
        self.sync_busy_row();
        if let Some((request, reply)) = answered {
            // Answered: the row stops asking, and the step's dot goes back
            // to saying how the call went.
            self.mark_waiting(&request.tool_call.tool_call_id.to_string(), false);
            self.note_activity();
            let title = single_line(&permission_title(&request), 120);
            let allowed = kind_allows(kind);
            // A declined call and a cancelled turn are different facts, and
            // agents act on the difference — send the agent's own option
            // whichever way the answer went.
            let chosen = option_of_kind(&request.options, kind);
            // The record names the option actually sent: back-to-back
            // requests look identical, and a silent answer reads as a dead
            // button.
            let outcome = match chosen {
                Some(option) => {
                    // The standing half, before the receipt, so the line in
                    // the transcript can say whether anything was kept.
                    let kept = kind_stands(kind)
                        .then(|| self.remember_standing(&request, allowed))
                        .flatten();
                    self.note_permission(
                        request.tool_call.tool_call_id.to_string(),
                        if allowed {
                            "changes-allow-symbolic"
                        } else {
                            "changes-prevent-symbolic"
                        },
                        match &kept {
                            Some(tool) => format!(
                                "{} “{}” — kept for this project ({tool})",
                                if allowed { "Approved" } else { "Denied" },
                                option.name
                            ),
                            None => format!(
                                "{} “{}”",
                                if allowed { "Approved" } else { "Denied" },
                                option.name
                            ),
                        },
                    );
                    self.workspace.ide.record_permission(
                        &title,
                        if allowed { "approved" } else { "denied" },
                        &match &kept {
                            Some(tool) => format!(
                                "the user clicked “{}” in the chat pane; kept as this \
                                 project's standing answer for {tool}",
                                option.name
                            ),
                            None => format!("the user clicked “{}” in the chat pane", option.name),
                        },
                    );
                    outcome_for(option)
                }
                None => {
                    // An anomaly, not an outcome: the agent offered nothing
                    // matching, so nobody's answer got through. That earns a
                    // line of its own.
                    self.meta_row(&format!(
                        "cancelled — no {} option offered for {title}",
                        if allowed { "allow" } else { "reject" }
                    ));
                    self.workspace.ide.record_permission(
                        &title,
                        "cancelled",
                        &format!(
                            "the user tried to {} but the request offered no \
                             matching option to say it with",
                            if allowed { "allow" } else { "reject" }
                        ),
                    );
                    RequestPermissionOutcome::Cancelled
                }
            };
            let _ = reply.send(outcome);
        }
        self.next_permission();
    }

    /// Keep the user's standing answer for the project, and say so.
    /// Returns the tool it was kept for, or `None` when nothing was.
    ///
    /// **The user answers and the IDE writes.** Nothing an agent sends
    /// reaches this: it is called from a button's click handler and from
    /// nowhere else, and the answer it records is the one the button said.
    /// The agent gets its own standing option over the wire either way —
    /// what it does with that is its business, and in this IDE it is
    /// per-environment business, since an agent's cwd is a read-only stub
    /// (`taste_acp::sandbox::ensure_workspace_stub`) and it has no project
    /// to persist into. That asymmetry is the point: the durable,
    /// project-wide half of "don't ask again" is the IDE's.
    fn remember_standing(
        &self,
        request: &RequestPermissionRequest,
        allowed: bool,
    ) -> Option<String> {
        let tool = standing_tool(request)?;
        // A standing yes to a tool that runs whatever it is handed is not a
        // permission about a tool at all. Said out loud rather than
        // swallowed: the user clicked a button expecting it to stick.
        if allowed && !taste_mcp::may_stand(&tool) {
            self.meta_row(&format!(
                "{tool} will go on asking: it runs code, so a standing yes to the \
                 tool would be a shell with no gate — only this call was allowed"
            ));
            return None;
        }
        let answer = if allowed {
            taste_core::StandingAnswer::Allow
        } else {
            taste_core::StandingAnswer::Deny
        };
        if !self.workspace.standing.remember(&tool, answer) {
            return Some(tool);
        }
        // The write is a file, so it goes off the main thread; the answer
        // itself moved in memory above and is already in force for every
        // chat in this workspace.
        let book = self.workspace.standing.clone();
        crate::runtime::runtime().spawn_blocking(move || {
            if let Err(e) = book.persist() {
                tracing::warn!("a standing permission answer could not be saved: {e}");
            }
        });
        self.refresh_standing();
        Some(tool)
    }

    /// Rebuild the settings shade's list of what this project has settled.
    ///
    /// Project state in a per-chat shade, and every row says so: this is
    /// the only settings surface a chat has, and the alternative to showing
    /// it here was not showing it at all.
    fn refresh_standing(&self) {
        self.standing_list.remove_all();
        let settled = self.workspace.standing.list();
        self.standing_group.set_visible(!settled.is_empty());
        for record in settled {
            let row = adw::ActionRow::builder()
                // Text from the agent, the repository, or an adapter:
                // never parsed as markup.
                .use_markup(false)
                .title(&record.tool)
                .subtitle(record.answer.detail())
                .build();
            let forget = gtk::Button::builder()
                .icon_name("edit-undo-symbolic")
                .tooltip_text(format!("Ask about {} again", record.tool))
                .valign(gtk::Align::Center)
                .css_classes(["flat"])
                .build();
            let tool = record.tool.clone();
            let book = self.workspace.standing.clone();
            let ide = self.workspace.ide.clone();
            let group = self.standing_group.downgrade();
            let list = self.standing_list.downgrade();
            let gone = row.downgrade();
            forget.connect_clicked(move |_| {
                if !book.forget(&tool) {
                    return;
                }
                ide.record_permission(
                    &format!("standing answer for {tool}"),
                    "cancelled",
                    "the user took this project's standing answer back in the chat's \
                     settings; the next call asks again",
                );
                let saving = book.clone();
                crate::runtime::runtime().spawn_blocking(move || {
                    if let Err(e) = saving.persist() {
                        tracing::warn!("a revoked standing answer could not be saved: {e}");
                    }
                });
                // The row goes now, without waiting for the disk: the
                // answer is already gone from the book every chat reads.
                // On an idle tick, because the button being clicked is
                // inside the row being removed.
                let (group, list, gone) = (group.clone(), list.clone(), gone.clone());
                glib::idle_add_local_once(move || {
                    let (Some(group), Some(list), Some(row)) =
                        (group.upgrade(), list.upgrade(), gone.upgrade())
                    else {
                        return;
                    };
                    list.remove(&row);
                    // The heading goes with the last row: a group titled
                    // "Standing answers" over nothing says the feature is
                    // broken rather than unused.
                    group.set_visible(list.first_child().is_some());
                });
            });
            row.add_suffix(&forget);
            self.standing_list.append(&row);
        }
    }
}

/// An edit made through the IDE's own tools (`ide_edit_file`,
/// `ide_write_file`), shaped as the edit Claude Code's own tools reported:
/// its diff, and the file — so the transcript draws a diff and the
/// permission card asks "Edit a file?", where an MCP call would otherwise
/// be a step showing its arguments. `None` until the call's input says
/// what it changes.
fn ide_edit_shape(
    title: &str,
    raw_input: Option<&serde_json::Value>,
) -> Option<(Vec<ToolCallContent>, std::path::PathBuf)> {
    let input = raw_input?;
    let path = std::path::PathBuf::from(
        input["path"]
            .as_str()
            .or_else(|| input["file_path"].as_str())?,
    );
    let diff = match mcp_tool_name(title)?.as_str() {
        "ide_edit_file" => {
            let mut diff = Diff::new(path.clone(), input["new_string"].as_str()?.to_string());
            diff.old_text = Some(input["old_string"].as_str()?.to_string());
            diff
        }
        "ide_write_file" => Diff::new(path.clone(), input["content"].as_str()?.to_string()),
        _ => return None,
    };
    Some((vec![ToolCallContent::Diff(diff)], path))
}

/// The title an edit through the IDE's tools is drawn with, as Claude
/// Code's own edits are titled: what it did, and to which file.
fn edit_title(title: &str, path: &std::path::Path) -> String {
    let verb = match mcp_tool_name(title).as_deref() {
        Some("ide_write_file") => "Write",
        _ => "Edit",
    };
    format!("{verb} {}", checkout_path(&path.to_string_lossy()))
}

/// A path an agent named, as the transcript says it: within its checkout,
/// with the environment when it is not Personal's — never the checkout's
/// place in the VM, `/var/home/core/taste/<workspace>/<environment>/…`.
fn checkout_path(path: &str) -> String {
    let guest = format!(
        "/var/home/{}/taste/",
        taste_devcontainer::provision::GUEST_USER
    );
    let Some(rest) = path.strip_prefix(&guest) else {
        return path.to_string();
    };
    let mut parts = rest.splitn(3, '/');
    let (_workspace, env, rel) = (parts.next(), parts.next(), parts.next());
    match (env, rel) {
        (Some("primary"), Some(rel)) => rel.to_string(),
        (Some(env), Some(rel)) => format!("{rel} · {env}"),
        _ => path.to_string(),
    }
}

/// `command` less a leading `cd` into an environment's own checkout — the
/// directory the IDE runs a command in already, which an agent's commands
/// so often begin with that a column of them read the same up to where
/// they are cut off. None when it begins with nothing of the kind, or with
/// a `cd` somewhere else, which is part of what it does.
fn without_checkout_cd(command: &str) -> Option<&str> {
    let rest = command.trim_start().strip_prefix("cd ")?.trim_start();
    let end = rest.find(|c: char| c.is_whitespace() || c == ';' || c == '&')?;
    let (dir, rest) = rest.split_at(end);
    let dir = dir.trim_matches(|c| c == '"' || c == '\'');
    let guest = format!(
        "/var/home/{}/taste/",
        taste_devcontainer::provision::GUEST_USER
    );
    let within = dir.strip_prefix(&guest)?.trim_end_matches('/');
    // `<workspace>/<environment>`, the checkout itself and not below it.
    if within.split('/').count() != 2 {
        return None;
    }
    let rest = rest.trim_start();
    let rest = rest
        .strip_prefix("&&")
        .or_else(|| rest.strip_prefix(';'))?
        .trim_start();
    (!rest.is_empty()).then_some(rest)
}

/// The line under the answers saying what a standing one would bind — or
/// `None` when the agent offered none and there is nothing to explain.
///
/// "Don't ask again" is worth nothing if the user cannot tell whether
/// "again" means this conversation or this project, and the two really do
/// differ here: the IDE keeps a standing answer about its own tools for
/// the whole project, and about anything else the agent is on its own.
fn permission_scope_note(
    request: &RequestPermissionRequest,
    agent: &str,
    environment: &str,
) -> Option<String> {
    let standing: Vec<PermissionOptionKind> = card_options(&request.options)
        .into_iter()
        .map(|option| option.kind)
        .filter(|kind| kind_stands(*kind))
        .collect();
    if standing.is_empty() {
        return None;
    }
    let kept = "Kept for this project — every environment, now and later. Undo it in Settings.";
    Some(match standing_tool(request) {
        Some(tool) if taste_mcp::may_stand(&tool) => kept.to_string(),
        // One of ours that runs code. The refusal is still kept — a
        // standing no is never a widening — and only the approval is not,
        // so the two halves are said separately rather than the card
        // claiming a promise in one direction it is not making in the
        // other.
        Some(tool) => {
            let refusal = standing.contains(&PermissionOptionKind::RejectAlways);
            let approval = standing.contains(&PermissionOptionKind::AllowAlways);
            let alone = format!(
                "{tool} runs code, so a standing yes is {agent}'s alone, in {environment}."
            );
            match (refusal, approval) {
                (true, true) => format!("A standing no is kept for this project. {alone}"),
                (true, false) => kept.to_string(),
                _ => alone,
            }
        }
        None => format!("Remembered by {agent} alone, in {environment}."),
    })
}

/// The text the API puts in a progress block that stands in for work a
/// turn ran out of room to finish (Claude Fable 5.1's `display: "updates"`).
/// Exact, by the documentation, so it can be recognised rather than shown.
const INTERRUPTED_THOUGHT: &str = "This part of the response was interrupted before it finished.";

/// A finished thought's header: how long it took, and what it opened with.
///
/// "Thought for 4s" alone made every block the same closed box; with a
/// progress note under it — the one thing a reader scanning back wants —
/// the header says it, ellipsized by the label rather than clipped here,
/// so the whole first line is there for a pane wide enough to show it.
fn thought_header(elapsed: std::time::Duration, thought: &str) -> String {
    let duration = thought_duration(elapsed);
    match thought.lines().map(str::trim).find(|line| !line.is_empty()) {
        Some(first) => format!("{duration} · {}", single_line(first, 200)),
        None => duration,
    }
}

/// A finished thought's duration: "Thought for 12s".
///
/// Sub-second reasoning rounds to "a moment" rather than "0s" — a duration
/// of zero reads as a bug, and the honest thing to say about 40ms of
/// thinking is that there is nothing to report.
fn thought_duration(elapsed: std::time::Duration) -> String {
    let secs = elapsed.as_secs();
    match secs {
        0 => "Thought for a moment".into(),
        1..=59 => format!("Thought for {secs}s"),
        _ => format!("Thought for {}m {}s", secs / 60, secs % 60),
    }
}

/// A duration as the transcript writes one: seconds under a minute,
/// minutes and seconds past it.
fn duration_text(duration: std::time::Duration) -> String {
    let secs = duration.as_secs_f64().round() as u64;
    match secs {
        0..=59 => format!("{secs}s"),
        _ => format!("{}m {}s", secs / 60, secs % 60),
    }
}

/// The next pane's notification key.
///
/// Process-unique and never reused, like the tab strip's ordinals and for
/// the same reason: a key that could be handed to a second pane would send
/// a notification click to the wrong conversation. Not derived from
/// anything the user or the agent can change.
fn next_notify_key() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("chat-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// A tool title is whatever the agent called the call — for a shell tool,
/// the entire script. Anywhere a title is shown AS a line (a transcript
/// note, a desktop notification) it has to be one.
/// The coordinator's acts — what it does that the user should see at a
/// glance among its reads and shells (David, 2026-09-06: "Show me in the
/// coordinator's chat the major things it does (issue creation, env
/// starting for work, review and merge/rejection)"). Matched on the
/// call's title, which for an MCP tool is its name. A call to a tool that
/// is gone — the issue tools, dropped on 2026-12-02 — is no act, and a
/// conversation that made one draws it as any other MCP step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActKind {
    /// `environment_create`
    Created,
    /// `chat_send`
    Prompted,
    /// `review_merge` — an environment's branch fast-forwarded into the
    /// user's.
    Merged,
    /// `environment_destroy`
    Destroyed,
    /// `environment_reinstantiate` — a move to a VM on the current guest
    /// release, or a rebuild on updated packages, approved.
    Migrated,
}

fn act_kind(title: &str) -> Option<ActKind> {
    match mcp_tool_name(title)?.as_str() {
        "environment_create" => Some(ActKind::Created),
        "chat_send" => Some(ActKind::Prompted),
        "review_merge" => Some(ActKind::Merged),
        "environment_destroy" => Some(ActKind::Destroyed),
        "environment_reinstantiate" => Some(ActKind::Migrated),
        _ => None,
    }
}

/// A step's title in English when the agent's title for it is a tool's
/// name: an act's headline (`act_headline`), the IDE's own tools' wording
/// (`tool_headline`), and anybody else's MCP tool as its name in words
/// with its server beside it (`humanize_tool_title`). `None` when the
/// title is already the adapter's own words — a shell command, "Read
/// filetree.rs" — which are shown as they came.
fn step_title(
    title: &str,
    input: Option<&serde_json::Value>,
    output: Option<&serde_json::Value>,
) -> Option<String> {
    if let Some(headline) = compaction_headline(title, output) {
        return Some(headline);
    }
    if let Some(kind) = act_kind(title) {
        return Some(act_headline(
            kind,
            input,
            output.and_then(act_output_json).as_ref(),
        ));
    }
    if let Some(worded) = tool_headline(title, input) {
        return Some(worded);
    }
    // A bare word is not taken for the IDE's tool here: "Bash" and "Read"
    // are the adapter's own titles, and they are already words.
    if let Some(name) = mcp_tool_name(title).filter(|_| title.contains("taste-ide")) {
        return Some(humanize_tool_title(&format!("mcp__taste-ide__{name}")));
    }
    title
        .starts_with("mcp__")
        .then(|| humanize_tool_title(title))
}

/// A compaction's step, once it has finished, by what it did: the Claude
/// Code adapter reports one as a step titled "Compact conversation" whose
/// output holds `trigger` ("automatic", "manual", or "idle" — the
/// adapter's own, sent shortly before the prompt cache's hour runs out, so
/// the next message sends the summary rather than the whole conversation
/// uncached), `preTokens`, and `postTokens` (`claude-agent-acp`'s
/// `compactionToolCall`, for a client
/// that does not take ACP's compaction updates). `None` until those
/// counts are there, which leaves the adapter's own title on a running one.
fn compaction_headline(title: &str, output: Option<&serde_json::Value>) -> Option<String> {
    if title != "Compact conversation" {
        return None;
    }
    let output = output?;
    let count = |key: &str| output.get(key).and_then(serde_json::Value::as_u64);
    let before = count("preTokens")?;
    // Short, because a step is one line in a column that can be narrow:
    // what was freed of what, and nothing a hover has to finish.
    let how = match output.get("trigger").and_then(serde_json::Value::as_str) {
        Some("automatic") => "Auto-compacted",
        Some("idle") => "Compacted while away",
        _ => "Compacted",
    };
    Some(match count("postTokens").filter(|after| *after < before) {
        Some(after) => format!(
            "{how} · {} of {} tokens freed",
            round_tokens(before - after),
            round_tokens(before),
        ),
        None => format!("{how} · from {} tokens", round_tokens(before)),
    })
}

/// What the IDE's own MCP tools are called in the transcript, in English,
/// with what they were asked where that is the point of the row.
///
/// An adapter titles an MCP call with the tool's raw name, so a turn's
/// steps read `mcp__taste-ide__ide_search` over and over (David,
/// 2026-09-08: "can we show these events in chat with human-friendly
/// language?"). These are the IDE's own tools and the IDE knows what they
/// mean; anybody else's is its name in words (`step_title`), which is as
/// much as can honestly be said of a tool we did not define.
///
/// The ones the coordinator ACTS with are cards of their own in the
/// transcript (`act_kind`, `act_headline`), which say more than a name;
/// `review_merge` and `environment_destroy` are here as well for the
/// permission card, which words a request with this.
fn tool_headline(title: &str, input: Option<&serde_json::Value>) -> Option<String> {
    let name = mcp_tool_name(title)?;
    let text = |key: &str| {
        input
            .and_then(|v| v.get(key))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    // Each takes what to say WITH the argument and what to say without
    // it: an adapter that sends the title before the arguments would
    // otherwise leave a sentence hanging on its preposition.
    let about = |with: &str, without: &str, key: &str| match text(key) {
        Some(what) => format!("{with} {what}"),
        None => without.to_string(),
    };
    let quoted = |with: &str, without: &str, key: &str| match text(key) {
        Some(what) => format!("{with} \u{201c}{what}\u{201d}"),
        None => without.to_string(),
    };
    Some(match name.as_str() {
        "ide_search" => quoted("Search the project for", "Search the project", "query"),
        "ide_semantic_search" => quoted("Search by meaning for", "Search by meaning", "query"),
        "ide_find" => quoted("Look up", "Look something up", "query"),
        "ide_references" => about("Find every use of", "Find every use of a symbol", "symbol"),
        "ide_list_files" => about("List the files in", "List the project's files", "subdir"),
        "ide_open_file" => about("Open", "Open a file", "path"),
        // As Claude Code's own Read was titled, with the file in its
        // checkout rather than at its place in the VM.
        "ide_edit_file" | "ide_write_file" => {
            let verb = if name == "ide_write_file" {
                "Write"
            } else {
                "Edit"
            };
            match text("path").or_else(|| text("file_path")) {
                Some(path) => format!("{verb} {}", checkout_path(&path)),
                None => format!("{verb} a file"),
            }
        }
        "ide_read_file" => match text("path").or_else(|| text("file_path")) {
            Some(path) => match text("pages") {
                Some(pages) => format!("Read {}, pages {pages}", checkout_path(&path)),
                None => format!("Read {}", checkout_path(&path)),
            },
            None => "Read a file".into(),
        },
        "memory_list" => "Look through the project's memory".into(),
        "memory_read" => about("Recall", "Recall a note", "name"),
        "memory_save" => about("Remember", "Remember something", "name"),
        "memory_delete" => about("Forget", "Forget a note", "name"),
        "suggest_replies" => "Offer replies".into(),
        "ide_open_files" => "Look at what is open".into(),
        "ide_selection" => "Read what the user has selected".into(),
        "ide_git_status" => "Read the working tree's git state".into(),
        "ide_sync_wait" => {
            let paths: Vec<&str> = input
                .and_then(|v| v.get("paths"))
                .and_then(serde_json::Value::as_array)
                .map(|paths| paths.iter().filter_map(serde_json::Value::as_str).collect())
                .unwrap_or_default();
            match paths.as_slice() {
                [one] => format!("Sync {} with the folder", single_line(one, 120)),
                [] => "Sync paths with the folder".into(),
                many => format!("Sync {} paths with the folder", many.len()),
            }
        }
        // The command line itself, as a shell step's title is: "Run sh"
        // named the interpreter and hid everything it was asked to do.
        "ide_exec" => match command_input_line(&name, input) {
            Some(line) => single_line(&line, 200),
            None => "Run a command".into(),
        },
        "ide_exec_output" => "Collect what that command has written".into(),
        "ide_exec_kill" => "Stop that command".into(),
        "ide_app_log" => "Read the IDE's own log".into(),
        "ide_permission_log" => "Read what has been allowed and refused".into(),
        "ide_conventions" => "Read the project's conventions".into(),
        "ide_guide" => "Read the IDE's guidance".into(),
        "environment" | "ide_environment" => "Read where it is running".into(),
        "ide_write_policy" => "Check what it may write".into(),
        "ide_screenshot" => "Photograph a pane".into(),
        "ide_widget_geometry" => "Measure a pane".into(),
        "ide_port_check" => {
            let port = input
                .and_then(|v| v.get("port"))
                .and_then(serde_json::Value::as_u64);
            match (port, text("path").filter(|path| *path != "/")) {
                (Some(port), Some(path)) => format!("Check {path} on port {port}"),
                (Some(port), None) => format!("Check port {port}'s page"),
                (None, _) => "Check a port's page".into(),
            }
        }
        "chat_status" => "Check where the other agents are".into(),
        "chat_transcript_tail" => about(
            "Read the recent messages in",
            "Read another agent's messages",
            "chat",
        ),
        "environment_list" => "Read the environments".into(),
        "review_merge" => about(
            "Fast-forward the user's branch to the work of",
            "Fast-forward the user's branch to an environment's work",
            "environment",
        ),
        "devcontainer_status" => "Read the container's state".into(),
        "devcontainer_logs" => "Read the container's log".into(),
        "devcontainer_resources" => "Read what the container is using".into(),
        "devcontainer_reload" => "Rebuild the container".into(),
        // Precise about git, which is the point of a git step's title
        // (David, 2026-10-19: "It's okay to be precise about technical
        // stuff. It's actually desirable"): the refs it moves and where,
        // never the tool's own name.
        "update_from_main" => "Update origin/* from the folder's branches".into(),
        "git_fetch" => if input
            .and_then(|input| input["ask_user"].as_bool())
            .unwrap_or(false)
        {
            "git fetch --all in the user's folder, asking for their key if it needs a touch"
        } else {
            "git fetch --all in the user's folder"
        }
        .into(),
        "publish" => {
            let ready = input
                .and_then(|v| v.get("ready"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            match (text("branch"), ready) {
                (Some(branch), true) => format!("Publish {branch} as ready for review"),
                (Some(branch), false) => format!("Publish {branch}"),
                (None, true) => "Publish this branch as ready for review".into(),
                (None, false) => "Publish this branch".into(),
            }
        }
        "environment_reinstantiate_request" => {
            "Ask to be reinstantiated on updated versions".into()
        }
        "wait" => {
            let tasks: Vec<String> = input
                .and_then(|v| v.get("tasks"))
                .and_then(serde_json::Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let commands = input
                .and_then(|v| v.get("commands"))
                .and_then(serde_json::Value::as_array)
                .map_or(0, Vec::len);
            let seconds = input
                .and_then(|v| v.get("seconds"))
                .and_then(serde_json::Value::as_u64);
            match (tasks.as_slice(), commands, seconds) {
                ([one], _, _) => format!("Wait for task {one}"),
                ([_, ..], _, _) => format!("Wait for tasks {}", tasks.join(", ")),
                ([], 1, _) => "Wait for a command".into(),
                ([], 2.., _) => "Wait for commands".into(),
                ([], 0, Some(secs)) if secs >= 60 && secs % 60 == 0 => {
                    format!("Wait {} min", secs / 60)
                }
                ([], 0, Some(secs)) => format!("Wait {secs}s"),
                ([], 0, None) => "Wait".into(),
            }
        }
        "task_list" => "List the project's tasks".into(),
        "task_run" => about("Run task", "Run a task", "name"),
        "task_monitor" => about("Watch", "Watch running work as a task", "description"),
        // A task by its name, or a background run by its id.
        "task_output" => match text("name") {
            Some(_) => about("Read the output of task", "Read a task's output", "name"),
            None => about("Read the output of", "Read a task's output", "task_id"),
        },
        "task_stop" => match text("name") {
            Some(_) => about("Stop task", "Stop a task", "name"),
            None => about("Stop", "Stop a task", "task_id"),
        },
        "flatpak_status" => "Read the Flatpak build's state".into(),
        "flatpak_logs" => "Read the Flatpak build's log".into(),
        "environment_destroy" => about(
            "Destroy environment",
            "Destroy an environment",
            "environment",
        ),
        "environment_move" => about("Move environment", "Move an environment", "environment"),
        _ => return None,
    })
}

/// Whether a tool call's content is a command's — the `IN`/`OUT` block —
/// rather than the generic wrapped-caption fallback every other kind gets.
///
/// `kind` alone is not enough to ask: it is what the AGENT'S ADAPTER
/// reports for its own built-in tools (Claude Code types its Bash tool
/// `Execute`), and `ide_exec` is an MCP tool with no kind an adapter cares
/// to give it, so a card built for one keeps its constructed default,
/// `ToolKind::Other`. It is nonetheless the one command tool this project
/// tells an agent to reach for, so the gate asks about the tool by name
/// too — the same move `act_kind` already makes for the coordinator's acts
/// (i-0017).
fn is_command_call(kind: ToolKind, title: &str) -> bool {
    kind == ToolKind::Execute || mcp_tool_name(title).is_some_and(|name| is_ide_command_tool(&name))
}

/// The IDE's own command tools: `ide_exec` runs one, `ide_exec_output`
/// collects what a backgrounded one has written since. Both belong on the
/// command path — reaching for either IS running or reading a command,
/// whatever kind the adapter typed the call with.
fn is_ide_command_tool(name: &str) -> bool {
    matches!(name, "ide_exec" | "ide_exec_output")
}

/// The `IN` line for one of the IDE's own command tools, built from what
/// the agent actually asked for. Never from the call's result: `ide_exec`'s
/// result carries the whole `podman exec --env … --workdir … <container>
/// sh -c …` wrapper (i-0016), and rendering that in the most prominent spot
/// on the card would be the opposite of hiding it.
fn command_input_line(name: &str, input: Option<&serde_json::Value>) -> Option<String> {
    let input = input?;
    match name {
        "ide_exec" => {
            // Every name the server takes the command under
            // (`taste_mcp::server`), or a call made with `cmd` asks to run
            // a command it does not show.
            let command = ["command", "program", "cmd"]
                .iter()
                .find_map(|key| input.get(*key)?.as_str())?;
            if let Some(script) = shell_script(command, input.get("args")) {
                return Some(script);
            }
            let args = input
                .get("args")
                .and_then(serde_json::Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(quote_command_arg)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|joined| !joined.is_empty());
            Some(match args {
                Some(args) => format!("{command} {args}"),
                None => command.to_string(),
            })
        }
        // No command of its own — it collects what an earlier `ide_exec`
        // started — so `IN` names the handle it was asked for.
        "ide_exec_output" => Some(format!("handle {}", input.get("handle")?)),
        _ => None,
    }
}

/// The script of a `sh -c <script>` call — what a terminal would show as
/// the line typed. `ide_exec` used to take only a program and its argv, so
/// a pipe or a `&&` reached it as `sh` with `["-c", …]`, and shown
/// literally every such step read `sh -c '…'` with its script quoted a
/// second time inside (David, 2026-09-23: "Why do I see these sh -c
/// wrappers?"). It takes a shell line now, with no `args`; this is for the
/// transcripts written before that, and an agent that still wraps by
/// habit. Only the exact shape: a shell, one flag cluster ending
/// in `c` (`-c`, `-lc`, `-euc`), and the script, with nothing after it —
/// positional parameters after the script would change what it means, so
/// that call keeps its literal form.
fn shell_script(command: &str, args: Option<&serde_json::Value>) -> Option<String> {
    let shell = command.rsplit('/').next().unwrap_or(command);
    if !matches!(shell, "sh" | "bash" | "dash" | "zsh" | "ash") {
        return None;
    }
    let args = args?.as_array()?;
    let [flags, script] = args.as_slice() else {
        return None;
    };
    let flags = flags.as_str()?;
    let cluster = flags.strip_prefix('-')?;
    if cluster.is_empty()
        || !cluster.ends_with('c')
        || !cluster.chars().all(|c| c.is_ascii_alphabetic())
    {
        return None;
    }
    Some(script.as_str()?.trim().to_string())
}

/// The `OUT` block for one of the IDE's own command tools: what the
/// command printed, as a terminal would have shown it, from the JSON the
/// tool answers the agent with. stdout, then stderr, then whatever a
/// terminal would have said about the ending — a nonzero exit, a failure to
/// run at all, clipped output, or that it is still going. `None` for a
/// result that is not that JSON (an error string, an older shape), which
/// the card then shows as it came.
fn command_console_text(result: &str) -> Option<String> {
    let value = decode_answer(result)?;
    let object = value.as_object()?;
    let text = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| object.get(*key).and_then(serde_json::Value::as_str))
            .unwrap_or("")
            .trim_end()
            .to_string()
    };
    let stdout = text(&["stdout", "stdout_so_far"]);
    let stderr = text(&["stderr", "stderr_so_far"]);
    if !object.contains_key("exit_code") && !object.contains_key("running") {
        return None;
    }
    let mut lines: Vec<String> = [stdout, stderr]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect();
    if object
        .get("output_truncated")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        lines.push("[output truncated]".into());
    }
    if let Some(failure) = object.get("failure").and_then(serde_json::Value::as_str) {
        lines.push(format!("[{}]", failure.trim()));
    }
    match object.get("exit_code").and_then(serde_json::Value::as_i64) {
        Some(0) => {}
        Some(code) => lines.push(format!("[exit code {code}]")),
        None => lines.push("[still running]".into()),
    }
    Some(lines.join("\n"))
}

/// An argument as a reader of the `IN` line would need to split it back
/// out — quoted only when it has to be, so the common case (`test`,
/// `--workspace`) stays plain.
fn quote_command_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains(|c: char| c.is_whitespace() || c == '\'') {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

/// A JSON object's fields as a reader wants them: the key in words, the
/// value in plain text — yes and no for booleans, lists joined, a long
/// hex id shortened, objects compact — and what is null or empty left
/// out. `None` for anything that is not a JSON object.
fn json_fields(text: &str) -> Option<Vec<(String, String)>> {
    use serde_json::Value;
    let Value::Object(map) = decode_answer(text)? else {
        return None;
    };
    fn words(key: &str) -> String {
        let spaced = key.replace(['_', '-'], " ");
        let mut chars = spaced.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => String::new(),
        }
    }
    fn plain(value: &Value) -> Option<String> {
        Some(match value {
            Value::Null => return None,
            Value::Bool(true) => "yes".into(),
            Value::Bool(false) => "no".into(),
            Value::Number(n) => n.to_string(),
            Value::String(s) if s.is_empty() => return None,
            // A commit id is read by its first twelve.
            Value::String(s) if s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit()) => {
                s[..12].to_string()
            }
            Value::String(s) => s.clone(),
            Value::Array(items) if items.is_empty() => return None,
            Value::Array(items) => items
                .iter()
                .map(|item| match item {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect::<Vec<_>>()
                .join(", "),
            Value::Object(_) => value.to_string(),
        })
    }
    // In the order the tool wrote them: serde_json's map sorts its keys,
    // and a result reads in the order its author put it in, so each key is
    // placed where it first appears in the text.
    let mut keyed: Vec<(usize, String, String)> = map
        .iter()
        .filter_map(|(key, value)| {
            let at = text.find(&format!("\"{key}\"")).unwrap_or(usize::MAX);
            Some((at, words(key), plain(value)?))
        })
        .collect();
    keyed.sort_by_key(|(at, _, _)| *at);
    let fields: Vec<(String, String)> = keyed.into_iter().map(|(_, k, v)| (k, v)).collect();
    (!fields.is_empty()).then_some(fields)
}

/// [`json_fields`] as a two-column list: the key dim, the value beside it.
///
/// Rows of boxes, the keys in one size group so the values stand in one
/// column — not a `GtkGrid`, which measured a wrapping value's height at
/// the value's narrowest, a character a line, whatever width it was then
/// given: a two-field answer whose value was a paragraph stood eighteen
/// hundred pixels tall under seventy-two pixels of text (David,
/// 2026-10-05: "gigantic whitespace").
fn fields_grid(fields: &[(String, String)]) -> gtk::Box {
    let list = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .css_classes(["result-fields"])
        .build();
    let keys = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);
    for (key, value) in fields {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let key = gtk::Label::builder()
            .label(key)
            .xalign(0.0)
            .yalign(0.0)
            .valign(gtk::Align::Start)
            .css_classes(["caption", "dim-label"])
            .build();
        keys.add_widget(&key);
        row.append(&key);
        row.append(
            &gtk::Label::builder()
                .label(value)
                .xalign(0.0)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .max_width_chars(40)
                .selectable(true)
                .focusable(false)
                .hexpand(true)
                .css_classes(["caption"])
                .build(),
        );
        list.append(&row);
    }
    list
}

/// An MCP tool's answer as the agent reports it: an object already, JSON
/// in a string, or a content array whose first text block is that JSON.
fn act_output_json(raw: &serde_json::Value) -> Option<serde_json::Value> {
    use serde_json::Value;
    match raw {
        Value::String(text) => decode_answer(text),
        Value::Array(blocks) => blocks
            .iter()
            .find_map(|block| block.get("text").and_then(Value::as_str))
            .and_then(decode_answer),
        Value::Object(map) => match map.get("content") {
            Some(Value::Array(blocks)) if !blocks.is_empty() => {
                act_output_json(&Value::Array(blocks.clone()))
            }
            _ => Some(raw.clone()),
        },
        _ => None,
    }
}

/// One sentence for an act, from its arguments and — once it has one —
/// its answer. Past tense only when the answer is in.
fn act_headline(
    kind: ActKind,
    input: Option<&serde_json::Value>,
    output: Option<&serde_json::Value>,
) -> String {
    let field = |value: Option<&serde_json::Value>, key: &str| {
        value
            .and_then(|v| v.get(key))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    match kind {
        ActKind::Created => {
            let name = field(input, "name").unwrap_or_else(|| "an environment".into());
            let Some(env) = field(output, "env") else {
                return format!("Creating {name}…");
            };
            let mut line = format!("Created {env} · {name}");
            if let Some(agent) = field(output, "agent").or_else(|| field(input, "agent")) {
                line.push_str(&format!(" · {agent}"));
            }
            if let Some(model) = field(output, "model").or_else(|| field(input, "model")) {
                line.push_str(&format!(" · {model}"));
            }
            line
        }
        ActKind::Merged => {
            let env = field(input, "environment").unwrap_or_else(|| "an environment".into());
            let merged = output
                .and_then(|o| o.get("merged"))
                .and_then(serde_json::Value::as_bool);
            let target = field(output, "target");
            match (merged, target) {
                (None, _) => format!("Merging {env}…"),
                (Some(true), Some(target)) => format!("Merged {env} into {target}"),
                (Some(true), None) => format!("Merged {env}"),
                (Some(false), _) => format!("Did not merge {env}"),
            }
        }
        ActKind::Destroyed => {
            let env = field(input, "environment").unwrap_or_else(|| "an environment".into());
            match output.and_then(|o| o.get("destroyed")) {
                Some(_) => format!("Destroyed {env}"),
                None => format!("Destroying {env}…"),
            }
        }
        ActKind::Migrated => {
            let env = field(input, "environment").unwrap_or_else(|| "an environment".into());
            format!("Reinstantiated {env} on updated versions")
        }
        ActKind::Prompted => {
            let chat = field(input, "chat").unwrap_or_else(|| "a chat".into());
            match field(input, "text") {
                Some(text) => format!("Prompted {chat} · {}", single_line(&text, 80)),
                None => format!("Prompted {chat}"),
            }
        }
    }
}

/// The glyph an act wears, and the tone it takes once its outcome is a
/// traffic-light fact: a merge that landed is a success. One refused is
/// not a failure — nothing changed, and its answer says what to do — so
/// it takes no tone.
fn act_icon(
    kind: ActKind,
    _input: Option<&serde_json::Value>,
    output: Option<&serde_json::Value>,
) -> (&'static str, Option<&'static str>) {
    match kind {
        ActKind::Created => ("list-add-symbolic", None),
        ActKind::Prompted => ("mail-send-symbolic", None),
        ActKind::Merged => {
            let merged = output
                .and_then(|o| o.get("merged"))
                .and_then(serde_json::Value::as_bool);
            match merged {
                Some(true) => ("checkbox-checked-symbolic", Some("success")),
                Some(false) => ("action-unavailable-symbolic", None),
                None => ("checkbox-checked-symbolic", None),
            }
        }
        ActKind::Destroyed => ("user-trash-symbolic", None),
        ActKind::Migrated => ("send-to-symbolic", None),
    }
}

pub(crate) fn single_line(text: &str, max: usize) -> String {
    let mut out = String::new();
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.chars().count() > max {
        out = out.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
    }
    out
}

/// The live shell a step's command is running in, if the roster has one.
///
/// **The command is the join.** An ACP tool call and the IDE's shell
/// roster are two different systems: the call has an id the roster never
/// sees, and the roster has an id the agent never reports. What both
/// hold is the command string, so that is what they are matched on —
/// exact, in this chat's environment, still running. Two identical
/// commands running at once is the only ambiguity, and stopping either of
/// them is what the user asked for.
/// The agent's own terminal for tool call `call`, while it runs
/// ([`taste_core::ShellEntry::terminal`]).
fn call_shell(
    roster: &taste_core::ShellRoster,
    env: &EnvironmentId,
    call: &str,
) -> Option<taste_core::ShellEntry> {
    roster
        .list(Some(env))
        .into_iter()
        .find(|entry| entry.terminal.as_deref() == Some(call) && entry.state.is_running())
}

fn running_shell(
    roster: &taste_core::ShellRoster,
    env: &EnvironmentId,
    command: &str,
) -> Option<taste_core::ShellEntry> {
    roster
        .list(Some(env))
        .into_iter()
        .find(|entry| entry.command == command && entry.state.is_running())
}

/// How one permission ask presents itself.
///
/// The card is a question, so it is shaped like one: a glyph that types the
/// ask at a glance, the question itself in heading type, one dim line saying
/// who is asking and where it lands, and — when the title is a *thing* rather
/// than a sentence — that thing set monospace below, where a command belongs.
struct PermissionFace {
    icon: &'static str,
    title: String,
    subtitle: String,
    /// The command or path itself. `None` when the title already IS the
    /// specifics, which is the untyped case: whatever the agent called the
    /// call is the best question anyone has.
    code: Option<String>,
}

/// Compose the card's face from the request, the agent's name and the
/// environment the answer applies to.
///
/// A typed call's title is the literal thing — a shell script, a path — and a
/// shell script set as a heading is a heading nobody can scan. So a typed
/// call asks about its KIND and shows the thing underneath; an untyped one
/// has no shape to lean on and asks in the agent's own words.
fn permission_face(
    request: &RequestPermissionRequest,
    agent: &str,
    environment: &str,
) -> PermissionFace {
    let detail = permission_title(request);
    // A call that names a file has said the exact thing better than its own
    // title does ("Edit a file? / Edit …/filetree.rs" says "edit" twice).
    let location = request
        .tool_call
        .fields
        .locations
        .as_ref()
        .and_then(|locations| locations.first())
        .map(|location| location.path.display().to_string());
    // The IDE's own tools come over MCP, where no adapter has a kind to
    // give them — so `ide_exec` asked "Ide Exec (IDE)", with the command it
    // wanted to run nowhere on the card. Read by name, the way the
    // transcript's steps already are (`is_command_call`).
    let key = request_key(request).unwrap_or_default();
    let raw_input = request.tool_call.fields.raw_input.as_ref();
    let ide_tool = mcp_tool_name(&key);
    if let Some(name) = ide_tool.as_deref().filter(|name| is_ide_command_tool(name)) {
        return PermissionFace {
            icon: "utilities-terminal-symbolic",
            title: "Run a command?".into(),
            subtitle: format!("{agent} · {environment}"),
            code: Some(command_input_line(name, raw_input).unwrap_or(detail)),
        };
    }
    let detail = tool_headline(&key, raw_input).unwrap_or(detail);
    let (icon, question) = match request.tool_call.fields.kind {
        Some(ToolKind::Execute) => ("utilities-terminal-symbolic", Some("Run a command?")),
        Some(ToolKind::Edit) => ("document-edit-symbolic", Some("Edit a file?")),
        Some(ToolKind::Delete) => ("user-trash-symbolic", Some("Delete a file?")),
        Some(ToolKind::Move) => ("document-save-as-symbolic", Some("Move a file?")),
        Some(ToolKind::Read) => ("text-x-generic-symbolic", Some("Read a file?")),
        Some(ToolKind::Search) => ("system-search-symbolic", Some("Search the project?")),
        Some(ToolKind::Fetch) => (
            "network-transmit-receive-symbolic",
            Some("Fetch from the network?"),
        ),
        Some(ToolKind::SwitchMode) => ("view-refresh-symbolic", Some("Switch mode?")),
        // Think and Other alike: no kind to name, so the agent's title is
        // the question and there is nothing left to put underneath.
        _ => ("dialog-question-symbolic", None),
    };
    // The pane's header already names this pair, but a card that appears
    // mid-scroll is read where it sits: with one chat per environment, the
    // environment is always known, and the question says whose it is.
    let subtitle = format!("{agent} · {environment}");
    match question {
        Some(question) => PermissionFace {
            icon,
            title: question.to_string(),
            subtitle,
            // A command is its own best description; anything else says the
            // path it is about when it named one.
            code: Some(match request.tool_call.fields.kind {
                Some(ToolKind::Execute) => detail,
                _ => location.unwrap_or(detail),
            }),
        },
        None => PermissionFace {
            icon,
            title: detail,
            subtitle,
            code: None,
        },
    }
}

fn permission_title(request: &RequestPermissionRequest) -> String {
    let raw = request
        .tool_call
        .fields
        .title
        .clone()
        .unwrap_or_else(|| "a tool call".into());
    humanize_tool_title(&raw)
}

/// `mcp__taste-ide__devcontainer_status` → "Devcontainer Status (IDE)".
/// Raw tool ids are for wires, not people.
fn humanize_tool_title(raw: &str) -> String {
    let Some(rest) = raw.strip_prefix("mcp__") else {
        return raw.to_string();
    };
    let (server, tool) = match rest.split_once("__") {
        Some(parts) => parts,
        None => ("", rest),
    };
    let mut words: Vec<String> = tool
        .split(['_', '-'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        words.push(tool.to_string());
    }
    let name = words.join(" ");
    if server.contains("taste") {
        format!("{name} (IDE)")
    } else {
        format!("{name} ({server})")
    }
}

/// One run of terminal output carrying a single SGR style.
#[derive(Debug, PartialEq)]
pub(crate) struct AnsiSpan {
    pub(crate) text: String,
    /// SGR foreground colour index (0–15), when one is in force.
    pub(crate) color: Option<u8>,
    pub(crate) bold: bool,
    pub(crate) dim: bool,
}

/// Split terminal output into styled runs, honouring the SGR escapes a build
/// log actually carries (colour, bold, dim, reset) and DISCARDING every other
/// escape sequence.
///
/// Discarding matters more than colouring: rendered into a plain label, a
/// cargo or npm log shows its escape bytes as literal `[32m` garbage
/// mid-sentence. Anything unrecognised is dropped rather than printed.
pub(crate) fn ansi_spans(text: &str) -> Vec<AnsiSpan> {
    let mut spans: Vec<AnsiSpan> = Vec::new();
    let (mut color, mut bold, mut dim) = (None, false, false);
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    let mut push = |current: &mut String, color, bold, dim| {
        if !current.is_empty() {
            spans.push(AnsiSpan {
                text: std::mem::take(current),
                color,
                bold,
                dim,
            });
        }
    };
    while let Some(c) = chars.next() {
        // A NUL is shown, never passed on: GTK takes C strings (see
        // `without_nul`), and this is what every OUT block is drawn from.
        if c == '\0' {
            current.push('\u{2400}');
            continue;
        }
        if c != '\u{1b}' {
            current.push(c);
            continue;
        }
        // OSC: ESC ] … terminated by BEL or ST (ESC \). Its payload is a
        // window title and contains letters, so it must NOT be terminated on
        // the first alphabetic byte the way a CSI is.
        if chars.peek() == Some(&']') {
            chars.next();
            while let Some(next) = chars.next() {
                if next == '\u{7}' {
                    break;
                }
                if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                    chars.next();
                    break;
                }
            }
            continue;
        }
        // Any other escape is a single-character one (ESC c, ESC 7, …).
        if chars.peek() != Some(&'[') {
            chars.next();
            continue;
        }
        chars.next(); // the '['
        let mut params = String::new();
        let mut final_byte = None;
        for next in chars.by_ref() {
            if next.is_ascii_alphabetic() {
                final_byte = Some(next);
                break;
            }
            params.push(next);
        }
        if final_byte != Some('m') {
            continue; // a cursor move or an erase: not our business
        }
        push(&mut current, color, bold, dim);
        for param in params.split(';') {
            match param.parse::<u16>().unwrap_or(0) {
                0 => {
                    color = None;
                    bold = false;
                    dim = false;
                }
                1 => bold = true,
                2 => dim = true,
                22 => {
                    bold = false;
                    dim = false;
                }
                39 => color = None,
                n @ 30..=37 => color = Some((n - 30) as u8),
                n @ 90..=97 => color = Some((n - 90 + 8) as u8),
                _ => {}
            }
        }
    }
    push(&mut current, color, bold, dim);
    spans
}

/// The literal thing a permission card is asking about: the command, the
/// path. Monospace on the same wash a tool card's output wears, so the card
/// reads as one family with the transcript above it — and selectable, because
/// the first thing anyone does with a command they are unsure about is copy
/// it somewhere they can read it properly.
///
/// Clipped rather than scrolling: a permission card that can grow to fill the
/// pane is a card that pushes its own buttons off the screen. The whole title
/// is on the card's tooltip.
fn permission_code_widget(text: &str) -> gtk::Widget {
    let label = gtk::Label::builder()
        .label(text)
        .attributes(&no_hyphens())
        .wrap(true)
        .max_width_chars(40)
        // A path has no spaces to break at, so word wrapping alone would
        // overflow the pane rather than fold.
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .xalign(0.0)
        .lines(4)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .selectable(true)
        .css_classes(["monospace", "caption"])
        .build()
        .full_text_on_hover();
    let wash = gtk::Box::new(gtk::Orientation::Vertical, 0);
    wash.add_css_class("terminal-output");
    wash.add_css_class("permission-code");
    wash.append(&label);
    wash.upcast()
}

/// One search hit in a transcript: the row it is in, and the line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptHit {
    pub row: i32,
    pub text: String,
    /// When the row was added, unix seconds — what the listing says
    /// instead of a row number (David, 2026-09-06: "Show both 'X
    /// seconds/minutes/whatever ago' and the actual message time (in
    /// ISO-8601) instead of the row number").
    pub at: Option<u64>,
}

/// "4 min ago · 2026-09-06T23:39:00Z": when a transcript row landed, both
/// ways a reader wants it — how long ago, and exactly when.
pub fn row_time_text(at: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let age = std::time::Duration::from_secs(now.saturating_sub(at));
    format!(
        "{} · {}",
        taste_core::quota::describe_age(age),
        taste_core::state::rfc3339_from_unix(at)
    )
}

/// Every piece of text a widget shows, one line per widget, walked down
/// the tree: labels and text views — prose, code, a tool's output, a
/// thought — whatever the row is made of.
fn widget_text(widget: &gtk::Widget) -> String {
    fn walk(widget: &gtk::Widget, out: &mut String) {
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            out.push_str(&label.text());
            out.push('\n');
        } else if let Some(view) = widget.downcast_ref::<gtk::TextView>() {
            let buffer = view.buffer();
            out.push_str(&buffer.text(&buffer.start_iter(), &buffer.end_iter(), false));
            out.push('\n');
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            walk(&current, out);
            child = current.next_sibling();
        }
    }
    let mut out = String::new();
    walk(widget, &mut out);
    out
}

/// On/off-shaped select options render as switches: returns
/// (on_value, off_value) when the choice set is boolean in disguise.
fn switch_values(choices: &[(String, String)]) -> Option<(String, String)> {
    if choices.len() != 2 {
        return None;
    }
    const PAIRS: [(&str, &str); 3] = [("on", "off"), ("true", "false"), ("enabled", "disabled")];
    let a = choices[0].0.to_ascii_lowercase();
    let b = choices[1].0.to_ascii_lowercase();
    for (on, off) in PAIRS {
        if (a == on && b == off) || (a == off && b == on) {
            let on_value = if a == on {
                &choices[0].0
            } else {
                &choices[1].0
            };
            let off_value = if a == off {
                &choices[0].0
            } else {
                &choices[1].0
            };
            return Some((on_value.clone(), off_value.clone()));
        }
    }
    None
}

fn clear_children(container: &gtk::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

/// A non-text block from a replayed user message, as the card's attachment
/// row wants it: (label, block). Labels come from whatever the block knows
/// about itself — a URI's file name, a resource's own name — because
/// replayed history carries no file picker to have named it.
fn replayed_attachment(block: &ContentBlock) -> Option<(String, ContentBlock)> {
    fn file_name(uri: &str) -> Option<String> {
        let trimmed = uri.split(['?', '#']).next().unwrap_or(uri);
        let name = trimmed.rsplit('/').next()?;
        (!name.is_empty()).then(|| name.to_string())
    }
    let label = match block {
        ContentBlock::Text(_) => return None,
        ContentBlock::Image(image) => image
            .uri
            .as_deref()
            .and_then(file_name)
            .unwrap_or_else(|| "image".to_string()),
        ContentBlock::Audio(_) => "audio".to_string(),
        ContentBlock::ResourceLink(link) => link.name.clone(),
        ContentBlock::Resource(resource) => {
            let uri = match &resource.resource {
                EmbeddedResourceResource::TextResourceContents(text) => &text.uri,
                EmbeddedResourceResource::BlobResourceContents(blob) => &blob.uri,
                _ => return Some(("attachment".to_string(), block.clone())),
            };
            file_name(uri).unwrap_or_else(|| uri.clone())
        }
        _ => "attachment".to_string(),
    };
    Some((label, block.clone()))
}

/// The shell step of the probe's transcript: the command, and output that
/// carries ANSI (the case a plain label rendered as literal escape bytes)
/// and runs past the clip, so the step shows its "… N more lines".
const PROBE_SHELL_COMMAND: &str = "cargo test -p taste-app filetree";
/// The command the seeded transcript leaves RUNNING, matched by
/// `running_shell` against the roster entry the probe registers for it.
const PROBE_RUNNING_COMMAND: &str = "cargo clippy --workspace --all-targets";

/// The command `TASTE_PROBE_CHAT=background` runs in the background.
const PROBE_BACKGROUND_COMMAND: &str = "./deploy.sh staging --watch";
const PROBE_RUNNING_OUTPUT: &str = "\u{1b}[32m   Compiling\u{1b}[0m taste-core v0.1.0\n\
     \u{1b}[32m   Compiling\u{1b}[0m taste-git v0.1.0\n";
const PROBE_SHELL_OUTPUT: &str = "\u{1b}[32m   Compiling\u{1b}[0m taste-app v0.1.0\n\
     \u{1b}[32m    Finished\u{1b}[0m `test` profile in 12.4s\n\
     test filetree::tests::the_dirty_filter_keeps_its_place ... \u{1b}[32mok\u{1b}[0m\n\
     test filetree::tests::a_staged_file_is_listed_once ... \u{1b}[32mok\u{1b}[0m\n\
     test filetree::tests::the_sync_row_counts_ahead_and_behind ... \u{1b}[32mok\u{1b}[0m\n\
     test filetree::tests::a_banner_says_zero ... \u{1b}[32mok\u{1b}[0m\n\
     test filetree::tests::ports_and_logs_share_the_column ... \u{1b}[32mok\u{1b}[0m\n\
     test filetree::tests::the_leading_slot_is_centred ... \u{1b}[32mok\u{1b}[0m\n\
     test filetree::tests::a_hidden_file_stays_hidden ... \u{1b}[32mok\u{1b}[0m\n\
     test filetree::tests::the_ide_log_row_dims_when_watching ... \u{1b}[32mok\u{1b}[0m\n\
     test filetree::tests::meaning_hits_wear_the_sparkle ... \u{1b}[32mok\u{1b}[0m\n\
     test filetree::tests::a_pill_has_a_tooltip ... \u{1b}[32mok\u{1b}[0m\n\
     \u{1b}[1;32mtest result: ok\u{1b}[0m. 31 passed; 0 failed\n";

/// The edit step of the probe's transcript, as the diff the agent sends.
fn probe_edit_diff() -> Diff {
    let mut diff = Diff::new(
        std::path::PathBuf::from("crates/taste-app/src/filetree.rs"),
        "fn keep_scroll<R>(self: &Rc<Self>, apply: impl FnOnce() -> R) -> R {\n    \
         let adjustment = self.list_scroller.vadjustment();\n    \
         let offset = adjustment.value();\n    let result = apply();\n    \
         glib::idle_add_local_once(move || adjustment.set_value(offset));\n    \
         result\n}\n",
    );
    diff.old_text = Some(
        "fn keep_scroll<R>(self: &Rc<Self>, apply: impl FnOnce() -> R) -> R {\n    \
         let adjustment = self.list_scroller.vadjustment();\n    \
         let offset = adjustment.value();\n    let result = apply();\n    \
         adjustment.set_value(offset);\n    result\n}\n"
            .into(),
    );
    diff
}

/// This moment, as a tab title: the local date and time to the minute,
/// ISO-8601's order (David, 2026-09-06: message times in ISO-8601).
fn stamp_now() -> String {
    glib::DateTime::now_local()
        .ok()
        .and_then(|now| now.format("%Y-%m-%d %H:%M").ok())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "now".to_string())
}

/// The head of a prompt for its box: the first [`PROMPT_CLIP_LINES`] lines,
/// and no more than [`PROMPT_CLIP_CHARS`] characters of them, with how many
/// lines were left out (a character cut counts the line it cut as left out).
fn clip_prompt(text: &str) -> (String, usize) {
    let (head, mut hidden) = crate::chatdoc::clip_lines(text, PROMPT_CLIP_LINES as usize);
    if head.chars().count() <= PROMPT_CLIP_CHARS {
        return (head, hidden);
    }
    let mut cut: String = head.chars().take(PROMPT_CLIP_CHARS).collect();
    // Back to the last space, so the cut does not split a word, when one is
    // near enough; and the line the cut fell in is a line not shown whole.
    if let Some(space) = cut.rfind(' ').filter(|&at| at > PROMPT_CLIP_CHARS * 3 / 4) {
        cut.truncate(space);
    }
    hidden = text.lines().count().saturating_sub(cut.lines().count());
    cut.push('…');
    (cut, hidden.max(1))
}

/// One block of a prompt as its card draws it: plain words, or words the
/// user quoted with Markdown's `>`, and how deep.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PromptBlock {
    /// 0 for plain words; otherwise how many `>` the lines stood behind.
    depth: usize,
    text: String,
}

/// A prompt's text split into its plain runs and its quotes, so a quote
/// draws with a bar beside it, as the preview draws one, rather than as
/// the `>` it was typed with. A line is a quote's when it starts, after up
/// to three spaces, with `>`; its markers go, and the one space after each.
/// Inside a fenced code block nothing is a quote, and the blank lines
/// between a quote and the words around it are the gap between blocks.
fn prompt_blocks(text: &str) -> Vec<PromptBlock> {
    let mut blocks: Vec<PromptBlock> = Vec::new();
    let mut fence: Option<&str> = None;
    for line in text.split('\n') {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        let opens = ["```", "~~~"].into_iter().find(|f| trimmed.starts_with(f));
        let (depth, words) = match (fence, opens) {
            (Some(open), Some(f)) if f == open => {
                fence = None;
                (0, line)
            }
            (Some(_), _) => (0, line),
            (None, Some(f)) if indent < 4 => {
                fence = Some(f);
                (0, line)
            }
            (None, _) if indent < 4 && trimmed.starts_with('>') => {
                let mut rest = trimmed;
                let mut depth = 0;
                while let Some(after) = rest.strip_prefix('>') {
                    depth += 1;
                    rest = after.strip_prefix(' ').unwrap_or(after);
                    let inner = rest.trim_start_matches(' ');
                    if !inner.starts_with('>') || rest.len() - inner.len() > 3 {
                        break;
                    }
                    rest = inner;
                }
                (depth, rest)
            }
            _ => (0, line),
        };
        match blocks.last_mut() {
            Some(last) if last.depth == depth => {
                last.text.push('\n');
                last.text.push_str(words);
            }
            _ => blocks.push(PromptBlock {
                depth,
                text: words.to_string(),
            }),
        }
    }
    let quoted = blocks.iter().any(|b| b.depth > 0);
    for block in &mut blocks {
        if quoted {
            block.text = block.text.trim_matches('\n').to_string();
        }
    }
    blocks.retain(|b| !b.text.trim().is_empty() || !quoted);
    blocks
}

/// The protocol's diff as the text the editor page and the step both draw.
fn edit_from(diff: &Diff) -> crate::chatdoc::Edit {
    crate::chatdoc::Edit {
        path: diff.path.clone(),
        old: diff.old_text.clone().unwrap_or_default(),
        new: diff.new_text.clone(),
    }
}

/// One `<task-notification>` block: the message Claude Code puts into the
/// conversation when a background task (a subagent, a background shell)
/// ends, which reaches a client as a user message like any other.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct TaskNotification {
    /// `completed`, `failed`, `killed`, … — as the block says it.
    status: Option<String>,
    /// The block's one-line account: `Agent "…" finished`.
    summary: Option<String>,
    /// What the task handed back, the subagent's own Markdown.
    report: Option<String>,
    /// The tool call that started it, when a subagent's launch did.
    tool_use_id: Option<String>,
}

impl TaskNotification {
    fn title(&self) -> String {
        match (&self.summary, &self.status) {
            (Some(summary), _) => summary.clone(),
            (None, Some(status)) => format!("Background task {status}"),
            (None, None) => "Background task ended".to_string(),
        }
    }

    /// The dot's class (`.rail-dot.<tone>`): finished green, failed red,
    /// and stopped hollow — it ended, but did not get to say how.
    fn tone(&self) -> Option<&'static str> {
        match self.status.as_deref()? {
            "completed" => Some("ok"),
            "failed" => Some("fail"),
            "killed" | "stopped" | "cancelled" => Some("cut"),
            _ => None,
        }
    }
}

/// The task notifications a user message is made of, and whatever else it
/// says besides them — or `None` when it does not open with one, which is
/// every message the user actually wrote. The trailing "Full transcript
/// available at …" names a file in the agent's own environment, which
/// nothing here can open, so it is not kept.
fn task_notifications(text: &str) -> Option<(Vec<TaskNotification>, String)> {
    const OPEN: &str = "<task-notification>";
    const CLOSE: &str = "</task-notification>";
    let mut rest = text.trim_start();
    if !rest.starts_with(OPEN) {
        return None;
    }
    let mut notes = Vec::new();
    let mut outside = String::new();
    while let Some(start) = rest.find(OPEN) {
        outside.push_str(&rest[..start]);
        let inner = &rest[start + OPEN.len()..];
        let (block, after) = match inner.find(CLOSE) {
            Some(end) => (&inner[..end], &inner[end + CLOSE.len()..]),
            None => (inner, ""),
        };
        notes.push(task_notification(block));
        rest = after;
    }
    outside.push_str(rest);
    let outside = outside
        .lines()
        .filter(|line| {
            !line
                .trim_start()
                .starts_with("Full transcript available at")
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    Some((notes, outside))
}

/// One block's fields. The report is read first and taken out, from its
/// first opening tag to its LAST closing one: it is the subagent's free
/// text, and anything that looks like a tag inside it is its own.
fn task_notification(block: &str) -> TaskNotification {
    let mut head = block.to_string();
    let report = block.find("<result>").and_then(|start| {
        let end = block.rfind("</result>").filter(|&end| end >= start)?;
        head = format!("{}{}", &block[..start], &block[end + "</result>".len()..]);
        Some(block[start + "<result>".len()..end].trim().to_string())
    });
    let field = |name: &str| {
        let open = format!("<{name}>");
        let start = head.find(&open)? + open.len();
        let end = head[start..].find(&format!("</{name}>"))? + start;
        Some(head[start..end].trim().to_string()).filter(|value| !value.is_empty())
    };
    TaskNotification {
        status: field("status"),
        summary: field("summary"),
        report: report.filter(|report| !report.is_empty()),
        tool_use_id: field("tool-use-id"),
    }
}

/// A session event as the stall log names it (`crate::stall`): its kind,
/// and for an update, the start of what it is.
/// The line a session the agent lost leaves in the transcript: what went,
/// and whether the conversation came back.
fn lost_note(cut_turn: bool, resumed: &Result<(), String>) -> String {
    match (cut_turn, resumed) {
        (true, Ok(())) => "the agent's process ended under this turn; the conversation was \
                           resumed, and it waits for the next message"
            .into(),
        (false, Ok(())) => {
            "the agent had lost this conversation; it was resumed, and the message sent again"
                .into()
        }
        (true, Err(why)) => format!(
            "the agent's process ended under this turn, and the conversation did not come \
             back: {why}"
        ),
        (false, Err(why)) => {
            format!("the agent had lost this conversation, and it did not come back: {why}")
        }
    }
}

fn session_event_label(event: &SessionEvent) -> String {
    match event {
        SessionEvent::Update(update, _) => {
            format!("update {}", crate::stall::short_debug(update, 80))
        }
        SessionEvent::TurnEnded { .. } => "the turn's end".into(),
        SessionEvent::QueuedJoined { count } => format!("{count} queued messages joined"),
        SessionEvent::QueuedDropped { count } => format!("{count} queued messages dropped"),
        SessionEvent::QueuedWithdrawn { ids } => {
            format!("{} queued messages withdrawn", ids.len())
        }
        SessionEvent::Steered { .. } => "a message taken into the turn".into(),
        SessionEvent::SteerDeclined { .. } => "a message left behind the turn".into(),
        SessionEvent::QueuedHandedOver { ids } => {
            format!("{} queued messages handed to the agent host", ids.len())
        }
        SessionEvent::Permission { .. } => "a permission request".into(),
        SessionEvent::Elicitation { .. } => "questions".into(),
        SessionEvent::Withdrawn => "a question taken back".into(),
        SessionEvent::TurnCancelled => "the turn cancelled".into(),
        SessionEvent::PromptFailed { .. } => "a failed prompt".into(),
        SessionEvent::SessionLost { .. } => "a session the agent lost".into(),
        SessionEvent::Closed(_) => "the session closing".into(),
        _ => "a session event".into(),
    }
}

/// What the agent sent, with every NUL in its text shown as ␀. GTK takes C
/// strings, so a NUL ends a label's text where it stands — and in a debug
/// build glib-rs panics on one instead, which is how a command whose output
/// read `/proc/*/cmdline` stopped a pane (2026-10-11). What goes to the
/// agent is untouched: this is the pane's copy.
fn without_nul(event: SessionEvent) -> SessionEvent {
    let text = |text: String| {
        if text.contains('\0') {
            text.replace('\0', "\u{2400}")
        } else {
            text
        }
    };
    match event {
        SessionEvent::Update(update, numbered) => SessionEvent::Update(nul_free(update), numbered),
        SessionEvent::Permission { request, reply } => SessionEvent::Permission {
            request: nul_free(request),
            reply,
        },
        SessionEvent::Elicitation { request, reply } => SessionEvent::Elicitation {
            request: nul_free(request),
            reply,
        },
        SessionEvent::PromptFailed { message } => SessionEvent::PromptFailed {
            message: text(message),
        },
        SessionEvent::CommandFailed { message } => SessionEvent::CommandFailed {
            message: text(message),
        },
        SessionEvent::ModeChangeFailed { mode, message } => SessionEvent::ModeChangeFailed {
            mode,
            message: text(message),
        },
        SessionEvent::Closed(reason) => SessionEvent::Closed(reason.map(text)),
        other => other,
    }
}

/// `value` with every NUL in its strings shown as ␀; `value` itself, and
/// no walk, when it has none, which is every update but the rare one.
fn nul_free<T: serde::Serialize + serde::de::DeserializeOwned>(value: T) -> T {
    let has_nul = serde_json::to_string(&value).is_ok_and(|json| json.contains("\\u0000"));
    if !has_nul {
        return value;
    }
    let Ok(mut json) = serde_json::to_value(&value) else {
        return value;
    };
    show_nul(&mut json);
    serde_json::from_value(json).unwrap_or(value)
}

/// Every NUL in `value`'s strings shown as ␀.
fn show_nul(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) if text.contains('\0') => {
            *text = text.replace('\0', "\u{2400}");
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(show_nul),
        serde_json::Value::Object(fields) => fields.values_mut().for_each(show_nul),
        _ => {}
    }
}

/// A tool's JSON answer, decoded for the pane. Decoding is where a NUL
/// appears that the update did not have: the IDE's own tools answer in
/// JSON, so a command's NUL travels as the six characters `\u0000`, which
/// `without_nul` rightly leaves alone, and becomes a NUL only here — which
/// stopped an OUT block from drawing (2026-10-12).
fn decode_answer(text: &str) -> Option<serde_json::Value> {
    let mut value = serde_json::from_str(text.trim()).ok()?;
    show_nul(&mut value);
    Some(value)
}

fn content_text(block: &ContentBlock) -> Option<String> {
    match block {
        ContentBlock::Text(text) => Some(text.text.clone()),
        _ => None,
    }
}

/// What the working line says, from how long the agent has said nothing
/// (`quiet`), whether one of its steps is still running, and what the
/// auth proxy sees of its traffic with the model — `None` when the agent
/// does not go through it.
///
/// Silence alone could not tell a model deep in a long piece of thinking
/// from a connection that died, so after a minute every quiet turn said
/// "Stop if it has gone away" (David, 2026-10-09: "Could I get better
/// feedback when the agent is simply working and not hung?"). The proxy
/// sees the difference: a reply streaming now is work, and says what the
/// model is making; a request asked and unanswered is waiting, and only
/// past two minutes without a byte — the proxy itself ends a stream at
/// ninety seconds of nothing — does it ask whether to stop; a step still
/// running is the step's time; and nothing in flight at all is the one
/// silence that is suspicious on its face.
///
/// Past the point where the silence is the news it leads, and the
/// activity is what the ellipsis takes: the line is cut from its end at
/// the column's width, and the advice is the part that must survive.
fn working_line(
    activity: &str,
    quiet: std::time::Duration,
    tool_running: bool,
    traffic: Option<taste_acp::authproxy::Traffic>,
) -> String {
    use std::time::Duration;
    if quiet < Duration::from_secs(20) {
        return activity.to_string();
    }
    if let Some(traffic) = traffic {
        if traffic.in_flight > 0 {
            let asked = traffic.since_request.unwrap_or(quiet);
            // A byte since the latest request, and a recent one.
            let since_byte = traffic.since_byte.filter(|byte| *byte <= asked);
            if since_byte.is_some_and(|byte| byte < Duration::from_secs(15)) {
                use taste_acp::authproxy::Producing;
                let doing = match traffic.producing {
                    Some(Producing::Thinking) => "The model is thinking",
                    Some(Producing::Text) => "The model is writing",
                    Some(Producing::ToolCall) => "The model is writing a tool call",
                    None => "The model is answering",
                };
                return format!(
                    "{doing} · {} into this reply · {activity}",
                    duration_text(asked)
                );
            }
            let silent = since_byte.unwrap_or(asked);
            if silent < Duration::from_secs(120) {
                return format!(
                    "Waiting on the model · asked {} ago · {activity}",
                    duration_text(asked)
                );
            }
            return format!(
                "The model has sent nothing for {} — Stop if it has gone away · {activity}",
                duration_text(silent)
            );
        }
        if tool_running {
            return format!("{activity} · running for {}", duration_text(quiet));
        }
    }
    if quiet < Duration::from_secs(60) {
        format!("{activity} · quiet for {}", duration_text(quiet))
    } else {
        format!(
            "Quiet for {} — Stop if it has gone away · {activity}",
            duration_text(quiet)
        )
    }
}

/// TASTE_PROBE_CHECK only: the probe's AskUserQuestion, as the adapter
/// sends it for call `call` — two questions, one a single choice and one a
/// multiple, each with its "Other" box.
/// TASTE_PROBE_CHECK only: what a keeper's queue holds for an environment
/// after a stretch of two hours and more with no IDE attached — a permission
/// declined, two questions cancelled, a call refused, and the stretch —
/// timed back from now, so the notes read as today's.
fn probe_kept_entries() -> Vec<taste_serve::queue::Queued> {
    use taste_serve::queue::{Event, KeptKind, Queued};
    let ago = |minutes: i32| {
        glib::DateTime::now_utc()
            .and_then(|now| now.add_minutes(-minutes))
            .and_then(|then| then.format_iso8601())
            .map(|text| text.to_string())
            .unwrap_or_default()
    };
    let mut question = serde_json::to_value(probe_questions("probe-kept-q")).unwrap_or_default();
    question["message"] = "Which install shape, and which gadgets?".into();
    let second = serde_json::json!({
        "mode": "form",
        "sessionId": "probe-session",
        "message": "Run the migration against staging too?",
        "requestedSchema": {"type": "object", "properties": {"question_0": {
            "type": "string", "title": "Staging",
            "oneOf": [{"const": "Yes", "title": "Yes"}, {"const": "No", "title": "No"}]
        }}}
    });
    let entry = |n: u64, minutes: i32, event: Event| Queued {
        n,
        at: ago(minutes),
        env: "i-0002".into(),
        event,
    };
    vec![
        entry(
            1,
            150,
            Event::Kept {
                request: KeptKind::Permission,
                title: "rm -rf build && cargo build --release".into(),
                answer: "“Reject”".into(),
                asked: serde_json::Value::Null,
            },
        ),
        entry(
            2,
            95,
            Event::Kept {
                request: KeptKind::Question,
                title: "Which install shape, and which gadgets?".into(),
                answer: "cancel".into(),
                asked: question,
            },
        ),
        entry(
            3,
            60,
            Event::Refused {
                tool: "ide_open_file".into(),
            },
        ),
        entry(
            4,
            41,
            Event::Kept {
                request: KeptKind::Question,
                title: "Run the migration against staging too?".into(),
                answer: "cancel".into(),
                asked: second,
            },
        ),
        entry(
            5,
            20,
            Event::Away {
                from: ago(158),
                until: ago(20),
                turns: 3,
            },
        ),
    ]
}

fn probe_questions(call: &str) -> agent_client_protocol::v1::schema::CreateElicitationRequest {
    let other = |question: &str| {
        serde_json::json!({
            "type": "string",
            "title": "Other",
            "_meta": {"_askUserQuestionCustomAnswer":
                {"questionId": question, "isCustomAnswer": true}}
        })
    };
    serde_json::from_value(serde_json::json!({
    "mode": "form",
    "sessionId": "probe-session",
    "toolCallId": call,
        "message": "Please answer the following questions.",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "question_0": {
                    "type": "string",
                    "title": "Install shape",
                    "description": "Should the exploitable stack replace the clean install, \
                                    or sit alongside it?",
                    "oneOf": [
                        {"const": "Replace install", "title": "Replace install",
                         "description": "task install builds the vulnerable stack behind \
                                         the WAF. One site, one code path."},
                        {"const": "Separate target", "title": "Separate target",
                         "description": "Keep task install clean and add \
                                         task install:vulnerable beside it."}
                    ]
                },
                "question_0_custom": other("question_0"),
                "question_1": {
                    "type": "array",
                    "title": "Gadgets",
                    "description": "Which gadget modules go in?",
                    "items": {"anyOf": [
                        {"const": "ui_icons", "title": "ui_icons 2.0.0"},
                        {"const": "gadget_chain", "title": "gadget_chain",
                         "description": "The deserialization chain the rule blocks."}
                    ]}
                },
                "question_1_custom": other("question_1")
            }
        }
    }))
    .expect("the probe's form is well formed")
}

/// One option of a question — the question card's, and the suggested
/// replies', which are the same choice (David, 2026-10-20: "The chat radio
/// question interface is nicer than the chat button answer interface") —
/// its indicator beside its words. The indicator stands beside the
/// option's TITLE, not centred on title and description together, which is
/// where a check button puts it: so the button is only the indicator, at
/// the top of the row, and a click on the words picks it too.
fn question_option(
    button: &gtk::CheckButton,
    title: &str,
    description: Option<&str>,
    many: bool,
) -> gtk::Box {
    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.set_hexpand(true);
    // The title's first line centred on the indicator: the check is 26px
    // tall and a body line's centre is 9px down its label (the probe's
    // geometry dump, `first_line`), so the words start 13 - 9 lower.
    text.set_margin_top(QUESTION_TITLE_DROP);
    let label = gtk::Label::builder()
        .label(title)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build();
    text.append(&label);
    if let Some(description) = description {
        text.append(
            &gtk::Label::builder()
                .label(description)
                .xalign(0.0)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .attributes(&no_hyphens())
                .css_classes(["caption", "dim-label"])
                .build(),
        );
    }
    button.set_valign(gtk::Align::Start);
    button.update_relation(&[gtk::accessible::Relation::LabelledBy(&[label.upcast_ref()])]);
    let click = gtk::GestureClick::new();
    {
        let button = button.clone();
        click.connect_released(move |_, _, _, _| {
            button.set_active(!many || !button.is_active());
        });
    }
    text.add_controller(click);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.add_css_class("question-option");
    row.append(button);
    row.append(&text);
    row
}

/// Session-cumulative token usage, humanized. Account-level quotas (5-hour
/// and weekly limits) are not modeled by ACP; agents announce those in-band
/// when relevant.
/// Pango breaks inside a word when the word cannot fit on a line, and marks
/// the break with a hyphen. For prose that is typography; for a pasted path,
/// URL, command or token it is a character the author never typed, sitting in
/// the middle of their text and getting copied back out with it.
pub(crate) fn no_hyphens() -> gtk::pango::AttrList {
    let attributes = gtk::pango::AttrList::new();
    attributes.insert(gtk::pango::AttrInt::new_insert_hyphens(false));
    attributes
}

/// The same rule for the blocks a `GtkTextView` draws, where an attribute
/// list is not how it is said: a tag over everything in the buffer.
///
/// It matters more here than in the labels, not less. These are the two
/// blocks that hold *code*, and folding
/// `self.list_scroller.vadjustment()` as `…vad-` / `justment()` puts a
/// hyphen inside an identifier — read as part of it, and copied out with
/// it. Call it after the last insert; a tag applied to a range does not
/// grow to cover text added later.
pub(crate) fn suppress_hyphens(buffer: &gtk::TextBuffer) {
    let tag = gtk::TextTag::builder()
        .name("no-hyphens")
        .insert_hyphens(false)
        .build();
    buffer.tag_table().add(&tag);
    buffer.apply_tag(&tag, &buffer.start_iter(), &buffer.end_iter());
}

/// A token count to the nearest thousand, as a step says it: "504k",
/// "1.2M".
fn round_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{}k", (n + 500) / 1_000)
    } else {
        n.to_string()
    }
}

/// Tokens, at a glance: "1.2M", "18.4k", "42".
fn token_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// What a plan used up and still being served comes to, in a sentence: on
/// extra usage, where the API says so, and until when. `None` while the
/// plan is open, or refusing, which is said as a refusal.
fn past_the_plan(
    snapshot: &taste_core::quota::QuotaSnapshot,
    now: std::time::SystemTime,
) -> Option<String> {
    if snapshot.current_exhaustion(now).is_some() {
        return None;
    }
    let reopens = snapshot
        .spent(now)?
        .and_then(|until| until.duration_since(now).ok())
        .map(|left| format!(" It resets {}.", describe_countdown(left)))
        .unwrap_or_default();
    let served = if snapshot.extra_usage {
        "Turns are running on extra usage."
    } else {
        "The limit has been reached."
    };
    Some(format!("{served}{reopens}"))
}

/// The whole subscription picture, for the header gauge's hover: the
/// refusal in force if there is one, each plan window and when it reopens,
/// how old the reading is, and whose pool it is.
///
/// It lived in `backlog.rs` while the gauge did. The Utilization tab says
/// the same things at length (`refresh_plan_usage`) and this is the glance
/// version, so the two must not drift: a window the API did not report is
/// absent from both rather than zero in either.
fn quota_tooltip(
    snapshot: &taste_core::quota::QuotaSnapshot,
    now: std::time::SystemTime,
) -> String {
    let mut lines: Vec<String> = Vec::new();

    if let Some(refusal) = snapshot.current_exhaustion(now) {
        let reopens = refusal
            .until
            .and_then(|until| until.duration_since(now).ok())
            .map(|left| format!(" — reopens {}", describe_countdown(left)))
            .unwrap_or_default();
        lines.push(format!("Out of quota{reopens}"));
        if let Some(message) = refusal.message.as_deref() {
            lines.push(message.to_string());
        }
    } else if let Some(line) = past_the_plan(snapshot, now) {
        lines.push(format!("Plan used up. {line}"));
    }

    // A window not spoken of since the snapshot's own reading says how old
    // its numbers are, since the closing line's age is the snapshot's.
    let read = snapshot.age(now).map(describe_age);
    for (name, plan) in [("Session", &snapshot.session), ("Weekly", &snapshot.weekly)] {
        let Some(used) = plan.used() else { continue };
        if plan.has_reopened(now) {
            lines.push(format!("{name} window reset since the last agent turn"));
            continue;
        }
        let resets = plan
            .resets_in(now)
            .map(|left| format!(", resets {}", describe_countdown(left)))
            .unwrap_or_default();
        let older = plan
            .age(now)
            .map(describe_age)
            .filter(|age| Some(age) != read.as_ref())
            .map(|age| format!(" (as read {age})"))
            .unwrap_or_default();
        lines.push(format!(
            "{name} window {:.0}% used{resets}{older}",
            used * 100.0
        ));
    }
    if lines.is_empty() {
        if let Some(headline) = snapshot.headline(now) {
            let resets = headline
                .resets_in
                .map(|left| format!(", resets {}", describe_countdown(left)))
                .unwrap_or_default();
            lines.push(format!(
                "API rate limit ({}) {:.0}% used{resets}\nThe plan's own windows were not reported.",
                headline.meter.label(),
                headline.used * 100.0
            ));
        }
    }

    match snapshot.age(now) {
        Some(age) => lines.push(format!(
            "Read off the last agent turn, {}.",
            describe_age(age)
        )),
        None => lines.push("Not yet observed.".into()),
    }
    lines.push("One pool: every environment here, and your own Claude use.".into());
    lines.join("\n")
}

fn format_usage(usage: &Usage) -> String {
    let k = token_count;
    let mut parts = vec![format!(
        "session tokens: {} in · {} out · {} total",
        k(usage.input_tokens),
        k(usage.output_tokens),
        k(usage.total_tokens)
    )];
    if let Some(cached) = usage.cached_read_tokens {
        if cached > 0 {
            parts.push(format!("{} cached", k(cached)));
        }
    }
    parts.join(" · ")
}

/// Full-size image viewer for an attachment in the transcript.
fn present_image_dialog(anchor: &impl IsA<gtk::Widget>, title: &str, texture: &gtk::gdk::Texture) {
    let picture = gtk::Picture::for_paintable(texture);
    picture.set_content_fit(gtk::ContentFit::ScaleDown);
    let scroller = gtk::ScrolledWindow::builder()
        .child(&picture)
        .hexpand(true)
        .vexpand(true)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&scroller));
    let dialog = adw::Dialog::builder()
        .title(title)
        .content_width(760)
        .content_height(560)
        .build();
    dialog.set_child(Some(&toolbar));
    dialog.present(Some(anchor));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cd_into_the_checkout_is_left_off_and_any_other_kept() {
        let checkout = format!(
            "/var/home/{}/taste/d5ac04afdddcc903/primary",
            taste_devcontainer::provision::GUEST_USER
        );
        assert_eq!(
            without_checkout_cd(&format!("cd {checkout} && cargo build -p power-manager")),
            Some("cargo build -p power-manager")
        );
        assert_eq!(
            without_checkout_cd(&format!("cd {checkout}/; git log -1")),
            Some("git log -1")
        );
        // Below the checkout, or anywhere else, the cd is part of it.
        assert_eq!(
            without_checkout_cd(&format!("cd {checkout}/crates && ls")),
            None
        );
        assert_eq!(without_checkout_cd("cd /tmp/x && make"), None);
        assert_eq!(without_checkout_cd(&format!("cd {checkout}")), None);
        assert_eq!(without_checkout_cd("cargo test"), None);
    }

    /// A stash of the IDE's notes and the session's bookkeeping holds no
    /// conversation, so nothing says the agent forgot one; a message does.
    #[test]
    fn only_messages_make_a_stash_a_conversation() {
        let notes = vec![
            serde_json::json!({ NOTE_RECORD: "agent not relocated: …" }),
            serde_json::json!({ NOTE_RECORD: "agent launch refused: …" }),
            serde_json::json!({ "sessionUpdate": "available_commands_update", "availableCommands": [] }),
            serde_json::json!({ "sessionUpdate": "usage_update", "used": 1, "size": 2 }),
        ];
        assert!(!holds_conversation(&notes));
        let mut talked = notes.clone();
        talked.push(serde_json::json!({
            "sessionUpdate": "user_message_chunk",
            "content": { "type": "text", "text": "hello" },
        }));
        assert!(holds_conversation(&talked));
    }

    /// A suggested reply sends the one chosen, or what was written
    /// instead; replies that combine send every one ticked, the user's own
    /// last, as a list; nothing chosen sends nothing.
    #[test]
    fn a_reply_sends_what_was_chosen() {
        let replies: Vec<taste_core::Reply> = ["File it", "Retitle it", "Both"]
            .iter()
            .map(|label| taste_core::Reply {
                label: label.to_string(),
                description: None,
            })
            .collect();
        let mut one = model::Asked::replies(&replies, false);
        assert_eq!(reply_text(&one), "");
        one.options[1].chosen = true;
        assert_eq!(reply_text(&one), "Retitle it");
        let mut own = model::Asked::replies(&replies, false);
        own.own = Some("Neither".into());
        assert_eq!(reply_text(&own), "Neither");
        let mut several = model::Asked::replies(&replies, true);
        several.options[0].chosen = true;
        several.options[2].chosen = true;
        several.own = Some("and push".into());
        assert_eq!(reply_text(&several), "- File it\n- Both\n- and push");
    }

    /// AskUserQuestion's form, as the log keeps it once answered: each
    /// question with every option it offered, the ones picked chosen, and
    /// the "Other" box's words as the user's own; skipped, the same
    /// options, none chosen.
    #[test]
    fn a_form_is_kept_with_its_options_and_what_was_picked() {
        use crate::elicit::Answer;
        let request = serde_json::from_value(serde_json::json!({
            "mode": "form",
            "sessionId": "s",
            "toolCallId": "toolu_1",
            "message": "Please answer the following questions.",
            "requestedSchema": {"type": "object", "properties": {
                "question_0": {"type": "string", "title": "Install shape",
                    "description": "Replace the install, or sit beside it?",
                    "oneOf": [
                        {"const": "replace", "title": "Replace install",
                         "description": "One site, one code path."},
                        {"const": "separate", "title": "Separate target"}]},
                "question_0_custom": {"type": "string", "title": "Other"},
                "question_1": {"type": "array", "title": "Gadgets",
                    "items": {"anyOf": [
                        {"const": "ui_icons", "title": "ui_icons 2.0.0"},
                        {"const": "chain", "title": "gadget_chain"}]}},
                "question_1_custom": {"type": "string", "title": "Other"}
            }}
        }))
        .unwrap();
        let form = crate::elicit::form(&request).unwrap();
        let answers = std::collections::BTreeMap::from([
            (
                "question_0".to_string(),
                Answer::One(None, " Neither, for now ".into()),
            ),
            (
                "question_1".to_string(),
                Answer::Many(vec!["ui_icons".into(), "chain".into()], String::new()),
            ),
        ]);
        let answered = form_answered(&form, Some(&answers));
        assert!(!answered.skipped);
        let [shape, gadgets] = answered.questions.as_slice() else {
            panic!("{answered:?}")
        };
        assert_eq!(shape.title.as_deref(), Some("Install shape"));
        assert_eq!(
            shape.question.as_deref(),
            Some("Replace the install, or sit beside it?")
        );
        assert!(!shape.several);
        assert_eq!(
            shape.options[0].description.as_deref(),
            Some("One site, one code path.")
        );
        assert!(shape.options.iter().all(|option| !option.chosen));
        assert_eq!(shape.own.as_deref(), Some("Neither, for now"));
        assert!(gadgets.several);
        assert!(gadgets.options.iter().all(|option| option.chosen));
        assert_eq!(gadgets.own, None);
        assert_eq!(
            answered.text(),
            "Install shape: Neither, for now\nGadgets: ui_icons 2.0.0, gadget_chain"
        );
        let skipped = form_answered(&form, None);
        assert!(skipped.skipped);
        assert_eq!(skipped.questions.len(), 2);
        assert!(skipped
            .questions
            .iter()
            .all(|asked| asked.own.is_none() && asked.options.iter().all(|o| !o.chosen)));
        // A form of one asks its question in its message.
        let mut one = form.clone();
        one.fields.truncate(1);
        one.fields[0].description = None;
        assert_eq!(
            form_answered(&one, None).questions[0].question.as_deref(),
            Some("Please answer the following questions.")
        );
    }

    /// A NUL in what the agent sent reaches the pane as ␀, wherever in the
    /// update it is, and an update without one comes through as it was.
    #[test]
    fn a_nul_from_the_agent_is_shown_not_passed_to_gtk() {
        use agent_client_protocol::v1::schema::{
            ContentChunk, ToolCallContent, ToolCallUpdate, ToolCallUpdateFields,
        };
        let mut fields = ToolCallUpdateFields::new();
        fields.content = Some(vec![ToolCallContent::from(ContentBlock::Text(
            TextContent::new("1332 :: sh -c tr '\0' ' '"),
        ))]);
        let update = SessionUpdate::ToolCallUpdate(ToolCallUpdate::new("call", fields));
        let SessionEvent::Update(SessionUpdate::ToolCallUpdate(clean), _) =
            without_nul(SessionEvent::Update(update, None))
        else {
            panic!("not an update");
        };
        let json = serde_json::to_string(&clean).unwrap();
        assert!(!json.contains("\\u0000"), "{json}");
        assert!(json.contains("tr '\u{2400}' ' '"), "{json}");

        let plain = SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
            TextContent::new("C:\\u0000 is a path, not a NUL"),
        )));
        let before = serde_json::to_string(&plain).unwrap();
        assert_eq!(serde_json::to_string(&nul_free(plain)).unwrap(), before);
    }

    /// The IDE's command tools answer in JSON, where a NUL is `\u0000`:
    /// the console text decoded from it shows the NUL, and so does any OUT
    /// block drawn from text that has one.
    #[test]
    fn a_nul_decoded_from_a_tools_answer_is_shown() {
        let answer = r#"{"exit_code": 0, "stdout": "1332 :: tr '\u0000' ' '"}"#;
        let text = command_console_text(answer).unwrap();
        assert_eq!(text, "1332 :: tr '\u{2400}' ' '");
        let spans = ansi_spans("a\0b");
        assert_eq!(spans[0].text, "a\u{2400}b");
    }

    /// A conversation briefed before the current guidance is told what
    /// happened before it is given the text: from which revision, or from
    /// before they were counted.
    #[test]
    fn the_guidance_update_says_what_happened() {
        let fresh = guidance_update(0, 3, "FILES: …");
        assert!(fresh.starts_with("[The IDE was updated since this conversation was briefed (before the IDE numbered its guidance)"));
        assert!(fresh.contains("now revision 3"));
        assert!(fresh.ends_with("]\n\nFILES: …"));
        assert!(guidance_update(2, 3, "x").contains("(at revision 2)"));
    }

    /// The working line tells working from gone by what the proxy sees,
    /// not by silence alone.
    #[test]
    fn a_quiet_turn_says_whether_the_model_is_working() {
        use std::time::Duration;
        use taste_acp::authproxy::{Producing, Traffic};
        let secs = Duration::from_secs;
        let streaming = Traffic {
            in_flight: 1,
            since_request: Some(secs(200)),
            since_byte: Some(secs(2)),
            producing: Some(Producing::Thinking),
        };
        // Three minutes quiet, but the model is streaming its thinking:
        // work, not a reason to stop.
        let line = working_line("Working…", secs(213), false, Some(streaming));
        assert!(
            line.starts_with("The model is thinking · 3m 20s into this reply"),
            "{line}"
        );
        assert!(!line.contains("Stop"), "{line}");
        // Asked, nothing back yet, not long: waiting.
        let asked = Traffic {
            in_flight: 1,
            since_request: Some(secs(45)),
            since_byte: None,
            producing: None,
        };
        let line = working_line("Working…", secs(45), false, Some(asked));
        assert!(
            line.starts_with("Waiting on the model · asked 45s ago"),
            "{line}"
        );
        // Asked, and nothing for over two minutes: now it is a question.
        let stalled = Traffic {
            since_request: Some(secs(150)),
            ..asked
        };
        let line = working_line("Working…", secs(150), false, Some(stalled));
        assert!(
            line.contains("sent nothing for 2m 30s — Stop if it has gone away"),
            "{line}"
        );
        // Nothing in flight, but a step is running: the step's time.
        let idle = Traffic::default();
        let line = working_line("cargo test", secs(200), true, Some(idle));
        assert_eq!(line, "cargo test · running for 3m 20s");
        // Nothing in flight and nothing running: the suspicious silence.
        let line = working_line("Working…", secs(213), false, Some(idle));
        assert!(
            line.starts_with("Quiet for 3m 33s — Stop if it has gone away"),
            "{line}"
        );
        // Under twenty seconds, just the activity.
        assert_eq!(
            working_line("Working…", secs(5), false, Some(streaming)),
            "Working…"
        );
    }

    /// The message Claude Code delivers when a subagent ends, as the
    /// transcript received it on 2026-10-08: the step it becomes says what
    /// ended and how, keeps the report, and leaves nothing for a prompt's
    /// box.
    #[test]
    fn a_task_notification_is_read_as_the_step_it_reports() {
        let text = "<task-notification>\n\
            <task-id>a54396ae446d6860c</task-id>\n\
            <tool-use-id>toolu_01GHppHQNWZE4UtGrr1HdWKZ</tool-use-id>\n\
            <output-file>/tmp/claude-1000/tasks/a54396ae446d6860c.output</output-file>\n\
            <status>completed</status>\n\
            <summary>Agent \"Review WIT and OIDC brokers\" finished</summary>\n\
            <result>## Findings\n\n- the broker trusts `<status>` blindly</result>\n\
            <usage><total_tokens>5120</total_tokens></usage>\n\
            </task-notification>\n\
            Full transcript available at: /tmp/claude-1000/tasks/a54396ae446d6860c.output";
        let (notes, rest) = task_notifications(text).expect("a notification");
        assert_eq!(rest, "");
        assert_eq!(
            notes,
            vec![TaskNotification {
                status: Some("completed".into()),
                summary: Some("Agent \"Review WIT and OIDC brokers\" finished".into()),
                report: Some("## Findings\n\n- the broker trusts `<status>` blindly".into()),
                tool_use_id: Some("toolu_01GHppHQNWZE4UtGrr1HdWKZ".into()),
            }]
        );
        assert_eq!(
            notes[0].title(),
            "Agent \"Review WIT and OIDC brokers\" finished"
        );
        assert_eq!(notes[0].tone(), Some("ok"));
    }

    /// Two at once are two steps; a failure is red; and a message that
    /// does not open with one is the user's, however it mentions the tag.
    #[test]
    fn only_a_message_that_opens_with_a_notification_is_one() {
        let text = "<task-notification><status>failed</status></task-notification>\n\
                    <task-notification><status>killed</status></task-notification>\n\
                    and then this";
        let (notes, rest) = task_notifications(text).expect("notifications");
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].title(), "Background task failed");
        assert_eq!(notes[0].tone(), Some("fail"));
        assert_eq!(notes[1].tone(), Some("cut"));
        assert_eq!(notes[1].report, None);
        assert_eq!(rest, "and then this");
        assert_eq!(
            task_notifications("why does <task-notification> show raw?"),
            None
        );
    }

    #[test]
    fn the_token_a_sign_in_printed_is_found_and_a_mention_of_one_is_not() {
        let token = "sk-ant-oat01-Abc123_def-456GHIjkl789MNOpqr012STUvwx345YZAbcd678EFGhij901";
        let printed = format!(
            "Your long-lived authentication token:\n\n{token}\n\nStore this token securely.\n$ "
        );
        assert_eq!(find_setup_token(&printed).as_deref(), Some(token));
        assert_eq!(
            find_setup_token("run claude setup-token to get an sk-ant-oat token"),
            None
        );
        assert_eq!(find_setup_token(""), None);
    }

    /// The CLI's box wraps a token wider than the tab: the rows are joined
    /// back, box edges and padding dropped, and the sentence after the box
    /// is left alone.
    #[test]
    fn a_token_the_tab_wrapped_is_read_across_its_rows() {
        let (head, tail) = (
            "sk-ant-oat01-Abc123_def-456GHIjkl789MNOpqr012STU",
            "vwx345YZAbcd678EFGhij901klm234NOPqrs567",
        );
        let whole_token = format!("{head}{tail}");
        let boxed = format!(
            "╭──────────────────────────────────────────────────────╮\n\
             │ Your long-lived authentication token:                │\n\
             │                                                      │\n\
             │ {head} │\n\
             │ {tail}         │\n\
             │                                                      │\n\
             │ Store this token securely.                           │\n\
             ╰──────────────────────────────────────────────────────╯\n"
        );
        assert_eq!(
            find_setup_token(&boxed).as_deref(),
            Some(whole_token.as_str())
        );
        // Wrapped bare, at the row's edge, with the sentence right after.
        let bare = format!("{head}\n{tail}\nStore this token securely.\n");
        assert_eq!(
            find_setup_token(&bare).as_deref(),
            Some(whole_token.as_str())
        );
        // What follows a whole token is a sentence, and a sentence is not
        // a continuation: the CLI's closing line has spaces and a stop.
        let whole = format!("{head}{tail}\nAll done.\n");
        assert_eq!(
            find_setup_token(&whole).as_deref(),
            Some(whole_token.as_str())
        );
        // As VTE hands the rows over: the CLI wrapped at 80 columns, the tab
        // is wider, and each row is padded with blanks to the tab's width.
        let padded = format!(
            "Your OAuth token (valid for 1 year):{:20}\n{:100}\n{:100}\n{:100}\nStore this token \
             securely. You won't be able to see it again.\n",
            "", "", head, tail
        );
        assert_eq!(
            find_setup_token(&padded).as_deref(),
            Some(whole_token.as_str())
        );
    }

    /// What Claude Code advertised on 2026-09-16, read off this
    /// environment's own session. The near-misses matter more than the
    /// hits: `opus` and `fable` are the ids a coordinator reaches for, and
    /// neither is in the list.
    fn claude_code_models() -> Vec<(String, String)> {
        [
            ("default", "Default"),
            ("opus[1m]", "Opus (1M context)"),
            ("sonnet", "Sonnet"),
            ("sonnet[1m]", "Sonnet (1M context)"),
            ("haiku", "Haiku"),
            ("claude-fable-5-1[1m]", "Fable (1M context)"),
        ]
        .into_iter()
        .map(|(value, name)| (value.to_string(), name.to_string()))
        .collect()
    }

    /// The three answers a session can give a chosen model, and which of
    /// them the chat keeps.
    ///
    /// The distinction this pins is the one i-0029 was about: a chat
    /// running the agent's default because nobody chose, and a chat
    /// running it because what was chosen does not exist, are different
    /// states, and every surface reported them the same way.
    #[test]
    fn a_chosen_model_is_in_force_advertised_or_refused_by_name() {
        let models = claude_code_models();

        // Nobody chose: the session runs what it reports, and there is
        // nothing to remember or to complain about.
        let nothing = resolve_model(None, &models, "default");
        assert_eq!(nothing, ModelOutcome::Default("default".into()));
        assert_eq!(nothing.running(), "default");
        assert_eq!(nothing.refused(), None);
        assert_eq!(nothing.remembered(), None);

        // An advertised id is in force, and is kept for the next session.
        let took = resolve_model(Some("sonnet"), &models, "default");
        assert_eq!(took, ModelOutcome::InForce("sonnet".into()));
        assert_eq!(took.running(), "sonnet");
        assert_eq!(took.remembered(), Some("sonnet"));

        // A near miss is a miss. `opus` is not `opus[1m]`, and this is the
        // exact value i-0029 was started with.
        let missed = resolve_model(Some("opus"), &models, "default");
        assert_eq!(
            missed,
            ModelOutcome::Refused {
                wanted: "opus".into(),
                running: "default".into(),
            }
        );
        assert_eq!(
            missed.running(),
            "default",
            "a refused choice does not stop the chat — it runs the agent's default"
        );
        assert_eq!(missed.refused(), Some("opus"));
        assert_eq!(
            missed.remembered(),
            None,
            "a value the agent does not advertise is never sent to it again"
        );

        // And the sentence that says so names the ids that do exist, so
        // the reader can pick one.
        let said = model_refusal("Claude Code", "opus", &models);
        assert!(said.contains("\"opus\""), "{said}");
        assert!(said.contains("opus[1m]"), "{said}");
        assert!(said.contains("its default"), "{said}");

        // An agent with no model option at all gets its own sentence: an
        // empty list would read as something to search.
        let none_at_all = model_refusal("Some Agent", "sonnet", &[]);
        assert!(
            none_at_all.contains("no model choice at all"),
            "{none_at_all}"
        );
    }

    /// A chat with nothing under way, its container up and settled.
    fn idle_chat() -> LoadingFacts {
        LoadingFacts {
            needs_auth: false,
            session_live: false,
            drawing_history: false,
            reattaching: false,
            client_live: false,
            resuming: false,
            relocated: false,
            reconnect_due: false,
            wait: ContainerWait::Idle,
            refused_launch: false,
            container: None,
            agent_owed: false,
        }
    }

    #[test]
    fn a_chat_loads_from_its_first_wait_to_its_session() {
        // Nothing asked for, nothing shown: the empty page invites a send.
        assert_eq!(loading(&idle_chat()), None);
        // Held for its container, which says what it is doing; one that
        // says nothing yet is still waited on.
        let held = LoadingFacts {
            wait: ContainerWait::Waiting,
            container: Some(Loading::StartingContainer),
            ..idle_chat()
        };
        assert_eq!(loading(&held), Some(Loading::StartingContainer));
        assert_eq!(
            loading(&LoadingFacts {
                container: None,
                ..held.clone()
            }),
            Some(Loading::Container)
        );
        // Up, and asked whether it can host the agent.
        assert_eq!(
            loading(&LoadingFacts {
                container: Some(Loading::Hosting),
                ..held.clone()
            }),
            Some(Loading::Hosting)
        );
        // The process spawned, fresh or resuming, in or out.
        let spawned = LoadingFacts {
            client_live: true,
            relocated: true,
            ..idle_chat()
        };
        assert_eq!(
            loading(&spawned),
            Some(Loading::Agent { in_container: true })
        );
        let resuming = LoadingFacts {
            resuming: true,
            ..spawned.clone()
        };
        assert_eq!(loading(&resuming), Some(Loading::Conversation));
        // Ready: loading until the record is drawn, and not after.
        let ready = LoadingFacts {
            session_live: true,
            drawing_history: true,
            ..spawned
        };
        assert_eq!(loading(&ready), Some(Loading::Conversation));
        assert_eq!(
            loading(&LoadingFacts {
                drawing_history: false,
                ..ready
            }),
            None
        );
        // A reconnect armed is the agent coming again.
        assert_eq!(
            loading(&LoadingFacts {
                reconnect_due: true,
                ..idle_chat()
            }),
            Some(Loading::Again)
        );
    }

    /// An attach to an agent that kept running says so from the moment the
    /// host answers until the chat has caught up on what it did — while its
    /// record is drawn too — and nothing after.
    #[test]
    fn a_chat_reattaches_until_it_has_caught_up() {
        let attaching = LoadingFacts {
            client_live: true,
            relocated: true,
            resuming: true,
            reattaching: true,
            ..idle_chat()
        };
        assert_eq!(loading(&attaching), Some(Loading::Reattaching));
        let drawing = LoadingFacts {
            session_live: true,
            drawing_history: true,
            ..attaching.clone()
        };
        assert_eq!(loading(&drawing), Some(Loading::Reattaching));
        let catching_up = LoadingFacts {
            drawing_history: false,
            ..drawing
        };
        assert_eq!(loading(&catching_up), Some(Loading::Reattaching));
        assert_eq!(
            loading(&LoadingFacts {
                reattaching: false,
                ..catching_up
            }),
            None
        );
        assert_eq!(
            Loading::Reattaching.title("Claude Code"),
            "Reattaching to Claude Code"
        );
        // Never "restarting": nobody knows how long the IDE was gone.
        assert!(!Loading::Reattaching.words().contains("restart"));
    }

    /// A chat waiting for its container gives up only on a state that
    /// says nothing is coming. Placing a checkout publishes `ConfigDetected`
    /// (or `NoConfig`) on its way to a start, and the note once read that as
    /// the container having failed, a moment before it came up.
    #[test]
    fn a_placed_checkout_is_still_coming() {
        use taste_core::event::DevcontainerStateEvent as S;
        for state in [S::ConfigDetected, S::NoConfig] {
            assert_eq!(waited_for(false, &state), Waited::Coming, "{state:?}");
        }
        assert_eq!(waited_for(false, &S::Stopped), Waited::NotComing);
        let failed = S::Failed {
            message: "boom".into(),
        };
        assert_eq!(waited_for(false, &failed), Waited::NotComing);
        let running = S::Running {
            container_id: "abc".into(),
            change: None,
        };
        assert_eq!(waited_for(true, &running), Waited::Up);
        // Running without an exec target yet is still on its way.
        assert_eq!(waited_for(false, &running), Waited::Coming);
    }

    #[test]
    fn a_final_answer_ends_the_loading_state() {
        // Sign-in stands in the way, whatever else is under way.
        assert_eq!(
            loading(&LoadingFacts {
                needs_auth: true,
                client_live: true,
                ..idle_chat()
            }),
            None
        );
        // A refused launch waits while its container is still coming —
        // David's case, a machine with no `npx` and a container being
        // asked — and stops waiting once nothing more is: stopped, failed,
        // unable to host it, or a channel that would not open, each of
        // which `container_loading` reads as `None`.
        let refused = LoadingFacts {
            refused_launch: true,
            container: Some(Loading::Hosting),
            ..idle_chat()
        };
        assert_eq!(loading(&refused), Some(Loading::Hosting));
        assert_eq!(
            loading(&LoadingFacts {
                container: None,
                ..refused
            }),
            None
        );
        // Parked — looked at, never started — waits on a send, not on
        // anything under way.
        assert_eq!(
            loading(&LoadingFacts {
                wait: ContainerWait::Parked,
                container: Some(Loading::Container),
                agent_owed: true,
                ..idle_chat()
            }),
            None
        );
        // A conversation to resume when its environment settles waits on
        // it while it comes, and not once it has settled down.
        let owed = LoadingFacts {
            agent_owed: true,
            container: Some(Loading::Building),
            ..idle_chat()
        };
        assert_eq!(loading(&owed), Some(Loading::Building));
        assert_eq!(
            loading(&LoadingFacts {
                container: None,
                ..owed
            }),
            None
        );
    }

    #[test]
    fn only_the_agent_starting_is_called_starting() {
        // A wait on the environment is said as one, with nothing turning.
        for wait in [
            Loading::Preparing("bringing up the workspace's VM".into()),
            Loading::Building,
            Loading::StartingContainer,
            Loading::Container,
            Loading::Paused,
        ] {
            assert!(!wait.starting(), "{wait:?}");
            assert_eq!(wait.title("Claude Code"), "Claude Code is not running yet");
        }
        for start in [
            Loading::Hosting,
            Loading::Agent { in_container: true },
            Loading::Conversation,
        ] {
            assert!(start.starting(), "{start:?}");
            assert_eq!(start.title("Claude Code"), "Starting Claude Code");
        }
        assert_eq!(
            Loading::Reattaching.title("Claude Code"),
            "Reattaching to Claude Code"
        );
    }

    #[test]
    fn a_loading_phase_is_a_sentence_on_the_page() {
        assert_eq!(
            Loading::Preparing("bringing up the workspace's VM".into()).sentence(),
            "Bringing up the workspace's VM"
        );
        assert_eq!(
            Loading::Hosting.sentence(),
            "Asking the container whether it can run the agent"
        );
    }

    #[test]
    fn a_stopped_issue_environments_chat_does_not_spawn() {
        // Its container stopped on purpose: the agent's connection closing
        // is not reconnected...
        assert!(parked_by_stop(false, true, false, false));
        // ...where a rebuild or a move brings it back on its own, and the
        // coordinator speaks whatever its container is doing.
        assert!(!parked_by_stop(false, true, true, false));
        assert!(!parked_by_stop(false, true, false, true));
        assert!(!parked_by_stop(true, true, false, false));
        assert!(!parked_by_stop(false, false, false, false));
        // ...and every later spawn — a settled state's, a reconnect's — is
        // parked, never put outside the container it would have started.
        let stopped = GateFacts {
            outside_possible: true,
            primary: false,
            inside_container: false,
            gave_up: false,
            live_agent: false,
            env: Some(EnvGate {
                has_exec_target: false,
                hosting_unknown: false,
                in_transition: false,
                can_start: true,
                settled_down: true,
            }),
        };
        assert_eq!(container_gate(stopped), Gate::StartThenHold);
        assert!(parks_spawn(container_gate(stopped), true));
        // Not stopped — never built, or failed — it goes as it always did.
        assert!(!parks_spawn(container_gate(stopped), false));
        // Up, it spawns.
        let up = GateFacts {
            env: Some(EnvGate {
                has_exec_target: true,
                can_start: false,
                settled_down: false,
                ..stopped.env.unwrap()
            }),
            ..stopped
        };
        assert!(!parks_spawn(container_gate(up), false));
    }

    #[test]
    fn the_stop_note_says_it_in_one_line() {
        assert!(CONTAINER_STOPPED_NOTE.contains("stopped"));
        assert!(
            !CONTAINER_STOPPED_NOTE.contains("sending"),
            "the composer's line says that"
        );
        assert!(!CONTAINER_STOPPED_NOTE.contains('\n'));
    }

    #[test]
    fn only_the_primarys_first_prompt_of_a_session_is_briefed() {
        assert_eq!(first_brief(true, false), FirstBrief::Coordinator);
        assert_eq!(first_brief(true, true), FirstBrief::Nothing);
        assert_eq!(first_brief(false, false), FirstBrief::Nothing);
        assert_eq!(first_brief(false, true), FirstBrief::Nothing);
    }

    #[test]
    fn outside_the_users_own_environment_the_container_goes_first() {
        let env = |has_exec_target, in_transition, can_start| {
            Some(EnvGate {
                has_exec_target,
                hosting_unknown: false,
                in_transition,
                can_start,
                settled_down: false,
            })
        };
        let facts = GateFacts {
            outside_possible: true,
            primary: false,
            inside_container: false,
            gave_up: false,
            live_agent: false,
            env: env(false, false, true),
        };

        // A stopped environment is started, and the agent waits for it
        // (David, 2026-09-08: "outside the personal env, the container
        // should be started before the agent starts").
        assert_eq!(container_gate(facts), Gate::StartThenHold);
        // ...one already on its way is not started twice.
        assert_eq!(
            container_gate(GateFacts {
                env: env(false, true, false),
                ..facts
            }),
            Gate::Hold
        );
        // ...and one that is up is not waited for at all.
        assert_eq!(
            container_gate(GateFacts {
                env: env(true, false, false),
                ..facts
            }),
            Gate::Spawn
        );
        // ...unless nobody knows yet whether it can host the agent: the
        // probe is running, and `Running` is republished when it answers.
        // Spawning in that gap put a clone's whole first turn outside its
        // container, against the read-only stand-in.
        assert_eq!(
            container_gate(GateFacts {
                env: Some(EnvGate {
                    hosting_unknown: true,
                    ..env(true, false, false).unwrap()
                }),
                ..facts
            }),
            Gate::Hold
        );

        // The user's own environment does not wait once things have
        // settled: its chat is the coordinator, and a silent coordinator
        // cannot say why...
        assert_eq!(
            container_gate(GateFacts {
                outside_possible: true,
                primary: true,
                ..facts
            }),
            Gate::Spawn
        );
        // ...but while the IDE is still getting it somewhere to run, it
        // waits like everyone else, rather than spending a session outside.
        assert_eq!(
            container_gate(GateFacts {
                outside_possible: true,
                primary: true,
                env: Some(EnvGate {
                    has_exec_target: false,
                    hosting_unknown: true,
                    in_transition: true,
                    can_start: false,
                    settled_down: false,
                }),
                ..facts
            }),
            Gate::Hold
        );
        // ...and so does it while its container is up and has not yet said
        // whether it can host the agent: an adopted container is in that
        // state until its probe answers.
        assert_eq!(
            container_gate(GateFacts {
                outside_possible: true,
                primary: true,
                env: Some(EnvGate {
                    hosting_unknown: true,
                    ..env(true, false, false).unwrap()
                }),
                ..facts
            }),
            Gate::Hold
        );
        // Answered, it spawns: in the container, or outside with the
        // reason said.
        assert_eq!(
            container_gate(GateFacts {
                outside_possible: true,
                primary: true,
                env: env(true, false, false),
                ..facts
            }),
            Gate::Spawn
        );
        // On a machine that cannot run it outside a container, it waits
        // for the container whenever one is coming — at a launch, before
        // the IDE has said it is preparing — rather than being refused in
        // front of the user while the container comes up.
        let not_started = EnvGate {
            has_exec_target: false,
            hosting_unknown: true,
            in_transition: false,
            can_start: true,
            settled_down: false,
        };
        assert_eq!(
            container_gate(GateFacts {
                outside_possible: false,
                primary: true,
                env: Some(not_started),
                ..facts
            }),
            Gate::Hold
        );
        // Stopped or failed, nothing is coming: it spawns, and its refusal
        // says so.
        assert_eq!(
            container_gate(GateFacts {
                outside_possible: false,
                primary: true,
                env: Some(EnvGate {
                    settled_down: true,
                    ..not_started
                }),
                ..facts
            }),
            Gate::Spawn
        );
        // And a machine that can run it outside starts it at once, as ever.
        assert_eq!(
            container_gate(GateFacts {
                outside_possible: true,
                primary: true,
                env: Some(not_started),
                ..facts
            }),
            Gate::Spawn
        );

        // EVERY "no" ends in a spawn. Below the container rungs there is
        // no podman and nothing will ever come up; an agent held back
        // there is an agent that never starts.
        for hopeless in [
            GateFacts { env: None, ..facts },
            GateFacts {
                env: env(false, false, false),
                ..facts
            },
        ] {
            assert_eq!(container_gate(hopeless), Gate::GiveUp, "{hopeless:?}");
        }
        // Once given up on, it is not asked again — otherwise the release
        // path and the gate would take turns forever.
        assert_eq!(
            container_gate(GateFacts {
                gave_up: true,
                ..facts
            }),
            Gate::Spawn
        );
        // An agent already running is not waiting for anything: `activate`
        // is idempotent and this is one of the ways it stays that way.
        assert_eq!(
            container_gate(GateFacts {
                live_agent: true,
                ..facts
            }),
            Gate::Spawn
        );
        // The IDE inside its own devcontainer has no containers to start.
        assert_eq!(
            container_gate(GateFacts {
                inside_container: true,
                ..facts
            }),
            Gate::Spawn
        );
    }

    /// What a "don't ask again" on this card would actually bind, and
    /// whether the IDE will keep any of it.
    ///
    /// The note is the only place the user is told before answering, and
    /// the answer differs by call: the IDE keeps a standing yes about its
    /// own harmless tools for the whole project, keeps nothing about a tool
    /// that runs code, and keeps nothing about an agent's own tools — whose
    /// grain is the command line, which is the agent's to hold.
    #[test]
    fn the_card_says_what_a_standing_answer_would_bind() {
        use agent_client_protocol::v1::schema::{
            PermissionOption, RequestPermissionRequest, ToolCallUpdate, ToolCallUpdateFields,
        };
        let offering = |title: &str, standing: &[PermissionOptionKind]| {
            let mut fields = ToolCallUpdateFields::new();
            fields.title = Some(title.into());
            let mut options = vec![
                PermissionOption::new("deny", "Reject", PermissionOptionKind::RejectOnce),
                PermissionOption::new("allow", "Allow", PermissionOptionKind::AllowOnce),
            ];
            for kind in standing {
                options.push(PermissionOption::new("standing", "Don't ask again", *kind));
            }
            RequestPermissionRequest::new("s", ToolCallUpdate::new("call", fields), options)
        };
        let ask = |title: &str, standing: bool| {
            offering(
                title,
                if standing {
                    &[PermissionOptionKind::AllowAlways][..]
                } else {
                    &[]
                },
            )
        };

        // The complaint's own call, in the dress its adapter gives it.
        for dressed in [
            "mcp__taste-ide__ide_search",
            "taste-ide-ide_search",
            "ide_search",
        ] {
            assert_eq!(
                standing_tool(&ask(dressed, true)).as_deref(),
                Some("ide_search"),
                "{dressed}"
            );
            let note = permission_scope_note(&ask(dressed, true), "Claude Code", "i-0025")
                .expect("a standing answer was offered");
            assert!(note.contains("this project"), "{note}");
            assert!(note.contains("every environment"), "{note}");
        }

        // A tool that runs code: the agent may still be told "always", and
        // the card says plainly that the IDE keeps no standing YES.
        let exec = permission_scope_note(&ask("ide_exec", true), "Claude Code", "i-0025").unwrap();
        assert!(exec.contains("runs code"), "{exec}");
        assert!(exec.contains("i-0025"), "{exec}");
        assert!(!exec.contains("this project"), "{exec}");
        // ...but a standing NO about it is kept, because refusing is never
        // a widening, and the card must not claim otherwise. Both offered:
        // both halves said.
        let both = permission_scope_note(
            &offering(
                "ide_exec",
                &[
                    PermissionOptionKind::AllowAlways,
                    PermissionOptionKind::RejectAlways,
                ],
            ),
            "Claude Code",
            "i-0025",
        )
        .unwrap();
        assert!(
            both.contains("A standing no is kept for this project"),
            "{both}"
        );
        assert!(both.contains("runs code"), "{both}");
        // Only the refusal offered: nothing is withheld, so nothing is
        // hedged.
        let refusal = permission_scope_note(
            &offering("ide_exec", &[PermissionOptionKind::RejectAlways]),
            "Claude Code",
            "i-0025",
        )
        .unwrap();
        assert!(refusal.contains("Kept for this project"), "{refusal}");
        assert!(!refusal.contains("runs code"), "{refusal}");

        // A call that carries its name is read by it, not by its title:
        // the IDE's tool asked about in words is still the IDE's tool, and
        // the agent's shell titled like one is not.
        let named = |name: &str, title: &str| {
            let mut request = ask(title, true);
            request.tool_call.fields.name = Some(name.into());
            request
        };
        assert_eq!(
            standing_tool(&named(
                "mcp__taste-ide__ide_search",
                "Searching the project"
            ))
            .as_deref(),
            Some("ide_search")
        );
        assert_eq!(standing_tool(&named("Bash", "ide_search")), None);

        // An agent's own tool has no grain the IDE can key on…
        assert_eq!(standing_tool(&ask("Bash", true)), None);
        let bash = permission_scope_note(&ask("Bash", true), "Claude Code", "i-0025").unwrap();
        assert!(bash.contains("Claude Code"), "{bash}");
        assert!(!bash.contains("this project"), "{bash}");

        // …and a request that offers no standing answer gets no line at
        // all: there is nothing to explain, and the card stays short.
        assert_eq!(
            permission_scope_note(&ask("mcp__taste-ide__ide_search", false), "a", "b"),
            None
        );
    }

    /// The first prompt of a start survives a container podman will not
    /// accept an exec into yet — the whole of i-0011, walked in the order
    /// the log records it.
    ///
    /// The timeline is the issue's, verbatim: the environment announces
    /// itself available, the agent spawns two seconds later, podman refuses
    /// the exec ("can only create exec sessions on running containers:
    /// container state improper"), the process is gone before it ever
    /// reached `Ready`, and the brief arrives somewhere inside all that.
    /// Nine starts on record hit it and lost the brief every time, leaving
    /// an issue claimed, an environment running, a slot spent, and nothing
    /// happening inside it.
    ///
    /// Walked as a sequence rather than pinned one decision at a time,
    /// because the sequence is the defect: a container that is merely slow
    /// reaches a state where each answer on its own is defensible and the
    /// message is gone between them.
    #[test]
    fn the_first_prompt_survives_a_container_slow_to_accept_an_exec() {
        // 16:32:06 — `issue_start` has cloned the environment and its
        // container is coming up. The agent is held back for it, which is
        // the ordering `b85b8ac` established.
        let gate = container_gate(GateFacts {
            outside_possible: true,
            primary: false,
            inside_container: false,
            gave_up: false,
            live_agent: false,
            env: Some(EnvGate {
                has_exec_target: false,
                hosting_unknown: false,
                in_transition: false,
                can_start: true,
                settled_down: false,
            }),
        });
        assert_eq!(gate, Gate::StartThenHold);

        // 16:32:07 — the brief arrives while the chat is still waiting.
        // THIS is where it used to be dropped: no live agent, so the send
        // was refused and `issue_start` answered "exists but did not take
        // the issue".
        let waiting = SendFacts {
            live_agent: false,
            awaiting_container: true,
            environment_in_transition: true,
            held_ahead: false,
        };
        assert_eq!(
            delivery(waiting),
            Delivery::Hold,
            "the tool's own description promises the first prompt is queued while the \
             container comes up"
        );
        assert_eq!(
            holding_label("i-0007", true),
            "queued — sends when i-0007 is up",
            "and the card says what it is waiting for, not merely that it waits"
        );

        // 16:32:08 — the container settles, the agent spawns into it, and
        // podman refuses the exec. The process dies before `Ready`, so
        // there is no session id: the conversation never started.
        assert!(
            !flush_wanted(SendFacts {
                live_agent: false,
                awaiting_container: false,
                environment_in_transition: false,
                held_ahead: false,
            }),
            "nothing is handed to an agent that is not there"
        );
        assert!(
            reconnect_wanted(false, true),
            "a chat that died before its first Ready has no session to resume — and \
             giving up there is what stranded the brief"
        );
        // ...and the negative that keeps that honest: a disconnect nobody
        // is waiting on stays quiet, which is what the user asked for when
        // they ended the session.
        assert!(!reconnect_wanted(false, false));

        // 16:32:24 — the respawn lands in a container that will now take
        // an exec, and reaches Ready. The brief goes, unprompted, with
        // nobody having noticed or re-sent it.
        assert!(flush_wanted(SendFacts {
            live_agent: true,
            awaiting_container: false,
            environment_in_transition: false,
            held_ahead: false,
        }));
        // Not a moment sooner: an environment still on its way keeps its
        // queue, because the point of holding was to reach an agent living
        // beside the files rather than the topology about to replace it.
        assert!(!flush_wanted(SendFacts {
            live_agent: true,
            awaiting_container: false,
            environment_in_transition: true,
            held_ahead: false,
        }));
        assert!(!flush_wanted(SendFacts {
            live_agent: true,
            awaiting_container: true,
            environment_in_transition: false,
            held_ahead: false,
        }));
    }

    /// A hold is a promise, so it is only ever made when something is
    /// coming — and a refusal only when nothing is.
    ///
    /// The failure this rules out is the mirror of i-0011 and worse in the
    /// same way: a prompt held for an agent nobody is bringing up reads as
    /// dispatched and never runs, which is exactly the "claimed issue with
    /// no task" the dropped prompt produced. Exhaustive, because there are
    /// only eight states and one of them being wrong is silent.
    #[test]
    fn a_prompt_is_held_only_when_something_is_bringing_an_agent_up() {
        for live_agent in [false, true] {
            for awaiting_container in [false, true] {
                for environment_in_transition in [false, true] {
                    // With messages already held, a send waits behind them,
                    // whatever else is true: written later, sent later.
                    let behind = SendFacts {
                        live_agent,
                        awaiting_container,
                        environment_in_transition,
                        held_ahead: true,
                    };
                    assert_eq!(delivery(behind), Delivery::Hold, "{behind:?}");
                    let facts = SendFacts {
                        live_agent,
                        awaiting_container,
                        environment_in_transition,
                        held_ahead: false,
                    };
                    match delivery(facts) {
                        Delivery::Send => assert!(live_agent, "{facts:?}"),
                        Delivery::Hold => assert!(
                            awaiting_container || environment_in_transition,
                            "a hold with nothing coming is a prompt nobody will collect: \
                             {facts:?}"
                        ),
                        Delivery::Refuse => assert!(
                            !live_agent && !awaiting_container && !environment_in_transition,
                            "refused while something was on its way: {facts:?}"
                        ),
                    }
                }
            }
        }
    }

    /// A send refused because nothing is bringing an agent up says why,
    /// and never that one is on its way: it once said "it reconnects on
    /// its own — try again shortly" over a launch refused for good
    /// (2026-11-17, the IDE's node unable to run in the container and no
    /// `npx` outside it).
    #[test]
    fn a_refused_send_says_why_and_promises_nothing() {
        let hosting = "x has no node the agent can run on";
        let launch = "this machine has no npx to run this agent outside a container";
        let cases = [
            unsent_why("Claude Code", Some(hosting), Some(launch)),
            unsent_why("Claude Code", None, Some(launch)),
            unsent_why("Claude Code", Some(hosting), None),
            unsent_why("Claude Code", None, None),
        ];
        for said in &cases {
            assert!(said.starts_with("Claude Code "), "{said}");
            for promise in ["reconnect", "shortly", "try again"] {
                assert!(!said.contains(promise), "promises a retry: {said}");
            }
        }
        assert!(
            cases[0].contains(hosting) && cases[0].contains(launch),
            "{}",
            cases[0]
        );
        assert!(cases[1].contains(launch), "{}", cases[1]);
        assert!(cases[2].contains(hosting), "{}", cases[2]);
    }

    /// An edit through the IDE's tools is shaped as Claude Code's own: a
    /// diff of what it replaces, a title naming the file; a whole-file
    /// write is a diff with nothing before it.
    #[test]
    fn an_ide_edit_is_drawn_as_an_edit() {
        let input = serde_json::json!({
            "path": "/w/STYLE.md", "old_string": "a", "new_string": "b"
        });
        let (content, path) =
            ide_edit_shape("mcp__taste-ide__ide_edit_file", Some(&input)).unwrap();
        assert_eq!(path, std::path::Path::new("/w/STYLE.md"));
        match &content[0] {
            ToolCallContent::Diff(diff) => {
                assert_eq!(diff.old_text.as_deref(), Some("a"));
                assert_eq!(diff.new_text, "b");
            }
            other => panic!("not a diff: {other:?}"),
        }
        assert_eq!(
            edit_title("mcp__taste-ide__ide_edit_file", &path),
            "Edit /w/STYLE.md"
        );
        assert_eq!(
            edit_title(
                "mcp__taste-ide__ide_write_file",
                std::path::Path::new("/var/home/core/taste/a8583d2b/primary/deck/main.typ")
            ),
            "Write deck/main.typ"
        );
        let read = serde_json::json!({
            "path": "/var/home/core/taste/a8583d2b/i-0003/STYLE.md", "pages": "2-3"
        });
        assert_eq!(
            tool_headline("mcp__taste-ide__ide_read_file", Some(&read)).as_deref(),
            Some("Read STYLE.md · i-0003, pages 2-3")
        );
        let write = serde_json::json!({ "path": "/w/new.md", "content": "x" });
        let (content, _) = ide_edit_shape("mcp__taste-ide__ide_write_file", Some(&write)).unwrap();
        assert!(matches!(&content[0], ToolCallContent::Diff(d) if d.old_text.is_none()));
        assert!(ide_edit_shape("mcp__taste-ide__ide_edit_file", None).is_none());
        assert!(!is_ide_edit_title("mcp__taste-ide__ide_read_file"));
    }

    /// A briefing a replay brings back as a message's first block is drawn
    /// as the notes live drew, not as words in the user's card.
    #[test]
    fn a_replayed_briefing_comes_back_as_its_notes() {
        let briefing = format!(
            "{}\n\n---\n\nWHERE YOU ARE (the IDE sends this when your environment changes)\n\
             Environment: primary\nMode: container: the project's own\n\n---\n\n{BRIEFING_TAIL}",
            taste_core::orchestration::coordinator_brief()
        );
        assert!(briefing.trim_end().ends_with(BRIEFING_TAIL));
        assert_eq!(
            briefing_notes(&briefing),
            vec![
                "briefed as the coordinator with this prompt".to_string(),
                "oriented with this prompt: container mode".to_string(),
            ]
        );
        assert!(briefing_notes("just the user's words").is_empty());
    }

    /// No tool's internal name reaches the user, at any moment of the call
    /// (David, 2026-10-09: "I don't want to see the internal
    /// function/method names in even transitory circumstances"): every
    /// tool the IDE's MCP server defines has English, an edit has it
    /// before its arguments name the file, and another server's tool is
    /// its name in words.
    #[test]
    fn no_step_wears_a_tools_internal_name() {
        let sources = [
            include_str!("../../taste-mcp/src/server.rs"),
            include_str!("../../taste-mcp/src/orchestration.rs"),
        ];
        let mut defined = Vec::new();
        for source in sources {
            let mut rest = source;
            while let Some(at) = rest.find("tool(") {
                rest = &rest[at + "tool(".len()..];
                let trimmed = rest.trim_start();
                let Some(quoted) = trimmed.strip_prefix('"') else {
                    continue;
                };
                let name: String = quoted
                    .chars()
                    .take_while(|c| c.is_ascii_lowercase() || *c == '_')
                    .collect();
                if quoted[name.len()..].starts_with('"') && !name.is_empty() {
                    defined.push(name);
                }
            }
        }
        assert!(defined.len() > 40, "found only {defined:?}");
        for name in &defined {
            let title = format!("mcp__taste-ide__{name}");
            let worded =
                step_title(&title, None, None).unwrap_or_else(|| panic!("{title} has no wording"));
            assert!(
                act_kind(&title).is_some() || tool_headline(&title, None).is_some(),
                "{name} falls back to its name in words: {worded}"
            );
            assert!(!worded.contains('_'), "{name} is shown as {worded:?}");
        }

        assert_eq!(
            step_title("mcp__taste-ide__ide_write_file", None, None).as_deref(),
            Some("Write a file")
        );
        assert_eq!(
            step_title("mcp__taste-ide__ide_edit_file", None, None).as_deref(),
            Some("Edit a file")
        );
        let edit = serde_json::json!({
            "path": "/var/home/core/taste/a8583d2b/primary/src/lib.rs"
        });
        assert_eq!(
            step_title("mcp__taste-ide__ide_edit_file", Some(&edit), None).as_deref(),
            Some("Edit src/lib.rs")
        );
        assert_eq!(
            step_title("mcp__claude_ai_Slack__slack_send_message", None, None).as_deref(),
            Some("Slack Send Message (claude_ai_Slack)")
        );
        assert_eq!(
            step_title("mcp__taste-ide__a_tool_from_tomorrow", None, None).as_deref(),
            Some("A Tool From Tomorrow (IDE)")
        );
        // The adapter's own titles are words already.
        for own in [
            "Bash",
            "Read",
            "Read filetree.rs",
            "cargo test -p taste-app",
        ] {
            assert_eq!(step_title(own, None, None), None, "{own}");
        }
    }

    #[test]
    fn the_ides_own_tools_say_what_they_are_doing() {
        let asked = serde_json::json!({"query": "gauge"});
        assert_eq!(
            tool_headline("mcp__taste-ide__ide_search", Some(&asked)).as_deref(),
            Some("Search the project for \u{201c}gauge\u{201d}")
        );
        // ...in whichever dress the adapter gives the call.
        for dressed in [
            "taste-ide-ide_search",
            "ide_search",
            "ide_search (taste-ide MCP Server)",
        ] {
            assert!(tool_headline(dressed, Some(&asked)).is_some(), "{dressed}");
        }
        // The arguments may not have arrived with the title; the sentence
        // has to stand up without them rather than end on its preposition.
        assert_eq!(
            tool_headline("ide_search", None).as_deref(),
            Some("Search the project")
        );
        assert_eq!(
            tool_headline("mcp__taste-ide__environment_list", None).as_deref(),
            Some("Read the environments")
        );

        // A tool the IDE did not define is not given the IDE's wording:
        // `step_title` says its name in words, and the adapter's own
        // titles are left as they are.
        assert_eq!(tool_headline("Bash", None), None);
        assert_eq!(tool_headline("Read", None), None);
        // ...and the same "is the tool, does not merely mention it" rule
        // the acts are held to.
        assert_eq!(tool_headline("grep ide_search crates", None), None);
        // The acts are cards of their own, and say more than a name.
        assert_eq!(tool_headline("mcp__taste-ide__chat_send", None), None);
        assert_eq!(
            tool_headline("mcp__taste-ide__environment_create", None),
            None
        );
    }

    /// The coordinator's environment_create is a card of its own: under
    /// way by the name it was asked for, then the id it was given.
    #[test]
    fn a_created_environment_is_titled_by_its_name_and_id() {
        let input = serde_json::json!({"name": "payments spike", "model": "sonnet"});
        assert_eq!(
            step_title("mcp__taste-ide__environment_create", Some(&input), None).as_deref(),
            Some("Creating payments spike…")
        );
        let output = serde_json::json!({"env": "e-k7m2qx", "agent": "claude-code"});
        assert_eq!(
            step_title(
                "mcp__taste-ide__environment_create",
                Some(&input),
                Some(&output)
            )
            .as_deref(),
            Some("Created e-k7m2qx · payments spike · claude-code · sonnet")
        );
    }

    /// review_merge and environment_destroy are cards too: under way by
    /// the environment asked for, then what came of it.
    #[test]
    fn a_merge_and_a_destroy_say_what_came_of_them() {
        let input = serde_json::json!({"environment": "e-k7m2qx"});
        let title = |tool: &str, output: Option<serde_json::Value>| {
            step_title(tool, Some(&input), output.as_ref()).unwrap()
        };
        assert_eq!(
            title("mcp__taste-ide__review_merge", None),
            "Merging e-k7m2qx…"
        );
        assert_eq!(
            title(
                "mcp__taste-ide__review_merge",
                Some(serde_json::json!({"merged": true, "target": "main"}))
            ),
            "Merged e-k7m2qx into main"
        );
        assert_eq!(
            title(
                "mcp__taste-ide__review_merge",
                Some(serde_json::json!({"merged": false, "target": "main"}))
            ),
            "Did not merge e-k7m2qx"
        );
        let refused = serde_json::json!({"merged": false});
        assert_eq!(
            act_icon(ActKind::Merged, None, Some(&refused)).1,
            None,
            "a refused merge changed nothing; it is not a failure"
        );
        assert_eq!(
            title("mcp__taste-ide__environment_destroy", None),
            "Destroying e-k7m2qx…"
        );
        assert_eq!(
            title(
                "mcp__taste-ide__environment_destroy",
                Some(serde_json::json!({"destroyed": true}))
            ),
            "Destroyed e-k7m2qx"
        );
    }

    #[test]
    fn an_act_is_the_tool_itself_not_a_title_that_mentions_it() {
        for title in [
            "mcp__taste-ide__chat_send",
            "taste-ide-chat_send",
            "chat_send",
            "chat_send (taste-ide MCP Server)",
            "MCP__TASTE-IDE__CHAT_SEND",
        ] {
            assert_eq!(act_kind(title), Some(ActKind::Prompted), "{title}");
        }
        assert_eq!(
            act_kind("mcp__taste-ide__environment_create"),
            Some(ActKind::Created)
        );
        assert_eq!(
            act_kind("mcp__taste-ide__review_merge"),
            Some(ActKind::Merged)
        );
        assert_eq!(
            act_kind("mcp__taste-ide__environment_destroy"),
            Some(ActKind::Destroyed)
        );
        assert_eq!(act_kind("mcp__taste-ide__environment_list"), None);
        for title in [
            "Searching for 'chat_send|mcp-bridge|tas...'",
            "Viewing crates/taste-mcp/src/server.rs chat_send",
            "grep chat_send crates",
            "chat_send is documented in server.rs",
            "github-mcp-server-chat_send",
        ] {
            assert_eq!(act_kind(title), None, "{title}");
        }
    }

    /// The issue tools are gone (2026-12-02), and a conversation recorded
    /// while they were here still draws its calls to them: as MCP steps,
    /// their names in words, no act's card and no act's glyph.
    #[test]
    fn a_call_to_a_removed_issue_tool_draws_as_an_mcp_step() {
        for tool in [
            "issue_create",
            "issue_start",
            "issue_update",
            "issue_reorder",
            "issue_list",
            "review_list",
        ] {
            let title = format!("mcp__taste-ide__{tool}");
            assert_eq!(act_kind(&title), None, "{title}");
            let input = serde_json::json!({"issue": "i-0007", "title": "Keep the place"});
            let shown = step_title(&title, Some(&input), None).unwrap();
            assert!(shown.ends_with("(IDE)"), "{title}: {shown}");
        }
        let mut model = model::Model::default();
        let mut call =
            agent_client_protocol::v1::schema::ToolCall::new("old", "mcp__taste-ide__issue_create");
        call.raw_input = Some(serde_json::json!({"title": "Keep the place"}));
        call.status = ToolCallStatus::Completed;
        model.apply(SessionUpdate::ToolCall(call), false);
        let step = model
            .rows()
            .iter()
            .find_map(|row| match &row.kind {
                model::Kind::Step(step) => Some(step.as_ref()),
                _ => None,
            })
            .expect("the old call is a step");
        assert_eq!(step.act, None);
        assert_eq!(ChatPane::step_shown_title(step), "Issue Create (IDE)");
    }

    /// The shape `ide_exec` actually arrives in: an MCP tool call, so no
    /// adapter has a kind to give it and the card keeps its constructed
    /// `ToolKind::Other`. This is the exact case that fell through to the
    /// generic caption instead of the IN/OUT block (i-0017) — asking only
    /// the adapter's `ToolKind` must never again be "enough".
    #[test]
    fn ide_exec_is_a_command_even_with_no_useful_kind() {
        assert!(is_command_call(ToolKind::Other, "mcp__taste-ide__ide_exec"));
        assert!(is_command_call(ToolKind::Other, "ide_exec"));
        assert_eq!(
            command_console_text(
                r#"{"command":"podman -c vm exec c sh -c id","exit_code":0,"stdout":"uid=0(root)\n","stderr":"","output_truncated":false,"failure":null}"#
            )
            .as_deref(),
            Some("uid=0(root)"),
            "the wrapper and the bookkeeping stay out of OUT"
        );
        assert_eq!(
            command_console_text(r#"{"exit_code":2,"stdout":"a\n","stderr":"b: no\n"}"#).as_deref(),
            Some("a\nb: no\n[exit code 2]")
        );
        assert_eq!(
            command_console_text(r#"{"running":true,"handle":3,"stdout_so_far":"half"}"#)
                .as_deref(),
            Some("half\n[still running]")
        );
        assert_eq!(command_console_text("not json"), None);
        let fields = json_fields(
            r#"{"environment":"i-61v2gu","status":"unchanged","old":"531adbc6bb4c2b4250200b7e9b8684a23dde5f84","flagged_for_review":true,"note":null,"refs":["a","b"]}"#,
        )
        .unwrap();
        assert_eq!(
            fields,
            vec![
                ("Environment".to_string(), "i-61v2gu".to_string()),
                ("Status".to_string(), "unchanged".to_string()),
                ("Old".to_string(), "531adbc6bb4c".to_string()),
                ("Flagged for review".to_string(), "yes".to_string()),
                ("Refs".to_string(), "a, b".to_string()),
            ]
        );
        assert_eq!(json_fields("[1, 2]"), None);
        let exec = |input: serde_json::Value| command_input_line("ide_exec", Some(&input));
        assert_eq!(
            exec(serde_json::json!({"command": "sh", "args": ["-c", "id; uname -a"]})).as_deref(),
            Some("id; uname -a"),
            "the script, as a terminal shows the line typed"
        );
        assert_eq!(
            exec(serde_json::json!({"command": "/bin/bash", "args": ["-lc", "cargo test | tail"]}))
                .as_deref(),
            Some("cargo test | tail")
        );
        assert_eq!(
            exec(serde_json::json!({"command": "sh", "args": ["-c", "echo $0", "x"]})).as_deref(),
            Some("sh -c 'echo $0' x"),
            "positional parameters change the script's meaning, so the call stays literal"
        );
        assert_eq!(
            exec(serde_json::json!({"command": "sh", "args": ["build.sh"]})).as_deref(),
            Some("sh build.sh")
        );
        assert!(is_command_call(ToolKind::Other, "ide_exec_output"));
        // The adapter's own shell tool is still recognised by kind alone —
        // it carries no name this project defined.
        assert!(is_command_call(ToolKind::Execute, "Bash"));
        // Everything else — including the IDE's other MCP tools — stays on
        // the generic path.
        assert!(!is_command_call(
            ToolKind::Other,
            "mcp__taste-ide__ide_search"
        ));
        assert!(!is_command_call(ToolKind::Read, "Read"));
        // "Is", not "mentions" — the same rule `act_kind` is held to.
        assert!(!is_command_call(
            ToolKind::Other,
            "grep ide_exec crates/taste-mcp"
        ));
    }

    /// `IN` is built from the call's own input, never its result: `ide_exec`
    /// answers with the wrapped `podman exec … sh -c` string, and showing
    /// that in the card's most prominent row would be the opposite of
    /// i-0016, which is about that wrapper not reaching the user at all.
    #[test]
    fn ide_execs_in_line_is_the_call_not_the_wrapper() {
        let input = serde_json::json!({
            "command": "cargo",
            "args": ["test", "-p", "taste-app"],
        });
        assert_eq!(
            command_input_line("ide_exec", Some(&input)),
            Some("cargo test -p taste-app".to_string())
        );
        // No args at all: the program alone, no trailing space.
        let input = serde_json::json!({"command": "cargo"});
        assert_eq!(
            command_input_line("ide_exec", Some(&input)),
            Some("cargo".to_string())
        );
        // An argument with whitespace is quoted, so the line still reads
        // back as the arguments it was — not a longer flat word list.
        let input = serde_json::json!({
            "command": "git",
            "args": ["commit", "-m", "it's done"],
        });
        assert_eq!(
            command_input_line("ide_exec", Some(&input)),
            Some("git commit -m 'it'\\''s done'".to_string())
        );
        // `ide_exec_output` has no command of its own — it collects what an
        // earlier `ide_exec` started — so `IN` names the handle it asked
        // for rather than inventing a command line.
        let input = serde_json::json!({"handle": 3});
        assert_eq!(
            command_input_line("ide_exec_output", Some(&input)),
            Some("handle 3".to_string())
        );
        // Neither tool without its argument: nothing to show, and the
        // caller falls back to the title rather than showing a blank IN.
        assert_eq!(command_input_line("ide_exec", None), None);
        assert_eq!(command_input_line("ide_search", Some(&input)), None);
        // The server's other names for the command show it too.
        assert_eq!(
            command_input_line("ide_exec", Some(&serde_json::json!({"cmd": "make check"}))),
            Some("make check".to_string())
        );
    }

    #[test]
    fn a_prompt_is_clipped_in_its_text_not_by_the_label() {
        let short = "one\ntwo";
        assert_eq!(clip_prompt(short), (short.to_string(), 0));
        // A pasted diff: one paragraph per line, which the label's own line
        // limit never clipped.
        let diff: String = (1..=40).map(|i| format!("+line {i}\n")).collect();
        let (head, hidden) = clip_prompt(&diff);
        assert_eq!(head.lines().count(), PROMPT_CLIP_LINES as usize);
        assert_eq!(hidden, 40 - PROMPT_CLIP_LINES as usize);
        // One enormous paragraph: cut by characters, and it counts as a
        // line not shown.
        let essay = "word ".repeat(400);
        let (head, hidden) = clip_prompt(&essay);
        assert!(head.chars().count() <= PROMPT_CLIP_CHARS + 1);
        assert!(head.ends_with('…'));
        assert_eq!(hidden, 1);
    }

    #[test]
    fn a_prompt_quote_draws_as_a_quote_and_the_rest_as_typed() {
        let block = |depth, text: &str| PromptBlock {
            depth,
            text: text.to_string(),
        };
        // Nothing quoted: the text exactly as typed, one block.
        let plain = "one\n\ntwo\n";
        assert_eq!(prompt_blocks(plain), vec![block(0, plain)]);
        // A quoted line and the question under it, as a reply is written.
        assert_eq!(
            prompt_blocks(
                "> Clear error states: for example\n> it explains.\n\nHow does this work?"
            ),
            vec![
                block(1, "Clear error states: for example\nit explains."),
                block(0, "How does this work?"),
            ]
        );
        // A quote's blank `>` line stays in it; a nested one is deeper.
        assert_eq!(
            prompt_blocks(">a\n>\n>b\n> > c\nd"),
            vec![block(1, "a\n\nb"), block(2, "c"), block(0, "d")]
        );
        // A `>` in a fence, or indented as code, is not a quote.
        let fenced = "```\n> not a quote\n```";
        assert_eq!(prompt_blocks(fenced), vec![block(0, fenced)]);
        let code = "    > code";
        assert_eq!(prompt_blocks(code), vec![block(0, code)]);
    }

    #[test]
    fn send_is_live_only_with_something_to_send() {
        assert!(!send_ready("", 0));
        assert!(!send_ready("   \n\t ", 0));
        assert!(send_ready("hello", 0));
        // An attachment with no prose is still a prompt.
        assert!(send_ready("", 1));
        assert!(send_ready("  ", 2));
    }

    /// The policy line: a container starts because a PERSON asked, never
    /// because the IDE or an agent decided it would be convenient.
    #[test]
    fn nothing_but_a_user_send_starts_a_container() {
        use taste_devcontainer::SupervisorState as S;
        let down = [
            S::Stopped,
            S::NoConfig,
            S::ConfigDetected,
            S::Failed {
                message: "build failed".into(),
            },
        ];
        for state in &down {
            assert!(
                revive_wanted(state, true),
                "a user send starts {state:?}, which has nothing running"
            );
            assert!(
                !revive_wanted(state, false),
                "{state:?} stays stopped when nobody asked — a review state is \
                 never a reason to spend the user's machine"
            );
        }
    }

    /// Already there, or already on the way: starting again would be a
    /// second lifecycle run for one intent.
    #[test]
    fn a_container_that_is_up_or_coming_up_is_not_started_again() {
        use taste_devcontainer::SupervisorState as S;
        for state in [
            S::Running {
                container_id: "abc123".into(),
                change: None,
            },
            S::Building,
            S::Starting,
        ] {
            assert!(!revive_wanted(&state, true), "{state:?}");
            assert!(!revive_wanted(&state, false), "{state:?}");
        }
    }

    /// The header is about the CHAT, not about the process in it. An agent
    /// that came up beside nothing is a working process and a stopped
    /// environment, and "ready" alone reported the first as though it
    /// settled the second — which is what a chat sitting on a
    /// review-stopped environment said while claiming nothing was wrong.
    #[test]
    fn a_stopped_environment_is_what_the_header_says() {
        assert_eq!(
            ready_status("calm-1", EnvReading::Down, false),
            "calm-1 is stopped"
        );
        assert_eq!(
            ready_status("calm-1", EnvReading::Starting, false),
            "calm-1 is starting"
        );
        // Down says nothing about being ready, and the restore note does
        // not soften it: a stopped environment is the news on that line.
        for reading in [EnvReading::Down, EnvReading::Starting] {
            let status = ready_status("calm-1", reading, true);
            assert!(!status.contains("ready"), "{status}");
            assert!(!status.contains("restored"), "{status}");
        }
    }

    /// ...and an environment that is up is not news, so the line is the
    /// agent's own state, restore note and all — and never the agent's
    /// name, which the identity label beside it already says.
    /// The report leads with how it went and quotes the failure the agent
    /// has to read; a clean rebuild says so and no more.
    #[test]
    fn the_rebuild_report_says_how_it_went() {
        let carried = image_refusal_carry("Fix the header's final newline.", false);
        assert!(carried.contains("cannot read images"), "{carried}");
        assert!(
            carried.ends_with("Fix the header's final newline."),
            "{carried}"
        );
        assert!(!carried.contains("left out"), "{carried}");
        let pictured = image_refusal_carry("  ", true);
        assert!(pictured.contains("left out here"), "{pictured}");
        assert!(
            pictured.ends_with("The request was the image alone."),
            "{pictured}"
        );

        let clean = rebuild_report(true, true, "", None);
        assert!(clean.starts_with("REBUILD RESULT"), "{clean}");
        assert!(clean.contains("rebuilt and started"), "{clean}");
        assert!(!clean.contains("fault"), "{clean}");
        // ...and says, in so many words, that the work is there to resume:
        // a restored agent does not know that on its own (David,
        // 2026-09-16: "it has no idea it can pick work back up").
        assert!(clean.contains("still yours to finish"), "{clean}");
        assert!(clean.contains("Pick it back up"), "{clean}");
        let wounded = rebuild_report(true, true, "", Some("a lifecycle command failed: composer"));
        assert!(
            wounded.contains("with a fault: a lifecycle command failed"),
            "{wounded}"
        );
        let failed = rebuild_report(false, true, "manifest unknown", None);
        assert!(
            failed.contains("the rebuild failed: manifest unknown"),
            "{failed}"
        );
        let explained = rebuild_report(
            false,
            true,
            "podman",
            Some("the build failed: no such image"),
        );
        let baseline = rebuild_report(
            true,
            false,
            "",
            Some("the project's devcontainer config was passed over: refused"),
        );
        assert!(
            baseline.contains("the IDE's baseline container, not the project's configuration"),
            "{baseline}"
        );
        assert!(!baseline.contains("is in force"), "{baseline}");
        assert!(
            explained.contains("the rebuild failed: the build failed: no such image"),
            "{explained}"
        );
    }

    #[test]
    fn a_live_environment_leaves_the_header_to_the_agent() {
        assert_eq!(ready_status("calm-1", EnvReading::Up, false), "ready");
        assert_eq!(
            ready_status("calm-1", EnvReading::Up, true),
            "ready · restored"
        );
    }

    /// Streaming must never yank the view off a reader who scrolled up —
    /// and must never stop following one who did not.
    #[test]
    fn tailing_follows_the_bottom_and_announces_otherwise() {
        assert_eq!(tail_action(true, true), TailAction::Repin);
        // Still pinned when the viewport merely resized: re-pinning is
        // right, announcing would be a banner for nothing.
        assert_eq!(tail_action(true, false), TailAction::Repin);
        assert_eq!(tail_action(false, true), TailAction::Announce);
        // Detached, and nothing new arrived: the composer growing a line
        // under the transcript is not "new messages below".
        assert_eq!(tail_action(false, false), TailAction::Nothing);
    }

    /// A progress note is what the header carries once the block is closed,
    /// so the transcript reads without unfolding; a thought that said
    /// nothing gets the duration alone.
    #[test]
    fn a_finished_thought_opens_with_its_first_line() {
        use std::time::Duration;
        assert_eq!(
            thought_header(
                Duration::from_secs(4),
                "\nFound the reset in refresh_status.\nNext: keep_scroll.\n"
            ),
            "Thought for 4s · Found the reset in refresh_status."
        );
        assert_eq!(
            thought_header(Duration::from_secs(4), "  \n"),
            "Thought for 4s"
        );
    }

    /// The `x[1m]` convention is the only thing a value says about its
    /// window before the session reports one.
    /// A compaction's step says what it freed once the adapter reports
    /// it, and why when it was not asked for.
    #[test]
    fn a_compaction_reads_as_what_it_freed() {
        let done = serde_json::json!({
            "trigger": "automatic", "preTokens": 612_400, "postTokens": 108_300,
        });
        assert_eq!(
            compaction_headline("Compact conversation", Some(&done)).as_deref(),
            Some("Auto-compacted · 504k of 612k tokens freed")
        );
        let asked = serde_json::json!({ "trigger": "manual", "preTokens": 1_240_000 });
        assert_eq!(
            compaction_headline("Compact conversation", Some(&asked)).as_deref(),
            Some("Compacted · from 1.2M tokens")
        );
        // Running, and anybody else's step of that shape, keep their title.
        assert_eq!(compaction_headline("Compact conversation", None), None);
        assert_eq!(compaction_headline("Bash", Some(&done)), None);
        // The adapter's own, sent before the prompt cache expired.
        let away = serde_json::json!({
            "trigger": "idle", "preTokens": 612_400, "postTokens": 108_300,
        });
        assert_eq!(
            compaction_headline("Compact conversation", Some(&away)).as_deref(),
            Some("Compacted while away · 504k of 612k tokens freed")
        );
    }

    /// `/model` with a model, or alone, is the command; a word that only
    /// starts the same, or the command quoted inside prose, is not.
    #[test]
    fn a_model_command_is_told_from_prose() {
        assert!(is_model_command("/model claude-mythos-5-2[1m]"));
        assert!(is_model_command("  /model opus"));
        assert!(is_model_command("/model"));
        assert!(!is_model_command("/models"));
        assert!(!is_model_command("/compact"));
        assert!(!is_model_command("switch with /model opus"));
    }

    /// The model a session's options report: its `model` select's value,
    /// and nothing for options without one.
    #[test]
    fn the_running_model_is_read_from_the_options() {
        use agent_client_protocol::v1::schema::{SessionConfigOption, SessionConfigSelectOption};
        let choice =
            |value: &str, name: &str| SessionConfigSelectOption::new(value.to_string(), name);
        let options = vec![
            SessionConfigOption::boolean("fast", "Fast mode", false),
            SessionConfigOption::select(
                "model",
                "Model",
                "claude-mythos-5-2[1m]",
                vec![
                    choice("default", "Default (recommended)"),
                    choice("claude-mythos-5-2[1m]", "claude-mythos-5-2[1m]"),
                ],
            ),
        ];
        assert_eq!(
            reported_model(&options).as_deref(),
            Some("claude-mythos-5-2[1m]")
        );
        assert_eq!(reported_model(&options[..1]), None);
    }

    #[test]
    fn a_model_value_implies_its_context_window() {
        assert_eq!(context_limit_for("claude-fable-5-1[1m]"), 1_000_000);
        assert_eq!(context_limit_for("claude-fable-5-1"), 200_000);
        assert_eq!(context_limit_for("gpt-5.6-terra"), 200_000);
    }

    #[test]
    fn a_listings_shared_path_is_said_once() {
        let ids = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            super::shared_path(&ids(&[
                "accounts/fireworks/models/glm-5p3",
                "accounts/fireworks/models/gpt-oss-20b",
            ])),
            "accounts/fireworks/models/"
        );
        // Only whole path segments: "glm-5p" is not a prefix to strip.
        assert_eq!(super::shared_path(&ids(&["glm-5p2", "glm-5p3"])), "");
        assert_eq!(super::shared_path(&ids(&["a/b/c"])), "");
        assert_eq!(super::shared_path(&[]), "");
    }

    fn custom_fixture(context: Option<u64>) -> taste_acp::authproxy::CustomFacts {
        taste_acp::authproxy::CustomFacts {
            endpoint: "http://tower.lan:9931".into(),
            base_url: "http://tower.lan:9931".into(),
            kind: taste_acp::authproxy::CredentialKind::ApiKey,
            model: Some("gpt-oss-20b".into()),
            label: "gpt-oss-20b".into(),
            context_tokens: context,
        }
    }

    /// A 64k server does not get a gauge measuring it against Anthropic's
    /// 200k, and a file that does not say gets the same assumption every
    /// other value gets.
    #[test]
    fn the_custom_variants_window_is_the_servers_own() {
        assert_eq!(
            custom_context_limit(Some(&custom_fixture(Some(65_536)))),
            65_536
        );
        assert_eq!(custom_context_limit(Some(&custom_fixture(None))), 200_000);
        assert_eq!(custom_context_limit(None), 200_000);
    }

    #[test]
    fn a_finished_thought_reports_how_long_it_took() {
        use std::time::Duration;
        assert_eq!(
            thought_duration(Duration::from_millis(40)),
            "Thought for a moment"
        );
        assert_eq!(thought_duration(Duration::from_secs(12)), "Thought for 12s");
        assert_eq!(
            thought_duration(Duration::from_secs(64)),
            "Thought for 1m 4s"
        );
    }

    #[test]
    fn ansi_colour_is_read_and_the_escapes_never_reach_the_screen() {
        let spans = ansi_spans("\u{1b}[32mok\u{1b}[0m done");
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].text, "ok");
        assert_eq!(spans[0].color, Some(2));
        assert_eq!(spans[1].text, " done");
        assert_eq!(spans[1].color, None);
        // Bright colours map into the top half of the palette.
        assert_eq!(ansi_spans("\u{1b}[91mx")[0].color, Some(9));
        // Bold and dim are attributes, not colours.
        let bold = ansi_spans("\u{1b}[1;32mx");
        assert!(bold[0].bold && bold[0].color == Some(2));
    }

    /// Whatever we cannot interpret must be DROPPED, not printed: rendered
    /// literally, a cargo log shows "[2K[1G" mid-sentence.
    #[test]
    fn unhandled_escapes_are_swallowed_whole() {
        assert_eq!(ansi_spans("a\u{1b}[2K\u{1b}[1Gb")[0].text, "ab");
        assert_eq!(ansi_spans("a\u{1b}]0;title\u{7}b")[0].text, "ab");
        // Plain text with no escapes at all is one span, unchanged.
        let plain = ansi_spans("just text");
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].text, "just text");
        assert!(ansi_spans("").is_empty());
    }

    /// Profiling harness (run on demand):
    /// `cargo test -p taste-app perf_ -- --ignored --nocapture`
    ///
    /// These two run on the STREAMING path — once per tool-call update,
    /// against output that grows for the length of a shell command. The
    /// signature is what decides whether the card rebuilds at all, so it has
    /// to be cheaper than the rebuild it prevents, and it is compared on
    /// every update whether or not anything changed.
    #[test]
    #[ignore]
    fn perf_tool_card_update_path() {
        let line = "\u{1b}[32m   Compiling\u{1b}[0m some-crate v0.1.0 (/workspaces/x)\n";
        for kib in [16, 64, 256] {
            let log = line.repeat(kib * 1024 / line.len());
            let content = [ToolCallContent::Content(
                agent_client_protocol::v1::schema::Content::new(ContentBlock::Text(
                    TextContent::new(log.clone()),
                )),
            )];
            // What a step keeps of its content (`chat/model.rs`), and the
            // comparison a restated snapshot costs: the row is drawn again
            // only when it differs.
            let start = std::time::Instant::now();
            let signature = content.to_vec();
            let signed = start.elapsed();
            let start = std::time::Instant::now();
            assert!(signature == content);
            let compared = start.elapsed();
            let start = std::time::Instant::now();
            let spans = ansi_spans(&log);
            let parsed = start.elapsed();
            println!(
                "tool card: {:>4} KiB → signature {:>8.1?}, restated-compare {:>8.1?}, \
                 {:>6} ansi spans in {:>8.1?}",
                log.len() / 1024,
                signed,
                compared,
                spans.len(),
                parsed
            );
        }
    }
}
