//! **The conversation's subagents, as data.**
//!
//! What the chat's Subagents tab lists (`super::agents_tab`): every
//! subagent this conversation's agent started, read from the same updates
//! the transcript's rows are read from ([`super::model::Model::apply`]), so
//! a conversation lived and the same conversation drawn back from its record
//! list the same subagents, which is tested rather than hoped. Nothing here
//! touches a widget.
//!
//! **Only what the agent reports.** The pinned Claude Code adapter
//! (`claude-agent-acp` 0.119.2, to a client that asks for none of its
//! subagent extensions, which this one does not) says this much about a
//! subagent, and the tab shows this much and nothing it would have to
//! guess:
//!
//! - its launch is a tool call named `Agent` (`Task` before Claude Code
//!   renamed it), whose `rawInput` carries `description`, `subagent_type`,
//!   `prompt`, and `run_in_background`;
//! - its own tool calls are tool calls of the conversation, each stamped
//!   with the launch's id in `_meta.claudeCode.parentToolUseId`; its
//!   prose and thinking are not sent;
//! - Claude Code's account of the launch rides on the launch's updates as
//!   `_meta.claudeCode.toolResponse`: for a background one `isAsync`,
//!   `agentId`, and `resolvedModel`; for a foreground one, once it ends,
//!   `agentType`, `resolvedModel`, `totalDurationMs`, `totalTokens`,
//!   `totalToolUseCount`, and, when it handed its report back,
//!   `handbackReport.text`. A replay (`session/load`) has none of it, and
//!   none of the subagent's own calls either;
//! - a foreground subagent ends with its launch: completed, or failed — and
//!   stopped when `_meta.claudeCode.nonExecutionKind` says the run was
//!   `interrupted` or `cancelled`;
//! - a background one's launch completes at once ("Async agent launched").
//!   Some hand their report back, in a `SubagentHandback` call whose
//!   `rawInput.message` is the report and whose `toolResponse.success` says
//!   it was delivered; a fork, among others, hands back nothing;
//! - when each run of any of them begins, and how and when it ends, is
//!   Claude Code's own to say, in the SDK messages the session asks the
//!   adapter to pass on (`taste_acp`'s `tasks.rs`). They come as an update
//!   of the call that began the run, with `_meta.tasteSubagent`
//!   ([`taste_core::agent_host::SUBAGENT_META`]): its state, how it ended,
//!   how long it ran, its tokens, its tool uses, and its last message. A
//!   finished subagent the agent writes to runs again, and the call that
//!   began THAT run is the `SendMessage`, so the subagent is found by its
//!   own id (`session`, the launch's `agentId`);
//! - an agent started before the session asked for them, a turn cut off, and
//!   a replay say none of that. The adapter holds a turn open until every
//!   subagent it started has ended, so one still unreported when its turn
//!   ends has ENDED, and how is not known. That alone is not enough: a
//!   turn that messages are steered into lasts hours, and a subagent that
//!   took eleven minutes was shown running for two hours (2026-12-30);
//! - an older adapter's replay did send the `<task-notification>` message,
//!   which names the launch (`<tool-use-id>`) and how it ended, and it is
//!   read here when it does.
//!
//! ACP has no way for a client to stop one subagent — Stop cancels the turn
//! (`session/cancel`), which Claude Code ends its subagents with.
//!
//! **Under ACP v2** (`TASTE_ACP_V2`) Claude Code runs each subagent as a
//! session of its own, and the agent host's bridge (`acp2.js`) turns that
//! back into the shape above: the launch a tool call, the subagent's own
//! calls stamped with it. What v2 says of it rides on the launch as the
//! same `_meta.tasteSubagent`: the model, how the subagent ended, why it
//! failed, what it handed back, and its last message, which is what its
//! launcher was given and is kept as what it returned.
//! v2 reports no tokens, duration, or tool-use count for a subagent, so
//! under v2 the tab has none.

use std::collections::HashMap;
use std::time::Instant;

use agent_client_protocol::v1::schema::{ToolCallContent, ToolCallStatus};
use serde_json::Value;

use super::content_text;
use super::model::RowId;

/// Where a subagent's run has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    Running,
    /// Ended and said so: a foreground launch completed, or a background
    /// one's report was delivered.
    Finished,
    Failed,
    /// Its run was interrupted — by Stop, which cancels the turn.
    Stopped,
    /// Its turn ended without its saying how: the adapter holds a turn
    /// until the subagents it started have ended, so it is not running,
    /// and nothing more is known.
    Ended,
}

impl State {
    /// Said in a row: "Running", "Finished", ….
    pub fn word(self) -> &'static str {
        match self {
            State::Running => "Running",
            State::Finished => "Finished",
            State::Failed => "Failed",
            State::Stopped => "Stopped",
            State::Ended => "Ended",
        }
    }

    /// The rail's tone for it (`rail.<tone>`, the transcript's traffic
    /// light): `live` while it runs, then `ok`, `fail`, or `cut` — the
    /// hollow ring of a call that never said how it went.
    pub fn tone(self) -> &'static str {
        match self {
            State::Running => "live",
            State::Finished => "ok",
            State::Failed => "fail",
            State::Stopped | State::Ended => "cut",
        }
    }
}

/// One of a subagent's own tool calls. Not a row of the transcript: the
/// launch's row stands for all of them (`super::model::Launch`), and the
/// call itself is kept beside the rows (`Model::child_step`), which is
/// where the Subagents tab opens it from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Child {
    pub call: String,
    /// Its line, worded as a step's title is (`model::Step::text`).
    pub line: String,
    /// `live`, `ok`, `fail`, or `cut`.
    pub tone: &'static str,
    /// How many times its call has changed — an update, a light settled,
    /// opened or closed — so a page that drew it knows to draw it again
    /// without comparing what it holds.
    pub rev: u32,
}

/// One subagent, as reported so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Subagent {
    /// The id of the tool call that launched it.
    pub call: String,
    /// The launch's row in the transcript: where "Show in Transcript" goes.
    pub row: Option<RowId>,
    pub description: Option<String>,
    /// `subagent_type`, or Claude Code's `agentType`.
    pub kind: Option<String>,
    pub prompt: Option<String>,
    pub background: bool,
    /// The model Claude Code ran it on.
    pub model: Option<String>,
    pub state: State,
    /// Why it failed or stopped, in the agent's words.
    pub why: Option<String>,
    /// Its report: what it handed back, or what a task notification held.
    pub report: Option<String>,
    /// What its launch returned to the agent, for a foreground subagent
    /// whose report is not known otherwise.
    pub result: Option<String>,
    pub duration_ms: Option<u64>,
    pub tokens: Option<u64>,
    pub tool_uses: Option<u64>,
    /// The run it was last reported on: ids sort in the order the runs
    /// began, so a report of an earlier one is a late one.
    pub run: Option<String>,
    pub steps: Vec<Child>,
}

impl Subagent {
    fn new(call: &str) -> Subagent {
        Subagent {
            call: call.to_string(),
            row: None,
            description: None,
            kind: None,
            prompt: None,
            background: false,
            model: None,
            state: State::Running,
            why: None,
            report: None,
            result: None,
            duration_ms: None,
            tokens: None,
            tool_uses: None,
            run: None,
            steps: Vec::new(),
        }
    }

    /// Its name in a list: the description it was given, or what it is.
    pub fn title(&self) -> String {
        self.description
            .clone()
            .or_else(|| self.kind.clone())
            .unwrap_or_else(|| "Subagent".to_string())
    }

    /// What it is doing now: its latest step, while it runs.
    pub fn doing(&self) -> Option<&str> {
        (self.state == State::Running)
            .then(|| self.steps.last().map(|step| step.line.as_str()))
            .flatten()
    }
}

/// A tool call's update, as the subagents read it.
pub(super) struct Seen<'a> {
    pub call: &'a str,
    pub name: Option<&'a str>,
    pub title: Option<&'a str>,
    pub status: Option<ToolCallStatus>,
    pub input: Option<&'a Value>,
    pub content: Option<&'a [ToolCallContent]>,
    pub meta: Option<&'a serde_json::Map<String, Value>>,
    /// Its line, for one of a subagent's own calls.
    pub line: Option<String>,
    /// Its row in the transcript, for a launch.
    pub row: Option<RowId>,
}

/// The conversation's subagents, in the order they were launched, and what
/// changed since the view last asked.
#[derive(Debug, Default)]
pub(super) struct Subagents {
    list: Vec<Subagent>,
    by_call: HashMap<String, usize>,
    /// Each by the agent's own id for it, once said: what a report about
    /// a run some other call began names it by.
    by_session: HashMap<String, usize>,
    /// A subagent's own call: whose, and which of its steps.
    child_of: HashMap<String, (usize, usize)>,
    /// What a `SubagentHandback` call said, until it says it was delivered.
    handbacks: HashMap<String, String>,
    /// When each was first seen here: the running clock. Not data of the
    /// conversation — a restored one has nothing running — so it is kept
    /// apart from it.
    seen: HashMap<usize, Instant>,
    /// The ones the last settling ended, until anything else happens: a
    /// "stopped" note that follows says how they ended.
    settled: Vec<usize>,
    changed: Vec<usize>,
    /// The same, for the model: what its launch rows have to say again
    /// ([`Subagents::take_touched`]), apart from what the tab has drawn.
    touched: Vec<usize>,
}

/// The launch's tool, by the name the adapter sends.
fn is_launch(tool: Option<&str>, input: Option<&Value>) -> bool {
    matches!(tool, Some("Agent" | "Task"))
        || input.is_some_and(|input| input.get("subagent_type").is_some())
}

/// What the agent says of a subagent itself, when an update carries it.
fn facts_of(
    meta: Option<&serde_json::Map<String, Value>>,
) -> Option<&serde_json::Map<String, Value>> {
    meta?
        .get(taste_core::agent_host::SUBAGENT_META)?
        .as_object()
}

fn text_of(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// A call's content, as text: its text blocks, joined.
fn content_words(content: &[ToolCallContent]) -> Option<String> {
    let text = content
        .iter()
        .filter_map(|item| match item {
            ToolCallContent::Content(block) => content_text(&block.content),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn tone_of(status: ToolCallStatus) -> &'static str {
    match status {
        ToolCallStatus::Completed => "ok",
        ToolCallStatus::Failed => "fail",
        _ => "live",
    }
}

impl Subagents {
    pub fn list(&self) -> &[Subagent] {
        &self.list
    }

    pub fn get(&self, at: usize) -> Option<&Subagent> {
        self.list.get(at)
    }

    /// How many are running.
    pub fn running(&self) -> usize {
        self.list
            .iter()
            .filter(|agent| agent.state == State::Running)
            .count()
    }

    /// When subagent `at` was first seen here, for its running clock.
    pub fn since(&self, at: usize) -> Option<Instant> {
        self.seen.get(&at).copied()
    }

    /// The order a list shows them in: the running first, then the rest,
    /// each newest first.
    pub fn order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.list.len()).rev().collect();
        order.sort_by_key(|at| self.list[*at].state != State::Running);
        order
    }

    /// The ones that changed since the last time this was asked, in no
    /// particular order, each once.
    pub fn take_changed(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.changed)
    }

    /// The ones that changed since the model last asked, each once.
    pub fn take_touched(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.touched)
    }

    fn changed(&mut self, at: usize) {
        if !self.changed.contains(&at) {
            self.changed.push(at);
        }
        if !self.touched.contains(&at) {
            self.touched.push(at);
        }
    }

    /// The subagent call `call` is one of the own calls of: one it already
    /// is, or one whose update names a launch this conversation has seen.
    /// A launch never seen is taken in first ([`Subagents::adopt`]).
    pub fn launch_of(
        &self,
        call: &str,
        meta: Option<&serde_json::Map<String, Value>>,
    ) -> Option<usize> {
        if let Some(&(at, _)) = self.child_of.get(call) {
            return Some(at);
        }
        meta.and_then(|meta| meta.get("claudeCode"))
            .and_then(|claude| claude.get("parentToolUseId"))
            .and_then(Value::as_str)
            .and_then(|parent| self.by_call.get(parent))
            .copied()
    }

    /// Take in the subagent `meta` names the launch of, when this
    /// conversation never saw the launch: its record was trimmed away, or
    /// the chat joined after it. Its steps are still a subagent's, and as
    /// nobody's they were rows of the transcript, hundreds of them in the
    /// user's own conversation. `step` says whether a call is a step of the
    /// transcript's own, which launched nothing. Should the launch come
    /// after all, it says the rest ([`Subagents::tool`]).
    pub fn adopt(
        &mut self,
        meta: Option<&serde_json::Map<String, Value>>,
        step: impl Fn(&str) -> bool,
    ) {
        let parent = meta
            .and_then(|meta| meta.get("claudeCode"))
            .and_then(|claude| claude.get("parentToolUseId"))
            .and_then(Value::as_str);
        let Some(parent) = parent.filter(|parent| !parent.is_empty()) else {
            return;
        };
        let known = self.by_call.contains_key(parent) || self.child_of.contains_key(parent);
        if known || step(parent) {
            return;
        }
        let at = self.list.len();
        self.list.push(Subagent::new(parent));
        self.by_call.insert(parent.to_string(), at);
        self.seen.insert(at, Instant::now());
        self.changed(at);
    }

    /// A tool call's update: a launch, a subagent's own call, or neither.
    pub fn tool(&mut self, seen: Seen) {
        self.settled.clear();
        let claude = seen
            .meta
            .and_then(|meta| meta.get("claudeCode"))
            .and_then(Value::as_object);
        let tool = seen
            .name
            .filter(|name| !name.trim().is_empty())
            .or_else(|| {
                claude
                    .and_then(|c| c.get("toolName"))
                    .and_then(Value::as_str)
            });
        if let Some(&at) = self.by_call.get(seen.call) {
            self.launch(at, &seen, claude);
            return;
        }
        // How a run stands, from a call that launched nothing here: the
        // message that woke a finished subagent, or some other task's.
        if let Some(facts) = facts_of(seen.meta) {
            let session = facts.get("session").and_then(Value::as_str);
            if let Some(&at) = session.and_then(|session| self.by_session.get(session)) {
                self.facts(at, facts);
                self.changed(at);
                return;
            }
        }
        if is_launch(tool, seen.input) {
            let at = self.list.len();
            self.list.push(Subagent::new(seen.call));
            self.by_call.insert(seen.call.to_string(), at);
            self.seen.insert(at, Instant::now());
            self.launch(at, &seen, claude);
            return;
        }
        let parent = claude
            .and_then(|c| c.get("parentToolUseId"))
            .and_then(Value::as_str)
            .and_then(|parent| self.by_call.get(parent))
            .copied();
        let (at, step) = match (self.child_of.get(seen.call).copied(), parent) {
            (Some(known), _) => known,
            (None, Some(at)) => {
                let step = self.list[at].steps.len();
                self.list[at].steps.push(Child {
                    call: seen.call.to_string(),
                    line: String::new(),
                    tone: "live",
                    rev: 0,
                });
                self.child_of.insert(seen.call.to_string(), (at, step));
                (at, step)
            }
            (None, None) => return,
        };
        // A step of its own is the subagent at work, whatever was inferred:
        // `Ended` is only a turn or a history ending without a word from it,
        // and a window that came back to a turn still running read the
        // history to its end and settled a background subagent that went on
        // for 656 steps more, drawn as ended throughout (2026-12-19).
        if self.list[at].state == State::Ended {
            self.list[at].state = State::Running;
        }
        {
            let child = &mut self.list[at].steps[step];
            child.rev += 1;
            if let Some(line) = seen.line.filter(|line| !line.trim().is_empty()) {
                child.line = line;
            }
            if let Some(status) = seen.status {
                child.tone = tone_of(status);
            }
        }
        // The report a subagent hands back is its call's input, delivered
        // once the call says it was.
        if tool == Some("SubagentHandback") {
            if let Some(message) = text_of(seen.input.and_then(|input| input.get("message"))) {
                self.handbacks.insert(seen.call.to_string(), message);
            }
            let delivered = claude
                .and_then(|c| c.get("toolResponse"))
                .and_then(|response| response.get("success"))
                .and_then(Value::as_bool)
                == Some(true);
            if delivered {
                if let Some(report) = self.handbacks.remove(seen.call) {
                    let agent = &mut self.list[at];
                    agent.report = Some(report);
                    if agent.background && matches!(agent.state, State::Running | State::Ended) {
                        agent.state = State::Finished;
                    }
                }
            }
        }
        self.changed(at);
    }

    /// An update of subagent `at`'s launch.
    fn launch(&mut self, at: usize, seen: &Seen, claude: Option<&serde_json::Map<String, Value>>) {
        let agent = &mut self.list[at];
        if seen.row.is_some() {
            agent.row = seen.row;
        }
        // The adapter titles the launch by its description once the input
        // has it, and by the tool's name before.
        if let Some(title) = seen.title.map(str::trim) {
            if agent.description.is_none() && !matches!(title, "" | "Task" | "Agent") {
                agent.description = Some(title.to_string());
            }
        }
        if let Some(input) = seen.input {
            if let Some(description) = text_of(input.get("description")) {
                agent.description = Some(description);
            }
            if let Some(kind) = text_of(input.get("subagent_type")) {
                agent.kind = Some(kind);
            }
            if let Some(prompt) = text_of(input.get("prompt")) {
                agent.prompt = Some(prompt);
            }
            if input.get("run_in_background").and_then(Value::as_bool) == Some(true) {
                agent.background = true;
            }
        }
        let response = claude.and_then(|c| c.get("toolResponse"));
        if let Some(response) = response.filter(|response| response.is_object()) {
            if response.get("isAsync").and_then(Value::as_bool) == Some(true) {
                agent.background = true;
            }
            if agent.kind.is_none() {
                agent.kind = text_of(response.get("agentType"));
            }
            if let Some(model) = text_of(response.get("resolvedModel")) {
                agent.model = Some(model);
            }
            if let Some(id) = response.get("agentId").and_then(Value::as_str) {
                self.by_session.insert(id.to_string(), at);
            }
            let count = |key: &str| response.get(key).and_then(Value::as_u64);
            agent.duration_ms = count("totalDurationMs").or(agent.duration_ms);
            agent.tokens = count("totalTokens").or(agent.tokens);
            agent.tool_uses = count("totalToolUseCount").or(agent.tool_uses);
            if let Some(report) = text_of(
                response
                    .get("handbackReport")
                    .and_then(|report| report.get("text")),
            ) {
                agent.report = Some(report);
            }
        }
        let facts = facts_of(seen.meta);
        let stopped = claude
            .and_then(|c| c.get("nonExecutionKind"))
            .and_then(Value::as_str)
            .is_some_and(|kind| matches!(kind, "interrupted" | "cancelled"))
            || facts
                .and_then(|facts| facts.get("stopReason"))
                .and_then(Value::as_str)
                == Some("cancelled");
        let words = seen.content.and_then(content_words);
        match seen.status {
            // A background launch completes as it starts: the subagent
            // runs on.
            Some(ToolCallStatus::Completed) if agent.background => {}
            Some(ToolCallStatus::Completed) => {
                agent.state = State::Finished;
                if words.is_some() {
                    agent.result = words;
                }
            }
            Some(ToolCallStatus::Failed) => {
                agent.state = if stopped {
                    State::Stopped
                } else {
                    State::Failed
                };
                if words.is_some() {
                    agent.why = words;
                }
            }
            _ => {}
        }
        // Which outranks what a status implies: a background subagent's end
        // among it.
        if let Some(facts) = facts {
            self.facts(at, facts);
        }
        self.changed(at);
    }

    /// What the agent says of subagent `at` itself, whichever call it came
    /// on.
    fn facts(&mut self, at: usize, facts: &serde_json::Map<String, Value>) {
        let fact = |key: &str| facts.get(key).and_then(Value::as_str);
        if let Some(session) = fact("session") {
            self.by_session.insert(session.to_string(), at);
        }
        let agent = &mut self.list[at];
        if let Some(run) = fact("run") {
            if agent.run.as_deref().is_some_and(|known| run < known) {
                return;
            }
            agent.run = Some(run.to_string());
        }
        if facts.get("background").and_then(Value::as_bool) == Some(true) {
            agent.background = true;
        }
        let count = |key: &str| facts.get(key).and_then(Value::as_u64);
        agent.duration_ms = count("durationMs").or(agent.duration_ms);
        agent.tokens = count("tokens").or(agent.tokens);
        agent.tool_uses = count("toolUses").or(agent.tool_uses);
        if let Some(model) = fact("model").map(str::trim).filter(|m| !m.is_empty()) {
            agent.model = Some(model.to_string());
        }
        if let Some(report) = text_of(facts.get("report")) {
            agent.report = Some(report);
        }
        // At work again, its clock from now.
        if fact("state") == Some("running") && agent.state != State::Running {
            agent.state = State::Running;
            agent.why = None;
            self.seen.insert(at, Instant::now());
        }
        if fact("state") == Some("idle") {
            if let Some(last) = text_of(facts.get("lastMessage")) {
                agent.result = Some(last);
            }
            match fact("stopReason") {
                Some("cancelled") => agent.state = State::Stopped,
                Some("error") => {
                    agent.state = State::Failed;
                    if let Some(why) = text_of(facts.get("error")) {
                        agent.why = Some(why);
                    }
                }
                _ => agent.state = State::Finished,
            }
        }
    }

    /// Every one still running has ended: its turn, its session, or the
    /// history it came from is over, and nothing said how.
    pub fn settle(&mut self) {
        self.settled.clear();
        for at in 0..self.list.len() {
            let agent = &mut self.list[at];
            let mut moved = false;
            if agent.state == State::Running {
                agent.state = State::Ended;
                self.settled.push(at);
                moved = true;
            }
            for step in &mut agent.steps {
                if step.tone == "live" {
                    step.tone = "cut";
                    step.rev += 1;
                    moved = true;
                }
            }
            if moved {
                self.changed(at);
            }
        }
    }

    /// Subagent step `call` changed outside an update of it — opened or
    /// closed — and is to be drawn again.
    pub fn child_moved(&mut self, call: &str) {
        if let Some(&(at, step)) = self.child_of.get(call) {
            self.list[at].steps[step].rev += 1;
            self.changed(at);
        }
    }

    /// The launch row of the subagent `call` is one of the own steps of.
    pub fn launch_row_of(&self, call: &str) -> Option<RowId> {
        let &(at, _) = self.child_of.get(call)?;
        self.list[at].row
    }

    /// The turn was stopped: what was running in it — or what its end
    /// just settled — was stopped with it.
    pub fn stopped(&mut self) {
        let settled = std::mem::take(&mut self.settled);
        for at in 0..self.list.len() {
            let agent = &mut self.list[at];
            let ended_here = settled.contains(&at) && agent.state == State::Ended;
            if agent.state == State::Running || ended_here {
                agent.state = State::Stopped;
                self.changed(at);
            }
        }
        self.settle();
        self.settled.clear();
    }

    /// Anything other than a tool call happened: what the last settling
    /// ended stays ended.
    pub fn moved_on(&mut self) {
        self.settled.clear();
    }

    /// A `<task-notification>`: how the subagent its launch names ended,
    /// and its report.
    pub fn notified(&mut self, call: Option<&str>, status: Option<&str>, report: Option<&str>) {
        let Some(&at) = call.and_then(|call| self.by_call.get(call)) else {
            return;
        };
        let agent = &mut self.list[at];
        match status {
            Some("completed") => agent.state = State::Finished,
            Some("failed") => agent.state = State::Failed,
            Some("killed" | "stopped" | "cancelled") => agent.state = State::Stopped,
            _ => {}
        }
        if let Some(report) = report.filter(|report| !report.trim().is_empty()) {
            agent.report = Some(report.to_string());
        }
        self.changed(at);
    }

    /// What changed was all of it: the view is drawn from the list whole.
    pub fn forget_changes(&mut self) {
        self.changed.clear();
        self.touched.clear();
    }
}

/// How long something ran, in a list's words: "42s", "3m 05s", "1h 12m".
pub(super) fn ran_for(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(value: Value) -> serde_json::Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn seen<'a>(
        call: &'a str,
        name: Option<&'a str>,
        status: Option<ToolCallStatus>,
        input: Option<&'a Value>,
        meta: Option<&'a serde_json::Map<String, Value>>,
    ) -> Seen<'a> {
        Seen {
            call,
            name,
            title: None,
            status,
            input,
            content: None,
            meta,
            line: Some(format!("line of {call}")),
            row: None,
        }
    }

    #[test]
    fn a_background_subagent_runs_until_its_report_is_delivered() {
        let mut agents = Subagents::default();
        let input = serde_json::json!({
            "description": "Review the brokers",
            "subagent_type": "general-purpose",
            "prompt": "Read them.",
            "run_in_background": true,
        });
        agents.tool(seen(
            "launch",
            Some("Agent"),
            Some(ToolCallStatus::Pending),
            Some(&input),
            None,
        ));
        let launched = meta(serde_json::json!({ "claudeCode": { "toolResponse": {
            "isAsync": true, "status": "async_launched", "resolvedModel": "claude-opus-5-5"
        }}}));
        agents.tool(seen("launch", None, None, None, Some(&launched)));
        agents.tool(seen(
            "launch",
            None,
            Some(ToolCallStatus::Completed),
            None,
            None,
        ));
        assert_eq!(agents.list()[0].state, State::Running);
        let child = meta(serde_json::json!({ "claudeCode": {
            "toolName": "Bash", "parentToolUseId": "launch" }}));
        agents.tool(seen(
            "c1",
            Some("Bash"),
            Some(ToolCallStatus::InProgress),
            None,
            Some(&child),
        ));
        assert_eq!(agents.list()[0].doing(), Some("line of c1"));
        // A history read to its end settles it, as a window coming back to
        // a turn still running reads one; a step of its own after that is
        // it at work again.
        agents.settle();
        assert_eq!(agents.list()[0].state, State::Ended);
        agents.tool(seen(
            "c2",
            Some("Bash"),
            Some(ToolCallStatus::InProgress),
            None,
            Some(&child),
        ));
        assert_eq!(agents.list()[0].state, State::Running);
        assert_eq!(agents.list()[0].doing(), Some("line of c2"));
        let message = serde_json::json!({ "message": "## Findings\n\nNone." });
        let handback = meta(serde_json::json!({ "claudeCode": {
            "toolName": "SubagentHandback", "parentToolUseId": "launch" }}));
        agents.tool(seen(
            "h1",
            Some("SubagentHandback"),
            None,
            Some(&message),
            Some(&handback),
        ));
        assert_eq!(agents.list()[0].state, State::Running);
        let delivered = meta(serde_json::json!({ "claudeCode": {
            "toolName": "SubagentHandback", "parentToolUseId": "launch",
            "toolResponse": { "success": true } }}));
        agents.tool(seen("h1", None, None, None, Some(&delivered)));
        let agent = &agents.list()[0];
        assert_eq!(agent.state, State::Finished);
        assert_eq!(agent.report.as_deref(), Some("## Findings\n\nNone."));
        assert_eq!(agent.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(agent.steps.len(), 3);
    }

    #[test]
    fn a_foreground_subagent_ends_with_its_launch() {
        let mut agents = Subagents::default();
        let input =
            serde_json::json!({ "description": "Map the planner", "subagent_type": "Explore" });
        agents.tool(seen(
            "f",
            Some("Agent"),
            Some(ToolCallStatus::Pending),
            Some(&input),
            None,
        ));
        let done = meta(serde_json::json!({ "claudeCode": { "toolResponse": {
            "status": "completed", "totalDurationMs": 74125, "totalTokens": 41774,
            "totalToolUseCount": 11, "handbackReport": { "text": "The map." }
        }}}));
        agents.tool(seen("f", None, None, None, Some(&done)));
        agents.tool(seen("f", None, Some(ToolCallStatus::Completed), None, None));
        let agent = &agents.list()[0];
        assert_eq!(agent.state, State::Finished);
        assert_eq!(agent.report.as_deref(), Some("The map."));
        assert_eq!(
            (agent.duration_ms, agent.tokens, agent.tool_uses),
            (Some(74125), Some(41774), Some(11))
        );
        // Interrupted: stopped, not failed.
        let interrupted =
            meta(serde_json::json!({ "claudeCode": { "nonExecutionKind": "interrupted" }}));
        agents.tool(seen(
            "g",
            Some("Agent"),
            Some(ToolCallStatus::InProgress),
            None,
            None,
        ));
        agents.tool(seen(
            "g",
            None,
            Some(ToolCallStatus::Failed),
            None,
            Some(&interrupted),
        ));
        assert_eq!(agents.list()[1].state, State::Stopped);
    }

    #[test]
    fn a_stop_after_the_turn_settled_reads_the_same_as_one_before() {
        // Live: the turn's end settles first, then the note says it was
        // stopped. Read back: the note comes while it still runs.
        let launch = |agents: &mut Subagents| {
            let input = serde_json::json!({ "run_in_background": true });
            agents.tool(seen(
                "b",
                Some("Agent"),
                Some(ToolCallStatus::Completed),
                Some(&input),
                None,
            ));
        };
        let mut live = Subagents::default();
        launch(&mut live);
        live.settle();
        live.stopped();
        let mut read = Subagents::default();
        launch(&mut read);
        read.stopped();
        read.settle();
        assert_eq!(live.list(), read.list());
        assert_eq!(live.list()[0].state, State::Stopped);
        // A turn that ended and was not stopped leaves it ended, whatever
        // the next turn does.
        let mut ended = Subagents::default();
        launch(&mut ended);
        ended.settle();
        ended.moved_on();
        ended.stopped();
        assert_eq!(ended.list()[0].state, State::Ended);
    }

    #[test]
    fn the_running_come_first_and_the_newest_before_the_older() {
        let mut agents = Subagents::default();
        for call in ["a", "b", "c"] {
            agents.tool(seen(
                call,
                Some("Agent"),
                Some(ToolCallStatus::InProgress),
                None,
                None,
            ));
        }
        agents.tool(seen("c", None, Some(ToolCallStatus::Completed), None, None));
        assert_eq!(agents.order(), vec![1, 0, 2]);
    }

    /// Under ACP v2 the bridge's `tasteSubagent` says what v1's
    /// `toolResponse` did, and how a background one ended, which v1 never
    /// said: the updates are the bridge's output for a live turn with a
    /// foreground subagent and a background one.
    #[test]
    fn a_subagent_under_v2_is_told_through_its_launch() {
        let mut agents = Subagents::default();
        let input = serde_json::json!({
            "description": "Count files",
            "subagent_type": "general-purpose",
            "prompt": "Count them.",
        });
        let facts = |facts: Value| {
            meta(serde_json::json!({
                "claudeCode": { "toolName": "Agent" },
                "tasteSubagent": facts,
            }))
        };
        let running = facts(serde_json::json!({
            "session": "c1", "state": "running", "model": "Haiku 5.5" }));
        agents.tool(seen(
            "L1",
            Some("Agent"),
            Some(ToolCallStatus::InProgress),
            Some(&input),
            Some(&running),
        ));
        assert_eq!(agents.list()[0].state, State::Running);
        assert_eq!(agents.list()[0].model.as_deref(), Some("Haiku 5.5"));
        let done = facts(serde_json::json!({
            "session": "c1", "state": "idle", "stopReason": "end_turn",
            "model": "Haiku 5.5", "lastMessage": "There are 3 files." }));
        agents.tool(seen(
            "L1",
            None,
            Some(ToolCallStatus::Completed),
            Some(&input),
            Some(&done),
        ));
        let agent = &agents.list()[0];
        assert_eq!(agent.state, State::Finished);
        assert_eq!(agent.result.as_deref(), Some("There are 3 files."));
        assert_eq!(agent.tokens, None, "v2 reports none");

        // A background one ends when the bridge says so, after its turn.
        let background = serde_json::json!({
            "description": "Read notes", "prompt": "Read it.", "run_in_background": true });
        let started = facts(serde_json::json!({ "session": "c2", "state": "running" }));
        agents.tool(seen(
            "L2",
            Some("Agent"),
            Some(ToolCallStatus::Completed),
            Some(&background),
            Some(&started),
        ));
        assert_eq!(agents.list()[1].state, State::Running);
        agents.settle();
        assert_eq!(agents.list()[1].state, State::Ended);
        let failed = facts(serde_json::json!({
            "session": "c2", "state": "idle", "stopReason": "error", "error": "it broke",
            "report": "Partial findings." }));
        agents.tool(seen("L2", None, None, None, Some(&failed)));
        let agent = &agents.list()[1];
        assert_eq!(agent.state, State::Failed);
        assert_eq!(agent.why.as_deref(), Some("it broke"));
        assert_eq!(agent.report.as_deref(), Some("Partial findings."));

        // A foreground one stopped is stopped, not failed.
        let slow = serde_json::json!({ "description": "Slow", "prompt": "Wait." });
        agents.tool(seen(
            "L3",
            Some("Agent"),
            Some(ToolCallStatus::InProgress),
            Some(&slow),
            None,
        ));
        let cancelled = facts(serde_json::json!({
            "session": "c3", "state": "idle", "stopReason": "cancelled" }));
        agents.tool(seen(
            "L3",
            None,
            Some(ToolCallStatus::Failed),
            None,
            Some(&cancelled),
        ));
        assert_eq!(agents.list()[2].state, State::Stopped);
    }

    /// A background subagent that hands nothing back, a fork say, ends when
    /// Claude Code says so, in a turn that goes on; the message that wakes
    /// it is another call's, and its second run ends the same way.
    #[test]
    fn a_background_subagent_that_hands_nothing_back_ends_when_it_does() {
        let mut agents = Subagents::default();
        let input = serde_json::json!({ "description": "Build quota usage views",
            "subagent_type": "fork", "prompt": "Build them." });
        agents.tool(seen(
            "L",
            Some("Agent"),
            Some(ToolCallStatus::Pending),
            Some(&input),
            None,
        ));
        let launched = meta(serde_json::json!({ "claudeCode": { "toolResponse": {
            "isAsync": true, "agentId": "a41" }}}));
        agents.tool(seen("L", None, None, None, Some(&launched)));
        agents.tool(seen("L", None, Some(ToolCallStatus::Completed), None, None));
        let mut say = |call: &str, facts: Value| {
            let facts = meta(serde_json::json!({ "tasteSubagent": facts }));
            agents.tool(seen(call, None, None, None, Some(&facts)));
            assert_eq!(agents.list().len(), 1);
            agents.list()[0].clone()
        };
        let agent = say(
            "L",
            serde_json::json!({ "session": "a41", "run": "r1", "state": "running" }),
        );
        assert_eq!(agent.state, State::Running);
        let ended = serde_json::json!({ "session": "a41", "run": "r1", "state": "idle",
            "stopReason": "end_turn", "lastMessage": "Committed.",
            "durationMs": 660000, "tokens": 41000, "toolUses": 57 });
        let agent = say("L", ended.clone());
        assert_eq!(agent.state, State::Finished);
        assert_eq!(agent.result.as_deref(), Some("Committed."));
        assert_eq!(
            (agent.duration_ms, agent.tokens, agent.tool_uses),
            (Some(660000), Some(41000), Some(57))
        );
        // Written to: at work again, and a late word of its first run is not
        // its second's.
        let woken = serde_json::json!({ "session": "a41", "run": "r2", "state": "running" });
        assert_eq!(say("message", woken).state, State::Running);
        assert_eq!(say("L", ended).state, State::Running);
        let stopped = serde_json::json!({ "session": "a41", "run": "r2", "state": "idle",
            "stopReason": "cancelled" });
        assert_eq!(say("message", stopped).state, State::Stopped);
        // Some other task's end is nothing of a subagent's.
        let shell = serde_json::json!({ "session": "b7", "state": "idle",
            "stopReason": "error", "error": "exit 1" });
        assert_eq!(say("bash", shell).state, State::Stopped);
    }

    #[test]
    fn durations_read_as_a_list_says_them() {
        assert_eq!(ran_for(42), "42s");
        assert_eq!(ran_for(185), "3m 05s");
        assert_eq!(ran_for(4320), "1h 12m");
    }
}
