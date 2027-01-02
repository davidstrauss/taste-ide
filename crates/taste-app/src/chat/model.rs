//! **The transcript as data.**
//!
//! A conversation's record (`ChatPane::record`) is turned here into the rows
//! the transcript shows — a message the user sent, an answer, a thought, a
//! step, a background task's report, the plan, a note — as plain data, and
//! nothing here touches a widget. The transcript is a list of these rows
//! (`super::rows`), whose widgets GTK builds when a row comes on screen and
//! drops when it leaves: so the whole of a long conversation can be held,
//! a restored one is turned into rows off the main thread, and nothing has
//! to stand in for rows not yet drawn (David, 2026-10-19: "Is there no
//! higher-level way to have this feed dynamically load and unload
//! elements?").
//!
//! [`Model::apply`] is the one way an update becomes rows, live and
//! restored alike: a conversation lived and the same conversation read back
//! from its record come to the same rows, which is tested rather than
//! hoped. It says what it changed ([`Change`]) for the view to follow, and
//! what the transcript's text mirror should say ([`Model::take_lines`]).
//!
//! The timeline's line is part of a row's data ([`Rail`]): a step's line
//! runs up to the step above it, or the prompt's box, and down to the step
//! below, and a prompt ends it. Decided as rows are added, here, rather
//! than by widgets reaching for their neighbours.

use std::collections::HashMap;
use std::time::Instant;

use agent_client_protocol::v1::schema::{
    ContentBlock, MessageId, Plan, PlanEntryStatus, SessionUpdate, ToolCallContent, ToolCallStatus,
    ToolCallUpdateFields, ToolKind,
};

use super::subagents::{Seen, State, Subagent, Subagents};
use super::{
    act_kind, act_output_json, briefing_notes, call_key, content_text, edit_title, ide_edit_shape,
    is_command_call, is_ide_edit_title, mcp_tool_name, replayed_attachment, single_line,
    step_title, task_notifications, thought_header, without_checkout_cd, ActKind,
    PendingUserMessage, BRIEFING_TAIL, INTERRUPTED_THOUGHT,
};

pub(super) type RowId = u64;

/// A prompt the IDE sent, by the `messageId` its records carry: ids of
/// the IDE's own begin with [`PROMPT_PREFIX`], so an agent's own message
/// ids, on a replay, are never taken for one.
pub(super) type PromptId = String;

pub(super) const PROMPT_PREFIX: &str = "taste-prompt-";

/// Where a prompt the IDE sent has got to: data on its row, which its card
/// is drawn from — the badge, the fast-forward and stop, and the refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Delivery {
    /// In the agent's history, as everything a replay brings back is.
    Delivered,
    /// Gone to the agent, which has not started on it yet.
    Sent,
    /// Waiting behind the turn under way: fast-forward and stop are offered.
    Queued,
    /// Fast-forward clicked (a turn asked for); `told` once the agent has
    /// been told.
    Asking { told: bool },
    /// Held for the agent or its environment to come up: what it is
    /// waiting for, in words.
    Held(String),
    /// Taken after waiting behind a turn: the note it went out after.
    Waited(String),
    /// The agent refused it: what it said.
    Refused(String),
    /// Never sent: what went wrong.
    NotSent(String),
    /// The agent stopped before it took it.
    Lost,
    /// Taken into the turn under way, which the agent answers it within, at
    /// its next step (`_session/steering`), rather than sent after it: one
    /// the agent has, drawn as any prompt it has. Also what an earlier IDE
    /// recorded for a message its Claude Code hook handed the agent.
    WithinTurn,
    /// Read back from the record never taken: the IDE closed first.
    Undelivered,
}

impl Delivery {
    /// Still on its way: neither taken nor given up on.
    pub fn in_flight(&self) -> bool {
        matches!(
            self,
            Delivery::Sent | Delivery::Queued | Delivery::Asking { .. } | Delivery::Held(_)
        )
    }
}

/// A row's piece of the timeline's line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Rail {
    /// The line runs up from this row's dot: to the step above, or across
    /// the gap from the prompt's box.
    pub top: bool,
    /// The line runs down to the next step.
    pub bottom: bool,
    /// The row stands under a prompt, and carries the gap below its box.
    pub after_prompt: bool,
}

/// What a dot on the rail says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Dot {
    /// A step of the answer: neutral.
    Plain,
    /// An aside — a note, a thought, the plan: hollow.
    Note,
    /// A background task's end, coloured by how it ended.
    Tone(&'static str),
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct User {
    pub text: String,
    pub attachments: Vec<(String, ContentBlock)>,
    /// The IDE's id for it, for a prompt it sent and is following.
    pub prompt: Option<PromptId>,
    pub delivery: Delivery,
    /// Sent while a turn was under way, and waiting behind it: the card
    /// stands inside that turn's timeline, the line running past it, since
    /// the turn goes on below it (David, 2026-10-19: "Discontinuity for the
    /// line"). Seated as a prompt once the agent takes it
    /// ([`Model::prompt_taken`]).
    pub within_turn: bool,
    /// The line is drawn past the card: a step of the turn has come below
    /// it. Until one does, the line ends at the dot above, as a turn's last
    /// step's does, rather than hanging below the card over nothing — the
    /// working line under the transcript is not on it (David, 2026-11-06:
    /// "The line cuts out halfway. It should either go the whole way to the
    /// next spinner or end after the previous one").
    pub through: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Answer {
    pub text: String,
    /// The stream has ended: drawn as rendered prose rather than text as it
    /// arrives.
    pub done: bool,
    /// Shown whole rather than clipped: the answer the turn's suggested
    /// replies choose from ([`Model::unclip_turn`]).
    pub whole: bool,
    /// Its start went when the stash was trimmed (`chatarchive::TRIM_MARKER`):
    /// what is here runs on from chunks no longer kept, so it is drawn
    /// saying so, and never as the whole answer (David, 2026-11-06: "You
    /// should mark answers cut that way").
    pub begun_before: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Thought {
    pub text: String,
    /// "Thought for 4s · …" once it is over; "Thinking…" until then.
    pub header: Option<String>,
}

/// One tool call, as the agent has reported it so far.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Step {
    pub call: String,
    /// What the agent called the call, whole.
    pub title: String,
    /// The tool it is, by the programmatic name the agent sent with it, if
    /// it sent one: what [`Step::key`] reads before the title.
    pub name: Option<String>,
    pub status: Option<ToolCallStatus>,
    pub kind: ToolKind,
    /// The call's content, as last reported: a snapshot of the whole.
    pub content: Option<Vec<ToolCallContent>>,
    /// The call's arguments, kept for every call: `ide_exec`'s IN is built
    /// from them.
    pub input: Option<serde_json::Value>,
    pub output: Option<serde_json::Value>,
    /// What the adapter's own shell call printed, when it has said.
    pub terminal: Option<String>,
    /// The act this call is, if it is one, and the answer it got.
    pub act: Option<ActKind>,
    pub act_output: Option<serde_json::Value>,
    /// Still going, from the last status that said.
    pub running: bool,
    /// Its command runs on in the background, and the agent says it can
    /// stop it (`taste_core::agent_host::TERMINAL_CANCEL_META`) until the
    /// command's end: the step offers Stop where the roster has its shell.
    pub stoppable: bool,
    /// The dot's tone: `ok`, `fail`, `live`, or `cut` for a call its turn
    /// ended under without saying how it went.
    pub tone: &'static str,
    /// A rebuild the agent asked for, whose call went with its container:
    /// finished, not failed.
    pub rebuild_took_the_agent: bool,
    /// A permission question about it is open.
    pub waiting: bool,
    /// How its permission was answered: an icon and what it says.
    pub permission: Option<(String, String)>,
    /// The question it put to the user, and what the user chose: drawn
    /// under its title whether or not it is open, so what was offered and
    /// what was picked stay in the log once the card is gone (David,
    /// 2026-11-14: "When I answer a question, the options and my answer
    /// should show in the chat log").
    pub answered: Option<Answered>,
    /// Opened onto its content.
    pub expanded: bool,
    /// The subagent this call launched, as its row says it: a subagent's
    /// own calls are not rows of the transcript, and its launch stands for
    /// them (David, 2026-12-14, of a background subagent's half hour of
    /// steps drawn among his messages: "why are you doing more paxos
    /// nonsense in THIS CHAT RIGHT NOW?").
    pub launch: Option<Launch>,
}

/// A subagent, as its launch's row draws it: what it is, how it stands,
/// how many steps it has taken, and the one it is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Launch {
    pub background: bool,
    pub state: State,
    pub steps: usize,
    /// Its latest step's line, while it runs.
    pub doing: Option<String>,
    /// What it handed back, once it has.
    pub report: Option<String>,
}

impl Launch {
    fn of(agent: &Subagent) -> Launch {
        Launch {
            background: agent.background,
            state: agent.state,
            steps: agent.steps.len(),
            doing: agent
                .doing()
                .filter(|line| !line.trim().is_empty())
                .map(str::to_string),
            report: agent.report.clone(),
        }
    }

    /// Its one dim line: "Background subagent · 37 steps · cargo test",
    /// "Subagent · Finished · 12 steps".
    pub fn caption(&self) -> String {
        let mut parts = vec![if self.background {
            "Background subagent".to_string()
        } else {
            "Subagent".to_string()
        }];
        if self.state != State::Running {
            parts.push(self.state.word().to_string());
        }
        match self.steps {
            0 if self.state == State::Running => parts.push("starting".to_string()),
            // One that ended before a step — a launch refused — says how.
            0 => {}
            1 => parts.push("1 step".to_string()),
            n => parts.push(format!("{n} steps")),
        }
        if let Some(doing) = &self.doing {
            parts.push(super::single_line(doing, 200));
        }
        parts.join(" · ")
    }

    /// Whether `other` differs from this only in its progress — the steps
    /// it has taken and the one it is on — which a drawn row says again in
    /// place rather than being built again.
    pub fn same_but_progress(&self, other: &Launch) -> bool {
        self.background == other.background
            && self.state == other.state
            && self.report == other.report
    }
}

/// A question put to the user — the agent's suggested replies, or a field
/// of its form (AskUserQuestion) — as the log keeps it: what it asked, what
/// it offered, and what was chosen. Its record (`ANSWER_RECORD`) is this,
/// as JSON, so a restore draws what the answer drew.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Asked {
    /// Its short name: AskUserQuestion's header ("Install shape").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// What it asked, when the question's words are not already in the
    /// log above it (the suggested replies' are the agent's answer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    #[serde(default)]
    pub options: Vec<Offered>,
    /// Any number could be chosen: drawn as checkboxes, not radios.
    #[serde(default)]
    pub several: bool,
    /// What the user wrote of their own, instead of an option or besides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<String>,
}

/// One option a question offered, and whether it was chosen.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Offered {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub chosen: bool,
}

/// How a step's questions went: each as answered, or the whole passed on
/// with Skip. A step whose suggested replies a later prompt went past
/// unanswered has them all here with nothing chosen.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Answered {
    #[serde(default)]
    pub questions: Vec<Asked>,
    #[serde(default)]
    pub skipped: bool,
}

/// A request the agent made while no IDE was attached — a permission or
/// questions — that the keeper answered once in the user's absence and
/// kept for them (`taste_serve::queue::Event::Kept`): drawn as a card the
/// user can answer now, which sends a new prompt. Its record
/// ([`KEPT_RECORD`]) is this, as JSON.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct KeptCard {
    /// The queue's number for it, which its answer names.
    #[serde(rename = "tasteKept")]
    pub n: u64,
    /// `permission` or `question`.
    pub request: String,
    /// When it was asked, RFC 3339.
    pub at: String,
    /// What it asked, in the agent's words.
    pub title: String,
    /// What it was answered then: `“Reject”`, `cancel`, `cancelled`.
    pub answer: String,
    /// The request as the agent sent it, to ask the user again.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub asked: serde_json::Value,
    /// How the user answered it since, once they have: a record of its
    /// own ([`KEPT_ANSWER_RECORD`]), never a change to this one.
    #[serde(skip)]
    pub now: Option<String>,
}

impl KeptCard {
    pub fn is_question(&self) -> bool {
        self.request == "question"
    }

    /// What it was answered then, as the card says it.
    pub fn answered_then(&self) -> String {
        match self.answer.as_str() {
            "cancel" | "cancelled" => "cancelled".to_string(),
            answer => format!("answered {answer}"),
        }
    }

    /// The card as the record keeps it.
    pub fn record(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_else(|_| serde_json::json!({}))
    }

    /// What it says, as text: for search, and the transcript's mirror.
    pub fn text(&self) -> String {
        let what = if self.is_question() {
            format!("asked “{}”", self.title)
        } else {
            format!("asked permission for “{}”", self.title)
        };
        let mut text = format!(
            "{what} while no IDE was attached, and was {}",
            self.answered_then()
        );
        if let Some(now) = &self.now {
            text.push_str(&format!("; the user {now} it since"));
        }
        text
    }
}

/// A moment, RFC 3339, in this machine's local time: `14:02`, or with its
/// day when `with_day` (`2026-12-01 14:02`). The text itself when it does
/// not read.
/// What an update says of whether its call's command can be stopped: yes
/// when the agent says it can (`TERMINAL_CANCEL_META`), no once the
/// command has ended (`terminal_exit`), and nothing otherwise.
fn stoppable_from(meta: Option<&serde_json::Map<String, serde_json::Value>>) -> Option<bool> {
    let meta = meta?;
    if meta.contains_key("terminal_exit") {
        Some(false)
    } else if meta.contains_key(taste_core::agent_host::TERMINAL_CANCEL_META) {
        Some(true)
    } else {
        None
    }
}

pub(super) fn local_time(rfc3339: &str, with_day: bool) -> String {
    gtk::glib::DateTime::from_iso8601(rfc3339, None)
        .and_then(|moment| moment.to_local())
        .ok()
        .and_then(|moment| {
            moment
                .format(if with_day { "%Y-%m-%d %H:%M" } else { "%H:%M" })
                .ok()
        })
        .map(|text| text.to_string())
        .unwrap_or_else(|| rfc3339.to_string())
}

/// The note for a stretch no IDE was attached: "The IDE was away
/// 14:02–16:40. 3 turns ran; 2 questions and 1 permission are kept for
/// you." Its day is said when the stretch is not all of today. It says the
/// IDE went away, and never that it was restarting: nobody knows how long
/// it would be gone.
pub(super) fn away_text(
    from: &str,
    until: &str,
    turns: u32,
    questions: u32,
    permissions: u32,
) -> String {
    let today = gtk::glib::DateTime::now_local()
        .ok()
        .and_then(|now| now.format("%Y-%m-%d").ok())
        .map(|day| day.to_string());
    let same_day = local_time(from, true).get(..10) == local_time(until, true).get(..10)
        && local_time(until, true).get(..10) == today.as_deref();
    let span = if same_day {
        format!("{}–{}", local_time(from, false), local_time(until, false))
    } else {
        format!("{} – {}", local_time(from, true), local_time(until, true))
    };
    let plural = |n: u32, one: &str, many: &str| {
        if n == 1 {
            format!("1 {one}")
        } else {
            format!("{n} {many}")
        }
    };
    let ran = match turns {
        0 => "No turns ran".to_string(),
        n => format!("{} ran", plural(n, "turn", "turns")),
    };
    let kept = match (questions, permissions) {
        (0, 0) => None,
        (q, 0) => Some((plural(q, "question", "questions"), q == 1)),
        (0, p) => Some((plural(p, "permission", "permissions"), p == 1)),
        (q, p) => Some((
            format!(
                "{} and {}",
                plural(q, "question", "questions"),
                plural(p, "permission", "permissions")
            ),
            false,
        )),
    };
    match kept {
        None => format!("The IDE was away {span}. {ran}."),
        Some((kept, one)) => format!(
            "The IDE was away {span}. {ran}; {kept} {} kept for you.",
            if one { "is" } else { "are" }
        ),
    }
}

impl Asked {
    /// The suggested replies `replies` as a question, nothing chosen yet.
    pub fn replies(replies: &[taste_core::Reply], several: bool) -> Asked {
        Asked {
            title: None,
            question: None,
            options: replies
                .iter()
                .map(|reply| Offered {
                    label: reply.label.clone(),
                    description: reply.description.clone(),
                    chosen: false,
                })
                .collect(),
            several,
            own: None,
        }
    }
}

impl Answered {
    /// The answer as the record keeps it, for the questions `call` asked
    /// (`ANSWER_RECORD`).
    pub fn record(&self, call: Option<&str>) -> serde_json::Value {
        let mut value = serde_json::to_value(self).unwrap_or_else(|_| serde_json::json!({}));
        value[ANSWER_RECORD] = call.into();
        value
    }

    /// The answer as lines of text — "Install shape: Separate target" —
    /// for search, and the transcript's mirror.
    pub fn text(&self) -> String {
        if self.skipped {
            return "Skipped".to_string();
        }
        self.questions
            .iter()
            .filter_map(|asked| {
                let mut said: Vec<&str> = asked
                    .options
                    .iter()
                    .filter(|option| option.chosen)
                    .map(|option| option.label.as_str())
                    .collect();
                said.extend(asked.own.as_deref());
                if said.is_empty() {
                    return None;
                }
                let said = said.join(", ");
                Some(match &asked.title {
                    Some(title) => format!("{title}: {said}"),
                    None => said,
                })
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Step {
    fn new(call: &str) -> Step {
        Step {
            call: call.to_string(),
            title: String::new(),
            name: None,
            status: None,
            kind: ToolKind::Other,
            content: None,
            input: None,
            output: None,
            terminal: None,
            act: None,
            act_output: None,
            running: false,
            stoppable: false,
            tone: "live",
            rebuild_took_the_agent: false,
            waiting: false,
            permission: None,
            answered: None,
            expanded: false,
            launch: None,
        }
    }

    /// What this call is told apart by (`call_key`).
    pub fn key(&self) -> &str {
        call_key(self.name.as_deref(), &self.title)
    }

    /// Its line, as text: the call worded in English, or the agent's own
    /// title.
    pub fn text(&self) -> String {
        step_title(self.key(), self.input.as_ref(), self.output.as_ref())
            .unwrap_or_else(|| self.title.clone())
    }

    /// What its agent said a command does: Claude Code's Bash takes a
    /// `description` beside the command ("Build the Flatpak"), and the
    /// IDE's `ide_exec` and `task_monitor` one of their own. None for
    /// anything else, or a command given none.
    pub fn description(&self) -> Option<String> {
        if !is_command_call(self.kind, self.key()) {
            return None;
        }
        self.input
            .as_ref()?
            .get("description")?
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(|text| single_line(text, 200))
    }

    /// Its line where a few words must say what it did — a subagent's
    /// step, among hundreds: a command by its description when it was
    /// given one, since `cd <checkout> && …` says the same of every one.
    pub fn gist(&self) -> String {
        if let Some(described) = self.description() {
            return described;
        }
        let text = self.text();
        match is_command_call(self.kind, self.key())
            .then(|| without_checkout_cd(&text))
            .flatten()
        {
            Some(rest) => single_line(rest, 200),
            None => text,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Task {
    pub title: String,
    pub report: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PlanCard {
    pub entries: Vec<(String, PlanEntryStatus)>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Kind {
    User(User),
    Answer(Answer),
    Thought(Thought),
    Step(Box<Step>),
    Task(Task),
    Plan(PlanCard),
    Note(String),
    /// Questions the user answered that belong to no step — a form an MCP
    /// server put up outside any tool call — drawn on the line as a step's
    /// answer is drawn under it.
    Answered(Answered),
    /// A request kept while no IDE was attached, to answer now.
    Kept(KeptCard),
    /// The note for a stretch no IDE was attached ([`away_text`]): a note
    /// that wraps rather than folds, since it is the one that says what
    /// happened meanwhile.
    Away(String),
    /// Where a prompt was typed, which the agent took further down: the
    /// line runs through it when there are steps either side.
    Marker {
        prompt: PromptId,
        through: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Row {
    pub id: RowId,
    pub kind: Kind,
    /// Its piece of the timeline, for a row that stands on it.
    pub rail: Option<Rail>,
    pub dot: Dot,
    /// Its document is the editor's tab in front.
    pub lit: bool,
    /// When it was added, unix seconds: what a search hit says instead of
    /// a row number.
    pub at: u64,
    /// The prompt a note is about — its briefing — which it moves with.
    pub of_prompt: Option<PromptId>,
}

impl Row {
    /// What the row says, as text: for search, and the transcript's mirror.
    pub fn text(&self) -> String {
        match &self.kind {
            Kind::User(user) => user.text.clone(),
            Kind::Answer(answer) => answer.text.clone(),
            Kind::Thought(thought) => thought.text.clone(),
            Kind::Step(step) => step.text(),
            Kind::Task(task) => task.title.clone(),
            Kind::Plan(plan) => plan
                .entries
                .iter()
                .map(|(entry, _)| entry.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            Kind::Note(text) => text.clone(),
            Kind::Answered(answered) => answered.text(),
            Kind::Kept(card) => card.text(),
            Kind::Away(text) => text.clone(),
            Kind::Marker { .. } => String::new(),
        }
    }
}

/// What a change to the model did, for the view to follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    Added(RowId),
    Changed(RowId),
    Removed(RowId),
}

/// The transcript's rows, and the state of the drawing of the turn under
/// way: the answer streaming, the steps that may still be updated, the
/// rail's last dot, the message being assembled.
#[derive(Debug, Default)]
pub(super) struct Model {
    rows: Vec<Row>,
    index: HashMap<RowId, usize>,
    next: RowId,
    changes: Vec<Change>,
    lines: Vec<(&'static str, String)>,
    answer: Option<RowId>,
    thought: Option<(RowId, Option<Instant>)>,
    /// The message each of those is, as the agent names it: a piece of
    /// another one starts a row of its own, since nothing else need come
    /// between two messages (a background task's news starts a second with
    /// no step drawn).
    answer_message: Option<MessageId>,
    thought_message: Option<MessageId>,
    steps: HashMap<String, RowId>,
    ide_edits: HashMap<String, String>,
    terminals: HashMap<String, String>,
    last_step: Option<RowId>,
    after_prompt: bool,
    pending_user: Option<PendingUserMessage>,
    plan: Option<RowId>,
    plan_snapshot: Option<Vec<(String, PlanEntryStatus)>>,
    last_prompt: Option<RowId>,
    /// Permission answers for calls with no row yet.
    marks: HashMap<String, (String, String)>,
    /// Answers to calls' questions, for calls with no row yet.
    answers: HashMap<String, Answered>,
    /// The last `suggest_replies` call: what the suggested replies on the
    /// card answer, and what a prompt that goes past them unanswered
    /// leaves showing what they offered.
    last_offer: Option<String>,
    /// The answers since the turn's last step of work: what its suggested
    /// replies choose between, shown whole when they are offered.
    turn_answers: Vec<RowId>,
    /// The prompts the IDE sent, by id, and the notes each was briefed
    /// with: a prompt's records said twice — once more after a session's
    /// mark — make it once.
    prompts: HashMap<PromptId, RowId>,
    prompt_notes: HashMap<PromptId, Vec<String>>,
    /// What the record's trim cut through, until the next update is read:
    /// an answer's chunk there makes the answer it starts one whose start
    /// went.
    cut_through: Option<String>,
    /// The subagents the conversation's agent started, read from the same
    /// updates (`super::subagents`): the Subagents tab's list.
    subagents: Subagents,
    /// The cards of requests kept while no IDE was attached, by their
    /// queue number.
    kept: HashMap<u64, RowId>,
    /// The subagents' own calls, by id: not rows, since the launch's row
    /// stands for them, but kept whole for the Subagents tab to open.
    children: HashMap<String, Box<Step>>,
}

impl Model {
    /// An empty model whose first row is `first`: ids go on across a
    /// clear, so a key an editor tab holds never names another row.
    pub fn starting_at(first: RowId) -> Model {
        Model {
            next: first,
            ..Model::default()
        }
    }

    /// The id the next row will have.
    pub fn next_id(&self) -> RowId {
        self.next
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn row(&self, id: RowId) -> Option<&Row> {
        self.index.get(&id).map(|at| &self.rows[*at])
    }

    fn row_mut(&mut self, id: RowId) -> Option<&mut Row> {
        let at = *self.index.get(&id)?;
        Some(&mut self.rows[at])
    }

    /// What changed since the last time this was asked.
    pub fn take_changes(&mut self) -> Vec<Change> {
        std::mem::take(&mut self.changes)
    }

    /// The transcript mirror's lines since the last time this was asked:
    /// who, and what, one entry each.
    pub fn take_lines(&mut self) -> Vec<(&'static str, String)> {
        std::mem::take(&mut self.lines)
    }

    /// The row of the newest prompt drawn from the record.
    pub fn last_prompt(&self) -> Option<RowId> {
        self.last_prompt
    }

    /// The conversation's subagents.
    pub fn subagents(&self) -> &Subagents {
        &self.subagents
    }

    /// The subagents that changed since the last time this was asked.
    pub fn take_subagent_changes(&mut self) -> Vec<usize> {
        self.subagents.take_changed()
    }

    /// The row a call's step is, if it has one.
    pub fn step_row(&self, call: &str) -> Option<RowId> {
        self.steps.get(call).copied()
    }

    /// One of a subagent's own calls.
    pub fn child_step(&self, call: &str) -> Option<&Step> {
        self.children.get(call).map(Box::as_ref)
    }

    /// A call, whether a step of the transcript or a subagent's own.
    pub fn any_step(&self, call: &str) -> Option<&Step> {
        match self.step_row(call).and_then(|id| self.row(id)) {
            Some(Row {
                kind: Kind::Step(step),
                ..
            }) => Some(step),
            _ => self.child_step(call),
        }
    }

    /// Whether any step is still running.
    pub fn any_running(&self) -> bool {
        self.steps
            .values()
            .filter_map(|id| self.row(*id))
            .any(|row| matches!(&row.kind, Kind::Step(step) if step.running))
    }

    fn changed(&mut self, id: RowId) {
        if !self.changes.contains(&Change::Changed(id))
            && !self.changes.contains(&Change::Added(id))
        {
            self.changes.push(Change::Changed(id));
        }
    }

    fn push(&mut self, kind: Kind, rail: Option<Rail>, dot: Dot) -> RowId {
        let id = self.next;
        self.next += 1;
        self.index.insert(id, self.rows.len());
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        self.rows.push(Row {
            id,
            kind,
            rail,
            dot,
            lit: false,
            at,
            of_prompt: None,
        });
        self.changes.push(Change::Added(id));
        id
    }

    /// Take row `id` out.
    fn remove(&mut self, id: RowId) {
        let Some(at) = self.index.remove(&id) else {
            return;
        };
        self.rows.remove(at);
        for (index, row) in self.rows.iter().enumerate().skip(at) {
            self.index.insert(row.id, index);
        }
        let unseen = self.changes.contains(&Change::Added(id));
        self.changes
            .retain(|change| !matches!(change, Change::Added(x) | Change::Changed(x) if *x == id));
        if !unseen {
            self.changes.push(Change::Removed(id));
        }
        if self.last_step == Some(id) {
            self.last_step = None;
        }
    }

    /// Answer `id` taken back out when it is the agent's own report of its
    /// request to the API cut off — "API Error: Connection lost
    /// mid-response…" — and what cut it was a rebuild: the environment mid-
    /// rebuild as it arrived, or the step before it the rebuild call, which
    /// is how a restored conversation reads the same moment. The agent's
    /// container went with the rebuild, so its connection did too, and the
    /// IDE's note says that (David, 2026-10-22: "This error shouldn't show
    /// if it's expected from a container rebuild"). The timeline is
    /// rejoined as it was before the answer came.
    fn withdraw_lost_connection(&mut self, id: RowId, in_transition: bool) {
        let Some(&at) = self.index.get(&id) else {
            return;
        };
        let row = &self.rows[at];
        let Kind::Answer(answer) = &row.kind else {
            return;
        };
        let text = answer.text.trim_start();
        if !(text.starts_with("API Error:") && text.to_ascii_lowercase().contains("connection")) {
            return;
        }
        let rail = row.rail.unwrap_or_default();
        let before = self.rows[..at].iter().rev().find(|row| row.rail.is_some());
        let after_rebuild = matches!(
            before.map(|row| &row.kind),
            Some(Kind::Step(step))
                if mcp_tool_name(step.key()).as_deref() == Some("devcontainer_reload")
        );
        if !(in_transition || after_rebuild) {
            return;
        }
        let previous = before
            .map(|row| row.id)
            .filter(|_| rail.top && !rail.after_prompt);
        self.remove(id);
        self.answer = None;
        self.after_prompt = rail.after_prompt;
        if let Some(previous) = previous {
            if let Some(rail) = self.row_mut(previous).and_then(|row| row.rail.as_mut()) {
                rail.bottom = false;
            }
            self.changed(previous);
            self.line_past_waiting(previous, false);
            self.last_step = Some(previous);
        }
    }

    /// A row on the timeline: its line runs up from the step before, or
    /// across the gap from a prompt above, and the step before's runs down
    /// to it.
    fn push_step(&mut self, kind: Kind, dot: Dot) -> RowId {
        let after_prompt = std::mem::take(&mut self.after_prompt);
        let previous = self.last_step;
        let rail = Rail {
            top: previous.is_some() || after_prompt,
            bottom: false,
            after_prompt,
        };
        let id = self.push(kind, Some(rail), dot);
        if let Some(previous) = previous {
            if let Some(row) = self.row_mut(previous) {
                if let Some(rail) = row.rail.as_mut() {
                    rail.bottom = true;
                }
            }
            self.changed(previous);
            self.line_past_waiting(previous, true);
        }
        self.last_step = Some(id);
        id
    }

    /// The cards waiting inside the turn just after step `above`, before
    /// the next step: the line drawn past them, or not (`User::through`).
    fn line_past_waiting(&mut self, above: RowId, through: bool) {
        let Some(&at) = self.index.get(&above) else {
            return;
        };
        let waiting: Vec<RowId> = self.rows[at + 1..]
            .iter()
            .take_while(|row| row.rail.is_none())
            .filter(|row| {
                matches!(
                    &row.kind,
                    Kind::User(user) if user.within_turn && user.through != through
                )
            })
            .map(|row| row.id)
            .collect();
        for id in waiting {
            if let Some(Row {
                kind: Kind::User(user),
                ..
            }) = self.row_mut(id)
            {
                user.through = through;
            }
            self.changed(id);
        }
    }

    /// The turn's timeline ends here: the last step's line stops at its
    /// dot, and what follows starts under a prompt's box.
    pub fn end_steps(&mut self) {
        if let Some(last) = self.last_step.take() {
            if let Some(row) = self.row_mut(last) {
                if let Some(rail) = row.rail.as_mut() {
                    rail.bottom = false;
                }
            }
            self.changed(last);
            // A prompt still waiting inside the turn — refused, lost, never
            // taken — is a card of its own once the turn is over: the line
            // that ran past it ends at the dot above (review, 2026-10-20).
            if let Some(&at) = self.index.get(&last) {
                let waiting: Vec<RowId> = self.rows[at + 1..]
                    .iter()
                    .filter(|row| {
                        matches!(
                            &row.kind,
                            Kind::User(User {
                                within_turn: true,
                                ..
                            })
                        )
                    })
                    .map(|row| row.id)
                    .collect();
                for id in waiting {
                    if let Some(Row {
                        kind: Kind::User(user),
                        ..
                    }) = self.row_mut(id)
                    {
                        user.within_turn = false;
                    }
                    self.changed(id);
                }
            }
        }
        self.after_prompt = true;
    }

    /// The line runs on down from step `id` again: a prompt that ended it
    /// there has moved on, and a step follows.
    pub fn rejoin(&mut self, id: RowId) {
        if let Some(rail) = self.row_mut(id).and_then(|row| row.rail.as_mut()) {
            rail.bottom = true;
        }
        self.changed(id);
    }

    /// The session is over: what it left streaming is closed, what it left
    /// running is settled, and the next session's calls, plan, and marks
    /// start fresh under them.
    pub fn end_session(&mut self) {
        self.finalize();
        self.settle_running();
        self.steps.clear();
        self.ide_edits.clear();
        self.terminals.clear();
        self.marks.clear();
        self.plan = None;
        self.plan_snapshot = None;
    }

    /// The answer being streamed, as far as it has come.
    pub fn writing(&self) -> Option<&str> {
        match &self.row(self.answer?)?.kind {
            Kind::Answer(answer) => Some(&answer.text),
            _ => None,
        }
    }

    /// Whether a piece of `message` begins another than the answer being
    /// streamed, or than the last one there was.
    pub fn begins_another(&self, message: &Option<MessageId>) -> bool {
        another(&self.answer_message, message)
    }

    /// The thought being streamed, as far as it has come.
    pub fn thinking(&self) -> Option<&str> {
        let (id, _) = self.thought?;
        match &self.row(id)?.kind {
            Kind::Thought(thought) => Some(&thought.text),
            _ => None,
        }
    }

    /// One update from the agent, or the user's message as recorded.
    /// `in_transition`: the environment is mid-rebuild, which is how a
    /// rebuild's call coming back failed is read as one that worked.
    pub fn apply(&mut self, update: SessionUpdate, in_transition: bool) {
        // Anything that is not another piece of the user's message ends it.
        if !matches!(update, SessionUpdate::UserMessageChunk(_)) {
            self.flush_user();
        }
        self.subagents.moved_on();
        match update {
            SessionUpdate::UserMessageChunk(chunk) => {
                // A prompt the IDE sent says so in its `messageId`, and a
                // change of id is a new message.
                let prompt = chunk
                    .message_id
                    .as_ref()
                    .map(|id| id.0.to_string())
                    .filter(|id| id.starts_with(PROMPT_PREFIX));
                if prompt.is_some()
                    && self
                        .pending_user
                        .as_ref()
                        .is_some_and(|pending| pending.prompt != prompt)
                {
                    self.flush_user();
                }
                let pending = self
                    .pending_user
                    .get_or_insert_with(PendingUserMessage::default);
                if prompt.is_some() {
                    pending.prompt = prompt;
                }
                match content_text(&chunk.content) {
                    Some(text) if text.trim_end().ends_with(BRIEFING_TAIL) => {
                        pending.briefed.extend(briefing_notes(&text));
                    }
                    Some(text) => {
                        if !pending.text.is_empty() && !pending.text.ends_with('\n') {
                            pending.text.push('\n');
                        }
                        pending.text.push_str(&text);
                    }
                    None => {
                        if let Some(attachment) = replayed_attachment(&chunk.content) {
                            pending.attachments.push(attachment);
                        }
                    }
                }
            }
            SessionUpdate::AgentMessageChunk(chunk) => {
                if let Some(text) = content_text(&chunk.content) {
                    if self.answer.is_some() && another(&self.answer_message, &chunk.message_id) {
                        self.close_stream();
                    }
                    if chunk.message_id.is_some() {
                        self.answer_message = chunk.message_id;
                    }
                    let id = match self.answer {
                        Some(id) => id,
                        None => {
                            let id = self.push_step(
                                Kind::Answer(Answer {
                                    text: String::new(),
                                    done: false,
                                    whole: false,
                                    begun_before: false,
                                }),
                                Dot::Plain,
                            );
                            self.answer = Some(id);
                            id
                        }
                    };
                    if let Some(Row {
                        kind: Kind::Answer(answer),
                        ..
                    }) = self.row_mut(id)
                    {
                        answer.text.push_str(&text);
                    }
                    self.changed(id);
                    self.withdraw_lost_connection(id, in_transition);
                }
            }
            SessionUpdate::AgentThoughtChunk(chunk) => {
                if let Some(text) = content_text(&chunk.content) {
                    if another(&self.thought_message, &chunk.message_id) {
                        self.close_thought();
                    }
                    if chunk.message_id.is_some() {
                        self.thought_message = chunk.message_id;
                    }
                    let id = match self.thought {
                        Some((id, _)) => id,
                        None => {
                            let id = self.push_step(
                                Kind::Thought(Thought {
                                    text: String::new(),
                                    header: None,
                                }),
                                Dot::Note,
                            );
                            self.thought = Some((id, Some(Instant::now())));
                            id
                        }
                    };
                    let mut interrupted = false;
                    if let Some(Row {
                        kind: Kind::Thought(thought),
                        ..
                    }) = self.row_mut(id)
                    {
                        thought.text.push_str(&text);
                        // The API's own stand-in for work a turn ran out of
                        // room to finish: not a thought, a fact about the
                        // turn, and one the reader can act on.
                        let last = thought.text.lines().last().unwrap_or_default().trim();
                        if last == INTERRUPTED_THOUGHT {
                            let keep = thought.text.len()
                                - thought.text.lines().last().map_or(0, str::len);
                            thought.text.truncate(keep);
                            interrupted = true;
                        }
                    }
                    self.changed(id);
                    if interrupted {
                        self.note(
                            "the turn was cut off before it finished — send again to continue",
                        );
                    }
                }
            }
            SessionUpdate::ToolCall(mut call) => {
                let id = call.tool_call_id.to_string();
                let key = call_key(call.name.as_deref(), &call.title).to_string();
                // A subagent's own call is none of the turn's business: no
                // row, no break in the answer, no line in the mirror.
                let steps = &self.steps;
                self.subagents
                    .adopt(call.meta.as_ref(), |call| steps.contains_key(call));
                let child = self.subagents.launch_of(&id, call.meta.as_ref()).is_some();
                // A step of work: what was said before it is not the answer
                // the replies, if any, will be about. Offering them is not
                // work.
                if child {
                    // Neither.
                } else if mcp_tool_name(&key).as_deref() == Some("suggest_replies") {
                    self.last_offer = Some(id.clone());
                } else {
                    self.turn_answers.clear();
                }
                // An edit through the IDE's tools reads as the edit it is.
                if is_ide_edit_title(&key) {
                    self.ide_edits.insert(id.clone(), key.clone());
                    call.kind = ToolKind::Edit;
                    if let Some((content, path)) = ide_edit_shape(&key, call.raw_input.as_ref()) {
                        call.content = content;
                        call.title = edit_title(&key, &path);
                    }
                }
                // Narration after this call starts a new block below it.
                if !child {
                    self.finalize();
                }
                self.note_terminal(&id, call.meta.as_ref());
                let name = call.name.clone();
                let input = call.raw_input.clone();
                let content = call.content.clone();
                self.upsert_step(
                    child,
                    id.clone(),
                    Some(call.title.clone()),
                    call.name,
                    Some(call.status),
                    Some(call.kind),
                    Some(call.content),
                    call.raw_input,
                    call.raw_output,
                    in_transition,
                );
                self.subagent_tool(
                    &id,
                    name.as_deref(),
                    Some(&call.title),
                    Some(call.status),
                    input.as_ref(),
                    Some(&content),
                    call.meta.as_ref(),
                );
            }
            // How a subagent stands, and nothing of the call it came on:
            // that call may be some other task's, or one whose record was
            // trimmed away, and gets no row for it.
            SessionUpdate::ToolCallUpdate(update)
                if update.fields == ToolCallUpdateFields::new()
                    && update.meta.as_ref().is_some_and(|meta| {
                        meta.len() == 1 && meta.contains_key(taste_core::agent_host::SUBAGENT_META)
                    }) =>
            {
                let id = update.tool_call_id.to_string();
                self.subagent_tool(&id, None, None, None, None, None, update.meta.as_ref());
            }
            SessionUpdate::ToolCallUpdate(mut update) => {
                let id = update.tool_call_id.to_string();
                if let Some(key) = update
                    .fields
                    .title
                    .as_deref()
                    .map(|title| call_key(update.fields.name.as_deref(), title))
                    .or(update.fields.name.as_deref())
                    .filter(|key| is_ide_edit_title(key))
                {
                    self.ide_edits.insert(id.clone(), key.to_string());
                }
                if let Some(title) = self.ide_edits.get(&id).cloned() {
                    update.fields.kind = Some(ToolKind::Edit);
                    match ide_edit_shape(&title, update.fields.raw_input.as_ref()) {
                        Some((content, path)) => {
                            update.fields.content = Some(content);
                            update.fields.title = Some(edit_title(&title, &path));
                        }
                        // The tool's own answer is a line of JSON: the diff
                        // it was drawn with stays, unless the edit failed.
                        None if update.fields.status != Some(ToolCallStatus::Failed) => {
                            update.fields.content = None;
                            update.fields.title = None;
                        }
                        None => {}
                    }
                }
                self.note_terminal(&id, update.meta.as_ref());
                let steps = &self.steps;
                self.subagents
                    .adopt(update.meta.as_ref(), |call| steps.contains_key(call));
                let child = self
                    .subagents
                    .launch_of(&id, update.meta.as_ref())
                    .is_some();
                let stoppable = stoppable_from(update.meta.as_ref());
                let title = update.fields.title.clone();
                let name = update.fields.name.clone();
                let input = update.fields.raw_input.clone();
                let content = update.fields.content.clone();
                let status = update.fields.status;
                self.upsert_step(
                    child,
                    id.clone(),
                    update.fields.title,
                    update.fields.name,
                    update.fields.status,
                    update.fields.kind,
                    update.fields.content,
                    update.fields.raw_input,
                    update.fields.raw_output,
                    in_transition,
                );
                if let Some(stoppable) = stoppable {
                    self.set_stoppable(&id, stoppable);
                }
                self.subagent_tool(
                    &id,
                    name.as_deref(),
                    title.as_deref(),
                    status,
                    input.as_ref(),
                    content.as_deref(),
                    update.meta.as_ref(),
                );
            }
            SessionUpdate::Plan(plan) => {
                self.finalize();
                self.plan(&plan);
            }
            _ => {}
        }
    }

    /// A tool call's update, as the subagents read it: a launch, one of a
    /// subagent's own calls, or neither. Read after its step, whose line
    /// and row it carries.
    #[allow(clippy::too_many_arguments)]
    fn subagent_tool(
        &mut self,
        call: &str,
        name: Option<&str>,
        title: Option<&str>,
        status: Option<ToolCallStatus>,
        input: Option<&serde_json::Value>,
        content: Option<&[ToolCallContent]>,
        meta: Option<&serde_json::Map<String, serde_json::Value>>,
    ) {
        let row = self.steps.get(call).copied();
        // The line is a subagent's own step's, and worded only for one.
        let line = self.children.get(call).map(|step| step.gist());
        self.subagents.tool(Seen {
            call,
            name,
            title,
            status,
            input,
            content,
            meta,
            line,
            row,
        });
        self.sync_launches();
    }

    /// The launch rows of the subagents that changed, said again: a step
    /// taken, the one it is on, how it ended.
    fn sync_launches(&mut self) {
        for at in self.subagents.take_touched() {
            let Some(agent) = self.subagents.get(at) else {
                continue;
            };
            let Some(id) = agent.row else {
                continue;
            };
            let launch = Launch::of(agent);
            let moved = match self.row_mut(id) {
                Some(Row {
                    kind: Kind::Step(step),
                    ..
                }) if step.launch.as_ref() != Some(&launch) => {
                    step.launch = Some(launch);
                    true
                }
                _ => false,
            };
            if moved {
                self.changed(id);
            }
        }
    }

    /// Whether step `call`'s command can be stopped, as an update said.
    fn set_stoppable(&mut self, call: &str, stoppable: bool) {
        let Some(id) = self.steps.get(call).copied() else {
            return;
        };
        if let Some(Row {
            kind: Kind::Step(step),
            ..
        }) = self.row_mut(id)
        {
            if step.stoppable != stoppable {
                step.stoppable = stoppable;
                self.changed(id);
            }
        }
    }

    /// Keep what a shell call printed, when the update reports it.
    fn note_terminal(
        &mut self,
        id: &str,
        meta: Option<&serde_json::Map<String, serde_json::Value>>,
    ) {
        let Some(data) = meta
            .and_then(|meta| meta.get("terminal_output"))
            .and_then(|output| output.get("data"))
            .and_then(serde_json::Value::as_str)
        else {
            return;
        };
        self.terminals
            .entry(id.to_string())
            .or_default()
            .push_str(data);
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_step(
        &mut self,
        child: bool,
        call: String,
        title: Option<String>,
        name: Option<String>,
        status: Option<ToolCallStatus>,
        kind: Option<ToolKind>,
        content: Option<Vec<ToolCallContent>>,
        input: Option<serde_json::Value>,
        output: Option<serde_json::Value>,
        in_transition: bool,
    ) {
        let fields = Fields {
            terminal: self.terminals.get(&call).cloned(),
            mark: self.marks.remove(&call),
            answered: self.answers.remove(&call),
            title,
            name,
            status,
            kind,
            content,
            input,
            output,
            in_transition,
        };
        // A subagent's own call: kept, and drawn by its launch's row.
        if child {
            let step = self
                .children
                .entry(call.clone())
                .or_insert_with(|| Box::new(Step::new(&call)));
            fields.fill(step);
            return;
        }
        self.finalize();
        let id = match self.steps.get(&call) {
            Some(id) => *id,
            None => {
                if let Some(title) = &fields.title {
                    let line = step_title(
                        call_key(fields.name.as_deref(), title),
                        fields.input.as_ref(),
                        fields.output.as_ref(),
                    )
                    .unwrap_or_else(|| title.clone());
                    self.lines.push(("tool", line));
                }
                let id = self.push_step(Kind::Step(Box::new(Step::new(&call))), Dot::Plain);
                self.steps.insert(call.clone(), id);
                id
            }
        };
        if let Some(Row {
            kind: Kind::Step(step),
            ..
        }) = self.row_mut(id)
        {
            fields.fill(step);
        }
        self.changed(id);
    }

    /// The agent's plan — when it says something new. A plan update
    /// restates the whole checklist; the same checklist said again earns no
    /// row, and a turn's plan is rewritten in place.
    fn plan(&mut self, plan: &Plan) {
        if plan.entries.is_empty() {
            return;
        }
        let snapshot: Vec<(String, PlanEntryStatus)> = plan
            .entries
            .iter()
            .map(|entry| (entry.content.clone(), entry.status.clone()))
            .collect();
        if self.plan_snapshot.as_ref() == Some(&snapshot) {
            return;
        }
        self.plan_snapshot = Some(snapshot.clone());
        let card = PlanCard { entries: snapshot };
        match self.plan {
            Some(id) => {
                if let Some(row) = self.row_mut(id) {
                    row.kind = Kind::Plan(card);
                }
                self.changed(id);
            }
            None => {
                let id = self.push_step(Kind::Plan(card), Dot::Note);
                self.plan = Some(id);
            }
        }
    }

    /// A note from the IDE between the rows.
    pub fn note(&mut self, text: &str) -> RowId {
        self.finalize();
        self.lines.push(("note", text.to_string()));
        // The IDE's word that the user stopped the turn: what ran in it
        // was stopped with it.
        if text == STOPPED_NOTE {
            self.subagents.stopped();
            self.sync_launches();
        }
        self.push_step(Kind::Note(text.to_string()), Dot::Note)
    }

    /// The note for a stretch no IDE was attached.
    pub fn away(&mut self, text: &str) -> RowId {
        self.finalize();
        self.lines.push(("note", text.to_string()));
        self.push_step(Kind::Away(text.to_string()), Dot::Note)
    }

    /// A request kept while no IDE was attached, as its card: amber while
    /// it waits on the user. Said again for the same number, it is not
    /// drawn again.
    pub fn kept(&mut self, card: KeptCard) -> Option<RowId> {
        if self.kept.contains_key(&card.n) {
            return None;
        }
        self.finalize();
        self.lines.push(("note", card.text()));
        let n = card.n;
        let dot = if card.now.is_some() {
            Dot::Note
        } else {
            Dot::Tone("wait")
        };
        let id = self.push_step(Kind::Kept(card), dot);
        self.kept.insert(n, id);
        Some(id)
    }

    /// The kept request `n` answered now, `how`: its card says so and
    /// waits on nobody.
    pub fn kept_answered(&mut self, n: u64, how: &str) {
        let Some(id) = self.kept.get(&n).copied() else {
            return;
        };
        if let Some(row) = self.row_mut(id) {
            if let Kind::Kept(card) = &mut row.kind {
                card.now = Some(how.to_string());
            }
            row.dot = Dot::Note;
        }
        self.lines
            .push(("note", format!("the user {how} a kept request since")));
        self.changed(id);
    }

    /// The kept request `n`'s card, while it is in the transcript.
    pub fn kept_card(&self, n: u64) -> Option<&KeptCard> {
        match &self.row(*self.kept.get(&n)?)?.kind {
            Kind::Kept(card) => Some(card),
            _ => None,
        }
    }

    /// A note about prompt `prompt` — what it was briefed with — which goes
    /// where it goes. Said again for the same prompt, it is not drawn
    /// again.
    pub fn prompt_note(&mut self, prompt: &str, text: &str) -> Option<RowId> {
        let said = self.prompt_notes.entry(prompt.to_string()).or_default();
        if said.iter().any(|note| note == text) {
            return None;
        }
        said.push(text.to_string());
        let id = self.note(text);
        if let Some(row) = self.row_mut(id) {
            row.of_prompt = Some(prompt.to_string());
        }
        Some(id)
    }

    /// A prompt the IDE is sending, as its card, from the moment it is
    /// sent: it ends the turn before it, as any prompt does.
    pub fn prompt_sent(
        &mut self,
        prompt: &str,
        text: String,
        attachments: Vec<(String, ContentBlock)>,
        delivery: Delivery,
    ) -> RowId {
        if let Some(id) = self.prompts.get(prompt) {
            return *id;
        }
        self.close_stream();
        self.user_row(text, attachments, Some(prompt.to_string()), delivery)
    }

    /// The row prompt `prompt` is.
    pub fn prompt_row(&self, prompt: &str) -> Option<RowId> {
        self.prompts.get(prompt).copied()
    }

    /// The prompt row `id` is about: a prompt's own card, or its marker.
    pub fn prompt_of(&self, id: RowId) -> Option<&str> {
        match &self.row(id)?.kind {
            Kind::User(user) => user.prompt.as_deref(),
            Kind::Marker { prompt, .. } => Some(prompt),
            _ => None,
        }
    }

    /// Where prompt `prompt` has got to.
    pub fn delivery(&self, prompt: &str) -> Option<&Delivery> {
        match &self.row(*self.prompts.get(prompt)?)?.kind {
            Kind::User(user) => Some(&user.delivery),
            _ => None,
        }
    }

    /// The prompts still on their way.
    pub fn in_flight(&self) -> Vec<PromptId> {
        self.prompts
            .iter()
            .filter(|(prompt, _)| self.delivery(prompt).is_some_and(Delivery::in_flight))
            .map(|(prompt, _)| prompt.clone())
            .collect()
    }

    /// Prompt `prompt` has got to `delivery`.
    pub fn set_delivery(&mut self, prompt: &str, delivery: Delivery) {
        let Some(id) = self.prompts.get(prompt).copied() else {
            return;
        };
        if let Some(Row {
            kind: Kind::User(user),
            ..
        }) = self.row_mut(id)
        {
            if user.delivery == delivery {
                return;
            }
            user.delivery = delivery;
        }
        self.changed(id);
    }

    /// A prompt that waited inside a turn, taken with nothing of that turn
    /// drawn after it: it is a prompt where it stands. The turn's line ends
    /// at the dot above it, and the next step's runs up from its box.
    fn seat_in_place(&mut self, id: RowId, at: usize) {
        let within = matches!(
            self.row(id).map(|row| &row.kind),
            Some(Kind::User(User {
                within_turn: true,
                ..
            }))
        );
        if !within {
            return;
        }
        if let Some(Row {
            kind: Kind::User(user),
            ..
        }) = self.row_mut(id)
        {
            user.within_turn = false;
        }
        self.changed(id);
        let above = self.rows[..at]
            .iter()
            .rev()
            .find(|row| row.rail.is_some())
            .map(|row| row.id);
        if let Some(above) = above {
            if let Some(rail) = self.row_mut(above).and_then(|row| row.rail.as_mut()) {
                rail.bottom = false;
            }
            self.changed(above);
            if self.last_step == Some(above) {
                self.last_step = None;
                self.after_prompt = true;
            }
        }
        // The rows after it — its notes — are under a prompt now: they run
        // up from its box, across a prompt's gap.
        let first_after = self
            .index
            .get(&id)
            .and_then(|&at| self.rows[at + 1..].iter().find(|row| row.rail.is_some()))
            .map(|row| row.id);
        if let Some(first) = first_after {
            if let Some(rail) = self.row_mut(first).and_then(|row| row.rail.as_mut()) {
                rail.top = true;
                rail.after_prompt = true;
            }
            self.changed(first);
        }
        self.plan = None;
        self.turn_answers.clear();
    }

    /// The agent has taken prompt `prompt` — after waiting behind a turn,
    /// with the note it went out after. Where anything has been drawn since
    /// it was typed, it moves to the end, where the conversation took it,
    /// with its notes, and a marker stays where it was typed: a whole turn
    /// between a prompt and its answer read as the prompt coming before
    /// answers it never saw.
    pub fn prompt_taken(&mut self, prompt: &str, waited: Option<String>) {
        let Some(old) = self.prompts.get(prompt).copied() else {
            return;
        };
        self.set_delivery(
            prompt,
            match waited {
                Some(note) => Delivery::Waited(note),
                None => Delivery::Delivered,
            },
        );
        let Some(at) = self.index.get(&old).copied() else {
            return;
        };
        let ours = |row: &Row| row.of_prompt.as_deref() == Some(prompt);
        if self.rows[at + 1..].iter().all(ours) {
            self.seat_in_place(old, at);
            return;
        }
        self.finalize();
        let notes: Vec<(RowId, String)> = self.rows[at + 1..]
            .iter()
            .filter(|row| ours(row))
            .filter_map(|row| match &row.kind {
                Kind::Note(text) => Some((row.id, text.clone())),
                _ => None,
            })
            .collect();
        // The line runs on through the marker between two steps (David,
        // 2026-10-05: "This shouldn't break the line between the bullets
        // on the left").
        let above = at
            .checked_sub(1)
            .and_then(|before| self.rows.get(before))
            .filter(|row| row.rail.is_some())
            .map(|row| row.id);
        let below = self.rows[at + 1..]
            .iter()
            .find(|row| !ours(row))
            .is_some_and(|row| row.rail.is_some());
        let through = above.is_some() && below;
        let Some(Kind::User(mut user)) = self.row(old).map(|row| row.kind.clone()) else {
            return;
        };
        user.within_turn = false;
        if let Some(row) = self.row_mut(old) {
            row.kind = Kind::Marker {
                prompt: prompt.to_string(),
                through,
            };
        }
        self.changed(old);
        for (id, _) in &notes {
            self.remove(*id);
        }
        if let Some(above) = above.filter(|_| through) {
            self.rejoin(above);
        }
        // Seated again as a prompt is: the timeline above ends at its last
        // dot, and the next step's line runs up from the box.
        self.plan = None;
        self.turn_answers.clear();
        self.end_steps();
        let id = self.push(Kind::User(user), None, Dot::Plain);
        self.prompts.insert(prompt.to_string(), id);
        self.last_prompt = Some(id);
        for (_, text) in notes {
            let id = self.push_step(Kind::Note(text), Dot::Note);
            if let Some(row) = self.row_mut(id) {
                row.of_prompt = Some(prompt.to_string());
            }
        }
    }

    /// Take prompt `prompt` out, with its notes and its marker: withdrawn
    /// before it went, it is no part of the conversation.
    pub fn remove_prompt(&mut self, prompt: &str) {
        let ids: Vec<RowId> = self
            .rows
            .iter()
            .filter(|row| {
                row.of_prompt.as_deref() == Some(prompt) || self.prompt_of(row.id) == Some(prompt)
            })
            .map(|row| row.id)
            .collect();
        // The step the prompt stood under, which may have run its line down
        // to it — a prompt waiting inside a turn — or to its notes.
        let above = ids
            .iter()
            .filter_map(|id| self.index.get(id).copied())
            .min()
            .and_then(|at| self.rows[..at].iter().rev().find(|row| row.rail.is_some()))
            .map(|row| row.id);
        let had_last = self.last_step.is_some();
        for id in ids {
            self.remove(id);
        }
        self.prompts.remove(prompt);
        if self.last_prompt.is_some_and(|id| self.row(id).is_none()) {
            self.last_prompt = None;
        }
        // Mended where it went: the step above runs on only to a row that
        // runs up to it, and the turn's next step joins it when the
        // prompt's notes were the last of it (review, 2026-10-20).
        if let Some(above) = above {
            let Some(&at) = self.index.get(&above) else {
                return;
            };
            let runs_on = self.rows.get(at + 1).is_some_and(|row| {
                row.rail.is_some_and(|rail| rail.top && !rail.after_prompt)
                    || matches!(
                        &row.kind,
                        Kind::User(User {
                            within_turn: true,
                            through: true,
                            ..
                        })
                    )
            });
            if !runs_on {
                if let Some(rail) = self.row_mut(above).and_then(|row| row.rail.as_mut()) {
                    rail.bottom = false;
                }
                self.changed(above);
            }
            if had_last && self.last_step.is_none() && at + 1 == self.rows.len() {
                self.last_step = Some(above);
            }
        }
    }

    /// One of the IDE's records of where a prompt got to, read back.
    fn delivery_record(&mut self, prompt: &str, state: &str, detail: Option<String>) {
        match state {
            "taken" => self.prompt_taken(prompt, detail),
            "refused" => self.set_delivery(prompt, Delivery::Refused(detail.unwrap_or_default())),
            "notSent" => self.set_delivery(prompt, Delivery::NotSent(detail.unwrap_or_default())),
            "lost" => self.set_delivery(prompt, Delivery::Lost),
            "withinTurn" => self.set_delivery(prompt, Delivery::WithinTurn),
            "withdrawn" => self.remove_prompt(prompt),
            _ => {}
        }
    }

    /// Rewrite a note in place.
    pub fn rewrite_note(&mut self, id: RowId, text: &str) {
        if let Some(row) = self.row_mut(id) {
            if let Kind::Note(note) = &mut row.kind {
                *note = text.to_string();
            }
        }
        self.changed(id);
    }

    /// Close what is streaming, and first, draw a user message still being
    /// assembled, so it lands above what follows it.
    pub fn finalize(&mut self) {
        self.flush_user();
        self.close_stream();
    }

    fn flush_user(&mut self) {
        let Some(mut pending) = self.pending_user.take() else {
            return;
        };
        let briefed = std::mem::take(&mut pending.briefed);
        let prompt = pending.prompt.clone();
        self.user_message(pending);
        for note in briefed {
            match &prompt {
                Some(prompt) => {
                    self.prompt_note(prompt, &note);
                }
                None => {
                    self.note(&note);
                }
            }
        }
    }

    fn user_message(&mut self, pending: PendingUserMessage) {
        if pending.text.trim().is_empty() && pending.attachments.is_empty() {
            return;
        }
        // A prompt the IDE sent, as it recorded it: once, whatever said it
        // again, and on its way until a record says where it got to.
        if let Some(prompt) = pending.prompt {
            self.prompt_sent(
                &prompt,
                pending.text.trim_end().to_string(),
                pending.attachments,
                Delivery::Sent,
            );
            return;
        }
        // The agent's block, if one is open, belongs above this message.
        self.close_stream();
        let mut text = pending.text.trim_end().to_string();
        // A background task's report, delivered as a user message, is a
        // step of the agent's work, and drawn as one.
        if let Some((notes, rest)) = task_notifications(&text) {
            for note in &notes {
                self.subagents.notified(
                    note.tool_use_id.as_deref(),
                    note.status.as_deref(),
                    note.report.as_deref(),
                );
                self.sync_launches();
                self.lines.push(("note", note.title()));
                let dot = note.tone().map_or(Dot::Plain, Dot::Tone);
                self.push_step(
                    Kind::Task(Task {
                        title: note.title(),
                        report: note.report.clone(),
                    }),
                    dot,
                );
            }
            if rest.is_empty() && pending.attachments.is_empty() {
                return;
            }
            text = rest;
        }
        // A message that waited behind a turn went out after a note saying
        // so: drawn as the card's badge. Several that went out together
        // come back as the cards they were, the attachments on the last.
        if let Some(parts) = taste_core::queued::split_all(&text) {
            let last = parts.len().saturating_sub(1);
            for (index, (note, rest)) in parts.into_iter().enumerate() {
                let attachments = if index == last {
                    pending.attachments.clone()
                } else {
                    Vec::new()
                };
                self.user_row(rest, attachments, None, Delivery::Waited(note));
            }
            return;
        }
        self.user_row(text, pending.attachments, None, Delivery::Delivered);
    }

    fn user_row(
        &mut self,
        text: String,
        attachments: Vec<(String, ContentBlock)>,
        prompt: Option<PromptId>,
        delivery: Delivery,
    ) -> RowId {
        // A prompt starts a turn: the turn owns its plan and its answer, and
        // the timeline above ends at its last dot. One sent while a turn is
        // under way starts nothing yet: it waits inside that turn, which
        // goes on below it, so the line runs on past it.
        let within_turn = matches!(delivery, Delivery::Queued | Delivery::Asking { .. })
            && self.last_step.is_some();
        // The step above runs its line down past the card only once the
        // turn's next step is drawn below it (`push_step`, `User::through`).
        if !within_turn {
            self.plan = None;
            self.turn_answers.clear();
            self.end_steps();
        }
        self.pass_offer();
        self.lines.push(("you", text.clone()));
        let id = self.push(
            Kind::User(User {
                text,
                attachments,
                prompt: prompt.clone(),
                delivery,
                within_turn,
                through: false,
            }),
            None,
            Dot::Plain,
        );
        if let Some(prompt) = prompt {
            self.prompts.insert(prompt, id);
        }
        self.last_prompt = Some(id);
        id
    }

    fn close_stream(&mut self) {
        if let Some(id) = self.answer.take() {
            let mut text = None;
            if let Some(Row {
                kind: Kind::Answer(answer),
                ..
            }) = self.row_mut(id)
            {
                answer.done = true;
                text = Some(answer.text.clone());
            }
            if let Some(text) = text {
                self.lines.push(("agent", text));
            }
            self.turn_answers.push(id);
            self.changed(id);
        }
        self.close_thought();
    }

    fn close_thought(&mut self) {
        if let Some((id, since)) = self.thought.take() {
            if let Some(Row {
                kind: Kind::Thought(thought),
                ..
            }) = self.row_mut(id)
            {
                let elapsed = since.map(|since| since.elapsed()).unwrap_or_default();
                thought.header = Some(thought_header(elapsed, &thought.text));
            }
            self.changed(id);
        }
    }

    /// Every step still marked running is settled: its turn, its session,
    /// or the history it came from is over, and the agent never said.
    pub fn settle_running(&mut self) {
        self.subagents.settle();
        self.sync_launches();
        for step in self.children.values_mut() {
            if step.running {
                step.running = false;
                step.tone = "cut";
            }
        }
        let ids: Vec<RowId> = self.steps.values().copied().collect();
        for id in ids {
            let settled = match self.row_mut(id) {
                Some(Row {
                    kind: Kind::Step(step),
                    ..
                }) if step.running => {
                    step.running = false;
                    step.tone = "cut";
                    true
                }
                _ => false,
            };
            if settled {
                self.changed(id);
            }
        }
    }

    /// A permission question about `call` opened or closed.
    pub fn mark_waiting(&mut self, call: &str, waiting: bool) {
        let Some(id) = self.steps.get(call).copied() else {
            return;
        };
        if let Some(Row {
            kind: Kind::Step(step),
            ..
        }) = self.row_mut(id)
        {
            step.waiting = waiting;
        }
        self.changed(id);
    }

    /// How `call`'s permission was answered — kept until its row exists.
    pub fn mark_permission(&mut self, call: &str, icon: &str, tooltip: &str) {
        let mark = (icon.to_string(), tooltip.to_string());
        let Some(id) = self.steps.get(call).copied() else {
            self.marks.insert(call.to_string(), mark);
            return;
        };
        if let Some(Row {
            kind: Kind::Step(step),
            ..
        }) = self.row_mut(id)
        {
            step.permission = Some(mark);
        }
        self.changed(id);
    }

    /// The `suggest_replies` call the suggested replies came from, if the
    /// conversation has made one.
    pub fn last_offer(&self) -> Option<&str> {
        self.last_offer.as_deref()
    }

    /// How the questions `call` asked were answered — or, with no call,
    /// questions that belong to no step, drawn on the line as their own row.
    /// Kept until the call's row exists, since the answer can be given
    /// before the update that creates it.
    pub fn answer(&mut self, call: Option<&str>, answered: Answered) {
        let Some(call) = call else {
            self.finalize();
            self.lines.push(("note", answered.text()));
            self.push_step(Kind::Answered(answered), Dot::Note);
            return;
        };
        let Some(id) = self.steps.get(call).copied() else {
            self.answers.insert(call.to_string(), answered);
            return;
        };
        if let Some(Row {
            kind: Kind::Step(step),
            ..
        }) = self.row_mut(id)
        {
            step.answered = Some(answered);
        }
        self.changed(id);
    }

    /// A prompt went out past the last suggested replies without
    /// answering them — typed into Dispatch, or a new turn begun: the step
    /// shows what they offered, nothing chosen, so the log still says what
    /// was on the table. Replies the IDE's server refused offered nothing.
    fn pass_offer(&mut self) {
        let Some(id) = self
            .last_offer
            .as_ref()
            .and_then(|call| self.steps.get(call))
            .copied()
        else {
            return;
        };
        let Some(Row {
            kind: Kind::Step(step),
            ..
        }) = self.row_mut(id)
        else {
            return;
        };
        if step.answered.is_some() || step.status == Some(ToolCallStatus::Failed) {
            return;
        }
        let Some(input) = step.input.as_ref() else {
            return;
        };
        let offered = taste_core::Reply::offered(input);
        if offered.is_empty() {
            return;
        }
        let several = input["several"].as_bool() == Some(true);
        step.answered = Some(Answered {
            questions: vec![Asked::replies(&offered, several)],
            skipped: false,
        });
        self.changed(id);
    }

    /// The turn's answers shown whole: its suggested replies are offered.
    pub fn unclip_turn(&mut self) {
        for id in std::mem::take(&mut self.turn_answers) {
            if let Some(Row {
                kind: Kind::Answer(answer),
                ..
            }) = self.row_mut(id)
            {
                answer.whole = true;
            }
            self.changed(id);
        }
    }

    /// A step opened or closed onto its content.
    pub fn set_expanded(&mut self, id: RowId, open: bool) {
        if let Some(Row {
            kind: Kind::Step(step),
            ..
        }) = self.row_mut(id)
        {
            if step.expanded == open {
                return;
            }
            step.expanded = open;
        }
        self.changed(id);
    }

    /// Open or close one of a subagent's own steps onto its content.
    pub fn set_child_expanded(&mut self, call: &str, open: bool) {
        match self.children.get_mut(call) {
            Some(step) if step.expanded != open => step.expanded = open,
            _ => return,
        }
        self.subagents.child_moved(call);
    }

    /// The launch row of the subagent whose own step `call` is.
    pub fn launch_row_of(&self, call: &str) -> Option<RowId> {
        self.subagents.launch_row_of(call)
    }

    /// The row whose document is the editor's tab in front, and no other.
    pub fn light(&mut self, id: Option<RowId>) {
        let was: Vec<RowId> = self
            .rows
            .iter()
            .filter(|row| row.lit && Some(row.id) != id)
            .map(|row| row.id)
            .collect();
        for previous in was {
            if let Some(row) = self.row_mut(previous) {
                row.lit = false;
            }
            self.changed(previous);
        }
        if let Some(id) = id {
            if let Some(row) = self.row_mut(id) {
                if row.lit {
                    return;
                }
                row.lit = true;
            }
            self.changed(id);
        }
    }

    /// One entry of the record, read.
    pub fn read(&mut self, record: Record) {
        match record {
            Record::Update(update) => {
                let cut = self.cut_through.take();
                let runs_on = cut.as_deref() == Some(ANSWER_CHUNK)
                    && matches!(*update, SessionUpdate::AgentMessageChunk(_));
                self.apply(*update, false);
                if runs_on {
                    if let Some(id) = self.answer {
                        if let Some(Row {
                            kind: Kind::Answer(answer),
                            ..
                        }) = self.row_mut(id)
                        {
                            answer.begun_before = true;
                        }
                        self.changed(id);
                    }
                }
            }
            Record::Trimmed { through } => self.cut_through = through,
            Record::Note { text, prompt } => match prompt {
                Some(prompt) => {
                    self.prompt_note(&prompt, &text);
                }
                None => {
                    self.note(&text);
                }
            },
            Record::Delivery {
                prompt,
                state,
                detail,
            } => {
                self.finalize();
                self.delivery_record(&prompt, &state, detail);
            }
            Record::Answer { call, answered } => self.answer(call.as_deref(), answered),
            Record::Kept(card) => {
                self.kept(card);
            }
            Record::KeptAnswer { n, how } => self.kept_answered(n, &how),
            Record::Away {
                from,
                until,
                turns,
                questions,
                permissions,
            } => {
                self.away(&away_text(&from, &until, turns, questions, permissions));
            }
        }
    }

    /// The model of `updates`, read as a record is read back, its first
    /// row `first`: what a restore draws, built off the main thread. Its
    /// mirror lines are left to take; its changes are not, since every row
    /// is new.
    pub fn of_record(first: RowId, updates: Vec<Record>) -> Model {
        let mut model = Model::starting_at(first);
        for record in updates {
            model.read(record);
        }
        model.finalize();
        model.settle_running();
        model.changes.clear();
        model.subagents.forget_changes();
        model
    }
}

/// What one update of a call says of it, to fill its step with.
struct Fields {
    title: Option<String>,
    name: Option<String>,
    status: Option<ToolCallStatus>,
    kind: Option<ToolKind>,
    content: Option<Vec<ToolCallContent>>,
    input: Option<serde_json::Value>,
    output: Option<serde_json::Value>,
    terminal: Option<String>,
    mark: Option<(String, String)>,
    answered: Option<Answered>,
    in_transition: bool,
}

impl Fields {
    fn fill(self, step: &mut Step) {
        let Fields {
            title,
            name,
            status,
            kind,
            content,
            input,
            output,
            terminal,
            mark,
            answered,
            in_transition,
        } = self;

        if name.is_some() {
            step.name = name;
        }
        if let Some(title) = title {
            step.title = title;
        }
        if step.act.is_none() {
            step.act = act_kind(step.key());
        }
        if let Some(kind) = kind {
            step.kind = kind;
        }
        if let Some(input) = input {
            step.input = Some(input);
        }
        if let Some(output) = output {
            if step.act.is_some() {
                if let Some(parsed) = act_output_json(&output) {
                    step.act_output = Some(parsed);
                }
            }
            step.output = Some(output);
        }
        if let Some(content) = content {
            // An MCP result reaches the card as content text before —
            // or instead of — a raw output; an act reads its answer
            // from there too.
            if step.act.is_some() && step.act_output.is_none() {
                step.act_output = content.iter().find_map(|item| match item {
                    ToolCallContent::Content(block) => content_text(&block.content)
                        .and_then(|text| act_output_json(&serde_json::Value::String(text))),
                    _ => None,
                });
            }
            step.content = Some(content);
        }
        if terminal.is_some() {
            step.terminal = terminal;
        }
        if let Some(status) = status {
            step.running = matches!(status, ToolCallStatus::Pending | ToolCallStatus::InProgress);
            step.status = Some(status);
            // A rebuild the agent asked for stops the container the
            // agent lives in, and its call goes with it: "Connection
            // closed" is that rebuild under way, not a failure of it.
            step.rebuild_took_the_agent = status == ToolCallStatus::Failed
                && mcp_tool_name(step.key()).as_deref() == Some("devcontainer_reload")
                && (in_transition
                    || step.output.as_ref().is_some_and(|out| {
                        out.to_string()
                            .to_ascii_lowercase()
                            .contains("connection closed")
                    }));
            step.tone = match status {
                ToolCallStatus::Completed => "ok",
                ToolCallStatus::Failed if step.rebuild_took_the_agent => "ok",
                ToolCallStatus::Failed => "fail",
                _ => "live",
            };
        }
        if let Some(mark) = mark {
            step.permission = Some(mark);
        }
        if answered.is_some() {
            step.answered = answered;
        }
    }
}

/// One entry of a conversation's record, parsed.
#[derive(Debug, Clone)]
pub(super) enum Record {
    Update(Box<SessionUpdate>),
    /// The IDE's note, and the prompt it is about, if it is a briefing's.
    Note {
        text: String,
        prompt: Option<PromptId>,
    },
    /// Where a prompt the IDE sent got to: `taken` (with the note it went
    /// out after, if it waited), `refused` or `notSent` (with why),
    /// `lost`, or `withdrawn`.
    Delivery {
        prompt: PromptId,
        state: String,
        detail: Option<String>,
    },
    /// How the user answered the questions a call put to them — its
    /// suggested replies, or its form — or, with no call, a form that
    /// belongs to no step.
    Answer {
        call: Option<String>,
        answered: Answered,
    },
    /// Where the stash was trimmed, and the kind of the last update that
    /// went (`chatarchive::TRIM_MARKER`).
    Trimmed {
        through: Option<String>,
    },
    /// A request kept while no IDE was attached ([`KEPT_RECORD`]).
    Kept(KeptCard),
    /// How a kept request was answered since ([`KEPT_ANSWER_RECORD`]).
    KeptAnswer {
        n: u64,
        how: String,
    },
    /// A stretch no IDE was attached ([`AWAY_RECORD`]).
    Away {
        from: String,
        until: String,
        turns: u32,
        questions: u32,
        permissions: u32,
    },
}

/// An answer's chunk, by its `sessionUpdate`: what a trim that cut
/// through one names.
const ANSWER_CHUNK: &str = "agent_message_chunk";

/// The IDE's note that the user stopped a turn (`StopReason::Cancelled`):
/// what it says, and what the subagents read it by.
pub(super) const STOPPED_NOTE: &str = "stopped";

/// The key a record of a prompt's delivery is kept under, its id the value.
pub(super) const DELIVERY_RECORD: &str = "tasteDelivery";
/// The key the prompt a note is about is kept under, beside the note.
pub(super) const NOTE_PROMPT: &str = "tastePrompt";
/// The key a record of an answer to a call's questions is kept under, the
/// call's id the value (`null` for questions of no call), beside the
/// [`Answered`] it was: `{"tasteAnswer": "toolu_01…", "questions": [{
/// "title": "Install shape", "options": [{"label": "Separate target",
/// "chosen": true}, …], "several": false, "own": "…"}], "skipped": false}`.
pub(super) const ANSWER_RECORD: &str = "tasteAnswer";
/// The key a request kept while no IDE was attached is recorded under, its
/// queue number the value, beside the rest of its [`KeptCard`]:
/// `{"tasteKept": 7, "request": "permission", "at": "2026-12-02T14:05:09Z",
/// "title": "rm -rf build", "answer": "“Reject”", "asked": {…}}`.
pub(super) const KEPT_RECORD: &str = "tasteKept";
/// The key how a kept request was answered since is recorded under, its
/// number the value: `{"tasteKeptAnswer": 7, "how": "allowed"}`. A record
/// of its own, beside the card's, which is never rewritten.
pub(super) const KEPT_ANSWER_RECORD: &str = "tasteKeptAnswer";
/// The key a stretch no IDE was attached is recorded under, when it began
/// the value: `{"tasteAway": "2026-12-02T14:02:00Z", "until": "…",
/// "turns": 3, "questions": 2, "permissions": 1}`.
pub(super) const AWAY_RECORD: &str = "tasteAway";

impl Record {
    pub fn update(update: SessionUpdate) -> Record {
        Record::Update(Box::new(update))
    }

    #[cfg(test)]
    pub fn note(text: &str) -> Record {
        Record::Note {
            text: text.to_string(),
            prompt: None,
        }
    }

    /// A record's JSON as an entry: an update, the IDE's note, where a
    /// prompt got to, how a question was answered, or `None` for what draws nothing (a session's marker)
    /// or does not parse.
    pub fn parse(value: serde_json::Value, note_key: &str) -> Option<Record> {
        let text = |key: &str| {
            value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        if let Some(note) = text(note_key) {
            return Some(Record::Note {
                text: note,
                prompt: text(NOTE_PROMPT),
            });
        }
        if let Some(through) = value.get(taste_core::chatarchive::TRIM_MARKER) {
            return Some(Record::Trimmed {
                through: through.as_str().map(str::to_string),
            });
        }
        if let Some(call) = value.get(ANSWER_RECORD) {
            let call = call.as_str().map(str::to_string);
            return serde_json::from_value::<Answered>(value)
                .ok()
                .map(|answered| Record::Answer { call, answered });
        }
        if value.get(KEPT_RECORD).is_some() {
            return serde_json::from_value::<KeptCard>(value)
                .ok()
                .map(Record::Kept);
        }
        if let Some(n) = value
            .get(KEPT_ANSWER_RECORD)
            .and_then(serde_json::Value::as_u64)
        {
            return Some(Record::KeptAnswer {
                n,
                how: text("how").unwrap_or_default(),
            });
        }
        if let Some(from) = text(AWAY_RECORD) {
            let count = |key: &str| {
                value
                    .get(key)
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as u32
            };
            return Some(Record::Away {
                from,
                until: text("until").unwrap_or_default(),
                turns: count("turns"),
                questions: count("questions"),
                permissions: count("permissions"),
            });
        }
        if let Some(prompt) = text(DELIVERY_RECORD) {
            return Some(Record::Delivery {
                prompt,
                state: text("state").unwrap_or_default(),
                detail: text("detail"),
            });
        }
        serde_json::from_value::<SessionUpdate>(value)
            .ok()
            .map(Record::update)
    }
}

/// Whether a piece of message `next` is of another one than `current`: only
/// where both are named, since an agent need not name its messages.
fn another(current: &Option<MessageId>, next: &Option<MessageId>) -> bool {
    matches!((current, next), (Some(current), Some(next)) if current != next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{
        ContentChunk, PlanEntry, PlanEntryPriority, TextContent, ToolCall, ToolCallUpdate,
        ToolCallUpdateFields,
    };

    fn text(t: &str) -> ContentChunk {
        ContentChunk::new(ContentBlock::Text(TextContent::new(t)))
    }

    fn conversation() -> Vec<Record> {
        let mut records = vec![
            Record::update(SessionUpdate::UserMessageChunk(text("Why is it slow?"))),
            Record::update(SessionUpdate::AgentThoughtChunk(text(
                "Probably the rebuild.",
            ))),
        ];
        let mut read = ToolCall::new("a1", "Read src/main.rs");
        read.status = ToolCallStatus::InProgress;
        records.push(Record::update(SessionUpdate::ToolCall(read)));
        let mut fields = ToolCallUpdateFields::new();
        fields.status = Some(ToolCallStatus::Completed);
        records.push(Record::update(SessionUpdate::ToolCallUpdate(
            ToolCallUpdate::new("a1", fields),
        )));
        records.push(Record::update(SessionUpdate::Plan(Plan::new(vec![
            PlanEntry::new(
                "Fix it",
                PlanEntryPriority::High,
                PlanEntryStatus::InProgress,
            ),
        ]))));
        records.push(Record::update(SessionUpdate::AgentMessageChunk(text(
            "It rebuilds ",
        ))));
        records.push(Record::update(SessionUpdate::AgentMessageChunk(text(
            "every time.",
        ))));
        records.push(Record::note("a note between turns"));
        records.push(Record::update(SessionUpdate::UserMessageChunk(text(
            "Fix it.",
        ))));
        let mut edit = ToolCall::new("b1", "Edit src/main.rs");
        edit.status = ToolCallStatus::InProgress;
        records.push(Record::update(SessionUpdate::ToolCall(edit)));
        records
    }

    /// What a keeper kept while no IDE was attached is drawn from the
    /// chat's own records as it was lived: the stretch's note, each kept
    /// request's card amber until answered, and an answer given since as a
    /// record of its own that settles its card — the card's own record never
    /// rewritten.
    #[test]
    fn what_was_kept_is_drawn_from_its_records_as_lived() {
        let card = KeptCard {
            n: 7,
            request: "permission".into(),
            at: "2026-12-02T14:05:09Z".into(),
            title: "rm -rf build".into(),
            answer: "“Reject”".into(),
            asked: serde_json::Value::Null,
            now: None,
        };
        let away = serde_json::json!({
            AWAY_RECORD: "2026-12-02T14:02:00Z", "until": "2026-12-02T16:40:00Z",
            "turns": 3, "questions": 2, "permissions": 1,
        });
        let answered = serde_json::json!({ KEPT_ANSWER_RECORD: 7, "how": "allowed" });
        let records: Vec<Record> = [away, card.record(), answered]
            .into_iter()
            .map(|value| Record::parse(value, "tasteNote").expect("a record"))
            .collect();
        let mut live = Model::default();
        live.away(&away_text(
            "2026-12-02T14:02:00Z",
            "2026-12-02T16:40:00Z",
            3,
            2,
            1,
        ));
        let id = live.kept(card.clone()).expect("drawn");
        assert_eq!(live.row(id).map(|row| row.dot), Some(Dot::Tone("wait")));
        assert!(live.kept(card.clone()).is_none(), "drawn once");
        live.kept_answered(7, "allowed");
        let restored = Model::of_record(0, records);
        let kinds = |model: &Model| -> Vec<(Kind, Dot)> {
            model
                .rows()
                .iter()
                .map(|row| (row.kind.clone(), row.dot))
                .collect()
        };
        assert_eq!(kinds(&live), kinds(&restored));
        let kept = restored.kept_card(7).expect("its card");
        assert_eq!(kept.now.as_deref(), Some("allowed"));
        assert_eq!(restored.row(id).map(|row| row.dot), Some(Dot::Note));
    }

    /// The stretch's note says the IDE went away, never that it was
    /// restarting, and counts what it kept.
    #[test]
    fn the_stretch_note_counts_what_was_kept() {
        let text = away_text("2026-12-01T14:02:00Z", "2026-12-01T16:40:00Z", 3, 2, 1);
        assert!(text.starts_with("The IDE was away "), "{text}");
        assert!(
            text.ends_with(". 3 turns ran; 2 questions and 1 permission are kept for you."),
            "{text}"
        );
        assert!(!text.contains("restart"));
        let one = away_text("2026-12-01T14:02:00Z", "2026-12-01T16:40:00Z", 1, 0, 1);
        assert!(
            one.ends_with(". 1 turn ran; 1 permission is kept for you."),
            "{one}"
        );
        let none = away_text("2026-12-01T14:02:00Z", "2026-12-01T16:40:00Z", 2, 0, 0);
        assert!(none.ends_with(". 2 turns ran."), "{none}");
        let card = KeptCard {
            n: 1,
            request: "question".into(),
            at: String::new(),
            title: "Which parser?".into(),
            answer: "cancel".into(),
            asked: serde_json::Value::Null,
            now: None,
        };
        assert_eq!(card.answered_then(), "cancelled");
    }

    /// Two messages with nothing drawn between them are two answers, lived
    /// or read back, and the count a queued message's note is made from
    /// takes them as two; a thought inside one message does not split it.
    #[test]
    fn a_message_of_its_own_id_is_an_answer_of_its_own() {
        let said = |id: &str, words: &str| {
            SessionUpdate::AgentMessageChunk(text(words).message_id(MessageId::new(id)))
        };
        let thinks = |id: &str, words: &str| {
            SessionUpdate::AgentThoughtChunk(text(words).message_id(MessageId::new(id)))
        };
        let mut model = Model::default();
        for update in [
            thinks("a", "First."),
            said("a", "It only affects "),
            thinks("a", "Is that all?"),
            said("a", "the test store."),
            said("b", "Removing a key works now."),
            thinks("c", "One."),
            thinks("d", "Another."),
        ] {
            model.apply(update, false);
        }
        model.finalize();
        let drawn = |thoughts: bool| -> Vec<String> {
            model
                .rows()
                .iter()
                .filter_map(|row| match &row.kind {
                    Kind::Answer(answer) if !thoughts && answer.done => Some(answer.text.clone()),
                    Kind::Thought(thought) if thoughts => Some(thought.text.clone()),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            drawn(false),
            [
                "It only affects the test store.",
                "Removing a key works now."
            ]
        );
        assert!(drawn(true).ends_with(&["One.".to_string(), "Another.".to_string()]));
    }

    /// A record trimmed through an answer draws the answer that runs on
    /// from the cut as begun before it; one that begins after the cut, and
    /// a cut through anything else, draw whole.
    #[test]
    fn an_answer_cut_by_a_trim_is_marked() {
        let trimmed = |through: Option<&str>| Record::Trimmed {
            through: through.map(str::to_string),
        };
        let chunk = |words: &str| Record::update(SessionUpdate::AgentMessageChunk(text(words)));
        let answers = |records: Vec<Record>| -> Vec<(String, bool)> {
            Model::of_record(0, records)
                .rows()
                .iter()
                .filter_map(|row| match &row.kind {
                    Kind::Answer(answer) => Some((answer.text.clone(), answer.begun_before)),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            answers(vec![
                trimmed(Some(ANSWER_CHUNK)),
                chunk("and so on."),
                chunk(" The end."),
                Record::update(SessionUpdate::UserMessageChunk(text("Next?"))),
                chunk("A new answer."),
            ]),
            vec![
                ("and so on. The end.".to_string(), true),
                ("A new answer.".to_string(), false),
            ]
        );
        assert_eq!(
            answers(vec![trimmed(Some("tool_call_update")), chunk("Whole.")]),
            vec![("Whole.".to_string(), false)]
        );
        assert_eq!(
            answers(vec![
                trimmed(Some(ANSWER_CHUNK)),
                Record::update(SessionUpdate::UserMessageChunk(text("Hi"))),
                chunk("Whole."),
            ]),
            vec![("Whole.".to_string(), false)]
        );
    }

    /// A conversation lived record by record and the same record read back
    /// come to the same rows, the line and all.
    #[test]
    fn live_and_restored_are_the_same_rows() {
        let mut live = Model::default();
        for record in conversation() {
            match record {
                Record::Update(update) => live.apply(*update, false),
                other => live.read(other),
            }
        }
        live.finalize();
        live.settle_running();
        let restored = Model::of_record(0, conversation());
        // The thought's header says how long it took, which differs.
        let strip = |rows: &[Row]| -> Vec<Row> {
            rows.iter()
                .cloned()
                .map(|mut row| {
                    row.at = 0;
                    if let Kind::Thought(thought) = &mut row.kind {
                        thought.header = thought.header.as_ref().map(|_| String::new());
                    }
                    row
                })
                .collect()
        };
        assert_eq!(strip(live.rows()), strip(restored.rows()));
    }

    /// The updates the pinned adapter sends for subagents, as a session
    /// recorded them: `turns`, each ending — the pane settles a turn's
    /// running steps at its end, and notes a stopped one after that.
    fn subagent_turns() -> Vec<(Vec<Record>, bool)> {
        let update = |value: serde_json::Value| {
            Record::update(serde_json::from_value::<SessionUpdate>(value).expect("an update"))
        };
        let child = |call: &str, parent: &str, title: &str, status: &str| {
            update(serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": call, "title": title,
                "kind": "execute", "status": status, "name": "Bash",
                "_meta": { "claudeCode": { "toolName": "Bash", "parentToolUseId": parent } },
            }))
        };
        let turn1 = vec![
            Record::update(SessionUpdate::UserMessageChunk(text("Review it."))),
            // A foreground subagent, its input arriving in pieces.
            update(serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": "fg", "title": "Task",
                "kind": "think", "status": "pending", "name": "Agent", "rawInput": {},
                "_meta": { "claudeCode": { "toolName": "Agent" } },
            })),
            update(serde_json::json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "fg",
                "title": "Map the planner",
                "rawInput": { "description": "Map the planner", "subagent_type": "Explore",
                              "prompt": "Find the planner." },
            })),
            child("fg-1", "fg", "rg plan", "in_progress"),
            update(serde_json::json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "fg-1", "status": "completed",
                "_meta": { "claudeCode": { "toolName": "Bash", "parentToolUseId": "fg" } },
            })),
            update(serde_json::json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "fg",
                "_meta": { "claudeCode": { "toolName": "Agent", "toolResponse": {
                    "status": "completed", "agentType": "Explore", "totalDurationMs": 74125,
                    "totalTokens": 41774, "totalToolUseCount": 11,
                    "handbackReport": { "text": "The planner is in planner.rs." } } } },
            })),
            update(serde_json::json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "fg", "status": "completed",
                "content": [{ "type": "content", "content": { "type": "text",
                    "text": "Its report was delivered as a message." } }],
            })),
            // A background one, which hands its report back.
            update(serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": "bg", "title": "Review the brokers",
                "kind": "think", "status": "pending", "name": "Agent",
                "rawInput": { "description": "Review the brokers",
                              "subagent_type": "general-purpose", "prompt": "Read them.",
                              "run_in_background": true },
            })),
            update(serde_json::json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "bg", "status": "completed",
                "_meta": { "claudeCode": { "toolResponse": {
                    "isAsync": true, "status": "async_launched",
                    "resolvedModel": "claude-opus-5-5" } } },
            })),
            child("bg-1", "bg", "cargo test", "in_progress"),
            update(serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": "bg-h", "title": "SubagentHandback",
                "kind": "other", "status": "pending", "name": "SubagentHandback",
                "rawInput": { "message": "## Findings\n\nOne." },
                "_meta": { "claudeCode": { "toolName": "SubagentHandback",
                                           "parentToolUseId": "bg" } },
            })),
            update(serde_json::json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "bg-h",
                "_meta": { "claudeCode": { "toolName": "SubagentHandback",
                    "parentToolUseId": "bg", "toolResponse": { "success": true } } },
            })),
            Record::update(SessionUpdate::AgentMessageChunk(text("Both are in."))),
        ];
        let turn2 = vec![
            Record::update(SessionUpdate::UserMessageChunk(text(
                "Again, in the background.",
            ))),
            update(serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": "bg2", "title": "Review again",
                "kind": "think", "status": "completed", "name": "Agent",
                "rawInput": { "description": "Review again", "run_in_background": true },
            })),
            child("bg2-1", "bg2", "cargo clippy", "in_progress"),
            update(serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": "bad", "title": "Explore the wiki",
                "kind": "think", "status": "failed", "name": "Agent",
                "rawInput": { "description": "Explore the wiki", "subagent_type": "Nonesuch" },
                "content": [{ "type": "content", "content": { "type": "text",
                    "text": "Agent type 'Nonesuch' not found." } }],
            })),
        ];
        let turn3 = vec![
            Record::update(SessionUpdate::UserMessageChunk(text("One more."))),
            update(serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": "bg3", "title": "Quiet one",
                "kind": "think", "status": "completed", "name": "Agent",
                "rawInput": { "description": "Quiet one", "run_in_background": true },
            })),
        ];
        vec![(turn1, false), (turn2, true), (turn3, false)]
    }

    /// The subagents a conversation lived lists are the ones its record
    /// read back lists — the turn ends the pane settles, the stopped turn's
    /// note, and all.
    #[test]
    fn live_and_restored_list_the_same_subagents() {
        let mut live = Model::default();
        let mut record = Vec::new();
        for (turn, stopped) in subagent_turns() {
            for entry in turn {
                record.push(entry.clone());
                match entry {
                    Record::Update(update) => live.apply(*update, false),
                    other => live.read(other),
                }
            }
            // `TurnEnded`: the stream closed, the running settled, and a
            // cancelled turn noted (`chat.rs`).
            live.finalize();
            live.settle_running();
            if stopped {
                live.note(STOPPED_NOTE);
                record.push(Record::note(STOPPED_NOTE));
            }
        }
        let restored = Model::of_record(0, record);
        assert_eq!(live.subagents().list(), restored.subagents().list());
        let states: Vec<(String, super::super::subagents::State)> = restored
            .subagents()
            .list()
            .iter()
            .map(|agent| (agent.title(), agent.state))
            .collect();
        use super::super::subagents::State;
        assert_eq!(
            states,
            vec![
                ("Map the planner".to_string(), State::Finished),
                ("Review the brokers".to_string(), State::Finished),
                ("Review again".to_string(), State::Stopped),
                ("Explore the wiki".to_string(), State::Failed),
                ("Quiet one".to_string(), State::Ended),
            ]
        );
        let planner = &restored.subagents().list()[0];
        assert_eq!(planner.kind.as_deref(), Some("Explore"));
        assert_eq!(planner.prompt.as_deref(), Some("Find the planner."));
        assert_eq!(
            planner.report.as_deref(),
            Some("The planner is in planner.rs.")
        );
        assert_eq!(planner.duration_ms, Some(74125));
        assert_eq!(planner.steps.len(), 1);
        assert_eq!(planner.steps[0].line, "rg plan");
        assert!(planner.row.is_some());
        let brokers = &restored.subagents().list()[1];
        assert!(brokers.background);
        assert_eq!(brokers.report.as_deref(), Some("## Findings\n\nOne."));
        assert_eq!(
            restored.subagents().list()[3].why.as_deref(),
            Some("Agent type 'Nonesuch' not found.")
        );
        // A subagent's steps are its own, not the transcript's: kept, but
        // no row of theirs.
        assert!(restored.step_row("bg-1").is_none());
        assert_eq!(
            restored.child_step("bg-1").map(Step::text).as_deref(),
            Some("cargo test")
        );
        assert_eq!(strip_at(live.rows()), strip_at(restored.rows()));
    }

    fn strip_at(rows: &[Row]) -> Vec<Row> {
        rows.iter()
            .cloned()
            .map(|mut row| {
                row.at = 0;
                row
            })
            .collect()
    }

    /// A background subagent's half hour of steps, the user talking to
    /// the agent meanwhile: as the pinned adapter sends it, every step
    /// stamped with its launch.
    fn background_subagent_with_talk(steps: usize) -> Vec<Record> {
        let update = |value: serde_json::Value| {
            Record::update(serde_json::from_value::<SessionUpdate>(value).expect("an update"))
        };
        let meta = serde_json::json!({ "claudeCode": {
            "toolName": "Bash", "parentToolUseId": "paxos" } });
        let mut record = vec![
            Record::update(SessionUpdate::UserMessageChunk(text(
                "Move the Paxos proof to a background subagent; I want to talk about \
                 the release.",
            ))),
            update(serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": "paxos", "title": "Prove Paxos",
                "kind": "think", "status": "pending", "name": "Agent",
                "rawInput": { "description": "Prove Paxos", "subagent_type": "general-purpose",
                              "prompt": "Finish the proof.", "run_in_background": true },
            })),
            update(serde_json::json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "paxos",
                "status": "completed",
                "_meta": { "claudeCode": { "toolName": "Agent", "toolResponse": {
                    "isAsync": true, "status": "async_launched" } } },
            })),
            Record::update(SessionUpdate::AgentMessageChunk(text(
                "It runs in the background. The release?",
            ))),
        ];
        for n in 0..steps {
            let call = format!("paxos-{n}");
            record.push(update(serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": call,
                "title": format!("cargo test -p paxos case_{n}"),
                "kind": "execute", "status": "in_progress", "name": "Bash", "_meta": meta,
            })));
            record.push(update(serde_json::json!({
                "sessionUpdate": "tool_call_update", "toolCallId": call,
                "status": "completed", "_meta": meta,
            })));
            if n == steps / 3 {
                record.push(Record::update(SessionUpdate::UserMessageChunk(text(
                    "What is left before the release?",
                ))));
                record.push(Record::update(SessionUpdate::AgentMessageChunk(text(
                    "The changelog.",
                ))));
            }
            if n == 2 * steps / 3 {
                record.push(Record::update(SessionUpdate::UserMessageChunk(text(
                    "Write it.",
                ))));
                record.push(Record::update(SessionUpdate::AgentMessageChunk(text(
                    "Written.",
                ))));
            }
        }
        // Its last step, still running.
        record.push(update(serde_json::json!({
            "sessionUpdate": "tool_call", "toolCallId": "paxos-last",
            "title": "cargo test -p paxos liveness",
            "kind": "execute", "status": "in_progress", "name": "Bash", "_meta": meta,
        })));
        record
    }

    /// No step of a subagent's is a row of the transcript, however many
    /// it takes and whatever the user says meanwhile: its launch's row
    /// counts them and says the one it is on, and a restore draws what
    /// the live conversation drew.
    #[test]
    fn a_subagents_steps_are_its_launchs_not_the_conversations() {
        let record = background_subagent_with_talk(300);
        let mut live = Model::default();
        for entry in record.clone() {
            match entry {
                Record::Update(update) => live.apply(*update, false),
                other => live.read(other),
            }
        }
        let shape = |model: &Model| -> Vec<String> {
            model
                .rows()
                .iter()
                .map(|row| match &row.kind {
                    Kind::User(user) => format!("user {}", user.text),
                    Kind::Answer(answer) => format!("answer {}", answer.text),
                    Kind::Step(step) => format!("step {}", step.call),
                    other => format!("{other:?}"),
                })
                .collect()
        };
        assert_eq!(
            shape(&live),
            vec![
                "user Move the Paxos proof to a background subagent; I want to talk about \
                 the release."
                    .to_string(),
                "step paxos".to_string(),
                "answer It runs in the background. The release?".to_string(),
                "user What is left before the release?".to_string(),
                "answer The changelog.".to_string(),
                "user Write it.".to_string(),
                "answer Written.".to_string(),
            ]
        );
        let launch = |model: &Model| -> Option<Launch> {
            let id = model.step_row("paxos")?;
            match &model.row(id)?.kind {
                Kind::Step(step) => step.launch.clone(),
                _ => None,
            }
        };
        let running = launch(&live).expect("the launch's row says its subagent");
        assert!(running.background);
        assert_eq!(running.state, State::Running);
        assert_eq!(running.steps, 301);
        assert_eq!(
            running.caption(),
            "Background subagent · 301 steps · cargo test -p paxos liveness"
        );
        assert!(live.child_step("paxos-150").is_some());
        // The turn's end, live, is what a restore's settling is.
        live.finalize();
        live.settle_running();
        let restored = Model::of_record(0, record);
        assert_eq!(strip_at(live.rows()), strip_at(restored.rows()));
        assert_eq!(live.subagents().list(), restored.subagents().list());
        assert_eq!(
            launch(&restored).map(|launch| launch.caption()).as_deref(),
            Some("Background subagent · Ended · 301 steps")
        );
    }

    /// A row drawn for a launch is patched in place while only its
    /// progress moves: a step taken changes the launch's row and nothing
    /// else, and never adds one.
    #[test]
    fn a_subagents_step_changes_only_its_launchs_row() {
        let mut model = Model::default();
        for entry in background_subagent_with_talk(3) {
            match entry {
                Record::Update(update) => model.apply(*update, false),
                other => model.read(other),
            }
        }
        model.take_changes();
        let launch = model.step_row("paxos").expect("the launch's row");
        model.apply(
            serde_json::from_value(serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": "paxos-more",
                "title": "cargo test -p paxos safety", "kind": "execute",
                "status": "in_progress", "name": "Bash",
                "_meta": { "claudeCode": { "toolName": "Bash", "parentToolUseId": "paxos" } },
            }))
            .expect("an update"),
            false,
        );
        assert_eq!(model.take_changes(), vec![Change::Changed(launch)]);
    }

    /// The line: a step's runs up to the one before and down to the one
    /// after, a prompt ends it, and the first step under a prompt runs up
    /// across the gap from its box.
    #[test]
    fn the_rail_runs_between_steps_and_stops_at_a_prompt() {
        let model = Model::of_record(0, conversation());
        let rails: Vec<(String, Option<Rail>)> = model
            .rows()
            .iter()
            .map(|row| {
                let what = match &row.kind {
                    Kind::User(_) => "user",
                    Kind::Thought(_) => "thought",
                    Kind::Step(_) => "step",
                    Kind::Plan(_) => "plan",
                    Kind::Answer(_) => "answer",
                    Kind::Note(_) => "note",
                    Kind::Answered(_) => "answered",
                    Kind::Kept(_) => "kept",
                    Kind::Away(_) => "away",
                    Kind::Marker { .. } => "marker",
                    Kind::Task(_) => "task",
                };
                (what.to_string(), row.rail)
            })
            .collect();
        let on = |top, bottom, after_prompt| {
            Some(Rail {
                top,
                bottom,
                after_prompt,
            })
        };
        assert_eq!(
            rails,
            vec![
                ("user".into(), None),
                ("thought".into(), on(true, true, true)),
                ("step".into(), on(true, true, false)),
                ("plan".into(), on(true, true, false)),
                ("answer".into(), on(true, true, false)),
                ("note".into(), on(true, false, false)),
                ("user".into(), None),
                ("step".into(), on(true, false, true)),
            ]
        );
        // A running step at the end of a record is settled.
        let Kind::Step(last) = &model.rows().last().unwrap().kind else {
            panic!("a step")
        };
        assert!(!last.running);
        assert_eq!(last.tone, "cut");
    }

    fn said(prompt: &str, words: &str) -> Record {
        Record::update(SessionUpdate::UserMessageChunk(
            text(words).message_id(MessageId::new(prompt)),
        ))
    }

    fn step(id: &str) -> Record {
        let mut call = ToolCall::new(id.to_string(), format!("Read {id}.rs"));
        call.status = ToolCallStatus::Completed;
        Record::update(SessionUpdate::ToolCall(call))
    }

    /// The agent's report of its API connection cut off goes when a
    /// rebuild cut it — the call before it a rebuild, or the environment
    /// mid-rebuild — and the rebuild's line ends at its dot again; the
    /// same words anywhere else, and the agent's other words after a
    /// rebuild, stay.
    #[test]
    fn a_connection_a_rebuild_cut_is_not_reported_as_an_error() {
        const LOST: &str =
            "API Error: Connection lost mid-response. The response above may be incomplete.";
        let rebuild = || {
            let mut call = ToolCall::new("r1", "mcp__taste-ide__devcontainer_reload");
            call.status = ToolCallStatus::Completed;
            SessionUpdate::ToolCall(call)
        };
        let answers = |model: &Model| {
            model
                .rows()
                .iter()
                .filter(|row| matches!(row.kind, Kind::Answer(_)))
                .count()
        };

        let mut model = Model::default();
        model.apply(rebuild(), false);
        model.apply(SessionUpdate::AgentMessageChunk(text(LOST)), false);
        assert_eq!(answers(&model), 0, "{:?}", shape(&model));
        assert_eq!(model.rows()[0].rail.map(|rail| rail.bottom), Some(false));
        model.note("the agent stopped with its container");
        assert_eq!(model.rows()[0].rail.map(|rail| rail.bottom), Some(true));

        let mut model = Model::default();
        model.apply(rebuild(), false);
        model.apply(
            SessionUpdate::AgentMessageChunk(text("Rebuilding now.")),
            false,
        );
        assert_eq!(answers(&model), 1);

        let mut model = Model::default();
        let Record::Update(read) = step("a1") else {
            unreachable!()
        };
        model.apply(*read, false);
        model.apply(SessionUpdate::AgentMessageChunk(text(LOST)), false);
        assert_eq!(answers(&model), 1);
        let mut model = Model::default();
        model.apply(SessionUpdate::AgentMessageChunk(text(LOST)), true);
        assert_eq!(answers(&model), 0);
    }

    /// How a subagent stands is its launch's to show: it breaks no answer
    /// being written, and gives a call the conversation does not have — some
    /// other task's, or one whose record was trimmed away — no row.
    #[test]
    fn a_word_of_how_a_subagent_stands_adds_nothing_to_the_transcript() {
        let mut model = Model::default();
        let mut launch = ToolCall::new("L", "Build quota usage views");
        launch.name = Some("Agent".into());
        launch.status = ToolCallStatus::Completed;
        launch.raw_input = Some(serde_json::json!({ "run_in_background": true }));
        model.apply(SessionUpdate::ToolCall(launch), false);
        let said = |call: &str, facts: serde_json::Value| {
            let mut meta = serde_json::Map::new();
            meta.insert(taste_core::agent_host::SUBAGENT_META.into(), facts);
            SessionUpdate::ToolCallUpdate(
                ToolCallUpdate::new(call.to_string(), ToolCallUpdateFields::new()).meta(meta),
            )
        };
        let running = serde_json::json!({ "session": "a1", "state": "running" });
        model.apply(said("L", running), false);
        model.apply(SessionUpdate::AgentMessageChunk(text("Two are ")), false);
        let rows = model.rows().len();
        let idle = serde_json::json!({ "session": "a1", "state": "idle",
            "stopReason": "end_turn", "durationMs": 660000 });
        model.apply(said("L", idle), false);
        let other = serde_json::json!({ "session": "b1", "state": "idle",
            "stopReason": "error", "error": "exit 1" });
        model.apply(said("unseen", other), false);
        model.apply(
            SessionUpdate::AgentMessageChunk(text("still running.")),
            false,
        );
        assert_eq!(model.rows().len(), rows);
        let agent = &model.subagents().list()[0];
        assert_eq!(agent.state, State::Finished);
        assert_eq!(agent.duration_ms, Some(660000));
        assert_eq!(model.subagents().list().len(), 1);
    }

    /// A subagent whose launch this conversation never saw keeps its steps
    /// out of the transcript: they are its own, in the Subagents tab, the
    /// running ones with their lines. A call named by a step of the
    /// transcript's own is one of the transcript's still.
    #[test]
    fn a_step_whose_launch_was_never_seen_is_still_a_subagents() {
        let call = |id: &str, parent: Option<&str>| {
            let mut call = ToolCall::new(id.to_string(), "taste-ide: wait");
            call.name = Some("mcp__taste-ide__wait".into());
            call.status = ToolCallStatus::InProgress;
            call.raw_input = Some(serde_json::json!({ "tasks": ["b20fd9e16"] }));
            let parent = serde_json::json!({ "parentToolUseId": parent });
            call.meta = Some([("claudeCode".to_string(), parent)].into_iter().collect());
            SessionUpdate::ToolCall(call)
        };
        let mut model = Model::default();
        for id in ["w1", "w2", "w3"] {
            model.apply(call(id, Some("gone")), false);
        }
        assert!(model.rows().is_empty(), "{:?}", model.rows());
        let agents = model.subagents().list();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].state, State::Running);
        let lines: Vec<&str> = agents[0].steps.iter().map(|s| s.line.as_str()).collect();
        assert_eq!(lines, ["Wait for task b20fd9e16"; 3]);

        model.apply(call("own", None), false);
        model.apply(call("under-own", Some("own")), false);
        assert_eq!(model.rows().len(), 2);
        assert_eq!(model.subagents().list().len(), 1);

        // The launch, should it come, is the same subagent's.
        let mut launch = ToolCall::new("gone", "Set the purpose");
        launch.name = Some("Agent".into());
        launch.raw_input = Some(serde_json::json!({ "description": "Set the purpose" }));
        model.apply(SessionUpdate::ToolCall(launch), false);
        let agents = model.subagents().list();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].title(), "Set the purpose");
        assert!(agents[0].row.is_some() && agents[0].steps.len() == 3);
    }

    /// A command the agent moved to the background is stoppable from when
    /// the agent says it can stop it until the command's end, and the step
    /// is drawn again each time that changes.
    #[test]
    fn a_background_command_is_stoppable_until_it_ends() {
        let mut model = Model::default();
        let mut call = ToolCall::new("b1", "sleep 60");
        call.name = Some("Bash".into());
        call.kind = ToolKind::Execute;
        call.status = ToolCallStatus::Completed;
        model.apply(SessionUpdate::ToolCall(call), false);
        let stoppable = |model: &Model| {
            model.rows().iter().find_map(|row| match &row.kind {
                Kind::Step(step) => Some(step.stoppable),
                _ => None,
            })
        };
        assert_eq!(stoppable(&model), Some(false));
        let said = |meta: serde_json::Value| {
            let serde_json::Value::Object(meta) = meta else {
                unreachable!()
            };
            SessionUpdate::ToolCallUpdate(
                ToolCallUpdate::new("b1", ToolCallUpdateFields::new()).meta(meta),
            )
        };
        model.take_changes();
        model.apply(
            said(
                serde_json::json!({ taste_core::agent_host::TERMINAL_CANCEL_META:
                {"terminal_id": "b1"} }),
            ),
            false,
        );
        assert_eq!(stoppable(&model), Some(true));
        assert!(!model.take_changes().is_empty(), "drawn again");
        model.apply(
            said(serde_json::json!({"terminal_output": {"terminal_id": "b1", "data": "x"}})),
            false,
        );
        assert_eq!(stoppable(&model), Some(true));
        model.apply(
            said(serde_json::json!({"terminal_exit":
                {"terminal_id": "b1", "exit_code": 0, "signal": null}})),
            false,
        );
        assert_eq!(stoppable(&model), Some(false));
    }

    /// A call is the tool its name says, whatever its title: the agent's
    /// own shell titled like one of the IDE's acts is not that act, the act
    /// titled in words is still the act, and an edit through the IDE's
    /// tools titled in words is still drawn as the edit (`call_key`).
    #[test]
    fn a_named_call_is_read_by_its_name() {
        let mut model = Model::default();
        let mut shell = ToolCall::new("c1", "mcp__taste-ide__chat_send");
        shell.name = Some("Bash".into());
        shell.kind = ToolKind::Execute;
        model.apply(SessionUpdate::ToolCall(shell), false);
        let mut filed = ToolCall::new("c2", "Prompting the worker");
        filed.name = Some("mcp__taste-ide__chat_send".into());
        model.apply(SessionUpdate::ToolCall(filed), false);
        let mut edit = ToolCall::new("c3", "Changing a file");
        edit.name = Some("mcp__taste-ide__ide_edit_file".into());
        edit.raw_input = Some(serde_json::json!({
            "path": "src/lib.rs", "old_string": "a", "new_string": "b",
        }));
        model.apply(SessionUpdate::ToolCall(edit), false);
        // An update that says nothing of the name keeps the call's.
        let mut fields = ToolCallUpdateFields::new();
        fields.title = Some("Still prompting".into());
        fields.status = Some(ToolCallStatus::Completed);
        model.apply(
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new("c2", fields)),
            false,
        );

        let steps: Vec<&Step> = model
            .rows()
            .iter()
            .filter_map(|row| match &row.kind {
                Kind::Step(step) => Some(step.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(steps[0].act, None);
        assert_eq!(steps[1].act, Some(ActKind::Prompted));
        assert_eq!(steps[1].key(), "mcp__taste-ide__chat_send");
        assert_eq!(steps[2].kind, ToolKind::Edit);
        assert_eq!(steps[2].title, "Edit src/lib.rs");
    }

    fn taken(prompt: &str, waited: Option<&str>) -> Record {
        Record::Delivery {
            prompt: prompt.into(),
            state: "taken".into(),
            detail: waited.map(str::to_string),
        }
    }

    /// What a row is, for comparing two models: its kind and words, its
    /// line, and where its prompt got to.
    fn shape(model: &Model) -> Vec<String> {
        model
            .rows()
            .iter()
            .map(|row| match &row.kind {
                Kind::User(user) => format!("user {:?} {:?}", user.text, user.delivery),
                Kind::Marker { through, .. } => format!("marker through={through}"),
                Kind::Note(text) => format!("note {text:?} {:?}", row.rail),
                Kind::Step(step) => format!("step {} {:?}", step.call, row.rail),
                other => format!("{other:?}"),
            })
            .collect()
    }

    /// A message typed during a turn and taken after it is drawn where it
    /// was taken, its briefing with it, and a marker where it was typed
    /// with the line running through it — lived, and read back from the
    /// record, the same.
    #[test]
    fn a_prompt_taken_after_a_turn_moves_and_leaves_its_marker() {
        let first = format!("{PROMPT_PREFIX}1");
        let second = format!("{PROMPT_PREFIX}2");
        let mut live = Model::default();
        live.prompt_sent(&first, "Fix it.".into(), Vec::new(), Delivery::Sent);
        live.prompt_taken(&first, None);
        live.read(step("a"));
        live.prompt_sent(
            &second,
            "And the docs.".into(),
            Vec::new(),
            Delivery::Queued,
        );
        live.prompt_note(&second, "oriented with this prompt");
        live.read(step("b"));
        live.prompt_taken(&second, Some("[queued note]".into()));
        live.read(step("c"));
        let rows = shape(&live);
        assert!(
            rows[0].starts_with("user \"Fix it.\" Delivered"),
            "{rows:#?}"
        );
        assert!(rows[1].starts_with("step a"), "{rows:#?}");
        assert_eq!(rows[2], "marker through=true", "{rows:#?}");
        assert!(rows[3].starts_with("step b"), "{rows:#?}");
        assert!(rows[4].contains("Waited"), "{rows:#?}");
        assert!(rows[5].starts_with("note \"oriented"), "{rows:#?}");
        assert!(rows[6].starts_with("step c"), "{rows:#?}");
        assert_eq!(rows.len(), 7);
        // The step above the marker runs on down through it.
        let Some(Rail { bottom, .. }) = live.rows()[1].rail else {
            panic!("a step")
        };
        assert!(bottom);

        // As recorded: each prompt as it was sent, where it got to as it
        // got there — and the second prompt's message said twice, as a
        // session's mark says it again.
        let record = vec![
            said(&first, "Fix it."),
            taken(&first, None),
            step("a"),
            said(&second, "And the docs."),
            Record::Note {
                text: "oriented with this prompt".into(),
                prompt: Some(second.clone()),
            },
            said(&second, "And the docs."),
            step("b"),
            taken(&second, Some("[queued note]")),
            step("c"),
        ];
        let restored = Model::of_record(0, record);
        assert_eq!(shape(&restored), rows);
    }

    /// Every row of a turn's timeline runs down to the next, whatever
    /// kind each is — a step, an answer between steps, a note — and the
    /// line is unbroken but for the dots (David, 2026-10-20: "The line
    /// through the dots should be contiguous").
    #[test]
    fn the_line_runs_down_from_every_row_but_the_last() {
        let first = format!("{PROMPT_PREFIX}1");
        let mut model = Model::default();
        model.prompt_sent(&first, "Fix it.".into(), Vec::new(), Delivery::Sent);
        model.prompt_taken(&first, None);
        model.prompt_note(&first, "oriented with this prompt");
        model.read(step("a"));
        model.read(Record::update(SessionUpdate::AgentMessageChunk(text(
            "Reading a.",
        ))));
        model.read(step("b"));
        model.read(Record::update(SessionUpdate::AgentMessageChunk(text(
            "Done.",
        ))));
        let rails: Vec<(bool, bool)> = model
            .rows()
            .iter()
            .filter_map(|row| row.rail.map(|rail| (rail.top, rail.bottom)))
            .collect();
        let last = rails.len() - 1;
        for (index, (top, bottom)) in rails.iter().enumerate() {
            assert!(*top, "row {index} runs up: {rails:?}");
            assert_eq!(*bottom, index != last, "row {index} runs down: {rails:?}");
        }
    }

    /// A prompt waiting inside a turn leaves no line behind it: withdrawn,
    /// the step above it ends where it did; never taken by the time the
    /// turn is over, it is a card of its own; and seated in place with its
    /// notes, the first note runs up from its box.
    #[test]
    fn a_waiting_prompt_leaves_no_line_behind() {
        let first = format!("{PROMPT_PREFIX}1");
        let second = format!("{PROMPT_PREFIX}2");
        let third = format!("{PROMPT_PREFIX}3");
        let base = || {
            let mut model = Model::default();
            model.prompt_sent(&first, "Fix it.".into(), Vec::new(), Delivery::Sent);
            model.prompt_taken(&first, None);
            model.read(step("a"));
            model.prompt_sent(
                &second,
                "And the docs.".into(),
                Vec::new(),
                Delivery::Queued,
            );
            model
        };
        // Withdrawn.
        let mut model = base();
        model.remove_prompt(&second);
        assert!(model.rows()[1].rail.is_some_and(|rail| !rail.bottom));
        model.read(step("b"));
        let b = model.rows()[2].rail.expect("a step");
        assert!(b.top && !b.after_prompt, "b runs on from a: {b:?}");
        assert!(model.rows()[1].rail.is_some_and(|rail| rail.bottom));
        // Never taken, and the next prompt ends the turn.
        let mut model = base();
        model.set_delivery(&second, Delivery::Lost);
        model.prompt_sent(&third, "Next.".into(), Vec::new(), Delivery::Sent);
        assert!(matches!(
            &model.rows()[2].kind,
            Kind::User(User {
                within_turn: false,
                ..
            })
        ));
        assert!(model.rows()[1].rail.is_some_and(|rail| !rail.bottom));
        // Seated in place, with a note.
        let mut model = base();
        model.prompt_note(&second, "oriented with this prompt");
        model.prompt_taken(&second, None);
        let note = model.rows()[3].rail.expect("a note");
        assert!(note.top && note.after_prompt, "{note:?}");
    }

    /// A message sent during a turn waits inside it: the line runs on from
    /// the step above it to the step below, which is still that turn's
    /// (David, 2026-10-19: "Discontinuity for the line") — once there is
    /// one, and until then ends at the dot above (David, 2026-11-06). Taken with
    /// nothing drawn after it, it is seated where it stands: the turn's line
    /// ends at the dot above it, and the next step's runs up from its box.
    #[test]
    fn a_prompt_sent_during_a_turn_keeps_the_line_running() {
        let first = format!("{PROMPT_PREFIX}1");
        let second = format!("{PROMPT_PREFIX}2");
        let mut model = Model::default();
        model.prompt_sent(&first, "Fix it.".into(), Vec::new(), Delivery::Sent);
        model.prompt_taken(&first, None);
        model.read(step("a"));
        model.prompt_sent(
            &second,
            "And the docs.".into(),
            Vec::new(),
            Delivery::Queued,
        );
        // Nothing of the turn below the card yet: the line ends at a's
        // dot, and is not drawn past the card over nothing.
        let rows = model.rows();
        assert!(rows[1].rail.is_some_and(|rail| !rail.bottom), "a ends");
        assert!(
            matches!(
                &rows[2].kind,
                Kind::User(User {
                    within_turn: true,
                    through: false,
                    ..
                })
            ),
            "{:?}",
            rows[2].kind
        );
        model.read(step("b"));
        let rows = model.rows();
        assert!(rows[1].rail.is_some_and(|rail| rail.bottom), "a runs down");
        assert!(
            matches!(
                &rows[2].kind,
                Kind::User(User {
                    within_turn: true,
                    through: true,
                    ..
                })
            ),
            "{:?}",
            rows[2].kind
        );
        let b = rows[3].rail.expect("a step");
        assert!(b.top && !b.after_prompt, "b runs up to a: {b:?}");

        let mut model = Model::default();
        model.prompt_sent(&first, "Fix it.".into(), Vec::new(), Delivery::Sent);
        model.prompt_taken(&first, None);
        model.read(step("a"));
        model.prompt_sent(
            &second,
            "And the docs.".into(),
            Vec::new(),
            Delivery::Queued,
        );
        model.prompt_taken(&second, Some("[queued note]".into()));
        model.read(step("c"));
        let rows = model.rows();
        assert_eq!(
            rows.len(),
            4,
            "seated where it stands: {:#?}",
            shape(&model)
        );
        assert!(
            rows[1].rail.is_some_and(|rail| !rail.bottom),
            "a's line ends"
        );
        assert!(matches!(
            &rows[2].kind,
            Kind::User(User {
                within_turn: false,
                ..
            })
        ));
        let c = rows[3].rail.expect("a step");
        assert!(c.top && c.after_prompt, "c runs up from the box: {c:?}");
    }

    /// A prompt the agent refused stays, marked; one withdrawn before it
    /// went goes, with its notes.
    #[test]
    fn a_refused_prompt_stays_and_a_withdrawn_one_goes() {
        let refused = format!("{PROMPT_PREFIX}r");
        let withdrawn = format!("{PROMPT_PREFIX}w");
        let model = Model::of_record(
            0,
            vec![
                said(&refused, "Delete everything."),
                Record::Delivery {
                    prompt: refused.clone(),
                    state: "refused".into(),
                    detail: Some("no".into()),
                },
                said(&withdrawn, "REBUILD RESULT"),
                Record::Note {
                    text: "briefed".into(),
                    prompt: Some(withdrawn.clone()),
                },
                Record::Delivery {
                    prompt: withdrawn.clone(),
                    state: "withdrawn".into(),
                    detail: None,
                },
            ],
        );
        assert_eq!(
            shape(&model),
            vec![format!(
                "user \"Delete everything.\" {:?}",
                Delivery::Refused("no".into())
            )]
        );
        // Never taken, and in nobody's hands: on its way, for the pane to
        // call undelivered.
        let stranded = Model::of_record(0, vec![said(&withdrawn, "Hello?")]);
        assert_eq!(stranded.in_flight(), vec![withdrawn]);
    }

    /// The agent's `suggest_replies` call, offering `labels`, with `status`.
    fn offer(id: &str, labels: &[&str], status: ToolCallStatus) -> Record {
        let mut call = ToolCall::new(id.to_string(), "mcp__taste-ide__suggest_replies");
        call.status = status;
        call.raw_input = Some(serde_json::json!({ "replies": labels }));
        Record::update(SessionUpdate::ToolCall(call))
    }

    /// The suggested replies `labels`, answered with the `chosen`th, as the
    /// card's Send records it.
    fn replied(call: &str, labels: &[&str], chosen: usize) -> Record {
        let replies: Vec<taste_core::Reply> = labels
            .iter()
            .map(|label| taste_core::Reply {
                label: label.to_string(),
                description: None,
            })
            .collect();
        let mut asked = Asked::replies(&replies, false);
        asked.options[chosen].chosen = true;
        let answered = Answered {
            questions: vec![asked],
            skipped: false,
        };
        Record::parse(answered.record(Some(call)), "tasteNote").expect("an answer record")
    }

    /// What the step for `call` shows of its question: each option, `*`
    /// for one chosen, and the user's own words.
    fn shown_answer(model: &Model, call: &str) -> Option<Vec<String>> {
        let id = model.step_row(call)?;
        let Kind::Step(step) = &model.row(id)?.kind else {
            return None;
        };
        let answered = step.answered.as_ref()?;
        let mut out: Vec<String> = answered
            .questions
            .iter()
            .flat_map(|asked| {
                asked
                    .options
                    .iter()
                    .map(|option| {
                        format!("{}{}", if option.chosen { "*" } else { "" }, option.label)
                    })
                    .chain(asked.own.iter().map(|own| format!("own {own}")))
            })
            .collect();
        if answered.skipped {
            out.push("skipped".into());
        }
        Some(out)
    }

    /// An answer's record reads back as the answer it was, the call it
    /// answers and all; one of no call reads back as one of no call.
    #[test]
    fn an_answer_record_reads_back_as_it_was_written() {
        let answered = Answered {
            questions: vec![Asked {
                title: Some("Install shape".into()),
                question: Some("Replace the install, or sit beside it?".into()),
                options: vec![
                    Offered {
                        label: "Replace install".into(),
                        description: Some("One site, one code path.".into()),
                        chosen: false,
                    },
                    Offered {
                        label: "Separate target".into(),
                        description: None,
                        chosen: true,
                    },
                ],
                several: false,
                own: Some("and keep both".into()),
            }],
            skipped: false,
        };
        let value = answered.record(Some("toolu_1"));
        assert_eq!(value[ANSWER_RECORD], "toolu_1");
        assert_eq!(value["questions"][0]["options"][1]["chosen"], true);
        match Record::parse(value, "tasteNote") {
            Some(Record::Answer {
                call,
                answered: read,
            }) => {
                assert_eq!(call.as_deref(), Some("toolu_1"));
                assert_eq!(read, answered);
            }
            other => panic!("{other:?}"),
        }
        match Record::parse(Answered::default().record(None), "tasteNote") {
            Some(Record::Answer { call: None, .. }) => {}
            other => panic!("{other:?}"),
        }
    }

    /// A suggested reply chosen on the card stays on the step that offered
    /// it — every option, the one picked marked — live and restored alike,
    /// with the reply under it as the user's prompt.
    #[test]
    fn a_chosen_reply_stays_on_its_step() {
        let labels = ["File it", "Change the title first"];
        let prompt = format!("{PROMPT_PREFIX}1");
        let records = vec![
            said(&format!("{PROMPT_PREFIX}0"), "Which?"),
            offer("o1", &labels, ToolCallStatus::Completed),
            replied("o1", &labels, 1),
            said(&prompt, "Change the title first"),
        ];
        let mut live = Model::default();
        for record in records.clone() {
            match record {
                Record::Update(update) => live.apply(*update, false),
                Record::Answer { call, answered } => live.answer(call.as_deref(), answered),
                other => live.read(other),
            }
        }
        live.finalize();
        live.settle_running();
        let restored = Model::of_record(0, records);
        let strip = |model: &Model| -> Vec<Row> {
            model
                .rows()
                .iter()
                .cloned()
                .map(|mut row| {
                    row.at = 0;
                    row
                })
                .collect()
        };
        assert_eq!(strip(&live), strip(&restored));
        assert_eq!(
            shown_answer(&restored, "o1"),
            Some(vec!["File it".into(), "*Change the title first".into()])
        );
        assert!(restored.prompt_row(&prompt).is_some());
    }

    /// Suggested replies a later prompt went past unanswered show what they
    /// offered, nothing marked; ones still waiting for an answer, and ones
    /// the server refused, show nothing yet.
    #[test]
    fn replies_passed_by_show_what_was_offered() {
        let labels = ["Yes", "No"];
        let passed = Model::of_record(
            0,
            vec![
                offer("o1", &labels, ToolCallStatus::Completed),
                said(&format!("{PROMPT_PREFIX}1"), "Something else entirely."),
            ],
        );
        assert_eq!(
            shown_answer(&passed, "o1"),
            Some(vec!["Yes".into(), "No".into()])
        );
        let waiting = Model::of_record(0, vec![offer("o1", &labels, ToolCallStatus::Completed)]);
        assert_eq!(shown_answer(&waiting, "o1"), None);
        let refused = Model::of_record(
            0,
            vec![
                offer("o1", &labels, ToolCallStatus::Failed),
                said(&format!("{PROMPT_PREFIX}1"), "Hm."),
            ],
        );
        assert_eq!(shown_answer(&refused, "o1"), None);
        // Answered on the card after a prompt went past them: the answer.
        let late = Model::of_record(
            0,
            vec![
                offer("o1", &labels, ToolCallStatus::Completed),
                said(&format!("{PROMPT_PREFIX}1"), "Wait."),
                replied("o1", &labels, 0),
            ],
        );
        assert_eq!(
            shown_answer(&late, "o1"),
            Some(vec!["*Yes".into(), "No".into()])
        );
    }

    /// An answer given before its call's update lands on the step when the
    /// step comes; a form of no call is a row of its own on the line.
    #[test]
    fn an_answer_waits_for_its_step_or_stands_alone() {
        let skipped = Answered {
            questions: vec![Asked {
                title: Some("Gadgets".into()),
                question: None,
                options: vec![Offered {
                    label: "ui_icons".into(),
                    description: None,
                    chosen: false,
                }],
                several: true,
                own: None,
            }],
            skipped: true,
        };
        let model = Model::of_record(
            0,
            vec![
                Record::Answer {
                    call: Some("ask".into()),
                    answered: skipped.clone(),
                },
                step("ask"),
                Record::Answer {
                    call: None,
                    answered: skipped.clone(),
                },
            ],
        );
        assert_eq!(
            shown_answer(&model, "ask"),
            Some(vec!["ui_icons".into(), "skipped".into()])
        );
        let last = model.rows().last().expect("a row");
        assert_eq!(last.kind, Kind::Answered(skipped));
        assert_eq!(last.dot, Dot::Note);
        assert!(last.rail.is_some_and(|rail| rail.top), "on the line");
        assert_eq!(last.text(), "Skipped");
    }
}
