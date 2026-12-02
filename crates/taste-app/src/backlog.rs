//! The backlog: one list for the work, and the one place the panes are
//! aimed from.
//!
//! `docs/spikes/issue-is-the-environment.md`: an environment is an issue in
//! progress, so the flank carries one list, not two. The first row is the
//! user's own checkout ("Personal"), pinned. Every other row is an issue, in
//! the order the user keeps them — and an issue that has been *started*
//! has an environment, which the row shows the way the Environments panel
//! used to: a traffic light for what the container is doing, a sparkline
//! for the last five minutes, an amber mark when its chat is waiting on
//! the user, an accent rail when it is flagged for review. Selecting such
//! a row aims the panes at it; the selection IS the aim, and the panel is
//! still the single namer of the selected environment.
//!
//! Rows sort by what they are: the ones with an environment first, then
//! the queue in the user's order, then the resolved ones. Reordering —
//! drag, or the row's own menu — is a gesture on the queue, so it moves a
//! row among its own kind and writes the store position of the neighbour
//! it landed against; a row's stored place among rows it is never drawn
//! beside is not something the user can see, so it is not something the
//! menu offers to change.
//!
//! A row is two lines: the title, and under it what the work is doing —
//! the environment's state line with its marks, or the queue's word and
//! an age — with the sparkline at the end spanning both. Under the list is
//! the panel's own intervention slot (`intervention.rs`), where New issue
//! opens the composer (`composer.rs`, the chat's own) — the first line the
//! title, the rest the body, the pill **Create** — where the row menu's
//! Edit opens a composer with the issue's text and a **Save** pill, and
//! where the console asks about an environment (rename, destroy, reject).
//! What happens to an issue that exists is done from the header — Start,
//! Stop, Delete act on the selected row — and from the row's menu.
//! Selecting a row with an environment aims the panes at it.
//!
//! Sizing: the list shows up to `VISIBLE_ROWS` and scrolls past that, and
//! grows a type-to-filter entry when it outgrows reading. In gadget mode
//! (`set_filling`) it fills the window instead, and a floating "back to
//! top" button appears once the list is scrolled more than a page — the
//! active rows are at the top, and that is where the eye wants to return.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::glib;
use taste_core::activity::{Activity, BUCKETS};
use taste_core::environment::EnvironmentId;
use taste_core::work::{work_state, Outcome, Runtime, WorkState};
use taste_core::Workspace;
use taste_devcontainer::SupervisorState;
use taste_git::{Issue, IssueMove, IssueState, NewAttachment};

use crate::fleet::{FleetRow, Light, ReviewMark};
use crate::hover::FullTextOnHover;
use crate::sparkline::Sparkline;

/// What the primary row is called. Not the workspace's name: the panel
/// answers "whose checkout is this", and the only honest answer for the
/// row that is not an issue is the user's.
pub const PRIMARY_TITLE: &str = "Personal";

/// Rows the list shows before it scrolls. Six two-line rows is the height
/// the two panels this replaced took together, and still a glance.
pub const VISIBLE_ROWS: i32 = 6;
/// The rows the list is owed when the window is short (`size_list`).
const MIN_ROWS: i32 = 2;

/// One row: the 40px two-line `.backlog-list > row` plus 2px of margin
/// either side.
const ROW_HEIGHT: i32 = 44;

const TICK: Duration = Duration::from_secs(1);

/// The name a fleet row goes by everywhere the user reads one: the primary
/// is "Personal", every other environment is its issue's title.
pub fn title_of(row: &FleetRow) -> String {
    if row.primary {
        PRIMARY_TITLE.to_string()
    } else {
        row.name.clone()
    }
}

/// The environment half of a row: present when an environment exists on
/// this machine for the issue (or for the primary row, always).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Live {
    pub env: EnvironmentId,
    /// Its environment runs in the project's cloud: the cloud Start then
    /// only starts it, and the plain one moves it here.
    pub cloud: bool,
    pub primary: bool,
    pub light: Light,
    pub busy: bool,
    pub awaits_user: bool,
    pub unpublished: bool,
    pub review: ReviewMark,
    /// The panes are aimed here. Drawn as the list's selection.
    pub current: bool,
    /// The fleet row's state line, for the tooltip.
    pub detail: String,
    /// The publish ledger: commits this clone has that the user's checkout
    /// has never seen, and the branches it has handed over. Empty when
    /// there is neither — "0 unpublished" would be a permanent statement
    /// about the absence of news.
    pub publish: String,
    /// What this environment has spent through the IDE's auth proxy, or
    /// empty. Tooltip-only for the same reason: the chat pane's
    /// Utilization face is the surface that is *about* what things cost.
    pub spend: String,
    /// The issue this environment has claimed, when the row is not that
    /// issue itself. Only the primary can be in that position — every
    /// other row IS its claim — and it is where the coordinator's work
    /// shows up.
    pub working_on: Option<String>,
}

/// The publish ledger for one environment, as the row's tooltip says it.
///
/// It used to be a column on the console's environment tab, holding the
/// right edge of a "work" line under the container's state. That tab is
/// gone; this is a fact about the row, and a hover is the right distance
/// for it — two counts permanently in a two-line row would crowd out the
/// state they qualify.
pub fn publish_line(row: &FleetRow) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(facts) = &row.git {
        if facts.unpublished > 0 {
            parts.push(format!("{} unpublished", facts.unpublished));
        }
    }
    if row.published > 0 {
        parts.push(format!("↑{} published", row.published));
    }
    parts.join(" · ")
}

/// What the row is, for sorting and for what gestures it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    /// The user's own checkout: one row, first, never moved.
    Primary,
    /// An issue with an environment here.
    Live,
    /// An open issue with no environment here: queued, or started on a
    /// machine that is not this one. The reorderable band.
    Open,
    /// Completed or declined.
    Resolved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The issue's id, or the primary environment's.
    pub id: String,
    pub title: String,
    pub work: WorkState,
    /// Who started it, as the store records it — an identity, not an
    /// environment, since the environment is the row itself.
    pub started_by: Option<String>,
    pub updated: i64,
    pub note: Option<String>,
    pub live: Option<Live>,
    /// The launch has not read its environments back yet, so a missing one
    /// may only not be back yet: said so, rather than that there is none.
    pub restoring: bool,
    /// Body and comments, for the query; never drawn.
    pub haystack: String,
    /// Triaged and meant to happen — the step between filed and started
    /// ([`Stage::Approved`]).
    ///
    /// A label on the issue rather than a new field: labels are already in
    /// the git ref, already synced between machines, and already the place
    /// a decision about an issue is written down.
    pub approved: bool,
    /// Whether the row is an issue. The primary is not, and neither is an
    /// environment made without one (`e-…`, the backlog's New
    /// environment): both are environments the panel lists beside the
    /// queue, with an environment's actions and none of an issue's.
    pub issue: bool,
}

impl Row {
    pub fn group(&self) -> Group {
        match &self.live {
            Some(live) if live.primary => Group::Primary,
            Some(_) => Group::Live,
            None if self.work.is_resolved() => Group::Resolved,
            None => Group::Open,
        }
    }

    pub fn is_issue(&self) -> bool {
        self.issue
    }

    /// Only the queue is reordered: an environment's place is its state's,
    /// and history keeps the order it happened in.
    pub fn reorderable(&self) -> bool {
        self.group() == Group::Open
    }

    /// Two lines, and never more (David, 2026-09-16: "Way too verbose.
    /// Make it two lines at most"): who this is, then how it is doing —
    /// the state with its qualifiers after it, dot-separated, each a few
    /// words. What the mode means for writes went (the row's own caption
    /// names the mode, and the write policy explains it to the one who
    /// asks), and so did the sentence forms: a hover is a glance, not a
    /// paragraph.
    pub fn tooltip(&self) -> String {
        let Some(live) = &self.live else {
            let second = match self.started_by.as_deref() {
                Some(who) if !self.work.is_resolved() && self.restoring => {
                    format!("started by {who} · its environment is being brought back")
                }
                Some(who) if !self.work.is_resolved() => {
                    format!("started by {who} · no environment for it on this machine")
                }
                _ => format!(
                    "last changed {}",
                    crate::filetree::relative_age(self.updated)
                ),
            };
            return format!("{} — {}\n{second}", self.id, self.title);
        };
        let first = if live.primary {
            format!("{PRIMARY_TITLE} — your own checkout")
        } else {
            format!("{} — {}", self.id, self.title)
        };
        let mut parts: Vec<String> = vec![live.detail.clone()];
        if let Some(claim) = &live.working_on {
            parts.push(format!("working on {claim}"));
        }
        if live.awaits_user {
            parts.push("waiting for an answer from you".into());
        } else if live.busy {
            parts.push("its chat is working".into());
        }
        match live.review {
            ReviewMark::Flagged => parts.push("done, waiting for your review".into()),
            ReviewMark::Settled => parts.push("ruled on — safe to destroy".into()),
            ReviewMark::Stalled => {
                parts.push("unpublished commits — check before destroying".into())
            }
            ReviewMark::None => {}
        }
        if !live.publish.is_empty() {
            parts.push(live.publish.clone());
        }
        if !live.spend.is_empty() {
            parts.push(live.spend.clone());
        }
        if !live.primary {
            parts.push(format!(
                "changed {}",
                crate::filetree::relative_age(self.updated)
            ));
        }
        format!("{first}\n{}", parts.join(" · "))
    }

    /// The row's second line: what the work is doing, in a few words.
    pub fn caption(&self) -> String {
        match &self.live {
            Some(live) if live.primary => live.detail.clone(),
            Some(live) => live.detail.clone(),
            None => {
                let age = crate::filetree::relative_age(self.updated);
                match self.work {
                    WorkState::Queued => format!("queued · {age}"),
                    WorkState::Completed => format!("completed · {age}"),
                    WorkState::Declined => match &self.note {
                        Some(note) => format!("declined — {note}"),
                        None => format!("declined · {age}"),
                    },
                    _ if self.restoring => "started · being brought back".to_string(),
                    _ => match self.started_by.as_deref() {
                        Some(who) => format!("started by {who} · not on this machine"),
                        None => "started · not on this machine".to_string(),
                    },
                }
            }
        }
    }

    /// The glyph's tooltip, on rows that have a glyph rather than a light.
    pub fn state_tooltip(&self) -> String {
        match self.work {
            WorkState::Queued => "Queued — written down, and nobody has started it.".to_string(),
            WorkState::Completed => "Completed — its work is merged.".to_string(),
            WorkState::Declined => match &self.note {
                Some(note) => format!("Declined — {note}"),
                None => "Declined — it will not be done. The record stays.".to_string(),
            },
            _ => match self.started_by.as_deref() {
                Some(who) => {
                    format!("Started by {who} — this machine has no environment for it.")
                }
                None => "Started — this machine has no environment for it.".to_string(),
            },
        }
    }
}

fn decline_note(issue: &Issue) -> Option<String> {
    let note = issue
        .comments
        .iter()
        .rev()
        .find_map(|comment| comment.body.trim().strip_prefix("Declined:"))?
        .lines()
        .next()?
        .trim();
    (!note.is_empty()).then(|| note.to_string())
}

/// The runtime half of `work_state`, read off the fleet row the way the
/// light is: the supervisor says up, building, broken or off, and the
/// chat says whether "up" is stopped on a person.
fn runtime_of(row: &FleetRow) -> Runtime {
    match row.state {
        SupervisorState::Building
        | SupervisorState::Starting
        | SupervisorState::Preparing { .. } => Runtime::Starting,
        SupervisorState::Running { .. } => Runtime::Running {
            waiting: row.awaits_user() || row.pending_rebuild,
        },
        SupervisorState::Failed { .. } => Runtime::Failed,
        SupervisorState::NoConfig | SupervisorState::ConfigDetected | SupervisorState::Stopped => {
            Runtime::Off
        }
    }
}

fn is_current(env: &EnvironmentId, current: Option<&EnvironmentId>) -> bool {
    match current {
        Some(current) => env == current,
        None => env.is_primary(),
    }
}

/// The rows a shift-click spans: every id from `from` to `to` inclusive,
/// in the order the list shows them, whichever comes first. `None` when
/// either is not listed — the anchor scrolled out under a filter, say —
/// and the click then checks its one row.
fn shift_range<'a>(ids: &'a [String], from: &str, to: &str) -> Option<&'a [String]> {
    let a = ids.iter().position(|id| id == from)?;
    let b = ids.iter().position(|id| id == to)?;
    Some(&ids[a.min(b)..=a.max(b)])
}

/// Whether a Start for `host` would do anything to `row`: a queued issue
/// with no environment is made one there; an issue whose environment is
/// on the other kind of VM is moved there; one that is stopped where it
/// is is started. Never the primary, which is the folder you opened and
/// stays on this machine.
fn can_start(row: &Row, host: taste_core::environment::Host) -> bool {
    match &row.live {
        None => row.work == WorkState::Queued,
        Some(live) if live.primary => false,
        Some(live) => {
            let elsewhere = live.cloud != (host == taste_core::environment::Host::Cloud);
            let running = matches!(live.light, Light::Green | Light::Amber);
            elsewhere || !running
        }
    }
}

fn live_of(row: &FleetRow, current: Option<&EnvironmentId>) -> Live {
    Live {
        env: row.env.clone(),
        cloud: row.cloud,
        primary: row.primary,
        light: row.light(),
        busy: row.chat.as_ref().is_some_and(|chat| chat.busy),
        awaits_user: row.awaits_user(),
        unpublished: row.has_unpublished_work(),
        review: row.review_mark(),
        current: is_current(&row.env, current),
        detail: row.state_text(),
        working_on: row.primary.then(|| row.working_on_text()).flatten(),
        publish: publish_line(row),
        spend: if row.spend.is_zero() {
            String::new()
        } else {
            row.spend_text()
        },
    }
}

/// The primary row, from the fleet when it has been assembled and from
/// nothing when it has not: a panel with no fleet yet still has a first
/// row, and it says so rather than pretending to a state.
fn primary_row(fleet: &[FleetRow], current: Option<&EnvironmentId>) -> Row {
    let live = match fleet.iter().find(|row| row.primary) {
        Some(row) => live_of(row, current),
        None => {
            let env = EnvironmentId::primary();
            Live {
                cloud: false,
                current: is_current(&env, current),
                env,
                primary: true,
                light: Light::Unknown,
                busy: false,
                awaits_user: false,
                unpublished: false,
                review: ReviewMark::None,
                detail: "state not known yet".to_string(),
                working_on: None,
                publish: String::new(),
                spend: String::new(),
            }
        }
    };
    Row {
        id: live.env.to_string(),
        title: PRIMARY_TITLE.to_string(),
        work: WorkState::Working,
        started_by: None,
        updated: 0,
        note: None,
        live: Some(live),
        restoring: false,
        haystack: String::new(),
        // The user's own checkout is not an issue and was never triaged.
        approved: false,
        issue: false,
    }
}

/// The list: the primary row, then the issues by group, each group in the
/// order the store keeps. One issue, one environment — the fleet row whose
/// id is the issue's is that issue's environment, by construction.
pub fn rows(issues: &[Issue], fleet: &[FleetRow], current: Option<&EnvironmentId>) -> Vec<Row> {
    let mut out = vec![primary_row(fleet, current)];
    let mut issues: Vec<Row> = issues
        .iter()
        .map(|issue| {
            let env = fleet
                .iter()
                .find(|row| !row.primary && row.env.as_str() == issue.id);
            let outcome = match issue.state() {
                IssueState::Completed => Outcome::Completed,
                IssueState::Declined => Outcome::Declined,
                IssueState::Queued | IssueState::Started => Outcome::Open,
            };
            let (runtime, review) = match env {
                Some(row) => (runtime_of(row), row.review),
                None => (Runtime::Absent, taste_core::ReviewState::Working),
            };
            Row {
                id: issue.id.clone(),
                title: issue.title.clone(),
                work: work_state(outcome, issue.started_by.is_some(), runtime, review),
                started_by: issue.started_by.clone(),
                updated: issue.updated,
                note: decline_note(issue),
                live: env.map(|row| live_of(row, current)),
                restoring: false,
                haystack: {
                    let mut text = issue.body.clone();
                    for comment in &issue.comments {
                        text.push('\n');
                        text.push_str(&comment.body);
                    }
                    text
                },
                approved: issue
                    .labels
                    .iter()
                    .any(|label| label.eq_ignore_ascii_case(APPROVED_LABEL)),
                issue: true,
            }
        })
        .collect();
    // Environments with no issue of theirs — made with New environment or
    // `environment_create`, or left from before issues were environments —
    // are rows too, under the name they were given, or the panel would be
    // the one place they could not be found.
    let issueless: Vec<&FleetRow> = fleet
        .iter()
        .filter(|row| !row.primary && !issues.iter().any(|issue| issue.id == row.env.as_str()))
        .collect();
    for row in issueless {
        issues.push(Row {
            id: row.env.to_string(),
            title: row.name.clone(),
            work: work_state(Outcome::Open, true, runtime_of(row), row.review),
            started_by: None,
            updated: 0,
            note: None,
            live: Some(live_of(row, current)),
            restoring: false,
            haystack: String::new(),
            approved: false,
            issue: false,
        });
    }
    // Stable: within a group the store's order is the order.
    issues.sort_by_key(Row::group);
    out.extend(issues);
    out
}

/// The glyph for a row with no environment here: an empty box for the
/// queue, a ticked one for done, a struck one for declined — and a mixed
/// box for "started, but not here", which is the one state the light
/// cannot show because there is no container to read it from.
/// What the intervention bar acts on, as a rule with no widgets in it.
///
/// Checks win over the selection whenever there are any: checking is the
/// deliberate act, while the selection moves whenever the user looks at a
/// row — so an intervention aimed at "whatever I last clicked" while three
/// rows sit checked would be a surprise. With nothing checked it is the
/// selected row, and with neither it is nothing at all, which is what
/// hides the bar (David, 2026-09-09).
///
/// Checks are matched against the rows on screen, so one left on a row a
/// filter has since hidden simply stops counting rather than acting
/// invisibly.
fn targets_of(
    rows: &[Row],
    checked: &std::collections::HashSet<String>,
    selected: Option<&str>,
) -> Vec<String> {
    let marked: Vec<String> = rows
        .iter()
        .filter(|row| checked.contains(&row.id))
        .map(|row| row.id.clone())
        .collect();
    if !marked.is_empty() {
        return marked;
    }
    selected
        .filter(|id| rows.iter().any(|row| row.id == *id))
        .map(|id| vec![id.to_string()])
        .unwrap_or_default()
}

/// Where a piece of work has got to, as one line of a pipeline.
///
/// The happy path is New → Approved → Starting → Working → Review →
/// Finished, with Declined the one offramp (David, 2026-09-09). Rejecting
/// a branch at review is deliberately NOT a transition: "retracted at
/// review just leaves an item in review … if I want to revise it or
/// request changes, I'll just ask for that" — asking is a conversation,
/// not a state.
///
/// **A stage is a position, never a condition.** Whether the container is
/// healthy and whether the agent is stuck on the user are two separate
/// axes ([`Standing`]), because they are true or false at almost any
/// stage. The old `WorkState` mixed all three into one enum, which is why
/// `Waiting`, `Failed` and `Stopped` sat in a list beside `Review` as
/// though they were somewhere the work had got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Filed, and nobody has decided anything about it yet.
    New,
    /// Triaged and meant to happen, with no environment yet.
    Approved,
    /// Its environment is coming up.
    Starting,
    /// An agent is working in it.
    Working,
    /// The agent says it is done; the branch is the user's to judge.
    Review,
    /// Merged, and so verified — this project has no "done but not in".
    Finished,
    /// Decided against.
    Declined,
}

impl Stage {
    /// One glyph each, distinct at 13px, and **none of them a checkbox**.
    ///
    /// That last part is not a preference. This glyph lives in the slot
    /// that becomes a real checkbox on hover, so a stage drawn as a ticked
    /// box is indistinguishable from a row somebody checked — which is
    /// exactly what `checkbox-checked-symbolic` for Finished looked like
    /// on screen (David, 2026-09-09: "why are checkboxes showing here?
    /// none of the conditions I stated are true"). The tick moved to
    /// Finished, where a bare tick plainly means done, and Approved took
    /// the arrow: cleared to proceed, not yet gone.
    pub fn icon(self) -> &'static str {
        match self {
            Stage::New => "mail-unread-symbolic",
            Stage::Approved => "go-next-symbolic",
            Stage::Starting => "content-loading-symbolic",
            Stage::Working => "system-run-symbolic",
            Stage::Review => "view-reveal-symbolic",
            Stage::Finished => "object-select-symbolic",
            Stage::Declined => "action-unavailable-symbolic",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Stage::New => "new",
            Stage::Approved => "approved",
            Stage::Starting => "starting",
            Stage::Working => "working",
            Stage::Review => "review",
            Stage::Finished => "finished",
            Stage::Declined => "declined",
        }
    }

    /// Nothing more happens on its own.
    fn settled(self) -> bool {
        matches!(self, Stage::Finished | Stage::Declined)
    }

    /// Drawn dim: nothing has been decided yet, or nothing more will
    /// happen. The stages in between are live work and stand at full
    /// weight.
    ///
    /// Keyed on the STAGE, which the glyph is: this used to read the old
    /// `WorkState`, so a row that reached `New` by way of `Stopped` came
    /// out at full weight beside a `Queued` one that was dimmed — the same
    /// stage, the same glyph, two different renderings.
    fn dim(self) -> bool {
        matches!(self, Stage::New | Stage::Finished | Stage::Declined)
    }
}

/// The status filter over the list: the same linked toggle row the file
/// tree filters files by git status with (David, 2026-09-16: "a filter
/// set at the top of the backlog listing that lets me filter by status.
/// Use the same widget as the filter for files by git status").
///
/// Five buckets rather than one per [`Stage`], because the flank is
/// 335px wide and the counts ride on the buttons — six did not fit.
/// After All comes Active, everything not finished or declined (David,
/// 2026-09-16: "The active filter should show anything not completed or
/// declined"); then the two slices of it worth reaching for on their
/// own — what is live (starting and working) and what waits on the user
/// (review) — and Done, which is finished and declined together (the
/// rows themselves still tell those apart). The queue is Active with
/// nothing live or in review, and sorts first there. The primary row and
/// the row the panes are aimed at are never filtered out, for the reason
/// the search never hides them: home stays put whatever the question is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusFilter {
    #[default]
    All,
    Active,
    Live,
    Review,
    Done,
}

impl StatusFilter {
    pub const ALL: [StatusFilter; 5] = [
        StatusFilter::All,
        StatusFilter::Active,
        StatusFilter::Live,
        StatusFilter::Review,
        StatusFilter::Done,
    ];

    pub fn label(self) -> &'static str {
        match self {
            StatusFilter::All => "All",
            StatusFilter::Active => "Active",
            StatusFilter::Live => "Live",
            StatusFilter::Review => "Review",
            StatusFilter::Done => "Done",
        }
    }

    pub fn tooltip(self) -> &'static str {
        match self {
            StatusFilter::All => "Every issue",
            StatusFilter::Active => "Everything not finished or declined",
            StatusFilter::Live => "An environment is starting or an agent is working",
            StatusFilter::Review => "The agent says it is done — waiting on your review",
            StatusFilter::Done => "Finished or declined",
        }
    }

    pub fn admits(self, stage: Stage) -> bool {
        match self {
            StatusFilter::All => true,
            StatusFilter::Active => !stage.settled(),
            StatusFilter::Live => matches!(stage, Stage::Starting | Stage::Working),
            StatusFilter::Review => stage == Stage::Review,
            StatusFilter::Done => stage.settled(),
        }
    }
}

/// How many issues each filter would show, in [`StatusFilter::ALL`]'s
/// order — the counts on the buttons. The primary row is not an issue and
/// is not counted. Given the rows the LIST is about to draw from, not the
/// backlog whole: under a search, the rows the query drops are not
/// counted either, or "All 32" sits over a list of two (David,
/// 2026-09-16: "The counts look correct, but the list isn't showing them
/// when selected").
pub fn filter_counts<'a>(rows: impl IntoIterator<Item = &'a Row>) -> [usize; 5] {
    let mut counts = [0usize; 5];
    for row in rows.into_iter().filter(|row| row.is_issue()) {
        let stage = standing_of(row, row.approved).stage;
        for (slot, filter) in counts.iter_mut().zip(StatusFilter::ALL) {
            if filter.admits(stage) {
                *slot += 1;
            }
        }
    }
    counts
}

/// A row's whole standing: where it is, and the two things that can be
/// true of it anywhere along the way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Standing {
    pub stage: Stage,
    /// The agent is stopped on the user — a permission question, a sign-in,
    /// something it cannot answer itself. Badged at the icon's upper right.
    pub attention: bool,
    /// The container's health, badged at the lower right — and **absent**
    /// when there is nothing to report: an environment that was
    /// deliberately stopped, or that has never been started, is not
    /// unhealthy (David, 2026-09-09: "don't show any health indicator if
    /// the environment is intentionally stopped (or has never been
    /// started)").
    pub health: Option<Light>,
}

/// Read a row's standing off the facts it already carries.
///
/// `approved` comes from the issue's labels, which is where a decision
/// that survives a restart can live without a schema change.
pub fn standing_of(row: &Row, approved: bool) -> Standing {
    let stage = match row.work {
        WorkState::Completed => Stage::Finished,
        WorkState::Declined => Stage::Declined,
        WorkState::Review => Stage::Review,
        WorkState::Starting => Stage::Starting,
        // Working, Waiting and Failed are all "an agent has this": the
        // last two say something about its condition, not its position.
        WorkState::Working | WorkState::Waiting | WorkState::Failed => Stage::Working,
        // Stopped with an environment is work in progress that is not
        // running — and so is an issue somebody started on ANOTHER
        // machine, which has no environment here but is certainly not
        // new: `started_by` is the only thing that says so.
        WorkState::Stopped | WorkState::Queued
            if row.live.is_some() || row.started_by.is_some() =>
        {
            Stage::Working
        }
        WorkState::Queued | WorkState::Stopped if approved => Stage::Approved,
        WorkState::Queued | WorkState::Stopped => Stage::New,
    };
    let attention = matches!(row.work, WorkState::Waiting);
    // Health is the container's, so a row with no container has none —
    // and a settled row is not reporting on a container either.
    let health = row
        .live
        .as_ref()
        .filter(|_| !stage.settled())
        .and_then(|live| match live.light {
            // Off is "stopped, or never configured" — the intended state
            // of a finished environment, and no kind of health report.
            // Unknown is the fleet not having said yet, which is also not
            // a claim about health.
            Light::Off | Light::Unknown => None,
            light => Some(light),
        });
    Standing {
        stage,
        attention,
        health,
    }
}

/// The label that says an issue has been triaged and is meant to happen.
pub const APPROVED_LABEL: &str = "approved";

fn state_classes(stage: Stage) -> Vec<&'static str> {
    if stage.dim() {
        vec!["backlog-state", "dim-label"]
    } else {
        vec!["backlog-state"]
    }
}

/// The one query, over what the row shows and what its issue holds: title,
/// id, body and comments. The primary row always matches — it is the way
/// home, and a filter that hid it would strand the user in a clone.
/// Does this row carry the word?
///
/// Every row, the primary included. It used to answer `true` for the
/// primary without looking, which kept it on screen but also meant
/// searching "personal" found nothing — the row is called Personal and the
/// word is right there (David, 2026-09-08: "if I search for 'personal',
/// then the personal environment should be a match"). Staying on screen is
/// a separate question, and it is asked at the one place that filters.
pub fn row_matches(row: &Row, query: &crate::search::Query) -> bool {
    if query.is_empty() {
        return true;
    }
    query.matches(&row.title) || query.matches(&row.id) || query.matches(&row.haystack)
}

/// How many times the word is in the issue's own text — the bare pill's
/// number. Zero for the primary row, which is not an issue.
pub fn row_hits(row: &Row, query: &crate::search::Query) -> usize {
    if query.is_empty() {
        return 0;
    }
    query.ranges(&row.title).len() + query.ranges(&row.id).len() + query.ranges(&row.haystack).len()
}

/// Where a menu move lands in the *store*: the position of the neighbour
/// the row would pass in its own displayed group. `None` when there is no
/// such neighbour, which is also when the menu item is disabled.
pub fn move_target(
    shown: &[Row],
    stored: &[Issue],
    id: &str,
    direction: IssueMove,
) -> Option<usize> {
    let group = shown.iter().find(|row| row.id == id)?.group();
    let band: Vec<&str> = shown
        .iter()
        .filter(|row| row.reorderable() && row.group() == group)
        .map(|row| row.id.as_str())
        .collect();
    let at = band.iter().position(|row| *row == id)?;
    let neighbour = match direction {
        IssueMove::Up => at.checked_sub(1)?,
        IssueMove::Down => (at + 1 < band.len()).then_some(at + 1)?,
        IssueMove::Top => 0,
        IssueMove::Bottom => band.len() - 1,
    };
    if neighbour == at {
        return None;
    }
    stored.iter().position(|issue| issue.id == band[neighbour])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moves {
    pub up: bool,
    pub down: bool,
    pub top: bool,
    pub bottom: bool,
}

pub fn moves(index: usize, len: usize) -> Moves {
    let first = index == 0;
    let last = index + 1 >= len;
    Moves {
        up: !first,
        top: !first,
        down: !last,
        bottom: !last,
    }
}

pub fn drop_index(from: usize, onto: usize, below: bool) -> Option<usize> {
    let insert_at = if below { onto + 1 } else { onto };
    let to = if from < insert_at {
        insert_at.saturating_sub(1)
    } else {
        insert_at
    };
    (to != from).then_some(to)
}

/// The composer's convention, the commit box's: the first line is the
/// title, what follows (blank lines dropped at the seam) is the body.
pub fn split_issue_text(text: &str) -> Option<(String, String)> {
    let mut lines = text.lines();
    let title = lines
        .find(|line| !line.trim().is_empty())?
        .trim()
        .to_string();
    let rest: Vec<&str> = lines.collect();
    let body = rest.join("\n").trim().to_string();
    Some((title, body))
}

pub type RefreshHook = Box<dyn Fn()>;
pub type ToastHook = Box<dyn Fn(String)>;
pub type SelectHook = Box<dyn Fn(EnvironmentId)>;

/// What the composer hands out when its primary action is Start: enough
/// for the window to make the issue's environment and brief its chat.
#[derive(Debug, Clone)]
pub struct StartedIssue {
    pub id: String,
    pub title: String,
    pub body: String,
    /// Where it is to run: this machine's pool, or the project's cloud —
    /// which of the two Start buttons was pressed. An issue whose
    /// environment is on the other is moved there.
    pub host: taste_core::environment::Host,
}
type StartHook = Box<dyn Fn(StartedIssue)>;
type StartEnvironmentHook = Box<dyn Fn(EnvironmentId, taste_core::environment::Host)>;
type NewEnvironmentHook = Box<dyn Fn(String)>;
/// A write waiting its turn: it starts itself when called.
type QueuedWrite = Box<dyn FnOnce(&Rc<BacklogPanel>)>;

/// One built row, kept so the tick can redraw its sparkline and the
/// probe can find it by id.
struct Listed {
    id: String,
    /// Whether its row takes drags: a kept row keeps the controllers it
    /// was built with, so a row is kept only where this is unchanged.
    reorderable: bool,
    /// The issue this row is, or `None` for the primary row.
    issue: Option<String>,
    env: Option<EnvironmentId>,
    widget: gtk::ListBoxRow,
    sparkline: Option<Sparkline>,
}

pub struct BacklogPanel {
    pub widget: gtk::Box,
    /// The one query (search.rs) as last broadcast, and how many hits sit
    /// inside each issue's environment — its chat, its terminals — which
    /// keep a row that did not match itself (reachability).
    query: RefCell<crate::search::Query>,
    /// The search box, for the backlog's count on its lozenge.
    search: RefCell<Option<std::rc::Weak<crate::search::Search>>>,
    inner_hits: RefCell<HashMap<String, usize>>,
    searching: gtk::LevelBar,
    /// The guest image's progress, in the header while it is under way.
    guest_fetch_box: gtk::Box,
    guest_fetch: gtk::LevelBar,
    /// The last reading, for the rate: when it arrived and how far along.
    guest_fetch_last: RefCell<Option<(std::time::Instant, taste_core::GuestImageFetch, f64)>>,
    /// The freshen timer while the indicator is up: the window's hook
    /// re-reads the disk once a second, so a download the registry stopped
    /// reporting — another window's, a stall — still moves or is seen
    /// not to.
    guest_fetch_timer: RefCell<Option<glib::SourceId>>,
    on_freshen_guest_image: RefCell<Option<Rc<dyn Fn()>>>,
    scroller: gtk::ScrolledWindow,
    list: gtk::ListBox,
    /// Who opens the universal composer on the backlog (compose.rs): the
    /// The ghost row at the list's foot.
    on_compose: RefCell<Option<Rc<dyn Fn()>>>,
    /// An issue just filed, to be shown the moment the queue comes back
    /// with it ([`BacklogPanel::reveal`]).
    reveal_next: RefCell<Option<String>>,
    /// The panel's intervention slot, under the list: the composer for a
    /// new issue, the editor for an existing one, the console's questions
    /// about an environment (David, 2026-09-06: "For adding a new/editing
    /// an existing backlog issue, it should pop up at the bottom of the
    /// backlog").
    slot: Rc<crate::intervention::Panel>,
    /// The count banner (results.rs, title-only) under the list: how many
    /// rows and inner hits answered the query, zero included, so the panel
    /// is seen to have answered.
    results: Rc<crate::results::ResultsPanel>,
    /// How many rows the list holds, for `size_list`.
    list_rows: Cell<i32>,
    /// The rows checked for intervention, by [`Row::id`].
    ///
    /// Checking is a second way to say what an action is FOR, beside the
    /// selection: the selection aims the panes and opens the composer, so
    /// it can only ever mean one row, and an intervention that wants three
    /// environments needs somewhere else to say so.
    checked: RefCell<std::collections::HashSet<String>>,
    /// The bottom-anchored bar the interventions live on: the same card
    /// component the files' bulk ops use, in its bar shape.
    intervention_bar: Rc<crate::intervention::Panel>,
    /// Every row's status/checkbox slot, rebuilt with the rows.
    ///
    /// Held so that checking ONE row can show the boxes on all of them:
    /// once the list is in a checking mood it says so everywhere, or the
    /// unchecked rows read as unavailable (David, 2026-09-09: "when one
    /// env/issue is checked, the whole set switches to showing the check
    /// boxes, whether checked or not").
    check_slots: RefCell<Vec<gtk::Stack>>,
    /// The row whose box was last checked or unchecked: where a
    /// shift-click's range starts.
    check_anchor: RefCell<Option<String>>,
    /// Shift was held on the press that is about to toggle a box — a
    /// toggle carries no modifiers, so the box's own click says so first.
    shift_toggle: Cell<bool>,
    start_button: gtk::Button,
    /// Start, in the project's cloud: the play glyph with a cloud badge.
    cloud_start_button: gtk::Button,
    stop_button: gtk::Button,
    rebuild_button: gtk::Button,
    /// The two irreversible ones, held to confirm (`holdbutton.rs`): the
    /// slashed container removes the selected issue's environment, the
    /// trash deletes the selected issue. Two buttons, because they were one
    /// — a trash that destroyed an environment when the issue had one and
    /// deleted the issue when it had not — and one glyph for two
    /// irreversible things is a guess the user has to make (David,
    /// 2026-09-16: "Split trash into env removal and issue deletion").
    destroy_button: Rc<crate::holdbutton::HoldButton>,
    delete_button: Rc<crate::holdbutton::HoldButton>,
    workspace: Workspace,
    root: std::path::PathBuf,
    activity: Activity,
    issues: RefCell<Vec<Issue>>,
    fleet: RefCell<Vec<FleetRow>>,
    /// Whether this launch has read its environments back from disk yet:
    /// before it has, an issue's environment missing from the fleet may only
    /// not be back yet.
    restored: Cell<bool>,
    current: RefCell<Option<EnvironmentId>>,
    shown: RefCell<Vec<Row>>,
    listed: RefCell<Vec<Listed>>,
    open_menu: RefCell<Option<glib::WeakRef<gtk::Popover>>>,
    writing: Cell<bool>,
    /// Writes asked for while one was in flight, run in order as each
    /// finishes ([`Self::write_then`]).
    queued_writes: RefCell<std::collections::VecDeque<QueuedWrite>>,
    selecting: Cell<bool>,
    filling: Cell<bool>,
    /// A render asked for while a row's menu was open. The list is not
    /// rebuilt under a menu — the menu is parented to a row, and the row
    /// the user is looking at must not move — so it waits for the close.
    render_deferred: Cell<bool>,
    probe_activity: RefCell<BTreeMap<EnvironmentId, [u16; BUCKETS]>>,
    on_refresh: RefCell<Option<RefreshHook>>,
    on_toast: RefCell<Option<ToastHook>>,
    on_start: RefCell<Option<StartHook>>,
    /// Start, on an environment with no issue: started where it is, or
    /// moved to the host asked for.
    on_start_environment: RefCell<Option<StartEnvironmentHook>>,
    /// The header's New environment, with the name the user gave it.
    on_new_environment: RefCell<Option<NewEnvironmentHook>>,
    on_select: RefCell<Option<SelectHook>>,
    on_stop: RefCell<Option<SelectHook>>,
    on_rebuild: RefCell<Option<SelectHook>>,
    /// The row menu's three environment items. They act on the row's own
    /// environment rather than on the selection, because a context menu is
    /// summoned on a row and must never act on a different one.
    on_rename: RefCell<Option<SelectHook>>,
    on_nuke: RefCell<Option<SelectHook>>,
    on_open_review: RefCell<Option<SelectHook>>,
    /// The header's Refresh: re-read every environment's branches,
    /// published work, podman resources and disk footprint.
    on_refresh_environments: RefCell<Option<RefreshHook>>,
    on_destroy: RefCell<Option<SelectHook>>,
    on_tick: RefCell<Option<RefreshHook>>,
    /// A click on the row the panes already aim at, while it has hits
    /// inside: step through them (David, 2026-09-06).
    on_step_hits: RefCell<Option<SelectHook>>,
    /// The status filter in force, and its toggles, whose labels carry
    /// the counts (`filter_counts`) and are rewritten with the rows.
    status_filter: Cell<StatusFilter>,
    filter_toggles: Vec<gtk::ToggleButton>,
}

/// The glyph every backlog surface wears: the flank's section header, the
/// composer's Backlog destination, the search lozenge.
pub const BACKLOG_ICON: &str = "view-list-ordered-symbolic";

impl BacklogPanel {
    pub fn new(root: std::path::PathBuf, activity: Activity, workspace: &Workspace) -> Rc<Self> {
        // The flank's section header — arrow, glyph, title — the same row
        // Logs and Ports wear (`filetree::section_header`); the count and
        // the actions follow on it.
        // Named for both of what it lists: the issues, and the environments
        // working them, the user's own among them (David, 2026-09-23).
        let header = crate::filetree::section_header(BACKLOG_ICON, "Backlog + Environments");
        // No count on the header any more: the status filter's toggles
        // carry the numbers, as the file tree's do (David, 2026-09-16: "the
        // filter toggles can show the counts. We should no longer need the
        // existing count text"). What is left of its slot is the room that
        // keeps the actions at the header's right.
        let spacer = gtk::Box::builder().hexpand(true).build();
        // The actions on the selected row, at the header's right: Start a
        // queued issue, Stop a running environment, Delete an issue (or
        // destroy its environment, which is the console's intervention).
        // The glyph at the held buttons' size and colour — sixteen pixels,
        // the theme's foreground, the same as `HoldButton` draws — so the
        // bar's five buttons are one set, as the Resources view's VM row
        // is (David, 2026-09-21: "keep other instances of these UI
        // controls consistent"). They were fourteen and dimmed, which was
        // right for a glyph tucked into a header line and wrong beside a
        // full-strength trash.
        let action = |icon: &str, tip: &str| {
            gtk::Button::builder()
                .child(&gtk::Image::builder().icon_name(icon).pixel_size(16).build())
                .css_classes(["flat", "circular", "backlog-new"])
                .tooltip_text(tip)
                .sensitive(false)
                .build()
        };
        let start_button = action(
            "media-playback-start-symbolic",
            "Start the selected issue on this machine: a fresh clone of the checkout, and \
             a chat given the issue as its first prompt. One running in the cloud moves \
             here, conversation and uncommitted work with it",
        );
        // The same Start, in the project's cloud (David, 2026-10-03: "The
        // cloud 'play' button should be the regular play button with a
        // cloud badge"). The badge sits where the backlog rows' health
        // badges sit, at the glyph's lower right, ringed in the bar's own
        // colour so it reads as a mark on the glyph rather than a second
        // glyph beside it.
        let cloud_start_button = {
            let face = gtk::Overlay::builder()
                .child(
                    &gtk::Image::builder()
                        .icon_name("media-playback-start-symbolic")
                        .pixel_size(16)
                        .build(),
                )
                .build();
            face.add_overlay(
                &gtk::Image::builder()
                    .icon_name("taste-cloud-symbolic")
                    .pixel_size(12)
                    .halign(gtk::Align::End)
                    .valign(gtk::Align::End)
                    .can_target(false)
                    .css_classes(["play-cloud-badge"])
                    .build(),
            );
            gtk::Button::builder()
                .child(&face)
                .css_classes(["flat", "circular", "backlog-new"])
                .tooltip_text(
                    "Start the selected issue in the project's cloud, on a host the IDE makes \
                     or reuses there. One running on this machine moves to the cloud, \
                     conversation and uncommitted work with it",
                )
                .sensitive(false)
                .build()
        };
        let stop_button = action(
            "media-playback-stop-symbolic",
            "Stop the selected issue's container (its clone stays)",
        );
        // The transport the two buttons before it already set: play
        // starts, stop stops, and record — a plain filled circle — is the
        // third of that set, which is what this row wants a rebuild to
        // look like (David, 2026-09-16: "Just use a circle, like a
        // 'record' button. I guess it works with the play/stop
        // metaphor"). Two drawings were tried and thrown out first: the
        // platform's build glyph, a set of tools, which said neither what
        // is rebuilt nor that it is a rebuild, and a container badged with
        // a refresh arrow, which said both halves and read as neither at
        // 16px. NOT `view-refresh-symbolic`, which is Refresh's four
        // buttons along: two identical glyphs on one line meaning
        // "re-read the facts" and "rebuild the container" would be worse
        // than no glyph at all.
        let rebuild_button = action(
            "media-record-symbolic",
            "Rebuild the selected issue's environment from its configuration on disk — \
             restarts the container and runs its postCreateCommand",
        );
        let destroy_button = crate::holdbutton::HoldButton::new(
            "taste-container-off-symbolic",
            "Remove the selected issue's environment — its clone, container, and volumes; \
             the issue goes back to the queue",
        );
        let delete_button = crate::holdbutton::HoldButton::new(
            "user-trash-symbolic",
            "Delete the selected issue for good, and its environment with it. Closing is how \
             work ends; deleting is how a mistake is unmade",
        );
        destroy_button.widget.set_sensitive(false);
        delete_button.widget.set_sensitive(false);

        // The search running inside environments (chats, terminals): one
        // rule after the count, in the accent colour, filling as
        // environments finish. It appears only while a search is running,
        // which is why it can sit in a header that otherwise says how many
        // and what to do about them.
        let searching = gtk::LevelBar::builder()
            .min_value(0.0)
            .max_value(1.0)
            .valign(gtk::Align::Center)
            .css_classes(["search-rule"])
            .tooltip_text("Searching inside environments — chats and terminals")
            .visible(false)
            .build();
        searching.set_size_request(48, 4);
        header.append(&spacer);
        // The guest image this machine's VMs boot, while it is being
        // fetched, decompressed, or verified: a download glyph and a rule
        // in the accent colour filling as it goes, with the numbers in the
        // tooltip. It appears only while that is happening — once per
        // machine, at the first VM's provisioning — and it sits here
        // because this header is where the environments' facts are drawn,
        // and this is the fact that decides whether any of them can run
        // yet (David, 2026-09-21).
        let guest_fetch_glyph = gtk::Image::from_icon_name("folder-download-symbolic");
        guest_fetch_glyph.set_pixel_size(14);
        let guest_fetch = gtk::LevelBar::builder()
            .min_value(0.0)
            .max_value(1.0)
            .valign(gtk::Align::Center)
            .css_classes(["fetch-rule"])
            .build();
        guest_fetch.set_size_request(48, 4);
        let guest_fetch_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(4)
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        guest_fetch_box.append(&guest_fetch_glyph);
        guest_fetch_box.append(&guest_fetch);
        header.append(&guest_fetch_box);
        header.append(&searching);
        // A cluster of one, now: Refresh. It is packed at the header's
        // right with its own spacing rather than the header's, which is
        // how a toolbar group reads as a group and leaves the room a
        // 335px flank does not have — at the header's spacing the count
        // ellipsized to "…" and the panel's minimum grew past the flank's
        // opening width, which is the panel deciding how wide the column
        // has to be.
        //
        // Start, Stop, Rebuild and Delete are NOT here any more: they act
        // on a subject, and a toolbar in a header is a poor place to say
        // what the subject is. They live on the intervention bar at the
        // panel's foot, which appears only when there is something for them
        // to act on and names it (David, 2026-09-09).
        let actions_cluster = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        // New environment: a checkout and container stack of its own, with
        // no issue behind it. It asks for a name in the slot under the
        // list, as Rename does. Not about the selected row, so it sits with
        // Refresh rather than on the intervention bar.
        let new_environment_button = gtk::Button::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text(
                "New environment: its own checkout, container, and agent chat, beside \
                 your own",
            )
            .css_classes(["flat", "circular", "backlog-new"])
            .build();
        actions_cluster.append(&new_environment_button);
        // Refresh: re-read what no render can compute — every
        // environment's branch and unpublished work, the published
        // branches, podman's resources, and the disk footprint. It is one
        // of the two actions here that is NOT about the selected row, so it
        // sits with the other one at the end and is always sensitive, which
        // is the same cue the row actions give by greying out.
        //
        // It came off the console's environment tab with everything else on
        // it. This is the panel those facts are drawn on, so this is where
        // "say that again, properly" belongs.
        let refresh_button = gtk::Button::builder()
            .icon_name("view-refresh-symbolic")
            .tooltip_text(
                "Re-read every environment: branches, published work, podman \
                 resources, and disk footprint",
            )
            .css_classes(["flat", "circular", "backlog-new"])
            .build();
        actions_cluster.append(&refresh_button);
        // No New issue button here (David, 2026-09-08: "Drop the plus
        // button from the env toolbar"): new items are written in the
        // Dispatch box, and the ghost row at the list's foot says so.
        header.append(&actions_cluster);

        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .css_classes(["navigation-sidebar", "backlog-list"])
            // A click selects; a double-click or Enter activates, which
            // opens the editor on the row. Renaming an issue is the most
            // common edit and should not need the menu.
            .activate_on_single_click(false)
            .build();
        let scroller = gtk::ScrolledWindow::builder()
            .child(&list)
            .propagate_natural_height(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(VISIBLE_ROWS * ROW_HEIGHT)
            .build();
        // Back to the top: the floating jump (inset.rs) on the list's top
        // edge once it is scrolled more than a page, because the rows that
        // are moving are at the top and a long queue puts them out of sight.
        let to_top = crate::inset::Jump::new(
            crate::inset::Edge::Top,
            "go-top-symbolic",
            "Top",
            "Back to the top",
        );
        let overlay = gtk::Overlay::builder().child(&scroller).build();
        overlay.add_overlay(&to_top.widget);
        {
            let adjustment = scroller.vadjustment();
            let jump = to_top.clone();
            let show = move |adjustment: &gtk::Adjustment| {
                jump.show(adjustment.value() > adjustment.page_size());
            };
            adjustment.connect_value_changed(show.clone());
            adjustment.connect_page_size_notify(show);
        }
        {
            let adjustment = scroller.vadjustment();
            to_top.connect_clicked(move || adjustment.set_value(adjustment.lower()));
        }

        // The list, the composer and the intervention bar fold under the
        // header like any section's body; Refresh stays in the header.
        // No expand of its own: the panel is pinned to the pane's bottom
        // because the file list above takes the slack. In gadget mode the
        // scroller expands (`set_filling`) and that propagates up through
        // this box; an explicit expand here made the panel take the slack
        // at full width and left its composer floating mid-pane.
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.append(&overlay);
        // The query's count banner, then the intervention slot — both under
        // the list and inside the fold: what appears here is about a row
        // above it.
        let results = crate::results::ResultsPanel::new();
        results.widget.set_widget_name("backlog-results");
        body.append(&results.widget);
        let slot = crate::intervention::Panel::new();
        body.append(&slot.widget);
        // The intervention bar: bottom-anchored, and present only when it
        // has a subject (David, 2026-09-09: "if nothing is selected as an
        // individual item or by check, then hide the intervention bar").
        //
        // Under everything, because it is about whatever is above it and
        // an action bar that floats mid-panel reads as belonging to the
        // thing directly under it. Hidden is the resting state, so the
        // panel gives the row list every pixel until an intervention is
        // actually on the table.
        // One row of narrow square buttons and nothing else (David,
        // 2026-09-09: "just have a single row with icon-based
        // interventions … no close box or separate row with the selection
        // count"). No subject line: the checks and the selection are on
        // screen directly above, so a label restating them spends a row of
        // a panel that has none to spare — and no close box, because
        // unchecking is how this goes away.
        // The SAME card the files' bulk ops open in — `intervention::Panel`
        // — in its bar shape, so the two read as one component because
        // they are one (David, 2026-09-09: "the toolbar for backlog
        // interventions still doesn't match the one from files"). Its own
        // panel rather than the slot above it, because the slot holds
        // flows with lifetimes of their own (a composer, a console
        // question) and this bar's lifetime is just "is anything selected".
        let intervention_bar = crate::intervention::Panel::new();
        {
            let row = intervention_bar.open_bar();
            row.set_halign(gtk::Align::End);
            for button in [
                &start_button,
                &cloud_start_button,
                &stop_button,
                &rebuild_button,
                &destroy_button.widget,
                &delete_button.widget,
            ] {
                // Off with the header's styling: `circular` was its shape
                // and `backlog-new` its 20px-and-no-padding size, which is
                // right for a glyph tucked into a header line and wrong
                // for a toolbar meant to be pressed.
                button.remove_css_class("circular");
                button.remove_css_class("backlog-new");
                button.add_css_class("intervention-button");
                row.append(button);
            }
            // Built once and hidden; `sync_actions` is what shows it.
            intervention_bar.widget.set_visible(false);
        }
        body.append(&intervention_bar.widget);
        crate::filetree::wire_collapse(&header, &body);
        // Folded, the header keeps its facts and loses its actions: Start,
        // Stop and Delete act on the selected row, and a row nobody can see
        // is not one to act on (David, 2026-09-06).
        {
            // Only Refresh needs this now: the interventions live in the
            // body, so folding takes them with it, and the bar has its own
            // reason to be hidden (no subject).
            let refresh = refresh_button.clone();
            let new_environment = new_environment_button.clone();
            body.connect_visible_notify(move |body| {
                refresh.set_visible(body.is_visible());
                new_environment.set_visible(body.is_visible());
            });
        }

        // The status filter, at the top of the listing: the file tree's
        // own linked toggle row, radio-grouped with All so exactly one is
        // active and All cannot turn off into nothing. It lives in the
        // body, so folding the section takes it along with the list it
        // filters.
        let filter_toggles: Vec<gtk::ToggleButton> = StatusFilter::ALL
            .iter()
            .map(|filter| {
                gtk::ToggleButton::builder()
                    .label(filter.label())
                    .tooltip_text(filter.tooltip())
                    .css_classes(["flat", "caption"])
                    .active(*filter == StatusFilter::All)
                    .build()
            })
            .collect();
        let filter_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .css_classes(["linked"])
            .margin_start(10)
            .margin_end(10)
            .margin_bottom(4)
            .build();
        for toggle in &filter_toggles {
            if toggle != &filter_toggles[0] {
                toggle.set_group(Some(&filter_toggles[0]));
            }
            filter_box.append(toggle);
        }
        body.prepend(&filter_box);

        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.add_css_class("backlog-panel");
        widget.set_widget_name("backlog");
        widget.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        widget.append(&header);
        widget.append(&body);

        let panel = Rc::new(Self {
            widget,
            query: RefCell::new(crate::search::Query::default()),
            search: RefCell::new(None),
            inner_hits: RefCell::new(HashMap::new()),
            searching: searching.clone(),
            guest_fetch_box: guest_fetch_box.clone(),
            guest_fetch: guest_fetch.clone(),
            guest_fetch_last: RefCell::new(None),
            guest_fetch_timer: RefCell::new(None),
            on_freshen_guest_image: RefCell::new(None),
            scroller,
            list: list.clone(),
            on_compose: RefCell::new(None),
            reveal_next: RefCell::new(None),
            slot: slot.clone(),
            checked: RefCell::new(std::collections::HashSet::new()),
            intervention_bar: intervention_bar.clone(),
            check_slots: RefCell::new(Vec::new()),
            check_anchor: RefCell::new(None),
            shift_toggle: Cell::new(false),
            results: results.clone(),
            list_rows: Cell::new(1),
            start_button: start_button.clone(),
            cloud_start_button: cloud_start_button.clone(),
            stop_button: stop_button.clone(),
            rebuild_button: rebuild_button.clone(),
            destroy_button: destroy_button.clone(),
            delete_button: delete_button.clone(),
            workspace: workspace.clone(),
            root,
            activity,
            issues: RefCell::new(Vec::new()),
            fleet: RefCell::new(Vec::new()),
            restored: Cell::new(false),
            current: RefCell::new(None),
            shown: RefCell::new(Vec::new()),
            listed: RefCell::new(Vec::new()),
            open_menu: RefCell::new(None),
            writing: Cell::new(false),
            queued_writes: RefCell::new(std::collections::VecDeque::new()),
            selecting: Cell::new(false),
            filling: Cell::new(false),
            render_deferred: Cell::new(false),
            probe_activity: RefCell::new(BTreeMap::new()),
            on_refresh: RefCell::new(None),
            on_toast: RefCell::new(None),
            on_start: RefCell::new(None),
            on_start_environment: RefCell::new(None),
            on_new_environment: RefCell::new(None),
            on_select: RefCell::new(None),
            on_stop: RefCell::new(None),
            on_rebuild: RefCell::new(None),
            on_rename: RefCell::new(None),
            on_nuke: RefCell::new(None),
            on_open_review: RefCell::new(None),
            on_refresh_environments: RefCell::new(None),
            on_destroy: RefCell::new(None),
            on_tick: RefCell::new(None),
            on_step_hits: RefCell::new(None),
            status_filter: Cell::new(StatusFilter::All),
            filter_toggles,
        });
        {
            // Selecting a row that is already selected fires nothing, so a
            // second click is caught here: on the aimed row with hits
            // inside, it steps through them.
            let weak = Rc::downgrade(&panel);
            let click = gtk::GestureClick::new();
            click.connect_released(move |gesture, _, _, y| {
                let Some(panel) = weak.upgrade() else { return };
                let Some(list) = gesture.widget().and_downcast::<gtk::ListBox>() else {
                    return;
                };
                let Some(row) = list.row_at_y(y as i32) else {
                    return;
                };
                // The ghost at the foot answers a SINGLE click. Rows
                // activate on a double click here (`activate_on_single_click`
                // is off, so that selecting a row and opening its editor
                // stay two gestures), and `row-activated` handles the
                // ghost on that path too — but a pointer at the composer
                // that needs two clicks to point is a pointer nobody
                // follows (David, 2026-09-16: "Clicking this doesn't focus
                // the Dispatch composition input, and it should").
                if row.has_css_class("backlog-ghost") {
                    panel.compose();
                    return;
                }
                let index = row.index();
                if index < 0 {
                    return;
                }
                let (env, id) = {
                    let listed = panel.listed.borrow();
                    let Some(listed) = listed.get(index as usize) else {
                        return;
                    };
                    (listed.env.clone(), listed.id.clone())
                };
                let Some(env) = env else { return };
                if panel.current.borrow().as_ref() != Some(&env) {
                    return;
                }
                if panel.inner_hits.borrow().get(&id).copied().unwrap_or(0) == 0 {
                    return;
                }
                let hook = panel.on_step_hits.borrow();
                if let Some(hook) = hook.as_ref() {
                    hook(env);
                }
                drop(hook);
            });
            list.add_controller(click);
        }

        {
            let weak = Rc::downgrade(&panel);
            list.connect_row_activated(move |_, row| {
                let Some(panel) = weak.upgrade() else { return };
                // The ghost at the foot is not an issue; it is the way to
                // write one.
                if row.has_css_class("backlog-ghost") {
                    panel.compose();
                    return;
                }
                let index = row.index();
                if index < 0 {
                    return;
                }
                let issue = panel
                    .listed
                    .borrow()
                    .get(index as usize)
                    .and_then(|listed| listed.issue.clone());
                if let Some(id) = issue {
                    panel.edit_issue(&id);
                }
            });
        }
        // Selecting a row is the gesture: the intervention bar takes it as
        // its subject when nothing is checked, and a row with an
        // environment aims the panes at it besides.
        {
            let weak = Rc::downgrade(&panel);
            list.connect_row_selected(move |_, row| {
                let Some(panel) = weak.upgrade() else { return };
                if panel.selecting.get() {
                    return;
                }
                let Some(row) = row else { return };
                let index = row.index();
                if index < 0 {
                    return;
                }
                // An issue with no environment here is chosen too, as the
                // environment it would be: the panes go there and say how
                // to start it (David, 2026-10-24: "let an env be selected
                // even when it's not running").
                let env = panel
                    .listed
                    .borrow()
                    .get(index as usize)
                    .and_then(|listed| {
                        listed.env.clone().or_else(|| {
                            listed
                                .issue
                                .as_deref()
                                .and_then(|id| crate::environments::for_issue(id).ok())
                        })
                    });
                panel.sync_actions();
                if let Some(env) = env {
                    panel.choose(&env);
                }
            });
        }
        for (toggle, filter) in panel.filter_toggles.iter().zip(StatusFilter::ALL) {
            let weak = Rc::downgrade(&panel);
            toggle.connect_toggled(move |toggle| {
                let Some(panel) = weak.upgrade() else { return };
                if !toggle.is_active() || panel.status_filter.get() == filter {
                    return;
                }
                panel.status_filter.set(filter);
                // The rows have not changed, only which of them show, and
                // `render` skips a rebuild for unchanged rows: forget them
                // so it does not.
                panel.shown.borrow_mut().clear();
                panel.render();
            });
        }
        {
            let weak = Rc::downgrade(&panel);
            start_button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.start_selected(taste_core::environment::Host::Local);
                }
            });
        }
        {
            let weak = Rc::downgrade(&panel);
            cloud_start_button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.start_selected(taste_core::environment::Host::Cloud);
                }
            });
        }
        {
            let weak = Rc::downgrade(&panel);
            stop_button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.stop_selected();
                }
            });
        }
        {
            let weak = Rc::downgrade(&panel);
            rebuild_button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.rebuild_selected();
                }
            });
        }
        // Held to confirm; a release before the ring closes says so in a
        // toast instead of doing anything.
        for button in [&destroy_button, &delete_button] {
            let weak = Rc::downgrade(&panel);
            button.set_on_early_release(move |note| {
                if let Some(panel) = weak.upgrade() {
                    panel.toast(note);
                }
            });
        }
        {
            let weak = Rc::downgrade(&panel);
            destroy_button.set_on_confirm(move || {
                if let Some(panel) = weak.upgrade() {
                    panel.destroy_selected();
                }
            });
        }
        {
            let weak = Rc::downgrade(&panel);
            delete_button.set_on_confirm(move || {
                if let Some(panel) = weak.upgrade() {
                    panel.delete_selected();
                }
            });
        }
        {
            let weak = Rc::downgrade(&panel);
            new_environment_button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    let _ = panel.ask_environment_name();
                }
            });
        }
        {
            let weak = Rc::downgrade(&panel);
            refresh_button.connect_clicked(move |_| {
                let Some(panel) = weak.upgrade() else { return };
                {
                    let hook = panel.on_refresh_environments.borrow();
                    if let Some(hook) = hook.as_ref() {
                        hook();
                    }
                }
                // "Say that again" covers the guest image too: a reading
                // that has gone stale is re-read from the disk, and one
                // that says the image is not ready yet is asked again.
                if !panel.guest_image_ready() {
                    panel.freshen_guest_image();
                }
            });
        }
        {
            // The slot's X: whatever was up is cancelled; the composer's
            // text survives for the next New issue.
            let weak = Rc::downgrade(&panel);
            panel.slot.set_on_dismiss(move || {
                if let Some(panel) = weak.upgrade() {
                    panel.close_panel();
                }
            });
        }
        {
            let weak = Rc::downgrade(&panel);
            glib::timeout_add_local(TICK, move || {
                let Some(panel) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                panel.tick();
                glib::ControlFlow::Continue
            });
        }
        panel.render();
        panel
    }

    pub fn set_on_refresh(&self, hook: impl Fn() + 'static) {
        *self.on_refresh.borrow_mut() = Some(Box::new(hook));
    }

    pub fn set_on_start(&self, hook: impl Fn(StartedIssue) + 'static) {
        *self.on_start.borrow_mut() = Some(Box::new(hook));
    }

    /// Start, on an environment with no issue.
    pub fn set_on_start_environment(
        &self,
        hook: impl Fn(EnvironmentId, taste_core::environment::Host) + 'static,
    ) {
        *self.on_start_environment.borrow_mut() = Some(Box::new(hook));
    }

    /// The header's New environment, once the user has named it.
    pub fn set_on_new_environment(&self, hook: impl Fn(String) + 'static) {
        *self.on_new_environment.borrow_mut() = Some(Box::new(hook));
    }

    /// New environment's question, in the slot under the list: what to call
    /// it. Create makes it on this machine; a blank name makes nothing. The
    /// field comes back, for a probe to type into.
    pub fn ask_environment_name(self: &Rc<Self>) -> gtk::Entry {
        let content = self.open_panel("New environment");
        content.append(
            &gtk::Label::builder()
                .label(
                    "A checkout and container stack of its own, with an agent chat. \
                     The name is yours; it gets an id of its own.",
                )
                .css_classes(["caption", "dim-label"])
                .xalign(0.0)
                .wrap(true)
                .max_width_chars(40)
                .build(),
        );
        let entry = gtk::Entry::builder()
            .placeholder_text("Name, e.g. payments spike")
            .hexpand(true)
            .build();
        let create = gtk::Button::builder()
            .label("Create")
            .css_classes(["suggested-action"])
            .sensitive(false)
            .build();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.append(&entry);
        row.append(&create);
        content.append(&row);
        {
            let create = create.clone();
            entry.connect_changed(move |entry| {
                create.set_sensitive(!entry.text().trim().is_empty());
            });
        }
        let weak = Rc::downgrade(self);
        let apply = move |entry: &gtk::Entry| {
            let name = entry.text().trim().to_string();
            if name.is_empty() {
                return;
            }
            let Some(panel) = weak.upgrade() else { return };
            panel.close_panel();
            let hook = panel.on_new_environment.borrow();
            if let Some(hook) = hook.as_ref() {
                hook(name);
            }
        };
        {
            let apply = apply.clone();
            let entry = entry.clone();
            create.connect_clicked(move |_| apply(&entry));
        }
        entry.connect_activate(move |entry| apply(entry));
        entry.grab_focus();
        entry
    }

    pub fn set_on_toast(&self, hook: impl Fn(String) + 'static) {
        *self.on_toast.borrow_mut() = Some(Box::new(hook));
    }

    /// A row with an environment was chosen: aim the panes at it.
    pub fn set_on_select(&self, hook: impl Fn(EnvironmentId) + 'static) {
        *self.on_select.borrow_mut() = Some(Box::new(hook));
    }

    /// The header's Stop: the row's environment, for the console to stop.
    pub fn set_on_step_hits(&self, hook: impl Fn(EnvironmentId) + 'static) {
        *self.on_step_hits.borrow_mut() = Some(Box::new(hook));
    }

    pub fn set_on_stop(&self, hook: impl Fn(EnvironmentId) + 'static) {
        *self.on_stop.borrow_mut() = Some(Box::new(hook));
    }

    /// Rebuild, on the selected issue's environment: the console's own
    /// Rebuild, reached from the toolbar (David, 2026-09-06).
    pub fn set_on_rebuild(&self, hook: impl Fn(EnvironmentId) + 'static) {
        *self.on_rebuild.borrow_mut() = Some(Box::new(hook));
    }

    /// The row menu's Rename…, on that row's environment.
    pub fn set_on_rename(&self, hook: impl Fn(EnvironmentId) + 'static) {
        *self.on_rename.borrow_mut() = Some(Box::new(hook));
    }

    /// The row menu's Nuke…, on that row's environment.
    pub fn set_on_nuke(&self, hook: impl Fn(EnvironmentId) + 'static) {
        *self.on_nuke.borrow_mut() = Some(Box::new(hook));
    }

    /// The row menu's Open Review, on that row's environment.
    pub fn set_on_open_review(&self, hook: impl Fn(EnvironmentId) + 'static) {
        *self.on_open_review.borrow_mut() = Some(Box::new(hook));
    }

    /// The header's Refresh: re-read everything a render cannot compute.
    pub fn set_on_refresh_environments(&self, hook: impl Fn() + 'static) {
        *self.on_refresh_environments.borrow_mut() = Some(Box::new(hook));
    }

    /// Open this panel's intervention slot with a title, replacing whatever
    /// was up; the content box comes back. The console's rename, destroy
    /// and reject come through here (via the file tree), because they are
    /// about an environment and an environment is a row above the slot.
    pub fn open_panel(self: &Rc<Self>, title: &str) -> gtk::Box {
        self.close_context_menu();
        let content = self.slot.open(title, true);
        self.size_list();
        content
    }

    /// Take the slot down, whatever it held; the list gets its rows back.
    pub fn close_panel(&self) {
        self.slot.close();
        self.size_list();
    }

    /// New issue: the composer, in the slot under the list, focused. The
    /// same widget every time, so a half-written issue is still there when
    /// the panel reopens.
    /// New issue: the universal composer, on the backlog (David,
    /// 2026-09-07: one box, one place; the panel that used to open here is
    /// gone). The window says how.
    pub fn set_on_compose(&self, hook: impl Fn() + 'static) {
        *self.on_compose.borrow_mut() = Some(Rc::new(hook));
    }

    fn compose(&self) {
        let hook = self.on_compose.borrow().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// File an issue written in the universal composer.
    pub fn file_issue(
        self: &Rc<Self>,
        title: String,
        body: String,
        attachments: Vec<NewAttachment>,
    ) {
        self.create(title, body, attachments);
    }

    /// The header's Delete on a row with an environment: the console's
    /// destroy intervention, which asks first.
    pub fn set_on_destroy(&self, hook: impl Fn(EnvironmentId) + 'static) {
        *self.on_destroy.borrow_mut() = Some(Box::new(hook));
    }

    /// Once a second, before the sparklines are drawn. The window uses it
    /// to refresh the fleet, so the panel's clock is the app's.
    pub fn set_on_tick(&self, hook: impl Fn() + 'static) {
        *self.on_tick.borrow_mut() = Some(Box::new(hook));
    }

    pub fn set_issues(self: &Rc<Self>, issues: &[Issue]) {
        if self.issues.borrow().as_slice() == issues {
            return;
        }
        *self.issues.borrow_mut() = issues.to_vec();
        self.render();
    }

    /// Select the row for issue `id`, scrolling it into view — a pill in a
    /// transcript was clicked (`crate::issue_pill`). Selecting is the
    /// panel's own gesture: the row's environment, when it has one, aims
    /// the panes exactly as a click on the row would.
    ///
    /// Select the row `delta` places from the selected one — the next for
    /// 1, the previous for -1 — among the rows on screen, in their order:
    /// what the status filter and the query left, which is the list
    /// itself, less the ghost at its foot. Nothing selected starts from
    /// the top (or the bottom, stepping up); the ends do not wrap. Ctrl+↑/↓,
    /// the D-pad, and the triggers all come here (David, 2026-09-16: "Make
    /// Ctrl + Up/Down hotkeys to move between backlog items (for the
    /// current filtered set and in that order)").
    pub fn step(self: &Rc<Self>, delta: i32) {
        let rows: Vec<gtk::ListBoxRow> =
            std::iter::successors(self.list.first_child(), |child| child.next_sibling())
                .filter_map(|child| child.downcast::<gtk::ListBoxRow>().ok())
                .filter(|row| row.is_visible() && !row.has_css_class("backlog-ghost"))
                .collect();
        if rows.is_empty() {
            return;
        }
        let selected = self.list.selected_row();
        let at = selected
            .as_ref()
            .and_then(|selected| rows.iter().position(|row| row == selected));
        let last = rows.len() as i32 - 1;
        let next = match at {
            Some(at) => (at as i32 + delta).clamp(0, last),
            None if delta < 0 => last,
            None => 0,
        };
        let row = &rows[next as usize];
        self.list.select_row(Some(row));
        self.scroll_to(row);
    }

    /// A row the current query has filtered out is asked for on the next
    /// render (`reveal_next`), which the cleared query brings; an id the
    /// backlog has never heard of is said in a toast, since a click that
    /// does nothing is the one outcome that reads as broken.
    pub fn reveal_issue(self: &Rc<Self>, id: &str) {
        let row = self
            .listed
            .borrow()
            .iter()
            .find(|listed| listed.issue.as_deref() == Some(id) || listed.id == id)
            .map(|listed| listed.widget.clone());
        if let Some(row) = row {
            self.list.select_row(Some(&row));
            self.scroll_to(&row);
            return;
        }
        if self.issues.borrow().iter().any(|issue| issue.id == id) {
            *self.reveal_next.borrow_mut() = Some(id.to_string());
            self.render();
            return;
        }
        // No row, and none coming: the issue was deleted. Said in the
        // words the pill's tooltip uses, so the click and the hover tell
        // one story.
        if let Some(toast) = self.on_toast.borrow().as_ref() {
            toast(crate::issue_pill::missing_note(id));
        }
    }

    /// `TASTE_PROBE_BACKLOG_FILTER=<label>`: pose the status filter on the
    /// button with that label (`all`, `active`, `live`, `review`, `done`),
    /// through the toggle itself, so what the shot shows is the filtered
    /// list as a click would leave it — and the panel's height with it,
    /// which is the thing a filter must not move.
    pub fn seed_status_filter_for_probe(self: &Rc<Self>, label: &str) {
        for (toggle, filter) in self.filter_toggles.iter().zip(StatusFilter::ALL) {
            if filter.label().eq_ignore_ascii_case(label) {
                toggle.set_active(true);
            }
        }
    }

    /// Say whether the environments on disk have been read back yet; see
    /// [`Self::restored`]'s field.
    pub fn set_restored(self: &Rc<Self>, restored: bool) {
        if self.restored.replace(restored) != restored {
            self.render();
        }
    }

    pub fn set_fleet(self: &Rc<Self>, fleet: &[FleetRow]) {
        if self.fleet.borrow().as_slice() == fleet {
            return;
        }
        *self.fleet.borrow_mut() = fleet.to_vec();
        let live: Vec<EnvironmentId> = fleet.iter().map(|row| row.env.clone()).collect();
        self.activity.retain(&live);
        self.render();
    }

    /// Where the panes are aimed. `None` is home.
    pub fn set_current(self: &Rc<Self>, current: Option<EnvironmentId>) {
        if *self.current.borrow() == current {
            return;
        }
        *self.current.borrow_mut() = current;
        self.render();
    }

    /// Ctrl+Shift+E: the filter when there is one to type into, else the
    /// rows in turn, starting from the one the panes are aimed at.
    pub fn focus(self: &Rc<Self>) {
        let count = self.listed.borrow().len() as i32;
        if count == 0 {
            return;
        }
        let focused = (0..count).find(|index| {
            self.list
                .row_at_index(*index)
                .is_some_and(|row| row.has_focus())
        });
        let target = match focused {
            Some(index) => (index + 1) % count,
            None => {
                let aimed = self.aimed_at();
                self.listed
                    .borrow()
                    .iter()
                    .position(|row| row.env.as_ref() == Some(&aimed))
                    .unwrap_or(0) as i32
            }
        };
        if let Some(row) = self.list.row_at_index(target) {
            row.grab_focus();
        }
    }

    /// Is the list itself on screen — not folded away, not in a closed
    /// flank?
    ///
    /// The notifier asks, through the tree: an environment that failed or
    /// is asking for review IS a row here, with its own light and its own
    /// accent rail, so a visible list is already the news.
    pub fn list_is_on_screen(&self) -> bool {
        self.list.is_mapped()
    }

    fn aimed_at(&self) -> EnvironmentId {
        self.current
            .borrow()
            .clone()
            .unwrap_or_else(EnvironmentId::primary)
    }

    fn choose(self: &Rc<Self>, env: &EnvironmentId) {
        if let Some(hook) = self.on_select.borrow().as_ref() {
            hook(env.clone());
        }
    }

    fn tick(self: &Rc<Self>) {
        if let Some(tick) = self.on_tick.borrow().as_ref() {
            tick();
        }
        self.draw_activity();
    }

    fn draw_activity(self: &Rc<Self>) {
        let shown = self.shown.borrow();
        for row in self.listed.borrow().iter() {
            let (Some(env), Some(sparkline)) = (&row.env, &row.sparkline) else {
                continue;
            };
            let samples = self.samples_for(env);
            sparkline.set_samples(&samples);
            // The activity joins the second line rather than adding a
            // third: two lines is the tooltip's whole budget.
            let tooltip = match shown.iter().find(|shown| shown.id == row.id) {
                Some(shown) => format!("{} · {}", shown.tooltip(), Sparkline::brief(&samples)),
                None => Sparkline::describe(&samples),
            };
            row.widget.set_tooltip_text(Some(&tooltip));
        }
    }

    fn samples_for(&self, env: &EnvironmentId) -> [u16; BUCKETS] {
        if let Some(samples) = self.probe_activity.borrow().get(env) {
            return *samples;
        }
        self.activity.samples(env)
    }

    /// TASTE_PROBE_CHECK only: give one row a fabricated activity window,
    /// so a headless shot has sparklines in it.
    ///
    /// What is fabricated is the *samples*, not the drawing: the widget,
    /// the scale, the alpha and the theme colour are the real ones. The
    /// live sampler is left alone — a probe window has been up for two
    /// seconds and has no five minutes to have a history in.
    pub fn seed_activity_for_probe(self: &Rc<Self>, env: &EnvironmentId, shape: Shape) {
        self.probe_activity
            .borrow_mut()
            .insert(env.clone(), probe_samples(shape));
        self.draw_activity();
    }

    fn render(self: &Rc<Self>) {
        let mut rows = rows(
            &self.issues.borrow(),
            &self.fleet.borrow(),
            self.current.borrow().as_ref(),
        );
        if !self.restored.get() {
            for row in &mut rows {
                row.restoring = true;
            }
        }
        if *self.shown.borrow() == rows && !self.list_is_empty_but_should_not_be(&rows) {
            return;
        }
        // The slots belong to the rows being replaced below; holding the
        // old ones would flip stacks that are no longer on screen and grow
        // this list once per render for the life of the window.
        self.check_slots.borrow_mut().clear();
        if self.menu_is_open() {
            self.render_deferred.set(true);
            return;
        }
        let status_filter = self.status_filter.get();
        let query = self.query.borrow().clone();
        let inner = self.inner_hits.borrow().clone();
        // Whether the query keeps a row: its own text matches, a hit is
        // inside its environment, it is the row the panes are aimed at, or
        // there is no query to speak of. The loop below and the counts on
        // the toggles ask this one question, so they cannot disagree.
        let kept_by_query = |row: &Row| {
            let current = row.live.as_ref().is_some_and(|live| live.current);
            row_matches(row, &query)
                || inner.get(&row.id).copied().unwrap_or(0) > 0
                || current
                || !row.is_issue()
                || query.ghost
                || query.is_empty()
        };
        for ((toggle, filter), count) in self
            .filter_toggles
            .iter()
            .zip(StatusFilter::ALL)
            .zip(filter_counts(rows.iter().filter(|row| kept_by_query(row))))
        {
            toggle.set_label(&format!("{} {count}", filter.label()));
        }

        // A rebuild puts the selection on the row the panes are aimed at,
        // else back on the row the user had. Asked before the rows go:
        // asked after, it was always none, and a rebuild whose aimed row
        // was not marked as one — an issue with no environment — left
        // nothing selected, and GTK then selected the first row, Personal's,
        // on its own, so choosing such an issue went straight home
        // (2026-10-24).
        let selected = self.selected_issue();
        let aimed = self.current.borrow().clone();
        // The rows the list will hold, in order. When they are the rows it
        // holds now — the same ids, taking drags alike — the rows are KEPT
        // and only what is in them is replaced (`adopt`): a row taken out
        // took the tooltip the pointer was reading with it, and a starting
        // environment's row changes every few seconds, so its tooltip
        // blinked out and back on that rhythm (David, 2026-10-27).
        let admitted = |row: &Row| {
            let current = row.live.as_ref().is_some_and(|live| live.current);
            kept_by_query(row)
                && (!row.is_issue()
                    || current
                    || status_filter.admits(standing_of(row, row.approved).stage))
        };
        let kept: Option<Vec<gtk::ListBoxRow>> = {
            let listed = self.listed.borrow();
            let next: Vec<(&str, bool)> = rows
                .iter()
                .filter(|row| admitted(row))
                .map(|row| (row.id.as_str(), row.reorderable()))
                .collect();
            let now: Vec<(&str, bool)> = listed
                .iter()
                .map(|listed| (listed.id.as_str(), listed.reorderable))
                .collect();
            (next == now && self.list.first_child().is_some())
                .then(|| listed.iter().map(|listed| listed.widget.clone()).collect())
        };
        // The whole rebuild is the panel's own selecting, not only the
        // `select_row` that ends it.
        self.selecting.set(true);
        if kept.is_none() {
            while let Some(child) = self.list.first_child() {
                self.list.remove(&child);
            }
        }
        let mut listed: Vec<Listed> = Vec::new();
        let mut current_row: Option<gtk::ListBoxRow> = None;
        let mut kept_row: Option<gtk::ListBoxRow> = None;
        let mut reveal_row: Option<gtk::ListBoxRow> = None;
        // What the banner counts: the word in the rows' own text, and —
        // said apart, because they are the environments' — the hits inside
        // their chats and terminals, which land as the scans finish. The
        // primary counts like any other row, because it is called Personal
        // and that is a name someone can search for; what is special about
        // it is only that it never leaves, the way home and the user's
        // place both staying put whatever the word says (David,
        // 2026-09-07: "Always show the current env, though").
        let mut hits = 0usize;
        let mut inside = 0usize;
        for row in rows.iter() {
            let own = row_matches(row, &query);
            let own_hits = row_hits(row, &query);
            let within = inner.get(&row.id).copied().unwrap_or(0);
            let current = row.live.as_ref().is_some_and(|live| live.current);
            hits += own_hits;
            inside += within;
            if !kept_by_query(row) {
                continue;
            }
            // The status filter, on the same terms as the query: an issue
            // outside the chosen bucket is not listed, while home and the
            // row the panes are aimed at stay whatever the bucket.
            if row.is_issue()
                && !current
                && !status_filter.admits(standing_of(row, row.approved).stage)
            {
                continue;
            }
            let (built, sparkline) = self.build_row(row, own_hits, within);
            let widget = match kept.as_ref().and_then(|kept| kept.get(listed.len())) {
                Some(kept) => adopt(kept, &built),
                None => {
                    self.list.append(&built);
                    built
                }
            };
            if !query.is_empty() && !own && within == 0 && !current {
                widget.add_css_class("search-dim");
            }
            if within > 0 {
                widget.set_tooltip_text(Some(&format!(
                    "{}\n{within} match{} inside its environment — click again to step through them",
                    row.tooltip(),
                    if within == 1 { "" } else { "es" }
                )));
            }
            let is_selected = selected.as_deref() == Some(row.id.as_str());
            // An issue with no environment is the aimed row when the panes
            // are aimed at the environment it would be.
            let is_aim = row.live.as_ref().is_some_and(|live| live.current)
                || (row.is_issue()
                    && row.live.is_none()
                    && aimed.is_some()
                    && crate::environments::for_issue(&row.id).ok() == aimed);
            // A just-filed issue outranks both: it is what the user is
            // looking for, and this is the render that first has it.
            if self.reveal_next.borrow().as_deref() == Some(row.id.as_str()) {
                reveal_row = Some(widget.clone());
            } else if is_aim {
                current_row = Some(widget.clone());
            } else if is_selected {
                kept_row = Some(widget.clone());
            }
            listed.push(Listed {
                id: row.id.clone(),
                reorderable: row.reorderable(),
                issue: row.is_issue().then(|| row.id.clone()),
                env: row.live.as_ref().map(|live| live.env.clone()),
                widget,
                sparkline,
            });
        }
        // An empty backlog is the primary row and the ghost under it, and
        // nothing between: the ghost already says where new items come
        // from, and a line saying there are none said it twice (David,
        // 2026-09-16: "Drop the 'Nothing written down' from the backlog.
        // Just show the personal env and new ghost item").
        // The ghost at the foot: where new items come from. It says so
        // while the list is short, and a longer list carries it out of
        // sight — by then it has taught what it had to (David, 2026-09-07:
        // "a ghost item at the very bottom of the backlog that indicates
        // using the universal composer box to create new items"). Kept
        // rows keep theirs.
        if kept.is_none() {
            // The rows' own geometry (`filetree::leading_slot`), so the
            // glyph sits on the state icons' centre line (David,
            // 2026-09-08: "Align this").
            let ghost = gtk::Box::new(gtk::Orientation::Horizontal, crate::filetree::ROW_GAP);
            ghost.set_margin_start(crate::filetree::ROW_INSET);
            ghost.set_margin_end(crate::filetree::ROW_INSET);
            ghost.set_margin_top(6);
            ghost.set_margin_bottom(6);
            let glyph = gtk::Image::builder()
                .icon_name("taste-compose-symbolic")
                .pixel_size(13)
                .css_classes(["dim-label"])
                .build();
            // Centred like every other row's slot (David, 2026-09-08: "The
            // icon for new backlog items … should have its icon vertically
            // centered"); Start dated from a two-line text.
            let slot = crate::filetree::leading_slot(&glyph);
            ghost.append(&slot);
            ghost.append(
                &gtk::Label::builder()
                    .label("Add new issues using the Dispatch box under the chat.")
                    .xalign(0.0)
                    .wrap(true)
                    .wrap_mode(gtk::pango::WrapMode::WordChar)
                    // The state captions' size ("queued", "running"), a
                    // slant, and less contrast (`.ghost-text`) — nothing
                    // else (David, 2026-09-16: "They should be the size of
                    // the text like 'queued,' just lower contrast").
                    .css_classes(["caption", "dim-label", "ghost-text"])
                    .build(),
            );
            ghost.set_cursor_from_name(Some("pointer"));
            // Activatable, and the LIST delivers the click: a gesture on
            // the row's own child never saw one, because GtkListBox claims
            // the sequence for its own row handling first. The Ports ghost
            // gets away with a child gesture because it does not live in a
            // list; this one does (David, 2026-09-08: "clicking on the
            // ghost entry for new backlog items should set focus into the
            // dispatch composer box"). Still not selectable — a ghost is a
            // pointer at the composer, not a row you can be on.
            let row = gtk::ListBoxRow::builder()
                .child(&ghost)
                .activatable(true)
                .selectable(false)
                .build();
            row.add_css_class("backlog-ghost");
            self.list.append(&row);
        }
        // Sized by everything the backlog HOLDS, not by what the status
        // filter or the query lets through: a list that shrank and grew as
        // the filters were clicked moved the panels under it with every
        // click (David, 2026-09-16: "The backlog shouldn't change size as
        // I select filters"). The ghost row counts as one.
        self.list_rows
            .set((rows.len() as i32 + 1).clamp(1, VISIBLE_ROWS));
        self.size_list();
        if let Some(search) = self
            .search
            .borrow()
            .as_ref()
            .and_then(std::rc::Weak::upgrade)
        {
            search.set_panel_hits(crate::search::Panel::Backlog, hits);
        }
        if query.is_empty() {
            self.results.hide();
        } else {
            // The issues' own count is the banner's number; what is inside
            // their environments is said after it, apart, as the pills do.
            self.results
                .show_count(&query, "the backlog", hits, self.searching.is_visible());
            if inside > 0 {
                self.results
                    .note(&format!("{inside} inside the environments"));
            }
        }
        *self.listed.borrow_mut() = listed;
        *self.shown.borrow_mut() = rows;

        match reveal_row
            .as_ref()
            .or(current_row.as_ref())
            .or(kept_row.as_ref())
        {
            Some(row) => self.list.select_row(Some(row)),
            None => self.list.select_row(gtk::ListBoxRow::NONE),
        }
        self.selecting.set(false);
        if let Some(row) = reveal_row {
            self.reveal_next.borrow_mut().take();
            self.scroll_to(&row);
        }
        // After the rows: the slots were just rebuilt, and whether they
        // show boxes is a property of the LIST, not of each row.
        self.sync_check_slots();
        self.sync_actions();
        self.draw_activity();
    }

    /// The list's height: its rows, up to `VISIBLE_ROWS`, as its natural
    /// height, and a floor of two — until the slot opens, when the floor
    /// drops to one row and the ceiling to half, so the panel takes its
    /// height from the list and not from the window. The column's minimums
    /// must never exceed the window's height: GTK clips what does not fit,
    /// and the composer's Create pill was the first thing to go. The floor
    /// used to be every row up to six, and with a fourth Logs row above it
    /// the flank's minimum passed the window's 900px ("AdwToastOverlay
    /// exceeds AdwApplicationWindow height: requested 954 px", David,
    /// 2026-09-22). The flank's other sections are fixed rows, and the
    /// chrome above and below it is 186px, so at a 900px window the flank
    /// has about 700px to be owed: two rows here is what fits, and the
    /// rest is natural height the list takes where there is room.
    fn size_list(&self) {
        let rows = self.list_rows.get();
        let (floor, ceiling) = if self.slot.is_open() {
            (1, (VISIBLE_ROWS / 2).max(1))
        } else {
            (rows.min(MIN_ROWS), VISIBLE_ROWS)
        };
        self.scroller.set_max_content_height(-1);
        self.scroller.set_min_content_height(floor * ROW_HEIGHT);
        if !self.filling.get() {
            self.scroller.set_max_content_height(ceiling * ROW_HEIGHT);
        }
    }

    /// Gadget mode: the panel is the window, so the list takes the height
    /// instead of stopping at `VISIBLE_ROWS`.
    pub fn set_filling(self: &Rc<Self>, filling: bool) {
        self.filling.set(filling);
        self.widget.set_vexpand(filling);
        self.scroller.set_vexpand(filling);
        self.scroller.set_propagate_natural_height(!filling);
        self.scroller.set_max_content_height(if filling {
            -1
        } else {
            VISIBLE_ROWS * ROW_HEIGHT
        });
    }

    fn list_is_empty_but_should_not_be(&self, rows: &[Row]) -> bool {
        self.list.first_child().is_none() && !rows.is_empty()
    }

    /// One row. `within` is the query's hit count inside the row's
    /// environment (its chat and terminals), worn as the flank's badge.
    fn build_row(
        self: &Rc<Self>,
        row: &Row,
        own_hits: usize,
        within: usize,
    ) -> (gtk::ListBoxRow, Option<Sparkline>) {
        // The column's shared row geometry (`filetree::leading_slot`).
        let box_ = gtk::Box::new(gtk::Orientation::Horizontal, crate::filetree::ROW_GAP);
        box_.set_margin_top(2);
        box_.set_margin_bottom(2);
        box_.set_margin_start(crate::filetree::ROW_INSET);
        box_.set_margin_end(crate::filetree::ROW_INSET);

        // The status glyph doubles as this row's checkbox: point at it and
        // it becomes one, so a row can be marked for the intervention bar
        // without disturbing the selection (David, 2026-09-09: "hovering
        // over the status icons of envs should let me check them").
        // One glyph for where the work has got to, and up to two badges
        // for how it is doing: attention at the upper right, health at the
        // lower right (David, 2026-09-09). The two are different questions
        // — "the agent needs you" and "the container is unwell" — and a
        // single traffic light could only ever answer one of them.
        let standing = standing_of(row, row.approved);
        let mut glyph_classes = state_classes(standing.stage);
        // The stage as a class, so a geometry dump can say which glyph a
        // row is wearing without anybody reading pixels.
        let stage_class = format!("stage-{}", standing.stage.as_str());
        glyph_classes.push(&stage_class);
        let glyph = gtk::Image::builder()
            .icon_name(standing.stage.icon())
            .css_classes(glyph_classes)
            .pixel_size(13)
            .valign(gtk::Align::Center)
            .halign(gtk::Align::Center)
            .build();
        let status_overlay = gtk::Overlay::builder()
            .child(&glyph)
            .valign(gtk::Align::Center)
            .halign(gtk::Align::Center)
            .tooltip_text(row.state_tooltip())
            .build();
        // Room at the corners for the badges. Without it the overlay is
        // the glyph's own 13px box, the badges align to THAT, and two dots
        // with rings cover most of the icon they are meant to annotate —
        // which is exactly how the first shot came out. The slot is
        // `LEAD_WIDTH` (26) wide, so 20 costs the title nothing.
        status_overlay.set_size_request(20, 20);
        if standing.attention {
            status_overlay.add_overlay(
                &gtk::Box::builder()
                    .css_classes(["env-badge", "attention"])
                    .halign(gtk::Align::End)
                    .valign(gtk::Align::Start)
                    .tooltip_text("Waiting on you")
                    .build(),
            );
        }
        if let Some(light) = standing.health {
            status_overlay.add_overlay(
                &gtk::Box::builder()
                    .css_classes(["env-badge", light.css()])
                    .halign(gtk::Align::End)
                    .valign(gtk::Align::End)
                    .build(),
            );
        }
        let status: gtk::Widget = status_overlay.upcast();
        let check = gtk::CheckButton::builder()
            .valign(gtk::Align::Center)
            .halign(gtk::Align::Center)
            .tooltip_text("Check this one for the intervention bar at the panel's foot")
            .build();
        check.set_active(self.checked.borrow().contains(&row.id));
        // A stack, so the slot is the width of the WIDER of the two
        // whichever is showing: swapping a 13px glyph for a checkbox must
        // not move the title beside it. Nothing in this column may twitch
        // under the pointer.
        let slot_stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::None)
            .hhomogeneous(true)
            .vhomogeneous(true)
            .build();
        slot_stack.add_named(&status, Some("status"));
        slot_stack.add_named(&check, Some("check"));
        slot_stack.set_visible_child_name(if check.is_active() { "check" } else { "status" });
        {
            // Checked rows keep the box showing when the pointer leaves —
            // otherwise the mark would be invisible the moment you moved
            // away to press the button it is for.
            let weak = Rc::downgrade(self);
            let id = row.id.clone();
            check.connect_toggled(move |check| {
                let Some(panel) = weak.upgrade() else { return };
                let active = check.is_active();
                if active {
                    panel.checked.borrow_mut().insert(id.clone());
                } else {
                    panel.checked.borrow_mut().remove(&id);
                }
                // Shift held: every row from the last box touched to this
                // one takes this one's new state, as a file manager's list
                // does (David, 2026-10-04: "shift-click to range select
                // from the most recently selected or deselected checkbox").
                if panel.shift_toggle.replace(false) {
                    let anchor = panel.check_anchor.borrow().clone();
                    if let Some(anchor) = anchor {
                        panel.check_range(&anchor, &id, active);
                    }
                }
                *panel.check_anchor.borrow_mut() = Some(id.clone());
                panel.sync_check_slots();
                panel.sync_actions();
            });
            // The press says whether shift is down before the box toggles.
            let shift = gtk::GestureClick::builder()
                .propagation_phase(gtk::PropagationPhase::Capture)
                .build();
            let weak = Rc::downgrade(self);
            shift.connect_pressed(move |gesture, _, _, _| {
                if let Some(panel) = weak.upgrade() {
                    panel.shift_toggle.set(
                        gesture
                            .current_event_state()
                            .contains(gtk::gdk::ModifierType::SHIFT_MASK),
                    );
                }
            });
            check.add_controller(shift);
        }
        let slot = crate::filetree::leading_slot(&slot_stack);
        {
            // On the SLOT, not the row: pointing anywhere in a row turned
            // its status glyph into a checkbox, so reading the list made
            // the states flicker away under the pointer. The target is the
            // glyph itself — the 26px slot it sits in — which is where the
            // gesture is aimed anyway (David, 2026-09-09: "you should only
            // display checkboxes on hover *over the checkboxes*").
            let motion = gtk::EventControllerMotion::new();
            let stack = slot_stack.clone();
            let check = check.clone();
            motion.connect_enter(move |_, _, _| {
                stack.set_visible_child_name("check");
            });
            let weak = Rc::downgrade(self);
            let stack = slot_stack.clone();
            motion.connect_leave(move |_| {
                // The box stays when this row is checked, and when ANY row
                // is: the list is either showing boxes or it is not. With
                // neither true the glyph comes back, badges and all.
                let checking = weak
                    .upgrade()
                    .is_some_and(|panel| !panel.checked.borrow().is_empty());
                if !check.is_active() && !checking {
                    stack.set_visible_child_name("status");
                }
            });
            slot.add_controller(motion);
        }
        self.check_slots.borrow_mut().push(slot_stack.clone());
        box_.append(&slot);
        // Whose row it is, at the title's left: the human's for Personal,
        // an agent's for every issue (David, 2026-09-06: "put the AI icon
        // where the issue title starts now and shift the issue title to the
        // right … a similar 'human' icon … for the Personal environment").
        // An agent's environment is the person's to work in too: its files,
        // its git, and its chat are open to them, as Personal's are (David,
        // 2026-10-26: "There really isn't any reason to not let humans
        // leverage the other envs more directly").
        let primary = row.live.as_ref().is_some_and(|live| live.primary);
        let (role_icon, role_tip) = if primary {
            (
                "taste-human-symbolic",
                "Yours: the checkout the panes edit, and the chat that coordinates the rest",
            )
        } else if row.live.is_some() {
            (
                "taste-agent-symbolic",
                "An agent's environment: its agent works here, and so can you — edit its \
                 files, commit, or take over its chat. Its branch reaches yours by Publish \
                 and review.",
            )
        } else {
            (
                "taste-agent-symbolic",
                "An issue for an agent: Start gives it an environment of its own",
            )
        };
        // In the title's line only, so the state caption under it keeps
        // its place and the row stays compact (David: "I only want it to
        // shift the title right").
        let role = gtk::Image::builder()
            .icon_name(role_icon)
            .css_classes(["dim-label"])
            .pixel_size(14)
            .valign(gtk::Align::Center)
            .tooltip_text(role_tip)
            .build();

        let label = gtk::Label::builder()
            .label(&row.title)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(10)
            .build()
            .full_text_on_hover();
        if row.work.is_resolved() {
            label.add_css_class("dim-label");
        }
        if row.work == WorkState::Declined {
            let attrs = gtk::pango::AttrList::new();
            attrs.insert(gtk::pango::AttrInt::new_strikethrough(true));
            label.set_attributes(Some(&attrs));
        }
        // Line two: what the work is doing, and the marks that qualify it.
        let caption = gtk::Label::builder()
            .label(row.caption())
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(10)
            .css_classes(["caption", "dim-label"])
            .build()
            .full_text_on_hover();
        let marks = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        marks.append(&caption);
        // The pills: the word in the issue's own text, and hits inside its
        // environment, each its own pill (`search::pills`).
        if let Some(pills) = crate::search::pills(crate::search::Counts {
            literal: own_hits,
            meaning: 0,
            inside: within,
        }) {
            marks.append(&pills);
        }
        let title_line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        title_line.append(&role);
        title_line.append(&label);
        let lines = gtk::Box::new(gtk::Orientation::Vertical, 0);
        lines.set_hexpand(true);
        lines.set_valign(gtk::Align::Center);
        lines.append(&title_line);
        lines.append(&marks);
        box_.append(&lines);

        let mut sparkline = None;
        if let Some(live) = &row.live {
            if live.awaits_user {
                // The chat's own glyph — the speech bubble the chat pane's
                // toggle wears — in amber: it is the chat that wants you,
                // and a dot said "something" where a bubble says "the chat"
                // (David, 2026-09-06: "Use a little speech bubble icon … if
                // the chat needs attention").
                marks.append(
                    &gtk::Image::builder()
                        .icon_name("taste-chat-symbolic")
                        .css_classes(["env-attention"])
                        .pixel_size(12)
                        .valign(gtk::Align::Center)
                        .tooltip_text("Its chat is waiting for your answer")
                        .build(),
                );
            }
            if live.unpublished {
                marks.append(
                    &gtk::Box::builder()
                        .css_classes(["env-unpublished"])
                        .valign(gtk::Align::Center)
                        .tooltip_text("Work here that no other checkout has")
                        .build(),
                );
            }
            // Only the STALLED warning survives here. "Waiting for your
            // review" is a stage now and wears the eye in the leading slot
            // (David, 2026-09-09: "'needs review' is a primary state that
            // should have its own icon … there should be no need for an
            // eye icon elsewhere on the row"), and "you have ruled on this
            // one" is what Finished and Declined already say — its glyph
            // was `emblem-ok-symbolic`, which this icon theme does not
            // even have, so it had been drawing nothing at all.
            //
            // Stalled is none of those: it is not a review state anybody
            // asked for, it is "idle, holding commits nobody else has a
            // copy of" — a warning about destroying it, and the one thing
            // on this row that no stage carries.
            if live.review == ReviewMark::Stalled {
                marks.append(
                    &gtk::Image::builder()
                        .icon_name("dialog-warning-symbolic")
                        .css_classes(["env-review-stalled"])
                        .pixel_size(12)
                        .valign(gtk::Align::Center)
                        .tooltip_text(
                            "Idle, holding commits nobody else has a copy of, and never \
                             published — check before destroying",
                        )
                        .build(),
                );
            }
            let line = Sparkline::new();
            box_.append(&line.widget);
            sparkline = Some(line);
        }

        // Every row can be selected: the selection is what the composer is
        // on, and for a row with an environment also where the panes aim.
        let widget = gtk::ListBoxRow::builder()
            .child(&box_)
            .activatable(row.is_issue())
            .selectable(true)
            .build();
        // The review rail follows the STAGE, not the raw mark. An
        // environment can be flagged while its issue has already been
        // completed, and the row then wore the "waiting for your review"
        // rail over a finished tick — two contradictory claims about the
        // same work (David, 2026-09-09: "they shouldn't be marked for
        // review if they're marked complete").
        let rail = match standing.stage {
            Stage::Review => Some("review-flagged"),
            Stage::Finished | Stage::Declined => Some("review-settled"),
            _ => row
                .live
                .as_ref()
                .filter(|live| live.review == ReviewMark::Stalled)
                .and_then(|live| live.review.css()),
        };
        if let Some(class) = rail {
            widget.add_css_class(class);
        }

        if row.reorderable() {
            let source = gtk::DragSource::builder()
                .actions(gtk::gdk::DragAction::MOVE)
                .build();
            let id = row.id.clone();
            source.connect_prepare(move |_, _, _| {
                Some(gtk::gdk::ContentProvider::for_value(&id.to_value()))
            });
            let dragged = widget.downgrade();
            source.connect_drag_begin(move |source, _| {
                let Some(row) = dragged.upgrade() else { return };
                source.set_icon(Some(&gtk::WidgetPaintable::new(Some(&row))), 0, 0);
                row.add_css_class("dragging");
            });
            let dragged = widget.downgrade();
            source.connect_drag_end(move |_, _, _| {
                if let Some(row) = dragged.upgrade() {
                    row.remove_css_class("dragging");
                }
            });
            let dragged = widget.downgrade();
            source.connect_drag_cancel(move |_, _, _| {
                if let Some(row) = dragged.upgrade() {
                    row.remove_css_class("dragging");
                }
                false
            });
            widget.add_controller(source);

            let target =
                gtk::DropTarget::new(glib::types::Type::STRING, gtk::gdk::DragAction::MOVE);
            {
                let weak = Rc::downgrade(self);
                let onto = widget.downgrade();
                target.connect_motion(move |_, _, y| {
                    if let Some(panel) = weak.upgrade() {
                        panel.clear_drop_marks();
                    }
                    if let Some(row) = onto.upgrade() {
                        row.add_css_class(mark_for(&row, y));
                    }
                    gtk::gdk::DragAction::MOVE
                });
            }
            {
                let weak = Rc::downgrade(self);
                target.connect_leave(move |_| {
                    if let Some(panel) = weak.upgrade() {
                        panel.clear_drop_marks();
                    }
                });
            }
            {
                let weak = Rc::downgrade(self);
                let onto_id = row.id.clone();
                let onto = widget.downgrade();
                target.connect_drop(move |_, value, _, y| {
                    let (Some(panel), Some(row)) = (weak.upgrade(), onto.upgrade()) else {
                        return false;
                    };
                    panel.clear_drop_marks();
                    let Ok(dragged) = value.get::<String>() else {
                        return false;
                    };
                    panel.drop_onto(&dragged, &onto_id, mark_for(&row, y) == "drop-below");
                    true
                });
            }
            widget.add_controller(target);
        }

        // EVERY row carries the menu, the primary's included. It used to
        // be the issues' alone, because everything in it was an issue's;
        // the environment items that arrived with the console's `⋮` menu
        // (2026-09-06) belong to any row that HAS an environment, and the
        // primary is exactly that — an environment with no issue. What
        // the menu offers is decided per row (`show_context_menu`).
        {
            let context = gtk::GestureClick::builder().button(3).build();
            let weak = Rc::downgrade(self);
            let id = row.id.clone();
            let anchor = widget.downgrade();
            context.connect_pressed(move |_, _, x, y| {
                if let (Some(panel), Some(row)) = (weak.upgrade(), anchor.upgrade()) {
                    panel.show_context_menu(&row, &id, Some((x, y)));
                }
            });
            widget.add_controller(context);

            let keys = gtk::EventControllerKey::new();
            let weak = Rc::downgrade(self);
            let id = row.id.clone();
            let anchor = widget.downgrade();
            keys.connect_key_pressed(move |_, key, _, state| {
                let asked = key == gtk::gdk::Key::Menu
                    || (key == gtk::gdk::Key::F10
                        && state.contains(gtk::gdk::ModifierType::SHIFT_MASK));
                if !asked {
                    return glib::Propagation::Proceed;
                }
                if let (Some(panel), Some(row)) = (weak.upgrade(), anchor.upgrade()) {
                    panel.show_context_menu(&row, &id, None);
                }
                glib::Propagation::Stop
            });
            widget.add_controller(keys);
        }
        widget.set_tooltip_text(Some(&row.tooltip()));
        (widget, sparkline)
    }

    /// The row's menu, in three sections by what they act on: where the
    /// issue SITS (the four moves), what the issue IS (Edit, Decline,
    /// Delete), and what its ENVIRONMENT is (Open Review, Rename, Nuke).
    ///
    /// The environment section came off the console's `⋮` menu when its
    /// environment tab was dissolved (2026-09-06). Start / Stop / Rebuild
    /// did not come with it: those are the intervention bar's buttons, on
    /// the same subject, and one gesture per action is the rule this panel
    /// already follows. What is here is what the bar has no room for and
    /// what only makes sense pointed at a particular row.
    ///
    /// A row with no environment gets no environment section — not a
    /// disabled one. The rest of the menu disables rather than hides,
    /// because an action that does not apply to THIS issue still exists;
    /// but "this row has no container at all" is a different statement,
    /// and three greyed items saying it is a paragraph where a silence
    /// would do. The primary row is the mirror image: it has an
    /// environment and no issue, so it gets that section and none of the
    /// issue ones.
    ///
    /// Built per summoning, and every item's closure holds the ISSUE ID (or
    /// the environment). The list is rebuilt by every write and by every
    /// refresh, so an index captured here would name a different row by the
    /// time it was used — which is exactly the defect the buttons this
    /// replaced had. The position is looked up now, and only to decide what
    /// is available.
    fn show_context_menu(
        self: &Rc<Self>,
        anchor: &gtk::ListBoxRow,
        id: &str,
        at: Option<(f64, f64)>,
    ) {
        use gtk::gio;

        let (available, is_issue, environment) = {
            let shown = self.shown.borrow();
            let Some(row) = shown.iter().find(|row| row.id == id) else {
                return;
            };
            let band: Vec<&Row> = shown
                .iter()
                .filter(|other| other.reorderable() && other.group() == row.group())
                .collect();
            let available = match band.iter().position(|other| other.id == id) {
                Some(at) if row.reorderable() => moves(at, band.len()),
                _ => Moves {
                    up: false,
                    down: false,
                    top: false,
                    bottom: false,
                },
            };
            (available, row.is_issue(), row.live.clone())
        };

        let actions = gio::SimpleActionGroup::new();
        let add_action = |name: &str, enabled: bool, callback: Box<dyn Fn() + 'static>| {
            let action = gio::SimpleAction::new(name, None);
            action.set_enabled(enabled);
            action.connect_activate(move |_, _| callback());
            actions.add_action(&action);
        };

        let menu = gio::Menu::new();
        if is_issue {
            // The id first, before anything that changes the issue: it is
            // what gets pasted into Dispatch to talk about this issue, and
            // the transcript draws it back as the issue's pill (David,
            // 2026-09-16: "I should be able to paste it into the Dispatch
            // composer. When I send it, my message should show the issue
            // pill in the history").
            let copy_section = gio::Menu::new();
            copy_section.append(Some("Copy ID"), Some("row.copy-id"));
            let anchor = anchor.clone();
            let id_text = id.to_string();
            add_action(
                "copy-id",
                true,
                Box::new(move || {
                    let _ = crate::copy::whole(&anchor, &id_text);
                }),
            );
            menu.append_section(None, &copy_section);
        }
        if is_issue {
            let move_section = gio::Menu::new();
            for (name, label, direction, enabled) in [
                ("move-top", "Move to Top", IssueMove::Top, available.top),
                ("move-up", "Move Up", IssueMove::Up, available.up),
                ("move-down", "Move Down", IssueMove::Down, available.down),
                (
                    "move-bottom",
                    "Move to Bottom",
                    IssueMove::Bottom,
                    available.bottom,
                ),
            ] {
                move_section.append(Some(label), Some(&format!("row.{name}")));
                let panel = self.clone();
                let id = id.to_string();
                add_action(
                    name,
                    enabled,
                    Box::new(move || panel.move_issue(&id, direction)),
                );
            }
            menu.append_section(None, &move_section);
        }

        // Whether this issue has already ended, either way. Read off the
        // stored resolution rather than the derived state, because they
        // answer this one identically — `Queued` and `Active` are both
        // `Resolution::Open` — and the stored field is the one the write
        // below will actually be compare-and-swapping.
        let resolved = self
            .issues
            .borrow()
            .iter()
            .find(|issue| issue.id == id)
            .is_some_and(|issue| issue.resolution.is_resolved());

        if is_issue {
            let edit_section = gio::Menu::new();
            edit_section.append(Some("Edit…"), Some("row.edit"));
            // Decline sits above Delete because the two are the same gesture
            // with opposite consequences, and the choice should be one item
            // apart: declining KEEPS the record — the issue, its body, its
            // comments, and a new one saying it was decided against — while
            // deleting takes the id away and with it any way to find out that
            // the idea was ever had. It asks nothing, because unlike a delete
            // it is undoable: reopening is an edit away. Hence no ellipsis
            // either, where Delete earns one by stopping to confirm.
            edit_section.append(Some("Decline"), Some("row.decline"));
            edit_section.append(Some("Delete…"), Some("row.delete"));
            menu.append_section(None, &edit_section);
            {
                let panel = self.clone();
                let id = id.to_string();
                add_action("edit", true, Box::new(move || panel.edit_issue(&id)));
            }
            {
                // Insensitive on an issue that already ended: declining a
                // completed one is meaningless, and declining a declined one
                // twice is a second comment saying what the first said. It
                // stays in the menu rather than vanishing, for the same reason
                // the dead moves do — an item that disappears teaches a
                // different menu each time.
                let panel = self.clone();
                let id = id.to_string();
                add_action("decline", !resolved, Box::new(move || panel.decline(&id)));
            }
            {
                let panel = self.clone();
                let id = id.to_string();
                // Deleting is the bar's trash, held: the menu item brings
                // the row to it and says so, rather than deleting on a
                // click nobody can take back.
                add_action(
                    "delete",
                    true,
                    Box::new(move || {
                        panel.reveal_issue(&id);
                        panel.toast(format!(
                            "To delete {id}, hold the trash button under the list for {} seconds",
                            crate::holdbutton::HOLD.as_secs()
                        ));
                    }),
                );
            }
        }

        // The environment section, for any row that HAS one — the primary
        // included, which is the row with an environment and no issue.
        //
        // Open Review leads it: judging before looking is the thing the
        // whole review lifecycle exists to prevent, so the way TO the work
        // sits above the ways of ending it. It is offered only once the
        // environment has left `Working`, because that is when a branch of
        // record exists to review. Destroy is not here — it is the header's
        // Delete on a row with an environment, and one gesture per action
        // is this panel's rule.
        if let Some(live) = environment {
            let env_section = gio::Menu::new();
            // Not `!= ReviewMark::None`: `Stalled` is still `Working` under
            // the persisted state, so there is no flagged or settled branch
            // of record yet to open a review against.
            if matches!(live.review, ReviewMark::Flagged | ReviewMark::Settled) {
                env_section.append(Some("Open Review"), Some("row.open-review"));
                let panel = self.clone();
                let env = live.env.clone();
                add_action(
                    "open-review",
                    true,
                    Box::new(move || {
                        if let Some(hook) = panel.on_open_review.borrow().as_ref() {
                            hook(env.clone());
                        }
                    }),
                );
            }
            // Rename is the one thing the clone directory cannot say. Not
            // the primary's: its name is "Personal" and that is not a
            // preference, it is the answer to "whose checkout is this".
            if !live.primary {
                env_section.append(Some("Rename…"), Some("row.rename"));
                let panel = self.clone();
                let env = live.env.clone();
                add_action(
                    "rename",
                    true,
                    Box::new(move || {
                        if let Some(hook) = panel.on_rename.borrow().as_ref() {
                            hook(env.clone());
                        }
                    }),
                );
            }
            // Nuke applies to every environment, the primary's included:
            // its container and image are the IDE's to rebuild, and the
            // checkout — which is the part that is the user's — is
            // untouched. It asks first, and says what it keeps.
            env_section.append(Some("Nuke…"), Some("row.nuke"));
            {
                let panel = self.clone();
                let env = live.env.clone();
                add_action(
                    "nuke",
                    true,
                    Box::new(move || {
                        if let Some(hook) = panel.on_nuke.borrow().as_ref() {
                            hook(env.clone());
                        }
                    }),
                );
            }
            menu.append_section(None, &env_section);
        }

        let popover = gtk::PopoverMenu::from_model(Some(&menu));
        // A probe target of its own: `filetree.backlog-menu` (ui_probe.rs).
        // A popover is its own native surface, so a shot of the pane
        // BEHIND it does not contain it — the menu has to be named to be
        // photographed.
        popover.set_widget_name("backlog-menu");
        popover.insert_action_group("row", Some(&actions));
        popover.set_parent(anchor);
        popover.set_has_arrow(false);
        if let Some((x, y)) = at {
            popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        }
        {
            let weak = Rc::downgrade(self);
            popover.connect_closed(move |popover| {
                let popover = popover.clone();
                let weak = weak.clone();
                glib::idle_add_local_once(move || {
                    if popover.parent().is_some() {
                        popover.unparent();
                    }
                    // A render that arrived while the menu was up waited
                    // for it; the list catches up now.
                    if let Some(panel) = weak.upgrade() {
                        if panel.render_deferred.replace(false) {
                            panel.rerender();
                        }
                    }
                });
            });
        }
        // Tracked so a rebuild can close it before the row it hangs off is
        // disposed under it — the file tree tracks its own for the same
        // reason, and this list rebuilds far more often.
        *self.open_menu.borrow_mut() = Some(popover.clone().upcast::<gtk::Popover>().downgrade());
        popover.popup();
    }

    /// Take down an open row menu. A rebuild disposes the row it is
    /// anchored to, and a popover whose anchor died is a GTK warning at
    /// best and a menu acting on a vanished row at worst.
    fn close_context_menu(&self) {
        if let Some(popover) = self.open_menu.borrow_mut().take().and_then(|w| w.upgrade()) {
            popover.popdown();
            // Now, not on the closed signal's idle: the caller is about to
            // take the row apart, and a row finalized with a popover still
            // parented to it is a crash (GTK says so, then segfaults).
            popover.unparent();
        }
    }

    fn menu_is_open(&self) -> bool {
        self.open_menu
            .borrow()
            .as_ref()
            .is_some_and(|menu| menu.upgrade().is_some())
    }

    /// Clear every row's drop indicator. Cheap (the list is capped at what
    /// fits in a flank) and unconditional, because a drag that left one
    /// behind would point at a gap the row is not going to land in.
    fn clear_drop_marks(&self) {
        let mut child = self.list.first_child();
        while let Some(row) = child {
            row.remove_css_class("drop-above");
            row.remove_css_class("drop-below");
            child = row.next_sibling();
        }
    }

    /// Commit a drag: `dragged` lands on the side of `onto` the pointer was
    /// nearest. A drop on itself, or into the gap it already fills, is not
    /// a write — [`drop_index`] is what decides that, and it says `None`.
    fn drop_onto(self: &Rc<Self>, dragged: &str, onto: &str, below: bool) {
        let issues = self.issues.borrow();
        let (Some(from), Some(at)) = (
            issues.iter().position(|issue| issue.id == dragged),
            issues.iter().position(|issue| issue.id == onto),
        ) else {
            return;
        };
        drop(issues);
        let Some(to) = drop_index(from, at, below) else {
            return;
        };
        let was = self.reorder_to(dragged, to);
        let id = dragged.to_string();
        self.write(was, move |git| git.issue_reorder(&id, to).map(|_| ()));
    }

    /// Rebuild the list even though the model did not move — the delete
    /// confirmation and the in-flight guard are row state, not issue state.
    fn rerender(self: &Rc<Self>) {
        self.close_context_menu();
        self.shown.borrow_mut().clear();
        self.render();
    }

    // --- the composer ----------------------------------------------------

    /// The backlog's answer to the one query (search.rs): rows that match
    /// stay, rows with a hit inside their environment stay with a count,
    /// the rest hide — or dim, when the ghost is on.
    pub fn attach_search(self: &Rc<Self>, search: &Rc<crate::search::Search>) {
        *self.search.borrow_mut() = Some(Rc::downgrade(search));
        let weak = Rc::downgrade(self);
        search.subscribe("backlog", move |query, _| {
            let Some(panel) = weak.upgrade() else { return };
            *panel.query.borrow_mut() = query.clone();
            panel.inner_hits.borrow_mut().clear();
            panel.searching.set_visible(false);
            panel.rerender();
        });
        // A Tab stop of its own: the rows lit in place, never selected —
        // selection here is the environment the panes are aimed at.
        let stepper = crate::search::ListStepper::new(&self.list);
        search.register_stepper(crate::search::Panel::Backlog, move |step| {
            stepper.step(step)
        });
        search.register_placeholder(crate::search::Panel::Backlog, &self.results);
        crate::search::Search::tab_switches_panels(&self.list, search);
    }

    /// Hits inside environments (chats, terminals), as they land; `done`
    /// of `total` environments have answered. The rule in the header shows
    /// the progress and goes when the last one lands.
    pub fn set_inner_hits(
        self: &Rc<Self>,
        hits: HashMap<String, usize>,
        done: usize,
        total: usize,
    ) {
        if self.query.borrow().is_empty() {
            return;
        }
        let finished = done >= total;
        self.searching.set_value(if total == 0 {
            1.0
        } else {
            done as f64 / total as f64
        });
        self.searching.set_visible(!finished);
        if *self.inner_hits.borrow() != hits {
            *self.inner_hits.borrow_mut() = hits;
            self.rerender();
        } else if finished {
            // Nothing new to draw, but the banner said "searching…".
            self.rerender();
        }
    }

    /// Whether the last word on the guest image was that it is ready — or
    /// that nothing was ever said, which is how every machine that has its
    /// image starts.
    fn guest_image_ready(&self) -> bool {
        self.guest_fetch_last
            .borrow()
            .as_ref()
            .is_none_or(|(_, fetch, _)| fetch.phase == taste_core::GuestImagePhase::Ready)
    }

    /// The window's: how to re-read where the guest image stands from the
    /// disk, off the main thread, and call [`Self::set_guest_image`] with
    /// the answer.
    pub fn set_on_freshen_guest_image(&self, hook: impl Fn() + 'static) {
        *self.on_freshen_guest_image.borrow_mut() = Some(Rc::new(hook));
    }

    fn freshen_guest_image(&self) {
        let hook = self.on_freshen_guest_image.borrow().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Where the guest image stands. Shown while a phase is under way,
    /// hidden once it is ready or when there is nothing; the tooltip
    /// carries the numbers, the rate, and the time left, computed from the
    /// readings as they arrive.
    pub fn set_guest_image(self: &Rc<Self>, fetch: &taste_core::GuestImageFetch) {
        use taste_core::GuestImagePhase;
        let now = std::time::Instant::now();
        // Bytes per second, smoothed: one reading's rate is noise, and the
        // time left a reader wants is the trend's.
        let rate = {
            let last = self.guest_fetch_last.borrow();
            match &*last {
                Some((at, previous, previous_rate))
                    if previous.phase == fetch.phase && fetch.done >= previous.done =>
                {
                    let seconds = now.duration_since(*at).as_secs_f64();
                    if seconds > 0.0 {
                        let instant = (fetch.done - previous.done) as f64 / seconds;
                        if *previous_rate > 0.0 {
                            0.7 * previous_rate + 0.3 * instant
                        } else {
                            instant
                        }
                    } else {
                        *previous_rate
                    }
                }
                _ => 0.0,
            }
        };
        *self.guest_fetch_last.borrow_mut() = Some((now, fetch.clone(), rate));

        if !fetch.phase.active() {
            self.guest_fetch_box.set_visible(false);
            if let Some(timer) = self.guest_fetch_timer.borrow_mut().take() {
                timer.remove();
            }
            return;
        }
        match fetch.fraction() {
            Some(fraction) => {
                self.guest_fetch.set_value(fraction);
                self.guest_fetch.remove_css_class("indeterminate");
            }
            None => {
                self.guest_fetch.set_value(1.0);
                self.guest_fetch.add_css_class("indeterminate");
            }
        }
        let mib = |bytes: u64| format!("{:.0} MiB", bytes as f64 / (1024.0 * 1024.0));
        let progress = match fetch.fraction() {
            Some(fraction) => format!(
                "{} of {} ({:.0}%)",
                mib(fetch.done),
                mib(fetch.total),
                fraction * 100.0
            ),
            None => String::new(),
        };
        let pace = if rate > 0.0 && fetch.done < fetch.total {
            let left = (fetch.total - fetch.done) as f64 / rate;
            let left = if left >= 90.0 {
                format!("about {:.0} min left", (left / 60.0).ceil())
            } else {
                format!("about {:.0} s left", left.ceil())
            };
            format!(", {:.1} MiB/s, {left}", rate / (1024.0 * 1024.0))
        } else {
            String::new()
        };
        let tooltip = match fetch.phase {
            GuestImagePhase::Fetching => format!(
                "Fetching Fedora CoreOS {}, the image this machine's VMs boot: {progress}{pace}.                  Once per machine, digest-checked, into ~/.local/share/taste-ide/guests/.",
                fetch.release
            ),
            GuestImagePhase::Decompressing => format!(
                "Decompressing Fedora CoreOS {} into the base image every VM overlays:                  {progress}{pace}.",
                fetch.release
            ),
            GuestImagePhase::Verifying => format!(
                "Verifying Fedora CoreOS {} against its pinned digest: {progress}{pace}.",
                fetch.release
            ),
            GuestImagePhase::Preparing => format!(
                "Preparing the base every VM boots from out of Fedora CoreOS {}: a VM of its \
                 own, the files service's image built in it, then compressed. Once per release.",
                fetch.release
            ),
            GuestImagePhase::Absent | GuestImagePhase::Ready => String::new(),
        };
        self.guest_fetch_box.set_tooltip_text(Some(&tooltip));
        self.guest_fetch_box.set_visible(true);
        // Freshen once a second while it is up, from the disk: a fetch the
        // registry has stopped reporting still shows its truth.
        if self.guest_fetch_timer.borrow().is_none() {
            let weak = Rc::downgrade(self);
            let timer = glib::timeout_add_local(Duration::from_secs(1), move || {
                let Some(panel) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if !panel.guest_fetch_box.is_visible() {
                    *panel.guest_fetch_timer.borrow_mut() = None;
                    return glib::ControlFlow::Break;
                }
                // The disk cannot tell a check from an unpack that has
                // finished — the part file is whole in both — so while
                // the check reports, the disk is not asked.
                let verifying = panel
                    .guest_fetch_last
                    .borrow()
                    .as_ref()
                    .is_some_and(|(_, fetch, _)| fetch.phase == GuestImagePhase::Verifying);
                if !verifying {
                    panel.freshen_guest_image();
                }
                glib::ControlFlow::Continue
            });
            *self.guest_fetch_timer.borrow_mut() = Some(timer);
        }
    }

    /// `TASTE_PROBE_GUEST_FETCH=612/976`: the indicator posed that far into
    /// a fetch (MiB), with a rate behind it so the tooltip has a pace.
    pub fn seed_guest_fetch_for_probe(self: &Rc<Self>, done_mib: u64, total_mib: u64) {
        let fetch = |done: u64| taste_core::GuestImageFetch {
            release: crate::GUEST_RELEASE_FOR_PROBE.to_string(),
            phase: taste_core::GuestImagePhase::Fetching,
            done: done * 1024 * 1024,
            total: total_mib * 1024 * 1024,
        };
        // Two readings a second apart, so the rate is a number.
        let earlier = fetch(done_mib.saturating_sub(40));
        *self.guest_fetch_last.borrow_mut() = Some((
            std::time::Instant::now() - Duration::from_secs(1),
            earlier,
            0.0,
        ));
        self.set_guest_image(&fetch(done_mib));
        if let Some(timer) = self.guest_fetch_timer.borrow_mut().take() {
            timer.remove();
        }
    }

    /// Ctrl+Shift+I: dictate a new issue into the field, or stop and
    /// transcribe. The field is the new-issue field, so what is said becomes
    /// a title and a body the user reads before pressing Create — and the
    /// panel opens for it if it is not up.
    /// The issue the selected row is, if the selection is on one.
    fn selected_issue(&self) -> Option<String> {
        let row = self.list.selected_row()?;
        let index = usize::try_from(row.index()).ok()?;
        self.listed.borrow().get(index)?.issue.clone()
    }

    /// The selected row's environment — the primary's included, which is
    /// the row with an environment and no issue.
    fn selected_env(&self) -> Option<EnvironmentId> {
        let row = self.list.selected_row()?;
        let index = usize::try_from(row.index()).ok()?;
        self.listed.borrow().get(index)?.env.clone()
    }

    /// What the intervention bar acts on: the checked rows, or — when
    /// nothing is checked — the selected one.
    ///
    /// Checks win over the selection when there are any, because checking
    /// is the deliberate act: the selection moves whenever the user looks
    /// at a row, and an intervention aimed at "whatever I last clicked"
    /// while three rows sit checked would be a surprise (David, 2026-09-09:
    /// "if nothing is checked, show and have the intervention bar apply to
    /// the current selected item").
    ///
    /// Ids, resolved against `shown`, so a check on a row that has since
    /// gone simply stops counting.
    fn target_ids(&self) -> Vec<String> {
        let selected = self.selected_issue();
        let selected_env = self.selected_env();
        let shown = self.shown.borrow();
        let selected_id = shown
            .iter()
            .find(|row| {
                selected.as_deref() == Some(row.id.as_str())
                    || match (&selected_env, &row.live) {
                        (Some(env), Some(live)) => live.env == *env,
                        _ => false,
                    }
            })
            .map(|row| row.id.as_str());
        targets_of(&shown, &self.checked.borrow(), selected_id)
    }

    /// TASTE_PROBE_HOLD only: the trash held `progress` of the way to
    /// confirming — the completion ring, which a screenshot cannot
    /// otherwise catch.
    #[doc(hidden)]
    pub fn seed_hold_for_probe(&self, progress: f64) {
        self.delete_button.pose_for_probe(progress);
    }

    /// TASTE_PROBE_CHECKED only: mark rows for the intervention bar.
    ///
    /// Checking is a HOVER gesture, and a screenshot has no pointer — but
    /// the checked state is the one that persists and the one the bar is
    /// really about, so this is what a frame of the feature has to pose:
    /// the boxes in the slots the status glyphs came out of, and the bar
    /// naming how many.
    pub fn seed_checked_for_probe(self: &Rc<Self>, ids: &[&str]) {
        {
            let mut checked = self.checked.borrow_mut();
            for id in ids {
                checked.insert((*id).to_string());
            }
        }
        self.rerender();
    }

    /// Show the boxes on every row, or on none — the list is either in a
    /// checking mood or it is not.
    ///
    /// A half-checked list that showed a box only where it was checked
    /// made the other rows look unavailable, when any of them can be
    /// checked too. Rows under the pointer are handled by their own motion
    /// controller; this is the resting state.
    fn sync_check_slots(&self) {
        let checking = !self.checked.borrow().is_empty();
        for stack in self.check_slots.borrow().iter() {
            let checked_here = stack
                .child_by_name("check")
                .and_then(|child| child.downcast::<gtk::CheckButton>().ok())
                .is_some_and(|check| check.is_active());
            stack.set_visible_child_name(if checking || checked_here {
                "check"
            } else {
                "status"
            });
        }
    }

    /// Give every listed row from `from` to `to`, in the order the list
    /// shows them, the state `checked` — the shift-click's range. The boxes
    /// are redrawn after this handler returns, not inside it: the box being
    /// toggled is one of the rows a render rebuilds.
    fn check_range(self: &Rc<Self>, from: &str, to: &str, checked: bool) {
        let ids: Vec<String> = self.listed.borrow().iter().map(|l| l.id.clone()).collect();
        let Some(range) = shift_range(&ids, from, to) else {
            return;
        };
        {
            let mut set = self.checked.borrow_mut();
            for id in range {
                if checked {
                    set.insert(id.clone());
                } else {
                    set.remove(id);
                }
            }
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(panel) = weak.upgrade() {
                panel.rerender();
            }
        });
    }

    /// Forget every check. Called when an intervention has run: the marks
    /// said what to act on, the acting is done, and leaving them set is how
    /// a second press acts on a batch nobody meant to name twice.
    fn clear_checks(self: &Rc<Self>) {
        *self.check_anchor.borrow_mut() = None;
        if self.checked.borrow().is_empty() {
            return;
        }
        self.checked.borrow_mut().clear();
        self.rerender();
    }

    /// The bar's buttons and its subject line, from whatever it is aimed
    /// at: Start a queued issue, Stop a running environment, Rebuild any
    /// environment, Delete any issue. The primary row is found by its
    /// environment, since it has no issue — Stop and Rebuild apply to it
    /// like any other (David, 2026-09-06: "Rebuild doesn't seem to be
    /// enabling when I select my personal environment").
    ///
    /// A button is live when the action applies to **at least one** of the
    /// targets, and it then acts on every target it applies to. The
    /// alternative — all-or-nothing — would grey out Stop because one of
    /// four checked environments happens to be down already, which is a
    /// rule nobody wants to have to work out from a disabled button.
    fn sync_actions(&self) {
        let ids = self.target_ids();
        let shown = self.shown.borrow();
        let rows: Vec<&Row> = shown.iter().filter(|row| ids.contains(&row.id)).collect();

        // No subject, no bar.
        self.intervention_bar.widget.set_visible(!rows.is_empty());

        let any = |f: &dyn Fn(&Row) -> bool| rows.iter().any(|row| f(row));
        self.start_button.set_sensitive(any(&|row| {
            can_start(row, taste_core::environment::Host::Local)
        }));
        self.cloud_start_button.set_sensitive(any(&|row| {
            can_start(row, taste_core::environment::Host::Cloud)
        }));
        self.stop_button.set_sensitive(any(&|row| {
            row.live
                .as_ref()
                .is_some_and(|live| matches!(live.light, Light::Green | Light::Amber))
        }));
        // Rebuild wants an environment, in any state: a stopped one is
        // rebuilt and started, a running one rebuilt in place.
        self.rebuild_button
            .set_sensitive(any(&|row| row.live.is_some()));
        // An environment to remove: any selected issue that has one, never
        // the primary's. An issue to delete: ANY issue — its environment,
        // if it has one, goes with it (David, 2026-09-23: "I should always
        // be able to delete things from the backlog. Just perform any
        // necessary cleanup of dependencies"). The MCP's issue_delete still
        // wants the environment gone first: that one is an agent's call.
        self.destroy_button.widget.set_sensitive(any(&|row| {
            row.live.as_ref().is_some_and(|live| !live.primary)
        }));
        self.delete_button
            .widget
            .set_sensitive(any(&|row| row.is_issue()));
    }

    /// The rows the bar is aimed at, cloned out so the caller can act
    /// without holding a borrow across a hook.
    fn target_rows(&self) -> Vec<Row> {
        let ids = self.target_ids();
        let shown = self.shown.borrow();
        shown
            .iter()
            .filter(|row| ids.contains(&row.id))
            .cloned()
            .collect()
    }

    /// Rebuild every target that has an environment.
    fn rebuild_selected(self: &Rc<Self>) {
        for row in self.target_rows() {
            let Some(live) = row.live else { continue };
            if let Some(hook) = self.on_rebuild.borrow().as_ref() {
                hook(live.env);
            }
        }
        self.clear_checks();
    }

    /// Start every target that is a queued issue with no environment yet.
    ///
    /// The ones that are already running are skipped rather than refused:
    /// the button is live because *something* in the selection can start,
    /// and starting the rest of a batch is what was asked for.
    fn start_selected(self: &Rc<Self>, host: taste_core::environment::Host) {
        for row in self.target_rows() {
            if !can_start(&row, host) {
                continue;
            }
            // An environment with no issue is started where it is, or moved.
            if !row.is_issue() {
                if let (Some(live), Some(hook)) = (
                    row.live.as_ref(),
                    self.on_start_environment.borrow().as_ref(),
                ) {
                    hook(live.env.clone(), host);
                }
                continue;
            }
            let issues = self.issues.borrow();
            let Some(issue) = issues.iter().find(|issue| issue.id == row.id) else {
                continue;
            };
            let (id, title, body) = (issue.id.clone(), issue.title.clone(), issue.body.clone());
            drop(issues);
            self.start(id, title, body, host);
        }
        self.clear_checks();
    }

    /// Stop every target whose container is up.
    fn stop_selected(self: &Rc<Self>) {
        for row in self.target_rows() {
            let Some(live) = row.live else { continue };
            if !matches!(live.light, Light::Green | Light::Amber) {
                continue;
            }
            if let Some(hook) = self.on_stop.borrow().as_ref() {
                hook(live.env);
            }
        }
        self.clear_checks();
    }

    /// Delete every selected issue that has no environment; the hold on
    /// the trash was the confirmation. One that still has an environment
    /// is not deleted — its environment goes first, through the slashed
    /// container beside this button — and a toast says so.
    /// Delete every selected issue, and first the environment each one
    /// has — its clone, container, and volumes, as Remove takes them; the
    /// hold on the trash was the confirmation for both. The primary's
    /// environment is never an issue's to take.
    fn delete_selected(self: &Rc<Self>) {
        for row in self.target_rows().into_iter().filter(Row::is_issue) {
            if let Some(live) = &row.live {
                if !live.primary {
                    if let Some(hook) = self.on_destroy.borrow().as_ref() {
                        hook(live.env.clone());
                    }
                }
            }
            self.delete(&row.id);
        }
        self.clear_checks();
    }

    /// Remove every selected issue's environment; the hold on the slashed
    /// container was the confirmation. The registry reports what went —
    /// the clone, the container, the volumes, the claim handed back — in
    /// the toast the console raises.
    fn destroy_selected(self: &Rc<Self>) {
        for row in self.target_rows() {
            let Some(live) = row.live else { continue };
            if live.primary {
                continue;
            }
            if let Some(hook) = self.on_destroy.borrow().as_ref() {
                hook(live.env);
            }
        }
        self.clear_checks();
    }

    /// A word to the window's toast, when the window gave this panel one.
    fn toast(&self, text: String) {
        if let Some(hook) = self.on_toast.borrow().as_ref() {
            hook(text);
        }
    }

    /// The menu's Edit: a composer with the issue's text and Save as its
    /// pill, in the slot under the list — the same place a new issue is
    /// written, never the same widget: the New issue composer may hold a
    /// half-written issue, and this one goes with the panel. It used to be
    /// a popover on the row (David, 2026-09-06: "For adding a new/editing
    /// an existing backlog issue, it should pop up at the bottom of the
    /// backlog").
    fn edit_issue(self: &Rc<Self>, id: &str) {
        let text = {
            let issues = self.issues.borrow();
            let Some(record) = issues.iter().find(|record| record.id == id) else {
                return;
            };
            if record.body.trim().is_empty() {
                record.title.clone()
            } else {
                format!("{}\n\n{}", record.title, record.body)
            }
        };
        let cancel = gtk::Button::builder().label("Cancel").build();
        let composer =
            crate::composer::Composer::new(&self.workspace, "Save", std::slice::from_ref(&cancel));
        composer.set_text(&text);
        composer.set_primary_ready(true);
        let content = self.open_panel(&format!("Editing {id}"));
        // A probe target of its own: `filetree.backlog-editor` (ui_probe.rs).
        content.set_widget_name("backlog-editor");
        content.append(&composer.widget);
        {
            let weak_composer = Rc::downgrade(&composer);
            composer.set_on_change(move || {
                if let Some(composer) = weak_composer.upgrade() {
                    let ready = split_issue_text(&composer.text()).is_some();
                    composer.set_primary_ready(ready);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            cancel.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.close_panel();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            let editor = composer.clone();
            let id = id.to_string();
            composer.primary.connect_clicked(move |_| {
                let Some(panel) = weak.upgrade() else { return };
                let Some((title, body)) = split_issue_text(&editor.text()) else {
                    return;
                };
                let attachments: Vec<NewAttachment> = editor
                    .take_attachments()
                    .into_iter()
                    .filter_map(|attachment| attachment.as_file())
                    .map(|(name, bytes)| NewAttachment { name, bytes })
                    .collect();
                panel.close_panel();
                panel.edit(id.clone(), title, body, attachments);
            });
        }
        {
            let keys = gtk::EventControllerKey::new();
            let primary = composer.primary.clone();
            keys.connect_key_pressed(move |_, key, _, state| {
                let enter = key == gtk::gdk::Key::Return || key == gtk::gdk::Key::KP_Enter;
                if enter && state.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
                    if primary.is_sensitive() {
                        primary.emit_clicked();
                    }
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            composer.entry.add_controller(keys);
        }
        composer.entry.grab_focus();
    }

    /// Whether File may act: a title, or something attached.
    /// Whether `id` is an issue on the backlog.
    pub fn has_issue(&self, id: &str) -> bool {
        self.issues.borrow().iter().any(|issue| issue.id == id)
    }

    /// Start the issue `id` on `host`, as the bar's Start does: its
    /// environment made, or started where it is. For a call to action that
    /// is not the bar.
    pub fn start_issue_by_id(&self, id: &str, host: taste_core::environment::Host) {
        if let Some(issue) = self.started_issue(id, host) {
            self.start(issue.id, issue.title, issue.body, host);
        }
    }

    /// Issue `id` as a Start hands it to the window, if the backlog has it.
    pub fn started_issue(
        &self,
        id: &str,
        host: taste_core::environment::Host,
    ) -> Option<StartedIssue> {
        self.issues
            .borrow()
            .iter()
            .find(|issue| issue.id == id)
            .map(|issue| StartedIssue {
                id: issue.id.clone(),
                title: issue.title.clone(),
                body: issue.body.clone(),
                host,
            })
    }

    /// Hand a written issue to the window to start.
    fn start(&self, id: String, title: String, body: String, host: taste_core::environment::Host) {
        if let Some(hook) = self.on_start.borrow().as_ref() {
            hook(StartedIssue {
                id,
                title,
                body,
                host,
            });
        }
    }

    // --- writes ----------------------------------------------------------
    //
    // Every one of these is the same shape: go insensitive, do the git work
    // in `spawn_blocking` against a workspace discovered on that thread,
    // then ask for a refresh. The compare-and-swap retry lives in
    // `taste-git` and re-reads the winner's list, so what lands here is
    // always what is really on the ref — which is why the optimistic half
    // is safe: the refresh is the correction.

    fn move_issue(self: &Rc<Self>, id: &str, direction: IssueMove) {
        let to = move_target(&self.shown.borrow(), &self.issues.borrow(), id, direction);
        let Some(to) = to else { return };
        let was = self.reorder_to(id, to);
        let id = id.to_string();
        self.write(was, move |git| git.issue_reorder(&id, to).map(|_| ()));
    }

    /// Move a row in the list we are already showing, so the gesture lands
    /// before the git write does. Nothing is persisted here — this is the
    /// half-second before the refresh — so it answers with the order it
    /// replaced, which is what a failed write has to be put back to.
    fn reorder_to(self: &Rc<Self>, id: &str, to: usize) -> Option<Vec<Issue>> {
        let mut issues = self.issues.borrow_mut();
        let at = issues.iter().position(|issue| issue.id == id)?;
        if at == to || to >= issues.len() {
            return None;
        }
        let was = issues.clone();
        let issue = issues.remove(at);
        issues.insert(to, issue);
        drop(issues);
        self.render();
        Some(was)
    }

    fn delete(self: &Rc<Self>, id: &str) {
        let id = id.to_string();
        self.write(None, move |git| git.issue_delete(&id));
    }

    /// Decline it: the issue stays, and gains a comment saying it was
    /// decided against.
    ///
    /// The author is `primary` for the same reason a filed issue's reporter
    /// is: this menu is in the user's own window, and attributing their
    /// decision to an agent's environment would be a lie the issue carries
    /// forever.
    ///
    /// Nothing to revert: a decline changes a state, not an order, so the
    /// rows it would put back are the rows already on screen.
    fn decline(self: &Rc<Self>, id: &str) {
        let id = id.to_string();
        self.write(None, move |git| {
            git.issue_decline(&id, "primary", None).map(|_| ())
        });
    }

    fn create(self: &Rc<Self>, title: String, body: String, attachments: Vec<NewAttachment>) {
        let (for_write, filed) = ((title.clone(), body.clone()), title);
        self.write_then(
            None,
            move |git| {
                // The reporter is the user's own checkout: this composer is
                // in the user's window, and attributing it to an agent's
                // environment would be a lie the issue carries forever.
                git.issue_create_with(&for_write.0, &for_write.1, &[], "primary", &attachments)
                    .map(|issue| issue.id)
            },
            move |panel, id| {
                // Show it. Creation does not write the order file, so an
                // unlisted id lands at the END of the queue (`order_ids`)
                // — under every issue already there, and out of sight in a
                // list that shows six rows. Filing something and seeing
                // nothing happen is how the user concludes it went to the
                // agent instead (David, 2026-09-08: "the issue didn't
                // immediately appear in the backlog after creation").
                *panel.reveal_next.borrow_mut() = Some(id.clone());
                // The coordinator triages what lands on the queue, and this
                // is the filer that is not an environment: the user, in
                // their own window.
                panel
                    .workspace
                    .events
                    .publish(taste_core::Event::IssueFiled {
                        id,
                        title: filed,
                        by: None,
                    });
            },
        );
    }

    fn edit(
        self: &Rc<Self>,
        id: String,
        title: String,
        body: String,
        attachments: Vec<NewAttachment>,
    ) {
        let for_write = (title, body);
        self.write_then(
            None,
            move |git| {
                let target = git.target_branch();
                let change = taste_git::IssueChange {
                    title: Some(for_write.0),
                    body: Some(for_write.1),
                    attach: attachments,
                    ..Default::default()
                };
                git.issue_update(&id, &change, &target, "primary")
                    .map(|_| ())
            },
            move |_, ()| {},
        );
    }

    /// The one write path. Off the main thread, one at a time, and every
    /// outcome ends in a refresh.
    ///
    /// `revert_to` is the order the rows had before an optimistic reorder
    /// moved them, and a failure puts it back **here** rather than trusting
    /// the refresh to. The refresh cannot do it: a write that failed left
    /// git saying exactly what it said before, and every reader of the
    /// queue — this panel and the console that feeds it — is
    /// equality-guarded, so nothing announces and the row stays where the
    /// user's gesture optimistically put it. Forever, and wrongly.
    fn write<F>(self: &Rc<Self>, revert_to: Option<Vec<Issue>>, op: F)
    where
        F: FnOnce(&taste_git::GitWorkspace) -> anyhow::Result<()> + Send + 'static,
    {
        self.write_then(revert_to, op, |_, ()| {});
    }

    /// `write`, with what the write produced handed to `then` on this
    /// thread once the ref has it — Start needs the id the store chose.
    fn write_then<T, F, D>(self: &Rc<Self>, revert_to: Option<Vec<Issue>>, op: F, then: D)
    where
        T: Send + 'static,
        F: FnOnce(&taste_git::GitWorkspace) -> anyhow::Result<T> + Send + 'static,
        D: FnOnce(&Rc<Self>, T) + 'static,
    {
        if self.writing.get() {
            // Two compare-and-swaps on one ref at once is how an order gets
            // decided by a race, so a write never runs beside another — it
            // waits its turn and runs when the one ahead finishes. It was
            // refused instead, with a toast, and a Delete of several checked
            // issues — one write each — deleted the first and refused the
            // rest (David, 2026-10-04: "The backlog is still saving the last
            // change — try again in a moment", then "wat").
            self.queued_writes
                .borrow_mut()
                .push_back(Box::new(move |panel: &Rc<Self>| {
                    panel.write_then(revert_to, op, then);
                }));
            return;
        }
        self.writing.set(true);
        self.rerender();
        let root = self.root.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let handle = crate::runtime::runtime().spawn_blocking(move || {
                let git = taste_git::GitWorkspace::discover(&root)
                    .ok_or_else(|| anyhow::anyhow!("this workspace is not a git repository"))?;
                op(&git)
            });
            let outcome = match handle.await {
                Ok(outcome) => outcome,
                Err(e) => Err(anyhow::anyhow!("the write did not finish: {e}")),
            };
            let Some(panel) = weak.upgrade() else { return };
            panel.writing.set(false);
            let produced = match outcome {
                Ok(value) => Some(value),
                Err(e) => {
                    if let Some(toast) = panel.on_toast.borrow().as_ref() {
                        toast(format!("{e:#}"));
                    }
                    // The rows moved on a promise this write did not keep.
                    if let Some(order) = revert_to {
                        *panel.issues.borrow_mut() = order;
                    }
                    None
                }
            };
            // Always: the ref is the truth, and the optimistic rows are
            // only ever a guess at it.
            if let Some(refresh) = panel.on_refresh.borrow().as_ref() {
                refresh();
            }
            panel.rerender();
            if let Some(value) = produced {
                then(&panel, value);
            }
            // The next write in line, now this one has finished.
            let next = panel.queued_writes.borrow_mut().pop_front();
            if let Some(next) = next {
                next(&panel);
            }
        });
    }

    /// TASTE_PROBE_CHECK only: open one row's context menu, as a
    /// right-click would.
    ///
    /// What is fabricated is the summoning, and only that: the menu, its
    /// sections, and which of its items this row can actually use are the
    /// real ones, built by the real code path. A drag cannot be
    /// photographed mid-flight, so the menu is what a still frame can show
    /// of what the rows DO — and it is the half a keyboard uses anyway.
    pub fn seed_menu_for_probe(self: &Rc<Self>, id: &str) {
        let index = self.listed.borrow().iter().position(|row| row.id == id);
        let Some(row) = index.and_then(|i| self.list.row_at_index(i as i32)) else {
            return;
        };
        self.show_context_menu(&row, id, None);
    }
}

/// `built`'s contents moved into `kept`, a row already in the list: its
/// child, classes, tooltip, and whether it activates. The kept row's own
/// handlers stay, which is right because each is keyed by the row's id,
/// and that is what made it the same row. Returns `kept`.
fn adopt(kept: &gtk::ListBoxRow, built: &gtk::ListBoxRow) -> gtk::ListBoxRow {
    let child = built.child();
    built.set_child(gtk::Widget::NONE);
    kept.set_child(child.as_ref());
    let classes = built.css_classes();
    let classes: Vec<&str> = classes.iter().map(|class| class.as_str()).collect();
    kept.set_css_classes(&classes);
    kept.set_tooltip_text(built.tooltip_text().as_deref());
    kept.set_activatable(built.is_activatable());
    kept.clone()
}

/// Which edge of `row` a pointer at `y` is asking to drop against. The
/// halfway line, so every point in the list belongs to exactly one gap and
/// the indicator never has to guess.
fn mark_for(row: &gtk::ListBoxRow, y: f64) -> &'static str {
    if y * 2.0 >= f64::from(row.height()) {
        "drop-below"
    } else {
        "drop-above"
    }
}

/// The activity shapes the probe fixture draws. Named after what they are
/// of, because a screenshot is judged against what it claims to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// An agent mid-task in a container that is up: a warm-up, a long
    /// noisy plateau of tool calls and output, and a tail still going.
    Working,
    /// A container building: a burst as each step completes, and nothing
    /// in between.
    Building,
    /// A person at a keyboard: saves, git refreshes, a file watcher — a
    /// low irregular trickle rather than a machine's rhythm.
    Editing,
    /// An agent that asked a question and has been waiting ever since:
    /// three events near the start of the window and nothing after them.
    ///
    /// The floor case, and it is in the fixture on purpose. Almost-nothing
    /// is the shape a sparkline is worst at and the one a fleet is most
    /// often in, so the frame that judges this widget has to contain one —
    /// a set of shots where every row is busy proves only that busy works.
    Waiting,
    /// Nothing at all. Draws no line — see [`crate::sparkline`].
    Silent,
}

/// A fabricated five-minute window. Deterministic — a screenshot that
/// differed run to run could not be judged against the last one — and
/// shaped by arithmetic rather than a table, so the wobble reads as
/// measurement instead of as decoration.
fn probe_samples(shape: Shape) -> [u16; BUCKETS] {
    let mut out = [0; BUCKETS];
    let wobble = |index: usize, spread: u16| ((index * 37) % 13) as u16 % spread.max(1);
    match shape {
        Shape::Working => {
            for (index, slot) in out.iter_mut().enumerate() {
                *slot = match index {
                    0..=7 => continue,
                    8..=17 => 5 + wobble(index, 6),
                    18..=46 => 17 + wobble(index, 13) * 2,
                    _ => 8 + wobble(index, 9),
                };
            }
        }
        Shape::Building => {
            for index in [9, 10, 24, 25, 26, 43, 57, 58] {
                out[index] = 4 + wobble(index, 8);
            }
        }
        Shape::Editing => {
            for index in [4, 5, 13, 21, 22, 23, 34, 39, 40, 51, 52, 53, 54] {
                out[index] = 2 + wobble(index, 5);
            }
        }
        Shape::Waiting => {
            // Three events, and the last of them four minutes ago: the
            // turn that ended in a question, and the silence since.
            for index in [6, 7, 15] {
                out[index] = 2 + wobble(index, 4);
            }
        }
        Shape::Silent => {}
    }
    out
}

impl BacklogPanel {
    /// TASTE_PROBE_CHECK only: the list scrolled to its foot, where the
    /// ghost row points at the composer.
    /// Bring one row into view, once the list has had a chance to lay
    /// itself out — a row appended this frame has no allocation yet, so
    /// its position is not known until the frame clock has been round.
    fn scroll_to(&self, row: &gtk::ListBoxRow) {
        let scroller = self.scroller.clone();
        let row = row.clone();
        glib::idle_add_local_once(move || {
            let Some(bounds) = row.compute_bounds(&scroller) else {
                return;
            };
            let adjustment = scroller.vadjustment();
            let top = f64::from(bounds.y()) + adjustment.value();
            let bottom = top + f64::from(bounds.height());
            // Only when it is not already whole on screen: scrolling a row
            // the user can see is a jump they did not ask for.
            if top < adjustment.value() {
                adjustment.set_value(top);
            } else if bottom > adjustment.value() + adjustment.page_size() {
                adjustment.set_value(bottom - adjustment.page_size());
            }
        });
    }

    pub fn scroll_to_foot(&self) {
        let adjustment = self.scroller.vadjustment();
        adjustment.set_value(adjustment.upper() - adjustment.page_size());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target_row(id: &str) -> Row {
        Row {
            id: id.into(),
            title: format!("issue {id}"),
            work: WorkState::Queued,
            started_by: None,
            updated: 0,
            note: None,
            live: None,
            restoring: false,
            haystack: String::new(),
            approved: false,
            issue: true,
        }
    }

    /// The buckets partition the stages the way the buttons promise:
    /// Active is everything not settled, Live and Review are slices of
    /// it, Done is the rest, and the counts on the buttons say so.
    #[test]
    fn the_status_filter_buckets_and_counts_the_stages() {
        use StatusFilter as F;
        for stage in [
            Stage::New,
            Stage::Approved,
            Stage::Starting,
            Stage::Working,
            Stage::Review,
        ] {
            assert!(F::Active.admits(stage), "{stage:?}");
            assert!(!F::Done.admits(stage), "{stage:?}");
        }
        for stage in [Stage::Finished, Stage::Declined] {
            assert!(!F::Active.admits(stage));
            assert!(F::Done.admits(stage));
        }
        assert!(F::Live.admits(Stage::Working) && F::Live.admits(Stage::Starting));
        assert!(!F::Live.admits(Stage::Review) && !F::Live.admits(Stage::New));
        assert!(F::Review.admits(Stage::Review) && !F::Review.admits(Stage::Working));
        assert_eq!(F::ALL[0], F::All);
        assert_eq!(F::ALL[1], F::Active, "Active is second, after All");

        let mut queued = target_row("i-1");
        queued.work = WorkState::Queued;
        let mut done = target_row("i-2");
        done.work = WorkState::Completed;
        let mut declined = target_row("i-3");
        declined.work = WorkState::Declined;
        let working = staged(WorkState::Working, Some(Light::Green));
        let review = staged(WorkState::Review, Some(Light::Off));
        let mut home = target_row("primary");
        home.issue = false;
        home.live = Some(Live {
            cloud: false,
            env: EnvironmentId::primary(),
            primary: true,
            light: Light::Green,
            busy: false,
            awaits_user: false,
            unpublished: false,
            review: ReviewMark::None,
            current: true,
            detail: String::new(),
            publish: String::new(),
            spend: String::new(),
            working_on: None,
        });
        let rows = vec![home, queued, working, review, done, declined];
        // All 5 · Active 3 · Live 1 · Review 1 · Done 2 — the primary is
        // not an issue and is in none of them.
        assert_eq!(filter_counts(&rows), [5, 3, 1, 1, 2]);
    }

    fn checks(ids: &[&str]) -> std::collections::HashSet<String> {
        ids.iter().map(|id| (*id).to_string()).collect()
    }

    fn staged(work: WorkState, light: Option<Light>) -> Row {
        let mut row = target_row("i-1");
        row.work = work;
        row.live = light.map(|light| Live {
            cloud: false,
            env: EnvironmentId::parse("i-1").unwrap(),
            primary: false,
            light,
            busy: false,
            awaits_user: false,
            unpublished: false,
            review: ReviewMark::None,
            current: false,
            detail: String::new(),
            publish: String::new(),
            spend: String::new(),
            working_on: None,
        });
        row
    }

    #[test]
    fn a_shift_click_spans_from_the_last_box_touched_either_way() {
        let ids: Vec<String> = ["primary", "i-1", "i-2", "i-3", "i-4"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(shift_range(&ids, "i-1", "i-3").unwrap(), &ids[1..=3]);
        // Upward from the anchor too.
        assert_eq!(shift_range(&ids, "i-4", "i-2").unwrap(), &ids[2..=4]);
        assert_eq!(shift_range(&ids, "i-2", "i-2").unwrap(), &ids[2..=2]);
        assert!(shift_range(&ids, "gone", "i-2").is_none());
    }

    /// Each Start acts where it would change something: a queued issue is
    /// made one on either; an environment on the other kind of VM is
    /// moved; one stopped where it is is started; one running where it is
    /// is left alone; the primary is never moved.
    #[test]
    fn each_start_acts_where_it_changes_something() {
        use taste_core::environment::Host::{Cloud, Local};
        let queued = staged(WorkState::Queued, None);
        assert!(can_start(&queued, Local) && can_start(&queued, Cloud));
        let running_here = staged(WorkState::Queued, Some(Light::Green));
        assert!(!can_start(&running_here, Local));
        assert!(can_start(&running_here, Cloud), "moves it to the cloud");
        let mut running_there = staged(WorkState::Queued, Some(Light::Green));
        running_there.live.as_mut().unwrap().cloud = true;
        assert!(can_start(&running_there, Local), "moves it here");
        assert!(!can_start(&running_there, Cloud));
        let stopped = staged(WorkState::Queued, Some(Light::Off));
        assert!(can_start(&stopped, Local) && can_start(&stopped, Cloud));
        let mut primary = staged(WorkState::Queued, Some(Light::Off));
        primary.live.as_mut().unwrap().primary = true;
        assert!(!can_start(&primary, Local) && !can_start(&primary, Cloud));
    }

    /// The pipeline, as positions: New → Approved → Starting → Working →
    /// Review → Finished, with Declined the one offramp (David,
    /// 2026-09-09). Rejecting at review is deliberately not a transition —
    /// "retracted at review just leaves an item in review".
    #[test]
    fn a_stage_is_a_position_and_never_a_condition() {
        // Filed, and nobody has decided anything: New. Never created
        // approved (David: "no issue should be created as approved").
        assert_eq!(
            standing_of(&staged(WorkState::Queued, None), false).stage,
            Stage::New
        );
        // ...and approved once the label says so.
        assert_eq!(
            standing_of(&staged(WorkState::Queued, None), true).stage,
            Stage::Approved
        );

        // Waiting and Failed are CONDITIONS of an agent working, not
        // places the work has got to. This is the whole point of the
        // split: the old enum listed them beside Review as though they
        // were stages.
        for work in [WorkState::Working, WorkState::Waiting, WorkState::Failed] {
            assert_eq!(
                standing_of(&staged(work, Some(Light::Green)), false).stage,
                Stage::Working,
                "{work:?}"
            );
        }
        // Stopped with an environment is work in progress that is not
        // running; without one it never started at all.
        assert_eq!(
            standing_of(&staged(WorkState::Stopped, Some(Light::Off)), false).stage,
            Stage::Working
        );
        assert_eq!(
            standing_of(&staged(WorkState::Stopped, None), false).stage,
            Stage::New
        );

        assert_eq!(
            standing_of(&staged(WorkState::Review, Some(Light::Off)), false).stage,
            Stage::Review
        );
        // Finished IS merged: this project has no "done but not in"
        // (David, 2026-09-09: "merging and finished should be combined").
        assert_eq!(
            standing_of(&staged(WorkState::Completed, None), false).stage,
            Stage::Finished
        );
        assert_eq!(
            standing_of(&staged(WorkState::Declined, None), false).stage,
            Stage::Declined
        );
    }

    /// One stage, one rendering. The glyph and its weight both come from
    /// the stage, so two rows at the same stage cannot look different —
    /// which they could when the dimming still read the old `WorkState`.
    #[test]
    fn rows_at_one_stage_are_drawn_the_same_way() {
        // Two roads to New: never filed against an environment, and
        // stopped with nothing behind it.
        let queued = standing_of(&staged(WorkState::Queued, None), false).stage;
        let stopped = standing_of(&staged(WorkState::Stopped, None), false).stage;
        assert_eq!(queued, Stage::New);
        assert_eq!(stopped, Stage::New);
        assert_eq!(state_classes(queued), state_classes(stopped));

        // Dim is "nothing decided yet" or "nothing more will happen".
        for stage in [Stage::New, Stage::Finished, Stage::Declined] {
            assert!(stage.dim(), "{stage:?}");
        }
        for stage in [
            Stage::Approved,
            Stage::Starting,
            Stage::Working,
            Stage::Review,
        ] {
            assert!(!stage.dim(), "{stage:?} is live work");
        }
    }

    /// Attention is the agent stopped on the user, and nothing else.
    #[test]
    fn attention_is_badged_only_when_the_agent_is_waiting_on_a_person() {
        assert!(standing_of(&staged(WorkState::Waiting, Some(Light::Amber)), false).attention);
        for work in [WorkState::Working, WorkState::Failed, WorkState::Review] {
            assert!(
                !standing_of(&staged(work, Some(Light::Amber)), false).attention,
                "{work:?} is not the user's turn"
            );
        }
    }

    /// Health reports on a container, so a row with nothing running says
    /// nothing (David, 2026-09-09: "don't show any health indicator if the
    /// environment is intentionally stopped (or has never been started)").
    #[test]
    fn health_is_absent_when_there_is_nothing_to_report() {
        // Never started: no environment, no dot.
        assert!(standing_of(&staged(WorkState::Queued, None), false)
            .health
            .is_none());
        // Deliberately stopped: `Off` is the intended state of a paused or
        // finished environment, not a fault.
        assert!(
            standing_of(&staged(WorkState::Stopped, Some(Light::Off)), false)
                .health
                .is_none()
        );
        // The fleet has not said yet: the absence of a status, not one.
        assert!(
            standing_of(&staged(WorkState::Working, Some(Light::Unknown)), false)
                .health
                .is_none()
        );
        // Settled work is not reporting on a container either.
        assert!(
            standing_of(&staged(WorkState::Completed, Some(Light::Green)), false)
                .health
                .is_none()
        );
        // ...and a live one does report.
        assert_eq!(
            standing_of(&staged(WorkState::Working, Some(Light::Green)), false).health,
            Some(Light::Green)
        );
        assert_eq!(
            standing_of(&staged(WorkState::Failed, Some(Light::Red)), false).health,
            Some(Light::Red)
        );
    }

    /// What the intervention bar acts on, and when it is there at all.
    ///
    /// The three cases David named (2026-09-09): checks win when there are
    /// any; the selected row stands in when there are none; and neither
    /// means no subject, which is what hides the bar.
    #[test]
    fn checks_win_over_the_selection_and_neither_means_no_bar() {
        let rows = [target_row("i-1"), target_row("i-2"), target_row("i-3")];

        // Nothing checked: the selection is the subject.
        assert_eq!(
            targets_of(&rows, &checks(&[]), Some("i-2")),
            vec!["i-2".to_string()]
        );

        // Checked rows win, and the selection does not sneak in beside
        // them — the bar acts on what was deliberately marked.
        assert_eq!(
            targets_of(&rows, &checks(&["i-1", "i-3"]), Some("i-2")),
            vec!["i-1".to_string(), "i-3".to_string()]
        );

        // Neither: no subject, so `sync_actions` hides the bar.
        assert!(targets_of(&rows, &checks(&[]), None).is_empty());
    }

    /// A check on a row that is no longer on screen — filtered out by a
    /// query, or gone entirely — counts for nothing rather than acting
    /// invisibly.
    #[test]
    fn a_check_on_a_row_that_is_not_shown_does_not_act() {
        let rows = [target_row("i-1")];
        assert!(targets_of(&rows, &checks(&["i-9"]), None).is_empty());
        // ...and with the last visible check gone, the selection takes
        // over again rather than the bar acting on nothing.
        assert_eq!(
            targets_of(&rows, &checks(&["i-9"]), Some("i-1")),
            vec!["i-1".to_string()]
        );
    }
    use crate::fleet::{assemble, ChatBinding, EnvFacts, Spend};
    use taste_core::state::WorkspaceState;
    use taste_git::Resolution;

    fn env(slug: &str) -> EnvironmentId {
        EnvironmentId::parse(slug).unwrap()
    }

    fn issue(id: &str, title: &str, resolution: Resolution, started_by: Option<&str>) -> Issue {
        Issue {
            id: id.into(),
            title: title.into(),
            resolution,
            reporter: "primary".into(),
            started_by: started_by.map(str::to_string),
            agent: None,
            model: None,
            created: 0,
            updated: 0,
            labels: Vec::new(),
            links: Vec::new(),
            body: String::new(),
            comments: Vec::new(),
            attachments: Vec::new(),
        }
    }

    fn facts(slug: &str, state: SupervisorState) -> EnvFacts {
        EnvFacts {
            cloud: false,
            env: env(slug),
            state,
            authority: taste_core::ConfigAuthority::Project,
            pending_rebuild: false,
            reinstating: None,
            config_reason: None,
            hook_failure: None,
            chat: None,
            git: None,
            disk: None,
            spend: Spend::default(),
            shells: 0,
            review: taste_core::ReviewState::Working,
            working_on: Vec::new(),
        }
    }

    fn running() -> SupervisorState {
        SupervisorState::Running {
            container_id: "abc123".into(),
        }
    }

    fn fleet(facts: Vec<EnvFacts>) -> Vec<FleetRow> {
        assemble(facts, &WorkspaceState::default(), &[])
    }

    /// The issues, in the order a user might keep them: a completed one
    /// first, then two started (one with an environment here, one not),
    /// then a queued one, then a declined one.
    fn issues() -> Vec<Issue> {
        vec![
            issue(
                "i-0004",
                "Keep terminal output",
                Resolution::Completed,
                Some("d@atelier"),
            ),
            issue(
                "i-0007",
                "The composer loses a draft",
                Resolution::Open,
                Some("d@atelier"),
            ),
            issue(
                "i-0002",
                "Cost of a stopped environment",
                Resolution::Open,
                Some("d@laptop"),
            ),
            issue(
                "i-0009",
                "Sparklines across rebuilds",
                Resolution::Open,
                None,
            ),
            issue("i-0011", "Per-project settings", Resolution::Declined, None),
        ]
    }

    #[test]
    fn the_primary_row_is_searchable_by_its_name() {
        let list = rows(&issues(), &fleet(vec![facts("primary", running())]), None);
        let primary = &list[0];
        assert!(!primary.is_issue(), "the row this is about");

        // It is called Personal, so the word finds it (David, 2026-09-08:
        // "if I search for 'personal', then the personal environment
        // should be a match"). It used to answer "yes" to everything
        // without looking, and count nothing.
        let hit = crate::search::Query::new("personal");
        assert!(row_matches(primary, &hit));
        assert_eq!(row_hits(primary, &hit), 1);

        // ...and a word it does not carry does not find it, which is the
        // half that was silently true before.
        let miss = crate::search::Query::new("varlink");
        assert!(!row_matches(primary, &miss));
        assert_eq!(row_hits(primary, &miss), 0);

        // An empty query is not a search: every row stands.
        let none = crate::search::Query::new("");
        assert!(row_matches(primary, &none));
        assert_eq!(row_hits(primary, &none), 0);
    }

    #[test]
    fn the_primary_row_is_first_named_personal_and_is_home() {
        let list = rows(&issues(), &fleet(vec![facts("primary", running())]), None);
        let first = &list[0];
        assert_eq!(first.title, PRIMARY_TITLE);
        assert!(!first.is_issue() && first.group() == Group::Primary);
        let live = first.live.as_ref().unwrap();
        assert!(live.primary && live.current && live.light == Light::Green);
        assert!(first.tooltip().contains("your own checkout"));
        assert!(!first.tooltip().contains("read-only"));

        // No fleet yet: the row still exists and says it does not know.
        let cold = rows(&[], &[], None);
        assert_eq!(cold.len(), 1);
        assert_eq!(cold[0].live.as_ref().unwrap().light, Light::Unknown);
    }

    #[test]
    fn rows_sort_by_group_and_keep_the_stored_order_within_one() {
        let fleet = fleet(vec![
            facts("primary", running()),
            facts("i-0007", running()),
        ]);
        let rows = rows(&issues(), &fleet, None);
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(
            ids,
            ["primary", "i-0007", "i-0002", "i-0009", "i-0004", "i-0011"],
            "live, then open in stored order, then resolved in stored order"
        );
        let groups: Vec<Group> = rows.iter().map(Row::group).collect();
        assert!(groups.windows(2).all(|pair| pair[0] <= pair[1]));
    }

    #[test]
    fn a_started_issue_with_an_environment_here_is_live() {
        let mut waiting = facts("i-0007", running());
        waiting.chat = Some(ChatBinding {
            label: "Claude Code".into(),
            busy: false,
            awaits_user: true,
            orchestrator: false,
        });
        let fleet = fleet(vec![facts("primary", running()), waiting]);
        let rows = rows(&issues(), &fleet, Some(&env("i-0007")));
        let row = rows.iter().find(|row| row.id == "i-0007").unwrap();
        let live = row.live.as_ref().unwrap();
        assert_eq!(row.work, WorkState::Waiting);
        assert_eq!(live.light, Light::Amber);
        assert!(live.awaits_user && live.current && !live.primary);
        assert!(!row.reorderable(), "an environment's place is its state's");
        let tip = row.tooltip();
        assert!(
            tip.starts_with("i-0007 — The composer loses a draft"),
            "{tip}"
        );
        assert!(tip.contains("waiting for an answer"), "{tip}");
        assert!(!tip.contains("read-only"), "{tip}");
        assert!(!rows[0].live.as_ref().unwrap().current, "one current row");
    }

    /// A hover is a glance: whatever a row has to say fits on two lines.
    #[test]
    fn a_tooltip_is_two_lines_at_most() {
        let mut waiting = facts("i-0007", running());
        waiting.review = taste_core::ReviewState::FlaggedForReview;
        let rows = rows(
            &issues(),
            &fleet(vec![facts("primary", running()), waiting]),
            None,
        );
        for row in &rows {
            let tip = row.tooltip();
            assert!(tip.lines().count() <= 2, "{tip:?}");
        }
    }

    #[test]
    fn a_flagged_row_is_in_review_and_a_rejected_one_is_queued_again() {
        let mut flagged = facts("i-0007", SupervisorState::Stopped);
        flagged.review = taste_core::ReviewState::FlaggedForReview;
        let mut rejected = facts("i-0002", SupervisorState::Stopped);
        rejected.review = taste_core::ReviewState::Rejected;
        let fleet = fleet(vec![facts("primary", running()), flagged, rejected]);
        let rows = rows(&issues(), &fleet, None);
        let flagged = rows.iter().find(|row| row.id == "i-0007").unwrap();
        assert_eq!(flagged.work, WorkState::Review);
        assert_eq!(flagged.live.as_ref().unwrap().review, ReviewMark::Flagged);
        assert!(flagged.tooltip().contains("waiting for your review"));
        let rejected = rows.iter().find(|row| row.id == "i-0002").unwrap();
        assert_eq!(
            rejected.work,
            WorkState::Queued,
            "not this attempt is not not this work"
        );
        assert!(
            rejected.live.is_some(),
            "its environment is still here to destroy"
        );
    }

    #[test]
    fn a_started_issue_with_no_environment_here_says_where_it_is() {
        let rows = rows(&issues(), &fleet(vec![facts("primary", running())]), None);
        let row = rows.iter().find(|row| row.id == "i-0002").unwrap();
        assert_eq!(row.work, WorkState::Stopped);
        assert!(row.live.is_none() && row.group() == Group::Open);
        assert_eq!(standing_of(row, false).stage, Stage::Working);
        assert!(row.state_tooltip().contains("Started by d@laptop"));
        assert!(row.tooltip().contains("no environment for it"));
    }

    #[test]
    fn a_declined_row_reads_the_decision_off_the_trail() {
        let mut declined = issue("i-0011", "Per-project settings", Resolution::Declined, None);
        declined.comments = vec![taste_git::Comment {
            seq: 1,
            author: "primary".into(),
            created: 0,
            body: "Declined: convention over configuration.\nMore below.".into(),
        }];
        let rows = rows(&[declined], &[], None);
        let row = &rows[1];
        assert_eq!(row.work, WorkState::Declined);
        assert_eq!(row.note.as_deref(), Some("convention over configuration."));
        assert_eq!(
            row.state_tooltip(),
            "Declined — convention over configuration."
        );
        assert_eq!(standing_of(row, false).stage, Stage::Declined);
    }

    #[test]
    fn the_query_matches_title_id_and_body() {
        use crate::search::Query;
        let mut with_body = issues();
        with_body[1].body = "the sparkline flickers on rebuild".into();
        let rows = rows(&with_body, &fleet(vec![facts("primary", running())]), None);
        // The primary answers honestly about a word it does not carry.
        // This used to be `true` — the function was doing double duty as
        // "does it match" and "does it stay on screen", which is why
        // searching "personal" found nothing. Staying is now the filter's
        // decision, made on `is_issue`, and the way home still never
        // leaves.
        assert!(!row_matches(&rows[0], &Query::new("zzz")));
        assert!(!rows[0].is_issue(), "which is what keeps it on screen");
        let composer = rows.iter().find(|row| row.id == "i-0007").unwrap();
        assert!(
            row_matches(composer, &Query::new("draft"))
                && row_matches(composer, &Query::new("0007"))
        );
        assert!(
            row_matches(composer, &Query::new("flickers")),
            "the body is searched"
        );
        assert!(!row_matches(composer, &Query::new("varlink")));
        assert!(
            row_matches(composer, &Query::new("  ")),
            "blank is no filter"
        );
    }

    #[test]
    fn a_menu_move_stays_in_the_queue_and_names_the_store_position() {
        // Stored: i-0004 (done), i-0007 (live), i-0002 (open), i-0009 (open), i-0011.
        let stored = issues();
        let fleet = fleet(vec![
            facts("primary", running()),
            facts("i-0007", running()),
        ]);
        let shown = rows(&stored, &fleet, None);
        // The queue band is i-0002, i-0009. Up from the top of it: nothing.
        assert_eq!(move_target(&shown, &stored, "i-0002", IssueMove::Up), None);
        // Down from i-0002 passes i-0009, which is stored at index 3.
        assert_eq!(
            move_target(&shown, &stored, "i-0002", IssueMove::Down),
            Some(3)
        );
        assert_eq!(
            move_target(&shown, &stored, "i-0002", IssueMove::Bottom),
            Some(3)
        );
        // Up from i-0009 passes i-0002, stored at index 2 — never i-0007.
        assert_eq!(
            move_target(&shown, &stored, "i-0009", IssueMove::Up),
            Some(2)
        );
        assert_eq!(
            move_target(&shown, &stored, "i-0009", IssueMove::Top),
            Some(2)
        );
        // A live or resolved row has no band to move in.
        assert_eq!(
            move_target(&shown, &stored, "i-0007", IssueMove::Down),
            None
        );
        assert_eq!(move_target(&shown, &stored, "i-0004", IssueMove::Up), None);
    }

    #[test]
    fn the_second_line_says_what_the_work_is_doing() {
        let fleet = fleet(vec![
            facts("primary", running()),
            facts("i-0007", running()),
        ]);
        let rows = rows(&issues(), &fleet, None);
        let by = |id: &str| rows.iter().find(|row| row.id == id).unwrap();
        assert!(
            by("i-0007").caption().contains("running"),
            "{}",
            by("i-0007").caption()
        );
        assert!(by("i-0009").caption().starts_with("queued · "));
        assert!(by("i-0004").caption().starts_with("completed · "));
        assert!(by("i-0011").caption().starts_with("declined"));
        assert_eq!(
            by("i-0002").caption(),
            "started by d@laptop · not on this machine"
        );
    }

    #[test]
    fn the_first_line_is_the_title_and_the_rest_is_the_body() {
        assert_eq!(
            split_issue_text("Fix the gauge\n\nIt reads 0% when stale.\nAlways."),
            Some((
                "Fix the gauge".into(),
                "It reads 0% when stale.\nAlways.".into()
            ))
        );
        assert_eq!(
            split_issue_text("\n  Only a title  \n"),
            Some(("Only a title".into(), String::new()))
        );
        assert_eq!(split_issue_text("  \n\n"), None);
    }

    #[test]
    fn a_drop_lands_in_the_gap_it_was_aimed_at() {
        assert_eq!(drop_index(0, 2, false), Some(1));
        assert_eq!(drop_index(0, 2, true), Some(2));
        assert_eq!(drop_index(3, 1, false), Some(1));
        assert_eq!(drop_index(3, 1, true), Some(2));
    }

    #[test]
    fn a_drop_that_changes_nothing_is_not_a_write() {
        assert_eq!(drop_index(1, 1, false), None);
        assert_eq!(drop_index(1, 1, true), None);
        assert_eq!(drop_index(1, 0, true), None);
        assert_eq!(drop_index(1, 2, false), None);
    }

    #[test]
    fn the_ends_of_the_list_cannot_move_further_out() {
        let first = moves(0, 3);
        assert!(!first.up && !first.top && first.down && first.bottom);
        let last = moves(2, 3);
        assert!(last.up && last.top && !last.down && !last.bottom);
        let only = moves(0, 1);
        assert!(!only.up && !only.down && !only.top && !only.bottom);
    }

    #[test]
    fn the_state_glyphs_are_distinct() {
        let icons = [
            Stage::New,
            Stage::Approved,
            Stage::Starting,
            Stage::Working,
            Stage::Review,
            Stage::Finished,
            Stage::Declined,
        ]
        .map(Stage::icon);
        for (i, a) in icons.iter().enumerate() {
            for b in &icons[i + 1..] {
                assert_ne!(a, b, "every stage needs its own glyph");
            }
        }
        // ...and none of them is a checkbox OF ANY KIND: the slot they
        // live in becomes a real one on hover, so a stage drawn as a box
        // reads as a row somebody checked. The first version of this test
        // asked for `checkbox-symbolic` alone and sailed past
        // `checkbox-checked-symbolic`, which is precisely the glyph that
        // then shipped on Finished.
        for icon in icons {
            assert!(
                !icon.contains("checkbox") && !icon.contains("radio-checked"),
                "{icon} is a checkbox, and shares a slot with a real one"
            );
        }
    }
}
