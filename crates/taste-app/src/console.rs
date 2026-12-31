//! Bottom pane: one flat strip of tabs — `[resources] [terminal…]`.
//!
//! It is the selected environment's **machine room**: what podman is
//! holding for it, and the shells running in it. Everything that used to
//! be an "Environment" tab beside these is gone (2026-09-06): the state in
//! words and the traffic light are the backlog row's, the actions are that
//! row's `⋮` menu and the backlog header's, the interventions open under
//! the backlog's list, the review's judgment sits on the
//! review tab in the editor, and the build log is a document the Logs
//! section opens like a file. Every one of those had a second, better home
//! already; the tab was the last place that drew them twice.
//!
//! **No nested tab sets**: Resources used to be one page of an
//! `AdwViewStack` behind an inline switcher inside a single tab, which put
//! a row of tab-shaped controls under a row of tabs. Every leaf view is a
//! first-class tab in this pane's one strip — and below
//! `CONSOLIDATED_MAX_WIDTH_SP` these pages are *transferred* into the
//! editor's strip, because down there the window has one strip and this
//! pane is not one of its regions any more. Everything that adds or raises
//! a page asks `host()`, never `tabs`.
//!
//! It is still where the off-thread git and podman passes live, and it
//! still assembles the fleet — the rows the backlog, gadget mode and
//! varlink all render. That is a *model* job, not a drawing one, and it
//! stays here because this is where the passes are.
//!
//! Terminal tabs spawn in an execution context resolved at spawn time
//! through `ExecContext` — which is what makes container reloads invisible
//! to existing tabs and automatic for new ones — and register themselves in
//! the shell roster, so the user's own shells are as visible in the fleet
//! as the agent's are.

use adw::prelude::*;
use gtk::glib;

/// Match the terminal to the IDE's (= desktop's) light/dark mode, from the
/// one palette (`palette.rs`) — and give VTE's search highlight the hit
/// colours, so a selected hit looks the same in a terminal as in a file.
fn apply_terminal_theme(terminal: &vte4::Terminal) {
    let dark = adw::StyleManager::default().is_dark();
    let (fg, bg) = if dark {
        crate::palette::TERMINAL_DARK
    } else {
        crate::palette::TERMINAL_LIGHT
    };
    let colors = if dark {
        &crate::palette::ANSI_TERMINAL
    } else {
        &crate::palette::ANSI_TERMINAL_LIGHT
    };
    let palette: Vec<gtk::gdk::RGBA> = colors.iter().map(|c| crate::palette::rgba(c)).collect();
    let palette_refs: Vec<&gtk::gdk::RGBA> = palette.iter().collect();
    terminal.set_colors(
        Some(&crate::palette::rgba(fg)),
        Some(&crate::palette::rgba(bg)),
        &palette_refs,
    );
    terminal.set_color_highlight(Some(&crate::palette::rgba(crate::palette::hit_background(
        dark,
    ))));
    terminal.set_color_highlight_foreground(Some(&crate::palette::rgba(
        crate::palette::hit_foreground(dark),
    )));
}

/// Where a scrollback scan is: which terminal, which row, what it found.
struct ScrollbackScan {
    terminal: usize,
    row: i64,
    rows_done: i64,
    /// Listing items per terminal (the tab on screen's are shown).
    items: Vec<Vec<crate::results::Item>>,
    /// Hits per environment id, for the backlog rows.
    counts: HashMap<String, usize>,
    count: usize,
    running: bool,
    /// How many items the listing last drew, and when: the throttle.
    rendered_items: usize,
    rendered_at: std::time::Instant,
}

/// The VTE inside a tab page, if the page is a terminal's.
fn find_terminal(widget: &gtk::Widget) -> Option<vte4::Terminal> {
    if let Some(terminal) = widget.downcast_ref::<vte4::Terminal>() {
        return Some(terminal.clone());
    }
    let mut child = widget.first_child();
    while let Some(current) = child {
        if let Some(found) = find_terminal(&current) {
            return Some(found);
        }
        child = current.next_sibling();
    }
    None
}

/// How much of a finished command tab is handed on with its exit event:
/// enough for a sign-in's closing lines, and nothing like a transcript.
const TAIL_ROWS: i64 = 60;

/// Rows `start..=end` of a terminal's scrollback as plain text, one line
/// per row. Through `vte_terminal_get_text_range_format`, which the
/// binding does not wrap; rows are the terminal's own absolute row
/// numbers, the ones its vertical adjustment scrolls in.
/// The link under a point: the one the program marked (OSC 8), else a URL
/// the text itself spells.
fn link_at(terminal: &vte4::Terminal, x: f64, y: f64) -> Option<String> {
    terminal
        .check_hyperlink_at(x, y)
        .or_else(|| terminal.check_match_at(x, y).0)
        .map(|url| url.to_string())
}

fn terminal_rows(terminal: &vte4::Terminal, start: i64, end: i64) -> String {
    use glib::translate::ToGlibPtr;
    if end < start {
        return String::new();
    }
    let columns = terminal.column_count() as std::ffi::c_long;
    let mut length: usize = 0;
    // SAFETY: a live VTE on the GTK thread; the returned string is ours to
    // free, and is copied out before it is.
    unsafe {
        let pointer = vte4::ffi::vte_terminal_get_text_range_format(
            terminal.to_glib_none().0,
            vte4::ffi::VTE_FORMAT_TEXT,
            start as std::ffi::c_long,
            0,
            end as std::ffi::c_long,
            columns,
            &mut length,
        );
        if pointer.is_null() {
            return String::new();
        }
        let text = std::ffi::CStr::from_ptr(pointer)
            .to_string_lossy()
            .into_owned();
        glib::ffi::g_free(pointer as *mut _);
        text
    }
}

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use taste_core::environment::EnvironmentId;
use taste_core::quota::QuotaSnapshot;
use taste_core::{ShellId, ShellKind, ShellSink, Workspace};
use taste_devcontainer::{
    EnvironmentRegistry, ResourceInfo, ResourceKind, Supervisor, SupervisorState,
};
use vte4::prelude::*;

use crate::fleet::{self, ChatBinding, EnvFacts, EnvGit, FleetRow, PoolFacts};
use crate::hover::FullTextOnHover;

/// How the window answers "which chat works in this environment".
pub type ChatLookup = Box<dyn Fn(&EnvironmentId) -> Option<ChatBinding>>;
/// How the review band aims the git views at an environment's branch.
///
/// A hook rather than a call, because the views it aims are the file
/// tree's: the changed-file list, the diff face of the editor, and the
/// bulk-op pane under them. The console knows which branch; the tree knows
/// how to show one.
/// Takes the branch of record and the branch it is read against.
pub type OpenReviewHook = Box<dyn Fn(String, String)>;
/// How the assembled fleet reaches its other renderers: the rows.
pub type FleetChangedHook = Box<dyn Fn(&[FleetRow])>;

/// What the review band knows about one environment's branch: the single
/// mergedness fact ([`taste_git::Mergedness`]) plus the target it was asked
/// against.
///
/// Computed off the main thread with the rest of the git pass and held,
/// like every other git fact here — a render must not walk a repository.
/// `None` for an environment that has never published: absent is not
/// "not merged", and a band that said "0 commits ahead" of a branch that
/// does not exist would be the one lie this whole lifecycle exists to
/// avoid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewFacts {
    pub branch: String,
    pub target: String,
    pub mergedness: Option<taste_git::Mergedness>,
}

impl ReviewFacts {
    /// The judgment row's fact line: the branch, the target, and how far
    /// apart they are — asked fresh, never latched. A force-moved target
    /// un-merges the work and this says so.
    pub fn detail(&self) -> String {
        let Some(merged) = &self.mergedness else {
            return format!(
                "{} has never been published, so there is nothing to review against {}.",
                self.branch, self.target
            );
        };
        let mut text = if merged.merged {
            format!(
                "{} → {} · already in {}",
                self.branch, self.target, self.target
            )
        } else {
            format!(
                "{} → {} · {} commit{} ahead",
                self.branch,
                self.target,
                merged.ahead,
                if merged.ahead == 1 { "" } else { "s" }
            )
        };
        // Behind is the number that decides whether Merge can do anything:
        // review merges are fast-forward only, so a branch the target has
        // moved past is not mergeable until its environment rebases.
        if !merged.merged && merged.behind > 0 {
            text.push_str(&format!(" · {} behind — not a fast-forward", merged.behind));
        }
        if let Some(note) = &merged.note {
            text.push_str(&format!(" · {note}"));
        }
        text
    }

    /// Whether Merge is a thing to offer. Work already in the target has
    /// nothing to merge, and work the target has moved past cannot
    /// fast-forward; a button that would do nothing is worse than a
    /// disabled one that says why ([`ReviewFacts::why_not_mergeable`]).
    pub fn mergeable(&self) -> bool {
        self.mergedness
            .as_ref()
            .is_some_and(|merged| !merged.merged && merged.behind == 0)
    }

    /// The sentence a disabled Merge button carries. `None` when it is
    /// enabled.
    pub fn why_not_mergeable(&self) -> Option<String> {
        let merged = self.mergedness.as_ref()?;
        if merged.merged {
            return Some("Nothing to merge: this work is already in.".to_string());
        }
        if merged.behind > 0 {
            return Some(format!(
                "Not a fast-forward: {} is {} commit{} behind {}. Merging is fast-forward \
                 only, so its environment has to update_from_main, rebase onto {}, and \
                 publish again.",
                self.branch,
                merged.behind,
                if merged.behind == 1 { "" } else { "s" },
                self.target,
                self.target
            ));
        }
        None
    }
}

/// Who renders the subscription pool. Separate from the fleet hook on
/// purpose: the fleet is per-environment and this is the one pool all of
/// it draws on, so they change for different reasons and at different
/// times.
pub type PoolChangedHook = Box<dyn Fn(&PoolFacts)>;

/// How this pane raises an intervention — rename or destroy — in the
/// backlog's panel, under the row the environment is. Returns the panel's
/// content box.
///
/// A hook rather than a panel of its own: the convention is a panel at the
/// bottom of the subpanel the question is about (`intervention.rs`) and
/// never a modal, an environment is a backlog row, and the pane that used
/// to hold a panel of its own is gone.
pub type OpenInterventionHook = Box<dyn Fn(&str) -> gtk::Box>;

/// What the Resources tab is for, before podman has said how big it is.
const RESOURCES_TOOLTIP: &str = "This environment's containers, volumes, and images";

/// A VM row's four sparklines and their readings, or a running
/// container's three. Each graph and its glyph share one box, and the
/// reading is that box's tooltip, so the glyph says what the graph says
/// (David, 2026-09-21: "The icons next to the sparklines for VM resources
/// should have the same tooltips as the graphs").
///
/// A container's differ in two ways (David, 2026-12-06: "sparklines per
/// container, not just per VM"). Its CPU is counted in CPUs, as `top`
/// counts a process, since a share of a VM it may be granted a fraction of
/// says nothing about whether it is at its own limit. It has no disk
/// graph: the guest delegates no `io` controller to its user cgroups, so
/// podman counts no container's block I/O, and a graph that is always
/// flat would say the container writes nothing
/// (`EnvironmentRegistry::container_usage`).
struct VmGraphs {
    widget: gtk::Box,
    container: bool,
    cpu: (gtk::Box, crate::sparkline::Sparkline),
    memory: (gtk::Box, crate::sparkline::Sparkline),
    disk: Option<(gtk::Box, crate::sparkline::Sparkline)>,
    network: (gtk::Box, crate::sparkline::Sparkline),
}

impl VmGraphs {
    fn new() -> Self {
        Self::build(false)
    }

    fn for_container() -> Self {
        Self::build(true)
    }

    fn build(container: bool) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        widget.set_valign(gtk::Align::Center);
        // Each graph behind a glyph saying which resource it is (David,
        // 2026-09-21: "precede each one with an icon representing the
        // resource"): four boxed lines in a row are four boxed lines, and
        // a tooltip is not a legend. The chip and the memory module are
        // the project's own (`data/icons`); the disk and the wire are the
        // platform's.
        let make = |what: &str, icon: &str| {
            let pair = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            pair.set_valign(gtk::Align::Center);
            let glyph = gtk::Image::builder()
                .icon_name(icon)
                .pixel_size(12)
                .css_classes(["dim-label"])
                .valign(gtk::Align::Center)
                .build();
            pair.append(&glyph);
            let sparkline = crate::sparkline::Sparkline::new();
            pair.set_tooltip_text(Some(what));
            pair.append(&sparkline.widget);
            widget.append(&pair);
            (pair, sparkline)
        };
        let cpu = make("CPU", "taste-cpu-symbolic");
        let memory = make("Memory", "taste-memory-symbolic");
        let disk = (!container).then(|| make("Disk", "drive-harddisk-symbolic"));
        let network = make("Network", "network-wired-symbolic");
        Self {
            widget,
            container,
            cpu,
            memory,
            disk,
            network,
        }
    }

    fn set(&self, usage: &taste_devcontainer::VmUsage) {
        self.cpu.1.set_samples(&usage.cpu);
        self.memory.1.set_samples(&usage.memory);
        if let Some(disk) = &self.disk {
            disk.1.set_samples(&usage.disk);
        }
        self.network.1.set_samples(&usage.network);
        let peak = |series: &[u16]| series.iter().copied().max().unwrap_or(0);
        let cpu = |reading: u16| {
            if self.container {
                cpus(reading)
            } else {
                format!("{reading}%")
            }
        };
        self.cpu.0.set_tooltip_text(Some(&format!(
            "CPU — {} now, {} at the peak of the last five minutes",
            cpu(usage.cpu_now),
            cpu(peak(&usage.cpu))
        )));
        self.memory.0.set_tooltip_text(Some(&format!(
            "Memory — {} resident now, {} at the peak of the last five minutes",
            mib(usage.memory_now_mib),
            mib(u32::from(peak(&usage.memory)))
        )));
        if let Some(disk) = &self.disk {
            disk.0.set_tooltip_text(Some(&format!(
                "Disk — {} now, {} at the peak of the last five minutes",
                rate(usage.disk_now_kib_s),
                rate(u32::from(peak(&usage.disk)))
            )));
        }
        self.network.0.set_tooltip_text(Some(&format!(
            "Network — {} now, {} at the peak of the last five minutes",
            rate(usage.network_now_kib_s),
            rate(u32::from(peak(&usage.network)))
        )));
    }
}

/// The Resources view's first row: this host, its CPU, memory, and disk
/// as shares of the whole on a fixed 0–100% scale, so the room above each
/// line is the headroom, and its network on its own peak; each graph
/// amber when its resource is congested and red when something has failed
/// for want of it, the row's words saying the headroom or, when there is
/// strain, what it is (`taste_devcontainer::host`). A row of its own above
/// the VMs rather than a parent they nest under (David, 2026-12-07: "don't
/// nest anything under the host ... it's just not a productive use of the
/// space").
struct HostGraphs {
    row: gtk::Box,
    words: gtk::Box,
    /// The headroom, two lines: memory free over disk free.
    memory_free: gtk::Label,
    disk_free: gtk::Label,
    cpu: (gtk::Box, gtk::Image, crate::sparkline::Sparkline),
    memory: (gtk::Box, gtk::Image, crate::sparkline::Sparkline),
    disk: (gtk::Box, gtk::Image, crate::sparkline::Sparkline),
    network: (gtk::Box, gtk::Image, crate::sparkline::Sparkline),
}

impl HostGraphs {
    /// The row's words and graphs, appended to `row`.
    fn build(row: &gtk::Box) -> Self {
        // Two short lines rather than one long one, which the graphs and
        // the VM buttons' column left room for only the start of ("22.9
        // GiB me…"); each in its own resource's colour.
        let words = gtk::Box::new(gtk::Orientation::Vertical, 0);
        words.set_hexpand(true);
        words.set_valign(gtk::Align::Center);
        let line = || {
            let label = gtk::Label::builder()
                .css_classes(["dim-label", "caption"])
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .xalign(1.0)
                .build();
            words.append(&label);
            label
        };
        let memory_free = line();
        let disk_free = line();
        // Ellipsized only so that they ask the pane for no width of their
        // own: where they do not fit whole they are not shown at all
        // ([`Self::fit_words`]), since two "…" say nothing and the graphs'
        // tooltips say the same numbers.
        row.append(&words);
        let graphs = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        graphs.set_valign(gtk::Align::Center);
        // The VM rows' glyphs and sizes, so the host's four stand as
        // theirs do (`VmGraphs::build`).
        let make = |what: &str, icon: &str, ceiling: Option<u16>| {
            let pair = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            pair.set_valign(gtk::Align::Center);
            let glyph = gtk::Image::builder()
                .icon_name(icon)
                .pixel_size(12)
                .css_classes(["dim-label"])
                .valign(gtk::Align::Center)
                .build();
            pair.append(&glyph);
            let sparkline = crate::sparkline::Sparkline::new();
            if let Some(ceiling) = ceiling {
                sparkline.set_ceiling(ceiling);
            }
            pair.set_tooltip_text(Some(what));
            pair.append(&sparkline.widget);
            graphs.append(&pair);
            (pair, glyph, sparkline)
        };
        let cpu = make("CPU", "taste-cpu-symbolic", Some(100));
        let memory = make("Memory", "taste-memory-symbolic", Some(100));
        let disk = make("Disk", "drive-harddisk-symbolic", Some(100));
        let network = make("Network", "network-wired-symbolic", None);
        row.append(&graphs);
        Self {
            row: row.clone(),
            words,
            memory_free,
            disk_free,
            cpu,
            memory,
            disk,
            network,
        }
    }

    fn set(&self, usage: &taste_devcontainer::host::HostUsage) {
        use taste_devcontainer::host::Strain;
        // Amber for congestion, red for a failure, the glyph with its
        // graph; the theme's own colours, which the sparkline draws in
        // because it draws in its widget's.
        let paint = |widget: &gtk::Widget, strain: &Strain, quiet: &str| {
            for class in ["warning", "error", quiet] {
                if !class.is_empty() {
                    widget.remove_css_class(class);
                }
            }
            match strain {
                Strain::Clear if !quiet.is_empty() => widget.add_css_class(quiet),
                Strain::Clear => {}
                Strain::Congested(_) => widget.add_css_class("warning"),
                Strain::Failed(_) => widget.add_css_class("error"),
            }
        };
        let graph = |pair: &(gtk::Box, gtk::Image, crate::sparkline::Sparkline),
                     samples: &[u16; taste_core::activity::BUCKETS],
                     strain: &Strain,
                     words: String| {
            pair.2.set_samples(samples);
            paint(pair.1.upcast_ref(), strain, "dim-label");
            paint(pair.2.widget.upcast_ref(), strain, "");
            pair.0.set_tooltip_text(Some(&words));
        };
        graph(
            &self.cpu,
            &usage.cpu,
            &usage.cpu_strain(),
            usage.cpu_words(),
        );
        graph(
            &self.memory,
            &usage.memory,
            &usage.memory_strain(),
            usage.memory_words(),
        );
        graph(
            &self.disk,
            &usage.disk,
            &usage.disk_strain(),
            usage.disk_words(),
        );
        graph(
            &self.network,
            &usage.network,
            &Strain::Clear,
            usage.network_words(),
        );
        let Some((memory, disk)) = usage.headroom() else {
            self.memory_free.set_label("Reading…");
            return;
        };
        for (label, words, strain, tip) in [
            (
                &self.memory_free,
                memory,
                usage.memory_strain(),
                usage.memory_words(),
            ),
            (
                &self.disk_free,
                disk,
                usage.disk_strain(),
                usage.disk_words(),
            ),
        ] {
            if label.text() != words {
                label.set_label(&words);
            }
            label.set_tooltip_text(Some(&tip));
            paint(label.upcast_ref(), &strain, "dim-label");
        }
        self.fit_words();
    }

    /// The words shown only where the row has room for them whole: the
    /// row's width less what everything else on it asks, against the
    /// longer line's own width. The box they are in keeps expanding
    /// either way, so the graphs stay over the VMs'. On the tick, so a
    /// resize settles within a second.
    fn fit_words(&self) {
        let width = self.row.width();
        if width == 0 {
            return;
        }
        let mut used = 0;
        let mut gaps = 0;
        let mut child = self.row.first_child();
        while let Some(widget) = child {
            if widget != *self.words.upcast_ref::<gtk::Widget>() && widget.is_visible() {
                used += widget.measure(gtk::Orientation::Horizontal, -1).1;
                gaps += 1;
            }
            child = widget.next_sibling();
        }
        used += self.row.spacing() * gaps;
        let need = [&self.memory_free, &self.disk_free]
            .iter()
            .map(|label| {
                label
                    .create_pango_layout(Some(&label.text()))
                    .pixel_size()
                    .0
            })
            .max()
            .unwrap_or(0);
        let fits = width - used >= need;
        self.memory_free.set_visible(fits);
        self.disk_free.set_visible(fits);
    }
}

/// One drawn Resources row, for folding.
struct ResourceWidget {
    key: String,
    parent: Option<String>,
    starts_open: bool,
    widget: gtk::Widget,
}

/// `0.4 CPUs`, `1.0 CPU`, `3.2 CPUs`, from hundredths of one.
fn cpus(hundredths: u16) -> String {
    let n = f64::from(hundredths) / 100.0;
    if hundredths == 100 {
        "1.0 CPU".to_string()
    } else {
        format!("{n:.1} CPUs")
    }
}

/// `310 MiB`, `1.4 GiB`.
fn mib(mib: u32) -> String {
    if mib >= 1024 {
        format!("{:.1} GiB", f64::from(mib) / 1024.0)
    } else {
        format!("{mib} MiB")
    }
}

/// `12 KiB/s`, `3.4 MiB/s`.
fn rate(kib_s: u32) -> String {
    if kib_s >= 1024 {
        format!("{:.1} MiB/s", f64::from(kib_s) / 1024.0)
    } else {
        format!("{kib_s} KiB/s")
    }
}

pub struct Console {
    pub widget: gtk::Box,
    /// The console's OWN tab view — where its pages live at full width, and
    /// what they are transferred back into when the window grows.
    tabs: adw::TabView,
    /// The view the console's pages are actually in right now. Its own at
    /// full width; the editor's, below `CONSOLIDATED_MAX_WIDTH_SP`, where
    /// the window has one strip and this pane's tabs are grafted onto its
    /// end. Everything that adds, selects or stows a page asks this, never
    /// `tabs`, or a terminal opened while consolidated would be born in a
    /// view nobody can see.
    host: RefCell<adw::TabView>,
    /// The selection handler on whichever view is the host, so it can be
    /// moved with the pages instead of firing for a strip we left.
    host_watch: RefCell<Option<(adw::TabView, glib::SignalHandlerId)>>,
    /// This pane's one fixture: the selected environment's podman objects.
    resources_page: adw::TabPage,
    /// The results listing at the pane's foot (results.rs): hits in every
    /// terminal's scrollback. Scrollback is read on the GTK thread by
    /// necessity (VTE owns it), so it is read in bounded chunks per frame
    /// with the rule of progress up, and a new query stops the old scan
    /// (`Search::is_current`).
    results: Rc<crate::results::ResultsPanel>,
    /// Re-lists the tab on screen's hits from the current scan, for a tab
    /// change under a standing query.
    search_render: RefCell<Option<Rc<dyn Fn()>>>,
    /// The glyph each terminal tab wore before a count took its place, to
    /// put back when the query clears.
    tab_glyphs: RefCell<HashMap<adw::TabPage, gtk::gio::Icon>>,
    /// The terminals the current listing's rows point into, by the index a
    /// `Target::Terminal` carries. Snapshotted per query: a tab closed
    /// mid-scan is a target that is simply gone.
    search_terminals: RefCell<Vec<(adw::TabPage, vte4::Terminal)>>,
    /// Shell tabs running on the machine/IDE-container — retired when the
    /// devcontainer attaches (work belongs inside it).
    host_shells: RefCell<Vec<adw::TabPage>>,
    /// Shells asked for in the Flatpak before the primary had a container:
    /// none is opened on this machine there, and this many open in the
    /// container when it comes up (`add_terminal_tab_at`).
    waiting_shells: Cell<usize>,
    /// Shell tabs whose container went away under them — stopped, or
    /// replaced by a rebuild — waiting for their environment to run again,
    /// when each is reopened as a fresh shell in the new container (David,
    /// 2026-09-21: "I should have a valid shell after rebuilding my
    /// devcontainer").
    dead_shells: RefCell<Vec<(EnvironmentId, adw::TabPage)>>,
    /// The Resources view's VM rows' graphs, by domain, for the tick to
    /// feed without redrawing the list (David, 2026-09-21: "The VM section
    /// should have graphs for resource usage").
    vm_graphs: RefCell<HashMap<String, VmGraphs>>,
    /// The running containers' rows' graphs, by container name, fed on
    /// the same tick.
    container_graphs: RefCell<HashMap<String, VmGraphs>>,
    /// The running containers' status labels, with what each says: their
    /// uptime is worked out again on the tick (`age_resources`), since the
    /// list is listed again only when something about the environments
    /// changes.
    aging: RefCell<Vec<(gtk::Label, ResourceInfo)>>,
    /// The Resources rows' hold-to-confirm buttons, alive as long as the
    /// rows are. A `HoldButton` is state beside a widget, and its gestures
    /// hold that state weakly; one dropped at the end of a render leaves
    /// a button that draws and does nothing — which is how the VM row's
    /// ring never filled (David, 2026-09-21: "I should see the icon switch
    /// to the pie filling up").
    held_buttons: RefCell<Vec<Rc<crate::holdbutton::HoldButton>>>,
    /// The last readings per VM, so a list redrawn between ticks shows
    /// them at once rather than blank until the next.
    vm_usage_seed: RefCell<HashMap<String, taste_devcontainer::VmUsage>>,
    /// The host's row, and its last reading, kept as the VMs' are; and
    /// whether a probe posed that reading, which the live meter then
    /// leaves alone.
    host_graphs: RefCell<Option<HostGraphs>>,
    host_usage_seed: RefCell<Option<taste_devcontainer::host::HostUsage>>,
    host_posed: Cell<bool>,
    /// The same, per container.
    container_usage_seed: RefCell<HashMap<String, taste_devcontainer::VmUsage>>,
    /// What the user opened or folded in the Resources tree, by row key,
    /// kept across listings (`resource_starts_open` otherwise).
    resource_open: RefCell<HashMap<String, bool>>,
    /// The Resources rows as drawn, for a fold to show and hide under.
    resource_widgets: RefCell<Vec<ResourceWidget>>,
    /// The rows' trailing slot's size group, kept as long as the rows.
    resource_trailing: RefCell<Option<gtk::SizeGroup>>,
    /// The tab bar this pane owns, so the New Terminal button can be put
    /// back on it when the window grows out of the consolidated rung.
    tab_bar: adw::TabBar,
    /// "Add one more tab", which belongs to whichever BAR is currently
    /// drawing this pane's tabs. It is bar furniture, and bar furniture
    /// does not travel with a graft — see `release_new_terminal_button`.
    new_tab_button: gtk::Button,
    /// What the fleet last rendered. The unchanged-guard for row churn —
    /// state events arrive constantly and rebuilding rows under an open
    /// menu is how a popover loses its anchor.
    rows: RefCell<Vec<FleetRow>>,
    /// Whether the environments on disk had been read back at the last
    /// announcement: the rows are announced again when that changes, since
    /// what a missing environment means changes with it.
    restored_seen: Cell<bool>,
    /// The environment the panel below the list is showing.
    selected: RefCell<EnvironmentId>,
    /// Per-environment facts too expensive to compute on a render: git
    /// walks and directory walks. Filled by explicit refreshes, cached
    /// until the next one.
    git_facts: RefCell<HashMap<EnvironmentId, EnvGit>>,
    disk_facts: RefCell<HashMap<EnvironmentId, taste_devcontainer::DiskUsage>>,
    /// `agents/*` branches in the USER's checkout — where publishing lands.
    published: RefCell<Vec<String>>,
    /// The persisted workspace state, for the one thing the registry
    /// cannot say: what the user calls an environment. Held rather than
    /// re-read, because a render must not touch the filesystem.
    state: RefCell<taste_core::state::WorkspaceState>,
    /// Which chat is bound where, asked of the chat strip at render time.
    chat_lookup: RefCell<Option<ChatLookup>>,
    on_open_review: RefCell<Option<OpenReviewHook>>,
    /// Leaving the review, when a merge has landed its branch.
    on_close_review: RefCell<Option<Box<dyn Fn()>>>,
    /// Who draws the mergedness and the judgment: the editor's review
    /// tabs, which is where the user is when they are looking at the work.
    on_review_facts: RefCell<Option<Box<dyn Fn(&[ReviewFacts])>>>,
    /// The window's one intervention slot (`filetree.rs`), for rename and
    /// destroy.
    on_open_intervention: RefCell<Option<OpenInterventionHook>>,
    on_close_intervention: RefCell<Option<Box<dyn Fn()>>>,
    /// Who else renders this fleet: gadget mode and the varlink service.
    /// The console assembles once and tells them; neither goes back to the
    /// six sources for a second opinion.
    on_fleet_changed: RefCell<Option<FleetChangedHook>>,
    /// The subscription pool the whole fleet spends out of, as the proxy
    /// last saw it described, with the breakdown of who drew on it. The
    /// console is the one place that reads the proxy — everything else
    /// downstream is handed this.
    pool: RefCell<PoolFacts>,
    on_pool_changed: RefCell<Option<PoolChangedHook>>,
    /// The lifecycle roster entry mirroring each environment's build
    /// output. The stream is a roster row like any other shell — it is
    /// what an environment is "running" while it is building itself.
    lifecycle: RefCell<HashMap<EnvironmentId, ShellSink>>,
    /// The selected environment's podman resources.
    resources_list: gtk::ListBox,
    /// The tab showing each shell, and the environment it belongs to.
    ///
    /// The environment is recorded rather than looked up, because a shell
    /// that has EXITED is kept — `taste_core::ShellRoster` still exists
    /// for fleet counts and varlink, but there is no console-side list
    /// rendering it any more, so the tab itself, marked exited, is the
    /// only record that it ran — and a tab whose environment could not be
    /// answered would be a tab that belongs to whichever one is selected.
    shell_tabs: RefCell<HashMap<ShellId, (EnvironmentId, adw::TabPage)>>,
    /// Shell tabs of the environments that are not on screen. Unparented
    /// `AdwTabView`s, exactly as the editor stows its pages: a shell tab
    /// holds a live VTE — the user's own terminal among them — so it is
    /// moved out of sight, never closed.
    stowed_shells: RefCell<HashMap<EnvironmentId, adw::TabView>>,
    /// Whether this launch has copied the issues' titles onto the
    /// environments made for them ([`Console::name_from_issues`]): once a
    /// launch is enough, since a name once written stays.
    named_from_issues: Cell<bool>,
    /// Where each environment's branch stands against the merge target.
    /// Only environments that have left `Working` are in here — asking a
    /// merge-base question about every environment on every git pass would
    /// be a walk per row for a judgment nobody is looking at.
    review_facts: RefCell<HashMap<EnvironmentId, ReviewFacts>>,
    /// Created lazily on the first Flatpak log line, so projects without a
    /// manifest never see the tab.
    flatpak_log: RefCell<Option<gtk::TextView>>,
    /// Probe-only fabricated environments (TASTE_PROBE_CHECK).
    probe_rows: RefCell<Vec<EnvFacts>>,
    /// Probe-only names for those environments, held in memory rather than
    /// written to a state file a probe must not touch, and laid over
    /// whatever state the window hands in later.
    probe_names: RefCell<Vec<(EnvironmentId, String)>>,
    /// A fabricated limit snapshot for the probe, standing in for the
    /// account the screenshots cannot have.
    probe_quota: RefCell<Option<QuotaSnapshot>>,
    workspace: Workspace,
    environments: Arc<EnvironmentRegistry>,
}

impl Console {
    pub fn new(workspace: Workspace, environments: Arc<EnvironmentRegistry>) -> Rc<Self> {
        let tabs = adw::TabView::new();
        // Natural-width tabs (same rule as the editor): a new terminal
        // must not resize every existing tab.
        let tab_bar = adw::TabBar::builder()
            .view(&tabs)
            .autohide(false)
            .expand_tabs(false)
            .build();

        // New Terminal lives on the TAB BAR, at its end — the strip it adds
        // a tab to is the thing it acts on, and the platform puts "add one
        // more of these" at the end of the bar that holds them.
        //
        // Bar furniture does not graft, and that is the trap this button
        // fell into once: at the consolidated rung `Editor::graft_pages`
        // moves this pane's PAGES into the editor's strip while this tab bar
        // stays behind with the pane, so an end-action widget left here
        // would quietly leave the window at 960px. The fix is not to hide
        // the button in a page's content — it is for the rung change to
        // install it on whichever bar is hosting the family
        // (`release_new_terminal_button` / `reclaim_new_terminal_button`,
        // driven from `window.rs`'s `set_rung`).
        let new_tab_button = gtk::Button::builder()
            .icon_name("tab-new-symbolic")
            .tooltip_text("New terminal in the selected environment")
            .css_classes(["flat"])
            .valign(gtk::Align::Center)
            .build();
        // In a box so the + can be handed to the editor's bar at the
        // consolidated rung (`release_new_terminal_button`). No menu of the
        // pages beside it any more (David, 2026-10-20: "Drop the whole 'down
        // arrow' tab listing interface, both for documents and terminals").
        let end_actions = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        end_actions.append(&new_tab_button);
        tab_bar.set_end_action_widget(Some(&end_actions));

        // There is no header, no `⋮` menu and no Refresh here any more.
        // Every one of them was about the SELECTED environment, and the
        // backlog row in the flank is what the user selects it on: its
        // light and its second line say what the container is doing, its
        // `⋮` menu carries Rename and Nuke, and Refresh sits on that
        // panel's own header beside Start/Stop/Rebuild/Delete. This pane
        // draws the machine room and nothing about identity.

        // --- the selected environment's podman objects ---------------------
        let resources_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .margin_start(12)
            .margin_end(12)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        let resources_scroller = gtk::ScrolledWindow::builder()
            .child(&resources_list)
            .vexpand(true)
            .build();

        // **No nested tab sets, and no pane header either.** Resources was
        // one page of an `AdwViewStack` behind an `AdwInlineViewSwitcher`
        // INSIDE one "Environment" tab, which put a second row of
        // tab-shaped controls under the first and made "which strip am I
        // in" a question the eye had to answer twice. It is a sibling of
        // the terminals now — every leaf view is a first-class tab in its
        // region's one strip.
        let resources_page = tabs.append(&resources_scroller);
        resources_page.set_title("Resources");
        resources_page.set_icon(Some(&gtk::gio::ThemedIcon::new("drive-harddisk-symbolic")));
        resources_page.set_tooltip(RESOURCES_TOOLTIP);

        let results = crate::results::ResultsPanel::new();
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.append(&tab_bar);
        widget.append(&tabs);
        widget.append(&results.widget);
        tabs.set_vexpand(true);

        let console = Rc::new(Self {
            widget,
            host: RefCell::new(tabs.clone()),
            host_watch: RefCell::new(None),
            tabs,
            resources_page: resources_page.clone(),
            results,
            search_render: RefCell::new(None),
            tab_glyphs: RefCell::new(HashMap::new()),
            search_terminals: RefCell::new(Vec::new()),
            host_shells: RefCell::new(Vec::new()),
            waiting_shells: Cell::new(0),
            dead_shells: RefCell::new(Vec::new()),
            vm_graphs: RefCell::new(HashMap::new()),
            container_graphs: RefCell::new(HashMap::new()),
            aging: RefCell::new(Vec::new()),
            held_buttons: RefCell::new(Vec::new()),
            vm_usage_seed: RefCell::new(HashMap::new()),
            host_graphs: RefCell::new(None),
            host_usage_seed: RefCell::new(None),
            host_posed: Cell::new(false),
            container_usage_seed: RefCell::new(HashMap::new()),
            resource_open: RefCell::new(HashMap::new()),
            resource_widgets: RefCell::new(Vec::new()),
            resource_trailing: RefCell::new(None),
            tab_bar: tab_bar.clone(),
            new_tab_button: new_tab_button.clone(),
            rows: RefCell::new(Vec::new()),
            restored_seen: Cell::new(false),
            selected: RefCell::new(EnvironmentId::primary()),
            git_facts: RefCell::new(HashMap::new()),
            disk_facts: RefCell::new(HashMap::new()),
            published: RefCell::new(Vec::new()),
            state: RefCell::new(taste_core::state::WorkspaceState::default()),
            chat_lookup: RefCell::new(None),
            on_open_review: RefCell::new(None),
            on_close_review: RefCell::new(None),
            on_review_facts: RefCell::new(None),
            on_open_intervention: RefCell::new(None),
            on_close_intervention: RefCell::new(None),
            on_fleet_changed: RefCell::new(None),
            pool: RefCell::new(PoolFacts::default()),
            on_pool_changed: RefCell::new(None),
            lifecycle: RefCell::new(HashMap::new()),
            resources_list,
            shell_tabs: RefCell::new(HashMap::new()),
            stowed_shells: RefCell::new(HashMap::new()),
            named_from_issues: Cell::new(false),
            review_facts: RefCell::new(HashMap::new()),
            flatpak_log: RefCell::new(None),
            probe_rows: RefCell::new(Vec::new()),
            probe_names: RefCell::new(Vec::new()),
            probe_quota: RefCell::new(None),
            workspace,
            environments,
        });

        let weak = Rc::downgrade(&console);
        new_tab_button.connect_clicked(move |_| {
            if let Some(console) = weak.upgrade() {
                console.add_terminal_tab();
            }
        });
        // Resources is a permanent fixture.
        {
            let weak = Rc::downgrade(&console);
            console.tabs.connect_close_page(move |tabs, page| {
                let Some(console) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                console.close_request(tabs, page)
            });
        }
        console.pin_fixtures(true);
        console.watch_host();

        console.refresh_fleet();
        console.refresh_resources();
        // ...and the pane opens on the terminal it just made. It is the
        // only page here with anything in it at startup — Resources on an
        // environment nothing has built yet is an honest empty state and a
        // poor thing to open on.
        console.add_terminal_tab();
        console.refresh_environment_data(false);
        console
    }

    // --- the one query ------------------------------------------------------

    /// Answer the one query (SEARCH.md): every terminal's scrollback,
    /// listed at the pane's foot; each environment's terminal hits are
    /// counted for its backlog row through `on_inner_hits(counts, done,
    /// total)`, which also carries the scan's progress for the header's
    /// rule.
    pub fn attach_search(
        self: &Rc<Self>,
        search: &Rc<crate::search::Search>,
        on_inner_hits: impl Fn(HashMap<String, usize>, usize, usize) + 'static,
    ) {
        let on_inner_hits: Rc<dyn Fn(HashMap<String, usize>, usize, usize)> =
            Rc::new(on_inner_hits);
        {
            let weak = Rc::downgrade(self);
            let search = Rc::downgrade(search);
            let on_inner_hits = on_inner_hits.clone();
            search
                .upgrade()
                .expect("live")
                .subscribe("console", move |query, generation| {
                    let (Some(console), Some(search)) = (weak.upgrade(), search.upgrade()) else {
                        return;
                    };
                    console.answer_search(query.clone(), generation, search, on_inner_hits.clone());
                });
        }
        {
            let weak = Rc::downgrade(self);
            self.results.attach_search(search);
            search.register_placeholder(crate::search::Panel::Terminal, &self.results);
            search.register_stepper(crate::search::Panel::Terminal, move |step| {
                weak.upgrade()
                    .is_some_and(|console| console.results.step(step))
            });
        }
        {
            let weak = Rc::downgrade(self);
            let search = Rc::downgrade(search);
            let reveal: Rc<dyn Fn(&crate::results::Target)> = Rc::new(move |target| {
                let (Some(console), Some(search)) = (weak.upgrade(), search.upgrade()) else {
                    return;
                };
                console.reveal_hit(target, &search.query());
            });
            let on_select = reveal.clone();
            self.results.set_on_select(move |target| on_select(target));
            self.results.set_on_activate(move |target| reveal(target));
        }
    }

    /// Rows of scrollback an `ide_find` reads per terminal, from the end:
    /// a bounded synchronous read on the GTK thread, since the tool is
    /// answered in one turn rather than in chunks per frame.
    const FIND_ROWS_PER_TERMINAL: i64 = 5000;

    /// Hits in every terminal's scrollback — the caller's environment's,
    /// or everyone's — for `ide_find`.
    pub fn find_in_scrollback(
        &self,
        query: &crate::search::Query,
        scope: &taste_core::orchestration::FindScope,
    ) -> Vec<taste_core::orchestration::TerminalHit> {
        let host = self.host();
        let mut hits = Vec::new();
        for index in 0..host.n_pages() {
            let page = host.nth_page(index);
            let Some(terminal) = find_terminal(&page.child()) else {
                continue;
            };
            let env = self
                .shell_tabs
                .borrow()
                .values()
                .find(|(_, tab)| *tab == page)
                .map(|(env, _)| env.clone())
                .unwrap_or_else(|| self.selected.borrow().clone());
            if let taste_core::orchestration::FindScope::Environment(wanted) = scope {
                if *wanted != env {
                    continue;
                }
            }
            let Some(adjustment) = terminal.vadjustment() else {
                continue;
            };
            let hi = adjustment.upper() as i64;
            let lo = (adjustment.lower() as i64).max(hi - Self::FIND_ROWS_PER_TERMINAL);
            let text = terminal_rows(&terminal, lo, hi - 1);
            let (_, lines) = taste_core::search::search_text(&text, query, 40);
            let title = page.title().to_string();
            for (line, snippet) in lines {
                hits.push(taste_core::orchestration::TerminalHit {
                    env: env.clone(),
                    tab: title.clone(),
                    row: lo + i64::from(line) - 1,
                    text: snippet,
                });
            }
        }
        hits
    }

    /// Rows of scrollback read per frame. VTE hands text back as one
    /// string per range, so this is also the size of the string searched
    /// per step; a ten-thousand-line scrollback is twenty-five steps.
    const SCROLLBACK_CHUNK_ROWS: i64 = 400;

    /// The listing at this pane's foot is the **tab on screen's** (SEARCH.md
    /// rule 2): the selected terminal's scrollback lines, and nothing on
    /// Resources. Every terminal is still scanned, for the per-environment
    /// counts the backlog rows wear — but only the selected one is listed,
    /// and a tab change re-lists from the scan already done.
    ///
    /// The environment log is not searched here any more: it is a document
    /// in the editor's strip (`logview.rs`), and the editor answers the
    /// query for its own documents.
    fn answer_search(
        self: &Rc<Self>,
        query: crate::search::Query,
        generation: u64,
        search: Rc<crate::search::Search>,
        on_inner_hits: Rc<dyn Fn(HashMap<String, usize>, usize, usize)>,
    ) {
        use crate::results::{safe_markup, Item, Target};
        debug_assert_eq!(
            search.generation(),
            generation,
            "answering a query that is not the box's"
        );
        *self.search_render.borrow_mut() = None;
        if query.is_empty() {
            self.results.hide();
            search.report("console", crate::search::Status::default());
            search.set_panel_hits(crate::search::Panel::Terminal, 0);
            on_inner_hits(HashMap::new(), 0, 0);
            // The glyphs come back onto the tabs that wore a count.
            for (page, glyph) in self.tab_glyphs.borrow_mut().drain() {
                page.set_icon(Some(&glyph));
            }
            return;
        }
        // The terminals: every page in the strip with a VTE in it, whoever
        // it belongs to — the user's shells, the agent's, the mirrors.
        let host = self.host();
        let mut terminals: Vec<(adw::TabPage, vte4::Terminal, EnvironmentId, String)> = Vec::new();
        for index in 0..host.n_pages() {
            let page = host.nth_page(index);
            let Some(terminal) = find_terminal(&page.child()) else {
                continue;
            };
            let env = self
                .shell_tabs
                .borrow()
                .values()
                .find(|(_, tab)| *tab == page)
                .map(|(env, _)| env.clone())
                .unwrap_or_else(|| self.selected.borrow().clone());
            terminals.push((page.clone(), terminal, env, page.title().to_string()));
        }
        *self.search_terminals.borrow_mut() = terminals
            .iter()
            .map(|(page, terminal, _, _)| (page.clone(), terminal.clone()))
            .collect();
        // Each terminal's tab wears its count where its glyph was, once the
        // scan has one; the glyph is remembered to come back.
        let glyphs: Rc<Vec<Option<gtk::gio::Icon>>> = Rc::new(
            terminals
                .iter()
                .map(|(page, _, _, _)| {
                    if page
                        .icon()
                        .is_some_and(|icon| icon.is::<gtk::gdk::Texture>())
                    {
                        None // already a badge; the real glyph was kept before
                    } else {
                        page.icon()
                    }
                })
                .collect(),
        );
        {
            let mut kept = self.tab_glyphs.borrow_mut();
            for (index, (page, _, _, _)) in terminals.iter().enumerate() {
                if let Some(glyph) = &glyphs[index] {
                    kept.entry(page.clone()).or_insert_with(|| glyph.clone());
                }
            }
        }
        let ranges: Vec<(i64, i64)> = terminals
            .iter()
            .map(|(_, terminal, _, _)| match terminal.vadjustment() {
                Some(adjustment) => (adjustment.lower() as i64, adjustment.upper() as i64),
                None => (0, 0),
            })
            .collect();
        let total_rows: i64 = ranges.iter().map(|(lo, hi)| (hi - lo).max(0)).sum();
        let state = Rc::new(RefCell::new(ScrollbackScan {
            terminal: 0,
            row: ranges.first().map(|(lo, _)| *lo).unwrap_or(0),
            rows_done: 0,
            items: vec![Vec::new(); terminals.len()],
            counts: HashMap::new(),
            count: 0,
            running: !terminals.is_empty(),
            rendered_items: 0,
            rendered_at: std::time::Instant::now(),
        }));
        let weak = Rc::downgrade(self);
        let terminals = Rc::new(terminals);
        let ranges = Rc::new(ranges);
        let query = Rc::new(query);
        // What the listing shows: the tab on screen's hits, from the scan
        // so far. Kept, so a tab change re-lists without rescanning.
        let render: Rc<dyn Fn()> = {
            let weak = weak.clone();
            let search = search.clone();
            let on_inner_hits = on_inner_hits.clone();
            let terminals = terminals.clone();
            let query = query.clone();
            let state = state.clone();
            Rc::new(move || {
                let Some(console) = weak.upgrade() else {
                    return;
                };
                let scan = state.borrow();
                let selected = console.host().selected_page();
                let (subject, items) = if let Some(index) = terminals
                    .iter()
                    .position(|(page, _, _, _)| Some(page) == selected.as_ref())
                {
                    (
                        terminals[index].3.clone(),
                        scan.items.get(index).cloned().unwrap_or_default(),
                    )
                } else {
                    ("this tab".to_string(), Vec::new())
                };
                let listed = items.len();
                console.results.show(
                    &query,
                    &subject,
                    vec![crate::results::Group {
                        title: String::new(),
                        items,
                    }],
                    scan.running,
                    scan.rows_done as usize,
                    total_rows.max(1) as usize,
                );
                search.set_panel_hits(crate::search::Panel::Terminal, listed);
                search.report(
                    "console",
                    crate::search::Status {
                        hits: scan.count,
                        done: scan.rows_done as usize,
                        total: total_rows.max(1) as usize,
                        running: scan.running,
                    },
                );
                let envs = terminals.len();
                on_inner_hits(
                    scan.counts.clone(),
                    if scan.running { scan.terminal } else { envs },
                    envs,
                );
                // The tabs' badges, from the rows scanned so far.
                for (index, (page, _, _, _)) in terminals.iter().enumerate() {
                    let count = scan.items.get(index).map(Vec::len).unwrap_or(0);
                    if count > 0 {
                        page.set_icon(Some(&crate::search::badge_texture(count)));
                    } else if let Some(glyph) = console.tab_glyphs.borrow().get(page) {
                        page.set_icon(Some(glyph));
                    }
                }
            })
        };
        *self.search_render.borrow_mut() = Some(render.clone());
        render();
        if terminals.is_empty() {
            return;
        }
        // One chunk per frame, until every terminal is read or a newer
        // query has taken over.
        glib::idle_add_local(move || {
            let Some(console) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if !search.is_current(generation) {
                return glib::ControlFlow::Break;
            }
            let mut scan = state.borrow_mut();
            let Some((_, terminal, env, _)) = terminals.get(scan.terminal) else {
                scan.running = false;
                drop(scan);
                render();
                return glib::ControlFlow::Break;
            };
            let (_, hi) = ranges[scan.terminal];
            if scan.row >= hi {
                scan.terminal += 1;
                scan.row = ranges.get(scan.terminal).map(|(lo, _)| *lo).unwrap_or(0);
                if scan.terminal >= terminals.len() {
                    scan.running = false;
                    drop(scan);
                    render();
                    return glib::ControlFlow::Break;
                }
                return glib::ControlFlow::Continue;
            }
            let end = (scan.row + Self::SCROLLBACK_CHUNK_ROWS).min(hi);
            let text = terminal_rows(terminal, scan.row, end - 1);
            let (count, hits) = taste_core::search::search_text(&text, &query, 40);
            if count > 0 {
                scan.count += count;
                *scan.counts.entry(env.as_str().to_string()).or_default() += count;
            }
            let page_index = scan.terminal;
            let first_row = scan.row;
            for (line, snippet) in hits {
                let items = &mut scan.items[page_index];
                if items.len() >= 300 {
                    break;
                }
                items.push(Item {
                    primary: safe_markup(&query.highlight_markup(&snippet), &snippet),
                    secondary: format!("row {}", first_row + i64::from(line)),
                    target: Target::Terminal {
                        page: page_index,
                        row: first_row + i64::from(line) - 1,
                    },
                });
            }
            scan.rows_done += end - scan.row;
            scan.row = end;
            let finished = scan.terminal + 1 >= terminals.len() && scan.row >= hi;
            scan.running = !finished;
            let listed: usize = scan.items.iter().map(Vec::len).sum();
            let stale = listed != scan.rendered_items;
            let due = scan.rendered_at.elapsed() >= std::time::Duration::from_millis(150);
            if finished || (stale && due) {
                scan.rendered_items = listed;
                scan.rendered_at = std::time::Instant::now();
                drop(scan);
                render();
            } else {
                console.results.set_progress(
                    true,
                    scan.rows_done as usize,
                    total_rows.max(1) as usize,
                );
            }
            if finished {
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    /// A hit was selected in the listing: show it in the tab — the
    /// terminal scrolled to the row, with the match highlighted by VTE's
    /// own search.
    fn reveal_hit(self: &Rc<Self>, target: &crate::results::Target, query: &crate::search::Query) {
        // Terminals are the only thing this pane lists now. A hit in a log
        // is the editor's to reveal — the log is a document there.
        let crate::results::Target::Terminal { page, row } = target else {
            return;
        };
        let target = self.search_terminals.borrow().get(*page).cloned();
        let Some((tab, terminal)) = target else {
            return;
        };
        self.host().set_selected_page(&tab);
        if let Some(adjustment) = terminal.vadjustment() {
            adjustment.set_value(*row as f64);
        }
        // VTE highlights its search matches itself; this hands it the query
        // as a literal, case-folded like the box.
        const PCRE2_CASELESS: u32 = 0x0000_0008;
        const PCRE2_MULTILINE: u32 = 0x0000_0400;
        let flags = PCRE2_MULTILINE
            | if query.case_sensitive() {
                0
            } else {
                PCRE2_CASELESS
            };
        if let Ok(regex) =
            vte4::Regex::for_search(&crate::search::literal_pattern(&query.text), flags)
        {
            terminal.search_set_regex(Some(&regex), 0);
            terminal.search_set_wrap_around(true);
            terminal.search_find_next();
        }
    }

    /// The next hit in the tab on screen, wrapping: a second click on the
    /// environment's row in the backlog when the chat had none.
    pub fn step_results(&self) -> bool {
        self.results.step_cycle()
    }

    // --- one strip, wherever it is ----------------------------------------

    /// The view this pane's tabs are in right now.
    fn host(&self) -> adw::TabView {
        self.host.borrow().clone()
    }

    /// The console's own view, for the caller that moves pages back into it.
    pub fn own_view(&self) -> adw::TabView {
        self.tabs.clone()
    }

    /// Take the New Terminal button off this pane's tab bar, for the rung
    /// that hosts these tabs somewhere else.
    ///
    /// **Bar furniture does not graft.** `Editor::graft_pages` moves this
    /// pane's PAGES; an `AdwTabBar` action widget belongs to the bar, and
    /// this pane's bar stays behind with the pane. So the button is handed
    /// over explicitly and taken back explicitly, from the one function
    /// that knows which rung is in force (`window.rs` → `set_rung`) —
    /// which is also why this returns the widget rather than hiding it: a
    /// control that is on screen at one rung and quietly gone at the next
    /// is the bug this dance exists to prevent.
    pub fn release_new_terminal_button(&self) -> gtk::Button {
        // Only the button leaves; the pages menu beside it stays with this
        // bar, which keeps its own pages to list.
        if let Some(parent) = self.new_tab_button.parent().and_downcast::<gtk::Box>() {
            parent.remove(&self.new_tab_button);
        }
        self.new_tab_button.clone()
    }

    /// The button itself, for the caller that has to name what it is taking
    /// back off the other bar.
    pub fn new_terminal_button(&self) -> gtk::Button {
        self.new_tab_button.clone()
    }

    /// Put it back on this pane's own bar, before the pages menu.
    pub fn reclaim_new_terminal_button(&self) {
        if let Some(end_actions) = self.tab_bar.end_action_widget().and_downcast::<gtk::Box>() {
            if self.new_tab_button.parent().is_none() {
                end_actions.prepend(&self.new_tab_button);
            }
        }
    }

    /// Name the environment a new terminal would open in.
    ///
    /// The button is on a tab bar that says nothing about which environment
    /// is selected — at the consolidated rung it is the *editor's* bar,
    /// with somebody's files on it — so the tooltip carries what the button
    /// acts on. The panel's title, because the panel is what the user
    /// selected it in.
    fn set_new_terminal_tooltip(&self, row: Option<&FleetRow>) {
        let tip = match row {
            None => "New terminal in the selected environment".to_string(),
            Some(row) => {
                let name = crate::backlog::title_of(row);
                // `terminal_target` falls back to the workspace's own
                // context when a non-primary environment has nowhere to
                // run, and a tooltip that promised that environment's shell
                // would be the same attribution lie the fallback exists to
                // avoid.
                if row.primary || row.container_running() {
                    format!("New terminal in {name}")
                } else {
                    format!(
                        "New terminal for {name} — nothing is running there, \
                         so it opens where the IDE does"
                    )
                }
            }
        };
        self.new_tab_button.set_tooltip_text(Some(&tip));
    }

    /// This pane's pages, in strip order — what a graft moves and what an
    /// ungraft moves back.
    pub fn strip_pages(&self) -> Vec<adw::TabPage> {
        let host = self.host();
        (0..host.n_pages())
            .map(|index| host.nth_page(index))
            .filter(|page| self.owns_page(page))
            .collect()
    }

    /// Is this one of ours? Asked by the editor's close handler, which sees
    /// this pane's pages while the window is consolidated.
    pub fn owns_page(&self, page: &adw::TabPage) -> bool {
        self.is_fixture(page)
            || self
                .shell_tabs
                .borrow()
                .values()
                .any(|(_, tab)| *tab == *page)
    }

    /// Closing one of this pane's tabs, wherever the strip is.
    ///
    /// The sections are fixtures and refuse; a shell's tab
    /// closing is how the user ends it — for their own terminals that IS
    /// the kill, and for the agent's it means nothing here shows that shell
    /// any more.
    pub fn close_request(&self, view: &adw::TabView, page: &adw::TabPage) -> glib::Propagation {
        // The sections are fixtures and refuse. Every other tab here is
        // the user's own terminal, and closing it is how they end it.
        if self.is_fixture(page) {
            view.close_page_finish(page, false);
            return glib::Propagation::Stop;
        }
        let closing: Vec<ShellId> = self
            .shell_tabs
            .borrow()
            .iter()
            .filter(|(_, (_, tab))| *tab == *page)
            .map(|(id, _)| *id)
            .collect();
        for id in closing {
            self.shell_tabs.borrow_mut().remove(&id);
            if self
                .workspace
                .shells
                .get(id)
                .is_some_and(|entry| entry.kind == ShellKind::User)
            {
                self.workspace.shells.remove(id);
            }
        }
        glib::Propagation::Proceed
    }

    /// Follow the selection in whichever view holds the pages, so the
    /// results listing is the tab on screen's.
    fn watch_host(self: &Rc<Self>) {
        let host = self.host();
        if let Some((view, id)) = self.host_watch.borrow_mut().take() {
            // The old host is not ours to keep signalling: at the
            // consolidated rung it is the editor's strip, whose file tabs
            // have nothing to say about this pane.
            glib::signal_handler_disconnect(&view, id);
        }
        let weak = Rc::downgrade(self);
        let id = host.connect_selected_page_notify(move |_| {
            let Some(console) = weak.upgrade() else {
                return;
            };
            // The listing is the tab on screen's.
            let render = console.search_render.borrow().clone();
            if let Some(render) = render {
                render();
            }
        });
        *self.host_watch.borrow_mut() = Some((host.clone(), id));
    }

    /// The pages that are this pane rather than something running in it.
    /// They never close, and they are the ones that get pinned. (There
    /// were three until 2026-09-06; the Services tab is shelved —
    /// docs/spikes/systemd-services.md — and the Environment tab was
    /// dissolved into the surfaces its facts already had.)
    fn fixtures(&self) -> [adw::TabPage; 1] {
        [self.resources_page.clone()]
    }

    fn is_fixture(&self, page: &adw::TabPage) -> bool {
        self.fixtures().contains(page)
    }

    /// Icon-only and unclosable, which `AdwTabBar` renders for exactly one
    /// kind of page: a pinned one.
    ///
    /// A fixture that never moves and never closes, ahead of the terminals,
    /// in a pane 700px wide where a few words of title are a tab's worth of
    /// room — and the same is true of it in the editor's strip at the
    /// consolidated rung, so **the pin now crosses with it**. It used to
    /// come off at the door, on the reasoning that a pinned page is forced
    /// leftmost and the panes must not sit in front of the user's files;
    /// what that produced was a row of labelled guests scrolled off the end
    /// of a 900px strip. The pinned section is its own non-scrolling box
    /// and interleaves with nothing, so the files stay together either way
    /// — see `Editor::graft`.
    ///
    /// Done explicitly rather than trusting `transfer_page` to carry or drop
    /// the flag: libadwaita's pinned state is bookkeeping in the *view*
    /// (`n_pinned_pages` and the page's position in it), not a property of
    /// the page alone, so what a transfer does with it is an implementation
    /// detail of a version. This is one call either way and no version has
    /// an opinion about it. It also stays off for the crossing itself —
    /// [`Console::begin_migration`].
    fn pin_fixtures(&self, pinned: bool) {
        let host = self.host();
        // Pinning REORDERS: libadwaita lifts the page out of the view's
        // list and reinserts it at the pinned boundary, and a list that
        // loses its selected row hands the selection to its neighbour. So
        // the selection is put back by hand afterwards, and the fixture is
        // told plainly where it goes — pinned or not, it leads this strip,
        // which is a legal position in both cases.
        let keep = host.selected_page();
        for page in self.fixtures() {
            host.set_page_pinned(&page, pinned);
        }
        // ...but only in OUR strip. Where it sits among somebody else's
        // pages is that strip's business, and an absolute position asserted
        // here would be this pane reaching into it: in the editor's strip
        // the chat's faces are pinned ahead of it, and reordering to 0 would
        // push the family that arrived first out of the way.
        if host == self.tabs {
            for (at, page) in self.fixtures().iter().enumerate() {
                host.reorder_page(page, at as i32);
            }
        }
        if let Some(keep) = keep {
            host.set_selected_page(&keep);
        }
    }

    /// About to move this pane's pages to another strip: take the pins off
    /// so the fixture crosses as an ordinary page. Paired with
    /// [`Console::set_host`], which is what ends the migration.
    pub fn begin_migration(&self) {
        self.pin_fixtures(false);
    }

    /// Say where this pane's pages now live. The caller has already moved
    /// them (an `AdwTabPage` is transferred between views, never rebuilt —
    /// a terminal's pty has to survive the crossing).
    pub fn set_host(self: &Rc<Self>, view: &adw::TabView) {
        if self.host() != *view {
            *self.host.borrow_mut() = view.clone();
            self.watch_host();
        }
        // Landed: the fixture is pinned again, in whichever strip that is.
        // It is the same unclosable, icon-only page in both — see
        // [`Console::pin_fixtures`]. The pin only ever comes off for the
        // crossing itself.
        self.pin_fixtures(true);
    }

    /// Tell the fleet how to find the chat bound to an environment, and
    /// what to do when the user opens one.
    pub fn set_chat_lookup(
        &self,
        lookup: impl Fn(&EnvironmentId) -> Option<ChatBinding> + 'static,
    ) {
        *self.chat_lookup.borrow_mut() = Some(Box::new(lookup));
    }

    /// Where Open Review sends the git views: the file tree, aimed at one
    /// environment's branch of record.
    pub fn set_on_open_review(&self, hook: impl Fn(String, String) + 'static) {
        *self.on_open_review.borrow_mut() = Some(Box::new(hook));
    }

    /// ...and where a settled judgment takes them back from.
    pub fn set_on_close_review(&self, hook: impl Fn() + 'static) {
        *self.on_close_review.borrow_mut() = Some(Box::new(hook));
    }

    /// Who draws the mergedness and offers the judgment: the editor's
    /// review tabs (`editor.rs`), which are what the user is looking at
    /// when they are looking at the work.
    ///
    /// The console keeps the facts and does the merging — this is where
    /// the off-thread git passes live — and hands them over whenever the
    /// pass has re-answered.
    pub fn set_on_review_facts(&self, hook: impl Fn(&[ReviewFacts]) + 'static) {
        *self.on_review_facts.borrow_mut() = Some(Box::new(hook));
        self.announce_review_facts();
    }

    fn announce_review_facts(&self) {
        let hook = self.on_review_facts.borrow();
        let Some(hook) = hook.as_ref() else { return };
        let facts: Vec<ReviewFacts> = self.review_facts.borrow().values().cloned().collect();
        hook(&facts);
    }

    /// Where this pane's interventions are drawn: the left column's one
    /// bottom panel (`filetree.rs`).
    ///
    /// Rename, the destroy confirmation and Reject are all non-modal input
    /// surfaces, and this window has exactly one place for those. The
    /// console used to keep a second panel inside its environment tab; that
    /// tab is gone, and a modal was never an option — see the intervention
    /// convention in ARCHITECTURE.md.
    pub fn set_intervention_host(
        &self,
        open: impl Fn(&str) -> gtk::Box + 'static,
        close: impl Fn() + 'static,
    ) {
        *self.on_open_intervention.borrow_mut() = Some(Box::new(open));
        *self.on_close_intervention.borrow_mut() = Some(Box::new(close));
    }

    /// The workspace state the window restored, for the environment names
    /// in it. Read once by the window, never by a render.
    pub fn set_workspace_state(self: &Rc<Self>, state: taste_core::state::WorkspaceState) {
        *self.state.borrow_mut() = state;
        self.apply_probe_names();
        self.refresh_fleet();
    }

    /// Lay the probe's names over the state in hand (`probe_names`).
    fn apply_probe_names(&self) {
        let mut state = self.state.borrow_mut();
        for (env, name) in self.probe_names.borrow().iter() {
            state.set_environment_name(env, Some(name));
        }
    }

    /// TASTE_PROBE_CHECK only: name a fabricated environment.
    fn name_for_probe(&self, id: &str, name: &str) {
        if let Ok(env) = EnvironmentId::parse(id) {
            self.probe_names.borrow_mut().push((env, name.to_string()));
        }
        self.apply_probe_names();
    }

    // --- the fleet -------------------------------------------------------

    /// Re-render the fleet from what is already known: supervisor states
    /// (in memory), cached git and disk facts, and the chat strip.
    ///
    /// Cheap by construction — nothing in here touches the filesystem, git,
    /// or podman, which is what lets it run on every state event.
    pub fn refresh_fleet(self: &Rc<Self>) {
        let mut facts: Vec<EnvFacts> = self
            .environments
            .list()
            .iter()
            .map(|supervisor| self.facts_for(supervisor))
            .collect();
        facts.extend(self.probe_rows.borrow().iter().cloned());
        // An environment still being made has no supervisor yet, and its
        // row says it is starting from the moment Start is pressed.
        let being_made: Vec<EnvFacts> = self
            .environments
            .creating()
            .into_iter()
            .filter(|(env, _)| facts.iter().all(|f| &f.env != env))
            .map(|(env, what)| fleet::EnvFacts::being_made(env, what))
            .collect();
        facts.extend(being_made);
        let published = self.published.borrow();
        let rows = fleet::assemble(facts, &self.state.borrow(), &published);
        drop(published);
        let restored = self.environments.restored();
        if *self.rows.borrow() != rows || self.restored_seen.replace(restored) != restored {
            *self.rows.borrow_mut() = rows;
            self.refresh_env_glance();
            self.announce_fleet();
        }
        // After the rows, always: the pool's breakdown is read off them,
        // and the account's own limit state can move on a tick where no
        // row did — a turn that spent nothing this IDE can see still
        // comes back through a response carrying fresh headers.
        self.refresh_pool();
    }

    /// Take the account's limit state off the proxy, and tell whoever
    /// draws it when it moves.
    ///
    /// Rides the fleet's own 1 Hz tick rather than a timer of its own: a
    /// snapshot only ever changes when a turn finished, which is the same
    /// moment spend changes, and a second wakeup to notice the same event
    /// would be a second wakeup for nothing. Cheap enough to belong here —
    /// a mutex and a clone of a struct with two small strings in it.
    ///
    /// The equality guard matters more than usual: an idle fleet re-reads
    /// the same snapshot every second, and redrawing a gauge that says
    /// what it said a second ago is a frame nobody asked for. The *age* is
    /// not drawn at all until someone hovers the gauge, and is computed
    /// then (`chat::quota_tooltip`), so nothing here has to keep it fresh.
    fn refresh_pool(self: &Rc<Self>) {
        let quota = match self.probe_quota.borrow().as_ref() {
            Some(probe) => probe.clone(),
            None => match taste_acp::authproxy::handle() {
                Some(handle) => handle.quota(),
                // No proxy: nothing was observed, and nothing here will
                // go looking. An empty snapshot is the honest answer.
                None => QuotaSnapshot::default(),
            },
        };
        // Who drew on it, off the rows the fleet was just assembled from
        // rather than a second read of the proxy. Biggest first, because
        // the question this answers is "what is eating it". Named by id —
        // an environment's name is a title, and three titles in one line
        // is a paragraph where a reference was wanted.
        let mut spenders: Vec<(String, u64)> = self
            .rows
            .borrow()
            .iter()
            .filter(|row| !row.spend.is_zero())
            .map(|row| {
                let label = if row.primary {
                    crate::backlog::PRIMARY_TITLE.to_string()
                } else {
                    row.env.to_string()
                };
                (label, row.spend.tokens())
            })
            .filter(|(_, tokens)| *tokens > 0)
            .collect();
        spenders.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let fresh = PoolFacts { quota, spenders };
        if *self.pool.borrow() == fresh {
            return;
        }
        *self.pool.borrow_mut() = fresh;
        self.announce_pool();
    }

    /// Who draws the pool: every chat pane's header gauge and its
    /// utilization tab.
    pub fn set_on_pool_changed(&self, hook: impl Fn(&PoolFacts) + 'static) {
        *self.on_pool_changed.borrow_mut() = Some(Box::new(hook));
    }

    fn announce_pool(&self) {
        let hook = self.on_pool_changed.borrow();
        if let Some(hook) = hook.as_ref() {
            hook(&self.pool.borrow());
        }
    }

    /// Hand the assembled fleet to whoever else renders it — gadget mode
    /// and the varlink service, both of which take the SAME rows rather
    /// than deriving their own.
    ///
    /// Fires only when something actually moved: the guard in
    /// [`Console::refresh_fleet`] has already returned for an unchanged
    /// fleet, so a subscriber here is woken by change and not by events.
    /// `published` rides along because the notification digest needs the
    /// branch names, not just the counts the rows carry.
    pub fn set_on_fleet_changed(&self, hook: impl Fn(&[FleetRow]) + 'static) {
        *self.on_fleet_changed.borrow_mut() = Some(Box::new(hook));
    }

    /// Hand the current fleet to the other renderers, whether or not it
    /// moved. For the moment a subscriber attaches: the rows already exist
    /// and the unchanged-guard would otherwise keep them to itself, so a
    /// card and a socket would both start out empty.
    pub fn republish_fleet(&self) {
        self.announce_fleet();
        self.announce_pool();
    }

    fn announce_fleet(&self) {
        let hook = self.on_fleet_changed.borrow();
        if let Some(hook) = hook.as_ref() {
            hook(&self.rows.borrow());
        }
    }

    /// An environment made for an issue (an `i-` id), and never named,
    /// takes the issue's title as its name — once, into the state file, so
    /// it keeps the name the issue store gave it now that the store is gone
    /// (David, 2026-12-02: "I want to drop the whole local issue system").
    /// Read off the old queue's ref in the user's checkout, which nothing
    /// writes any more and nothing here deletes, off the main thread, the
    /// first time a launch has its environments' git facts. A name the user
    /// gave is never written over: the check is made again against the
    /// file, inside the update.
    fn name_from_issues(self: &Rc<Self>) {
        // After this launch has its environments back, so none is missed.
        if self.named_from_issues.get()
            || !self.probe_rows.borrow().is_empty()
            || !self.environments.restored()
        {
            return;
        }
        self.named_from_issues.set(true);
        let unnamed: Vec<EnvironmentId> = {
            let state = self.state.borrow();
            self.environments
                .list()
                .iter()
                .map(|supervisor| supervisor.id().clone())
                .filter(|env| !env.is_primary() && state.environment_name(env).is_none())
                .collect()
        };
        if unnamed.is_empty() {
            return;
        }
        let root = self.workspace.root().to_path_buf();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let handle = crate::runtime::runtime().spawn_blocking(move || {
                let git = taste_git::GitWorkspace::discover(&root)?;
                let titles: Vec<(EnvironmentId, String)> = unnamed
                    .into_iter()
                    .filter(|env| env.as_str().starts_with("i-"))
                    .filter_map(|env| {
                        let path = format!("issues/{env}/issue.md");
                        let file = git.read_file_at_ref(OLD_ISSUE_QUEUE, &path).ok()??;
                        let title = old_issue_title(&String::from_utf8_lossy(&file))?;
                        Some((env, title))
                    })
                    .collect();
                if titles.is_empty() {
                    return None;
                }
                taste_core::state::update(&root, |state| {
                    for (env, title) in &titles {
                        if state.environment_name(env).is_none() {
                            state.set_environment_name(env, Some(title));
                        }
                    }
                })
                .ok()
            });
            let Ok(Some(state)) = handle.await else {
                return;
            };
            let Some(console) = weak.upgrade() else {
                return;
            };
            *console.state.borrow_mut() = state;
            console.refresh_fleet();
        });
    }

    fn facts_for(&self, supervisor: &Arc<Supervisor>) -> EnvFacts {
        let env = supervisor.id().clone();
        let chat = self
            .chat_lookup
            .borrow()
            .as_ref()
            .and_then(|lookup| lookup(&env));
        EnvFacts {
            cloud: self.environments.host_of(&env) == taste_core::environment::Host::Cloud,
            state: supervisor.state(),
            authority: supervisor.config_authority(),
            pending_rebuild: supervisor.pending_changes(),
            reinstating: self
                .environments
                .migration_of(&env)
                .map(|migration| migration.pending_words()),
            config_reason: supervisor.config_passed_over(),
            hook_failure: supervisor.hook_failure(),
            chat,
            git: self.git_facts.borrow().get(&env).cloned(),
            // This pane's own walk first, and the disk budget's cadence
            // behind it: when the budget's scope is paying for a walk of
            // the whole environment anyway, the row and the wire can have
            // that number without the user pressing Refresh. Under the
            // clone scope the cadence prunes at the build output and
            // reports no whole, so the footprint stays honestly unknown
            // rather than being quietly replaced by a smaller number that
            // answers a different question.
            disk: self.disk_facts.borrow().get(&env).copied().or_else(|| {
                supervisor
                    .measured_disk()
                    .and_then(|sample| Some((sample.whole_bytes?, sample.unmeasured_volumes)))
                    .map(|sample| taste_devcontainer::DiskUsage {
                        // A budget sample is one number, so it lands in the
                        // field the column sums; what it does keep is
                        // whether anything went uncounted, because a total
                        // that is really a floor has to say so.
                        checkout_bytes: sample.0,
                        volumes_unmeasured: sample.1,
                        ..Default::default()
                    })
            }),
            spend: taste_acp::authproxy::handle()
                .map(|handle| {
                    let spend = handle.spend(env.as_str());
                    fleet::Spend {
                        requests: spend.requests,
                        input_tokens: spend.input_tokens,
                        output_tokens: spend.output_tokens,
                    }
                })
                .unwrap_or_default(),
            // An in-memory Vec, filtered by environment — cheap enough to
            // be part of a render, which is the bar everything in here has
            // to clear.
            shells: self.workspace.shells.list(Some(&env)).len(),
            env,
        }
    }

    /// Follow the selection: the two tooltips in this pane that name what
    /// the selected environment is.
    ///
    /// This was a list of every environment, then a header naming one, then
    /// a whole tab detailing one. All three are gone: the backlog row in
    /// the flank enumerates them, names them, lights them and carries their
    /// actions, and every fact this pane used to draw beside that had a
    /// better home — the log is a document, the judgment is on the review
    /// tab, the counts are on the row's tooltip. What is left here is the
    /// machine room, and the only thing it has to say about identity is
    /// *which* environment its Resources and its terminals belong to.
    fn refresh_env_glance(self: &Rc<Self>) {
        let env = self.selected.borrow().clone();
        let row = self
            .rows
            .borrow()
            .iter()
            .find(|row| row.env == env)
            .cloned();
        // The footprint, on the tab that is about the things it is the sum
        // of — and only once podman has answered.
        self.resources_page.set_tooltip(&match &row {
            Some(row) => Self::resources_tooltip(row),
            None => RESOURCES_TOOLTIP.to_string(),
        });
        self.set_new_terminal_tooltip(row.as_ref());
    }

    /// What the Resources tab says it is for — and, once podman has been
    /// asked, how big it all is.
    ///
    /// The footprint used to be a permanent figure in a header, two slots
    /// from the container's state and in the same dim caption, which made
    /// "2.0 GiB" look like part of the sentence about what the environment
    /// was doing. It belongs to the tab that enumerates the containers,
    /// volumes and images it is the sum of.
    fn resources_tooltip(row: &FleetRow) -> String {
        match row.disk_text().as_str() {
            "—" => RESOURCES_TOOLTIP.to_string(),
            size => format!("{RESOURCES_TOOLTIP} — {size} on disk"),
        }
    }
    /// Open the review of one environment's branch: the git views aimed at
    /// its branch of record, against the branch it would be merged into.
    ///
    /// The backlog row's `⋮` menu is what asks.
    pub fn open_review_for(self: &Rc<Self>, env: &EnvironmentId) {
        let facts = self.review_facts.borrow().get(env).cloned();
        if let Some(facts) = facts {
            self.open_review(&facts.branch, &facts.target);
        }
    }

    /// Merge the branch a review tab is showing.
    ///
    /// The tab knows the branch; the console knows which environment that
    /// branch belongs to, and owns the git. USER-initiated — a button on
    /// the review tab is the only thing that presses it — which is what
    /// makes Merge's host-side git fine here.
    pub fn rule_on_review(self: &Rc<Self>, branch: &str, action: &str) {
        let found = self
            .review_facts
            .borrow()
            .iter()
            .find(|(_, facts)| facts.branch == branch)
            .map(|(env, facts)| (env.clone(), facts.clone()));
        let Some((_, facts)) = found else { return };
        if action == "merge" {
            self.clone().merge_review(facts);
        }
    }

    /// Aim the git views at an environment's branch — the file tree's
    /// changed-file list over `changed_since_base`, and the diffs its rows
    /// open.
    ///
    /// The target travels with the branch. The git pass computed it to say
    /// how far ahead the work is; the list diffs against it and the tabs
    /// name it, so all three are answering with the same "in".
    fn open_review(self: &Rc<Self>, branch: &str, target: &str) {
        let hook = self.on_open_review.borrow();
        if let Some(hook) = hook.as_ref() {
            hook(branch.to_string(), target.to_string());
        }
    }
    /// The branch has been merged: take its review off the panes.
    ///
    /// Merging is the end of the question the review was asking, and a
    /// changed-files list left standing over a merged branch invites a
    /// second judgment on work already in.
    fn close_review(&self) {
        if let Some(hook) = self.on_close_review.borrow().as_ref() {
            hook();
        }
    }

    /// Merge an environment's branch into the user's checkout.
    ///
    /// The host's git through the constrained runner
    /// (`fast_forward_branch`), which runs no hooks and touches no
    /// container — the same mediation publish uses in the other
    /// direction. USER-initiated, and the only thing that ever presses it
    /// is this button. Fast-forward only: a branch the target has moved
    /// past is refused, nothing is written, and the toast says what the
    /// environment has to do (docs/ENVIRONMENTS.md → "Review is
    /// fast-forward only"). Nothing is recorded either way: whether the
    /// work is in is `taste_git::Mergedness`, asked fresh.
    fn merge_review(self: &Rc<Self>, facts: ReviewFacts) {
        let root = self.workspace.root().to_path_buf();
        let branch = facts.branch.clone();
        let target = facts.target.clone();
        let events = self.workspace.events.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let merging = branch.clone();
            let handle = crate::runtime::runtime().spawn_blocking(move || {
                let git = taste_git::GitWorkspace::discover(&root)
                    .ok_or_else(|| "this workspace is not a git repository".to_string())?;
                git.fast_forward_branch(&merging)
                    .map_err(|e| format!("{e:#}"))
            });
            let Ok(outcome) = handle.await else { return };
            match outcome {
                // `clean()` covers both landings that count: the merge
                // moved the branch, or the target already had the work.
                Ok(outcome) if outcome.clean() => {
                    events.publish(taste_core::Event::Toast(format!("Merged {branch}")));
                    events.publish(taste_core::Event::FileTreeChanged);
                    // The question is answered: the review list and its
                    // diffs go, rather than standing over a branch that is
                    // now in.
                    if let Some(console) = weak.upgrade() {
                        console.close_review();
                    }
                }
                Ok(outcome) if outcome.status == taste_git::MergeStatus::NotFastForward => {
                    // The target moved past this branch. Nothing was
                    // written: the work is not wrong, it is stale, and the
                    // environment is the one that can fix that.
                    let behind = outcome.behind;
                    events.publish(taste_core::Event::Toast(format!(
                        "{branch} is {behind} commit{} behind {target} and merging is \
                         fast-forward only — nothing was changed. Its environment has to \
                         update_from_main, rebase onto {target}, and publish again.",
                        if behind == 1 { "" } else { "s" }
                    )));
                }
                Ok(outcome) => {
                    // A conflict. Nothing was written.
                    let files = outcome.conflicts.len();
                    events.publish(taste_core::Event::Toast(format!(
                        "{branch} does not merge cleanly — {files} conflicting file{}. \
                         Nothing was changed.",
                        if files == 1 { "" } else { "s" }
                    )));
                }
                Err(e) => events.publish(taste_core::Event::Toast(format!("Merge failed: {e}"))),
            }
            if let Some(console) = weak.upgrade() {
                console.refresh_environment_data(false);
            }
        });
    }

    /// The backlog header's Stop: the same action the row's own menu runs.
    pub fn stop_environment(self: &Rc<Self>, env: EnvironmentId) {
        self.run_row_action("stop", env);
    }

    /// The backlog header's Rebuild — the user applying a configuration,
    /// which is their half of the authority split.
    pub fn rebuild_environment(self: &Rc<Self>, env: EnvironmentId) {
        self.run_row_action("rebuild", env);
    }

    /// The backlog row menu's Rename: the one thing the clone directory
    /// cannot say.
    pub fn rename_environment(self: &Rc<Self>, env: EnvironmentId) {
        self.run_row_action("rename", env);
    }

    /// The backlog row menu's Nuke: container and image, so the next start
    /// rebuilds from scratch.
    pub fn nuke_environment(self: &Rc<Self>, env: EnvironmentId) {
        self.run_row_action("nuke", env);
    }

    /// The backlog header's Delete on a row with an environment: the
    /// destroy intervention, which names what the clone holds and asks.
    /// Destroy, already confirmed: the backlog's button was held for the
    /// hold (`holdbutton.rs`), and that is the confirmation. The panel
    /// that enumerated the clone's unpublished work before offering a
    /// button is gone with the inline "Delete?" (David, 2026-09-16: "This
    /// means getting rid of the deletion confirmation that happens in-line
    /// and the one that opens a panel attached to the bottom of the env
    /// window"); what the destroy removed is said afterwards, in the toast
    /// `run_destroy` raises, and the registry still refuses the primary.
    pub fn destroy_environment(self: &Rc<Self>, env: EnvironmentId) {
        self.run_destroy(env);
    }

    fn run_row_action(self: &Rc<Self>, action: &str, env: EnvironmentId) {
        let Some(supervisor) = self.environments.get(&env) else {
            // A probe row, or one destroyed under the open menu.
            return;
        };
        match action {
            "rename" => self.rename_intervention(&env),
            "stop" => {
                let events = self.workspace.events.clone();
                crate::runtime::runtime().spawn(async move {
                    if let Err(e) = supervisor.stop().await {
                        events.publish(taste_core::Event::Toast(format!("Stop failed: {e}")));
                    }
                });
            }
            "start" | "rebuild" => {
                let events = self.workspace.events.clone();
                // Start leaves a running environment as it is; Rebuild
                // replaces it.
                let rebuild = action == "rebuild";
                crate::runtime::runtime().spawn(async move {
                    let done = if rebuild {
                        supervisor.reload().await
                    } else {
                        supervisor.start().await
                    };
                    if let Err(e) = done {
                        events.publish(taste_core::Event::Toast(format!("{env}: {e}")));
                    }
                });
            }
            "nuke" => {
                let weak = Rc::downgrade(self);
                self.clone().confirm_destructive(
                    &format!("Nuke {env}?"),
                    "Removes the container and its image. The next start rebuilds \
                     from scratch. The clone and named volumes are kept.",
                    "Remove",
                    move || {
                        let supervisor = supervisor.clone();
                        let weak = weak.clone();
                        let handle =
                            crate::runtime::runtime().spawn(async move { supervisor.nuke().await });
                        glib::spawn_future_local(async move {
                            let _ = handle.await;
                            if let Some(console) = weak.upgrade() {
                                console.refresh_environment_data(false);
                            }
                        });
                    },
                );
            }
            _ => {}
        }
    }

    /// Follow the panes. Nothing here picks an environment — the backlog
    /// does, and this is how it brings this pane along: the Resources tab
    /// and the shell tabs re-aim together, because a console listing one
    /// environment's containers over another's shells is the disagreement
    /// deleting its second listing was meant to make impossible.
    pub fn note_watching(self: &Rc<Self>, env: &EnvironmentId) {
        if *self.selected.borrow() == *env {
            return;
        }
        *self.selected.borrow_mut() = env.clone();
        self.refresh_env_glance();
        self.refresh_resources();
        self.sync_shell_tabs();
    }

    /// Re-read what a render cannot: each environment's branch and
    /// unpublished work, the user's published branches, podman resources,
    /// and — when asked — the disk footprint.
    ///
    /// All of it off the main thread. `deep` is the explicit refresh: it
    /// adds the directory walks, which are the expensive half and are never
    /// a side effect of anything else.
    pub fn refresh_environment_data(self: &Rc<Self>, deep: bool) {
        self.refresh_resources();

        let main_checkout = self.workspace.root().to_path_buf();
        let clones: Vec<(EnvironmentId, PathBuf)> = self
            .environments
            .list()
            .iter()
            .map(|supervisor| (supervisor.id().clone(), supervisor.peer().to_path_buf()))
            .collect();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let handle = crate::runtime::runtime().spawn_blocking(move || {
                let hub = taste_git::GitWorkspace::discover(&main_checkout);
                // The branch of record against the branch the user is on.
                // `target_branch` is the same target the issue close
                // gate verifies against — two answers to "merged into
                // what" is one too many.
                let target = hub
                    .as_ref()
                    .map(|git| git.target_branch())
                    .unwrap_or_else(|| "HEAD".to_string());
                let published = hub
                    .as_ref()
                    .and_then(|git| git.branches_matching(taste_git::ENV_BRANCH_PREFIX).ok())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|branch| branch.name)
                    .collect::<Vec<String>>();
                // Every environment with a branch of record is one the
                // review can be opened on, so the merge-base question is
                // asked about those and no others: an environment that has
                // never published has nothing to compare.
                let mut review_facts: Vec<(EnvironmentId, ReviewFacts)> = Vec::new();
                for (env, _) in &clones {
                    let branch = taste_git::env_branch(env.as_str());
                    if env.is_primary() || !published.contains(&branch) {
                        continue;
                    }
                    let mergedness = hub
                        .as_ref()
                        .and_then(|git| git.env_mergedness(env.as_str(), &target).ok())
                        .flatten();
                    review_facts.push((
                        env.clone(),
                        ReviewFacts {
                            branch,
                            target: target.clone(),
                            mergedness,
                        },
                    ));
                }
                let mut facts: Vec<(EnvironmentId, EnvGit)> = Vec::new();
                for (env, root) in clones {
                    let Some(git) = taste_git::GitWorkspace::discover(&root) else {
                        continue;
                    };
                    let unpublished = if env.is_primary() {
                        // The primary IS the hub: it publishes to nobody,
                        // so "unpublished" is not a thing it can have.
                        0
                    } else {
                        taste_git::unpublished_work(&root, &main_checkout)
                            .map(|work| work.len())
                            .unwrap_or(0)
                    };
                    facts.push((
                        env,
                        EnvGit {
                            branch: git.branch_name(),
                            unpublished,
                            dirty: git.status().map(|status| status.len()).unwrap_or(0),
                        },
                    ));
                }
                (published, facts, review_facts)
            });
            let Ok((published, facts, review_facts)) = handle.await else {
                return;
            };
            let Some(console) = weak.upgrade() else {
                return;
            };
            // A probe instance's fabricated fleet is the point of that
            // instance; the real checkout's (empty) branch list must not
            // land on top of it a beat later.
            if console.probe_rows.borrow().is_empty() {
                *console.published.borrow_mut() = published;
            }
            let mut cache = console.git_facts.borrow_mut();
            for (env, git) in facts {
                cache.insert(env, git);
            }
            drop(cache);
            // Replaced wholesale: an environment whose branch is gone, or
            // that was destroyed, must not keep a stale branch comparison
            // the band would go on drawing.
            //
            // ...except under a probe, whose fabricated fleet has no
            // environments the real checkout knows about — clearing here
            // would wipe the seeded mergedness a beat after it was
            // planted, exactly as it would wipe the seeded branch list.
            if console.probe_rows.borrow().is_empty() {
                let mut review_cache = console.review_facts.borrow_mut();
                review_cache.clear();
                for (env, facts) in review_facts {
                    review_cache.insert(env, facts);
                }
                drop(review_cache);
                // The review tabs redraw from this, in place: a
                // force-moved target un-merges work that was in, and a tab
                // still offering Merge for it would be the one lie this
                // lifecycle exists to avoid.
                console.announce_review_facts();
            }
            console.refresh_fleet();
            console.name_from_issues();
            if deep {
                console.refresh_disk();
            }
        });
    }

    /// Walk every environment's footprint. Explicit, cached, and never on
    /// the main thread: this is a directory walk over checkouts and volume
    /// mountpoints, and doing it on a render would make every state event
    /// cost a `du`.
    fn refresh_disk(self: &Rc<Self>) {
        let supervisors = self.environments.list();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let handle = crate::runtime::runtime().spawn(async move {
                let mut out = Vec::new();
                for supervisor in supervisors {
                    out.push((supervisor.id().clone(), supervisor.disk_usage().await));
                }
                out
            });
            let Ok(usage) = handle.await else { return };
            let Some(console) = weak.upgrade() else {
                return;
            };
            let mut cache = console.disk_facts.borrow_mut();
            for (env, disk) in usage {
                cache.insert(env, disk);
            }
            drop(cache);
            console.refresh_fleet();
        });
    }

    /// An environment's container moved. Live in the row, immediately.
    pub fn on_environment_state(self: &Rc<Self>, env: &EnvironmentId, running: bool) {
        if running {
            // Shells the old container took with it come back in the new
            // one: the dead tab closes, a fresh shell opens in its place.
            let revive: Vec<adw::TabPage> = {
                let mut dead = self.dead_shells.borrow_mut();
                let (ours, others): (Vec<_>, Vec<_>) =
                    dead.drain(..).partition(|(owner, _)| owner == env);
                *dead = others;
                ours.into_iter().map(|(_, page)| page).collect()
            };
            let mut reopened = 0;
            for page in revive {
                if self.tab_is_open(&page) {
                    self.host().close_page(&page);
                    reopened += 1;
                }
            }
            for _ in 0..reopened {
                self.add_terminal_tab_in(env);
            }
        }
        if env.is_primary() && running {
            // Attached: host consoles retire; work happens inside. Open a
            // devcontainer shell in their place if any were up.
            let stale: Vec<adw::TabPage> = self.host_shells.borrow_mut().drain(..).collect();
            let had_hosts = !stale.is_empty();
            for page in stale {
                self.host().close_page(&page);
            }
            let waiting = self.waiting_shells.replace(0);
            for _ in 0..waiting.max(usize::from(had_hosts)) {
                self.add_terminal_tab();
            }
        }
        self.refresh_fleet();
        // A container coming or going changes what podman has to say about
        // this environment, and what its clone's git looks like.
        self.refresh_environment_data(false);
    }

    // --- the selected environment's machine room -------------------------

    /// The lifecycle stream as a roster row: an environment building itself
    /// is something it is running, and the roster is where the fleet says
    /// what is running. Read-only and unkillable by construction — there is
    /// no process of ours to signal, and stopping a build is Stop.
    fn lifecycle_sink(&self, env: &EnvironmentId) -> ShellSink {
        if let Some(sink) = self.lifecycle.borrow().get(env) {
            return sink.clone();
        }
        let sink = self.workspace.shells.register(
            env.clone(),
            ShellKind::Lifecycle,
            "devcontainer build and lifecycle",
            None,
        );
        self.lifecycle
            .borrow_mut()
            .insert(env.clone(), sink.clone());
        sink
    }

    /// Re-query podman for the workspace's resources: every VM of the
    /// pool, and everything of the workspace's in each one that runs
    /// (`EnvironmentRegistry::workspace_resources`).
    pub fn refresh_resources(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let registry = self.environments.clone();
        glib::spawn_future_local(async move {
            let handle = crate::runtime::runtime()
                .spawn(async move { registry.workspace_resources().await });
            let Ok(rows) = handle.await else {
                return;
            };
            let Some(console) = weak.upgrade() else {
                return;
            };
            console.render_resources(&rows);
        });
    }

    /// TASTE_PROBE_CHECK only: the Resources tree as a workspace on a VM
    /// has it — the VM, its environments' containers and the files
    /// service under it, each one's image and volumes under that, and
    /// what nothing uses — and the Resources tab in front. A shot cannot
    /// have a VM; this is the shape the list draws when it has one.
    pub fn seed_resources_for_probe(self: &Rc<Self>) {
        let paused = std::env::var("TASTE_PROBE_VM").is_ok_and(|v| v == "paused");
        // What the VM has been doing, posed: a build's CPU and disk in the
        // last two minutes, memory climbing to a plateau, a little network
        // — and, paused, the build writing hard until the guard froze it,
        // nothing since.
        {
            use taste_core::activity::BUCKETS;
            let mut usage = taste_devcontainer::VmUsage::default();
            for index in 0..BUCKETS {
                if paused && index + 8 >= BUCKETS {
                    usage.push(0, 5500, 0, 0);
                    continue;
                }
                let building = if paused {
                    index >= 30
                } else {
                    (30..=52).contains(&index)
                };
                usage.push(
                    if building {
                        60 + ((index * 13) % 35) as u16
                    } else {
                        3
                    },
                    2000 + (index as u32 * 40).min(3500),
                    if building {
                        8_000 + ((index * 977) % 20_000) as u32
                    } else {
                        40
                    },
                    if index % 9 == 0 { 900 } else { 30 },
                );
            }
            self.vm_usage_seed
                .borrow_mut()
                .insert("taste-799fd7acd369bf5c-pdd5hl".into(), usage);
            // The container the build ran in, on its own graphs: the
            // build's CPU in CPUs, its memory under the VM's, and its
            // network.
            let mut container = taste_devcontainer::VmUsage::default();
            for index in 0..BUCKETS {
                let building = !paused && (30..=52).contains(&index);
                container.push(
                    if building {
                        180 + ((index * 37) % 140) as u16
                    } else {
                        2
                    },
                    900 + (index as u32 * 30).min(2400),
                    0,
                    if index % 9 == 0 { 700 } else { 12 },
                );
            }
            self.container_usage_seed
                .borrow_mut()
                .insert("taste-799fd7acd369bf5c-primary".into(), container);
        }
        // `TASTE_PROBE_VM=paused` poses the VM as the disk guard leaves
        // one it froze: its row's words as the registry makes them
        // (`EnvironmentRegistry::pool_resources`), the guard's own reason
        // in them, since a shot has no host short of room to freeze one.
        let vm_status = if paused {
            format!(
                "paused — {}",
                taste_devcontainer::provision::paused_reason("taste-799fd7acd369bf5c-pdd5hl")
            )
        } else {
            "running, 12 vCPU, 10.4 GiB committed, 14.5 GiB on disk of 64 GiB".to_string()
        };
        // The tree as the registry makes it, from what podman would have
        // printed: the primary's container with its Compose services, a
        // stopped environment's, the files service, a volume left behind,
        // and an image nothing runs — then a second VM, stopped.
        use taste_devcontainer::resources::{self, ResourceRow, Role, VmListing};
        let vm = "taste-799fd7acd369bf5c-pdd5hl";
        let started = unix_now() - 4;
        let inspect = format!(
            "a1\ttaste-799fd7acd369bf5c-primary\trunning\t{started}\tlocalhost/taste-img-467e4f7486ed:latest\t467e4f7486edff\ttaste-env-799fd7acd369bf5c-primary-home,taste-env-799fd7acd369bf5c-primary-cfg-taste-ide-cargo,\t{{\"taste.env\":\"primary\",\"taste.workspace\":\"799fd7acd369bf5c\",\"com.docker.compose.service\":\"dev\"}}\n\
             a2\ttaste-799fd7acd369bf5c-primary-db\trunning\t{started}\tdocker.io/library/postgres:17\t5c0a1b2c3d4eff\ttaste-env-799fd7acd369bf5c-primary-cfg-pgdata,\t{{\"taste.env-service\":\"primary\",\"taste.workspace\":\"799fd7acd369bf5c\",\"com.docker.compose.service\":\"db\"}}\n\
             a3\ttaste-799fd7acd369bf5c-i-0002\texited\t0\tlocalhost/taste-img-467e4f7486ed:latest\t467e4f7486edff\ttaste-env-799fd7acd369bf5c-i-0002-home,\t{{\"taste.env\":\"i-0002\",\"taste.workspace\":\"799fd7acd369bf5c\"}}\n\
             a4\ttaste-keeper-799fd7acd369bf5c\trunning\t{}\tlocalhost/taste-img-0bc5f4d71ba9:latest\t0bc5f4d71ba9ff\t\t{{\"taste.keeper\":\"5\",\"taste.workspace\":\"799fd7acd369bf5c\"}}\n",
            started - 3000
        );
        let images = "467e4f7486ed\tlocalhost/taste-img-467e4f7486ed:latest\t3.42 GB\t2\n\
                      5c0a1b2c3d4e\tdocker.io/library/postgres:17\t431 MB\t1\n\
                      0bc5f4d71ba9\tlocalhost/taste-img-0bc5f4d71ba9:latest\t395 MB\t1\n\
                      7bbeef4f5aa5\tregistry.fedoraproject.org/fedora:45\t913 MB\t0\n";
        let volumes = [
            "taste-env-799fd7acd369bf5c-primary-home",
            "taste-env-799fd7acd369bf5c-primary-cfg-taste-ide-cargo",
            "taste-env-799fd7acd369bf5c-primary-cfg-pgdata",
            "taste-env-799fd7acd369bf5c-i-0002-home",
            "taste-env-799fd7acd369bf5c-i-0004-cfg-taste-ide-cargo",
        ]
        .map(String::from);
        let containers = resources::parse_inspect(&inspect);
        let images = resources::parse_images(images);
        let envs = ["primary", "i-0002", "i-0004"].map(String::from);
        let grants = std::collections::BTreeMap::from([(
            "primary".to_string(),
            "2 CPU, 4.0 GiB granted".to_string(),
        )]);
        let vm_row = |domain: &str, status: &str| ResourceRow {
            info: ResourceInfo {
                kind: ResourceKind::Substrate,
                name: domain.into(),
                id: domain.into(),
                status: status.into(),
                up_since: None,
            },
            role: Role::Vm,
            depth: 0,
            key: format!("vm:{domain}"),
            parent: None,
            env: None,
            vm: Some(domain.into()),
        };
        let mut rows = vec![vm_row(vm, &vm_status)];
        rows.extend(resources::vm_tree(
            &VmListing {
                domain: vm,
                containers: &containers,
                images: &images,
                volumes: &volumes,
            },
            "799fd7acd369bf5c",
            &envs,
            &grants,
        ));
        rows.push(vm_row(
            "taste-799fd7acd369bf5c-x41k2m",
            "stopped — its environments come back when it starts",
        ));
        // The database beside the build, on graphs of its own.
        {
            use taste_core::activity::BUCKETS;
            let mut db = taste_devcontainer::VmUsage::default();
            for index in 0..BUCKETS {
                db.push(
                    if (34..=50).contains(&index) { 40 } else { 1 },
                    180,
                    0,
                    if (34..=50).contains(&index) { 300 } else { 2 },
                );
            }
            self.container_usage_seed
                .borrow_mut()
                .insert("taste-799fd7acd369bf5c-primary-db".into(), db);
        }
        // The host, posed: the build's CPU, memory a little over half in
        // use, and the disk with room — or, paused, under the floor, which
        // is the guard's failure; `TASTE_PROBE_HOST=congested` has work
        // waiting on CPUs and memory, which is amber.
        {
            use taste_core::activity::BUCKETS;
            use taste_devcontainer::host::{HostNow, HostUsage, Pressure};
            const GIB: u64 = 1 << 30;
            let congested = std::env::var("TASTE_PROBE_HOST").is_ok_and(|v| v == "congested");
            let mut host = HostUsage {
                cpus: 24,
                room: Some(taste_devcontainer::pool::MemoryRoom {
                    committed_mib: 21_322,
                    host_mib: 63_960,
                    vm_mib: 10_661,
                }),
                ..HostUsage::default()
            };
            for index in 0..BUCKETS {
                let building = (30..=52).contains(&index);
                let disk_free = if paused {
                    (12 * GIB).saturating_sub(index as u64 * GIB / 24)
                } else {
                    184 * GIB + (60 - index as u64) * GIB / 10
                };
                host.push(
                    HostNow {
                        cpu_busy_pct: if building {
                            55 + ((index * 13) % 40) as u16
                        } else {
                            6
                        },
                        memory_total_mib: 63_960,
                        memory_available_mib: if congested {
                            4_900
                        } else {
                            27_000 - (index as u64 * 60)
                        },
                        swap_total_mib: 8_192,
                        swap_used_mib: if congested { 5_300 } else { 410 },
                        disk_free,
                        disk_total: if paused { 476 * GIB } else { 930 * GIB },
                        disk_io_kib_s: if building { 41_000 } else { 120 },
                        network_kib_s: if index % 9 == 0 { 900 } else { 30 },
                        pressure: Pressure {
                            cpu_some: if congested && building { 71.0 } else { 3.0 },
                            memory_some: if congested { 18.0 } else { 0.0 },
                            ..Pressure::default()
                        },
                    },
                    0,
                );
            }
            *self.host_usage_seed.borrow_mut() = Some(host);
            self.host_posed.set(true);
        }
        self.render_resources(&rows);
        self.host().set_selected_page(&self.resources_page);
    }

    /// A VM row's button: start and stop run at once; rebuild and delete
    /// run once their hold has completed, which is the confirmation the
    /// backlog's destructive actions use, and never a dialog. Each ends in
    /// a refresh, so the row's state and buttons follow.
    fn run_vm_action(self: &Rc<Self>, action: &str, domain: &str) {
        let registry = self.environments.clone();
        let events = self.workspace.events.clone();
        let weak = Rc::downgrade(self);
        let domain = domain.to_string();
        let run = move |what: &'static str| {
            let registry = registry.clone();
            let events = events.clone();
            let weak = weak.clone();
            let domain = domain.clone();
            let handle = crate::runtime::runtime().spawn(async move {
                match what {
                    "start" => registry.start_vm(&domain).await,
                    "stop" => registry.stop_vm(&domain).await,
                    "delete" => registry.delete_vm(&domain).await,
                    _ => registry.rebuild_vm(&domain).await,
                }
            });
            glib::spawn_future_local(async move {
                match handle.await {
                    Ok(Err(e)) => events.publish(taste_core::Event::Toast(format!(
                        "{what} of the VM failed: {e:#}"
                    ))),
                    Err(e) => events.publish(taste_core::Event::Toast(format!(
                        "{what} of the VM did not finish: {e}"
                    ))),
                    Ok(Ok(())) => {}
                }
                if let Some(console) = weak.upgrade() {
                    console.refresh_environment_data(false);
                }
            });
        };
        match action {
            "start" => run("start"),
            "stop" => run("stop"),
            "delete" => run("delete"),
            _ => run("rebuild"),
        }
    }

    /// A VM row's hold-to-confirm button, wired to one of its actions: the
    /// completed hold runs it, an early release explains itself in a
    /// toast, as the backlog's do.
    fn vm_hold_button(
        self: &Rc<Self>,
        icon: &str,
        tip: &str,
        action: &'static str,
        domain: &str,
    ) -> Rc<crate::holdbutton::HoldButton> {
        let button = crate::holdbutton::HoldButton::new(icon, tip);
        // Flat, like the plain buttons on the row, so the set reads as
        // one; and kept, so the hold has something to happen to.
        button.widget.add_css_class("flat");
        button.widget.add_css_class("intervention-button");
        button.widget.add_css_class("resource-control");
        button.widget.set_valign(gtk::Align::Center);
        self.held_buttons.borrow_mut().push(button.clone());
        {
            let weak = Rc::downgrade(self);
            let domain = domain.to_string();
            button.set_on_confirm(move || {
                if let Some(console) = weak.upgrade() {
                    console.run_vm_action(action, &domain);
                }
            });
        }
        {
            let events = self.workspace.events.clone();
            button.set_on_early_release(move |note| {
                events.publish(taste_core::Event::Toast(note));
            });
        }
        button
    }

    /// The tick's: every metered VM's last five minutes, onto its row's
    /// graphs — rows that are not on screen are skipped, and the readings
    /// are kept so a redrawn list starts from them.
    pub fn set_vm_usage(&self, usage: &[(String, taste_devcontainer::VmUsage)]) {
        let graphs = self.vm_graphs.borrow();
        let mut seed = self.vm_usage_seed.borrow_mut();
        for (domain, usage) in usage {
            if let Some(row) = graphs.get(domain) {
                row.set(usage);
            }
            seed.insert(domain.clone(), usage.clone());
        }
    }

    /// The tick's: the host's last five minutes, onto its row.
    pub fn set_host_usage(&self, usage: &taste_devcontainer::host::HostUsage) {
        let posed = self.host_posed.get();
        if let Some(graphs) = self.host_graphs.borrow().as_ref() {
            if !posed {
                graphs.set(usage);
            }
            // Whatever the reading, since the room the words have is the
            // row's width, which a resize changes and a reading does not.
            graphs.fit_words();
        }
        if !posed {
            *self.host_usage_seed.borrow_mut() = Some(usage.clone());
        }
    }

    /// The tick's: every metered container's last five minutes, onto its
    /// row's graphs, kept as `set_vm_usage` keeps the VMs'.
    pub fn set_container_usage(&self, usage: &[(String, taste_devcontainer::VmUsage)]) {
        let graphs = self.container_graphs.borrow();
        let mut seed = self.container_usage_seed.borrow_mut();
        seed.retain(|name, _| usage.iter().any(|(n, _)| n == name));
        for (name, usage) in usage {
            if let Some(row) = graphs.get(name) {
                row.set(usage);
            }
            seed.insert(name.clone(), usage.clone());
        }
    }

    /// The tick's: each running container's uptime, as of now.
    pub fn age_resources(&self) {
        let now = unix_now();
        for (label, resource) in self.aging.borrow().iter() {
            let text = sentence_case(&resource.status_at(now));
            if label.text() != text {
                label.set_label(&text);
            }
        }
    }

    /// What a row is called: the environment it is, by the name the user
    /// gave it, rather than the container's; a Compose service by its
    /// service; an image without its registry's boilerplate; a volume by
    /// what follows its environment in its name. The whole name is on
    /// hover.
    fn resource_title(&self, row: &taste_devcontainer::resources::ResourceRow) -> String {
        use taste_devcontainer::resources::Role;
        let env_title = |env: &str| {
            self.rows
                .borrow()
                .iter()
                .find(|r| r.env.as_str() == env)
                .map(crate::backlog::title_of)
                .unwrap_or_else(|| {
                    if env == "primary" {
                        crate::backlog::PRIMARY_TITLE.to_string()
                    } else {
                        env.to_string()
                    }
                })
        };
        match &row.role {
            Role::Dev => row
                .env
                .as_deref()
                .map_or_else(|| row.info.name.clone(), env_title),
            Role::Service(service) => service.clone(),
            Role::Keeper => "Files service".to_string(),
            Role::Image => {
                let name = row.info.name.as_str();
                let name = ["docker.io/library/", "docker.io/", "localhost/"]
                    .iter()
                    .find_map(|prefix| name.strip_prefix(prefix))
                    .unwrap_or(name);
                name.strip_suffix(":latest").unwrap_or(name).to_string()
            }
            Role::Volume => {
                let name = row.info.name.as_str();
                let own = row.env.as_deref().and_then(|env| {
                    name.strip_prefix("taste-env-")
                        .and_then(|rest| rest.split_once('-'))
                        .and_then(|(_, rest)| rest.strip_prefix(env))
                        .and_then(|rest| rest.strip_prefix('-'))
                });
                match own {
                    Some(own) => {
                        let own = own.strip_prefix("cfg-").unwrap_or(own);
                        // One left behind stands under the VM, away from
                        // its environment, so it says whose it was.
                        if row.depth <= 1 {
                            format!("{} · {own}", env_title(row.env.as_deref().unwrap_or("")))
                        } else {
                            own.to_string()
                        }
                    }
                    None => name.to_string(),
                }
            }
            Role::Vm | Role::Container | Role::Unused => row.info.name.clone(),
        }
    }

    /// What a row's glyph says on hover: its kind, and what it is to the
    /// workspace.
    fn resource_kind_tip(&self, row: &taste_devcontainer::resources::ResourceRow) -> String {
        use taste_devcontainer::resources::Role;
        match &row.role {
            Role::Vm => "Virtual machine".to_string(),
            Role::Dev => "Container — the environment's own, where its agent and shells run".into(),
            Role::Service(service) => format!("Container — the Compose service {service}"),
            Role::Keeper => {
                "Container — the files service, which reads and watches every checkout in this VM"
                    .into()
            }
            Role::Container => "Container".into(),
            Role::Image => "Image".into(),
            Role::Volume => "Volume".into(),
            Role::Unused => {
                "Images no container runs — a build's base, or one a rebuild replaced".into()
            }
        }
    }

    /// Whether a row with rows under it starts open: a VM, and the
    /// environment the panes are aimed at. Whatever the user opened or
    /// folded since stays so (`resource_open`).
    fn resource_starts_open(&self, row: &taste_devcontainer::resources::ResourceRow) -> bool {
        use taste_devcontainer::resources::Role;
        if let Some(open) = self.resource_open.borrow().get(&row.key) {
            return *open;
        }
        match row.role {
            Role::Vm => true,
            Role::Dev => row.env.as_deref() == Some(self.selected.borrow().as_str()),
            _ => false,
        }
    }

    /// Shows each row whose every ancestor is open.
    fn apply_resource_folds(&self) {
        let open = self.resource_open.borrow();
        let rows = self.resource_widgets.borrow();
        let parents: HashMap<&str, Option<&str>> = rows
            .iter()
            .map(|r| (r.key.as_str(), r.parent.as_deref()))
            .collect();
        let starts: HashMap<&str, bool> = rows
            .iter()
            .map(|r| (r.key.as_str(), r.starts_open))
            .collect();
        for row in rows.iter() {
            let mut shown = true;
            let mut at = row.parent.as_deref();
            while let Some(key) = at {
                if !open
                    .get(key)
                    .copied()
                    .unwrap_or(starts.get(key).copied().unwrap_or(true))
                {
                    shown = false;
                    break;
                }
                at = parents.get(key).copied().flatten();
            }
            // The list's own row, not the box in it: a hidden box leaves
            // its row at no height, still drawing its separator, and two
            // lines meet under every folded row.
            row.widget
                .parent()
                .unwrap_or_else(|| row.widget.clone())
                .set_visible(shown);
        }
    }

    fn render_resources(self: &Rc<Self>, resources: &[taste_devcontainer::resources::ResourceRow]) {
        use taste_devcontainer::resources::Role;
        self.vm_graphs.borrow_mut().clear();
        self.container_graphs.borrow_mut().clear();
        self.aging.borrow_mut().clear();
        self.held_buttons.borrow_mut().clear();
        self.resource_widgets.borrow_mut().clear();
        // Every row but a VM's ends in one slot the width of a trash can,
        // empty where there is none, so the graphs before it stand in one
        // column whatever the status beside them says.
        let trailing = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);
        *self.resource_trailing.borrow_mut() = Some(trailing.clone());
        while let Some(child) = self.resources_list.first_child() {
            self.resources_list.remove(&child);
        }
        // The VM rows' transport buttons, in one width, which the host's
        // row keeps empty at its end so its graphs stand over theirs.
        let vm_controls = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);
        self.append_host_row(&vm_controls);
        if resources.is_empty() {
            let empty = gtk::Label::builder()
                .label("Nothing yet — start an environment to bring up its VM and containers.")
                .wrap(true)
                .justify(gtk::Justification::Center)
                .css_classes(["dim-label"])
                .margin_top(8)
                .margin_bottom(8)
                .build();
            self.resources_list.append(&empty);
            return;
        }
        // These resources ARE a hierarchy, and the list draws it as one
        // (David, 2026-09-21: "Show this resource listing as a hierarchy
        // with the VM as parent"), for the whole workspace (2026-12-06:
        // "a rich view of the hierarchy"): each VM, every container in it
        // under it, and each container's image and volumes under that. The
        // registry orders it (`taste_devcontainer::resources`); a row with
        // rows under it folds them, and the VMs and the environment the
        // panes are aimed at start open.
        let parents: std::collections::HashSet<&str> = resources
            .iter()
            .filter_map(|r| r.parent.as_deref())
            .collect();
        for item in resources {
            let resource = &item.info;
            // Six between items, not eight: a VM's row is a disclosure,
            // its glyph, its name, four graphs, and four buttons, and at the
            // strip's narrowest rung eight put its last button past the
            // pane's edge.
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            // Uniform row height: the tallest row (the one carrying a
            // button) sets the standard for all of them.
            row.set_height_request(34);
            row.set_margin_top(2);
            row.set_margin_bottom(2);
            // One level of depth is the disclosure and one gap (16 + 6):
            // a nested row's disclosure sits exactly under its parent's
            // glyph, so the tree's insets match instead of missing by two
            // (David, 2026-09-21: "Make these inner margins match").
            row.set_margin_start(4 + i32::from(item.depth) * 22);
            row.set_margin_end(8);
            // The disclosure, on a row with rows under it; a leaf keeps
            // its room, so every glyph of a depth stands in one column.
            let has_children = parents.contains(item.key.as_str());
            let starts_open = has_children && self.resource_starts_open(item);
            if has_children {
                let disclosure = gtk::Button::builder()
                    .icon_name(if starts_open {
                        "pan-down-symbolic"
                    } else {
                        "pan-end-symbolic"
                    })
                    .css_classes(["flat", "resource-disclosure"])
                    .valign(gtk::Align::Fill)
                    .tooltip_text(if starts_open { "Fold" } else { "Unfold" })
                    .build();
                let weak = Rc::downgrade(self);
                let key = item.key.clone();
                disclosure.connect_clicked(move |button| {
                    let Some(console) = weak.upgrade() else {
                        return;
                    };
                    let open = button.icon_name().as_deref() != Some("pan-down-symbolic");
                    button.set_icon_name(if open {
                        "pan-down-symbolic"
                    } else {
                        "pan-end-symbolic"
                    });
                    button.set_tooltip_text(Some(if open { "Fold" } else { "Unfold" }));
                    console.resource_open.borrow_mut().insert(key.clone(), open);
                    console.apply_resource_folds();
                });
                row.append(&disclosure);
            } else {
                let room = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                room.set_width_request(16);
                row.append(&room);
            }
            let icon = gtk::Image::from_icon_name(match resource.kind {
                ResourceKind::Container => "utilities-terminal-symbolic",
                ResourceKind::Image => "drive-harddisk-symbolic",
                ResourceKind::Volume => "folder-symbolic",
                ResourceKind::Substrate => "computer-symbolic",
            });
            // The glyph names its kind on hover: four glyphs in a tree are
            // a legend nobody was given (David, 2026-09-21: "every type in
            // resources should have the icon provide a tooltip with the
            // actual resource type name"), and, for a container, what it
            // is to the workspace.
            icon.set_tooltip_text(Some(&self.resource_kind_tip(item)));
            // A VM the disk guard froze keeps its kind's glyph and shows a
            // pause mark on its screen, amber — it is waiting on room, not
            // broken — and says why on hover, the row's own sentence
            // being a tooltip too (`EnvironmentRegistry::pool_resources`,
            // "paused — …"). Not the pause glyph in the kind's place, as it
            // first was: whole and solid at the row's start, it was the
            // heaviest glyph on the row, it said nothing of the row being a
            // VM, and it read as one more of the transport buttons at the
            // row's end, which are its family (`TASTE_PROBE_VM=paused`).
            let glyph: gtk::Widget = if resource.kind == ResourceKind::Substrate
                && resource.status.starts_with("paused")
            {
                let why = sentence_case(&resource.status);
                icon.set_tooltip_text(Some(&why));
                // The glyph's own size, so the mark's corner is the glyph's
                // and not the row's.
                let face = gtk::Overlay::builder()
                    .child(&icon)
                    .valign(gtk::Align::Center)
                    .halign(gtk::Align::Center)
                    .build();
                face.add_overlay(
                    &gtk::Image::builder()
                        .icon_name("media-playback-pause-symbolic")
                        .pixel_size(8)
                        .halign(gtk::Align::Center)
                        .valign(gtk::Align::Start)
                        .can_target(false)
                        .css_classes(["warning", "vm-paused-badge"])
                        .build(),
                );
                face.upcast()
            } else {
                icon.clone().upcast()
            };
            // The name takes what is left, and asks for little: a VM's
            // row carries four graphs and four buttons, and at the
            // strip's narrowest rung a fourteen-character floor pushed the
            // list past the pane and clipped the buttons off its edge. The
            // whole name is on hover.
            let title = self.resource_title(item);
            let name = gtk::Label::builder()
                .label(&title)
                .xalign(0.0)
                .hexpand(true)
                .width_chars(6)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .build();
            name.set_tooltip_text(Some(&resource.name));
            // Its first letter raised and nothing lowered: "4.0 GiB
            // granted" is not "4.0 gib", nor an image's "3.42 GB" "3.42 gb".
            let status_text = sentence_case(&resource.status_at(unix_now()));
            // Ellipsized, with the whole on hover: with graphs beside it
            // the sentence would otherwise push the row past the pane.
            let status = gtk::Label::builder()
                .label(&status_text)
                .css_classes(["dim-label", "caption"])
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(28)
                .build()
                .full_text_on_hover();
            if resource.up_since.is_some() {
                self.aging
                    .borrow_mut()
                    .push((status.clone(), resource.clone()));
            }
            row.append(&glyph);
            row.append(&name);
            // A VM's row has no room for its sentence beside four graphs
            // and four buttons — it read "Runni…" — and the graphs and the
            // stop button say what it said; the sentence is the row's
            // tooltip instead.
            if resource.kind == ResourceKind::Substrate {
                row.set_tooltip_text(Some(&status_text));
                status.set_visible(false);
            }
            // A row's status before its graphs, so the graphs end where the
            // trailing slot begins on every row and stand in one column.
            row.append(&status);
            // A VM's row carries what it has been doing: four sparklines
            // — CPU, memory, disk, network — fed by the registry's meter on
            // the tick, with the reading in each one's tooltip.
            if resource.kind == ResourceKind::Substrate {
                let graphs = VmGraphs::new();
                row.append(&graphs.widget);
                if let Some(usage) = self.vm_usage_seed.borrow().get(&resource.name) {
                    graphs.set(usage);
                }
                self.vm_graphs
                    .borrow_mut()
                    .insert(resource.name.clone(), graphs);
            }
            // A running container's row carries its own three, from the
            // same meter's clock (`VmGraphs::for_container`).
            if resource.kind == ResourceKind::Container {
                let seeded = self
                    .container_usage_seed
                    .borrow()
                    .get(&resource.name)
                    .cloned();
                if resource.up_since.is_some() || seeded.is_some() {
                    let graphs = VmGraphs::for_container();
                    row.append(&graphs.widget);
                    if let Some(usage) = &seeded {
                        graphs.set(usage);
                    }
                    self.container_graphs
                        .borrow_mut()
                        .insert(resource.name.clone(), graphs);
                }
            }
            if resource.kind == ResourceKind::Substrate {
                // One cluster, packed as the Environments bar's is: spread
                // out, the four took the trash can off the end of the row.
                let controls = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                self.append_vm_controls(&controls, resource);
                row.append(&controls);
                vm_controls.add_widget(&controls);
            }
            // Volumes are caches with their own removal, held to confirm
            // like every destructive button here and on the backlog — the
            // ring fills, an early release explains itself in a toast, and
            // no dialog (David, 2026-09-21: "all the deletion buttons under
            // resources use the 'hold to confirm' model"). Through the
            // environment that owns it, which refuses one it does not.
            if resource.kind != ResourceKind::Substrate {
                let slot: gtk::Widget = match item.env.clone() {
                    Some(env)
                        if item.role == Role::Volume && resource.status.starts_with("present") =>
                    {
                        self.append_volume_delete(&row, &resource.name, env)
                    }
                    _ => {
                        let empty = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                        row.append(&empty);
                        empty.upcast()
                    }
                };
                trailing.add_widget(&slot);
            }
            self.resources_list.append(&row);
            self.resource_widgets.borrow_mut().push(ResourceWidget {
                key: item.key.clone(),
                parent: item.parent.clone(),
                starts_open,
                widget: row.upcast(),
            });
        }
        self.apply_resource_folds();
    }

    /// The host's row, first in the list ([`HostGraphs`]): the shape of a
    /// VM's, its graphs in the same column, with its words where a
    /// container's status is.
    fn append_host_row(self: &Rc<Self>, vm_controls: &gtk::SizeGroup) {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.set_height_request(34);
        row.set_margin_top(2);
        row.set_margin_bottom(2);
        row.set_margin_start(4);
        row.set_margin_end(8);
        // The disclosure's room, so its glyph stands over the VMs'.
        let room = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        room.set_width_request(16);
        row.append(&room);
        let glyph = gtk::Image::from_icon_name("computer-symbolic");
        glyph.set_tooltip_text(Some(
            "This host — the computer the IDE runs on, which every VM's memory, CPUs, and disk \
             come out of",
        ));
        row.append(&glyph);
        // Whole, since it is short and says which row this is; the words
        // after it give way instead, whole on hover.
        let name = gtk::Label::builder().label("This host").xalign(0.0).build();
        name.set_tooltip_text(Some(glib::host_name().as_str()));
        row.append(&name);
        let graphs = HostGraphs::build(&row);
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        row.append(&spacer);
        vm_controls.add_widget(&spacer);
        match self.host_usage_seed.borrow().as_ref() {
            Some(usage) => graphs.set(usage),
            None => graphs.memory_free.set_label("Reading…"),
        }
        *self.host_graphs.borrow_mut() = Some(graphs);
        self.resources_list.append(&row);
        if let Some(row) = row.parent().and_downcast::<gtk::ListBoxRow>() {
            row.set_activatable(false);
            row.set_selectable(false);
        }
    }

    /// A VM row's own lifecycle, in the backlog rows' scheme: start or stop
    /// by state, and a rebuild and a delete behind a hold (David,
    /// 2026-09-21: "start/stop/rebuild buttons on the VM resource, too").
    fn append_vm_controls(self: &Rc<Self>, row: &gtk::Box, resource: &ResourceInfo) {
        // From the row's own words, not from the VM's unit: this is the
        // main thread, and the words are ours (`VmFacts::summary`,
        // `EnvironmentRegistry::pool_resources`).
        let running =
            !(resource.status.starts_with("stopped") || resource.status.starts_with("shut off"));
        // The backlog's transport controls, to the glyph and the size:
        // play, stop, and record for rebuild, each a sixteen-pixel glyph in
        // the theme's foreground in a flat button of the toolbar's normal
        // size, so it stands level with the held buttons beside it (David,
        // 2026-09-21: "the same play/stop/'record' scheme as the backlog";
        // "I'd like this to line up"; "the buttons are not the same color
        // or scale yet"). Not `view-refresh-symbolic` for the rebuild —
        // backlog.rs says why: it is Refresh's glyph, and one glyph for
        // "re-read" and "rebuild" is worse than none.
        let action_button = |icon: &str, tip: &str, action: &'static str| {
            let button = gtk::Button::builder()
                .child(&gtk::Image::builder().icon_name(icon).pixel_size(16).build())
                .css_classes(["flat", "intervention-button", "resource-control"])
                .tooltip_text(tip)
                .valign(gtk::Align::Center)
                .build();
            let weak = Rc::downgrade(self);
            let domain = resource.name.clone();
            button.connect_clicked(move |_| {
                if let Some(console) = weak.upgrade() {
                    console.run_vm_action(action, &domain);
                }
            });
            button
        };
        // Play and Stop are both always on the row, and the state says
        // which one can be pressed (David, 2026-09-21: "Always show play
        // and always show stop each row. Just disable them as
        // appropriate"): a control that swaps its glyph moves the target
        // under the pointer, and a greyed one says what the row is doing.
        // Stop, Rebuild, and Delete are all held to confirm — the ring
        // fills, an early release explains itself in a toast — exactly as
        // the backlog's destructive buttons are; the tooltips say what the
        // button does and not how to press it (David: "The toast on
        // insufficient holding + the pie are enough").
        let start = action_button(
            "media-playback-start-symbolic",
            "Start the VM and bring its environments back",
            "start",
        );
        start.set_sensitive(!running);
        row.append(&start);
        let stop = self.vm_hold_button(
            "media-playback-stop-symbolic",
            "Shut the VM down — its containers stop, and come back when it starts",
            "stop",
            &resource.name,
        );
        stop.widget.set_sensitive(running);
        row.append(&stop.widget);
        // Rebuild and Delete both discard the VM and its disk, so both are
        // held to confirm, the way the backlog's destroy and delete are.
        // They differ in what comes after: a rebuild makes a fresh VM
        // before placing anything, a delete places what lived here across
        // the pool's other VMs and makes one only when nothing else has
        // room.
        let rebuild = self.vm_hold_button(
            "media-record-symbolic",
            "Rebuild the VM from the pinned image — its environments are placed \
             anew in the fresh one from this machine's copies and their last \
             snapshots",
            "rebuild",
            &resource.name,
        );
        row.append(&rebuild.widget);
        let delete = self.vm_hold_button(
            "user-trash-symbolic",
            "Delete the VM and its disk — its environments move to the pool's \
             other VMs from this machine's copies and their last snapshots, or \
             to a new one when nothing else has room",
            "delete",
            &resource.name,
        );
        row.append(&delete.widget);
    }

    /// A volume row's held trash can, removing it through `env`'s own
    /// supervisor.
    fn append_volume_delete(
        self: &Rc<Self>,
        row: &gtk::Box,
        volume: &str,
        env: String,
    ) -> gtk::Widget {
        let delete = crate::holdbutton::HoldButton::new(
            "user-trash-symbolic",
            "Remove this volume — its cached contents are lost",
        );
        delete.widget.add_css_class("flat");
        // The VM row's trash can stands over these.
        delete.widget.add_css_class("intervention-button");
        delete.widget.add_css_class("resource-control");
        delete.widget.set_valign(gtk::Align::Center);
        self.held_buttons.borrow_mut().push(delete.clone());
        {
            let events = self.workspace.events.clone();
            delete.set_on_early_release(move |note| {
                events.publish(taste_core::Event::Toast(note));
            });
        }
        let weak = Rc::downgrade(self);
        let volume = volume.to_string();
        delete.set_on_confirm(move || {
            let Some(console) = weak.upgrade() else {
                return;
            };
            let Some(supervisor) = EnvironmentId::parse(&env)
                .ok()
                .and_then(|id| console.environments.get(&id))
            else {
                return;
            };
            let volume = volume.clone();
            let weak_refresh = Rc::downgrade(&console);
            let events = console.workspace.events.clone();
            let handle = crate::runtime::runtime().spawn(async move {
                if let Err(e) = supervisor.remove_volume(&volume).await {
                    events.publish(taste_core::Event::Toast(format!(
                        "Volume removal failed: {e}"
                    )));
                }
            });
            glib::spawn_future_local(async move {
                let _ = handle.await;
                if let Some(console) = weak_refresh.upgrade() {
                    console.refresh_resources();
                }
            });
        });
        row.append(&delete.widget);
        delete.widget.clone().upcast()
    }

    // --- environment lifecycle -------------------------------------------

    /// Record what the user calls an environment — a rename, or the name a
    /// new environment was made with — and re-render the fleet with it.
    /// `None` takes the name away, back to the slug.
    pub fn name_environment(self: &Rc<Self>, env: EnvironmentId, name: Option<String>) {
        let root = self.workspace.root().to_path_buf();
        let weak = Rc::downgrade(self);
        // A state file is read and written: not on this thread.
        glib::spawn_future_local(async move {
            let handle = crate::runtime::runtime().spawn_blocking(move || {
                taste_core::state::update(&root, |state| {
                    state.set_environment_name(&env, name.as_deref())
                })
            });
            let Ok(Ok(state)) = handle.await else { return };
            let Some(console) = weak.upgrade() else {
                return;
            };
            // The console's copy of workspace state is what the fleet
            // renders from; updating it is what makes the row move.
            *console.state.borrow_mut() = state;
            console.refresh_fleet();
        });
    }

    /// Rename an environment: the one thing the clone directory cannot say.
    fn rename_intervention(self: &Rc<Self>, env: &EnvironmentId) {
        let current = self
            .rows
            .borrow()
            .iter()
            .find(|row| row.env == *env)
            .filter(|row| row.named)
            .map(|row| row.name.clone())
            .unwrap_or_default();
        let content = self.open_intervention(&format!("Name for {env}"));
        content.append(
            &gtk::Label::builder()
                .label(
                    "The name is yours; the slug stays the identity — container \
                     names, volumes, and its socket keep using it.",
                )
                .css_classes(["caption", "dim-label"])
                .xalign(0.0)
                .wrap(true)
                .max_width_chars(40)
                .build(),
        );
        let entry = gtk::Entry::builder()
            .text(&current)
            .placeholder_text(env.as_str())
            .hexpand(true)
            .build();
        let save = gtk::Button::builder()
            .label("Save")
            .css_classes(["suggested-action"])
            .build();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.append(&entry);
        row.append(&save);
        content.append(&row);

        let weak = Rc::downgrade(self);
        let env = env.clone();
        let apply = move |entry: &gtk::Entry| {
            let Some(console) = weak.upgrade() else {
                return;
            };
            console.name_environment(env.clone(), Some(entry.text().to_string()));
            console.close_intervention();
        };
        {
            let apply = apply.clone();
            let entry = entry.clone();
            save.connect_clicked(move |_| apply(&entry));
        }
        entry.connect_activate(move |entry| apply(entry));
    }

    /// Destroying an environment says what it holds first.
    ///
    /// The clone can be the only copy of an agent's unreviewed work, so the
    /// enumeration happens BEFORE the confirmation is even offered — a
    /// dialog that appears instantly and a warning that arrives afterwards
    /// is how work gets thrown away.
    fn run_destroy(self: &Rc<Self>, env: EnvironmentId) {
        let registry = self.environments.clone();
        let events = self.workspace.events.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let target = env.clone();
            let handle = crate::runtime::runtime().spawn(async move {
                registry
                    .destroy(&target)
                    .await
                    .map_err(|e| format!("{e:#}"))
            });
            let Ok(result) = handle.await else { return };
            match result {
                Ok(report) => {
                    let mut message = format!("Destroyed {env}");
                    if !report.removed_volumes.is_empty() {
                        message.push_str(&format!(
                            " · {} volume{} freed",
                            report.removed_volumes.len(),
                            if report.removed_volumes.len() == 1 {
                                ""
                            } else {
                                "s"
                            }
                        ));
                    }
                    message.push_str(&report.leftovers_clause());
                    if report.had_unsaved_work() {
                        message.push_str(&format!(
                            " · {} unpublished branch(es) and {} uncommitted file(s) went with it",
                            report.unpublished.len(),
                            report.dirty_files
                        ));
                    }
                    events.publish(taste_core::Event::Toast(message));
                }
                Err(e) => events.publish(taste_core::Event::Toast(format!("Destroy failed: {e}"))),
            }
            // The intervention is this flow's alone — it is the card the
            // user pressed Destroy on — so it closes here and not in the
            // fan-out, where it would shut an unrelated question an agent's
            // destroy happened to interrupt.
            if let Some(console) = weak.upgrade() {
                console.close_intervention();
            }
        });
    }

    /// An environment is gone: drop everything this pane was holding for it.
    ///
    /// **The one site, whoever asked.** The user's Destroy button and the
    /// coordinator's `environment_destroy` both end in
    /// `EnvironmentRegistry::destroy`, which publishes
    /// `Event::EnvironmentRemoved`; the window's arm for that event calls
    /// this, beside the chat strip's and the editor's own forgetting. That
    /// is the shape the rest of the codebase uses — GTK objects never leave
    /// the main thread, so a tokio-side destroy cannot touch a widget and
    /// must publish — and it is what answers the awkward case for free: a
    /// destroy requested while the panel has that row selected comes home
    /// to `primary` here, on the main thread, like any other.
    ///
    /// Idempotent, deliberately. Every step is a removal or a fallback, so
    /// a second `EnvironmentRemoved` for the same id — a reconcile sweep
    /// racing a destroy — costs a repaint and changes nothing.
    pub fn forget_environment(self: &Rc<Self>, env: &EnvironmentId) {
        forget_in_workspace_state(self.workspace.root(), env);
        self.git_facts.borrow_mut().remove(env);
        self.review_facts.borrow_mut().remove(env);
        self.announce_review_facts();
        self.disk_facts.borrow_mut().remove(env);
        if let Some(sink) = self.lifecycle.borrow_mut().remove(env) {
            sink.remove();
        }
        if *self.selected.borrow() == *env {
            *self.selected.borrow_mut() = EnvironmentId::primary();
            self.refresh_resources();
        }
        self.refresh_environment_data(false);
    }

    // --- interventions, in the backlog's panel ------------------------------

    /// Raise this pane's intervention under the backlog's list.
    ///
    /// A question about an environment opens under the row that is the
    /// environment (ARCHITECTURE.md → the intervention convention: the
    /// bottom of the subpanel it is about, never a modal). The console used
    /// to keep a panel inside its environment tab; there is no such tab now.
    ///
    /// With no host wired — a headless test — the widgets are built into a
    /// box nothing draws, so the flow still runs and nothing panics.
    fn open_intervention(self: &Rc<Self>, title: &str) -> gtk::Box {
        match self.on_open_intervention.borrow().as_ref() {
            Some(open) => open(title),
            None => gtk::Box::new(gtk::Orientation::Vertical, 6),
        }
    }

    fn close_intervention(&self) {
        if let Some(close) = self.on_close_intervention.borrow().as_ref() {
            close();
        }
    }

    fn confirm_destructive(
        self: Rc<Self>,
        heading: &str,
        body: &str,
        affirm: &str,
        on_confirm: impl Fn() + 'static,
    ) {
        let dialog = adw::AlertDialog::new(Some(heading), Some(body));
        dialog.add_responses(&[("cancel", "Cancel"), ("confirm", affirm)]);
        dialog.set_response_appearance("confirm", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        dialog.connect_response(Some("confirm"), move |_, _| on_confirm());
        dialog.present(Some(&self.widget));
    }

    /// The exited-process countdown: five seconds to object, then the tab
    /// closes itself. `what` names what ended ("Shell exited", "Sign In
    /// finished") — the countdown is appended.
    fn countdown_close(self: &Rc<Self>, page: adw::TabPage, what: &str) {
        let overlay = self
            .widget
            .root()
            .and_then(|root| root.downcast::<adw::ApplicationWindow>().ok())
            .and_then(|window| window.content())
            .and_downcast::<adw::ToastOverlay>();
        let Some(overlay) = overlay else {
            self.host().close_page(&page);
            return;
        };
        let toast = adw::Toast::builder()
            .title(format!("{what} — closing this terminal in 5 s"))
            .button_label("Keep Open")
            .timeout(0)
            .build();
        let keep = Rc::new(Cell::new(false));
        {
            let keep = keep.clone();
            toast.connect_button_clicked(move |toast| {
                keep.set(true);
                toast.dismiss();
            });
        }
        overlay.add_toast(toast.clone());
        let what = what.to_string();
        let remaining = Cell::new(5i32);
        let tabs = self.host();
        glib::timeout_add_local(std::time::Duration::from_secs(1), move || {
            if keep.get() {
                return glib::ControlFlow::Break;
            }
            let left = remaining.get() - 1;
            remaining.set(left);
            if left <= 0 {
                toast.dismiss();
                tabs.close_page(&page);
                return glib::ControlFlow::Break;
            }
            toast.set_title(&format!("{what} — closing this terminal in {left} s"));
            glib::ControlFlow::Continue
        });
    }

    /// Mark a terminal tab EXITED, in place, until the user closes it by
    /// hand.
    ///
    /// This is what replaced the five-second auto-close for terminals.
    /// `countdown_close` above is still what a *command* tab uses — sign-in
    /// has a natural end and nothing further to show once it succeeds — but
    /// a terminal's output is not that: it is the record of what happened,
    /// and closing on exit throws it away. So the tab sits there, its title
    /// and its indicator saying it is done, exactly as long as the user
    /// wants to keep reading it.
    fn mark_tab_exited(page: &adw::TabPage, what: &str) {
        let title = page.title();
        if !title.ends_with(" (exited)") {
            page.set_title(&format!("{title} (exited)"));
        }
        page.set_indicator_icon(Some(&gtk::gio::ThemedIcon::new(
            "media-playback-stop-symbolic",
        )));
        page.set_indicator_tooltip(&format!(
            "{what} — the output stays until you close this tab"
        ));
    }

    /// Mirror one environment's build/startup output into its lifecycle
    /// roster row.
    ///
    /// The console keeps no log buffer of its own any more: the log is a
    /// document, opened from the tree's Logs section into the editor's
    /// strip (`logview.rs`), seeded from the supervisor's own ring and fed
    /// live by `Editor::append_log` from the same event. What stays here is
    /// the roster entry — an environment building itself is something it is
    /// running, and the roster is where the fleet says what is running.
    pub fn append_env_log(&self, env: &EnvironmentId, line: &str) {
        // A progress bar's redraws as a terminal is given them, each over
        // the last (`taste_core::redraw`).
        self.lifecycle_sink(env)
            .push(taste_core::redraw::for_terminal(line).as_bytes());
    }

    /// Append a Flatpak build/install log line, creating the pinned
    /// "Flatpak" tab on first use.
    pub fn append_flatpak_log(&self, line: &str) {
        if self.flatpak_log.borrow().is_none() {
            let view = gtk::TextView::builder()
                .editable(false)
                .monospace(true)
                .wrap_mode(gtk::WrapMode::WordChar)
                .build();
            let scroller = gtk::ScrolledWindow::builder()
                .child(&view)
                .vexpand(true)
                .build();
            // NOT pinned: pinned pages are forced to the left edge of
            // whatever view holds them, and at the consolidated rung that
            // view is the editor's — a Flatpak log jumping in front of the
            // user's open files is the nested-strip problem in another
            // costume. It is a tab like any other, and closable.
            let page = self.host().append(&scroller);
            page.set_title("Flatpak");
            page.set_icon(Some(&gtk::gio::ThemedIcon::new("folder-download-symbolic")));
            self.host().set_selected_page(&page);
            *self.flatpak_log.borrow_mut() = Some(view);
        }
        if let Some(view) = self.flatpak_log.borrow().as_ref() {
            let buffer = view.buffer();
            let mut end = buffer.end_iter();
            buffer.insert(&mut end, line);
            buffer.insert(&mut end, "\n");
        }
    }

    /// Open a tab running one specific command (login TUIs and the like)
    /// in the current execution context. A command that SUCCEEDS has
    /// nothing left to read, so its tab retires itself (same five-second
    /// grace as an exited shell); a failure leaves its output up.
    pub fn add_command_tab(
        self: &Rc<Self>,
        title: &str,
        program: &str,
        args: &[String],
        env: &[(String, String)],
        wrapped: bool,
    ) {
        // Pre-wrapped commands (the agent sign-in) already carry their own
        // execution context; resolving them into the devcontainer would
        // run them in the wrong universe.
        let spec = if wrapped {
            taste_core::exec::CommandSpec::plain(program, args.to_vec())
        } else {
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            self.workspace.exec.resolve(program, &arg_refs, true)
        };
        let root = self.workspace.root().to_path_buf();
        let (terminal, page) = self.spawn_tab(title, "system-run-symbolic", spec, env, &root);
        // Command tabs have a natural end: announce it and let interested
        // panes react (the sign-in flow keys off this).
        let events = self.workspace.events.clone();
        let title = title.to_string();
        let weak = Rc::downgrade(self);
        terminal.connect_child_exited(move |terminal, status| {
            // The last screenful, for a flow that reads what the command
            // printed — the sign-in's token. Rows, as the search reads
            // them; the tab is about to close on success, so this is the
            // one moment the text is still here.
            let tail = match terminal.vadjustment() {
                Some(adjustment) => {
                    let hi = adjustment.upper() as i64;
                    let lo = (adjustment.lower() as i64).max(hi - TAIL_ROWS);
                    terminal_rows(terminal, lo, hi - 1)
                }
                None => String::new(),
            };
            let tail_has_token = tail.contains("sk-ant-oat");
            events.publish(taste_core::Event::CommandTabExited {
                title: title.clone(),
                status,
                tail,
            });
            if status != 0 {
                // Left open on purpose: the failure IS the output.
                events.publish(taste_core::Event::Toast(format!(
                    "{title} exited with status {status}"
                )));
                return;
            }
            // Signed in (or whatever else finished): the console has served
            // its purpose. The countdown toast doubles as the "finished"
            // notice, so it replaces the plain one.
            if let Some(console) = weak.upgrade() {
                // A tab that printed a long-lived token stays: the token
                // is on its screen, and if the chat could not read it whole
                // the screen is where the user copies it from.
                if tail_has_token {
                    events.publish(taste_core::Event::Toast(format!(
                        "{title} finished — its token is on screen; close the tab when you \
                         are done with it"
                    )));
                } else {
                    console.countdown_close(page.clone(), &format!("{title} finished"));
                }
            }
        });
    }

    /// Where a new terminal runs: the selected environment when it has a
    /// container of its own, else the workspace's own context.
    ///
    /// The fallback is not a nicety. A non-primary environment with no
    /// container resolves to the HOST, and a shell there would open on the
    /// user's checkout while claiming to be that environment's — an
    /// attribution lie in the roster, and the wrong files under the cursor.
    fn terminal_target(&self) -> (EnvironmentId, taste_core::ExecContext, PathBuf) {
        let selected = self.selected.borrow().clone();
        if !selected.is_primary() {
            if let Some(supervisor) = self.environments.get(&selected) {
                // "Has a container", not "is in container mode": a baseline
                // container is a real place with that environment's own
                // files in it, and a shell there is honestly labelled. The
                // fallback below exists for having *nowhere*, which is the
                // case that would resolve to the host.
                if supervisor.exec().has_exec_target() {
                    return (
                        selected,
                        supervisor.exec().clone(),
                        supervisor.checkout().path().to_path_buf(),
                    );
                }
            }
        }
        (
            EnvironmentId::primary(),
            self.workspace.exec.clone(),
            // The checkout wherever it is: the folder until the primary is
            // placed in the VM, the checkout over there after.
            self.workspace.checkout_path(),
        )
    }

    /// Open a shell tab in the selected environment's execution context.
    ///
    /// It registers in that environment's shell roster: the user's own
    /// terminals are part of what an environment is running, and the fleet
    /// says so. Interactive, and deliberately **not** killable from the
    /// roster — it is the user's, and closing its tab is how it ends.
    /// Whether `page` is still in the strip: a tab the user closed must
    /// not be closed again.
    fn tab_is_open(&self, page: &adw::TabPage) -> bool {
        let host = self.host();
        (0..host.n_pages()).any(|i| host.nth_page(i) == *page)
    }

    /// A shell in `env`'s container, whichever environment is selected —
    /// the shell a rebuild took reopens in the environment it belonged
    /// to. Falls back to `add_terminal_tab`'s target when `env` has no
    /// container to spawn into.
    pub fn add_terminal_tab_in(self: &Rc<Self>, env: &EnvironmentId) {
        let target = self
            .environments
            .get(env)
            .filter(|supervisor| supervisor.exec().has_exec_target())
            .map(|supervisor| {
                (
                    env.clone(),
                    supervisor.exec().clone(),
                    supervisor.checkout().path().to_path_buf(),
                )
            })
            .unwrap_or_else(|| self.terminal_target());
        self.add_terminal_tab_at(target);
    }

    pub fn add_terminal_tab(self: &Rc<Self>) {
        let target = self.terminal_target();
        self.add_terminal_tab_at(target);
    }

    fn add_terminal_tab_at(
        self: &Rc<Self>,
        target: (EnvironmentId, taste_core::ExecContext, PathBuf),
    ) {
        let (env, exec, cwd) = target;
        // In the Flatpak, a shell with no container to be in is not opened
        // on this machine: it would reach the host through flatpak-spawn,
        // whose bash gets the sandbox's pty and no controlling terminal
        // ("cannot set terminal process group", "no job control"), and it
        // would only stand in until the container came up anyway (David,
        // 2026-10-06: "In the Flatpak, don't open the host shell; just wait
        // for the container's shell"). It opens there instead, when it can.
        if exec.container_id().is_none()
            && !exec.is_inside_container()
            && taste_core::podman::sandboxed()
        {
            self.waiting_shells.set(self.waiting_shells.get() + 1);
            return;
        }
        // The prompt names what the tab names — `user@host`, which in a
        // container is the user and the container's short id — and then
        // the directory; an image with no rc files left bash at its bare
        // "bash-5.3$" (David, 2026-09-16: "Make the prompt match the tab
        // name"). Set as environment, which bash keeps unless an rc file
        // has its own opinion, and Fedora's only replaces the bare default.
        let prompt_env = [("PS1".to_string(), r"\u@\h:\w\$ ".to_string())];
        // `task` as the GUI resolves it, then the same interactive bash
        // (`taste_core::tasks::terminal_prelude`).
        let prelude = taste_core::tasks::terminal_prelude(
            &taste_core::environment::container_task_wrapper_dir(&env),
        );
        let spec = exec.resolve_interactive_with_env("/bin/bash", &["-c", &prelude], &prompt_env);
        // Name the shell by where it REALLY runs — "host" was ambiguous
        // when the IDE itself lives in a container.
        let in_devcontainer = exec.container_id().is_some();
        // podman's own words, kept out of the terminal (`PodmanWords`).
        let podman_words = in_devcontainer.then(PodmanWords::new);
        let spec = match &podman_words {
            Some(words) => words.wrap(spec),
            None => spec,
        };
        // Non-devcontainer shells carry a red warning badge: they run on
        // the host (or the IDE's own barely-confined container), outside
        // the environment work is supposed to happen in.
        // The badge's reason rides the tooltip: a red mark on a tab whose
        // tooltip repeats the title explains nothing (David, 2026-09-21).
        let (title, icon, warning): (String, &str, Option<&str>) = if in_devcontainer {
            (
                if env.is_primary() {
                    "devcontainer".to_string()
                } else {
                    env.to_string()
                },
                "package-x-generic-symbolic",
                None,
            )
        } else if exec.is_inside_container() {
            // Self-hosting bootstrap: the IDE's own container IS the
            // project's devcontainer (container mode by construction), so
            // its shells are confined — no warning. Warn only when the
            // surrounding container is not the devcontainer (safe mode).
            if exec.is_container() {
                (
                    "IDE container".to_string(),
                    "package-x-generic-symbolic",
                    None,
                )
            } else {
                (
                    "IDE container".to_string(),
                    "taste-container-warn",
                    Some(
                        "This shell runs in the IDE's own container, not the project's \
                         environment: the project's devcontainer config is not in force \
                         here, and its toolchain is not on this path.",
                    ),
                )
            }
        } else {
            (
                "this machine".to_string(),
                "taste-host-warn",
                Some(
                    "This shell runs on this machine, outside any environment: nothing here \
                     is isolated, and the project's toolchain is not on it. It is open \
                     because the environment has no container to open a shell in yet; a \
                     shell in the container replaces it when one comes up.",
                ),
            )
        };
        let tooltip = move |title: &str| match warning {
            Some(warning) => format!("{title}\n\n{warning}"),
            None => title.to_string(),
        };
        // On the host rung the spawn carries the environment itself; in a
        // container the spec already did, and a host-side copy reaches
        // nothing.
        let (terminal, page) = self.spawn_tab(&title, icon, spec, &prompt_env, &cwd);
        page.set_tooltip(&tooltip(&title));
        let sink = self
            .workspace
            .shells
            .register(env.clone(), ShellKind::User, "bash", None);
        self.shell_tabs
            .borrow_mut()
            .insert(sink.id(), (env.clone(), page.clone()));
        // Retitle as user@host, asked of the shell's own execution context
        // (the placeholder above stands until the probe answers).
        {
            let probe = exec.resolve(
                "sh",
                // uname -n, not hostname: minimal images lack the latter
                // (it probed as "dev@").
                &["-c", "printf '%s@%s' \"$(id -un)\" \"$(uname -n)\""],
                false,
            );
            let page_for_title = page.clone();
            glib::spawn_future_local(async move {
                let handle = crate::runtime::runtime().spawn_blocking(move || {
                    std::process::Command::new(&probe.program)
                        .args(&probe.args)
                        .output()
                });
                let Ok(Ok(output)) = handle.await else { return };
                if !output.status.success() {
                    return;
                }
                let title = String::from_utf8_lossy(&output.stdout).trim().to_string();
                // Both halves or nothing: "dev@" helps nobody.
                let complete = title
                    .split_once('@')
                    .is_some_and(|(u, h)| !u.is_empty() && !h.is_empty());
                if complete {
                    page_for_title.set_title(&title);
                    page_for_title.set_tooltip(&tooltip(&title));
                }
            });
        }
        // A shell that exits KEEPS its tab: the output is the record of
        // what happened, and the user closes it by hand when they are done
        // reading it (`Self::mark_tab_exited`). It used to close itself
        // after a five-second countdown toast, which threw that record away
        // by default and made cancelling the normal case.
        //
        // No ownership indicator: every tab in this strip is the user's
        // own terminal now. What the AGENT runs is shown in the chat, on
        // the step that ran it, and nowhere else (David, 2026-09-08: "it's
        // honestly sufficient to just have it in the chat").
        //
        // The page handle comes straight from spawn_tab: walking widget
        // parents into TabView internals made tabs.page() panic inside a
        // GTK callback — a non-unwinding abort on host runs.
        {
            let page = page.clone();
            let sink = sink.clone();
            let weak = Rc::downgrade(self);
            let env = env.clone();
            // The container this shell is in, to ask after it when the
            // shell ends: the environment on another one, or on none, is
            // the container gone, whatever podman managed to print.
            let started_in = exec.container_id();
            let exec = exec.clone();
            terminal.connect_child_exited(move |terminal, status| {
                // What podman said on its own stderr, read off the main
                // thread, then the rest of the ending with it.
                let words = podman_words.clone();
                let terminal = terminal.clone();
                let (page, sink, weak, env, exec, started_in) = (
                    page.clone(),
                    sink.clone(),
                    weak.clone(),
                    env.clone(),
                    exec.clone(),
                    started_in.clone(),
                );
                glib::spawn_future_local(async move {
                    let said = match words {
                        Some(words) => crate::runtime::runtime()
                            .spawn_blocking(move || words.take())
                            .await
                            .unwrap_or_default(),
                        None => String::new(),
                    };
                    Self::shell_ended(
                        &terminal, status, &said, started_in, &exec, &page, &sink, &weak, &env,
                    );
                });
            });
        }
        // Closing the tab is what ends it; the close handler above takes
        // the roster entry with it.
        if !in_devcontainer && !exec.is_inside_container() {
            self.host_shells.borrow_mut().push(page);
        }
    }

    /// A shell's ending, told in its tab and above its dead prompt. `said`
    /// is what podman wrote on its own stderr (`PodmanWords`), which never
    /// reached the terminal.
    #[allow(clippy::too_many_arguments)]
    fn shell_ended(
        terminal: &vte4::Terminal,
        status: i32,
        said: &str,
        started_in: Option<String>,
        exec: &taste_core::ExecContext,
        page: &adw::TabPage,
        sink: &ShellSink,
        weak: &std::rc::Weak<Self>,
        env: &EnvironmentId,
    ) {
        // A shell whose container was stopped or rebuilt under it
        // ends with podman's own last words — "no such exec
        // session", "no container with ID" — which say what
        // happened to podman and nothing to a person. Say it in
        // the tab, and in the terminal above the dead prompt.
        let tail = match terminal.vadjustment() {
            Some(adjustment) => {
                let hi = adjustment.upper() as i64;
                let lo = (adjustment.lower() as i64).max(hi - TAIL_ROWS);
                terminal_rows(terminal, lo, hi - 1)
            }
            None => String::new(),
        };
        // Asked of the environment first: a shell over the VM's
        // podman connection can die with the container and print
        // nothing at all, which left a dead prompt with no word of
        // why and no shell to replace it (2026-10-09, a rebuild for
        // updated packages). podman's words are the fallback.
        let now_in = exec.container_id();
        let moved = started_in.is_some() && now_in != started_in;
        let gone_words = |text: &str| {
            text.contains("no such exec session")
                || text.contains("no container with ID")
                || text.contains("no such container")
                || text.contains("container has already been removed")
        };
        let container_gone = moved || gone_words(said) || gone_words(&tail);
        // podman's words, when they are about anything but the
        // container having gone, are shown as it wrote them: they
        // are the only account of a shell that would not start.
        if !container_gone && !said.trim().is_empty() {
            terminal.feed(b"\r\n");
            terminal.feed(said.trim_end().replace('\n', "\r\n").as_bytes());
            terminal.feed(b"\r\n");
        }
        if container_gone {
            terminal.feed(
                b"\r\n\x1b[2mThe container this shell was in is gone: it was stopped \
                  or rebuilt. A shell opens in the new one when it is up.\x1b[0m\r\n",
            );
            if let Some(console) = weak.upgrade() {
                if moved && now_in.is_some() {
                    // The new one is up already, so the event that
                    // revives dead shells has been and gone: the
                    // replacement opens now — after this handler,
                    // since the tab it replaces is the one whose
                    // terminal is calling it.
                    let (page, env) = (page.clone(), env.clone());
                    glib::idle_add_local_once(move || {
                        if console.tab_is_open(&page) {
                            console.host().close_page(&page);
                            console.add_terminal_tab_in(&env);
                        }
                    });
                } else {
                    console
                        .dead_shells
                        .borrow_mut()
                        .push((env.clone(), page.clone()));
                }
            }
        }
        sink.finish(taste_core::ShellState::Exited {
            code: Some(status),
            signal: None,
        });
        Self::mark_tab_exited(
            page,
            if container_gone {
                "Shell exited — its container is gone"
            } else {
                "Shell exited"
            },
        );
    }

    /// Open tabs for shells this console has not seen yet.
    ///
    /// Driven by `Event::ShellRosterChanged`, which is deliberately coarse
    /// — it says "look again", not what changed. Output never travels on
    /// the bus; each tab subscribes to its own shell and pumps from there.
    ///
    /// **No tab is opened for what the AGENT runs.** Its commands appear
    /// in the chat, on the step that ran them, with the output and a Kill
    /// there (David, 2026-09-08: "it's honestly sufficient to just have it
    /// in the chat"). This console's tabs are the user's own terminals,
    /// which it spawned itself; the roster still records every agent shell,
    /// because the fleet counts, `chat_status` and varlink read it.
    ///
    /// So what is left for this pass is stowing and unstowing: the
    /// environment that changed only matters to `sync_shell_tabs`, which
    /// reads the selected one off `self.selected` itself.
    pub fn sync_shell_roster(self: &Rc<Self>, _env: &EnvironmentId) {
        self.sync_shell_tabs();
    }

    /// Make the shell tabs on screen be the selected environment's, and
    /// only those.
    ///
    /// A tab showing a command running in another environment is that
    /// environment's resource sitting in this environment's pane — the
    /// thing this whole pass is about. But it is **stowed, never closed**:
    /// a shell tab holds a live VTE, and one of them is the user's own
    /// interactive terminal. Closing that because they looked at another
    /// environment would kill a running command and throw away its
    /// scrollback — the pane's tidiness is not worth the user's work. The
    /// pages move to an unparented `AdwTabView` per environment, the same
    /// way the editor stows its tabs, and come back untouched.
    fn sync_shell_tabs(self: &Rc<Self>) {
        let env = self.selected.borrow().clone();
        // What is on screen right now. `AdwTabPage` cannot be asked which
        // view holds it, so the view is asked instead — and it is the only
        // authority worth trusting here anyway.
        let host = self.host();
        let on_screen: Vec<adw::TabPage> = (0..host.n_pages())
            .map(|index| host.nth_page(index))
            .collect();
        // Out: everything on screen that is not this environment's.
        let mut leaving: Vec<(EnvironmentId, adw::TabPage)> = Vec::new();
        for (owner, page) in self.shell_tabs.borrow().values() {
            if *owner != env && on_screen.contains(page) {
                leaving.push((owner.clone(), page.clone()));
            }
        }
        for (owner, page) in leaving {
            let holding = self.holding_shell_view(&owner);
            host.transfer_page(&page, &holding, holding.n_pages());
            self.stowed_shells.borrow_mut().insert(owner, holding);
        }
        // Back in: everything this environment had stowed, in the order it
        // was stowed in.
        if let Some(holding) = self.stowed_shells.borrow_mut().remove(&env) {
            while holding.n_pages() > 0 {
                let page = holding.nth_page(0);
                holding.transfer_page(&page, &host, host.n_pages());
            }
        }
    }

    /// The unparented view holding one environment's stowed shell tabs.
    fn holding_shell_view(&self, env: &EnvironmentId) -> adw::TabView {
        if let Some(view) = self.stowed_shells.borrow().get(env) {
            return view.clone();
        }
        adw::TabView::new()
    }

    /// TASTE_PROBE_CHECK only: bring a terminal to the front of this
    /// pane's strip.
    ///
    /// A shot of this pane should be a shot of something running in it.
    /// Aiming the panes at an environment stows the previous one's shells,
    /// and a view that loses its selected page hands the selection to its
    /// neighbour — which is Resources, whose honest answer for a
    /// fabricated environment is one row about the IDE's own container.
    /// The last terminal is the newest, which is the tab every caption
    /// about this pane is talking about.
    pub fn select_terminal_for_probe(&self) {
        let host = self.host();
        for index in (0..host.n_pages()).rev() {
            let page = host.nth_page(index);
            if find_terminal(&page.child()).is_some() {
                host.set_selected_page(&page);
                return;
            }
        }
    }

    /// TASTE_PROBE_CHECK only: fabricate a fleet with more than one
    /// environment in it.
    ///
    /// Cloning real repositories headlessly would work and would take
    /// minutes; what a screenshot has to show is the rendering, and the
    /// rendering's only input is [`EnvFacts`]. So the facts are the seam,
    /// the same way the roster is for a terminal.
    /// TASTE_PROBE_CHECK only: the fabricated environments' names, as the
    /// state file would hold them — held in memory, since a probe must not
    /// write the state file. The ids are the `i-` ones environments made
    /// for issues kept, so the old id shape stays exercised beside the
    /// `e-` one New environment mints.
    pub fn seed_names_for_probe(self: &Rc<Self>) {
        for (id, name) in [
            (
                "i-0007",
                "The composer loses a half-typed follow-up on switch",
            ),
            ("i-0005", "Serve the fleet over varlink"),
            ("i-0002", "Decide what a stopped environment costs"),
            ("i-0004", "Keep terminal output after exit"),
        ] {
            self.name_for_probe(id, name);
        }
        self.refresh_fleet();
    }

    /// `keep` bounds how many fabricated environments are seeded.
    ///
    /// The list scrolls past `max_content_height`, and a pane edge through
    /// the middle of a row reads as clipping rather than as more list — so a
    /// shot that is not *about* the fleet asks for a number of rows that
    /// fits, and the fleet's own shot asks for all of them.
    pub fn seed_fleet_for_probe(self: &Rc<Self>, keep: usize) {
        // The third tuple field is the orchestrator marker: exactly one
        // row can carry it, and the shot is there to check that it reads
        // as a role rather than as a status beside the busy spinner.
        // Disk is per environment on purpose: four rows carrying one
        // identical number is how a fabricated fleet gives itself away, and
        // the footprint really does diverge once each clone has built.
        let make = |slug: &str,
                    state,
                    chat: Option<(&str, bool, bool, bool)>,
                    git,
                    disk_mib: (u64, u64),
                    spend,
                    shells| EnvFacts {
            cloud: false,
            env: EnvironmentId::parse(slug).expect("valid probe slug"),
            state,
            authority: taste_core::ConfigAuthority::Project,
            pending_rebuild: false,
            reinstating: None,
            config_reason: None,
            hook_failure: None,
            chat: chat.map(|(label, busy, awaits_user, orchestrator)| ChatBinding {
                label: label.to_string(),
                busy,
                awaits_user,
                orchestrator,
            }),
            git: Some(git),
            disk: Some(taste_devcontainer::DiskUsage {
                checkout_bytes: 1024 * 1024 * disk_mib.0,
                volume_bytes: 1024 * 1024 * disk_mib.1,
                volumes_measured: 2,
                volumes_unmeasured: 0,
            }),
            spend,
            shells,
        };
        // One of every state a fleet is actually found in: the orchestrator
        // working, a worker mid-build, a worker stopped with its branch
        // published, and one waiting on a permission. Safe mode is not a fourth state —
        // it is what every non-running row already says it is in.
        *self.probe_rows.borrow_mut() = vec![
            make(
                "i-0007",
                SupervisorState::Running {
                    container_id: "9f2c1a".into(),
                    change: None,
                },
                Some(("Orchestrator", true, false, true)),
                EnvGit {
                    branch: Some("topic/composer-buffer".into()),
                    unpublished: 2,
                    dirty: 4,
                },
                (412, 1600),
                fleet::Spend {
                    requests: 37,
                    input_tokens: 412_000,
                    output_tokens: 21_400,
                },
                3,
            ),
            make(
                "i-0005",
                SupervisorState::Building,
                Some(("Varlink service", false, false, false)),
                EnvGit {
                    // A clone's own working branch. The branch of record
                    // is `agents/i-0005` and is not what a clone has
                    // checked out — the fixture has to keep those apart,
                    // or the screenshot teaches the wrong model.
                    branch: Some("topic/fleet-varlink".into()),
                    unpublished: 0,
                    dirty: 0,
                },
                (401, 96),
                fleet::Spend {
                    requests: 6,
                    input_tokens: 41_200,
                    output_tokens: 2_800,
                },
                0,
            ),
            // Done, its branch published and its container stopped.
            make(
                "i-0002",
                SupervisorState::Stopped,
                Some(("Disk accounting", false, false, false)),
                EnvGit {
                    branch: Some("topic/disk-footprint".into()),
                    unpublished: 0,
                    dirty: 0,
                },
                (395, 1180),
                fleet::Spend {
                    requests: 14,
                    input_tokens: 96_500,
                    output_tokens: 5_100,
                },
                0,
            ),
            make(
                "i-0004",
                SupervisorState::Running {
                    container_id: "3e7b04".into(),
                    change: None,
                },
                Some(("Terminal roster", true, true, false)),
                EnvGit {
                    branch: Some("topic/keep-output".into()),
                    unpublished: 1,
                    dirty: 2,
                },
                (398, 2140),
                fleet::Spend {
                    requests: 22,
                    input_tokens: 188_400,
                    output_tokens: 9_600,
                },
                2,
            ),
        ];
        // The order here is truncation order, not display order (the rows
        // sort by name): keeping the first three keeps one environment in
        // each state a fleet is actually found in — running, building, and
        // stopped — so a shot that cannot fit all of them still shows what
        // the states look like side by side.
        self.probe_rows.borrow_mut().truncate(keep);
        // Branches of record, one per environment — the shape the model
        // actually has. The dead `agents/<env>/<topic>` generation is not
        // in the fixture, because a screenshot of it would teach a naming
        // scheme nothing writes any more.
        *self.published.borrow_mut() = vec!["agents/i-0007".into(), "agents/i-0002".into()];
        // calm-1's configuration drifted under its running container.
        //
        // This is a fixture FIX, not a new pose: the seeded transcript in
        // every one of these frames is the agent asking "Rebuild calm-1
        // from the changed devcontainer.json? The config on disk differs
        // from the container that is running" — while the fleet said
        // nothing had drifted anywhere. Two halves of one frame
        // contradicting each other. It is also the honest way to
        // photograph the environment tab's indicator badge and its warn
        // icon, which have no other cause.
        for row in self.probe_rows.borrow_mut().iter_mut() {
            row.pending_rebuild = row.env.as_str() == "i-0007";
        }
        // What the review band knows about the published one. A probe has no
        // branches to walk, so the mergedness is fabricated — and it is
        // the honest interesting case: published, ahead, and not yet in.
        if let Ok(env) = EnvironmentId::parse("i-0002") {
            self.review_facts.borrow_mut().insert(
                env,
                ReviewFacts {
                    branch: "agents/i-0002".into(),
                    target: "main".into(),
                    mergedness: Some(taste_git::Mergedness {
                        branch: "agents/i-0002".into(),
                        checked: None,
                        ahead: 6,
                        behind: 0,
                        merged: false,
                        note: None,
                    }),
                },
            );
            self.announce_review_facts();
        }
        self.refresh_fleet();
    }

    /// `TASTE_PROBE_NEW_ENVIRONMENT` only: an environment made with New
    /// environment — an `e-` id and the name it was given, held
    /// in memory rather than written to a state file a probe must not
    /// touch — beside the seeded fleet.
    pub fn seed_new_environment_for_probe(self: &Rc<Self>) {
        let env = EnvironmentId::parse("e-k7m2qx").expect("valid probe slug");
        self.name_for_probe("e-k7m2qx", "Payments spike");
        self.probe_rows.borrow_mut().push(EnvFacts {
            cloud: false,
            env,
            state: SupervisorState::Running {
                container_id: "51d0ae".into(),
                change: None,
            },
            authority: taste_core::ConfigAuthority::Project,
            pending_rebuild: false,
            reinstating: None,
            config_reason: None,
            hook_failure: None,
            chat: Some(ChatBinding {
                label: "Payments spike".into(),
                busy: false,
                awaits_user: false,
                orchestrator: false,
            }),
            git: Some(EnvGit {
                branch: Some("main".into()),
                unpublished: 0,
                dirty: 0,
            }),
            disk: None,
            spend: fleet::Spend::default(),
            shells: 0,
        });
        self.refresh_fleet();
    }

    /// A subscription pool for the probe, since a screenshot has no account.
    ///
    /// The numbers are chosen to exercise the shapes that are easy to get
    /// wrong rather than to look comfortable: a session window past the
    /// warning threshold, a weekly window behind it (so the gauge has to
    /// pick the right one to show), a reset far enough out to read as
    /// hours, and an observation four minutes old — because "as of" is
    /// the part of this display that must never quietly disappear.
    /// `TASTE_PROBE_PLAN=spent` poses the session past its limit instead,
    /// its turns served on extra usage.
    pub fn seed_quota_for_probe(self: &Rc<Self>) {
        use taste_core::quota::{PlanWindow, Window};
        let now = std::time::SystemTime::now();
        let spent = std::env::var("TASTE_PROBE_PLAN").is_ok_and(|plan| plan == "spent");
        *self.probe_quota.borrow_mut() = Some(QuotaSnapshot {
            observed_at: Some(now - std::time::Duration::from_secs(4 * 60)),
            observed_for: Some("i-0007".into()),
            session: PlanWindow {
                label: Some("unified-5h".into()),
                utilization: Some(if spent { 1.0 } else { 0.68 }),
                window: Window {
                    reset: Some(now + std::time::Duration::from_secs(80 * 60)),
                    ..Default::default()
                },
                status: Some(if spent { "rejected" } else { "allowed" }.into()),
                read_at: Some(now - std::time::Duration::from_secs(4 * 60)),
            },
            weekly: PlanWindow {
                label: Some("unified-7d".into()),
                utilization: Some(0.41),
                window: Window {
                    reset: Some(now + std::time::Duration::from_secs(3 * 86_400 + 5 * 3600)),
                    ..Default::default()
                },
                status: None,
                read_at: Some(now - std::time::Duration::from_secs(4 * 60)),
            },
            requests: Window {
                limit: Some(1_000),
                remaining: Some(986),
                reset: Some(now + std::time::Duration::from_secs(41)),
            },
            input_tokens: Window {
                limit: Some(2_000_000),
                remaining: Some(1_610_000),
                reset: Some(now + std::time::Duration::from_secs(38)),
            },
            extra_usage: spent,
            ..Default::default()
        });
        self.refresh_pool();
    }

    fn spawn_tab(
        &self,
        title: &str,
        icon: &str,
        spec: taste_core::CommandSpec,
        extra_env: &[(String, String)],
        cwd: &Path,
    ) -> (vte4::Terminal, adw::TabPage) {
        let terminal = vte4::Terminal::new();
        terminal.set_hexpand(true);
        terminal.set_vexpand(true);
        terminal.set_bold_is_bright(true);
        terminal.set_scrollback_lines(10_000);
        // VTE doesn't follow GTK theming by itself: apply light/dark colors
        // now and re-apply whenever the desktop mode flips.
        apply_terminal_theme(&terminal);
        adw::StyleManager::default().connect_dark_notify(glib::clone!(
            #[weak]
            terminal,
            move |_| apply_terminal_theme(&terminal)
        ));

        // A link a program marks as one (OSC 8) is a link, whatever it
        // looks like on the screen: Claude Code's sign-in wraps its URL
        // itself, a line at a time, so the text on any one row is a
        // fragment, and only the mark carries the whole address.
        terminal.set_allow_hyperlink(true);
        // Plain-text URLs (sign-in flows print them) become Ctrl+clickable,
        // GNOME Console style.
        const PCRE2_MULTILINE: u32 = 0x0000_0400;
        if let Ok(regex) = vte4::Regex::for_match(
            r"https?://[-a-zA-Z0-9@:%._+~#=]{1,256}\.[a-zA-Z0-9()]{1,8}\b[-a-zA-Z0-9()@:%_+.~#?&/=]*",
            PCRE2_MULTILINE,
        ) {
            terminal.match_add_regex(&regex, 0);
        }
        let click = gtk::GestureClick::new();
        click.set_button(1);
        {
            let terminal = terminal.clone();
            let events = self.workspace.events.clone();
            click.connect_pressed(move |gesture, _, x, y| {
                if !gesture
                    .current_event_state()
                    .contains(gtk::gdk::ModifierType::CONTROL_MASK)
                {
                    return;
                }
                if let Some(url) = link_at(&terminal, x, y) {
                    events.publish(taste_core::Event::OpenUrlRequested(url.to_string()));
                }
            });
        }
        terminal.add_controller(click);

        // VTE ships no clipboard bindings: GNOME convention is
        // Ctrl+Shift+C / Ctrl+Shift+V (plain Ctrl+C/V belong to the shell).
        let key = gtk::EventControllerKey::new();
        // CAPTURE phase: VTE consumes keys itself at bubble time, so a
        // default-phase controller never sees Ctrl+Shift+V at all.
        key.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let terminal = terminal.clone();
            key.connect_key_pressed(move |_, keyval, _, state| {
                let ctrl_shift = state.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                    && state.contains(gtk::gdk::ModifierType::SHIFT_MASK);
                if !ctrl_shift {
                    return glib::Propagation::Proceed;
                }
                match keyval {
                    gtk::gdk::Key::C | gtk::gdk::Key::c => {
                        terminal.copy_clipboard_format(vte4::Format::Text);
                        glib::Propagation::Stop
                    }
                    gtk::gdk::Key::V | gtk::gdk::Key::v => {
                        terminal.paste_clipboard();
                        glib::Propagation::Stop
                    }
                    _ => glib::Propagation::Proceed,
                }
            });
        }
        terminal.add_controller(key);

        // Right-click: the standard terminal context menu.
        let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let popover = gtk::Popover::builder()
            .child(&menu_box)
            .has_arrow(false)
            .build();
        popover.set_parent(&terminal);
        // Link items act on the URL under the pointer; disabled (never
        // hidden) when the click wasn't on one.
        let hovered_url: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let open_link_item = gtk::Button::builder()
            .label("Open Link")
            .css_classes(["flat"])
            .sensitive(false)
            .build();
        let copy_link_item = gtk::Button::builder()
            .label("Copy Link")
            .css_classes(["flat"])
            .sensitive(false)
            .build();
        let copy_item = gtk::Button::builder()
            .label("Copy")
            .css_classes(["flat"])
            .build();
        let paste_item = gtk::Button::builder()
            .label("Paste")
            .css_classes(["flat"])
            .build();
        let select_item = gtk::Button::builder()
            .label("Select All")
            .css_classes(["flat"])
            .build();
        for item in [
            &open_link_item,
            &copy_link_item,
            &copy_item,
            &paste_item,
            &select_item,
        ] {
            if let Some(child) = item.child() {
                child.set_halign(gtk::Align::Start);
            }
            menu_box.append(item);
        }
        {
            let terminal = terminal.clone();
            let popover = popover.clone();
            copy_item.connect_clicked(move |_| {
                terminal.copy_clipboard_format(vte4::Format::Text);
                popover.popdown();
            });
        }
        {
            let terminal = terminal.clone();
            let popover = popover.clone();
            paste_item.connect_clicked(move |_| {
                terminal.paste_clipboard();
                popover.popdown();
            });
        }
        {
            let terminal = terminal.clone();
            let popover = popover.clone();
            select_item.connect_clicked(move |_| {
                terminal.select_all();
                popover.popdown();
            });
        }
        {
            let events = self.workspace.events.clone();
            let popover = popover.clone();
            let hovered_url = hovered_url.clone();
            open_link_item.connect_clicked(move |_| {
                if let Some(url) = hovered_url.borrow().clone() {
                    events.publish(taste_core::Event::OpenUrlRequested(url));
                }
                popover.popdown();
            });
        }
        {
            let popover = popover.clone();
            let hovered_url = hovered_url.clone();
            copy_link_item.connect_clicked(move |button| {
                if let Some(url) = hovered_url.borrow().as_deref() {
                    let _ = crate::copy::whole(button, url);
                }
                popover.popdown();
            });
        }
        let right_click = gtk::GestureClick::builder().button(3).build();
        {
            let terminal = terminal.clone();
            let popover = popover.clone();
            let copy_item = copy_item.clone();
            right_click.connect_pressed(move |_, _, x, y| {
                let url = link_at(&terminal, x, y);
                open_link_item.set_sensitive(url.is_some());
                copy_link_item.set_sensitive(url.is_some());
                *hovered_url.borrow_mut() = url;
                copy_item.set_sensitive(terminal.has_selection());
                popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                popover.popup();
            });
        }
        terminal.add_controller(right_click);
        // Popovers parented to a widget must be unparented at teardown.
        terminal.connect_destroy(move |_| popover.unparent());

        let argv: Vec<&str> = std::iter::once(spec.program.as_str())
            .chain(spec.args.iter().map(String::as_str))
            .collect();

        // Inherit the session environment (an empty envv would strip PATH
        // and TERM — no colors, broken shells) and advertise truecolor.
        // `podman exec` propagates TERM from this env into the container.
        let extra_keys: Vec<&str> = extra_env.iter().map(|(k, _)| k.as_str()).collect();
        let env: Vec<String> = std::env::vars()
            .filter(|(k, _)| k != "TERM" && k != "COLORTERM" && !extra_keys.contains(&k.as_str()))
            .map(|(k, v)| format!("{k}={v}"))
            .chain([
                "TERM=xterm-256color".to_string(),
                "COLORTERM=truecolor".to_string(),
            ])
            .chain(extra_env.iter().map(|(k, v)| format!("{k}={v}")))
            .collect();
        let env_refs: Vec<&str> = env.iter().map(String::as_str).collect();

        terminal.spawn_async(
            vte4::PtyFlags::DEFAULT,
            Some(&cwd.display().to_string()),
            &argv,
            &env_refs,
            glib::SpawnFlags::DEFAULT,
            || {},
            -1,
            gtk::gio::Cancellable::NONE,
            |result| {
                if let Err(e) = result {
                    tracing::warn!("terminal spawn failed: {e}");
                }
            },
        );

        let scroller = gtk::ScrolledWindow::builder().child(&terminal).build();
        let page = self.host().append(&scroller);
        page.set_title(title);
        page.set_icon(Some(&gtk::gio::ThemedIcon::new(icon)));
        self.host().set_selected_page(&page);
        (terminal, page)
    }
}

/// Drop a destroyed environment's metadata: a name for a clone that no
/// longer exists is a second inventory disagreeing with the disk.
fn forget_in_workspace_state(root: &Path, env: &EnvironmentId) {
    let root = root.to_path_buf();
    let env = env.clone();
    crate::runtime::runtime().spawn_blocking(move || {
        if let Err(e) = taste_core::state::update(&root, |state| state.forget_environment(&env)) {
            tracing::warn!("forgetting environment {env}: {e:#}");
        }
    });
}

/// Where a container shell's podman writes its own words — its stderr,
/// kept out of the terminal.
///
/// A shell in a container is `podman exec -it`, and with a terminal the
/// container's output, stdout and stderr both, reaches podman on one
/// stream, which podman copies to ITS stdout, the terminal. Its stderr
/// carries only what podman itself says. When a stop or a rebuild takes
/// the container away under a shell, that is "Error: retrieving exec
/// session … no such container" — certain, every time, and meaning
/// nothing to anyone but podman (David, 2026-11-22: "I want these
/// extremely predictable errors to not happen"). So podman's stderr goes
/// to a file, and when the shell ends the console decides what to show:
/// nothing of it when the container went, which its own note says, and
/// all of it otherwise, since it is then the only account of a shell
/// that would not start.
#[derive(Debug, Clone)]
struct PodmanWords {
    path: PathBuf,
}

impl PodmanWords {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self {
            path: glib::user_runtime_dir()
                .join("taste-ide")
                .join(format!("shell-{}-{n}.err", std::process::id())),
        }
    }

    /// `spec` run with its stderr into the file, through `sh`, which makes
    /// the file's folder first: the redirection cannot.
    fn wrap(&self, spec: taste_core::CommandSpec) -> taste_core::CommandSpec {
        let mut args = vec![
            "-c".to_string(),
            r#"mkdir -p "${1%/*}" 2>/dev/null; f="$1"; shift; exec "$@" 2>"$f""#.to_string(),
            "taste-shell".to_string(),
            self.path.display().to_string(),
            spec.program,
        ];
        args.extend(spec.args);
        taste_core::CommandSpec {
            program: "sh".to_string(),
            args,
            ..spec
        }
    }

    /// What podman wrote, and the file gone. Blocking: file IO.
    fn take(self) -> String {
        let said = std::fs::read_to_string(&self.path).unwrap_or_default();
        let _ = std::fs::remove_file(&self.path);
        said
    }
}

/// The time now, in Unix seconds, for a running container's uptime.
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// `text` with its first letter raised, and the rest as written.
fn sentence_case(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The ref the issue store kept its queue on, read once per launch for the
/// titles of the environments made from it ([`Console::name_from_issues`]),
/// and never written or deleted: it is the user's data.
const OLD_ISSUE_QUEUE: &str = "refs/issues/queue";

/// The `title:` line of an old issue file's front matter.
fn old_issue_title(text: &str) -> Option<String> {
    let front = text.strip_prefix("---\n")?.split("\n---").next()?;
    let title = front.lines().find_map(|line| line.strip_prefix("title:"))?;
    Some(title.trim().to_string()).filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    /// An old issue file's title, from its front matter and nowhere else.
    #[test]
    fn an_old_issue_files_title_is_read_from_its_front_matter() {
        let file = "---\ntitle: Fix the build\nstate: open\n---\n\ntitle: not this\n";
        assert_eq!(
            super::old_issue_title(file).as_deref(),
            Some("Fix the build")
        );
        assert_eq!(super::old_issue_title("---\nstate: open\n---\n"), None);
        assert_eq!(super::old_issue_title("title: no front matter\n"), None);
    }

    /// A wrapped command's stderr goes to the file and its stdout to the
    /// terminal, and taking the words removes the file.
    #[test]
    fn podmans_own_words_go_to_their_file() {
        let words = PodmanWords::new();
        let spec = words.wrap(taste_core::CommandSpec::plain(
            "sh",
            vec!["-c".into(), "echo shown; echo podman said this >&2".into()],
        ));
        let out = std::process::Command::new(&spec.program)
            .args(&spec.args)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "shown\n");
        assert!(out.stderr.is_empty());
        let path = words.path.clone();
        assert_eq!(words.take(), "podman said this\n");
        assert!(!path.exists());
    }

    use super::*;

    use crate::fleet::{EnvGit, FleetRow};
    use taste_core::ConfigAuthority;

    fn row(authority: ConfigAuthority, state: SupervisorState) -> FleetRow {
        FleetRow {
            cloud: false,
            env: EnvironmentId::primary(),
            primary: true,
            name: "Personal".into(),
            named: false,
            state,
            authority,
            pending_rebuild: false,
            reinstating: None,
            config_reason: None,
            hook_failure: None,
            chat: None,
            git: Some(EnvGit {
                branch: Some("main".into()),
                unpublished: 0,
                dirty: 2,
            }),
            published: 0,
            disk: None,
            spend: fleet::Spend::default(),
            shells: 0,
        }
    }

    fn running() -> SupervisorState {
        SupervisorState::Running {
            container_id: "9f2c1a".into(),
            change: None,
        }
    }

    /// The footprint rides the tab that enumerates what it is the sum of,
    /// and only once podman has answered. It used to be a permanent figure
    /// on a header line, between the container's state and the token spend,
    /// as if the three were one sentence.
    #[test]
    fn the_footprint_rides_the_tab_it_is_the_sum_of() {
        let quiet = row(ConfigAuthority::Project, running());
        assert_eq!(
            Console::resources_tooltip(&quiet),
            "This environment's containers, volumes, and images"
        );
        let mut measured = quiet.clone();
        measured.disk = Some(taste_devcontainer::DiskUsage {
            checkout_bytes: 2 * 1024 * 1024 * 1024,
            volume_bytes: 0,
            volumes_measured: 0,
            volumes_unmeasured: 0,
        });
        assert_eq!(
            Console::resources_tooltip(&measured),
            format!(
                "This environment's containers, volumes, and images — {} on disk",
                measured.disk_text()
            )
        );
    }

    /// The mergedness sentence the review tab shows, in the two shapes
    /// worth being sure of: never published, and published but not in.
    #[test]
    fn the_review_detail_says_what_is_actually_true_of_the_branch() {
        let never = ReviewFacts {
            branch: "agents/i-0002".into(),
            target: "main".into(),
            mergedness: None,
        };
        assert!(never.detail().contains("never been published"));
        // ...and there is nothing to merge, so no Merge is offered.
        assert!(!never.mergeable());

        let ahead = ReviewFacts {
            mergedness: Some(taste_git::Mergedness {
                branch: "agents/i-0002".into(),
                checked: None,
                ahead: 6,
                behind: 0,
                merged: false,
                note: None,
            }),
            ..never.clone()
        };
        assert_eq!(ahead.detail(), "agents/i-0002 → main · 6 commits ahead");
        assert!(ahead.mergeable());
        assert_eq!(ahead.why_not_mergeable(), None);

        // Behind the target: reviewable to read, but not mergeable, because
        // the review merge is fast-forward only — and the row says which
        // number is in the way and what fixes it.
        let behind = ReviewFacts {
            mergedness: Some(taste_git::Mergedness {
                branch: "agents/i-0002".into(),
                checked: None,
                ahead: 6,
                behind: 2,
                merged: false,
                note: None,
            }),
            ..never.clone()
        };
        assert_eq!(
            behind.detail(),
            "agents/i-0002 → main · 6 commits ahead · 2 behind — not a fast-forward"
        );
        assert!(!behind.mergeable());
        let why = behind.why_not_mergeable().unwrap();
        assert!(why.contains("2 commits behind main"), "{why}");
        assert!(why.contains("rebase onto main"), "{why}");

        let merged = ReviewFacts {
            mergedness: Some(taste_git::Mergedness {
                branch: "agents/i-0002".into(),
                checked: None,
                ahead: 0,
                behind: 0,
                merged: true,
                note: None,
            }),
            ..never
        };
        assert_eq!(merged.detail(), "agents/i-0002 → main · already in main");
        // Work already in the target has nothing to merge, and a button
        // that would do nothing is worse than no button.
        assert!(!merged.mergeable());
    }
}
