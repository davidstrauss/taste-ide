//! Environments: one list of the workspace's environments, and the one
//! place the panes are aimed from.
//!
//! The first row is the user's own checkout ("Personal"), pinned. Every
//! other row is an environment, by name (`fleet::assemble`'s order), and
//! shows what it is doing: a glyph for where it stands — starting,
//! running, or stopped — badged when its agent waits on the user and with
//! the container's health, a sparkline for the last five minutes, an amber
//! mark when its chat is waiting on the user, and a warning when it holds
//! commits nobody else has. Selecting a row aims the panes at it; the
//! selection IS the aim, and the panel is the single namer of the selected
//! environment.
//!
//! This was the backlog — issues and their environments in one list —
//! until the local issue system was dropped (David, 2026-12-02: "I want to
//! drop the whole local issue system"). The file keeps its name.
//!
//! A row is two lines: the name, and under it the environment's state line
//! with its marks, with the sparkline at the end spanning both. Under the
//! list is the panel's own intervention slot (`intervention.rs`), where New
//! environment asks for a name and the console asks about an environment
//! (rename, destroy), and under that the intervention bar: Start, Stop,
//! Rebuild, and Remove, on the checked rows or the selected one.
//!
//! Sizing: the list shows up to `VISIBLE_ROWS` and scrolls past that. In
//! gadget mode (`set_filling`) it fills the window instead, and a floating
//! "back to top" button appears once the list is scrolled more than a page
//! — Personal is at the top, and that is where the eye wants to return.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::glib;
use taste_core::activity::{Activity, BUCKETS};
use taste_core::environment::EnvironmentId;
use taste_devcontainer::SupervisorState;

use crate::fleet::{FleetRow, Light};
use crate::hover::FullTextOnHover;
use crate::sparkline::Sparkline;

/// What the primary row is called. Not the workspace's name: the panel
/// answers "whose checkout is this", and the only honest answer for the
/// user's own checkout is the user's.
pub const PRIMARY_TITLE: &str = "Personal";

/// Rows the list shows before it scrolls. Six two-line rows is still a
/// glance.
pub const VISIBLE_ROWS: i32 = 6;
/// The rows the list is owed when the window is short (`size_list`).
const MIN_ROWS: i32 = 2;

/// One row: the 40px two-line `.backlog-list > row` plus 2px of margin
/// either side.
const ROW_HEIGHT: i32 = 44;

const TICK: Duration = Duration::from_secs(1);

/// The name a fleet row goes by everywhere the user reads one: the primary
/// is "Personal", every other environment its own name.
pub fn title_of(row: &FleetRow) -> String {
    if row.primary {
        PRIMARY_TITLE.to_string()
    } else {
        row.name.clone()
    }
}

/// What a row knows about its environment, read off the fleet row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Live {
    pub env: EnvironmentId,
    /// It runs in the project's cloud: the cloud Start then only starts
    /// it, and the plain one moves it here.
    pub cloud: bool,
    pub primary: bool,
    pub light: Light,
    pub busy: bool,
    pub awaits_user: bool,
    pub unpublished: bool,
    /// Holding commits its branch of record does not have, and nobody at
    /// the keyboard ([`FleetRow::is_stalled`]).
    pub stalled: bool,
    /// Its branch of record (`agents/<env>`) exists, so there is a review
    /// to open.
    pub published: bool,
    /// The panes are aimed here. Drawn as the list's selection.
    pub current: bool,
    /// The fleet row's state line: the row's second line, and its tooltip's.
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The environment's id.
    pub id: String,
    pub title: String,
    pub stage: Stage,
    /// Its agent is stopped on the user — a permission question, a sign-in,
    /// something it cannot answer itself — or its configuration moved under
    /// its running container. Badged at the glyph's upper right.
    pub attention: bool,
    pub live: Live,
}

impl Row {
    pub fn is_primary(&self) -> bool {
        self.live.primary
    }

    pub fn is_current(&self) -> bool {
        self.live.current
    }

    /// Two lines, and never more (David, 2026-09-16: "Way too verbose.
    /// Make it two lines at most"): who this is, then how it is doing —
    /// the state with its qualifiers after it, dot-separated, each a few
    /// words. A hover is a glance, not a paragraph.
    pub fn tooltip(&self) -> String {
        let live = &self.live;
        let first = if live.primary {
            format!("{PRIMARY_TITLE} — your own checkout")
        } else {
            format!("{} — {}", self.id, self.title)
        };
        let mut parts: Vec<String> = vec![live.detail.clone()];
        if live.awaits_user {
            parts.push("waiting for an answer from you".into());
        } else if live.busy {
            parts.push("its chat is working".into());
        }
        if live.stalled {
            parts.push("unpublished commits — check before destroying".into());
        }
        if !live.publish.is_empty() {
            parts.push(live.publish.clone());
        }
        if !live.spend.is_empty() {
            parts.push(live.spend.clone());
        }
        format!("{first}\n{}", parts.join(" · "))
    }

    /// The row's second line: what the environment is doing, in a few
    /// words.
    pub fn caption(&self) -> String {
        self.live.detail.clone()
    }

    /// The glyph's tooltip.
    pub fn state_tooltip(&self) -> String {
        match self.stage {
            Stage::Starting => "Starting — its container is being built or brought up.",
            Stage::Running => "Running — its container is up.",
            Stage::Stopped => {
                "Stopped — its checkout and conversation are kept; Start brings it back up."
            }
        }
        .to_string()
    }
}

/// Where an environment stands, read off the supervisor's state. A failed
/// build or start is stopped too — nothing is running — and says so in red
/// on the health badge ([`Standing::health`]).
fn stage_of(row: &FleetRow) -> Stage {
    match row.state {
        SupervisorState::Building
        | SupervisorState::Starting
        | SupervisorState::Preparing { .. } => Stage::Starting,
        SupervisorState::Running { .. } => Stage::Running,
        SupervisorState::Failed { .. }
        | SupervisorState::NoConfig
        | SupervisorState::ConfigDetected
        | SupervisorState::Stopped => Stage::Stopped,
    }
}

/// Whether the environment is up and stopped on a person: its chat waits
/// for an answer, or its configuration moved under its container.
fn attention_of(row: &FleetRow) -> bool {
    matches!(row.state, SupervisorState::Running { .. })
        && (row.awaits_user() || row.pending_rebuild)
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

/// Whether a Start for `host` would do anything to `row`: an environment
/// on the other kind of VM is moved there; one that is stopped where it is
/// is started. Never the primary, which is the folder you opened and stays
/// on this machine.
fn can_start(row: &Row, host: taste_core::environment::Host) -> bool {
    let live = &row.live;
    if live.primary {
        return false;
    }
    let elsewhere = live.cloud != (host == taste_core::environment::Host::Cloud);
    let running = matches!(live.light, Light::Green | Light::Amber);
    elsewhere || !running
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
        stalled: row.is_stalled(),
        published: !row.primary && row.published > 0,
        current: is_current(&row.env, current),
        detail: row.state_text(),
        publish: publish_line(row),
        spend: if row.spend.is_zero() {
            String::new()
        } else {
            row.spend_text()
        },
    }
}

fn row_of(row: &FleetRow, current: Option<&EnvironmentId>) -> Row {
    Row {
        id: row.env.to_string(),
        title: title_of(row),
        stage: stage_of(row),
        attention: attention_of(row),
        live: live_of(row, current),
    }
}

/// The primary row, from the fleet when it has been assembled and from
/// nothing when it has not: a panel with no fleet yet still has a first
/// row, and it says so rather than pretending to a state.
fn primary_row(fleet: &[FleetRow], current: Option<&EnvironmentId>) -> Row {
    if let Some(row) = fleet.iter().find(|row| row.primary) {
        return row_of(row, current);
    }
    let env = EnvironmentId::primary();
    Row {
        id: env.to_string(),
        title: PRIMARY_TITLE.to_string(),
        // Not known yet, which at a launch is on its way up.
        stage: Stage::Starting,
        attention: false,
        live: Live {
            cloud: false,
            current: is_current(&env, current),
            env,
            primary: true,
            light: Light::Unknown,
            busy: false,
            awaits_user: false,
            unpublished: false,
            stalled: false,
            published: false,
            detail: "state not known yet".to_string(),
            publish: String::new(),
            spend: String::new(),
        },
    }
}

/// The list: the primary row, then every other environment by what it is
/// called — the order `fleet::assemble` keeps, held here too so a rename
/// moves its row where the user would look for it.
pub fn rows(fleet: &[FleetRow], current: Option<&EnvironmentId>) -> Vec<Row> {
    let mut out = vec![primary_row(fleet, current)];
    let mut rest: Vec<Row> = fleet
        .iter()
        .filter(|row| !row.primary)
        .map(|row| row_of(row, current))
        .collect();
    rest.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    out.extend(rest);
    out
}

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

/// Where an environment stands.
///
/// **A stage is a position, never a condition.** Whether the container is
/// healthy and whether the agent is stuck on the user are two separate
/// axes ([`Standing`]), because they can be true or false at any stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Its container is being built or brought up.
    Starting,
    /// Its container is up.
    Running,
    /// Its container is off: stopped, never started here, or failed.
    Stopped,
}

impl Stage {
    /// One glyph each, distinct at 13px, and **none of them a checkbox**.
    ///
    /// That last part is not a preference. This glyph lives in the slot
    /// that becomes a real checkbox on hover, so a stage drawn as a ticked
    /// box is indistinguishable from a row somebody checked (David,
    /// 2026-09-09: "why are checkboxes showing here? none of the
    /// conditions I stated are true").
    pub fn icon(self) -> &'static str {
        match self {
            Stage::Starting => "content-loading-symbolic",
            Stage::Running => "system-run-symbolic",
            // The power glyph, "off": the stop square read as an unticked
            // box at 13px, in the slot a real one takes on hover.
            Stage::Stopped => "system-shutdown-symbolic",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Starting => "starting",
            Stage::Running => "running",
            Stage::Stopped => "stopped",
        }
    }

    /// Drawn dim: nothing is running. The stages that are live stand at
    /// full weight.
    fn dim(self) -> bool {
        self == Stage::Stopped
    }
}

/// The status filter over the list: the same linked toggle row the file
/// tree filters files by git status with (David, 2026-09-16: "a filter
/// set at the top of the backlog listing that lets me filter by status.
/// Use the same widget as the filter for files by git status").
///
/// All, then what is live (starting and running), then what is stopped.
/// The primary row and the row the panes are aimed at are never filtered
/// out, for the reason the search never hides them: home stays put
/// whatever the question is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusFilter {
    #[default]
    All,
    Live,
    Stopped,
}

impl StatusFilter {
    pub const ALL: [StatusFilter; 3] =
        [StatusFilter::All, StatusFilter::Live, StatusFilter::Stopped];

    pub fn label(self) -> &'static str {
        match self {
            StatusFilter::All => "All",
            StatusFilter::Live => "Live",
            StatusFilter::Stopped => "Stopped",
        }
    }

    pub fn tooltip(self) -> &'static str {
        match self {
            StatusFilter::All => "Every environment",
            StatusFilter::Live => "Starting or running",
            StatusFilter::Stopped => "Stopped, never started here, or failed",
        }
    }

    pub fn admits(self, stage: Stage) -> bool {
        match self {
            StatusFilter::All => true,
            StatusFilter::Live => matches!(stage, Stage::Starting | Stage::Running),
            StatusFilter::Stopped => stage == Stage::Stopped,
        }
    }
}

/// How many environments each filter would show, in [`StatusFilter::ALL`]'s
/// order — the counts on the buttons. The primary row, which every filter
/// shows, is not counted. Given the rows the LIST is about to draw from:
/// under a search, the rows the query drops are not counted either, or
/// "All 32" sits over a list of two (David, 2026-09-16: "The counts look
/// correct, but the list isn't showing them when selected").
pub fn filter_counts<'a>(rows: impl IntoIterator<Item = &'a Row>) -> [usize; 3] {
    let mut counts = [0usize; 3];
    for row in rows.into_iter().filter(|row| !row.is_primary()) {
        for (slot, filter) in counts.iter_mut().zip(StatusFilter::ALL) {
            if filter.admits(row.stage) {
                *slot += 1;
            }
        }
    }
    counts
}

/// A row's whole standing: where it is, and the two things that can be
/// true of it there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Standing {
    pub stage: Stage,
    /// The agent is stopped on the user. Badged at the icon's upper right.
    pub attention: bool,
    /// The container's health, badged at the lower right — and **absent**
    /// when there is nothing to report: an environment that was
    /// deliberately stopped, or that has never been started, is not
    /// unhealthy (David, 2026-09-09: "don't show any health indicator if
    /// the environment is intentionally stopped (or has never been
    /// started)"). A failed one is red.
    pub health: Option<Light>,
}

/// Read a row's standing off the facts it already carries.
pub fn standing_of(row: &Row) -> Standing {
    let health = match row.live.light {
        // Off is "stopped, or never configured" — an intended state, and
        // no kind of health report. Unknown is the fleet not having said
        // yet, which is also not a claim about health.
        Light::Off | Light::Unknown => None,
        light => Some(light),
    };
    Standing {
        stage: row.stage,
        attention: row.attention,
        health,
    }
}

fn state_classes(stage: Stage) -> Vec<&'static str> {
    if stage.dim() {
        vec!["backlog-state", "dim-label"]
    } else {
        vec!["backlog-state"]
    }
}

/// Does this row carry the word, in its name or its id?
///
/// Every row, the primary included: it is called Personal, and searching
/// "personal" finds it (David, 2026-09-08: "if I search for 'personal',
/// then the personal environment should be a match"). Staying on screen is
/// a separate question, and it is asked at the one place that filters.
pub fn row_matches(row: &Row, query: &crate::search::Query) -> bool {
    if query.is_empty() {
        return true;
    }
    query.matches(&row.title) || query.matches(&row.id)
}

/// How many times the word is in the row's own text — the bare pill's
/// number.
pub fn row_hits(row: &Row, query: &crate::search::Query) -> usize {
    if query.is_empty() {
        return 0;
    }
    query.ranges(&row.title).len() + query.ranges(&row.id).len()
}

pub type RefreshHook = Box<dyn Fn()>;
pub type ToastHook = Box<dyn Fn(String)>;
pub type SelectHook = Box<dyn Fn(EnvironmentId)>;
type StartEnvironmentHook = Box<dyn Fn(EnvironmentId, taste_core::environment::Host)>;
type NewEnvironmentHook = Box<dyn Fn(String)>;

/// One built row, kept so the tick can redraw its sparkline and the
/// probe can find it by id.
struct Listed {
    id: String,
    env: EnvironmentId,
    widget: gtk::ListBoxRow,
    sparkline: Sparkline,
}

pub struct BacklogPanel {
    pub widget: gtk::Box,
    /// What the header folds: the list and all under it.
    pub body: gtk::Box,
    /// The one query (search.rs) as last broadcast, and how many hits sit
    /// inside each environment — its chat, its terminals — which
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
    /// The panel's intervention slot, under the list: New environment's
    /// question, and the console's about an environment (rename, destroy).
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
    /// selection: the selection aims the panes, so it can only ever mean
    /// one row, and an intervention that wants three environments needs
    /// somewhere else to say so.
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
    /// The irreversible one, held to confirm (`holdbutton.rs`): the
    /// slashed container removes the selected environment.
    destroy_button: Rc<crate::holdbutton::HoldButton>,
    activity: Activity,
    fleet: RefCell<Vec<FleetRow>>,
    current: RefCell<Option<EnvironmentId>>,
    /// The row the panes were aimed at, as the last render drew it: a
    /// render that finds them aimed elsewhere brings the new row into view.
    last_aim: RefCell<Option<String>>,
    shown: RefCell<Vec<Row>>,
    listed: RefCell<Vec<Listed>>,
    open_menu: RefCell<Option<glib::WeakRef<gtk::Popover>>>,
    selecting: Cell<bool>,
    filling: Cell<bool>,
    /// A render asked for while a row's menu was open. The list is not
    /// rebuilt under a menu — the menu is parented to a row, and the row
    /// the user is looking at must not move — so it waits for the close.
    render_deferred: Cell<bool>,
    probe_activity: RefCell<BTreeMap<EnvironmentId, [u16; BUCKETS]>>,
    on_toast: RefCell<Option<ToastHook>>,
    /// Start: started where it is, or moved to the host asked for.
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

/// The glyph the panel wears: the flank's section header and the search
/// lozenge.
pub const BACKLOG_ICON: &str = "view-list-ordered-symbolic";

impl BacklogPanel {
    pub fn new(activity: Activity) -> Rc<Self> {
        // The flank's section header — arrow, glyph, title — the same row
        // Logs and Ports wear (`filetree::section_header`); the count and
        // the actions follow on it.
        let header = crate::filetree::section_header(BACKLOG_ICON, "Environments");
        // No count on the header any more: the status filter's toggles
        // carry the numbers, as the file tree's do (David, 2026-09-16: "the
        // filter toggles can show the counts. We should no longer need the
        // existing count text"). What is left of its slot is the room that
        // keeps the actions at the header's right.
        let spacer = gtk::Box::builder().hexpand(true).build();
        // The actions on the selected row: Start, Stop, Rebuild, and
        // Remove. The glyph at the held buttons' size and colour — sixteen pixels,
        // the theme's foreground, the same as `HoldButton` draws — so the
        // bar's buttons are one set, as the Resources view's VM row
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
            "Start the selected environment on this machine. One running in the cloud \
             moves here, conversation and uncommitted work with it",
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
                    "Start the selected environment in the project's cloud, on a host the IDE \
                     makes or reuses there. One running on this machine moves to the cloud, \
                     conversation and uncommitted work with it",
                )
                .sensitive(false)
                .build()
        };
        let stop_button = action(
            "media-playback-stop-symbolic",
            "Stop the selected environment's container (its clone stays)",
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
            "Rebuild the selected environment from its configuration on disk — restarts the \
             container and runs its postCreateCommand",
        );
        // The trash can, as Resources' delete has it. It was a slashed
        // container while a second held trash beside it deleted the issue;
        // with issues gone it is the bar's one removal, and the slashed
        // glyph drew its box through an SVG mask, which GTK's recolouring
        // of symbolic icons does not honour, so all that showed was the
        // slash (David, 2026-12-02: "Missing trash can icon?").
        let destroy_button = crate::holdbutton::HoldButton::new(
            "user-trash-symbolic",
            "Remove the selected environment — its clone, container, and volumes",
        );
        destroy_button.widget.set_sensitive(false);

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
        // Start, Stop, Rebuild and Remove are NOT here any more: they act
        // on a subject, and a toolbar in a header is a poor place to say
        // what the subject is. They live on the intervention bar at the
        // panel's foot, which appears only when there is something for them
        // to act on and names it (David, 2026-09-09).
        // Six apart: the two glyphs fill their small buttons, and at none
        // they stood touching.
        let actions_cluster = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        actions_cluster.add_css_class("header-actions");
        // New environment: a checkout and container stack of its own. It
        // asks for a name in the slot under the list, as Rename does. Not about the selected row, so it sits with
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
        header.append(&actions_cluster);

        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .css_classes(["navigation-sidebar", "backlog-list"])
            // A click selects, which aims the panes; activating a row
            // selects it too.
            .activate_on_single_click(false)
            .build();
        let scroller = gtk::ScrolledWindow::builder()
            .child(&list)
            .propagate_natural_height(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(VISIBLE_ROWS * ROW_HEIGHT)
            .build();
        // Back to the top: the floating jump (inset.rs) on the list's top
        // edge once it is scrolled more than a page, because Personal is at
        // the top and a long list puts it out of sight.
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

        // The list, the slot, and the intervention bar fold under the
        // header like any section's body; Refresh stays in the header.
        // No expand of its own: the panel is pinned to the pane's bottom
        // because the file list above takes the slack. In gadget mode the
        // scroller expands (`set_filling`) and that propagates up through
        // this box; an explicit expand here made the panel take the slack
        // at full width and left its slot floating mid-pane.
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
        // flows with lifetimes of their own (New environment's question, a
        // console question) and this bar's lifetime is just "is anything selected".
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
        // Stop and Remove act on the selected row, and a row nobody can see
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
                    .css_classes(["flat", "caption", "flank-row"])
                    .active(*filter == StatusFilter::All)
                    .build()
            })
            .collect();
        let filter_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .css_classes(["linked"])
            // The rows' edge, as the file tree's own filters: the lit
            // toggle's shape starts where the lit row's does.
            .margin_start(crate::filetree::SIDEBAR_ROW_MARGIN)
            .margin_end(crate::filetree::SIDEBAR_ROW_MARGIN)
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
            body: body.clone(),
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
            activity,
            fleet: RefCell::new(Vec::new()),
            current: RefCell::new(None),
            last_aim: RefCell::new(None),
            shown: RefCell::new(Vec::new()),
            listed: RefCell::new(Vec::new()),
            open_menu: RefCell::new(None),
            selecting: Cell::new(false),
            filling: Cell::new(false),
            render_deferred: Cell::new(false),
            probe_activity: RefCell::new(BTreeMap::new()),
            on_toast: RefCell::new(None),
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

        // Activating a row selects it: Enter on the search's hit, which is
        // how a found environment is gone to.
        list.connect_row_activated(|list, row| {
            if row.is_selectable() {
                list.select_row(Some(row));
            }
        });
        // Selecting a row is the gesture: the intervention bar takes it as
        // its subject when nothing is checked, and the panes are aimed at
        // its environment besides.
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
                // A stopped one too: the panes go there and say how to
                // start it (David, 2026-10-24: "let an env be selected even
                // when it's not running").
                let env = panel
                    .listed
                    .borrow()
                    .get(index as usize)
                    .map(|listed| listed.env.clone());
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
        {
            let weak = Rc::downgrade(&panel);
            destroy_button.set_on_early_release(move |note| {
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
            // The slot's X: whatever was up is cancelled.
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

    /// Start: the environment started where it is, or moved to the host
    /// asked for.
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

    /// A row was chosen: aim the panes at its environment.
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

    /// Rebuild, on the selected environment: the console's own Rebuild,
    /// reached from the toolbar (David, 2026-09-06).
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
    /// was up; the content box comes back. The console's rename and destroy
    /// come through here (via the file tree), because they are about an
    /// environment and an environment is a row above the slot.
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

    /// Remove, on the bar: the console's destroy.
    pub fn set_on_destroy(&self, hook: impl Fn(EnvironmentId) + 'static) {
        *self.on_destroy.borrow_mut() = Some(Box::new(hook));
    }

    /// Once a second, before the sparklines are drawn. The window uses it
    /// to refresh the fleet, so the panel's clock is the app's.
    pub fn set_on_tick(&self, hook: impl Fn() + 'static) {
        *self.on_tick.borrow_mut() = Some(Box::new(hook));
    }

    /// Select the row `delta` places from the selected one — the next for
    /// 1, the previous for -1 — among the rows on screen, in their order:
    /// what the status filter and the query left, which is the list
    /// itself. Nothing selected starts from
    /// the top (or the bottom, stepping up); the ends do not wrap. Ctrl+↑/↓,
    /// the D-pad, and the triggers all come here (David, 2026-09-16: "Make
    /// Ctrl + Up/Down hotkeys to move between backlog items (for the
    /// current filtered set and in that order)").
    pub fn step(self: &Rc<Self>, delta: i32) {
        let rows: Vec<gtk::ListBoxRow> =
            std::iter::successors(self.list.first_child(), |child| child.next_sibling())
                .filter_map(|child| child.downcast::<gtk::ListBoxRow>().ok())
                .filter(|row| row.is_visible() && row.is_selectable())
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

    /// `TASTE_PROBE_BACKLOG_FILTER=<label>`: pose the status filter on the
    /// button with that label (`all`, `live`, `stopped`),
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
                    .position(|row| row.env == aimed)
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
    /// The notifier asks, through the tree: an environment that failed IS
    /// a row here, with its own light, so a visible list is already the
    /// news.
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
            let samples = self.samples_for(&row.env);
            row.sparkline.set_samples(&samples);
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
        let rows = rows(&self.fleet.borrow(), self.current.borrow().as_ref());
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
        // inside its environment, it is home or the row the panes are aimed
        // at, or there is no query to speak of. The loop below and the
        // counts on the toggles ask this one question, so they cannot
        // disagree.
        let kept_by_query = |row: &Row| {
            row_matches(row, &query)
                || inner.get(&row.id).copied().unwrap_or(0) > 0
                || row.is_current()
                || row.is_primary()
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
        // The status filter, on the same terms as the query: home and the
        // row the panes are aimed at stay whatever the bucket.
        let admitted = |row: &Row| {
            kept_by_query(row)
                && (row.is_primary() || row.is_current() || status_filter.admits(row.stage))
        };

        // A rebuild puts the selection on the row the panes are aimed at,
        // else back on the row the user had. Asked before the rows go:
        // asked after, it was always none.
        let selected = self.selected_id();
        // The rows the list will hold, in order. When they are the rows it
        // holds now — the same ids — the rows are KEPT and only what is in
        // them is replaced (`adopt`): a row taken out took the tooltip the
        // pointer was reading with it, and a starting environment's row
        // changes every few seconds, so its tooltip blinked out and back on
        // that rhythm (David, 2026-10-27).
        let kept: Option<Vec<gtk::ListBoxRow>> = {
            let listed = self.listed.borrow();
            let next: Vec<&str> = rows
                .iter()
                .filter(|row| admitted(row))
                .map(|row| row.id.as_str())
                .collect();
            let now: Vec<&str> = listed.iter().map(|listed| listed.id.as_str()).collect();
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
            hits += own_hits;
            inside += within;
            if !admitted(row) {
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
            if !query.is_empty() && !own && within == 0 && !row.is_current() {
                widget.add_css_class("search-dim");
            }
            if within > 0 {
                widget.set_tooltip_text(Some(&format!(
                    "{}\n{within} match{} inside its environment — click again to step through them",
                    row.tooltip(),
                    if within == 1 { "" } else { "es" }
                )));
            }
            if row.is_current() {
                current_row = Some(widget.clone());
            } else if selected.as_deref() == Some(row.id.as_str()) {
                kept_row = Some(widget.clone());
            }
            listed.push(Listed {
                id: row.id.clone(),
                env: row.live.env.clone(),
                widget,
                sparkline,
            });
        }
        // Sized by every environment there is, not by what the status
        // filter or the query lets through: a list that shrank and grew as
        // the filters were clicked moved the panels under it with every
        // click (David, 2026-09-16: "The backlog shouldn't change size as
        // I select filters"). The floor and the ceiling follow the count
        // (`size_list`), and the natural height — which is what the list is
        // given where there is room — is held by blank rows standing in for
        // the ones left out, at the list's foot and not in any list a key
        // or the search steps through.
        let full = (rows.len() as i32).clamp(1, VISIBLE_ROWS);
        self.list_rows.set(full);
        let mut child = self.list.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            if widget.has_css_class("backlog-filler") {
                self.list.remove(&widget);
            }
        }
        // A row's height is the stylesheet's (`.backlog-list > row`), so a
        // blank one is exactly as tall as a drawn one.
        for _ in (listed.len() as i32)..full {
            let filler = gtk::ListBoxRow::builder()
                .activatable(false)
                .selectable(false)
                .focusable(false)
                .can_target(false)
                .css_classes(["backlog-filler"])
                .build();
            self.list.append(&filler);
        }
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
            // The rows' own count is the banner's number; what is inside
            // their environments is said after it, apart, as the pills do.
            self.results.show_count(
                &query,
                "the environments",
                hits,
                self.searching.is_visible(),
            );
            if inside > 0 {
                self.results
                    .note(&format!("{inside} inside the environments"));
            }
        }
        *self.listed.borrow_mut() = listed;
        // The panes moved to another environment: its row comes into view,
        // since rows stand by name and the aimed one may be below the fold.
        let aimed = rows
            .iter()
            .find(|row| row.is_current())
            .map(|row| row.id.clone());
        let aim_moved = *self.last_aim.borrow() != aimed;
        *self.last_aim.borrow_mut() = aimed;
        *self.shown.borrow_mut() = rows;

        match current_row.as_ref().or(kept_row.as_ref()) {
            Some(row) => self.list.select_row(Some(row)),
            None => self.list.select_row(gtk::ListBoxRow::NONE),
        }
        self.selecting.set(false);
        if let (true, Some(row)) = (aim_moved, current_row.as_ref()) {
            self.scroll_to(row);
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
    ) -> (gtk::ListBoxRow, Sparkline) {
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
        // One glyph for where the environment stands, and up to two badges
        // for how it is doing: attention at the upper right, health at the
        // lower right (David, 2026-09-09). The two are different questions
        // — "the agent needs you" and "the container is unwell" — and a
        // single traffic light could only ever answer one of them.
        let standing = standing_of(row);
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
        // an agent's for every other (David, 2026-09-06: "put the AI icon
        // where the issue title starts now and shift the issue title to the
        // right … a similar 'human' icon … for the Personal environment").
        // An agent's environment is the person's to work in too: its files,
        // its git, and its chat are open to them, as Personal's are (David,
        // 2026-10-26: "There really isn't any reason to not let humans
        // leverage the other envs more directly").
        let (role_icon, role_tip) = if row.is_primary() {
            (
                "taste-human-symbolic",
                "Yours: the checkout the panes edit, and the chat that coordinates the rest",
            )
        } else {
            (
                "taste-agent-symbolic",
                "An agent's environment: its agent works here, and so can you — edit its \
                 files, commit, or take over its chat. Its branch reaches yours by Publish \
                 and review.",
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
        // Line two: what it is doing, and the marks that qualify it.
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
        // The pills: the word in the row's own text, and hits inside its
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

        let live = &row.live;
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
        // Stalled: "idle, holding commits nobody else has a copy of" —
        // a warning about destroying it, and the one thing on this row
        // that no stage carries.
        if live.stalled {
            marks.append(
                &gtk::Image::builder()
                    .icon_name("dialog-warning-symbolic")
                    .css_classes(["env-stalled"])
                    .pixel_size(12)
                    .valign(gtk::Align::Center)
                    .tooltip_text(
                        "Idle, holding commits nobody else has a copy of, and never \
                         published — check before destroying",
                    )
                    .build(),
            );
        }
        let sparkline = Sparkline::new();
        box_.append(&sparkline.widget);

        // Every row can be selected: the selection is where the panes aim.
        // Activating one — Enter on a search hit, a double click — selects
        // it, which is the same.
        let widget = gtk::ListBoxRow::builder()
            .child(&box_)
            .activatable(true)
            .selectable(true)
            .build();

        // EVERY row carries the menu, the primary's included. What the
        // menu offers is decided per row (`show_context_menu`).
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

    /// The row's menu: what its environment is, past the bar's buttons —
    /// Open Review, Rename, and Nuke.
    ///
    /// The section came off the console's `⋮` menu when its environment
    /// tab was dissolved (2026-09-06). Start / Stop / Rebuild / Remove did
    /// not come with it: those are the intervention bar's buttons, on the
    /// same subject, and one gesture per action is the rule this panel
    /// follows. What is here is what the bar has no room for and what only
    /// makes sense pointed at a particular row.
    ///
    /// Built per summoning, and every item's closure holds the
    /// ENVIRONMENT. The list is rebuilt by every refresh, so an index
    /// captured here would name a different row by the time it was used.
    fn show_context_menu(
        self: &Rc<Self>,
        anchor: &gtk::ListBoxRow,
        id: &str,
        at: Option<(f64, f64)>,
    ) {
        use gtk::gio;

        let environment = {
            let shown = self.shown.borrow();
            let Some(row) = shown.iter().find(|row| row.id == id) else {
                return;
            };
            row.live.clone()
        };

        let actions = gio::SimpleActionGroup::new();
        let add_action = |name: &str, enabled: bool, callback: Box<dyn Fn() + 'static>| {
            let action = gio::SimpleAction::new(name, None);
            action.set_enabled(enabled);
            action.connect_activate(move |_, _| callback());
            actions.add_action(&action);
        };

        let menu = gio::Menu::new();
        // Open Review leads: merging before looking is the thing the
        // review exists to prevent, so the way TO the work sits above the
        // ways of ending it. It is offered once the environment has a
        // branch of record to review. Remove is not here — it is the bar's,
        // and one gesture per action is this panel's rule.
        {
            let live = environment;
            let env_section = gio::Menu::new();
            if live.published {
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

    /// Rebuild the list even though the rows did not change — the query,
    /// the checks, and the filter are the panel's state, not the rows'.
    fn rerender(self: &Rc<Self>) {
        self.close_context_menu();
        self.shown.borrow_mut().clear();
        self.render();
    }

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

    /// The id of the selected row, if a row is selected.
    fn selected_id(&self) -> Option<String> {
        let row = self.list.selected_row()?;
        let index = usize::try_from(row.index()).ok()?;
        Some(self.listed.borrow().get(index)?.id.clone())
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
        let selected = self.selected_id();
        targets_of(
            &self.shown.borrow(),
            &self.checked.borrow(),
            selected.as_deref(),
        )
    }

    /// TASTE_PROBE_HOLD only: Remove held `progress` of the way to
    /// confirming — the completion ring, which a screenshot cannot
    /// otherwise catch.
    #[doc(hidden)]
    pub fn seed_hold_for_probe(&self, progress: f64) {
        self.destroy_button.pose_for_probe(progress);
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

    /// The bar's buttons, from whatever it is aimed at: Start a stopped
    /// environment (or move one), Stop a running one, Rebuild any, and
    /// Remove any but the primary's. Stop and Rebuild apply to the primary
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
            matches!(row.live.light, Light::Green | Light::Amber)
        }));
        // Rebuild wants an environment, in any state: a stopped one is
        // rebuilt and started, a running one rebuilt in place.
        self.rebuild_button.set_sensitive(!rows.is_empty());
        self.destroy_button
            .widget
            .set_sensitive(any(&|row| !row.is_primary()));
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
            if let Some(hook) = self.on_rebuild.borrow().as_ref() {
                hook(row.live.env);
            }
        }
        self.clear_checks();
    }

    /// Start every target a Start changes: started where it is, or moved
    /// to `host`.
    ///
    /// The ones that are already running there are skipped rather than
    /// refused: the button is live because *something* in the selection
    /// can start, and starting the rest of a batch is what was asked for.
    fn start_selected(self: &Rc<Self>, host: taste_core::environment::Host) {
        for row in self.target_rows() {
            if !can_start(&row, host) {
                continue;
            }
            if let Some(hook) = self.on_start_environment.borrow().as_ref() {
                hook(row.live.env.clone(), host);
            }
        }
        self.clear_checks();
    }

    /// Stop every target whose container is up.
    fn stop_selected(self: &Rc<Self>) {
        for row in self.target_rows() {
            if !matches!(row.live.light, Light::Green | Light::Amber) {
                continue;
            }
            if let Some(hook) = self.on_stop.borrow().as_ref() {
                hook(row.live.env);
            }
        }
        self.clear_checks();
    }

    /// Remove every selected environment; the hold on the trash can was
    /// the confirmation. The registry reports what went —
    /// the clone, the container, the volumes — in the toast the console
    /// raises. Never the primary's.
    fn destroy_selected(self: &Rc<Self>) {
        for row in self.target_rows() {
            if row.is_primary() {
                continue;
            }
            if let Some(hook) = self.on_destroy.borrow().as_ref() {
                hook(row.live.env);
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
    /// Bring one row into view, once the list has had a chance to lay
    /// itself out — a row appended this frame has no allocation yet, so
    /// its position is not known until the frame clock has been round.
    fn scroll_to(&self, row: &gtk::ListBoxRow) {
        let scroller = self.scroller.clone();
        let row = row.clone();
        // A timeout rather than an idle: an idle waits behind every frame,
        // and a window with a spinner in it draws one after another.
        glib::timeout_add_local_once(Duration::ZERO, move || scroll_into_view(scroller, row, 20));
    }
}

/// Scroll `scroller` so `row` is whole on screen — once the row has been
/// laid out, asking again a frame later up to `tries` times, since a row
/// built in this frame, or a list just given its height, has no place yet.
fn scroll_into_view(scroller: gtk::ScrolledWindow, row: gtk::ListBoxRow, tries: u32) {
    // A row a rebuild has taken out of the list is never placed.
    if row.parent().is_none() {
        return;
    }
    let adjustment = scroller.vadjustment();
    let placed = row
        .compute_bounds(&scroller)
        .filter(|bounds| row.is_mapped() && bounds.height() > 0.0)
        .map(|bounds| {
            let top = f64::from(bounds.y()) + adjustment.value();
            (top, top + f64::from(bounds.height()))
        })
        .filter(|(_, bottom)| *bottom <= adjustment.upper());
    let Some((top, bottom)) = placed else {
        if tries > 0 {
            glib::timeout_add_local_once(Duration::from_millis(50), move || {
                scroll_into_view(scroller, row, tries - 1)
            });
        }
        return;
    };
    // Only when it is not already whole on screen: scrolling a row the
    // user can see is a jump they did not ask for.
    if top < adjustment.value() {
        adjustment.set_value(top);
    } else if bottom > adjustment.value() + adjustment.page_size() {
        adjustment.set_value(bottom - adjustment.page_size());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::{assemble, ChatBinding, EnvFacts, Spend};
    use taste_core::state::WorkspaceState;

    fn env(slug: &str) -> EnvironmentId {
        EnvironmentId::parse(slug).unwrap()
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
        }
    }

    fn running() -> SupervisorState {
        SupervisorState::Running {
            container_id: "abc123".into(),
            change: None,
        }
    }

    /// The fleet, with names as the state file holds them: the `i-` ids an
    /// environment made for an issue kept, and an `e-` one.
    fn fleet(facts: Vec<EnvFacts>) -> Vec<FleetRow> {
        let mut state = WorkspaceState::default();
        for (id, name) in [
            ("i-0007", "The composer loses a draft"),
            ("i-0002", "Cost of a stopped environment"),
            ("e-k7m2qx", "Payments spike"),
        ] {
            state.set_environment_name(&env(id), Some(name));
        }
        assemble(facts, &state, &[])
    }

    fn row_at(stage: Stage, light: Light) -> Row {
        Row {
            id: "i-1".into(),
            title: "one".into(),
            stage,
            attention: false,
            live: Live {
                cloud: false,
                env: env("i-1"),
                primary: false,
                light,
                busy: false,
                awaits_user: false,
                unpublished: false,
                stalled: false,
                published: false,
                current: false,
                detail: String::new(),
                publish: String::new(),
                spend: String::new(),
            },
        }
    }

    fn target_row(id: &str) -> Row {
        let mut row = row_at(Stage::Stopped, Light::Off);
        row.id = id.into();
        row
    }

    fn checks(ids: &[&str]) -> std::collections::HashSet<String> {
        ids.iter().map(|id| (*id).to_string()).collect()
    }

    #[test]
    fn the_status_filter_buckets_and_counts_the_stages() {
        use StatusFilter as F;
        assert!(F::Live.admits(Stage::Starting) && F::Live.admits(Stage::Running));
        assert!(!F::Live.admits(Stage::Stopped));
        assert!(F::Stopped.admits(Stage::Stopped) && !F::Stopped.admits(Stage::Running));
        assert_eq!(F::ALL[0], F::All);

        let rows = rows(
            &fleet(vec![
                facts("primary", running()),
                facts("i-0007", running()),
                facts("i-0002", SupervisorState::Stopped),
                facts("e-k7m2qx", SupervisorState::Building),
            ]),
            None,
        );
        // All 3 · Live 2 · Stopped 1 — Personal, which every filter shows,
        // is in none of them.
        assert_eq!(filter_counts(&rows), [3, 2, 1]);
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

    /// Each Start acts where it would change something: an environment on
    /// the other kind of VM is moved; one stopped where it is is started;
    /// one running where it is is left alone; the primary is never moved.
    #[test]
    fn each_start_acts_where_it_changes_something() {
        use taste_core::environment::Host::{Cloud, Local};
        let running_here = row_at(Stage::Running, Light::Green);
        assert!(!can_start(&running_here, Local));
        assert!(can_start(&running_here, Cloud), "moves it to the cloud");
        let mut running_there = row_at(Stage::Running, Light::Green);
        running_there.live.cloud = true;
        assert!(can_start(&running_there, Local), "moves it here");
        assert!(!can_start(&running_there, Cloud));
        let stopped = row_at(Stage::Stopped, Light::Off);
        assert!(can_start(&stopped, Local) && can_start(&stopped, Cloud));
        let mut primary = row_at(Stage::Stopped, Light::Off);
        primary.live.primary = true;
        assert!(!can_start(&primary, Local) && !can_start(&primary, Cloud));
    }

    /// The supervisor's state, as positions: on its way, up, or off — and a
    /// failure is off, said in red on the health badge.
    #[test]
    fn a_stage_is_a_position_and_never_a_condition() {
        let stage = |state| {
            rows(&fleet(vec![facts("i-0007", state)]), None)
                .remove(1)
                .stage
        };
        assert_eq!(stage(SupervisorState::Building), Stage::Starting);
        assert_eq!(stage(running()), Stage::Running);
        assert_eq!(stage(SupervisorState::Stopped), Stage::Stopped);
        assert_eq!(stage(SupervisorState::NoConfig), Stage::Stopped);
        let failed = rows(
            &fleet(vec![facts(
                "i-0007",
                SupervisorState::Failed {
                    message: "the build broke".into(),
                },
            )]),
            None,
        )
        .remove(1);
        assert_eq!(failed.stage, Stage::Stopped);
        assert_eq!(standing_of(&failed).health, Some(Light::Red));
        assert!(Stage::Stopped.dim() && !Stage::Running.dim() && !Stage::Starting.dim());
    }

    /// Attention is the agent stopped on the user, and nothing else.
    #[test]
    fn attention_is_badged_only_when_the_agent_is_waiting_on_a_person() {
        let mut waiting = facts("i-0007", running());
        waiting.chat = Some(ChatBinding {
            label: "Claude Code".into(),
            busy: false,
            awaits_user: true,
            orchestrator: false,
        });
        let mut busy = facts("i-0002", running());
        busy.chat = Some(ChatBinding {
            label: "Claude Code".into(),
            busy: true,
            awaits_user: false,
            orchestrator: false,
        });
        let rows = rows(&fleet(vec![waiting, busy]), None);
        let by = |id: &str| rows.iter().find(|row| row.id == id).unwrap();
        assert!(standing_of(by("i-0007")).attention);
        assert!(!standing_of(by("i-0002")).attention);
    }

    /// Health reports on a container, so a row with nothing running says
    /// nothing (David, 2026-09-09: "don't show any health indicator if the
    /// environment is intentionally stopped (or has never been started)").
    #[test]
    fn health_is_absent_when_there_is_nothing_to_report() {
        assert!(standing_of(&row_at(Stage::Stopped, Light::Off))
            .health
            .is_none());
        assert!(standing_of(&row_at(Stage::Running, Light::Unknown))
            .health
            .is_none());
        assert_eq!(
            standing_of(&row_at(Stage::Running, Light::Green)).health,
            Some(Light::Green)
        );
    }

    /// What the intervention bar acts on, and when it is there at all: checks
    /// win when there are any; the selected row stands in when there are
    /// none; and neither means no subject, which is what hides the bar.
    #[test]
    fn checks_win_over_the_selection_and_neither_means_no_bar() {
        let rows = [target_row("i-1"), target_row("i-2"), target_row("i-3")];
        assert_eq!(
            targets_of(&rows, &checks(&[]), Some("i-2")),
            vec!["i-2".to_string()]
        );
        assert_eq!(
            targets_of(&rows, &checks(&["i-1", "i-3"]), Some("i-2")),
            vec!["i-1".to_string(), "i-3".to_string()]
        );
        assert!(targets_of(&rows, &checks(&[]), None).is_empty());
    }

    /// A check on a row that is no longer on screen counts for nothing
    /// rather than acting invisibly.
    #[test]
    fn a_check_on_a_row_that_is_not_shown_does_not_act() {
        let rows = [target_row("i-1")];
        assert!(targets_of(&rows, &checks(&["i-9"]), None).is_empty());
        assert_eq!(
            targets_of(&rows, &checks(&["i-9"]), Some("i-1")),
            vec!["i-1".to_string()]
        );
    }

    #[test]
    fn the_primary_row_is_searchable_by_its_name() {
        let list = rows(&fleet(vec![facts("primary", running())]), None);
        let primary = &list[0];
        assert!(primary.is_primary());
        let hit = crate::search::Query::new("personal");
        assert!(row_matches(primary, &hit));
        assert_eq!(row_hits(primary, &hit), 1);
        let miss = crate::search::Query::new("varlink");
        assert!(!row_matches(primary, &miss));
        assert_eq!(row_hits(primary, &miss), 0);
        let none = crate::search::Query::new("");
        assert!(row_matches(primary, &none));
        assert_eq!(row_hits(primary, &none), 0);
    }

    #[test]
    fn the_primary_row_is_first_named_personal_and_is_home() {
        let list = rows(&fleet(vec![facts("primary", running())]), None);
        let first = &list[0];
        assert_eq!(first.title, PRIMARY_TITLE);
        assert!(first.is_primary() && first.is_current());
        assert_eq!(first.live.light, Light::Green);
        assert!(first.tooltip().contains("your own checkout"));

        // No fleet yet: the row still exists and says it does not know.
        let cold = rows(&[], None);
        assert_eq!(cold.len(), 1);
        assert_eq!(cold[0].live.light, Light::Unknown);
    }

    /// Personal first, then every other environment by its name — the
    /// `i-` ones of environments made for issues beside the `e-` ones.
    #[test]
    fn personal_leads_and_the_rest_sort_by_name() {
        let rows = rows(
            &fleet(vec![
                facts("i-0007", running()),
                facts("e-k7m2qx", SupervisorState::Stopped),
                facts("primary", running()),
                facts("i-0002", SupervisorState::Stopped),
            ]),
            None,
        );
        let titles: Vec<&str> = rows.iter().map(|row| row.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                PRIMARY_TITLE,
                "Cost of a stopped environment",
                "Payments spike",
                "The composer loses a draft",
            ]
        );
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, ["primary", "i-0002", "e-k7m2qx", "i-0007"]);
    }

    #[test]
    fn an_environment_waiting_on_the_user_says_so() {
        let mut waiting = facts("i-0007", running());
        waiting.chat = Some(ChatBinding {
            label: "Claude Code".into(),
            busy: false,
            awaits_user: true,
            orchestrator: false,
        });
        let rows = rows(
            &fleet(vec![facts("primary", running()), waiting]),
            Some(&env("i-0007")),
        );
        let row = rows.iter().find(|row| row.id == "i-0007").unwrap();
        assert_eq!(row.stage, Stage::Running);
        assert_eq!(row.live.light, Light::Amber);
        assert!(row.live.awaits_user && row.is_current() && !row.is_primary());
        let tip = row.tooltip();
        assert!(
            tip.starts_with("i-0007 — The composer loses a draft"),
            "{tip}"
        );
        assert!(tip.contains("waiting for an answer"), "{tip}");
        assert!(!rows[0].is_current(), "one current row");
    }

    /// A hover is a glance: whatever a row has to say fits on two lines.
    #[test]
    fn a_tooltip_is_two_lines_at_most() {
        let mut waiting = facts("i-0007", running());
        waiting.git = Some(crate::fleet::EnvGit {
            branch: Some("work".into()),
            unpublished: 3,
            dirty: 1,
        });
        let rows = rows(&fleet(vec![facts("primary", running()), waiting]), None);
        for row in &rows {
            let tip = row.tooltip();
            assert!(tip.lines().count() <= 2, "{tip:?}");
        }
    }

    /// Commits nobody else has, and nobody at the keyboard: the row warns,
    /// and its menu's Open Review waits for a branch of record to exist.
    #[test]
    fn a_stalled_row_warns_and_a_published_one_can_be_reviewed() {
        let mut stalled = facts("i-0007", SupervisorState::Stopped);
        stalled.git = Some(crate::fleet::EnvGit {
            branch: Some("work".into()),
            unpublished: 2,
            dirty: 0,
        });
        let fleet = crate::fleet::assemble(
            vec![facts("primary", running()), stalled],
            &taste_core::state::WorkspaceState::default(),
            &["agents/i-0007".into()],
        );
        let rows = rows(&fleet, None);
        let row = rows.iter().find(|row| row.id == "i-0007").unwrap();
        assert!(row.live.stalled && row.live.published);
        assert!(
            row.tooltip().contains("unpublished commits"),
            "{}",
            row.tooltip()
        );
        assert!(!rows[0].live.stalled && !rows[0].live.published);
    }

    #[test]
    fn the_query_matches_name_and_id() {
        use crate::search::Query;
        let rows = rows(
            &fleet(vec![
                facts("primary", running()),
                facts("i-0007", running()),
            ]),
            None,
        );
        assert!(!row_matches(&rows[0], &Query::new("zzz")));
        let composer = rows.iter().find(|row| row.id == "i-0007").unwrap();
        assert!(
            row_matches(composer, &Query::new("draft"))
                && row_matches(composer, &Query::new("0007"))
        );
        assert!(!row_matches(composer, &Query::new("varlink")));
        assert!(
            row_matches(composer, &Query::new("  ")),
            "blank is no filter"
        );
    }

    #[test]
    fn the_second_line_says_what_the_environment_is_doing() {
        let rows = rows(
            &fleet(vec![
                facts("primary", running()),
                facts("i-0007", running()),
            ]),
            None,
        );
        let row = rows.iter().find(|row| row.id == "i-0007").unwrap();
        assert!(row.caption().contains("running"), "{}", row.caption());
    }

    #[test]
    fn the_state_glyphs_are_distinct() {
        let icons = [Stage::Starting, Stage::Running, Stage::Stopped].map(Stage::icon);
        for (i, a) in icons.iter().enumerate() {
            for b in &icons[i + 1..] {
                assert_ne!(a, b, "every stage needs its own glyph");
            }
        }
        // ...and none of them is a checkbox OF ANY KIND: the slot they
        // live in becomes a real one on hover, so a stage drawn as a box
        // reads as a row somebody checked.
        for icon in icons {
            assert!(
                !icon.contains("checkbox") && !icon.contains("radio-checked"),
                "{icon} is a checkbox, and shares a slot with a real one"
            );
        }
    }
}
