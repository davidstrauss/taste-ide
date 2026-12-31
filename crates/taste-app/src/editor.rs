//! Center pane: tabbed GtkSourceView editors.
//!
//! One buffer per open file, held in tabs — switching files never discards
//! anything, and closing a dirty tab asks first. Each page carries its own
//! .editorconfig policies and markdown mode. External changes (agents,
//! container builds) reload clean buffers in place; dirty buffers are
//! flagged, never clobbered.
//!
//! **Each environment owns its tab set.** ENVIRONMENTS.md → "Watching an
//! environment": the environment panel is the app's single top-level
//! control, so the editor shows the selected environment's files and only
//! those. Switching stows the tabs on screen and brings back the ones that
//! environment had — the same widgets, so scroll positions and unsaved
//! buffers come back because they were never taken apart. Which set a tab
//! belongs to is decided by whose checkout the file is in
//! ([`taste_core::policy::in_environment_checkout`]), never by what was on
//! screen when it was opened, which is also how a save of another
//! environment's file goes to that environment's checkout, under its own
//! rules (`persist_page`).
//!
//! **At the consolidated rung this strip is the window's only one.** The
//! chat pane's three views and the console's tabs are grafted onto its end
//! (`graft`, `graft_pages`), because the principle everywhere is that every
//! leaf view is a first-class tab in its region's one strip and down there
//! is one region. They are guests, and a pane's tab is **pinned**: that is
//! the one rendering `AdwTabBar` has for icon-alone-and-unclosable, which
//! is what a pane's tab is everywhere else in this window. Pinned pages
//! lead the strip in a section of their own, so what `tabfamily` arranges
//! is the run underneath — the user's files, then the console's terminals,
//! which are guests that stay closable and keep a short title. See
//! `tabfamily`, and ENVIRONMENTS.md → the responsive ladder.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use sourceview5::prelude::*;

use crate::tabfamily::Family;

struct EditorPage {
    page: adw::TabPage,
    view: sourceview5::View,
    buffer: sourceview5::Buffer,
    /// Save-time .editorconfig policies for this file.
    trim_trailing_ws: Cell<bool>,
    final_newline: Cell<bool>,
    /// Line endings detected at load (true = CRLF); buffers are always LF
    /// internally and saves restore this unless .editorconfig overrides.
    crlf: Cell<bool>,
    /// .editorconfig end_of_line override (Some(true) = CRLF, Some(false)
    /// = LF, None = preserve what the file had).
    eol_override: Cell<Option<bool>>,
    /// UTF-8 BOM present at load (or demanded by charset = utf-8-bom).
    bom: Cell<bool>,
    /// The encoding the file is stored in, when its project names one
    /// other than UTF-8 (`textfile::read_text`).
    encoding: Cell<Option<&'static textfile::Encoding>>,
    /// Markdown raw-source mode (false = WYSIWYG) for this page.
    raw_source: Cell<bool>,
    /// Performance guard: very long lines (minified files, data blobs) make
    /// syntax regexes and per-keystroke restyling pathological, so such
    /// files render as plain text.
    plain: Cell<bool>,
    /// Pending AI ghost-text suggestion (offset where it starts, text).
    suggestion: RefCell<Option<(i32, String)>>,
    /// A markdown restyle is scheduled (typing-burst coalescing).
    restyle_queued: Cell<bool>,
    /// The native minimap (GtkSourceMap), hidden for plain-guard files.
    map: sourceview5::Map,
    /// Changes view (HEAD ↔ buffer, removals visible) instead of the
    /// editable buffer.
    changes_view: Cell<bool>,
    stack: gtk::Stack,
    /// The changes face's content, rebuilt on each refresh.
    changes_holder: gtk::Box,
    /// A notebook's rendered face (rebuilt on refresh).
    preview_holder: gtk::Box,
    /// A Markdown document's preview: one read-only text.
    doc: Rc<crate::doc_text::DocView>,
    /// Which rebuild of the preview is the latest: one overtaken by a newer
    /// edit before it was whole is dropped rather than shown late.
    preview_generation: Rc<Cell<u64>>,
    /// An SVG's preview: the picture the confined helper drew, with its
    /// zoom, made the first time it is shown.
    svg: RefCell<Option<Rc<crate::viewer::ZoomImage>>>,
    /// Which drawing of the SVG is the latest.
    svg_generation: Rc<Cell<u64>>,
    /// An HTML file's preview: the page in a WebKit view, made the first
    /// time it is shown (`crate::html_view`).
    html: RefCell<Option<Rc<crate::html_view::HtmlPreview>>>,
    /// Revealed when the file changed on disk UNDER unsaved edits.
    conflict_bar: crate::viewer::ChangedBar,
    /// Hash of the bytes the last save wrote: the watcher echoes our own
    /// writes back as FilesChanged, and matching content here (not buffer
    /// cleanliness — the user may have typed since) is what tells an echo
    /// from a real external change.
    saved_hash: Cell<Option<u64>>,
    /// How many times this page has been saved. A read of the disk that a
    /// save overtook is of the file as it was before that save, and judged
    /// against the new [`Self::saved_hash`] it reads as somebody else's
    /// change: the page reloaded its own older text, and the next save
    /// wrote that over the file (`Editor::on_file_changed`).
    saves: Cell<u64>,
    /// Saves of this page written but not yet answered: a write runs off
    /// the main thread ([`Editor::persist_page_as`]), and until it answers
    /// [`Self::saved_hash`] is the hash of the save before it, so a read of
    /// the disk then would take the page's own write for somebody else's.
    saving: Cell<u32>,
    /// A read of the disk came back while a save was out, and was put off
    /// until the save answers ([`Editor::on_file_changed`]).
    recheck: Cell<bool>,
    /// Changes to the buffer, counted: a save marks the buffer clean only
    /// if nothing was typed into it while the save was out.
    edits: Cell<u64>,
    /// A warning icon (conflict, failed save) occupies the tab's indicator
    /// slot, which the git dirty-dot also uses; this flag keeps the two
    /// from clobbering each other.
    warned: Cell<bool>,
    /// The scroller this page's view lives in, so a stow can record where
    /// the reader was and a restore can put them back.
    scroller: gtk::ScrolledWindow,
    /// The environment this file belongs to, when it is not the user's own
    /// checkout — a file opened from a watched environment.
    ///
    /// Set once, at open, and never cleared: a tab opened while watching
    /// `calm-1` is still `calm-1`'s file after the user has returned to
    /// their own checkout, and it stays read-only there. Watching is
    /// looking; editing under a running agent would race it.
    foreign_env: Option<taste_core::environment::EnvironmentId>,
    /// The checkout this file lives in — its own environment's, which for
    /// almost every file is the workspace itself. Writes are bounded by
    /// THIS root, not by the window's.
    origin_root: PathBuf,
    /// How this file's bytes are reached: this host's filesystem, or the
    /// service of the VM its checkout is in.
    files: Files,
    /// Set when this tab is a REVIEW of a branch rather than a file on
    /// disk: the two sides come out of the object database, and there is
    /// nothing here to save, reload or edit.
    review: Option<ReviewSource>,
    /// A review tab's judgment row: the mergedness sentence, and the two
    /// buttons that settle it. `None` on every other kind of tab.
    judgment: Option<Judgment>,
    /// A notebook's session — its kernel and its drawing — made the first
    /// time its notebook face is drawn (`crate::notebook`).
    notebook: RefCell<Option<Rc<crate::notebook::Session>>>,
    /// Where a page's own bars go, over all of its faces and their maps,
    /// under the changed-on-disk bar: a notebook's kernel bar.
    notice: gtk::Box,
}

/// The widgets a review tab's judgment row is made of, so a fresh answer
/// from the git pass can be applied without rebuilding the tab under the
/// reader.
struct Judgment {
    detail: gtk::Label,
    merge: gtk::Button,
}

/// What a review tab is looking at: one file, on one branch of record,
/// against the branch it would be merged into.
///
/// A review tab is not a view of the working tree and must never become
/// one. That is the whole bug this exists to fix: the changed-files list
/// was correct about which files the agent touched, and clicking one
/// showed the *reviewer's* uncommitted edits to that path.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReviewSource {
    /// The branch under review, e.g. `agents/wry-4`.
    branch: String,
    /// What it is read against, e.g. `main`.
    target: String,
    /// Repository-relative path, as the review list named it.
    rel: PathBuf,
    /// The checkout whose object database holds both sides — the user's
    /// own, which is where published branches land.
    root: PathBuf,
}

impl ReviewSource {
    /// What the tab says it is comparing.
    fn comparison(&self) -> String {
        format!("{} vs {}", self.branch, self.target)
    }
}

/// The key a review tab lives under.
///
/// Deliberately outside the filesystem's namespace: a review tab is not a
/// file on disk, so it must not collide with the ordinary tab for the same
/// path — a user reviewing `main.rs` on a branch may well have their own
/// `main.rs` open beside it — and nothing that walks open files may mistake
/// it for something to read, save or reload. Keying on the branch too means
/// two branches' versions of one file are two tabs, which is what they are.
fn review_key(branch: &str, rel: &Path) -> PathBuf {
    PathBuf::from(format!("review:{branch}")).join(rel)
}

/// A tab that is a surface rather than a file: a log or a port (David,
/// 2026-09-06 — logs and ports are listed in the file tree and open in
/// the editor's strip like files do). Keyed outside the filesystem's
/// namespace for the same reason review tabs are: nothing that walks open
/// files may take one for something to read, save, or reload — and a
/// surface has no working tree, no dirty state and nothing to publish as
/// an open file. It does take part in the per-environment tab sets: an
/// environment's log is that environment's, and stows and returns with
/// its files.
struct SurfaceEntry {
    tab: adw::TabPage,
    env: taste_core::environment::EnvironmentId,
    kind: SurfaceKind,
}

enum SurfaceKind {
    Log(Rc<crate::logview::LogPage>, crate::logview::LogKind),
    /// The environment's startup (startup.rs): pinned first and held
    /// current while a start runs, since nothing else in the strip can be
    /// acted on before at least the safe-mode container is up.
    Startup(Rc<crate::startup::StartupPage>),
    Port(Rc<crate::portview::PortPage>),
    /// Something a chat step showed in brief, whole: a prompt, a response,
    /// a command with its output, an edit (chatdoc.rs) — and the step's
    /// own key for it, so the transcript can light the step while the tab
    /// is in front.
    Doc(Rc<crate::chatdoc::DocPage>, String),
    /// A task's output (tasks.rs), by its name: a log of its own, read as
    /// the Logs are.
    Task(Rc<crate::logview::LogPage>, String),
    /// A file shown rather than edited — an image, a PDF, audio or video
    /// (viewer.rs) — keyed by its path like a text tab.
    View(Rc<crate::viewer::ViewerPage>),
}

/// What the editor's selected tab is, for the flank to mirror (David,
/// 2026-09-06: "When a tab is focused in the editor panel, the item on
/// the left panel (file, log, or port) should be selected if one
/// corresponds"). `Other` is a tab with no row anywhere — a grafted chat
/// face, a terminal, a review — and clears the selection rather than
/// leaving a stale one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Focused {
    File(PathBuf),
    Log(
        taste_core::environment::EnvironmentId,
        crate::logview::LogKind,
    ),
    Port(taste_core::environment::EnvironmentId, u16),
    /// A chat step's document (chatdoc.rs): the environment whose chat
    /// opened it, and the step's key for it.
    Doc(taste_core::environment::EnvironmentId, String),
    /// A task's output: the environment it ran in, and the task.
    Task(taste_core::environment::EnvironmentId, String),
    Other,
}

/// The startup page's tab glyph and its key among the surfaces.
const STARTUP_ICON: &str = "emblem-synchronizing-symbolic";
/// A build's tab is the Environment Build log's hammer, standing still over
/// a line along the bottom of its 16 pixels: a pinned tab has room for one
/// glyph, and GTK's spinner there said only that something was loading
/// (David, 2026-12-21: "Too subtle and generic. It should show some sort of
/// build/construction icon and a sign it's working"). The hammer itself once
/// swung, with sparks (David, 2026-12-31: "a bit cheesy"); the line is what
/// moves now, and it says something. It fills a pixel at a time as the build
/// nears the last one's time, `taste-build-fill-N-symbolic` for N of
/// [`BUILD_FILL`], full once built; where nothing says how far, a short
/// stretch of it glides across and back, `taste-build-glide-N-symbolic`.
const BUILD_FILL: usize = 14;
/// The glide's positions, a pixel apart.
const BUILD_GLIDE: usize = 11;
/// How often a build's tab is looked at, and so the glide's pace: across in
/// a little over a second.
const BUILD_TICK: std::time::Duration = std::time::Duration::from_millis(110);

/// `widget` out of the tab it was last in, closed but not gone yet: a tab
/// page keeps its child for as long as anything holds the page — its closing
/// animation does — and a child that has a parent cannot be appended again,
/// which was a crash where a start closed while busy failed at once.
fn release_from_closed_tab(widget: &impl IsA<gtk::Widget>) {
    if let Some(bin) = widget.as_ref().parent().and_downcast::<adw::Bin>() {
        bin.set_child(gtk::Widget::NONE);
    }
}

/// The icon a build's tab wears, `tick` counting [`BUILD_TICK`]s; held still
/// where the desktop asks for no animation.
fn build_icon(glyph: crate::startup::BuildGlyph, tick: usize, animate: bool) -> String {
    use crate::startup::BuildGlyph;
    match glyph {
        // Never empty, and never full before it is built.
        BuildGlyph::Timed(fraction) => {
            let filled = (fraction * BUILD_FILL as f64) as usize;
            format!(
                "taste-build-fill-{}-symbolic",
                filled.clamp(1, BUILD_FILL - 1)
            )
        }
        BuildGlyph::Built => format!("taste-build-fill-{BUILD_FILL}-symbolic"),
        BuildGlyph::Untimed => {
            let last = BUILD_GLIDE - 1;
            let at = if animate { tick % (2 * last) } else { last / 2 };
            format!("taste-build-glide-{}-symbolic", at.min(2 * last - at))
        }
    }
}

/// One view mode of the selected tab, as the view bar offers it.
struct ViewMode {
    label: String,
    icon: &'static str,
    current: bool,
    act: Rc<dyn Fn()>,
}

/// A rendered document's two faces in the view bar: the preview wears
/// what a Markdown file's Preview wears, and the Markdown itself the plain
/// text glyph rather than Edit's pencil, since a document is read-only.
const DOC_PREVIEW_ICON: &str = "x-office-document-symbolic";
const DOC_SOURCE_ICON: &str = "text-x-generic-symbolic";
const STARTUP_KEY: &str = "startup:primary";

/// Whether a start's tab is busy: its spinner up. A failed start is not,
/// though a fallback may run on under it.
fn startup_busy(page: &crate::startup::StartupPage) -> bool {
    page.underway() && (!page.settled() || page.beside_running()) && !page.failed()
}

/// A move's startup page offered as a tab beside the others
/// (`Editor::offer_startup`), by environment.
fn offered_startup_key(env: &taste_core::environment::EnvironmentId) -> PathBuf {
    PathBuf::from(format!("startup-offered:{env}"))
}

/// `log:<env>/<kind>` — one tab per environment per log; the IDE's own log
/// is one for the window and keys under `log:ide`.
fn log_key(env: &taste_core::environment::EnvironmentId, kind: crate::logview::LogKind) -> PathBuf {
    if kind.per_environment() {
        PathBuf::from(format!("log:{env}")).join(kind.slug())
    } else {
        PathBuf::from(format!("log:{}", kind.slug()))
    }
}

/// `task:<env>/<name>` — one tab per environment per task.
fn task_key(env: &taste_core::environment::EnvironmentId, name: &str) -> PathBuf {
    PathBuf::from(format!("task:{env}")).join(name)
}

/// `port:<env>/<port>` — one tab per environment per forwarded port.
fn port_key(env: &taste_core::environment::EnvironmentId, port: u16) -> PathBuf {
    PathBuf::from(format!("port:{env}")).join(port.to_string())
}

/// What the empty page says with no files open.
const NO_FILES_TITLE: &str = "No Files Open";
const NO_FILES_DESCRIPTION: &str = "Open a file from the sidebar, or ask the agent.";

/// The empty page's call to action for an environment that is not running
/// ([`Editor::set_call_to_action`]): what it says, its play's label and
/// tooltip, and what the play does.
pub struct CallToAction {
    pub title: String,
    pub description: String,
    pub label: String,
    pub tooltip: String,
    pub act: Rc<dyn Fn()>,
}

/// A tab bar for `view`, made once for it and never given another view
/// (see `Editor::tab_bar`). Natural-width tabs: sized by their title, so
/// opening another file never resizes the existing tabs. Reordering is
/// TabBar's built-in drag behavior.
fn tab_bar_for(view: &adw::TabView) -> adw::TabBar {
    adw::TabBar::builder()
        .view(view)
        .autohide(false)
        .hexpand(true)
        .expand_tabs(false)
        // The selected tab wears the blue the row that opened it wears
        // (main.rs, "the blue").
        .css_classes(["editor-strip"])
        .build()
}

/// Which environment's tab set a file belongs in.
///
/// The predicate is the file's own checkout, so a tab lands in the right
/// set whoever opened it and whatever the panes were aimed at — the same
/// fact that makes it read-only.
pub fn tab_set_of(
    path: &Path,
    checkouts: &[(taste_core::environment::EnvironmentId, PathBuf)],
) -> taste_core::environment::EnvironmentId {
    // One resolution of the file against every checkout, rather than one
    // per checkout: `checkout_containing` is `in_environment_checkout`
    // asked of many roots at once, and the difference is a filesystem
    // round trip per environment on every open.
    let foreign: Vec<&Path> = checkouts
        .iter()
        .filter(|(env, _)| !env.is_primary())
        .map(|(_, root)| root.as_path())
        .collect();
    match taste_core::policy::checkout_containing(path, foreign) {
        Some(root) => checkouts
            .iter()
            .find(|(_, candidate)| candidate.as_path() == root)
            .map(|(env, _)| env.clone())
            .unwrap_or_else(taste_core::environment::EnvironmentId::primary),
        None => taste_core::environment::EnvironmentId::primary(),
    }
}

/// Which environment owns a file, and the checkout it lives in.
type FileOwner = (taste_core::environment::EnvironmentId, PathBuf);

/// What an open resolved *before* it reached the main thread.
///
/// Both halves cost filesystem IO — resolving the file against every
/// environment's checkout, and walking the ancestors for `.editorconfig` —
/// and the open path has an off-thread step already (it is reading the
/// file). Carrying the answers in with the bytes is what keeps `create_page`
/// free of both. The cold paths (a ghost file, a review tab) have no such
/// step and pass `None`, which means "work it out here".
struct Prepared {
    owner: Option<FileOwner>,
    config: taste_core::textfile::EditorConfig,
    /// The encoding the file was read in, when not UTF-8.
    encoding: Option<&'static textfile::Encoding>,
}

/// The registry as the resolver needs it: either the probe's fabricated
/// answer, which needs no resolving at all, or every live checkout.
enum Checkouts {
    Probe(FileOwner),
    Real(Vec<FileOwner>),
}

/// Which checkout in `checkouts` holds `path`, resolved against the real
/// filesystem. The primary's own files answer `None` — they are not
/// foreign, they are the user's.
///
/// **Does filesystem IO.** Free of `self` so it can run off the main
/// thread; see [`Editor::checkouts`].
fn owner_among(path: &Path, checkouts: &[FileOwner]) -> Option<FileOwner> {
    let env = tab_set_of(path, checkouts);
    if env.is_primary() {
        return None;
    }
    checkouts.iter().find(|(id, _)| *id == env).cloned()
}

/// How `path`'s bytes are reached: the files of the checkout whose root
/// is its longest prefix, and this host's when it is in none — a path the
/// user dropped in from anywhere. Lexical, like the roots it is given.
fn files_among(path: &Path, access: &[(PathBuf, Files)]) -> Files {
    access
        .iter()
        .filter(|(root, _)| path.starts_with(root))
        .max_by_key(|(root, _)| root.as_os_str().len())
        .map(|(_, files)| files.clone())
        .unwrap_or(Files::Local)
}

/// The working tree `root` is, reached through `files`: the host's `git`
/// through `taste_git` on this host, `git` beside the files in a VM.
fn worktree_at(root: &Path, files: &Files) -> Worktree {
    if files.is_local() {
        Worktree::Local(root.to_path_buf())
    } else {
        Worktree::Remote {
            files: files.clone(),
            path: root.to_path_buf(),
            after_ref_change: None,
            sandbox: None,
        }
    }
}

/// How the editor asks the window to move the one selection.
type OpenEnvironmentHook = Rc<dyn Fn(taste_core::environment::EnvironmentId)>;

/// Who answers for a grafted tab the user tried to close — the pane that
/// handed it over, which is the only thing that knows what closing it
/// means.
type CloseGraftedHook = Rc<dyn Fn(&adw::TabView, &adw::TabPage) -> glib::Propagation>;

/// One view another pane is handing over, to become a tab in the one strip.
///
/// **Icon only in the strip.** A grafted tab is a pane, and a pane is known
/// by its glyph everywhere else in this window — the chat's own three
/// toggles at full width and the console's fixtures in its own strip
/// are both icon-only, so a grafted `[💬 Chat ×]` was the one place the
/// same three views wore a label. The title and the tooltip stay: the
/// title is what `AdwTabOverview` and the strip's own menu list the page
/// by, and the tooltip is the sentence.
///
/// Getting there is `AdwTabView`'s pin, not a shorter string.
/// `AdwTabBox` allocates every unpinned tab the SAME width — measured at
/// the consolidated rung: nine tabs, 126px each, titles from "Chat" to
/// "primary · cargo test --workspace" — so a page with an empty title is
/// not a narrow tab, it is a 126px tab with nothing in the middle. Pinned
/// pages are the icon-only rendering libadwaita has, and they are also the
/// only pages `AdwTabBar` draws no close button on, which is the second
/// half of what these tabs need: a pane the user can accidentally close is
/// a pane they have to know how to get back.
pub struct GraftedTab {
    pub widget: gtk::Widget,
    pub title: String,
    pub icon: String,
    pub tooltip: String,
}

const MAX_HIGHLIGHT_FILE_BYTES: usize = 8 * 1024 * 1024;
const MAX_HIGHLIGHT_LINE_BYTES: usize = 4096;
const MAX_SELECTION_CAPTURE_CHARS: usize = 8192;
/// WYSIWYG re-parses the whole document on (coalesced) edits; measured at
/// ~100ms/512KiB in debug builds, so cap it — larger markdown opens as raw
/// source with incremental syntax highlighting instead.
const MAX_WYSIWYG_CHARS: i32 = 256 * 1024;

/// Uncommitted-change dot in the tab's indicator slot (the icon slot
/// holds the file-type icon).
fn set_dirty_dot(tab: &adw::TabPage, dirty: bool) {
    // Idempotent: resetting the same indicator forces TabBar redraws.
    if tab.indicator_icon().is_some() == dirty {
        return;
    }
    if dirty {
        tab.set_indicator_icon(Some(&gtk::gio::ThemedIcon::new("media-record-symbolic")));
        // Activatable, or libadwaita shows no tooltip for it at all, and
        // the dot was a mark nobody could ask about (David, 2026-10-05:
        // "What does this black dot mean?"). A click shows the changes.
        tab.set_indicator_activatable(true);
        tab.set_indicator_tooltip("Uncommitted changes — click to see them");
    } else {
        tab.set_indicator_icon(gtk::gio::Icon::NONE);
    }
}

/// Where a text view is scrolled, held across a reload: the line at the top
/// of the view and how far into it, or — the view at its end, as it is when
/// following a log someone is writing — the end (David, 2026-10-05: "I'd
/// like to hold the scroll position (as much as possible) on reload,
/// especially for auto-reload of changed files").
#[derive(Clone, Copy)]
struct ScrollHold {
    line: i32,
    into: f64,
    at_end: bool,
}

fn hold_scroll(view: &sourceview5::View, scroller: &gtk::ScrolledWindow) -> ScrollHold {
    let adjustment = scroller.vadjustment();
    let at_end = adjustment.upper() > adjustment.page_size()
        && adjustment.value() + adjustment.page_size() >= adjustment.upper() - 2.0;
    let top = view.visible_rect().y();
    let (iter, line_top) = view.line_at_y(top);
    ScrollHold {
        line: iter.line(),
        into: f64::from(top - line_top),
        at_end,
    }
}

/// Put the view back where [`hold_scroll`] found it, once the new text is
/// laid out: the same line at the top, as far as it still exists, or the
/// end. Replacing the text scrolls the view to wherever the empty buffer
/// in between left it, which is the top.
fn restore_scroll(view: &sourceview5::View, scroller: &gtk::ScrolledWindow, held: ScrollHold) {
    let view = view.clone();
    let scroller = scroller.clone();
    glib::idle_add_local_once(move || {
        let adjustment = scroller.vadjustment();
        let last = adjustment.upper() - adjustment.page_size();
        if held.at_end {
            adjustment.set_value(last.max(adjustment.lower()));
            return;
        }
        let buffer = view.buffer();
        let iter = buffer
            .iter_at_line(held.line)
            .unwrap_or_else(|| buffer.end_iter());
        let (y, _) = view.line_yrange(&iter);
        adjustment.set_value(
            (f64::from(y) + held.into).clamp(adjustment.lower(), last.max(adjustment.lower())),
        );
    });
}

/// Make `buffer`, which holds `old`, hold `new` by changing only the lines
/// that differ, as one user action: one step of the undo history, and
/// every mark — the cursor, a selection, a bookmark — left with the text
/// around it rather than thrown to wherever a wholesale `set_text` leaves
/// it. The ranges are applied last first, so each one's line numbers are
/// still the old text's when it is reached.
fn apply_minimal(buffer: &sourceview5::Buffer, old: &str, new: &str) {
    if old == new {
        return;
    }
    let diff = similar::TextDiff::from_lines(old, new);
    let fresh = diff.new_lookup();
    let line_start = |line: usize| -> gtk::TextIter {
        i32::try_from(line)
            .ok()
            .filter(|&l| l < buffer.line_count())
            .and_then(|l| buffer.iter_at_line(l))
            .unwrap_or_else(|| buffer.end_iter())
    };
    buffer.begin_user_action();
    for op in diff.ops().iter().rev() {
        let (tag, was, now) = op.as_tag_tuple();
        if tag == similar::DiffTag::Equal {
            continue;
        }
        let mut start = line_start(was.start);
        let mut end = line_start(was.end);
        buffer.delete(&mut start, &mut end);
        let text: String = now.clone().map(|line| &fresh[line]).collect();
        buffer.insert(&mut start, &text);
    }
    buffer.end_user_action();
}

/// `view:<path>` — the surface key a viewer tab is filed under: its path,
/// in a namespace no other surface's key is in.
fn viewer_key(path: &Path) -> PathBuf {
    PathBuf::from(format!("view:{}", path.display()))
}

/// The file-type icon GNOME associates with this file name.
pub(crate) fn file_type_icon(path: &Path) -> gtk::gio::Icon {
    // The set's icon for the name (`file_icons`), in colour; the desktop's
    // symbolic one for its content type while the set is not loaded yet.
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let dark = adw::StyleManager::default().is_dark();
    if let Some(icon) = crate::file_icons::icon_name(name, crate::file_icons::Kind::File, dark) {
        return gtk::gio::ThemedIcon::new(&icon).upcast();
    }
    let (content_type, _) = gtk::gio::functions::content_type_guess(Some(path), None::<&[u8]>);
    gtk::gio::functions::content_type_get_symbolic_icon(&content_type)
}

/// Whether a file is safe to highlight (and, for markdown, to restyle per
/// keystroke) without pathological layout/regex costs.
///
/// A notebook is held to the size alone: its long lines are its pictures,
/// each one JSON string of base64, which the IDE's notebook grammar
/// (`ipynb.lang`) crosses in a single match where a minified program's
/// would backtrack (David, 2026-10-11: "Ensure .ipynb has syntax
/// highlighting"; `perf_notebook_json_highlight`).
fn highlighting_ok(path: &Path, content: &str) -> bool {
    content.len() <= MAX_HIGHLIGHT_FILE_BYTES
        && (is_notebook(path)
            || content
                .split('\n')
                .all(|line| line.len() <= MAX_HIGHLIGHT_LINE_BYTES))
}

/// The language a file is highlighted as: GtkSourceView's guess, which for
/// a notebook is the IDE's own `ipynb`, else the extension's alias
/// (`crate::languages`).
fn source_language(path: &Path) -> Option<sourceview5::Language> {
    crate::languages::guess(path)
}

use crate::hover::FullTextOnHover;
use taste_core::files::Files;
use taste_core::textfile::{self, content_hash, normalize_load, FileFormat};
use taste_devcontainer::worktree::DiffDisplay;
use taste_devcontainer::Worktree;

/// A file the agent is writing that the user has NOT opened, for the length
/// of one write: text and the format to write it back with — no widgets, no
/// realized view, no display. It is loaded from the disk, edited, and saved
/// in one call and then dropped, never kept: the agent's shell writes the
/// same files, so a copy kept from an earlier call would answer the next
/// read with what was there before a script rewrote it.
struct HeadlessBuffer {
    text: String,
    format: FileFormat,
}

/// A write of the editor's, answered when it has landed or failed.
pub type Saving<T> = std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, String>>>>;

type LaneJob = Box<dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>>;

/// The editor's writes of files, one at a time, in the order they were
/// asked for. Each does its IO off the main thread — a file in a VM is a
/// round trip over ssh, and the window once waited on every save and every
/// agent edit — and that alone would let two writes of one file land in
/// either order, or an agent's edit read the file between another's load
/// and write. A job is queued when it is asked for, synchronously, so the
/// order is the order of the calls.
struct WriteLane(async_channel::Sender<LaneJob>);

impl WriteLane {
    fn new() -> Self {
        let (jobs, queue) = async_channel::unbounded::<LaneJob>();
        glib::spawn_future_local(async move {
            while let Ok(job) = queue.recv().await {
                job().await;
            }
        });
        Self(jobs)
    }

    /// Queue `job`, run when every write asked for before it has answered.
    fn run<T: 'static>(
        &self,
        job: impl FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, String>>>>
            + 'static,
    ) -> Saving<T> {
        let (done, answer) = async_channel::bounded(1);
        let queued = self
            .0
            .try_send(Box::new(move || {
                Box::pin(async move {
                    let _ = done.send(job().await).await;
                })
            }))
            .is_ok();
        Box::pin(async move {
            if !queued {
                return Err("the editor has closed".to_string());
            }
            answer
                .recv()
                .await
                .unwrap_or_else(|_| Err("the write did not run".to_string()))
        })
    }
}

impl EditorPage {
    fn file_format(&self) -> FileFormat {
        FileFormat {
            crlf: self.crlf.get(),
            bom: self.bom.get(),
            trim_trailing_ws: self.trim_trailing_ws.get(),
            final_newline: self.final_newline.get(),
            eol_override: self.eol_override.get(),
            encoding: self.encoding.get(),
        }
    }

    fn set_file_format(&self, format: &FileFormat) {
        self.crlf.set(format.crlf);
        self.bom.set(format.bom);
        self.trim_trailing_ws.set(format.trim_trailing_ws);
        self.final_newline.set(format.final_newline);
        self.eol_override.set(format.eol_override);
        self.encoding.set(format.encoding);
    }
}

pub struct Editor {
    pub widget: gtk::Box,
    /// The tab bar on screen: the aimed environment's view's own
    /// ([`Editor::tab_bar`]). Every view has a bar of its own, and a switch
    /// shows another bar rather than handing one bar another view:
    /// `AdwTabBar::set_view` frees its records of the old view's tabs while
    /// a tab's close animation still runs, and the animation's end touched
    /// one freed — a segfault, switching environments while the startup tab
    /// closed (2026-10-24).
    tab_bar: RefCell<adw::TabBar>,
    bars: RefCell<HashMap<taste_core::environment::EnvironmentId, adw::TabBar>>,
    bar_stack: gtk::Stack,
    workspace: taste_core::Workspace,
    /// The results listing at the pane's foot (results.rs), for content
    /// hits, definitions and commits — the pane whose content they are in.
    results: Rc<crate::results::ResultsPanel>,
    /// The tab view on screen: the aimed environment's ([`Editor::tabs`]).
    tabs: RefCell<adw::TabView>,
    /// Every environment's own tab view. A switch shows another one rather
    /// than moving every tab out of one view and the next set in: libadwaita
    /// animates each tab that leaves or joins a strip, and a dozen of them
    /// at once, twice, was the strip flickering on every switch
    /// (2026-10-24). A file's tab is made in its owner's view, so one that
    /// finishes opening after the panes moved lands where it belongs
    /// without moving them back.
    views: RefCell<HashMap<taste_core::environment::EnvironmentId, adw::TabView>>,
    /// The page shown when the view on screen holds nothing, and the call
    /// to action it carries when the aimed environment is not running.
    empty_page: adw::StatusPage,
    empty_action: gtk::Button,
    empty_action_label: adw::ButtonContent,
    on_empty_action: RefCell<Option<Rc<dyn Fn()>>>,
    /// Where the views are shown, beside the empty page. Homogeneous, as
    /// a stack is by default, so the strip is as wide as the widest
    /// environment's tabs need whichever is on screen: when only the one
    /// on screen was measured, a switch moved the window's responsive
    /// thresholds with it (960 and 993 px, by the log), and a window
    /// between the two changed layout on every switch (2026-10-24).
    view_stack: gtk::Stack,
    /// Where each file was scrolled to when its view went off screen: a
    /// widget that spends time unmapped is allowed to forget.
    scrolls: RefCell<HashMap<PathBuf, f64>>,
    /// Told when another view comes on screen: the console, whose pages
    /// ride in it at the consolidated rung, has to follow.
    on_view_changed: RefCell<Option<Rc<dyn Fn(&adw::TabView)>>>,
    /// The selected tab's own controls at the tab bar's end: a PDF's or an
    /// image's zoom ([`Editor::show_view_modes`]).
    view_tools: gtk::Box,
    /// Its view modes, as toggles after them.
    view_modes: gtk::Box,
    /// The face the last rendered document was switched to: a response
    /// opened after the reader chose its Markdown opens on its Markdown.
    doc_source: Cell<bool>,
    pages: RefCell<HashMap<PathBuf, Rc<EditorPage>>>,
    /// The modes a restart's tabs were left in, taken as each one opens
    /// (`Editor::restore_modes`).
    restore_modes: RefCell<HashMap<PathBuf, taste_core::ide_state::TabMode>>,
    /// Tabs the last session had open that the folder does not hold —
    /// files the mirror never carries, the ignored ones, which exist only
    /// in Personal's checkout in the VM — by their path in the checkout,
    /// with the one that was in front: opened when the checkout arrives
    /// ([`Self::relocate_checkout`]), where they are.
    awaiting: RefCell<(Vec<PathBuf>, Option<PathBuf>)>,
    /// The tabs that are not files: logs and ports (see [`SurfaceEntry`]).
    surfaces: RefCell<HashMap<PathBuf, Rc<SurfaceEntry>>>,
    /// The offered startup tabs whose build is being drawn
    /// ([`Self::draw_build`]), so a second offer does not start another
    /// timer.
    drawn_builds: RefCell<std::collections::HashSet<PathBuf>>,
    /// Each open task tab's Prompt Agent, by the tab's key, for a run's
    /// state to show or hide (`set_task_failed`).
    task_prompts: RefCell<HashMap<PathBuf, gtk::Button>>,
    /// What a task tab's Prompt Agent does (`set_on_prompt_task`).
    #[allow(clippy::type_complexity)]
    on_prompt_task: RefCell<Option<Rc<dyn Fn(taste_core::environment::EnvironmentId, String)>>>,
    /// Where a notebook's Prompt Agent goes (`set_on_prompt_agent`).
    #[allow(clippy::type_complexity)]
    on_prompt_agent: RefCell<
        Option<
            Rc<dyn Fn(taste_core::environment::EnvironmentId, String, Option<(String, String)>)>,
        >,
    >,
    /// The startup page's tab while a start is offered (`show_startup`).
    startup_tab: RefCell<Option<adw::TabPage>>,
    /// The user closed the start's tab while the start went on: it is not
    /// offered again until the start fails or another begins
    /// (`hide_startup`).
    startup_closed: Cell<bool>,
    /// A start held out of the strip while the last session's tabs reopen
    /// (`hold_startup`): `Some` while held, holding the page asked for
    /// meanwhile, if any.
    startup_held: RefCell<Option<Option<Rc<crate::startup::StartupPage>>>>,
    /// Guards toggle updates driven by page switches from re-triggering.
    /// Edit ↔ changes-view toggle for the selected tab.
    /// Latest git states of uncommitted files (absolute paths), for the
    /// tabs' dirty dots.
    git_dirty: RefCell<HashMap<PathBuf, taste_git::FileState>>,
    /// Coalescer for the dirty-dot status query — the file tree's, because
    /// both panes are painting the same `git status` off the same burst of
    /// watcher events.
    git_refresh: crate::filetree::RefreshGate,
    /// The workspace's environments, so the editor can tell whose file it
    /// is holding. Set by the window once the registry exists.
    environments: RefCell<Option<std::sync::Arc<taste_devcontainer::EnvironmentRegistry>>>,
    /// Browser-style file navigation: visited files and the cursor into
    /// that history.
    nav_history: RefCell<Vec<PathBuf>>,
    nav_pos: Cell<usize>,
    /// TASTE_PROBE_CHECK only: an environment to answer as the owner of
    /// every file, so a headless screenshot can show a watched
    /// environment's read-only tab without a second clone existing.
    probe_owner: RefCell<Option<taste_core::environment::EnvironmentId>>,
    /// Whose tab set is on screen. The window's one selection, mirrored
    /// here because the editor has to know which set a new tab joins —
    /// never decided here.
    aimed: RefCell<taste_core::environment::EnvironmentId>,
    /// The pages other panes have grafted onto the end of this strip while
    /// the window is too narrow for them to be columns, and whose family
    /// each belongs to. Empty at full width, which is the resting state.
    grafted: RefCell<Vec<(adw::TabPage, Family)>>,
    /// Guards the family-order guard against its own reorders.
    reordering: Cell<bool>,
    /// The end of this strip's tab bar: the file's display-mode menu, plus
    /// whatever a grafted family has asked to put there. Bar furniture does
    /// not travel with a graft, so guests are installed and removed by the
    /// rung change itself — see [`Editor::attach_end_action`].
    end_actions: gtk::Box,
    /// Who answers for a grafted tab the user tried to close.
    on_close_grafted: RefCell<Option<CloseGraftedHook>>,
    /// How the editor asks the window to move the selection, when a file it
    /// was told to open belongs to another environment. A tab the user
    /// cannot see is not an open file.
    on_open_environment: RefCell<Option<OpenEnvironmentHook>>,
    /// Where each environment's branch stands against the merge target,
    /// keyed by the branch — which is what a review tab knows itself by.
    ///
    /// Computed by the console (that is where the off-thread git passes
    /// live) and pushed here, because this is where the user is when they
    /// are looking at the work. A review tab draws its own row of it.
    review_facts: RefCell<Vec<crate::console::ReviewFacts>>,
    /// Merge or Reject, pressed on a review tab: the branch, and which.
    on_review_judgment: RefCell<Option<Box<dyn Fn(String, &'static str)>>>,
    /// Told what the selected tab is whenever that changes, so the flank's
    /// rows can follow the strip (see [`Focused`]).
    on_focus_changed: RefCell<Option<Box<dyn Fn(Focused)>>>,
    /// The one search box, for the query the listing answers and the
    /// counts it reports back.
    search: RefCell<Option<std::rc::Weak<crate::search::Search>>>,
    /// What the semantic index found for the query (window.rs hands it
    /// over): the chunks of the file on screen join its listing under
    /// "By meaning".
    meaning_hits: RefCell<Vec<crate::search::MeaningHit>>,
    /// Every write of a file the editor makes, in the order asked for.
    lane: WriteLane,
    pub back_button: gtk::Button,
    pub forward_button: gtk::Button,
}

const MAX_NAV_HISTORY: usize = 100;

/// The longest a Markdown preview's rebuild waits for its pictures and
/// diagrams before it takes the screen anyway, the rest filling in after.
const PREVIEW_SWAP_WAIT: std::time::Duration = std::time::Duration::from_millis(600);

impl Editor {
    pub fn new(workspace: taste_core::Workspace) -> Rc<Self> {
        let tabs = adw::TabView::new();
        tabs.set_vexpand(true);
        let tab_bar = tab_bar_for(&tabs);

        // The selected tab's controls at the tab bar's right end: its own
        // tools (a PDF's or an image's zoom, GNOME's zoom menu) and its view
        // modes — a file's Edit, Preview, and Changes; a port's faces; a
        // log's Follow — as one-click toggles (David, 2026-10-20: "pack
        // these now quite lean controls into the right side of the
        // document tab bar area").
        let view_modes = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        view_modes.set_valign(gtk::Align::Center);
        let view_tools = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        view_tools.set_valign(gtk::Align::Center);
        // At the tab bar's end, in a box, because at the consolidated rung
        // this strip carries the console's tabs too, and the console's New
        // Terminal button belongs on the bar that draws them
        // (`attach_end_action`), after these, at the far right end at both
        // rungs. No menu of the strip's pages any more (David, 2026-10-20:
        // "Drop the whole 'down arrow' tab listing interface, both for
        // documents and terminals").
        let end_actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        end_actions.append(&view_tools);
        end_actions.append(&view_modes);
        tab_bar.set_end_action_widget(Some(&end_actions));
        let back_button = gtk::Button::builder()
            .icon_name("go-previous-symbolic")
            .tooltip_text("Back to the previously viewed file")
            .css_classes(["flat"])
            .sensitive(false)
            .build();
        let forward_button = gtk::Button::builder()
            .icon_name("go-next-symbolic")
            .tooltip_text("Forward again")
            .css_classes(["flat"])
            .sensitive(false)
            .build();

        let bar_stack = gtk::Stack::builder()
            .hexpand(true)
            .transition_type(gtk::StackTransitionType::None)
            .build();
        bar_stack.add_child(&tab_bar);
        let top_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        top_row.append(&bar_stack);

        let empty = adw::StatusPage::builder()
            .icon_name("taste-empty-folder")
            .title(NO_FILES_TITLE)
            .description(NO_FILES_DESCRIPTION)
            .build();
        // The call to action an environment that is not running puts on
        // the empty page: its play, under what it would start
        // (`Editor::set_call_to_action`).
        let empty_action_label = adw::ButtonContent::builder()
            .icon_name("media-playback-start-symbolic")
            .label("Start")
            .build();
        let empty_action = gtk::Button::builder()
            .child(&empty_action_label)
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .visible(false)
            .build();
        empty.set_child(Some(&empty_action));
        let stack = gtk::Stack::new();
        stack.set_vexpand(true);
        stack.add_named(&empty, Some("empty"));
        stack.add_child(&tabs);

        // No slot for a grafted family's header, because no pane hands one
        // over any more. The console briefly did: its header named the
        // environment its tabs were about, and had to be carried across the
        // breakpoint by hand and hidden again over anybody's file. That
        // header is deleted — the environment panel names the selected
        // environment, and the rest of what it held lives in the
        // environment tab's own content, which crosses with the page and
        // needs nothing here.
        let results = crate::results::ResultsPanel::new();
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.append(&top_row);
        widget.append(&stack);
        widget.append(&results.widget);

        let editor = Rc::new(Self {
            widget,
            tab_bar: RefCell::new(tab_bar.clone()),
            bars: RefCell::new(HashMap::from([(
                taste_core::environment::EnvironmentId::primary(),
                tab_bar.clone(),
            )])),
            bar_stack: bar_stack.clone(),
            workspace,
            lane: WriteLane::new(),
            results: results.clone(),
            tabs: RefCell::new(tabs.clone()),
            views: RefCell::new(HashMap::from([(
                taste_core::environment::EnvironmentId::primary(),
                tabs.clone(),
            )])),
            view_stack: stack.clone(),
            empty_page: empty.clone(),
            empty_action: empty_action.clone(),
            empty_action_label: empty_action_label.clone(),
            on_empty_action: RefCell::new(None),
            scrolls: RefCell::new(HashMap::new()),
            on_view_changed: RefCell::new(None),
            view_tools,
            view_modes,
            doc_source: Cell::new(false),
            pages: RefCell::new(HashMap::new()),
            restore_modes: RefCell::new(HashMap::new()),
            awaiting: RefCell::new((Vec::new(), None)),
            surfaces: RefCell::new(HashMap::new()),
            drawn_builds: RefCell::new(std::collections::HashSet::new()),
            task_prompts: RefCell::new(HashMap::new()),
            on_prompt_task: RefCell::new(None),
            on_prompt_agent: RefCell::new(None),
            startup_tab: RefCell::new(None),
            startup_closed: Cell::new(false),
            startup_held: RefCell::new(None),
            git_dirty: RefCell::new(HashMap::new()),
            git_refresh: crate::filetree::RefreshGate::default(),
            environments: RefCell::new(None),
            nav_history: RefCell::new(Vec::new()),
            nav_pos: Cell::new(0),
            probe_owner: RefCell::new(None),
            aimed: RefCell::new(taste_core::environment::EnvironmentId::primary()),
            grafted: RefCell::new(Vec::new()),
            reordering: Cell::new(false),
            end_actions: end_actions.clone(),
            on_close_grafted: RefCell::new(None),
            on_open_environment: RefCell::new(None),
            review_facts: RefCell::new(Vec::new()),
            on_review_judgment: RefCell::new(None),
            on_focus_changed: RefCell::new(None),
            search: RefCell::new(None),
            meaning_hits: RefCell::new(Vec::new()),
            back_button: back_button.clone(),
            forward_button: forward_button.clone(),
        });

        let weak = Rc::downgrade(&editor);
        back_button.connect_clicked(move |_| {
            if let Some(editor) = weak.upgrade() {
                editor.navigate(-1);
            }
        });
        let weak = Rc::downgrade(&editor);
        forward_button.connect_clicked(move |_| {
            if let Some(editor) = weak.upgrade() {
                editor.navigate(1);
            }
        });

        editor.wire_view(&tabs);
        editor.show_view();
        {
            let weak = Rc::downgrade(&editor);
            empty_action.connect_clicked(move |_| {
                let Some(editor) = weak.upgrade() else { return };
                let action = editor.on_empty_action.borrow().clone();
                if let Some(action) = action {
                    action();
                }
            });
        }

        editor
    }

    /// What the empty page says while the aimed environment is not running,
    /// and the play that starts it — or, with `None`, that no files are
    /// open (David, 2026-10-24: "show a call to action to start it in the
    /// main docs area (with a play button to do so), not just that no files
    /// are open"). The window keeps it in step with the environment.
    pub fn set_call_to_action(&self, call: Option<CallToAction>) {
        match call {
            Some(call) => {
                // What is wrong, not the play again: that is the button's.
                // The stopped glyph the Environments list gives the same
                // environment's row.
                self.empty_page
                    .set_icon_name(Some("system-shutdown-symbolic"));
                self.empty_page.set_title(&call.title);
                self.empty_page.set_description(Some(&call.description));
                self.empty_action_label.set_label(&call.label);
                self.empty_action.set_tooltip_text(Some(&call.tooltip));
                self.empty_action.set_visible(true);
                *self.on_empty_action.borrow_mut() = Some(call.act);
            }
            None => {
                self.empty_page.set_icon_name(Some("taste-empty-folder"));
                self.empty_page.set_title(NO_FILES_TITLE);
                self.empty_page.set_description(Some(NO_FILES_DESCRIPTION));
                self.empty_action.set_visible(false);
                self.on_empty_action.borrow_mut().take();
            }
        }
    }

    /// The tab view on screen: the aimed environment's.
    fn tabs(&self) -> adw::TabView {
        self.tabs.borrow().clone()
    }

    /// `env`'s own tab view, made — and wired, and given a place in the
    /// stack — the first time it is asked for.
    fn view_for(self: &Rc<Self>, env: &taste_core::environment::EnvironmentId) -> adw::TabView {
        if let Some(view) = self.views.borrow().get(env) {
            return view.clone();
        }
        let view = adw::TabView::new();
        view.set_vexpand(true);
        self.view_stack.add_child(&view);
        self.wire_view(&view);
        let bar = tab_bar_for(&view);
        self.bar_stack.add_child(&bar);
        self.bars.borrow_mut().insert(env.clone(), bar);
        self.views.borrow_mut().insert(env.clone(), view.clone());
        view
    }

    /// The tab bar on screen.
    fn tab_bar(&self) -> adw::TabBar {
        self.tab_bar.borrow().clone()
    }

    /// The view on screen, or the empty page when it holds nothing.
    fn show_view(&self) {
        let view = self.tabs();
        if view.n_pages() == 0 {
            self.view_stack.set_visible_child_name("empty");
        } else {
            self.view_stack.set_visible_child(&view);
        }
    }

    /// The view `tab` is in, whichever environment's it is.
    /// The open files at or under `path` with unsaved edits: a move of
    /// `path` waits for them (`FileTree`'s drops), since an edit saved
    /// after it would land where the file no longer is.
    pub fn unsaved_under(&self, path: &Path) -> Vec<PathBuf> {
        self.pages
            .borrow()
            .iter()
            .filter(|(open, page)| open.starts_with(path) && page.buffer.is_modified())
            .map(|(open, _)| open.clone())
            .collect()
    }

    /// The files open in tabs, sorted: what a probe prints.
    #[doc(hidden)]
    pub fn open_paths_for_probe(&self) -> Vec<PathBuf> {
        let mut open: Vec<PathBuf> = self.pages.borrow().keys().cloned().collect();
        open.sort();
        open
    }

    /// Tabs follow files that moved: each tab open at or under `from` is
    /// closed and opened again at its place under `to`, the one in front
    /// staying in front. A page's path is held by everything made for it,
    /// so it is opened again rather than renamed in place; nothing it had
    /// unsaved is lost, since a move waits for those (`unsaved_under`).
    pub fn follow_move(self: &Rc<Self>, from: &Path, to: &Path) {
        let front = self.tabs().selected_page();
        let mut moved: Vec<(adw::TabPage, PathBuf)> = Vec::new();
        for (path, page) in self.pages.borrow().iter() {
            if let Some(new) = crate::tree_drop::moved_to(path, from, to) {
                moved.push((page.page.clone(), new));
            }
        }
        for surface in self.surfaces.borrow().values() {
            if let SurfaceKind::View(view) = &surface.kind {
                if let Some(new) = crate::tree_drop::moved_to(&view.path, from, to) {
                    moved.push((surface.tab.clone(), new));
                }
            }
        }
        let mut in_front = None;
        for (tab, new) in moved {
            if let Some(view) = self.view_of(&tab) {
                view.close_page(&tab);
            }
            if front.as_ref() == Some(&tab) {
                in_front = Some(new);
            } else {
                self.open_in_background(&new, None);
            }
        }
        if let Some(new) = in_front {
            self.open_at(&new, None);
        }
    }

    fn view_of(&self, tab: &adw::TabPage) -> Option<adw::TabView> {
        self.views
            .borrow()
            .values()
            .find(|view| (0..view.n_pages()).any(|index| view.nth_page(index) == *tab))
            .cloned()
    }

    /// Select `tab` in its own view, on screen or not.
    fn select_tab(&self, tab: &adw::TabPage) {
        match self.view_of(tab) {
            Some(view) => view.set_selected_page(tab),
            None => self.tabs().set_selected_page(tab),
        }
    }

    /// The handlers every environment's view answers with. What reacts to
    /// the selection reacts only for the view on screen: a tab made in a
    /// view off screen is not a visit, and has no toggles to show.
    fn wire_view(self: &Rc<Self>, view: &adw::TabView) {
        let editor = self;
        {
            let weak = Rc::downgrade(editor);
            view.connect_n_pages_notify(move |view| {
                let Some(editor) = weak.upgrade() else { return };
                if *view == editor.tabs() {
                    editor.show_view();
                }
            });
        }

        // Keep the toggles reflecting the selected page; every selection
        // is a visit for back/forward.
        let weak = Rc::downgrade(editor);
        view.connect_selected_page_notify(move |tabs| {
            let Some(editor) = weak.upgrade() else { return };
            if *tabs != editor.tabs() {
                return;
            }
            // A change that landed while the tab was elsewhere has been
            // seen now (`note_unseen_change`).
            if let Some(page) = tabs.selected_page() {
                page.set_needs_attention(false);
            }
            editor.sync_toggle_to_selection();
            if let Some((path, _)) = editor.selected() {
                editor.record_visit(path);
            }
            // A PDF in front takes the keyboard, so Page Up and Down page
            // it.
            if let Some(surface) = editor.selected_surface() {
                if let SurfaceKind::View(page) = &surface.kind {
                    page.focus();
                }
            }
        });

        // The terminals stay behind the files, whatever the user drags
        // where; the panes are pinned and libadwaita holds their section.
        let weak = Rc::downgrade(editor);
        view.connect_page_reordered(move |_, _, _| {
            if let Some(editor) = weak.upgrade() {
                editor.enforce_family_order();
            }
        });
        let weak = Rc::downgrade(editor);
        view.connect_page_attached(move |_, _, _| {
            if let Some(editor) = weak.upgrade() {
                editor.enforce_family_order();
            }
        });

        // Dirty tabs ask before closing; that is the whole point of tabs.
        let weak = Rc::downgrade(editor);
        // A tab's indicator, clicked: the git dot opens the file's changes;
        // the warning, which says what the bar above the file says, brings
        // the file to the front where that bar is.
        {
            let weak = Rc::downgrade(editor);
            view.connect_indicator_activated(move |tabs, tab| {
                let Some(editor) = weak.upgrade() else { return };
                let Some((path, page)) = editor.page_by_tab(tab) else {
                    return;
                };
                tabs.set_selected_page(tab);
                if !page.warned.get() {
                    editor.open_changes(&path);
                }
            });
        }
        view.connect_close_page(move |tabs, page| {
            let Some(editor) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            // A grafted tab is somebody else's: the pane that owns it says
            // whether it may close, and cleans up if it does.
            if editor.family_of(page) != Family::Document {
                let hook = editor.on_close_grafted.borrow().clone();
                if let Some(hook) = hook {
                    let answer = hook(tabs, page);
                    if answer == glib::Propagation::Proceed {
                        editor.grafted.borrow_mut().retain(|(p, _)| p != page);
                    }
                    return answer;
                }
                tabs.close_page_finish(page, false);
                return glib::Propagation::Stop;
            }
            // A surface has nothing unsaved: it closes, and is forgotten.
            if let Some((key, surface)) = editor.surface_by_tab(page) {
                // Except an offered startup whose work is under way, which
                // stays until that work is over (`offer_startup`).
                if key == offered_startup_key(&surface.env)
                    && matches!(&surface.kind, SurfaceKind::Startup(p) if p.holds_tab())
                {
                    tabs.close_page_finish(page, false);
                    return glib::Propagation::Stop;
                }
                // A start's own closes whenever the user says, busy or not,
                // and stays closed for the rest of that start unless it
                // fails (`show_startup`).
                if key == Path::new(STARTUP_KEY) {
                    if matches!(&surface.kind, SurfaceKind::Startup(p) if !p.failed()) {
                        editor.startup_closed.set(true);
                    }
                    editor.startup_tab.borrow_mut().take();
                }
                editor.surfaces.borrow_mut().remove(&key);
                editor.task_prompts.borrow_mut().remove(&key);
                tabs.close_page_finish(page, true);
                editor.sync_toggle_to_selection();
                return glib::Propagation::Stop;
            }
            let Some((path, entry)) = editor.page_by_tab(page) else {
                return glib::Propagation::Proceed;
            };
            if !entry.buffer.is_modified() {
                editor.pages.borrow_mut().remove(&path);
                tabs.close_page_finish(page, true);
                editor.publish_state();
                return glib::Propagation::Stop;
            }
            let dialog = adw::AlertDialog::new(
                Some("Discard unsaved changes?"),
                Some(&format!(
                    "“{}” has unsaved changes.",
                    path.file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default()
                )),
            );
            dialog.add_responses(&[
                ("cancel", "Keep Editing"),
                ("save", "Save and Close"),
                ("discard", "Discard"),
            ]);
            dialog.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
            dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
            dialog.set_default_response(Some("cancel"));
            dialog.set_close_response("cancel");
            let weak = Rc::downgrade(&editor);
            let tabs = tabs.clone();
            let page = page.clone();
            dialog.connect_response(None, move |_, response| {
                let Some(editor) = weak.upgrade() else { return };
                match response {
                    "save" => {
                        // Close ONLY if the save succeeded: a refused or
                        // failed save closing the tab would be data loss.
                        // The tab stays, its close pending, until the
                        // write answers.
                        let saving = editor
                            .page_by_tab(&page)
                            .map(|(path, entry)| editor.save_page(&path, &entry));
                        let tabs = tabs.clone();
                        let page = page.clone();
                        glib::spawn_future_local(async move {
                            let saved = match saving {
                                Some(saving) => saving.await.is_ok(),
                                None => true,
                            };
                            if saved {
                                if let Some((path, _)) = editor.page_by_tab(&page) {
                                    editor.pages.borrow_mut().remove(&path);
                                }
                                tabs.close_page_finish(&page, true);
                                editor.publish_state();
                            } else {
                                tabs.close_page_finish(&page, false);
                                let error = adw::AlertDialog::new(
                                    Some("Could not save"),
                                    Some(&page.tooltip().unwrap_or_default()),
                                );
                                error.add_responses(&[("close", "Close")]);
                                error.present(Some(&editor.widget));
                            }
                        });
                    }
                    "discard" => {
                        if let Some((path, _)) = editor.page_by_tab(&page) {
                            editor.pages.borrow_mut().remove(&path);
                        }
                        tabs.close_page_finish(&page, true);
                        editor.publish_state();
                    }
                    _ => tabs.close_page_finish(&page, false),
                }
            });
            dialog.present(Some(&editor.widget));
            glib::Propagation::Stop
        });
    }

    /// Tell the editor about the workspace's environments, so it can tell
    /// whose file it is holding.
    pub fn set_environments(
        &self,
        environments: std::sync::Arc<taste_devcontainer::EnvironmentRegistry>,
    ) {
        *self.environments.borrow_mut() = Some(environments);
    }

    /// How the editor asks the window to aim the panes somewhere, when it
    /// is told to open a file that lives in another environment.
    pub fn set_on_open_environment(
        &self,
        hook: impl Fn(taste_core::environment::EnvironmentId) + 'static,
    ) {
        *self.on_open_environment.borrow_mut() = Some(Rc::new(hook));
    }

    /// Merge or Reject on a review tab: the branch it is showing, and
    /// which. The console rules — it owns the git and the review record.
    pub fn set_on_review_judgment(&self, hook: impl Fn(String, &'static str) + 'static) {
        *self.on_review_judgment.borrow_mut() = Some(Box::new(hook));
    }

    /// Where every environment's branch stands against the merge target,
    /// as the console's git pass last answered.
    ///
    /// Pushed rather than pulled: a render must not walk a repository, and
    /// the answer moves for reasons this pane cannot see (a force-moved
    /// target un-merges work that was in). Applied to whatever review tabs
    /// are open, in place — a reader must not lose their scroll position
    /// because a background pass came back.
    pub fn set_review_facts(self: &Rc<Self>, facts: &[crate::console::ReviewFacts]) {
        if *self.review_facts.borrow() == facts {
            return;
        }
        *self.review_facts.borrow_mut() = facts.to_vec();
        for page in self.pages.borrow().values() {
            self.apply_review_facts(page);
        }
    }

    /// One review tab's judgment row, from the facts in hand.
    fn apply_review_facts(&self, page: &Rc<EditorPage>) {
        let (Some(source), Some(judgment)) = (&page.review, &page.judgment) else {
            return;
        };
        let facts = self
            .review_facts
            .borrow()
            .iter()
            .find(|facts| facts.branch == source.branch)
            .cloned();
        match facts {
            Some(facts) => {
                judgment.detail.set_label(&facts.detail());
                // Work already in the target has nothing to merge, and a
                // button that would do nothing is worse than a disabled
                // one that says why.
                judgment.merge.set_sensitive(facts.mergeable());
                if let Some(why) = facts.why_not_mergeable() {
                    judgment.merge.set_tooltip_text(Some(&why));
                }
            }
            // The git pass has not answered for this branch — it may not be
            // an environment's at all (a review can be aimed by hand). Say
            // so, rather than showing a mergedness assembled out of nothing.
            None => {
                judgment
                    .detail
                    .set_label("Checking how far this branch is from the merge target…");
                judgment.merge.set_sensitive(false);
            }
        }
    }

    // --- the one strip -----------------------------------------------------

    /// Take a pane's views in as tabs at the END of this strip.
    ///
    /// The middle rung of the responsive ladder (ENVIRONMENTS.md → the
    /// responsive ladder): between the full layout and gadget mode there is
    /// a width where four panes are still wanted and no longer fit as four
    /// *columns*, and **no nested tab sets** is what decides where they go
    /// instead. The chat column's four views and the console's tabs stop
    /// being panes and become tabs here, so the window has exactly one
    /// strip: `[file] … [chat] [subagents] [usage] [settings] [environment]
    /// [resources] [terminal…]`.
    ///
    /// Reparented, not rebuilt — the same rule as a stowed tab set, and for
    /// a stronger reason. These widgets hold a live transcript, a half-typed
    /// prompt, a scroll position, a turn in flight and a terminal's pty; a
    /// consolidation that tore them down would drop a conversation and kill
    /// a shell to save a hundred pixels.
    ///
    /// **Pinned**, which is how they come out icon-only and without a close
    /// button (`GraftedTab` has the measurements). The price is the
    /// position: `AdwTabView` keeps pinned pages in a section of their own
    /// at the leading edge, and there is no way to have one of the two
    /// without the other.
    ///
    /// That price is worth paying, and the rule it replaces was written
    /// against a worse arrangement than the one it feared. "Guests trail
    /// the user's files" was meant to stop a strip that interleaved
    /// documents with panes — but the pinned section does not interleave
    /// with anything: it is a separate, non-scrolling box, so the files stay
    /// together in theirs, in their own order. What trailing actually
    /// produced at 900px was six labelled guests scrolled off the end of
    /// the strip, which made the chat — the pane this rung exists to keep —
    /// the hardest thing in the window to reach. Photographed, in
    /// `docs/screenshots/consolidated-console.png` before this.
    ///
    /// Terminals are not pinned: a terminal is closable, and closing its
    /// tab is how the user ends the shell.
    ///
    /// The caller unparents the widgets first — this pane does not know what
    /// they were children of, and should not.
    pub fn graft(self: &Rc<Self>, family: Family, tabs: &[GraftedTab]) {
        if self.holds_family(family) {
            return; // already here; AdwBreakpoint can fire apply twice
        }
        let mut first = None;
        // The guard is held for the whole arrival, and each page is
        // registered as its family's BEFORE the view is told about it:
        // `page-attached` fires inside `append`, and a page whose family
        // is not recorded yet answers "document" — which sorts the guests
        // in front of the user's files, one at a time, in reverse.
        self.reordering.set(true);
        for tab in tabs {
            let page = self.tabs().append(&tab.widget);
            page.set_title(&tab.title);
            page.set_icon(Some(&gtk::gio::ThemedIcon::new(&tab.icon)));
            page.set_tooltip(&tab.tooltip);
            // Pinning REORDERS: libadwaita lifts the page out of the list
            // and reinserts it at the pinned boundary, so the arrival order
            // is the order they are pinned in, and the selection can walk
            // to a neighbour on the way (the console has the long version).
            // The selection is set below, after they are all in.
            self.tabs().set_page_pinned(&page, true);
            first.get_or_insert(page.clone());
            self.grafted.borrow_mut().push((page, family));
        }
        self.reordering.set(false);
        self.enforce_family_order();
        // Selected on arrival: the user shrank the window and the chat did
        // not stop being what they were reading. Only the chat — the
        // console's tabs arriving must not steal the strip from it.
        if family == Family::Chat {
            if let Some(page) = first {
                self.tabs().set_selected_page(&page);
            }
        }
    }

    /// Take a pane's EXISTING pages in, transferred from its own view.
    ///
    /// The console's tabs are already `AdwTabPage`s with live terminals in
    /// them, and `transfer_page` is how libadwaita moves a page between two
    /// views without the child ever being torn down — the same call the
    /// console already makes to stow another environment's shells.
    pub fn graft_pages(
        self: &Rc<Self>,
        family: Family,
        from: &adw::TabView,
        pages: &[adw::TabPage],
    ) {
        if self.holds_family(family) {
            return;
        }
        // Registered first, and the guard held for the whole move: see
        // [`Editor::graft`] — a page whose family the guard cannot answer
        // is sorted as a document, and doing that once per transfer
        // arrives the family reversed.
        for page in pages {
            self.grafted.borrow_mut().push((page.clone(), family));
        }
        self.reordering.set(true);
        for page in pages {
            from.transfer_page(page, &self.tabs(), self.tabs().n_pages());
        }
        self.reordering.set(false);
        self.enforce_family_order();
    }

    /// Give a grafted family back, in the order it arrived in. The exact
    /// inverse of [`Editor::graft`] — "stretch back to the IDE, nothing
    /// rearranged" is a commitment, and a chat left in here would be a
    /// window with an empty right-hand pane.
    pub fn ungraft(self: &Rc<Self>, family: Family) -> Vec<gtk::Widget> {
        let leaving: Vec<adw::TabPage> = self.pages_of(family);
        self.grafted.borrow_mut().retain(|(_, f)| *f != family);
        leaving
            .into_iter()
            .map(|page| {
                // Unpinned first: the pin is this strip's rendering of a
                // guest, and a page leaving should not be carrying one of
                // our decisions out of the door.
                self.tabs().set_page_pinned(&page, false);
                let child = page.child();
                self.tabs().close_page(&page);
                child
            })
            .collect()
    }

    /// Give a grafted family of pages back to the view they came from.
    pub fn ungraft_pages(self: &Rc<Self>, family: Family, to: &adw::TabView) {
        let leaving = self.pages_of(family);
        self.grafted.borrow_mut().retain(|(_, f)| *f != family);
        for page in leaving {
            self.tabs().transfer_page(&page, to, to.n_pages());
        }
    }

    fn pages_of(&self, family: Family) -> Vec<adw::TabPage> {
        self.grafted
            .borrow()
            .iter()
            .filter(|(_, f)| *f == family)
            .map(|(page, _)| page.clone())
            .collect()
    }

    /// Which family a page belongs to. A page nobody grafted is a document,
    /// which is what this strip is for.
    fn family_of(&self, page: &adw::TabPage) -> Family {
        self.grafted
            .borrow()
            .iter()
            .find(|(grafted, _)| grafted == page)
            .map_or(Family::Document, |(_, family)| *family)
    }

    /// This strip's view, for a pane that has to know where its pages
    /// went — the console's terminals are added to whichever view is
    /// holding them.
    pub fn tab_view(&self) -> adw::TabView {
        self.tabs()
    }

    pub fn holds_family(&self, family: Family) -> bool {
        self.grafted.borrow().iter().any(|(_, f)| *f == family)
    }

    /// Put a grafted family's own control on the end of this strip's tab
    /// bar, after the file's display-mode menu.
    ///
    /// **This is not part of a graft, and it cannot be.** `graft_pages`
    /// moves PAGES between views; an `AdwTabBar` action widget belongs to
    /// the bar, and the pane's bar stays behind with the pane. The console's
    /// New Terminal button is the one control this applies to: it adds a
    /// tab to whichever strip is drawing that family, so it has to be on
    /// whichever bar that is. Appending after the mode menu keeps it at the
    /// far right end of the bar, which is where it sits at full width too.
    pub fn attach_end_action(&self, widget: &impl IsA<gtk::Widget>) {
        let widget = widget.as_ref();
        if widget.parent().as_ref() == Some(self.end_actions.upcast_ref()) {
            return;
        }
        self.end_actions.append(widget);
    }

    /// Give it back. The exact inverse, so growing the window out of the
    /// consolidated rung is the same code path read the other way.
    pub fn detach_end_action(&self, widget: &impl IsA<gtk::Widget>) {
        let widget = widget.as_ref();
        if widget.parent().as_ref() == Some(self.end_actions.upcast_ref()) {
            self.end_actions.remove(widget);
        }
    }

    /// Keep the terminals behind the user's files.
    ///
    /// A terminal's tab is draggable like any other, and one dropped in the
    /// middle would interleave documents with shells. `tabfamily` decides
    /// the order; this applies it, guarded against its own reorders — every
    /// `reorder_page` emits `page-reordered` again.
    fn enforce_family_order(&self) {
        if self.reordering.get() {
            return;
        }
        // The UNPINNED run only, and the offset is where it starts.
        // `AdwTabView` keeps pinned pages in a section of their own and will
        // not reorder a page across that boundary, so the pane fixtures —
        // which are pinned exactly so they render as panes — are not this
        // guard's to arrange: libadwaita already holds them ahead of
        // everything, in the order they arrived. What is left to keep
        // straight is what the user can actually drag: their files, and the
        // terminals that must not end up mixed in among them.
        let pinned = self.tabs().n_pinned_pages();
        let pages: Vec<adw::TabPage> = (pinned..self.tabs().n_pages())
            .map(|index| self.tabs().nth_page(index))
            .collect();
        let families: Vec<Family> = pages.iter().map(|page| self.family_of(page)).collect();
        if crate::tabfamily::is_settled(&families) {
            return;
        }
        self.reordering.set(true);
        for (target, source) in crate::tabfamily::family_order(&families)
            .into_iter()
            .enumerate()
        {
            self.tabs()
                .reorder_page(&pages[source], pinned + target as i32);
        }
        self.reordering.set(false);
    }

    /// What to do when the user closes a grafted tab. Set by the window, so
    /// the pane that owns the tab answers for it: the console's sections
    /// refuse, and a terminal's tab closing is how that shell ends.
    pub fn set_on_close_grafted(
        &self,
        hook: impl Fn(&adw::TabView, &adw::TabPage) -> glib::Propagation + 'static,
    ) {
        *self.on_close_grafted.borrow_mut() = Some(Rc::new(hook));
    }

    /// Bring the grafted chat tab to the front, if there is one.
    ///
    /// Used by the probe, and by a subagent's "Show in Transcript", which
    /// is the user asking for the conversation: otherwise the tab is
    /// selected when it arrives and the user owns it after that.
    pub fn select_chat_tab(&self) -> bool {
        self.select_chat_tab_at(0)
    }

    /// Bring the grafted chat family's tab at `offset` to the front: the
    /// conversation's own first, then its Subagents tab.
    pub fn select_chat_tab_at(&self, offset: usize) -> bool {
        let Some(page) = self.pages_of(Family::Chat).get(offset).cloned() else {
            return false;
        };
        self.tabs().set_selected_page(&page);
        true
    }

    /// Bring a grafted console tab to the front — the probe's way of posing
    /// the strip on one of the environment's sections.
    pub fn select_console_tab(&self, offset: usize) -> bool {
        let Some(page) = self.pages_of(Family::Console).get(offset).cloned() else {
            return false;
        };
        self.tabs().set_selected_page(&page);
        true
    }

    /// Light the grafted chat tab when its conversation is waiting on the
    /// user.
    ///
    /// The same fact the environment panel draws an amber mark for, said
    /// the way a tab strip says it: `needs-attention` is AdwTabView's own
    /// signal for "something happened in a tab you are not looking at",
    /// and consolidating is exactly the mode where the chat can BE a tab
    /// you are not looking at. A no-op at full width, where the column is
    /// on screen and the question is already visible.
    pub fn set_chat_attention(&self, waiting: bool) {
        // The conversation's own tab, which is the first of the family —
        // utilization and settings are about the session, not about what it
        // is asking.
        if let Some(page) = self.pages_of(Family::Chat).first() {
            if page.needs_attention() != waiting {
                page.set_needs_attention(waiting);
            }
        }
    }

    /// Badge a grafted tab: how full the context window is, said as the
    /// traffic dot in the corner of the pane's own glyph.
    ///
    /// The icon slot, and it has to be. A pinned tab has exactly one 16px
    /// slot, and `AdwTabBar` fills it with the page's INDICATOR when there
    /// is one — so putting the dot there (the obvious place, and where a
    /// file tab puts its uncommitted-change dot) left the Usage tab as an
    /// amber dot with no glyph behind it. The badge travels inside the icon
    /// instead, which is also what makes it the same badge the toggle wears
    /// at full width: one name, both slots.
    pub fn set_grafted_badge(&self, family: Family, offset: usize, glyph: &str, tooltip: &str) {
        if let Some(page) = self.pages_of(family).get(offset) {
            page.set_icon(Some(&gtk::gio::ThemedIcon::new(glyph)));
            page.set_tooltip(tooltip);
        }
    }

    /// Show this environment's tab set: its own view, brought on screen.
    ///
    /// No document tab moves and no widget is built or destroyed — buffers,
    /// undo history and unsaved edits stay exactly where they are, in their
    /// environment's view. What moves is the window's own: a grafted pane's
    /// faces and the startup page. The scroll offsets are written down and
    /// put back, since a widget that spends time unmapped is allowed to
    /// forget where it was.
    pub fn aim_at(self: &Rc<Self>, env: &taste_core::environment::EnvironmentId) {
        if *self.aimed.borrow() == *env {
            return;
        }
        let leaving = self.tabs();
        let arriving = self.view_for(env);
        // Where the files going off screen were scrolled to.
        for index in 0..leaving.n_pages() {
            if let Some((path, entry)) = self.page_by_tab(&leaving.nth_page(index)) {
                self.scrolls
                    .borrow_mut()
                    .insert(path, entry.scroller.vadjustment().value());
            }
        }
        // The window's own tabs go with the screen: a grafted pane's faces
        // and the startup page are not any environment's.
        let startup = self.startup_tab.borrow().clone();
        // In front on arrival only if it was in front on leaving.
        let startup_selected = startup
            .as_ref()
            .is_some_and(|tab| leaving.selected_page().as_ref() == Some(tab));
        let carried: Vec<adw::TabPage> = (0..leaving.n_pages())
            .map(|index| leaving.nth_page(index))
            .filter(|page| {
                self.family_of(page) != Family::Document || startup.as_ref() == Some(page)
            })
            .collect();
        *self.aimed.borrow_mut() = env.clone();
        *self.tabs.borrow_mut() = arriving.clone();
        self.reordering.set(true);
        for page in &carried {
            // A pinned page goes among the pinned, which is the only place
            // libadwaita takes one.
            let at = if page.is_pinned() {
                arriving.n_pinned_pages()
            } else {
                arriving.n_pages()
            };
            leaving.transfer_page(page, &arriving, at);
        }
        self.reordering.set(false);
        self.enforce_family_order();
        // The arriving view's own bar, shown: the bar furniture at its end
        // goes with the screen.
        let arriving_bar = self.bars.borrow().get(env).cloned();
        if let Some(bar) = arriving_bar {
            let leaving_bar = self.tab_bar();
            leaving_bar.set_end_action_widget(gtk::Widget::NONE);
            bar.set_end_action_widget(Some(&self.end_actions));
            self.bar_stack.set_visible_child(&bar);
            *self.tab_bar.borrow_mut() = bar;
        }
        self.show_view();
        if let Some(startup) = startup.filter(|_| startup_selected) {
            arriving.set_selected_page(&startup);
        }
        // The scrolls go back after the pages have been allocated: setting
        // an adjustment on a widget that has not been sized yet is a value
        // the next allocation clamps to zero.
        for index in 0..arriving.n_pages() {
            if let Some((path, entry)) = self.page_by_tab(&arriving.nth_page(index)) {
                if let Some(offset) = self.scrolls.borrow().get(&path).copied() {
                    let scroller = entry.scroller.clone();
                    glib::idle_add_local_once(move || {
                        scroller.vadjustment().set_value(offset);
                    });
                }
            }
        }
        let hook = self.on_view_changed.borrow().clone();
        if let Some(hook) = hook {
            hook(&arriving);
        }
        self.sync_toggle_to_selection();
        self.publish_state();
    }

    /// Who follows the view on screen when it changes: the console, while
    /// its pages ride in this strip.
    pub fn set_on_view_changed(&self, hook: impl Fn(&adw::TabView) + 'static) {
        *self.on_view_changed.borrow_mut() = Some(Rc::new(hook));
    }

    /// An environment was destroyed: drop its view and the tabs in it. They are
    /// views onto a checkout that has been deleted, and every one of them
    /// would fail on its next read.
    pub fn forget_environment(self: &Rc<Self>, env: &taste_core::environment::EnvironmentId) {
        if env.is_primary() || *self.aimed.borrow() == *env {
            return;
        }
        let Some(view) = self.views.borrow_mut().remove(env) else {
            return;
        };
        let tabs: Vec<adw::TabPage> = (0..view.n_pages()).map(|i| view.nth_page(i)).collect();
        for tab in &tabs {
            // Out of the maps first, so the close asks nothing: there is
            // no checkout left to save into.
            if let Some((path, _)) = self.page_by_tab(tab) {
                self.pages.borrow_mut().remove(&path);
                self.scrolls.borrow_mut().remove(&path);
            }
            if let Some((key, _)) = self.surface_by_tab(tab) {
                self.surfaces.borrow_mut().remove(&key);
                self.task_prompts.borrow_mut().remove(&key);
            }
            view.close_page(tab);
        }
        self.view_stack.remove(&view);
        if let Some(bar) = self.bars.borrow_mut().remove(env) {
            self.bar_stack.remove(&bar);
        }
    }

    /// TASTE_PROBE_CHECK only: answer `env` as the owner of every file
    /// opened after this, so the watching shot has the read-only, badged
    /// tab that watching is mostly about. Must be set before the open.
    #[doc(hidden)]
    pub fn seed_watched_owner_for_probe(&self, env: &str) {
        *self.probe_owner.borrow_mut() = taste_core::environment::EnvironmentId::parse(env).ok();
    }

    /// Which environment owns `path`, and under what root and mode a write
    /// to it is bounded.
    ///
    /// The primary's checkout answers `None` — it is not "foreign", it is
    /// the user's. Everything else is a clone, and a clone's files are
    /// read-only to the user and writable only within that clone.
    fn owning_environment(&self, path: &Path) -> Option<FileOwner> {
        match self.checkouts() {
            Checkouts::Probe(owner) => Some(owner),
            Checkouts::Real(checkouts) => owner_among(path, &checkouts),
        }
    }

    /// The environments a file could belong to, as plain values.
    ///
    /// **No filesystem IO**, deliberately: this reads the registry (which
    /// only the main thread may touch) and hands the result to
    /// [`owner_among`], which does the resolving and can therefore run
    /// anywhere. Splitting the two is what lets an open resolve its owner
    /// on the blocking pool instead of between a click and a frame.
    fn checkouts(&self) -> Checkouts {
        // The probe's stand-in. Like the file tree's watching seed, what is
        // fabricated is the binding — the tab, the badge and the refusal to
        // save are the real ones, driven by the real field.
        if let Some(env) = self.probe_owner.borrow().clone() {
            return Checkouts::Probe((env, self.workspace.root().to_path_buf()));
        }
        let Some(environments) = self.environments.borrow().clone() else {
            return Checkouts::Real(Vec::new());
        };
        Checkouts::Real(
            environments
                .list()
                .iter()
                .map(|supervisor| {
                    (
                        supervisor.id().clone(),
                        supervisor.checkout().path().to_path_buf(),
                    )
                })
                .collect(),
        )
    }

    /// Every checkout a file could be in, with how its files are reached:
    /// the primary's — wherever it is now — and each agent environment's.
    /// Plain values, read here on the main thread and resolved anywhere
    /// ([`files_among`]).
    fn access(&self) -> Vec<(PathBuf, Files)> {
        let mut access = vec![(self.workspace.checkout_path(), self.workspace.files())];
        if let Some(environments) = self.environments.borrow().clone() {
            for supervisor in environments.list() {
                if supervisor.id().is_primary() {
                    continue;
                }
                access.push((
                    supervisor.checkout().path().to_path_buf(),
                    supervisor.files(),
                ));
            }
        }
        access
    }

    /// Record a file visit (selection change). Arriving somewhere via
    /// back/forward is recognized by position and not re-recorded, so the
    /// two directions stay stable.
    fn record_visit(&self, path: PathBuf) {
        {
            let mut history = self.nav_history.borrow_mut();
            let pos = self.nav_pos.get();
            if history.get(pos) == Some(&path) {
                return;
            }
            let keep = (pos + 1).min(history.len());
            history.truncate(keep);
            history.push(path);
            if history.len() > MAX_NAV_HISTORY {
                history.remove(0);
            }
            self.nav_pos.set(history.len() - 1);
        }
        self.sync_nav_buttons();
    }

    /// Move through visited files; closed files reopen.
    fn navigate(self: &Rc<Self>, direction: i64) {
        let target = {
            let history = self.nav_history.borrow();
            let pos = self.nav_pos.get() as i64 + direction;
            if pos < 0 || pos as usize >= history.len() {
                return;
            }
            self.nav_pos.set(pos as usize);
            history[pos as usize].clone()
        };
        self.sync_nav_buttons();
        self.open_at(&target, None);
    }

    fn sync_nav_buttons(&self) {
        let len = self.nav_history.borrow().len();
        let pos = self.nav_pos.get();
        self.back_button.set_sensitive(pos > 0);
        self.forward_button.set_sensitive(pos + 1 < len);
    }

    /// Close the focused tab (Ctrl+W); the dirty-close dialog applies.
    pub fn close_current(self: &Rc<Self>) {
        if let Some(page) = self.tabs().selected_page() {
            self.tabs().close_page(&page);
        }
    }

    fn selected(&self) -> Option<(PathBuf, Rc<EditorPage>)> {
        let selected = self.tabs().selected_page()?;
        self.page_by_tab(&selected)
    }

    fn page_by_tab(&self, tab: &adw::TabPage) -> Option<(PathBuf, Rc<EditorPage>)> {
        self.pages
            .borrow()
            .iter()
            .find(|(_, p)| p.page == *tab)
            .map(|(path, p)| (path.clone(), p.clone()))
    }

    /// What the flank should mirror: the selected tab, as a row.
    pub fn set_on_focus_changed(&self, hook: impl Fn(Focused) + 'static) {
        *self.on_focus_changed.borrow_mut() = Some(Box::new(hook));
    }

    fn announce_focus(&self) {
        let focused = self.focused();
        if let Some(hook) = self.on_focus_changed.borrow().as_ref() {
            hook(focused);
        }
    }

    /// The semantic index answered for the query: the file on screen's
    /// listing gains (or loses) its "By meaning" group.
    pub fn set_meaning_hits(self: &Rc<Self>, hits: Vec<crate::search::MeaningHit>) {
        *self.meaning_hits.borrow_mut() = hits;
        let search = self.search.borrow().as_ref().and_then(|s| s.upgrade());
        if let Some(search) = search {
            let query = search.query();
            if !query.is_empty() {
                self.answer_search(&query);
            }
        }
    }

    /// Answer the query on screen again: something it searches changed
    /// under it — a PDF's text read, a page read by OCR.
    fn search_again(self: &Rc<Self>) {
        let search = self.search.borrow().as_ref().and_then(|s| s.upgrade());
        if let Some(search) = search {
            let query = search.query();
            if !query.is_empty() {
                self.answer_search(&query);
            }
        }
    }

    /// The document on screen's hits, listed at the pane's foot.
    fn answer_search(self: &Rc<Self>, query: &crate::search::Query) {
        use crate::results::{safe_markup, Group, Item, Target};
        let search = self.search.borrow().as_ref().and_then(|s| s.upgrade());
        let report = |hits: usize| {
            if let Some(search) = &search {
                search.set_panel_hits(crate::search::Panel::Editor, hits);
            }
        };
        // Every open tab wears its count where its glyph was, whether or
        // not it is the one on screen (David: "The match count badges
        // should be on the tabs, too"); the glyph comes back with an empty
        // query.
        for (path, page) in self.pages.borrow().iter() {
            let count = if query.is_empty() {
                0
            } else {
                let buffer = &page.buffer;
                let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
                taste_core::search::search_text(&text, query, 0).0
            };
            if count > 0 {
                page.page
                    .set_icon(Some(&crate::search::badge_texture(count)));
            } else {
                page.page.set_icon(Some(&file_type_icon(
                    page.review
                        .as_ref()
                        .map_or(path.as_path(), |s| s.rel.as_path()),
                )));
            }
        }
        for surface in self.surfaces.borrow().values() {
            let (count, glyph) = match &surface.kind {
                SurfaceKind::Log(log, _) => (
                    if query.is_empty() {
                        0
                    } else {
                        taste_core::search::search_text(&log.text(), query, 0).0
                    },
                    crate::logview::LOG_ICON,
                ),
                SurfaceKind::Port(_) => (0, crate::portview::PORT_ICON),
                // A PDF's pages, as read — the text layer, or OCR's.
                SurfaceKind::View(page) => (
                    if query.is_empty() {
                        0
                    } else {
                        page.ensure_text();
                        page.text_pages().map_or(0, |pages| {
                            pages
                                .iter()
                                .map(|text| taste_core::search::search_text(text, query, 0).0)
                                .sum()
                        })
                    },
                    page.icon(),
                ),
                SurfaceKind::Task(log, _) => (
                    if query.is_empty() {
                        0
                    } else {
                        taste_core::search::search_text(&log.text(), query, 0).0
                    },
                    crate::tasks::TASK_ICON,
                ),
                SurfaceKind::Doc(page, _) => (0, page.icon),
                SurfaceKind::Startup(_) => (0, STARTUP_ICON),
            };
            if count > 0 {
                surface
                    .tab
                    .set_icon(Some(&crate::search::badge_texture(count)));
            } else {
                surface
                    .tab
                    .set_icon(Some(&gtk::gio::ThemedIcon::new(glyph)));
            }
        }
        if query.is_empty() {
            self.results.hide();
            report(0);
            for page in self.pages.borrow().values() {
                crate::palette::clear_highlight(page.buffer.upcast_ref());
            }
            // A PDF's lit hit, too: pdf.js's find keeps it lit until told.
            for surface in self.surfaces.borrow().values() {
                if let SurfaceKind::View(page) = &surface.kind {
                    page.clear_find();
                }
            }
            return;
        }
        let Some(tab) = self.tabs().selected_page() else {
            self.results.hide();
            report(0);
            return;
        };
        if let Some((path, page)) = self.page_by_tab(&tab) {
            let buffer = &page.buffer;
            let text = buffer
                .text(&buffer.start_iter(), &buffer.end_iter(), true)
                .to_string();
            let (count, hits) = taste_core::search::search_text(&text, query, 500);
            let language = taste_core::search::symbols::language_of(&path);
            let mut definitions = Vec::new();
            let mut matches = Vec::new();
            for (line, snippet) in hits {
                let item = Item {
                    primary: safe_markup(&query.highlight_markup(&snippet), &snippet),
                    secondary: format!("line {line}"),
                    target: Target::File {
                        path: path.clone(),
                        line,
                    },
                };
                let is_definition = language
                    .and_then(|language| {
                        taste_core::search::symbols::definition(language, &snippet)
                    })
                    .is_some();
                if is_definition {
                    definitions.push(item);
                } else {
                    matches.push(item);
                }
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            // The chunks of THIS file the semantic index found for the
            // question, after the literal lines: the word first, the idea
            // after (David, 2026-09-07: "amend the current, literal hits
            // with the ML/AI ones").
            let by_meaning: Vec<Item> = if query.meaning {
                self.meaning_hits
                    .borrow()
                    .iter()
                    .filter(|hit| hit.path == *path)
                    .map(|hit| Item {
                        primary: taste_core::search::escape_markup(&hit.text),
                        secondary: format!(
                            "lines {}–{} · by meaning, {:.0}% alike",
                            hit.start_line,
                            hit.end_line,
                            hit.score * 100.0
                        ),
                        target: Target::File {
                            path: path.clone(),
                            line: hit.start_line,
                        },
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let meaning_count = by_meaning.len();
            self.results.show(
                query,
                &name,
                vec![
                    Group {
                        title: "Definitions".into(),
                        items: definitions,
                    },
                    // Untitled: the listing's own title already says these
                    // are the matches in this file.
                    Group {
                        title: String::new(),
                        items: matches,
                    },
                    Group {
                        title: "By meaning".into(),
                        items: by_meaning,
                    },
                ],
                false,
                1,
                1,
            );
            report(count + meaning_count);
            return;
        }
        if let Some((_, surface)) = self.surface_by_tab(&tab) {
            // A log's text and a task's output answer the same way.
            let log_like = match &surface.kind {
                SurfaceKind::Log(log, kind) => Some((
                    log.clone(),
                    format!("the {} log", kind.title().to_lowercase()),
                )),
                SurfaceKind::Task(log, name) => {
                    Some((log.clone(), format!("task {name}'s output")))
                }
                _ => None,
            };
            // A PDF in front: its hits by page, and its textless pages read
            // by OCR as the query asks — listed as they land.
            if let SurfaceKind::View(page) = &surface.kind {
                if let Some(pages) = page.text_pages() {
                    page.read_textless_pages();
                    let mut count = 0;
                    let mut items = Vec::new();
                    for (index, text) in pages.iter().enumerate() {
                        let (found, hits) = taste_core::search::search_text(text, query, 200);
                        count += found;
                        items.extend(hits.into_iter().map(|(_, snippet)| Item {
                            primary: safe_markup(&query.highlight_markup(&snippet), &snippet),
                            secondary: format!("page {}", index + 1),
                            target: Target::PdfPage { page: index + 1 },
                        }));
                    }
                    let name = page
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    self.results.show(
                        query,
                        &name,
                        vec![Group {
                            title: String::new(),
                            items,
                        }],
                        page.text_pending(),
                        1,
                        1,
                    );
                    report(count);
                    return;
                }
            }
            if let Some((log, what)) = log_like {
                let (count, hits) = taste_core::search::search_text(&log.text(), query, 500);
                let items: Vec<Item> = hits
                    .into_iter()
                    .map(|(line, snippet)| Item {
                        primary: safe_markup(&query.highlight_markup(&snippet), &snippet),
                        secondary: format!("line {line}"),
                        target: Target::Log { line },
                    })
                    .collect();
                self.results.show(
                    query,
                    &what,
                    vec![Group {
                        title: String::new(),
                        items,
                    }],
                    false,
                    1,
                    1,
                );
                report(count);
                return;
            }
        }
        // A port page, a grafted tab: nothing here is text to search.
        self.results.hide();
        report(0);
    }

    /// A hit was selected in the listing: show it in the document — the
    /// match selected in the buffer and scrolled into view.
    fn reveal_hit(self: &Rc<Self>, target: &crate::results::Target) {
        let query = self
            .search
            .borrow()
            .as_ref()
            .and_then(|s| s.upgrade())
            .map(|s| s.query())
            .unwrap_or_default();
        match target {
            crate::results::Target::File { path, line } => {
                let page = self.pages.borrow().get(path).cloned();
                let Some(page) = page else {
                    self.open_at(path, Some(*line));
                    return;
                };
                if self.tabs().selected_page().as_ref() != Some(&page.page) {
                    self.tabs().set_selected_page(&page.page);
                }
                let buffer = &page.buffer;
                let Some(mut start) = buffer.iter_at_line(line.saturating_sub(1) as i32) else {
                    return;
                };
                let mut end = start;
                if !end.ends_line() {
                    end.forward_to_line_end();
                }
                let text = buffer.text(&start, &end, false);
                if let Some(&(from, to)) = query.ranges(&text).first() {
                    start.set_line_offset(text[..from].chars().count() as i32);
                    end = start;
                    end.forward_chars(text[from..to].chars().count() as i32);
                }
                // Coloured, not selected: a selection in an unfocused view
                // is the theme's faintest grey, and the caret would move.
                crate::palette::highlight_range(buffer.upcast_ref(), &start, &end);
                page.view.scroll_to_iter(&mut start, 0.2, false, 0.0, 0.0);
                // The source scrolled alone, under a preview that stayed
                // where it was (David, 2026-12-13: "Choosing these doesn't
                // jump to the right spot in the MD preview").
                self.reveal_in_preview(path, &page, *line);
            }
            crate::results::Target::PdfPage { page } => {
                if let Some(surface) = self.selected_surface() {
                    if let SurfaceKind::View(view) = &surface.kind {
                        view.find(&query, *page);
                    }
                }
            }
            crate::results::Target::Log { line } => {
                if let Some(surface) = self.selected_surface() {
                    if let SurfaceKind::Log(log, _) | SurfaceKind::Task(log, _) = &surface.kind {
                        log.highlight_line(*line, &query);
                    }
                }
            }
            _ => {}
        }
    }

    /// The next hit in the document on screen, wrapping: a second click on
    /// its row in the flank.
    pub fn step_results(&self) -> bool {
        self.results.step_cycle()
    }

    /// If `path` is the file on screen and its listing is open, step to the
    /// next hit and say so; otherwise say no, and the caller opens it.
    pub fn step_in(&self, path: &Path) -> bool {
        let on_screen = self
            .tabs()
            .selected_page()
            .and_then(|tab| self.page_by_tab(&tab))
            .is_some_and(|(selected, _)| selected == path);
        on_screen && self.results.step_cycle()
    }

    /// What the selected tab is (see [`Focused`]).
    pub fn focused(&self) -> Focused {
        match self.tabs().selected_page() {
            None => Focused::Other,
            Some(tab) => {
                if let Some((path, _)) = self.page_by_tab(&tab) {
                    Focused::File(path)
                } else if let Some((_, surface)) = self.surface_by_tab(&tab) {
                    match &surface.kind {
                        SurfaceKind::Log(_, kind) => Focused::Log(surface.env.clone(), *kind),
                        SurfaceKind::Port(page) => Focused::Port(surface.env.clone(), page.port),
                        SurfaceKind::Doc(_, key) => Focused::Doc(surface.env.clone(), key.clone()),
                        SurfaceKind::Task(_, name) => {
                            Focused::Task(surface.env.clone(), name.clone())
                        }
                        SurfaceKind::Startup(_) => Focused::Other,
                        // A file, as far as the tree is concerned: its row
                        // lights like a text tab's.
                        SurfaceKind::View(page) => Focused::File(page.path.clone()),
                    }
                } else {
                    Focused::Other
                }
            }
        }
    }

    fn sync_toggle_to_selection(self: &Rc<Self>) {
        self.announce_focus();
        // The listing is the document on screen's: a new one answers the
        // standing query afresh.
        let standing = self
            .search
            .borrow()
            .as_ref()
            .and_then(|s| s.upgrade())
            .map(|s| s.query());
        if let Some(query) = standing.filter(|q| !q.is_empty()) {
            self.answer_search(&query);
        }
        self.show_view_modes();
        self.publish_state();
    }

    /// The selected tab's view modes, and whether they exclude one another
    /// (a file's Edit, Preview, and Changes; a port's two faces; a rendered
    /// document's two) or are one switch (a log's Follow). Preview is a
    /// Markdown file's only; a viewer and a plain document have none.
    fn view_modes_of_selection(self: &Rc<Self>) -> (Vec<ViewMode>, bool) {
        let mode = |label: &str, icon: &'static str, current: bool, act: Rc<dyn Fn()>| ViewMode {
            label: label.to_string(),
            icon,
            current,
            act,
        };
        if let Some(surface) = self.selected_surface() {
            return match &surface.kind {
                SurfaceKind::Port(page) => (
                    [
                        crate::portview::PortFace::Browser,
                        crate::portview::PortFace::Rest,
                    ]
                    .into_iter()
                    .map(|face| {
                        let page = page.clone();
                        mode(
                            face.label(),
                            face.icon(),
                            page.face() == face,
                            Rc::new(move || page.set_face(face)),
                        )
                    })
                    .collect(),
                    true,
                ),
                SurfaceKind::Log(page, _) | SurfaceKind::Task(page, _) => {
                    let following = page.is_following();
                    let page = page.clone();
                    (
                        vec![mode(
                            "Follow",
                            "go-bottom-symbolic",
                            following,
                            Rc::new(move || page.set_follow(!page.is_following())),
                        )],
                        false,
                    )
                }
                // The startup page's switch is its log's: the one on screen
                // under the checklist.
                SurfaceKind::Startup(startup) => {
                    let log = startup.current_log();
                    (
                        vec![mode(
                            "Follow",
                            "go-bottom-symbolic",
                            log.is_following(),
                            Rc::new(move || log.set_follow(!log.is_following())),
                        )],
                        false,
                    )
                }
                SurfaceKind::Doc(page, _) if page.has_faces() => {
                    let source = page.showing_source();
                    (
                        [
                            ("Preview", DOC_PREVIEW_ICON, false),
                            ("Markdown", DOC_SOURCE_ICON, true),
                        ]
                        .into_iter()
                        .map(|(label, icon, face)| {
                            let (editor, page) = (Rc::downgrade(self), page.clone());
                            mode(
                                label,
                                icon,
                                source == face,
                                Rc::new(move || {
                                    page.show_source(face);
                                    if let Some(editor) = editor.upgrade() {
                                        editor.doc_source.set(face);
                                    }
                                }),
                            )
                        })
                        .collect(),
                        true,
                    )
                }
                SurfaceKind::Doc(..) | SurfaceKind::View(_) => (Vec::new(), true),
            };
        }
        let Some((path, page)) = self.selected() else {
            return (Vec::new(), true);
        };
        let is_md = has_preview(&path);
        let changes = page.changes_view.get();
        let preview = is_md && !page.raw_source.get() && !changes;
        let file_mode = |name: &'static str| -> Rc<dyn Fn()> {
            let weak = Rc::downgrade(self);
            Rc::new(move || {
                let Some(editor) = weak.upgrade() else { return };
                let Some((path, page)) = editor.selected() else {
                    return;
                };
                match name {
                    "edit" | "preview" => {
                        page.raw_source.set(name == "edit");
                        editor.set_changes_view(&path, &page, false);
                        editor.refresh_markdown_mode(&path, &page);
                    }
                    _ => editor.set_changes_view(&path, &page, true),
                }
            })
        };
        let mut modes = vec![mode(
            "Edit",
            "document-edit-symbolic",
            !changes && !preview,
            file_mode("edit"),
        )];
        if is_md {
            modes.push(mode(
                "Preview",
                "x-office-document-symbolic",
                preview,
                file_mode("preview"),
            ));
        }
        modes.push(mode(
            "Changes",
            "view-dual-symbolic",
            changes,
            file_mode("changes"),
        ));
        (modes, true)
    }

    /// The keyboard to the selected tab's document, as its face is now —
    /// after a control on the tab bar was used (David, 2026-10-20: "After I
    /// select single/continuous or a zoom level (or anything else in that
    /// bar), focus should return to the doc").
    fn focus_document(&self) {
        if let Some(surface) = self.selected_surface() {
            match &surface.kind {
                SurfaceKind::View(page) => page.focus(),
                _ => {
                    surface
                        .tab
                        .child()
                        .child_focus(gtk::DirectionType::TabForward);
                }
            }
            return;
        }
        let Some((_, page)) = self.selected() else {
            return;
        };
        match page.stack.visible_child_name().as_deref() {
            Some("edit") => {
                page.view.grab_focus();
            }
            Some("image") => {
                if let Some(image) = page.svg.borrow().as_ref() {
                    image.scroller.grab_focus();
                }
            }
            Some("web") => {
                if let Some(html) = page.html.borrow().as_ref() {
                    html.view.grab_focus();
                }
            }
            _ => {
                if let Some(face) = page.stack.visible_child() {
                    face.child_focus(gtk::DirectionType::TabForward);
                }
            }
        }
    }

    /// The selected tab's own controls for the bar's left: a viewer's zoom
    /// (a PDF's with its layout), or an SVG's preview's.
    fn view_tools_of_selection(&self) -> Option<gtk::Widget> {
        if let Some(surface) = self.selected_surface() {
            return match &surface.kind {
                SurfaceKind::View(page) => page.tools(),
                _ => None,
            };
        }
        let (path, page) = self.selected()?;
        // A text file's wrap, on its source face.
        if is_text_file(&path) && !page.changes_view.get() {
            let wrap = gtk::ToggleButton::builder()
                .icon_name("view-wrapped-symbolic")
                .tooltip_text("Wrap lines")
                .focus_on_click(false)
                .active(page.view.wrap_mode() != gtk::WrapMode::None)
                .build();
            let view = page.view.downgrade();
            wrap.connect_toggled(move |wrap| {
                let Some(view) = view.upgrade() else { return };
                LAST_WRAP.with(|last| last.set(wrap.is_active()));
                view.set_wrap_mode(wrap_mode(wrap.is_active()));
                view.grab_focus();
            });
            return Some(wrap.upcast());
        }
        if !is_svg(&path) || !self.wysiwyg_active(&path, &page) || page.changes_view.get() {
            return None;
        }
        let tools = page.svg.borrow().as_ref()?.tools.clone();
        Some(tools.upcast())
    }

    /// The view bar, for the selected tab: its modes as toggles — linked
    /// and one at a time when they exclude one another — or no bar.
    fn show_view_modes(self: &Rc<Self>) {
        while let Some(child) = self.view_modes.first_child() {
            self.view_modes.remove(&child);
        }
        let (modes, exclusive) = self.view_modes_of_selection();
        while let Some(child) = self.view_tools.first_child() {
            self.view_tools.remove(&child);
        }
        let tools = self.view_tools_of_selection();
        if let Some(tools) = &tools {
            if let Some(parent) = tools.parent().and_downcast::<gtk::Box>() {
                parent.remove(tools);
            }
            self.view_tools.append(tools);
        }
        self.view_tools.set_visible(tools.is_some());
        self.view_modes.set_visible(!modes.is_empty());
        if exclusive {
            self.view_modes.add_css_class("linked");
        } else {
            self.view_modes.remove_css_class("linked");
        }
        let mut first: Option<gtk::ToggleButton> = None;
        for mode in modes {
            // A click does not take the keyboard from the document; the
            // document is given it again once the mode has changed it.
            let button = gtk::ToggleButton::builder()
                .icon_name(mode.icon)
                .tooltip_text(&mode.label)
                .focus_on_click(false)
                .build();
            if exclusive {
                match &first {
                    Some(first) => button.set_group(Some(first)),
                    None => first = Some(button.clone()),
                }
            }
            button.set_active(mode.current);
            let (weak, act) = (Rc::downgrade(self), mode.act.clone());
            button.connect_toggled(move |button| {
                // One of a group turning off as another turns on is not a
                // choice.
                if exclusive && !button.is_active() {
                    return;
                }
                act();
                // Rebuilt after this signal, not inside it: the button
                // pressed is one of the ones it removes. The mode is part
                // of what a restart puts back.
                let weak = weak.clone();
                glib::idle_add_local_once(move || {
                    if let Some(editor) = weak.upgrade() {
                        editor.sync_toggle_to_selection();
                        editor.focus_document();
                    }
                });
            });
            self.view_modes.append(&button);
        }
    }

    fn surface_by_tab(&self, tab: &adw::TabPage) -> Option<(PathBuf, Rc<SurfaceEntry>)> {
        self.surfaces
            .borrow()
            .iter()
            .find(|(_, s)| s.tab == *tab)
            .map(|(key, s)| (key.clone(), s.clone()))
    }

    fn selected_surface(&self) -> Option<Rc<SurfaceEntry>> {
        let selected = self.tabs().selected_page()?;
        self.surface_by_tab(&selected).map(|(_, s)| s)
    }

    // --- surfaces: logs and ports ---------------------------------------

    /// Open (or focus) a log as a tab: read-only, at its end, following.
    /// `seed` is what the log holds now; new lines arrive through
    /// [`Editor::append_log`].
    /// The environment's startup as a tab beside the others: offered, never
    /// put in front, and holding nothing. The editor, the tree, and the
    /// composer are the user's while the environment comes up
    /// (docs/spikes/async-bringup.md, "The window is the user's from the
    /// first frame"), so the tab is selected only by a click, or by being
    /// the only thing open. It wears a spinner while the start is under
    /// way, and closes whenever the user closes it; closed, it stays so
    /// for the rest of that start, unless the start fails, which offers it
    /// again, marked for attention. Asked again as the start goes on, it
    /// only restyles the tab. It held the strip until 2026-12-11, the other
    /// tabs dimmed (David, 2026-09-22), and stayed pinned and unclosable
    /// while busy until 2026-12-12 (David: "this ends ... any exclusivity
    /// for the env build tab").
    pub fn show_startup(self: &Rc<Self>, page: Rc<crate::startup::StartupPage>) {
        if let Some(held) = self.startup_held.borrow_mut().as_mut() {
            *held = Some(page);
            return;
        }
        // The page offered as a tab gives its widget to the one in front.
        self.withdraw_offered_startup(&page);
        let existing = self.startup_tab.borrow().clone();
        if existing.is_none() && self.startup_closed.get() {
            if !page.failed() {
                return;
            }
            self.startup_closed.set(false);
        }
        let tab = match existing {
            Some(tab) => {
                self.bring_into_strip(&tab);
                tab
            }
            None => {
                release_from_closed_tab(&page.widget);
                let tab = self.tabs().append(&page.widget);
                tab.set_title("Environment");
                tab.set_icon(Some(&gtk::gio::ThemedIcon::new(STARTUP_ICON)));
                {
                    let (vm_log, build_log) = page.logs();
                    for log in [vm_log, build_log] {
                        let weak = Rc::downgrade(self);
                        log.set_on_follow_changed(move |_| {
                            if let Some(editor) = weak.upgrade() {
                                editor.sync_toggle_to_selection();
                            }
                        });
                    }
                }
                self.surfaces.borrow_mut().insert(
                    PathBuf::from(STARTUP_KEY),
                    Rc::new(SurfaceEntry {
                        tab: tab.clone(),
                        env: taste_core::environment::EnvironmentId::primary(),
                        kind: SurfaceKind::Startup(page.clone()),
                    }),
                );
                *self.startup_tab.borrow_mut() = Some(tab.clone());
                tab
            }
        };
        let failed = page.failed();
        let busy = startup_busy(&page);
        tab.set_tooltip(if failed {
            "The environment's startup failed: what went wrong, and what stands in"
        } else {
            "The environment's startup: what is done and what is still to do"
        });
        tab.set_loading(busy);
        if failed && !tab.is_selected() {
            tab.set_needs_attention(true);
        }
        self.sync_toggle_to_selection();
    }

    /// Hold a start out of the strip while the last session's tabs reopen,
    /// and, `false`, let it in: as a tab behind them, if it is still
    /// starting, or in front of an editor nothing reopened into. A start
    /// asked for first landed in an empty strip, which put it in front, and
    /// the tabs reopening a moment later put it behind, and a warm start's
    /// end a few seconds after closed it — a flash of a page that had
    /// nothing to say (David, 2026-12-20: "I saw a flash of the rebuild
    /// tab, and that was ugly").
    pub fn hold_startup(self: &Rc<Self>, hold: bool) {
        if hold {
            self.startup_held.borrow_mut().get_or_insert(None);
            return;
        }
        let held = self.startup_held.borrow_mut().take().flatten();
        if let Some(page) = held.filter(|p| p.failed() || (p.underway() && !p.settled())) {
            self.show_startup(page);
        }
    }

    /// `env`'s startup page as a tab beside the others, the selection left
    /// where it is: what its environment is doing while nothing is blocked
    /// — a move getting ready while it runs on, or one that failed and
    /// left it running where it was (David, 2026-10-29: "provide the tab,
    /// not force a switch to it"), or a rebuild, from its build beside the
    /// running container to the swap's end. While the work is under way it
    /// is pinned, its spinner in the icon's place, and cannot be closed
    /// (David: "Don't let the tab be closed if it's busy. You can even pin
    /// it if you want"; `StartupPage::holds_tab`); a failure unpins it,
    /// marked for attention, to be read and closed. Asked again as the work
    /// goes on, it only restyles the tab. Nothing while a start holds the
    /// strip.
    pub fn offer_startup(
        self: &Rc<Self>,
        env: &taste_core::environment::EnvironmentId,
        page: Rc<crate::startup::StartupPage>,
    ) {
        if self.startup_tab.borrow().is_some() {
            return;
        }
        let failed = page.offer_failed();
        let key = offered_startup_key(env);
        let existing = self.surfaces.borrow().get(&key).map(|s| s.tab.clone());
        let tab = match existing {
            Some(tab) => tab,
            None => {
                release_from_closed_tab(&page.widget);
                let tab = self.tabs().append(&page.widget);
                self.tabs().reorder_page(&tab, self.tabs().n_pinned_pages());
                tab.set_title("Environment");
                tab.set_icon(Some(&gtk::gio::ThemedIcon::new(STARTUP_ICON)));
                self.surfaces.borrow_mut().insert(
                    key.clone(),
                    Rc::new(SurfaceEntry {
                        tab: tab.clone(),
                        env: env.clone(),
                        kind: SurfaceKind::Startup(page.clone()),
                    }),
                );
                tab
            }
        };
        tab.set_tooltip(page.offer_tooltip());
        let busy = page.holds_tab();
        // A build's tab is the hammer over its progress; anything else
        // offered — a move getting ready — keeps the spinner.
        if page.build_glyph().is_some() {
            tab.set_loading(false);
            self.draw_build(&key, &tab, &page);
        } else {
            tab.set_loading(busy);
            tab.set_icon(Some(&gtk::gio::ThemedIcon::new(STARTUP_ICON)));
        }
        if tab.is_pinned() != busy {
            if let Some(view) = self.view_of(&tab) {
                view.set_page_pinned(&tab, busy);
                // Unpinned, it leads the others rather than trailing them.
                if !busy {
                    view.reorder_page(&tab, view.n_pinned_pages());
                }
            }
        }
        if failed && !tab.is_selected() {
            tab.set_needs_attention(true);
        }
    }

    /// `page`'s build drawn on `tab` for as long as it is under way
    /// ([`build_icon`]); the next offer sets whatever glyph comes after. One
    /// timer per tab, and none once the tab or the page is gone. The icon is
    /// set only when it changes, which a measured build's does every
    /// fourteenth of its time.
    fn draw_build(
        self: &Rc<Self>,
        key: &std::path::Path,
        tab: &adw::TabPage,
        page: &Rc<crate::startup::StartupPage>,
    ) {
        let shown = RefCell::new(String::new());
        let draw = move |tab: &adw::TabPage, glyph| {
            // Off the clock, so a second offer carries the glide on.
            let tick = glib::monotonic_time() / BUILD_TICK.as_micros() as i64;
            let icon = build_icon(
                glyph,
                tick as usize,
                adw::is_animations_enabled(&tab.child()),
            );
            if *shown.borrow() != icon {
                tab.set_icon(Some(&gtk::gio::ThemedIcon::new(&icon)));
                shown.replace(icon);
            }
        };
        if let Some(glyph) = page.build_glyph() {
            draw(tab, glyph);
        }
        if !self.drawn_builds.borrow_mut().insert(key.to_path_buf()) {
            return;
        }
        let editor = Rc::downgrade(self);
        let tab = tab.downgrade();
        let page = Rc::downgrade(page);
        let key = key.to_path_buf();
        glib::timeout_add_local(BUILD_TICK, move || {
            let Some(editor) = editor.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let at_work = tab.upgrade().zip(page.upgrade()).and_then(|(tab, page)| {
                let offered = editor
                    .surfaces
                    .borrow()
                    .get(&key)
                    .is_some_and(|s| s.tab == tab);
                Some((tab, page.build_glyph().filter(|_| offered)?))
            });
            let Some((tab, glyph)) = at_work else {
                editor.drawn_builds.borrow_mut().remove(&key);
                return glib::ControlFlow::Break;
            };
            draw(&tab, glyph);
            glib::ControlFlow::Continue
        });
    }

    /// The startup's tab selected, a start's or a move's offered one, as a
    /// click on it does; `false` when `env` has no such tab.
    pub fn select_startup(&self, env: &taste_core::environment::EnvironmentId) -> bool {
        let tab = self.startup_tab.borrow().clone().or_else(|| {
            self.surfaces
                .borrow()
                .get(&offered_startup_key(env))
                .map(|s| s.tab.clone())
        });
        match tab {
            Some(tab) => {
                self.tabs().set_selected_page(&tab);
                true
            }
            None => false,
        }
    }

    /// Whether `page` is on a tab offered beside the others
    /// ([`Self::offer_startup`]) rather than a start's own.
    pub fn startup_offered(&self, page: &Rc<crate::startup::StartupPage>) -> bool {
        self.surfaces.borrow().iter().any(|(key, s)| {
            *key == offered_startup_key(&s.env)
                && matches!(&s.kind, SurfaceKind::Startup(p) if Rc::ptr_eq(p, page))
        })
    }

    /// Whether `env`'s offered startup tab is pinned, and so has no close
    /// button; `None` when none is offered. The probe's way to say so.
    #[doc(hidden)]
    pub fn offered_startup_pinned(
        &self,
        env: &taste_core::environment::EnvironmentId,
    ) -> Option<bool> {
        self.surfaces
            .borrow()
            .get(&offered_startup_key(env))
            .map(|s| s.tab.is_pinned())
    }

    /// The offered tab that shows `page`, closed, as a start's is once it
    /// has lingered on ready.
    pub fn withdraw_startup_offer(&self, page: &Rc<crate::startup::StartupPage>) {
        self.withdraw_offered_startup(page);
    }

    /// The offered tab that shows `page`, closed, wherever it is.
    fn withdraw_offered_startup(&self, page: &Rc<crate::startup::StartupPage>) {
        let offered: Vec<(PathBuf, adw::TabPage)> = self
            .surfaces
            .borrow()
            .iter()
            .filter(|(key, s)| {
                **key == offered_startup_key(&s.env)
                    && matches!(&s.kind, SurfaceKind::Startup(p) if Rc::ptr_eq(p, page))
            })
            .map(|(key, s)| (key.clone(), s.tab.clone()))
            .collect();
        for (key, tab) in offered {
            // Forgotten first, so the close handler does not hold it for
            // its work, and unpinned, since a pinned page does not close.
            self.surfaces.borrow_mut().remove(&key);
            if let Some(view) = self.view_of(&tab) {
                view.set_page_pinned(&tab, false);
                view.close_page(&tab);
            }
        }
    }

    /// The start is over: the tab goes, and the next start offers it again.
    pub fn hide_startup(self: &Rc<Self>) {
        if let Some(held) = self.startup_held.borrow_mut().as_mut() {
            *held = None;
        }
        self.startup_closed.set(false);
        let Some(tab) = self.startup_tab.borrow_mut().take() else {
            return;
        };
        self.surfaces
            .borrow_mut()
            .remove(&PathBuf::from(STARTUP_KEY));
        self.bring_into_strip(&tab);
        self.tabs().close_page(&tab);
        self.sync_toggle_to_selection();
    }

    /// Whether `tab` is in the strip on screen, rather than stowed with an
    /// environment or gone.
    fn in_strip(&self, tab: &adw::TabPage) -> bool {
        (0..self.tabs().n_pages()).any(|index| self.tabs().nth_page(index) == *tab)
    }

    /// Put `tab` back in the strip, first, from the environment it was
    /// stowed with — a startup tab a build before `aim_at` passed it over
    /// carried off — and out of that environment's record of its tabs.
    fn bring_into_strip(&self, tab: &adw::TabPage) {
        if self.in_strip(tab) {
            return;
        }
        if let Some(view) = self.view_of(tab) {
            view.transfer_page(tab, &self.tabs(), 0);
        }
    }

    pub fn open_log(
        self: &Rc<Self>,
        env: &taste_core::environment::EnvironmentId,
        kind: crate::logview::LogKind,
        seed: Vec<String>,
    ) {
        let key = log_key(env, kind);
        if let Some(existing) = self.surfaces.borrow().get(&key) {
            self.tabs().set_selected_page(&existing.tab);
            return;
        }
        let page = crate::logview::LogPage::new(kind, env.as_str(), &seed);
        let tab = self.tabs().append(&page.widget);
        tab.set_title(&if kind.per_environment() && !env.is_primary() {
            format!("{} log · {env}", kind.title())
        } else {
            format!("{} log", kind.title())
        });
        tab.set_icon(Some(&gtk::gio::ThemedIcon::new(crate::logview::LOG_ICON)));
        tab.set_tooltip(kind.subtitle());
        {
            // Following changed by scrolling: the menu's icon says so.
            let weak = Rc::downgrade(self);
            page.set_on_follow_changed(move |_| {
                if let Some(editor) = weak.upgrade() {
                    editor.sync_toggle_to_selection();
                }
            });
        }
        self.surfaces.borrow_mut().insert(
            key,
            Rc::new(SurfaceEntry {
                tab: tab.clone(),
                env: env.clone(),
                kind: SurfaceKind::Log(page, kind),
            }),
        );
        self.tabs().set_selected_page(&tab);
        self.sync_toggle_to_selection();
    }

    /// Open (or focus) a task's output as a tab, seeded with what its run
    /// has said so far.
    /// `label`, when given, is what the tab says in place of `task NAME`:
    /// an agent's ad hoc run, whose name is an id, as it described it.
    pub fn open_task(
        self: &Rc<Self>,
        env: &taste_core::environment::EnvironmentId,
        name: &str,
        label: Option<&str>,
        seed: Vec<String>,
    ) {
        let key = task_key(env, name);
        if let Some(existing) = self.surfaces.borrow().get(&key) {
            self.tabs().set_selected_page(&existing.tab);
            return;
        }
        let shown = label.map_or_else(|| format!("task {name}"), str::to_string);
        let what = if env.is_primary() {
            shown
        } else {
            format!("{shown} · {env}")
        };
        let page = crate::logview::LogPage::titled(&what, crate::tasks::TASK_ICON, &seed);
        // A failed run's next step, where its output is being read (David,
        // 2026-09-23: "When a task has failed and I have the logs open,
        // give me a \"Prompt Agent\" button inside that log viewing tab").
        // Shown while the last run failed (`set_task_failed`).
        let prompt = page.add_action(
            "Prompt Agent",
            &format!("Hand this output to the environment's agent to find why {name} failed"),
        );
        {
            let weak = Rc::downgrade(self);
            let env = env.clone();
            let name = name.to_string();
            prompt.connect_clicked(move |_| {
                let Some(editor) = weak.upgrade() else { return };
                let hook = editor.on_prompt_task.borrow().clone();
                if let Some(hook) = hook {
                    hook(env.clone(), name.clone());
                }
            });
        }
        let tab = self.tabs().append(&page.widget);
        tab.set_title(&if env.is_primary() {
            name.to_string()
        } else {
            format!("{name} · {env}")
        });
        tab.set_icon(Some(&gtk::gio::ThemedIcon::new(crate::tasks::TASK_ICON)));
        tab.set_tooltip(&format!(
            "The output of task {name}, run in the environment"
        ));
        {
            let weak = Rc::downgrade(self);
            page.set_on_follow_changed(move |_| {
                if let Some(editor) = weak.upgrade() {
                    editor.sync_toggle_to_selection();
                }
            });
        }
        self.surfaces.borrow_mut().insert(
            key,
            Rc::new(SurfaceEntry {
                tab: tab.clone(),
                env: env.clone(),
                kind: SurfaceKind::Task(page, name.to_string()),
            }),
        );
        self.task_prompts
            .borrow_mut()
            .insert(task_key(env, name), prompt);
        self.tabs().set_selected_page(&tab);
        self.sync_toggle_to_selection();
    }

    /// Close a task's output tab, when one is open: its ad hoc run was
    /// taken off the list, and a tab of it would outlive its row.
    pub fn close_task(&self, env: &taste_core::environment::EnvironmentId, name: &str) {
        let tab = self
            .surfaces
            .borrow()
            .get(&task_key(env, name))
            .map(|surface| surface.tab.clone());
        if let Some(tab) = tab {
            match self.view_of(&tab) {
                Some(view) => view.close_page(&tab),
                None => self.tabs().close_page(&tab),
            }
        }
    }

    /// Whether a task's last run failed, for its tab's Prompt Agent.
    pub fn set_task_failed(
        &self,
        env: &taste_core::environment::EnvironmentId,
        name: &str,
        failed: bool,
    ) {
        if let Some(button) = self.task_prompts.borrow().get(&task_key(env, name)) {
            button.set_visible(failed);
        }
    }

    /// What a failed task's Prompt Agent does: the window hands the run's
    /// output to that environment's agent.
    pub fn set_on_prompt_task(
        &self,
        hook: impl Fn(taste_core::environment::EnvironmentId, String) + 'static,
    ) {
        *self.on_prompt_task.borrow_mut() = Some(Rc::new(hook));
    }

    /// New lines for a task's output, when its tab is open.
    pub fn append_task(
        &self,
        env: &taste_core::environment::EnvironmentId,
        name: &str,
        lines: &[String],
    ) {
        if let Some(surface) = self.surfaces.borrow().get(&task_key(env, name)) {
            if let SurfaceKind::Task(page, _) = &surface.kind {
                page.append(lines);
            }
        }
    }

    /// New lines for a log, wherever its tab is (on screen or stowed).
    pub fn append_log(
        &self,
        env: &taste_core::environment::EnvironmentId,
        kind: crate::logview::LogKind,
        lines: &[String],
    ) {
        for surface in self.surfaces.borrow().values() {
            if let SurfaceKind::Log(page, page_kind) = &surface.kind {
                if *page_kind == kind && (!kind.per_environment() || surface.env == *env) {
                    page.append(lines);
                }
            }
        }
    }

    /// Open (or focus) a forwarded port as a tab. `forwarded` is the host
    /// ports of every port `env` forwards, which its page may reach.
    pub fn open_port(
        self: &Rc<Self>,
        env: &taste_core::environment::EnvironmentId,
        spec: taste_devcontainer::config::PortSpec,
        forwarded: Vec<u16>,
        facts: crate::portview::PortFacts,
    ) {
        let key = port_key(env, spec.port);
        if let Some(existing) = self.surfaces.borrow().get(&key) {
            self.tabs().set_selected_page(&existing.tab);
            return;
        }
        let page = crate::portview::PortPage::new(
            env.as_str(),
            spec.clone(),
            forwarded,
            self.workspace.passkeys.clone(),
            facts,
        );
        page.set_on_new_tab(self.port_new_tab_hook(env));
        {
            // The problems list's Prompt Agent: to the agent of the
            // environment the port is forwarded from, as a notebook's goes.
            let weak = Rc::downgrade(self);
            let env = env.clone();
            page.set_on_prompt_agent(Rc::new(move |prompt, attachment| {
                let Some(editor) = weak.upgrade() else { return };
                let hook = editor.on_prompt_agent.borrow().clone();
                if let Some(hook) = hook {
                    hook(env.clone(), prompt, Some(attachment));
                }
            }));
        }
        let tab = self.tabs().append(&page.widget);
        tab.set_title(&if env.is_primary() {
            spec.title()
        } else {
            format!("{} · {env}", spec.title())
        });
        tab.set_icon(Some(&gtk::gio::ThemedIcon::new(crate::portview::PORT_ICON)));
        tab.set_tooltip(&format!("{}\nForwarded from {env}", spec.url()));
        self.surfaces.borrow_mut().insert(
            key,
            Rc::new(SurfaceEntry {
                tab: tab.clone(),
                env: env.clone(),
                kind: SurfaceKind::Port(page),
            }),
        );
        self.tabs().set_selected_page(&tab);
        self.sync_toggle_to_selection();
    }

    /// What a port's browser calls to put a page it opened — a link to a
    /// new window, a middle-click, a Ctrl+click — in a tab of its own.
    fn port_new_tab_hook(
        self: &Rc<Self>,
        env: &taste_core::environment::EnvironmentId,
    ) -> crate::portview::NewTabHook {
        let weak = Rc::downgrade(self);
        let env = env.clone();
        Rc::new(move |page| {
            if let Some(editor) = weak.upgrade() {
                editor.open_port_page(&env, page);
            }
        })
    }

    /// A page a port's browser opened, in a tab beside the one it was
    /// opened from, named by its page's title as it comes.
    fn open_port_page(
        self: &Rc<Self>,
        env: &taste_core::environment::EnvironmentId,
        page: Rc<crate::portview::PortPage>,
    ) {
        static OPENED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = OPENED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let key = port_key(env, page.port).join(format!("tab-{n}"));
        let position = self
            .tabs()
            .selected_page()
            .map_or(self.tabs().n_pages(), |selected| {
                self.tabs().page_position(&selected) + 1
            });
        let tab = self.tabs().insert(&page.widget, position);
        tab.set_title(&page.title());
        tab.set_icon(Some(&gtk::gio::ThemedIcon::new(crate::portview::PORT_ICON)));
        tab.set_tooltip(&format!(
            "A page of port {}, forwarded from {env}",
            page.port
        ));
        {
            let tab = tab.downgrade();
            page.set_on_title(move |title| {
                if let Some(tab) = tab.upgrade() {
                    tab.set_title(title);
                }
            });
        }
        self.surfaces.borrow_mut().insert(
            key,
            Rc::new(SurfaceEntry {
                tab: tab.clone(),
                env: env.clone(),
                kind: SurfaceKind::Port(page),
            }),
        );
        self.tabs().set_selected_page(&tab);
        self.sync_toggle_to_selection();
    }

    /// Open (or focus) a document a chat step showed in brief — the whole
    /// of a prompt, a response, a command with its output, an edit — as a
    /// read-only tab in `env`'s set (chatdoc.rs). `key` is the step's own,
    /// so a second click finds the tab the first one opened.
    /// TASTE_PROBE_CHECK only: rendered documents open on their Markdown
    /// from here on (`TASTE_PROBE_DOC=source`), as they do once the reader
    /// has chosen it.
    pub fn open_documents_on_source(&self) {
        self.doc_source.set(true);
    }

    pub fn open_document(
        self: &Rc<Self>,
        env: &taste_core::environment::EnvironmentId,
        key: &str,
        doc: crate::chatdoc::Document,
    ) {
        let step_key = key.to_string();
        let key = PathBuf::from(format!("doc:{env}")).join(key);
        // Open already: in front, as it is — unless what the step holds
        // now is more than the tab shows (a response opened while it was
        // still streaming), which is drawn again in the tab's place, or
        // the tab would keep the response cut where it was first opened.
        let stale = match self.surfaces.borrow().get(&key) {
            Some(existing) => match &existing.kind {
                SurfaceKind::Doc(page, _) if !page.doc.same_content(&doc) => {
                    Some(existing.tab.clone())
                }
                _ => {
                    self.tabs().set_selected_page(&existing.tab);
                    return;
                }
            },
            None => None,
        };
        let position = stale.as_ref().map(|tab| {
            let position = self.tabs().page_position(tab);
            self.tabs().close_page(tab);
            position
        });
        let events = self.workspace.events.clone();
        let on_link: Rc<dyn Fn(&str)> = Rc::new(move |url: &str| {
            events.publish(taste_core::Event::OpenUrlRequested(url.to_string()));
        });
        let page = crate::chatdoc::DocPage::new(&doc, on_link);
        page.show_source(self.doc_source.get());
        let tab = match position {
            Some(position) => self.tabs().insert(&page.widget, position),
            None => self.tabs().append(&page.widget),
        };
        tab.set_title(&if env.is_primary() {
            doc.title()
        } else {
            format!("{} · {env}", doc.title())
        });
        tab.set_icon(Some(&gtk::gio::ThemedIcon::new(page.icon)));
        tab.set_tooltip(&doc.tooltip());
        self.surfaces.borrow_mut().insert(
            key,
            Rc::new(SurfaceEntry {
                tab: tab.clone(),
                env: env.clone(),
                kind: SurfaceKind::Doc(page, step_key),
            }),
        );
        self.tabs().set_selected_page(&tab);
        self.sync_toggle_to_selection();
    }

    /// A submodule's change, opened as a document: the commits between the
    /// one its parent records and the one it is at, and each file that
    /// differs (`crate::submodule_diff`), read off the main thread. The
    /// tab is keyed by the two commits, so a second click on the same
    /// change finds it and a new commit opens its own.
    pub fn open_submodule_changes(self: &Rc<Self>, path: &Path) {
        let files = files_among(path, &self.access());
        let env = self
            .owning_environment(path)
            .map(|(env, _)| env)
            .unwrap_or_else(taste_core::environment::EnvironmentId::primary);
        let events = self.workspace.events.clone();
        let weak = Rc::downgrade(self);
        let path = path.to_path_buf();
        glib::spawn_future_local(async move {
            let read = path.clone();
            let loaded = crate::runtime::runtime()
                .spawn_blocking(move || crate::submodule_diff::load(&files, &read))
                .await;
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            match loaded {
                Ok(Ok((doc, want, have))) => {
                    if let Some(editor) = weak.upgrade() {
                        let key = format!("submodule-{name}-{want}-{have}");
                        editor.open_document(&env, &key, doc);
                    }
                }
                Ok(Err(why)) => events.publish(taste_core::Event::Toast(format!(
                    "Cannot show {name}'s changes: {why}"
                ))),
                Err(_) => {}
            }
        });
    }

    /// What the window's probe found out about a port with a tab open.
    pub fn set_port_facts(
        &self,
        env: &taste_core::environment::EnvironmentId,
        port: u16,
        facts: &crate::portview::PortFacts,
    ) {
        // Every tab of the port: its own, and the pages opened from it.
        for surface in self.surfaces.borrow().values() {
            if let SurfaceKind::Port(page) = &surface.kind {
                if surface.env == *env && page.port == port {
                    page.set_facts(facts);
                }
            }
        }
    }

    /// TASTE_PROBE_CHECK only: pose the port tab — its REST face at work,
    /// or, given a state, the browser face over the error page that state
    /// explains (`TASTE_PROBE_PORT`).
    #[doc(hidden)]
    pub fn seed_port_for_probe(
        &self,
        env: &taste_core::environment::EnvironmentId,
        port: u16,
        state: Option<crate::portview::PortState>,
    ) {
        if let Some(surface) = self.surfaces.borrow().get(&port_key(env, port)) {
            if let SurfaceKind::Port(page) = &surface.kind {
                match state {
                    Some(state) => page.seed_state_for_probe(state),
                    None => page.seed_for_probe(),
                }
            }
        }
    }

    /// TASTE_PROBE_CHECK only: bring the port tab to the front. A file
    /// opened beside it lands later (its read is off-thread) and would
    /// otherwise be the selected tab in the frame.
    #[doc(hidden)]
    pub fn select_port_for_probe(
        self: &Rc<Self>,
        env: &taste_core::environment::EnvironmentId,
        port: u16,
    ) {
        if let Some(surface) = self.surfaces.borrow().get(&port_key(env, port)) {
            self.tabs().set_selected_page(&surface.tab);
        }
        self.sync_toggle_to_selection();
    }

    /// Open (or focus) a file, optionally jumping to a 1-based line. Never
    /// discards anything: each file keeps its own buffer until its tab is
    /// explicitly closed.
    pub fn open_at(self: &Rc<Self>, path: &Path, line: Option<u32>) {
        self.open_with(path, line, false, false);
    }

    /// Open `path` in its own environment's tab set without moving the
    /// panes: what a restart restores, which nobody is waiting to look at.
    /// Restored tabs that finished opening after the user had gone to
    /// another environment took them back to Personal, once per tab still
    /// on its way (2026-10-24).
    pub fn open_in_background(self: &Rc<Self>, path: &Path, line: Option<u32>) {
        self.open_with(path, line, false, true);
    }

    /// Whether an open the user asked for from `asked_on` still takes the
    /// panes to the file's environment: it does while they are where they
    /// were when it was asked for. One that finished after the user moved
    /// is no longer what they are looking for.
    fn still_wanted(
        &self,
        asked_on: &taste_core::environment::EnvironmentId,
        background: bool,
    ) -> bool {
        !background && *self.aimed.borrow() == *asked_on
    }

    /// TASTE_PROBE_LINK only: the page in view of the PDF in front, said
    /// once its document is up — or, for a Markdown document, the face
    /// it is on, the source line `line` asked for, and what the preview
    /// shows at its top and where a line asked for is put.
    #[doc(hidden)]
    pub fn say_page_for_probe(self: &Rc<Self>, line: Option<u32>) {
        // A line's place is said before the next link of a probe that
        // opens several three seconds apart; a PDF's page once its
        // document is up.
        let wait = if line.is_some() { 2500 } else { 4000 };
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_millis(wait), move || {
            let Some(editor) = weak.upgrade() else { return };
            if let Some((path, page)) = editor.selected().filter(|(path, _)| is_markdown(path)) {
                let asked = line
                    .and_then(|line| {
                        let start = page.buffer.iter_at_line(line as i32 - 1)?;
                        let mut end = start;
                        if !end.ends_line() {
                            end.forward_to_line_end();
                        }
                        Some(start.slice(&end).chars().take(60).collect::<String>())
                    })
                    .unwrap_or_default();
                let face = page.stack.visible_child_name().unwrap_or_default();
                let cursor = page.buffer.iter_at_mark(&page.buffer.get_insert()).line() + 1;
                println!(
                    "link probe: {} L{} «{asked}» on {face}, source cursor L{cursor}; {}",
                    path.file_name().unwrap_or_default().to_string_lossy(),
                    line.unwrap_or(0),
                    page.doc.view_for_probe(line)
                );
                return;
            }
            let Some(surface) = editor.selected_surface() else {
                println!("link probe: no viewer in front");
                return;
            };
            if let SurfaceKind::View(page) = &surface.kind {
                page.say_page_for_probe();
            }
        });
    }

    /// Open `path` at a place in it (`taste_core::anchor`): a line, or a
    /// PDF's page, which its viewer turns to — what a link an agent wrote
    /// opens (`[slide 3](deck/main.pdf#page=3)`).
    pub fn open_anchored(self: &Rc<Self>, path: &Path, at: Option<taste_core::anchor::Anchor>) {
        use taste_core::anchor::Anchor;
        match (at, crate::viewer::kind_for(path)) {
            (Some(Anchor::Page(page)), Some(kind)) => {
                self.open_viewer(path, kind, Some(page), false)
            }
            (at, _) => self.open_at(path, at.and_then(Anchor::line)),
        }
    }

    /// TASTE_PROBE_CHECK only: open a markdown file and put it on its
    /// preview face once it has loaded — the way to see the preview's
    /// rendering, images included, in a shot (`TASTE_PROBE_PREVIEW`).
    #[doc(hidden)]
    pub fn open_preview_for_probe(self: &Rc<Self>, path: PathBuf) {
        self.open_at(&path, None);
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_millis(900), move || {
            let Some(editor) = weak.upgrade() else { return };
            // `TASTE_PROBE_FOCUS=1`: a control on the tab bar used — the
            // zoom menu opened and closed where there is one, else another
            // mode's toggle — and where the keyboard is after, printed.
            if std::env::var("TASTE_PROBE_FOCUS").is_ok() {
                let weak = Rc::downgrade(&editor);
                glib::timeout_add_local_once(std::time::Duration::from_millis(1500), move || {
                    let Some(editor) = weak.upgrade() else { return };
                    let say = |editor: &Rc<Editor>, after: &str| {
                        let focus = editor.widget.root().and_then(|root| root.focus());
                        println!(
                            "focus probe: after {after}, focus on {} (in the tab: {})",
                            focus
                                .as_ref()
                                .map(|w| w.type_().name().to_string())
                                .unwrap_or_else(|| "nothing".into()),
                            focus.is_some_and(|w| w.is_ancestor(&editor.tabs()))
                        );
                    };
                    let mut walk = editor.view_tools.first_child();
                    let mut menu: Option<gtk::MenuButton> = None;
                    while let Some(widget) = walk {
                        if let Some(found) = widget.downcast_ref::<gtk::MenuButton>() {
                            menu = Some(found.clone());
                            break;
                        }
                        walk = widget
                            .first_child()
                            .or_else(|| widget.next_sibling())
                            .or_else(|| widget.parent().and_then(|p| p.next_sibling()));
                    }
                    if let Some(menu) = menu {
                        menu.popup();
                        let weak = Rc::downgrade(&editor);
                        glib::timeout_add_local_once(
                            std::time::Duration::from_millis(500),
                            move || {
                                menu.popdown();
                                glib::timeout_add_local_once(
                                    std::time::Duration::from_millis(500),
                                    move || {
                                        if let Some(editor) = weak.upgrade() {
                                            say(&editor, "the zoom menu");
                                        }
                                    },
                                );
                            },
                        );
                        return;
                    }
                    let mut toggle = editor.view_modes.first_child();
                    while let Some(widget) = toggle {
                        if let Some(button) = widget.downcast_ref::<gtk::ToggleButton>() {
                            if !button.is_active() {
                                button.set_active(true);
                                break;
                            }
                        }
                        toggle = widget.next_sibling();
                    }
                    let weak = Rc::downgrade(&editor);
                    glib::timeout_add_local_once(
                        std::time::Duration::from_millis(600),
                        move || {
                            if let Some(editor) = weak.upgrade() {
                                say(&editor, "a mode's toggle");
                            }
                        },
                    );
                });
            }
            let Some(page) = editor.pages.borrow().get(&path).cloned() else {
                return;
            };
            page.raw_source.set(false);
            editor.set_changes_view(&path, &page, false);
            editor.refresh_markdown_mode(&path, &page);
            editor.sync_toggle_to_selection();
            // `TASTE_PROBE_NOTEBOOK=drag`: a notebook run, and its first
            // slider dragged (`notebook::Session::probe_drag`).
            if is_notebook(&path) && std::env::var("TASTE_PROBE_NOTEBOOK").as_deref() == Ok("drag")
            {
                if let Some(session) = page.notebook.borrow().as_ref() {
                    session.probe_drag();
                }
            }
            // `TASTE_PROBE_SELECT=1`: the preview's text selected from its
            // start further each frame, as a drag grows a selection, with
            // the frames timed (`doc_text::DocView::select_bench`), or a
            // notebook's face's longest label (`select_bench`); `=nomap`
            // with the overview strip hidden.
            // `=focus` gives the preview the keyboard as a mode's toggle
            // does (`focus_document`) and prints where it went and whether
            // anything came out selected — nothing should.
            if let Ok(mode) = std::env::var("TASTE_PROBE_SELECT") {
                let holder = page.preview_holder.clone();
                let doc = page.doc.clone();
                let markdown = !is_notebook(&path);
                let weak = Rc::downgrade(&editor);
                glib::timeout_add_local_once(std::time::Duration::from_millis(2500), move || {
                    if mode == "cells" {
                        doc.cells_for_probe();
                        return;
                    }
                    if mode == "focus" {
                        let Some(editor) = weak.upgrade() else { return };
                        editor.focus_document();
                        let focus = editor.widget.root().and_then(|root| root.focus());
                        println!(
                            "select focus: the keyboard on {} (in the preview: {}); selected: {}",
                            focus
                                .as_ref()
                                .map_or("nothing".into(), |w| w.type_().name().to_string()),
                            focus.is_some_and(|w| w == doc.view.clone().upcast::<gtk::Widget>()),
                            doc.view.buffer().has_selection(),
                        );
                        return;
                    }
                    if markdown {
                        doc.select_bench(mode == "nomap");
                    } else {
                        select_bench(&holder, mode == "nomap");
                    }
                });
            }
            // `TASTE_PROBE_PREVIEW_AT=<0..1>`: scrolled that far down once
            // its pictures are in, for the part of a long document a pane's
            // height does not reach.
            if let Some(at) = std::env::var("TASTE_PROBE_PREVIEW_AT")
                .ok()
                .and_then(|v| v.parse::<f64>().ok())
            {
                let scroller = if is_notebook(&path) {
                    page.preview_holder
                        .ancestor(gtk::ScrolledWindow::static_type())
                        .and_downcast::<gtk::ScrolledWindow>()
                } else {
                    Some(page.doc.scroller.clone())
                };
                glib::timeout_add_local_once(std::time::Duration::from_millis(2500), move || {
                    if let Some(scroller) = scroller {
                        let adjustment = scroller.vadjustment();
                        let top = (adjustment.upper() - adjustment.page_size()).max(0.0);
                        adjustment.set_value(top * at.clamp(0.0, 1.0));
                    }
                });
            }
            // `TASTE_PROBE_LISTS=1`: where each list item's marker, its
            // period, its text, and its wrapped lines stand, once the
            // preview is laid out (`DocView::lists_for_probe`).
            if std::env::var_os("TASTE_PROBE_LISTS").is_some() && !is_notebook(&path) {
                let doc = page.doc.clone();
                glib::timeout_add_local_once(std::time::Duration::from_millis(3000), move || {
                    for line in doc.lists_for_probe() {
                        println!("{line}");
                    }
                });
            }
            // `TASTE_PROBE_KEEP=<case,…>`: the reader's place through each
            // kind of refresh, before and after (`keep_probe`).
            if let Ok(cases) = std::env::var("TASTE_PROBE_KEEP") {
                let cases: Rc<Vec<String>> =
                    Rc::new(cases.split(',').map(str::to_string).collect());
                let weak = Rc::downgrade(&editor);
                let page = page.clone();
                glib::timeout_add_local_once(std::time::Duration::from_millis(3000), move || {
                    if let Some(editor) = weak.upgrade() {
                        editor.keep_probe(page, cases, 0);
                    }
                });
            }
        });
    }

    /// TASTE_PROBE_KEEP only: the reader put partway into a line of the
    /// previewed document in front, the document refreshed as `cases[index]`
    /// says, and the top of the view printed before and after; then the
    /// document put back, and the next case. `above` inserts a heading and
    /// a paragraph a dozen source lines above the view, `deleted` deletes
    /// two blocks there, `below` inserts them well below it, `same` edits
    /// the source line at the view's top, `picture` and `diagram` insert a
    /// picture or a Mermaid diagram above it, shown before it is drawn and
    /// coming in after, `width` narrows the window, `drag` narrows it six
    /// pixels a frame and widens it back, as a resize drag does, `still` presents the
    /// same text again, `top` inserts above the view scrolled to its top,
    /// and `grow` appends to the document with the view at its end. A
    /// case's `@0.6` scrolls that far down instead. The last case's change
    /// is left in place, for the shot.
    #[doc(hidden)]
    fn keep_probe(self: &Rc<Self>, page: Rc<EditorPage>, cases: Rc<Vec<String>>, index: usize) {
        let Some(spec) = cases.get(index).cloned() else {
            println!("keep probe: done");
            return;
        };
        let (case, at) = match spec.split_once('@') {
            Some((case, at)) => (case.to_string(), at.parse::<f64>().ok()),
            None => (spec, None),
        };
        let original = page
            .buffer
            .text(&page.buffer.start_iter(), &page.buffer.end_iter(), true)
            .to_string();
        page.doc.scroll_for_probe(at.unwrap_or(match case.as_str() {
            "top" => 0.0,
            "grow" => 1.0,
            _ => 0.45,
        }));
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_millis(600), move || {
            let Some(editor) = weak.upgrade() else { return };
            let before = page.doc.top_for_probe();
            let line = page.doc.top_line_for_probe().unwrap_or(0) as usize;
            let lines: Vec<&str> = original.split('\n').collect();
            let blank = |n: usize| lines.get(n).is_some_and(|l| l.trim().is_empty());
            let blank_before = |n: usize| (0..=n).rev().find(|&n| blank(n)).unwrap_or(0);
            let blank_after = |n: usize| (n..lines.len()).find(|&n| blank(n));
            let buffer = page.buffer.clone();
            let insert = |at: usize, text: &str| {
                let mut iter = buffer
                    .iter_at_line(at as i32)
                    .unwrap_or_else(|| buffer.end_iter());
                buffer.insert(&mut iter, text);
            };
            let block = "## An inserted heading\n\nAn inserted paragraph, its first line,\n\
                         its second line,\nand its third.\n\n";
            let window = editor.widget.root().and_downcast::<gtk::Window>();
            let mut size = None;
            match case.as_str() {
                "above" => insert(blank_before(line.saturating_sub(12)) + 1, block),
                "top" => insert(blank_after(1).unwrap_or(0) + 1, block),
                "picture" | "diagram" => {
                    page.doc.set_wait_for_probe(Some(std::time::Duration::ZERO));
                    let figure = if case == "picture" {
                        "![The logo](html/logo.svg)\n\n"
                    } else {
                        "```mermaid\nflowchart TD\n  A[One] --> B[Two]\n  B --> C[Three]\n\
                         \x20 C --> D[Four]\n```\n\n"
                    };
                    insert(blank_before(line.saturating_sub(12)) + 1, figure);
                }
                "deleted" => {
                    let last = blank_before(line.saturating_sub(10));
                    let first =
                        blank_before(blank_before(last.saturating_sub(1)).saturating_sub(1));
                    if let (Some(mut start), Some(mut end)) = (
                        buffer.iter_at_line(first as i32 + 1),
                        buffer.iter_at_line(last as i32 + 1),
                    ) {
                        buffer.delete(&mut start, &mut end);
                    }
                }
                "below" => insert(blank_after(line + 40).map_or(lines.len(), |n| n + 1), block),
                "same" => insert(line, "Edited at the top, "),
                "grow" => buffer.insert(&mut buffer.end_iter(), &format!("\n\n{block}")),
                "still" => buffer.set_text(&original),
                "width" => {
                    if let Some(window) = &window {
                        size = Some((window.width(), window.height()));
                        window.set_default_size(window.width() - 360, window.height());
                    }
                }
                // A resize drag: a new width every frame, each laid out
                // while the last is still being put back.
                "drag" => {
                    if let Some(window) = &window {
                        let (width, height) = (window.width(), window.height());
                        size = Some((width, height));
                        let step = Cell::new(0);
                        window.add_tick_callback(move |window, _| {
                            let n = step.get() + 1;
                            step.set(n);
                            let narrower = if n <= 60 { n } else { 120 - n };
                            window.set_default_size(width - narrower * 6, height);
                            if n < 120 {
                                glib::ControlFlow::Continue
                            } else {
                                glib::ControlFlow::Break
                            }
                        });
                    }
                }
                other => println!("keep probe: no case {other:?}"),
            }
            let weak = Rc::downgrade(&editor);
            glib::timeout_add_local_once(std::time::Duration::from_millis(3000), move || {
                let Some(editor) = weak.upgrade() else { return };
                let after = page.doc.top_for_probe();
                // The top line's text, and how far into it the top edge
                // is: held when both are as they were.
                let place = |said: &str| -> (String, String) {
                    let said = said.split(" (scrolled").next().unwrap_or("");
                    let (text, into) = said.rsplit_once(' ').unwrap_or((said, ""));
                    (text.trim_matches(['«', '»']).to_string(), into.to_string())
                };
                // Rewrapped, the line the top character is on starts a word
                // or two before it, or after.
                let ((was, was_into), (now, now_into)) = (place(&before), place(&after));
                let key: String = was.chars().take(16).collect();
                let same_line = was == now
                    || (!now.is_empty() && was.starts_with(&now))
                    || (key.chars().count() == 16 && now.contains(&key));
                println!(
                    "keep probe: {case}: {}\n  before {before}\n  after  {after}",
                    if same_line && was_into == now_into {
                        "held"
                    } else {
                        "MOVED"
                    }
                );
                page.doc.set_wait_for_probe(None);
                // The last case's refresh is left as it is, for the shot.
                if index + 1 == cases.len() {
                    println!("keep probe: done");
                    return;
                }
                match (size, window) {
                    (Some((width, height)), Some(window)) => window.set_default_size(width, height),
                    _ => page.buffer.set_text(&original),
                }
                let weak = Rc::downgrade(&editor);
                glib::timeout_add_local_once(std::time::Duration::from_millis(2500), move || {
                    if let Some(editor) = weak.upgrade() {
                        editor.keep_probe(page, cases, index + 1);
                    }
                });
            });
        });
    }

    /// The editor's answer to the one query (search.rs): the results
    /// listing at the pane's foot, filled from the tree's content search —
    /// definitions first, then files, then commits — with the open buffers'
    /// own text standing in for their files, so unsaved edits are searched.
    /// The listing at this pane's foot is the **document on screen's**
    /// (SEARCH.md rule 2, as David restated it: "A file's result listing
    /// should only be for that file"): the selected file's hits, its
    /// definitions first; a log tab's lines; nothing for a port. A new tab
    /// in front answers the standing query afresh, and a hit selected in
    /// the listing — by stepping or by a click — is highlighted in the
    /// document itself.
    pub fn attach_search(self: &Rc<Self>, search: &Rc<crate::search::Search>) {
        *self.search.borrow_mut() = Some(Rc::downgrade(search));
        {
            let weak = Rc::downgrade(self);
            search.subscribe("editor", move |query, _| {
                if let Some(editor) = weak.upgrade() {
                    editor.answer_search(query);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            let reveal: Rc<dyn Fn(&crate::results::Target)> = Rc::new(move |target| {
                if let Some(editor) = weak.upgrade() {
                    editor.reveal_hit(target);
                }
            });
            let on_select = reveal.clone();
            self.results.set_on_select(move |target| on_select(target));
            self.results.set_on_activate(move |target| reveal(target));
        }
        {
            let weak = Rc::downgrade(self);
            self.results.attach_search(search);
            search.register_placeholder(crate::search::Panel::Editor, &self.results);
            search.register_stepper(crate::search::Panel::Editor, move |step| {
                weak.upgrade()
                    .is_some_and(|editor| editor.results.step(step))
            });
        }
    }

    /// Open (or focus) a file with its Changes face showing: the
    /// changed-files list opens diffs, not buffers.
    pub fn open_changes(self: &Rc<Self>, path: &Path) {
        self.open_with(path, None, true, false);
    }

    fn open_with(self: &Rc<Self>, path: &Path, line: Option<u32>, changes: bool, background: bool) {
        // A file shown rather than edited opens in its viewer: not read as
        // text, which it is not (a PDF opened as "Cannot open …: stream did
        // not contain valid UTF-8").
        if !changes {
            if let Some(kind) = crate::viewer::kind_for(path) {
                self.open_viewer(path, kind, None, background);
                return;
            }
        }
        // An already-open file is answered from memory. Its owner was
        // settled when the tab was made and never changes — a tab opened
        // while watching `calm-1` is still `calm-1`'s file — so refocusing
        // one costs no filesystem work at all.
        let existing = self.pages.borrow().get(path).cloned();
        if let Some(existing) = existing {
            // A file opens in its own environment's tab set — so if that is
            // not the one on screen, the selection follows the file. A tab
            // the user cannot see is not an open file, and the panel says
            // where they now are.
            if background {
                return;
            }
            self.follow_to(existing.foreign_env.clone());
            self.select_tab(&existing.page);
            if let Some(line) = line {
                self.jump_in(path, &existing, line);
            }
            if changes {
                self.set_changes_view(path, &existing, true);
                self.sync_toggle_to_selection();
            }
            return;
        }
        // Nothing that touches the filesystem runs on the main thread: not
        // the read, not `.editorconfig`'s ancestor walk, and not resolving
        // which environment's checkout the file is in. All three used to be
        // paid between the click and the frame — twice over, for the last
        // two — and in a checkout an agent is writing to they are cold every
        // time. The registry is read here, where it may be read; only plain
        // values cross over.
        let checkouts = self.checkouts();
        let access = self.access();
        let asked_on = self.aimed.borrow().clone();
        let editor_events = self.workspace.events.clone();
        let weak = Rc::downgrade(self);
        let path = path.to_path_buf();
        glib::spawn_future_local(async move {
            let read_path = path.clone();
            let handle = crate::runtime::runtime().spawn_blocking(
                move || -> std::io::Result<(String, Prepared)> {
                    let files = files_among(&read_path, &access);
                    let (content, encoding) = textfile::read_text(&files, &read_path)?;
                    let owner = match checkouts {
                        Checkouts::Probe(owner) => Some(owner),
                        Checkouts::Real(checkouts) => owner_among(&read_path, &checkouts),
                    };
                    // `.editorconfig` is an ancestor walk of the file's own
                    // directories, through whichever service has them.
                    let config = taste_core::textfile::EditorConfig::read_via(&files, &read_path);
                    Ok((
                        content,
                        Prepared {
                            owner,
                            config,
                            encoding,
                        },
                    ))
                },
            );
            let (content, prepared) = match handle.await {
                Ok(Ok(ready)) => ready,
                Ok(Err(e)) => {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    // A folder reached here is a submodule the Dirty list
                    // names because the commit it is at moved: what opens
                    // is that change, read from its own repository.
                    if e.kind() == std::io::ErrorKind::IsADirectory
                        || e.to_string().contains("EISDIR")
                    {
                        if let Some(editor) = weak.upgrade() {
                            editor.open_submodule_changes(&path);
                        }
                        return;
                    }
                    // Failures speak: silence here cost a confused click.
                    editor_events
                        .publish(taste_core::Event::Toast(format!("Cannot open {name}: {e}")));
                    return;
                }
                Err(_) => return,
            };
            let Some(editor) = weak.upgrade() else { return };
            // The aim moves now rather than before the read: the tab and the
            // selection arrive together, and an open that failed never moved
            // anything. Only for an open still wanted (`still_wanted`); any
            // other lands in its own environment's view.
            if editor.still_wanted(&asked_on, background) {
                editor.follow_to(prepared.owner.as_ref().map(|(env, _)| env.clone()));
            }
            // Re-check: another path may have opened it while we read.
            let already = editor.pages.borrow().get(&path).cloned();
            match already {
                Some(existing) => {
                    editor.select_tab(&existing.page);
                    if let Some(line) = line {
                        editor.jump_in(&path, &existing, line);
                    }
                }
                None => editor.create_page(&path, content, line, None, Some(prepared)),
            }
            if changes {
                let page = editor.pages.borrow().get(&path).cloned();
                if let Some(page) = page {
                    editor.set_changes_view(&path, &page, true);
                    editor.sync_toggle_to_selection();
                }
            }
        });
    }

    /// Open `path` in its viewer (viewer.rs), or focus the tab it is open
    /// in. The read, and an image's decode, run on the blocking pool; the
    /// file's owner is found the way a text tab's is, so a viewer opens in
    /// its environment's tab set.
    fn open_viewer(
        self: &Rc<Self>,
        path: &Path,
        kind: crate::viewer::ViewKind,
        page: Option<u32>,
        background: bool,
    ) {
        let key = viewer_key(path);
        let existing = self.surfaces.borrow().get(&key).cloned();
        if let Some(existing) = existing {
            if background {
                return;
            }
            self.follow_to(Some(existing.env.clone()));
            self.select_tab(&existing.tab);
            if let (Some(n), SurfaceKind::View(view)) = (page, &existing.kind) {
                view.go_to_page(n);
            }
            return;
        }
        let checkouts = self.checkouts();
        let access = self.access();
        let asked_on = self.aimed.borrow().clone();
        let weak = Rc::downgrade(self);
        let path = path.to_path_buf();
        glib::spawn_future_local(async move {
            let read_path = path.clone();
            let handle = crate::runtime::runtime().spawn_blocking(move || {
                let files = files_among(&read_path, &access);
                let owner = match checkouts {
                    Checkouts::Probe(owner) => Some(owner),
                    Checkouts::Real(checkouts) => owner_among(&read_path, &checkouts),
                };
                (crate::viewer::load(&files, &read_path, kind), owner, files)
            });
            let Ok((loaded, owner, files)) = handle.await else {
                return;
            };
            let Some(editor) = weak.upgrade() else { return };
            let env = owner
                .map(|(env, _)| env)
                .unwrap_or_else(taste_core::environment::EnvironmentId::primary);
            if editor.still_wanted(&asked_on, background) {
                editor.follow_to(Some(env.clone()));
            }
            if let Some(existing) = editor.surfaces.borrow().get(&key).cloned() {
                editor.select_tab(&existing.tab);
                return;
            }
            let at_page = page;
            let page = match loaded {
                Ok(loaded) => crate::viewer::ViewerPage::new(&path, kind, loaded),
                Err(why) => {
                    editor
                        .workspace
                        .events
                        .publish(taste_core::Event::Toast(format!(
                            "Cannot open {}: {why}",
                            path.file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_default()
                        )));
                    return;
                }
            };
            // The page a link named, once the document is up.
            if let Some(n) = at_page {
                page.go_to_page(n);
            }
            // Its text answers the universal find, and OCR for the pages
            // without any runs where the file is.
            page.set_source(files.clone(), path.clone());
            {
                let weak = Rc::downgrade(&editor);
                page.connect_tools_closed(Rc::new(move || {
                    if let Some(editor) = weak.upgrade() {
                        editor.focus_document();
                    }
                }));
            }
            {
                let weak = Rc::downgrade(&editor);
                page.set_on_text(Rc::new(move || {
                    if let Some(editor) = weak.upgrade() {
                        editor.search_again();
                    }
                }));
            }
            {
                // Reload: the same read, shown in place.
                let weak_page = Rc::downgrade(&page);
                let path = path.clone();
                page.set_reload(Rc::new(move || {
                    let files = files.clone();
                    let path = path.clone();
                    let weak_page = weak_page.clone();
                    glib::spawn_future_local(async move {
                        let read_path = path.clone();
                        let handle = crate::runtime::runtime()
                            .spawn_blocking(move || crate::viewer::load(&files, &read_path, kind));
                        let Ok(loaded) = handle.await else { return };
                        let Some(page) = weak_page.upgrade() else {
                            return;
                        };
                        match loaded {
                            Ok(loaded) => page.show(loaded),
                            Err(why) => page.show_error(&why),
                        }
                    });
                }));
            }
            // In its owner's view, as a text tab is (`create_page`).
            let set = if editor.probe_owner.borrow().is_some() {
                editor.tabs()
            } else {
                editor.view_for(&env)
            };
            let tab = set.append(&page.widget);
            tab.set_title(
                &path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
            );
            tab.set_icon(Some(&file_type_icon(&path)));
            tab.set_tooltip(&editor.shown_path(&path));
            editor.surfaces.borrow_mut().insert(
                key,
                Rc::new(SurfaceEntry {
                    tab: tab.clone(),
                    env,
                    kind: SurfaceKind::View(page),
                }),
            );
            set.set_selected_page(&tab);
            editor.sync_toggle_to_selection();
            if let Ok(variant) = std::env::var("TASTE_PROBE_CHANGED") {
                if std::env::var_os("TASTE_PROBE_CHECK").is_some() {
                    let surface = editor.surfaces.borrow().get(&viewer_key(&path)).cloned();
                    if variant == "unseen" {
                        // Another tab in front, then a change to this one:
                        // the mark a background tab wears.
                        if let Some(surface) = surface {
                            let other = path.with_file_name("sample.typ");
                            editor.open_at(&other, None);
                            let weak = Rc::downgrade(&editor);
                            glib::timeout_add_local_once(
                                std::time::Duration::from_millis(800),
                                move || {
                                    let Some(editor) = weak.upgrade() else { return };
                                    if let SurfaceKind::View(page) = &surface.kind {
                                        page.pose_for_probe("pending");
                                    }
                                    editor.note_unseen_change(&surface.tab);
                                },
                            );
                        }
                    } else if let Some(SurfaceKind::View(page)) = surface.as_ref().map(|s| &s.kind)
                    {
                        page.pose_for_probe(&variant);
                    }
                }
            }
        });
    }

    /// Open `path` as an UNSAVED buffer prefilled with `content` — the
    /// ghost-file flow. The file does not exist until the user saves. A
    /// second request for the same path refocuses the open tab.
    pub fn open_unsaved(self: &Rc<Self>, path: &Path, content: String) {
        self.follow_to_owner(path);
        if let Some(existing) = self.pages.borrow().get(path) {
            self.tabs().set_selected_page(&existing.page);
            return;
        }
        self.create_page(path, content, None, None, None);
        if let Some(page) = self.pages.borrow().get(path) {
            page.buffer.set_modified(true);
        }
    }

    /// If this file belongs to another environment, ask the window to go
    /// there. Nothing happens when it is already the one on screen, which
    /// is every ordinary open.
    fn follow_to_owner(self: &Rc<Self>, path: &Path) {
        let owner = self.owning_environment(path).map(|(env, _)| env);
        self.follow_to(owner);
    }

    /// The same move, from an owner already resolved. No filesystem work —
    /// which is what makes it callable from the frame that draws the tab.
    fn follow_to(self: &Rc<Self>, owner: Option<taste_core::environment::EnvironmentId>) {
        let owner = owner.unwrap_or_else(taste_core::environment::EnvironmentId::primary);
        if owner == *self.aimed.borrow() {
            return;
        }
        let hook = self.on_open_environment.borrow().clone();
        match hook {
            Some(hook) => hook(owner),
            // No window to ask (a probe instance): move the editor's own
            // aim, so the tab still lands in the right set.
            None => self.aim_at(&owner),
        }
    }

    fn create_page(
        self: &Rc<Self>,
        path: &Path,
        content: String,
        line: Option<u32>,
        review: Option<ReviewSource>,
        prepared: Option<Prepared>,
    ) {
        // Whose file is this, and what does `.editorconfig` say about it? A
        // file from another environment's checkout opens read-only and
        // badged, in that environment's own tab set. Both answers cost
        // filesystem work, so the open path resolves them alongside its read
        // and hands them in; only the cold paths pay for them here.
        let Prepared {
            owner,
            config,
            encoding,
        } = prepared.unwrap_or_else(|| Prepared {
            owner: self.owning_environment(path),
            config: taste_core::textfile::EditorConfig::read(path),
            encoding: None,
        });
        let (content, had_crlf, had_bom) = normalize_load(&content);
        let buffer = sourceview5::Buffer::new(None);
        let view = sourceview5::View::with_buffer(&buffer);
        view.set_monospace(true);
        view.set_show_line_numbers(true);
        view.set_highlight_current_line(true);
        // A text file is prose more often than not: wrapped, as the last
        // choice on its tab bar's toggle left it (`view_tools_of_selection`).
        if is_text_file(path) {
            view.set_wrap_mode(wrap_mode(LAST_WRAP.with(Cell::get)));
        }
        // Enter keeps the line's indentation (David, 2026-09-08: "pressing
        // enter should keep the same indent"). GtkSourceView defaults this
        // OFF, which put the cursor in column 0 after every newline in
        // indented code — and made `.editorconfig` look unread, because the
        // one moment its indent settings are visible is the moment the
        // editor inserts indentation itself. It reads them at load
        // (`apply_editorconfig`), and auto-indent is what spends them: the
        // whitespace it copies is tabs or spaces at the configured width
        // because `insert-spaces-instead-of-tabs` and `indent-width` are
        // already what that file's config says.
        //
        // Smart backspace with it, which is its inverse: one press takes
        // back one indent level rather than one space, so an indent the
        // editor supplied costs one keystroke to correct.
        view.set_auto_indent(true);
        view.set_smart_backspace(true);
        view.set_hexpand(true);
        view.set_vexpand(true);
        apply_scheme_for_style(&buffer);
        adw::StyleManager::default().connect_dark_notify(glib::clone!(
            #[weak]
            buffer,
            move |_| apply_scheme_for_style(&buffer)
        ));

        // The scroller must exist before Map::set_view: GtkSourceMap grabs
        // the view's vadjustment once, at set-view time, and never re-hooks.
        // Binding before the ScrolledWindow installs its adjustment left the
        // slider tracking a dead adjustment — no viewport highlight.
        let scroller = gtk::ScrolledWindow::builder()
            .child(&view)
            .hexpand(true)
            .build();

        // Native minimap: GtkSourceView's own overview strip (as in
        // Builder), scheme- and scroll-synced automatically.
        let map = sourceview5::Map::new();
        map.set_view(&view);
        // The minimap repainting its own current-line highlight in sync
        // with the cursor is what made the editor's highlight flicker.
        map.set_highlight_current_line(false);
        // GtkSourceMap's own pointer handling lands jumps at positions
        // that don't match the click. Map and view share one buffer, so
        // the map-local y converts to an exact buffer line: take over
        // clicks AND slider drags with that math (capture + claim beats
        // the internal gestures) and center the view on the hit line.
        {
            let jump = {
                let map = map.clone();
                let view = view.clone();
                std::rc::Rc::new(move |y: f64| {
                    let (_, by) =
                        map.window_to_buffer_coords(gtk::TextWindowType::Widget, 0, y as i32);
                    let (iter, _) = map.line_at_y(by);
                    let mut iter = iter;
                    view.scroll_to_iter(&mut iter, 0.0, true, 0.0, 0.5);
                })
            };
            let drag = gtk::GestureDrag::new();
            drag.set_propagation_phase(gtk::PropagationPhase::Capture);
            let jump_on_begin = jump.clone();
            drag.connect_drag_begin(move |gesture, _x, y| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                jump_on_begin(y);
            });
            drag.connect_drag_update(move |gesture, _dx, dy| {
                if let Some((_, start_y)) = gesture.start_point() {
                    jump(start_y + dy);
                }
            });
            map.add_controller(drag);
        }
        let edit_body = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        edit_body.append(&scroller);
        edit_body.append(&map);

        // The tab's second face: changes since the last commit, as the
        // diff the transcript draws (chatdoc.rs::diff_view) — side by side
        // with line numbers and the changed words emphasized when the
        // pane is wide enough for two unwrapped columns, one unified block
        // when it is not (David, 2026-09-07: "it should look like VS
        // Code's side-by-side view, insofar as we can do that idiomatically
        // in libadwaita land"). Filled lazily on first switch.
        let changes_holder = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        let diff_scroller = gtk::ScrolledWindow::builder()
            .child(&changes_holder)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .hexpand(true)
            .vexpand(true)
            .build();
        // Third face: the full-quality markdown preview (rendered
        // widgets, not styled source).
        let preview_holder = gtk::Box::new(gtk::Orientation::Vertical, 0);
        // The preview scrolls its content's NATURAL height, not its
        // minimum. A scrolled window's viewport allocates the minimum by
        // default, which is the same thing for wrapped labels and nothing
        // at all for a picture that can shrink — the preview's images
        // measured 0/375 and were allocated the 0 (2026-09-21). Natural
        // gives every child what it asked for and scrolls the rest.
        let preview_viewport = gtk::Viewport::builder()
            .child(&preview_holder)
            .vscroll_policy(gtk::ScrollablePolicy::Natural)
            .scroll_to_focus(false)
            .build();
        // Never sideways: the preview's blocks wrap to the column, and a
        // horizontal scrollbar appearing and vanishing as they do is a
        // layout that never settles.
        let preview_scroller = gtk::ScrolledWindow::builder()
            .child(&preview_viewport)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .hexpand(true)
            .vexpand(true)
            .build();
        // The preview's overview strip beside it, as the source view has
        // its map (`crate::preview_map`).
        let preview_body = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        preview_body.append(&preview_scroller);
        // ...as wide as the source view's map, read from the map itself,
        // so the two faces' strips stand in one place.
        let map_width = match map.measure(gtk::Orientation::Horizontal, -1) {
            (_, natural, _, _) if natural > 0 => natural,
            _ => crate::preview_map::WIDTH,
        };
        preview_body.append(&crate::preview_map::preview_map(
            preview_holder.upcast_ref(),
            &preview_scroller,
            map_width,
        ));
        // A Markdown document's preview: one read-only text, with the
        // source face's own map (`crate::doc_text`). The widget face above
        // is a notebook's.
        let doc = crate::doc_text::DocView::new(map_width);
        // A review tab says what it is comparing, because nothing else in
        // the frame can: the tab looks like every other diff, and the one
        // thing a reader must not have to assume is which two things they
        // are looking at.
        let changes_body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let mut judgment = None;
        if let Some(source) = &review {
            let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            bar.add_css_class("review-bar");
            let icon = gtk::Image::from_icon_name("view-dual-symbolic");
            icon.add_css_class("dim-label");
            icon.set_pixel_size(12);
            bar.append(&icon);
            let label = gtk::Label::new(Some(&source.comparison()));
            label.add_css_class("caption-heading");
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            crate::hover::full_text_on_hover(&label);
            label.set_xalign(0.0);
            bar.append(&label);
            let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            spacer.set_hexpand(true);
            bar.append(&spacer);
            // The same lock the backlog row and safe mode use: it means the
            // same thing here — you are looking, not editing.
            let lock = gtk::Image::from_icon_name("system-lock-screen-symbolic");
            lock.add_css_class("dim-label");
            lock.set_pixel_size(12);
            lock.set_tooltip_text(Some(
                "Read-only: a branch's file, read from the repository — not a file on disk",
            ));
            bar.append(&lock);
            changes_body.append(&bar);
            changes_body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

            // The judgment, under the comparison it is a judgment ON.
            //
            // It used to be a banner in the console's environment tab,
            // where Merge sat one click from a row and none from the diff —
            // you could rule on work without having looked at any of it.
            // Here it is unreachable until a file of the branch is open,
            // which is the order this wants: look, then merge.
            //
            // Merge is on every file of the review, because it acts on the
            // BRANCH and any of its files is a place to finish reading.
            // Nothing here is per-file.
            let judgment_bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            judgment_bar.add_css_class("review-bar");
            let detail = gtk::Label::builder()
                .css_classes(["caption", "dim-label"])
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .selectable(true)
                // On the comparison's own text column, not on the bar's
                // edge: the line above starts past a 12px glyph and a 6px
                // gap, and two sentences about one branch beginning four
                // pixels apart is the near-miss this UI is caught at most.
                .margin_start(18)
                .build()
                .full_text_on_hover();
            judgment_bar.append(&detail);
            let merge = gtk::Button::builder()
                .label("Merge")
                .css_classes(["suggested-action"])
                .valign(gtk::Align::Center)
                .tooltip_text(
                    "Fast-forward this branch into your checkout. A branch your \
                     checkout has moved past changes nothing.",
                )
                .build();
            judgment_bar.append(&merge);
            {
                let weak = Rc::downgrade(self);
                let branch = source.branch.clone();
                merge.connect_clicked(move |_| {
                    let Some(editor) = weak.upgrade() else { return };
                    let hook = editor.on_review_judgment.borrow();
                    if let Some(hook) = hook.as_ref() {
                        hook(branch.clone(), "merge");
                    }
                });
            }
            changes_body.append(&judgment_bar);
            changes_body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
            judgment = Some(Judgment { detail, merge });
        }
        changes_body.append(&diff_scroller);

        let stack = gtk::Stack::new();
        stack.set_hexpand(true);
        stack.set_vexpand(true);
        stack.add_named(&edit_body, Some("edit"));
        stack.add_named(&changes_body, Some("changes"));
        stack.add_named(&preview_body, Some("preview"));
        stack.add_named(&doc.body, Some("document"));

        // Conflict banner: disk changed under unsaved edits. Reload takes
        // the disk version; doing nothing keeps yours (save overwrites).
        let conflict_bar = crate::viewer::ChangedBar::new(true);
        {
            let weak = Rc::downgrade(self);
            let path = path.to_path_buf();
            conflict_bar.connect_reload(move || {
                if let Some(editor) = weak.upgrade() {
                    editor.force_reload(&path);
                }
            });
        }
        {
            // Keep Mine is a save: it writes the buffer over the disk's
            // version, and a save already settles the conflict for you.
            let weak = Rc::downgrade(self);
            let path = path.to_path_buf();
            conflict_bar.connect_keep(move || {
                let Some(editor) = weak.upgrade() else { return };
                let page = editor.pages.borrow().get(&path).cloned();
                if let Some(page) = page {
                    glib::spawn_future_local(editor.save_page(&path, &page));
                }
            });
        }
        let page_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        page_box.append(&conflict_bar.widget);
        let notice = gtk::Box::new(gtk::Orientation::Vertical, 0);
        page_box.append(&notice);
        page_box.append(&stack);
        // In its owner's own view, whether or not that is the one on
        // screen: a tab that finishes opening after the panes moved lands
        // where it belongs, and moves nothing. A probe's fabricated owner
        // has no view to be shown in, so its tab stays where the shot is.
        let set = if self.probe_owner.borrow().is_some() {
            self.tabs()
        } else {
            let home = owner
                .as_ref()
                .map(|(env, _)| env.clone())
                .unwrap_or_else(taste_core::environment::EnvironmentId::primary);
            self.view_for(&home)
        };
        let tab = set.append(&page_box);
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        match (&review, &owner) {
            // The review badge is the BRANCH, in the same slot and the same
            // vocabulary watching uses for the environment: a tab showing
            // something other than your own working tree says so in its
            // title, at a glance rather than on hover.
            (Some(source), _) => {
                tab.set_title(&format!("{file_name} · {}", source.branch));
                tab.set_tooltip(&format!(
                    "{}\nRead-only: {} — a branch's file, read from the repository",
                    source.rel.display(),
                    source.comparison()
                ));
            }
            // The badge is the environment's name, in the title: tabs are
            // natural-width here, and a file from an agent's world must be
            // distinguishable from your own copy of the same file at a
            // glance, not on hover.
            (None, Some((env, _))) => {
                tab.set_title(&format!("{file_name} · {env}"));
                tab.set_tooltip(&format!(
                    "{}\n{env}'s checkout, which its agent is working in",
                    self.shown_path(path)
                ));
            }
            (None, None) => {
                tab.set_title(&file_name);
                tab.set_tooltip(&self.shown_path(path));
            }
        }
        tab.set_icon(Some(&file_type_icon(
            review.as_ref().map_or(path, |s| s.rel.as_path()),
        )));
        // A review tab has no working-tree state to be dirty about.
        if review.is_none() {
            set_dirty_dot(&tab, self.git_dirty.borrow().contains_key(path));
        }

        let page = Rc::new(EditorPage {
            page: tab.clone(),
            view,
            buffer: buffer.clone(),
            trim_trailing_ws: Cell::new(false),
            final_newline: Cell::new(true),
            crlf: Cell::new(false),
            eol_override: Cell::new(None),
            bom: Cell::new(false),
            encoding: Cell::new(None),
            // Markdown opens on its preview (David, 2026-11-09: "Open
            // markdown in preview by default"), and so does a notebook: the
            // source is the face nobody reads first. Asked for at a line —
            // a search result, a link's `#L12` — it opens on its preview at
            // that line's place (`reveal_in_preview`), as a tab already
            // open on it goes there; with nothing in it to preview, on the
            // source to be written.
            raw_source: Cell::new(
                !is_notebook(path) && !(is_markdown(path) && !content.trim().is_empty()),
            ),
            plain: Cell::new(!highlighting_ok(path, &content)),
            suggestion: RefCell::new(None),
            restyle_queued: Cell::new(false),
            map,
            changes_view: Cell::new(false),
            stack,
            changes_holder,
            preview_holder,
            doc,
            preview_generation: Rc::new(Cell::new(0)),
            svg: RefCell::new(None),
            svg_generation: Rc::new(Cell::new(0)),
            html: RefCell::new(None),
            conflict_bar,
            saved_hash: Cell::new(None),
            saves: Cell::new(0),
            saving: Cell::new(0),
            recheck: Cell::new(false),
            edits: Cell::new(0),
            warned: Cell::new(false),
            scroller: scroller.clone(),
            foreign_env: owner.as_ref().map(|(env, _)| env.clone()),
            origin_root: owner
                .as_ref()
                .map(|(_, root)| root.clone())
                .unwrap_or_else(|| self.workspace.checkout_path()),
            files: files_among(path, &self.access()),
            review,
            judgment,
            notebook: RefCell::new(None),
            notice,
        });
        self.apply_editorconfig(&config, &page);
        self.apply_review_facts(&page);
        self.install_page_keys(path.to_path_buf(), &page);
        crate::viewport_matches::watch(&page.view);

        // Modified marker on the tab title; dirty state mirrors into the
        // shared IDE state agents read over MCP.
        {
            let tab = tab.clone();
            let name = tab.title().to_string();
            let weak = Rc::downgrade(self);
            buffer.connect_modified_changed(move |buffer| {
                // Native dirty affordance: TabPage's attention indicator,
                // never a title prefix.
                tab.set_title(&name);
                tab.set_needs_attention(buffer.is_modified());
                if let Some(editor) = weak.upgrade() {
                    editor.publish_state();
                }
            });
        }

        // Selection context for agents (capped; cleared when collapsed).
        {
            let workspace = self.workspace.clone();
            let path = path.to_path_buf();
            buffer.connect_mark_set(move |buffer, _iter, mark| {
                let Some(name) = mark.name() else { return };
                if name != "insert" && name != "selection_bound" {
                    return;
                }
                let selection = buffer.selection_bounds().map(|(start, end)| {
                    taste_core::ide_state::Selection {
                        path: path.clone(),
                        start_line: start.line() as u32 + 1,
                        end_line: end.line() as u32 + 1,
                        text: buffer
                            .text(&start, &end, false)
                            .chars()
                            .take(MAX_SELECTION_CAPTURE_CHARS)
                            .collect(),
                    }
                });
                workspace.ide.set_selection(selection);
            });
        }

        {
            let weak_page = Rc::downgrade(&page);
            buffer.connect_changed(move |_| {
                if let Some(page) = weak_page.upgrade() {
                    page.edits.set(page.edits.get() + 1);
                }
            });
        }

        // Live WYSIWYG restyle as the user types (styling only).
        {
            let weak = Rc::downgrade(self);
            let path = path.to_path_buf();
            let weak_page = Rc::downgrade(&page);
            buffer.connect_changed(move |_| {
                let (Some(editor), Some(page)) = (weak.upgrade(), weak_page.upgrade()) else {
                    return;
                };
                if !editor.wysiwyg_active(&path, &page) || page.restyle_queued.get() {
                    return;
                }
                // A notebook writing its own outputs or a cell's source has
                // its drawing already; redrawing would only lose the place.
                if page
                    .notebook
                    .borrow()
                    .as_ref()
                    .is_some_and(|session| session.writing.get())
                {
                    return;
                }
                // Coalesce typing bursts: restyle at most ~12×/sec instead
                // of on every keystroke — input latency stays flat no
                // matter how large the document.
                page.restyle_queued.set(true);
                let weak = weak.clone();
                let weak_page = Rc::downgrade(&page);
                let path = path.clone();
                glib::timeout_add_local_once(std::time::Duration::from_millis(80), move || {
                    let (Some(editor), Some(page)) = (weak.upgrade(), weak_page.upgrade()) else {
                        return;
                    };
                    page.restyle_queued.set(false);
                    if editor.wysiwyg_active(&path, &page) {
                        editor.refresh_markdown_mode(&path, &page);
                    }
                });
            });
        }

        self.pages
            .borrow_mut()
            .insert(path.to_path_buf(), page.clone());
        // A tab from another checkout brings a root the last status pass
        // did not cover, so its dot would otherwise wait for an unrelated
        // event to light. Coalesced like every other caller.
        if page.origin_root != self.workspace.checkout_path() {
            self.sync_git_state();
        }
        page.crlf.set(had_crlf);
        // .editorconfig charset (applied above) wins over detection.
        if !page.bom.get() {
            page.bom.set(had_bom);
        }
        // What the file was read in is what it is, whatever charset
        // `.editorconfig` would give a file with nothing to say.
        if encoding.is_some() {
            page.encoding.set(encoding);
        }
        self.refresh_markdown_mode(path, &page);
        page.buffer.set_text(&content);
        page.buffer.set_modified(false);
        set.set_selected_page(&tab);
        self.sync_toggle_to_selection();
        if let Some(line) = line {
            jump_to_line(&page.view, &page.buffer, line);
            self.reveal_in_preview(path, &page, line);
        }
        // Reopened by a restart: as it was left.
        let restored = self.restore_modes.borrow_mut().remove(path);
        if let Some(mode) = restored {
            self.apply_mode(path, &page, mode);
        }
        self.publish_state();
    }

    /// The primary's checkout moved from `from` to `to`
    /// (`Event::CheckoutMoved`): every clean tab over the old place is
    /// reopened at the same relative path in the new one, its cursor line
    /// kept, so the strip shows the tree the panes now show. A tab with
    /// unsaved edits stays where it is — the edits are the user's, and a
    /// reopen would lose them — and saves to the old place; the folder is
    /// the peer, so what lands there is not lost either.
    /// The last session's tabs that `base` — the checkout as it was when
    /// they were looked for — did not hold, by their paths in it, `active`
    /// among them when it was the tab in front: opened once the checkout
    /// is somewhere else, and at once if it already is (David,
    /// 2026-10-05: "It doesn't seem to remember what I had open if it was
    /// an ignored file").
    pub fn await_checkout(
        self: &Rc<Self>,
        base: &Path,
        missing: Vec<PathBuf>,
        active: Option<PathBuf>,
    ) {
        if missing.is_empty() {
            return;
        }
        if self.workspace.checkout_path() != base {
            self.open_in_checkout(missing, active);
            return;
        }
        *self.awaiting.borrow_mut() = (missing, active);
    }

    /// Open `rels` — paths in the checkout — where it is now, those it
    /// holds, `active` last so it is in front.
    fn open_in_checkout(self: &Rc<Self>, rels: Vec<PathBuf>, active: Option<PathBuf>) {
        let root = self.workspace.checkout_path();
        let files = self.workspace.files();
        let active = active.map(|rel| root.join(rel));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let present = crate::runtime::runtime()
                .spawn_blocking(move || {
                    rels.into_iter()
                        .map(|rel| root.join(rel))
                        .filter(|path| files.is_file(path))
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
            let Some(editor) = weak.upgrade() else { return };
            // In Personal's own view, wherever the panes are: the user may
            // have gone to another environment while the checkout came up.
            for path in present.iter().filter(|p| Some(*p) != active.as_ref()) {
                editor.open_in_background(path, None);
            }
            if let Some(active) = active.filter(|a| present.contains(a)) {
                editor.open_in_background(&active, None);
            }
            editor.sync_git_state();
        });
    }

    pub fn relocate_checkout(self: &Rc<Self>, from: &Path, to: &Path) {
        // In the strip's order, so they reopen as they stood, each keeping
        // the face it was on as well as its line: a restart reopens the
        // tabs over the folder and moves them here once the checkout in
        // the VM is placed, and a preview reopened as text was the mode
        // lost (2026-10-17: "They were in preview. They didn't come back in
        // preview").
        // Personal's own view, wherever the panes are aimed: walking the
        // view on screen missed every one of these tabs whenever the
        // checkout was placed while the user was in another environment.
        let home = self.view_for(&taste_core::environment::EnvironmentId::primary());
        let moves: Vec<(PathBuf, PathBuf, Option<u32>, Rc<EditorPage>)> = (0..home.n_pages())
            .filter_map(|index| self.page_by_tab(&home.nth_page(index)))
            .filter(|(_, page)| page.review.is_none() && page.foreign_env.is_none())
            .filter(|(_, page)| !page.buffer.is_modified())
            .filter_map(|(path, page)| {
                let rel = path.strip_prefix(from).ok()?;
                let line = page.buffer.iter_at_mark(&page.buffer.get_insert()).line();
                Some((
                    path.clone(),
                    to.join(rel),
                    u32::try_from(line + 1).ok(),
                    page,
                ))
            })
            .collect();
        // The modes still waiting for their tabs follow them too: one kept
        // under the folder's path would never meet a tab opened at the
        // checkout's.
        {
            let mut restore = self.restore_modes.borrow_mut();
            let waiting: Vec<(PathBuf, taste_core::ide_state::TabMode)> = restore
                .iter()
                .filter_map(|(path, mode)| Some((to.join(path.strip_prefix(from).ok()?), *mode)))
                .collect();
            restore.retain(|path, _| !path.starts_with(from));
            restore.extend(waiting);
            for (old, new, _, page) in &moves {
                restore.insert(new.clone(), self.tab_mode(old, page));
            }
        }
        let selected = home
            .selected_page()
            .and_then(|tab| self.page_by_tab(&tab))
            .map(|(path, _)| path);
        for (old, new, line, page) in &moves {
            home.close_page(&page.page);
            self.pages.borrow_mut().remove(old);
            self.open_in_background(new, *line);
        }
        if let Some(selected) = selected {
            if let Some((_, new, _, _)) = moves.iter().find(|(old, _, _, _)| *old == selected) {
                self.open_in_background(new, None);
            }
        }
        // The last session's tabs the folder could not hold, where the
        // checkout now is.
        let (missing, active) = std::mem::take(&mut *self.awaiting.borrow_mut());
        if !missing.is_empty() {
            self.open_in_checkout(missing, active);
        }
        self.sync_git_state();
    }

    /// Take the disk version: reload over the buffer (the conflict
    /// banner's explicit, user-chosen data loss).
    fn force_reload(self: &Rc<Self>, path: &Path) {
        let Some(page) = self.pages.borrow().get(path).cloned() else {
            return;
        };
        let weak = Rc::downgrade(self);
        let path = path.to_path_buf();
        let files = page.files.clone();
        glib::spawn_future_local(async move {
            let read_path = path.clone();
            let handle = crate::runtime::runtime()
                .spawn_blocking(move || textfile::read_text(&files, &read_path));
            let Ok(Ok((content, encoding))) = handle.await else {
                return;
            };
            let Some(editor) = weak.upgrade() else { return };
            // The buffer now mirrors these bytes (see on_file_changed).
            page.saved_hash.set(Some(content_hash(&content)));
            let (content, crlf, bom) = normalize_load(&content);
            page.crlf.set(crlf);
            page.bom.set(bom);
            if encoding.is_some() {
                page.encoding.set(encoding);
            }
            let held = hold_scroll(&page.view, &page.scroller);
            page.buffer.set_text(&content);
            page.buffer.set_modified(false);
            restore_scroll(&page.view, &page.scroller, held);
            page.conflict_bar.set_revealed(false);
            page.warned.set(false);
            page.page.set_indicator_icon(gtk::gio::Icon::NONE);
            set_dirty_dot(&page.page, editor.git_dirty.borrow().contains_key(&path));
            page.page.set_tooltip(&editor.shown_path(&path));
            editor.refresh_markdown_mode(&path, &page);
        });
    }

    /// Track uncommitted files (git status, off-thread) and refresh the
    /// tabs' dirty dots.
    ///
    /// Coalesced (`RefreshGate`), for the reason the file tree's twin is:
    /// the watcher reports one event per changed path, and an agent's edit
    /// round is dozens of them. Ungated, each one ran its own
    /// `GitWorkspace::discover` plus a full untracked-recursing `status` —
    /// and while the panes are watching an environment, a *second* watcher
    /// over that clone feeds the same storm. Nothing here needs to run more
    /// than once per burst: what it produces is a set of dots.
    pub fn sync_git_state(self: &Rc<Self>) {
        if !self.git_refresh.request() {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(crate::filetree::REFRESH_COALESCE, move || {
            let Some(editor) = weak.upgrade() else { return };
            if editor.git_refresh.fire() {
                editor.query_git_state();
            }
        });
    }

    fn query_git_state(self: &Rc<Self>) {
        // One pass per CHECKOUT the tabs come from, not one for the
        // window's. A tab over another environment's clone names a file
        // this repository does not have, so its state was never in the map
        // and its dot never lit — the same wrong wall the Changes face was
        // asking about (David, 2026-09-17).
        let roots = status_roots(
            &self.workspace.checkout_path(),
            self.pages.borrow().values().map(|page| &page.origin_root),
        );
        let access = self.access();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let handle = crate::runtime::runtime().spawn_blocking(move || {
                let mut dirty: HashMap<PathBuf, taste_git::FileState> = HashMap::new();
                let mut read = false;
                for root in roots {
                    let worktree = worktree_at(&root, &files_among(&root, &access));
                    let Ok(status) = worktree.status() else {
                        continue;
                    };
                    read = true;
                    // Keyed absolute, off each checkout's OWN workdir, so
                    // two environments holding the same relative path are
                    // two entries rather than one overwriting the other.
                    let workdir = worktree.workdir().unwrap_or(root);
                    dirty.extend(
                        status
                            .into_iter()
                            .filter(|(_, state)| state.stageable())
                            .map(|(rel, state)| (workdir.join(rel), state)),
                    );
                }
                // Not one of them could be read: leave the dots standing
                // rather than clearing every one, which is what an empty
                // map would do.
                read.then_some(dirty)
            });
            let dirty = handle.await;
            let Some(editor) = weak.upgrade() else { return };
            // A repo that could not be read still has to release the gate;
            // returning early here is how the dots stop updating for the
            // life of the window.
            if let Ok(Some(dirty)) = dirty {
                for (path, entry) in editor.pages.borrow().iter() {
                    // A warning (conflict, failed save) owns the indicator
                    // slot until it is resolved; the dot must not clobber it.
                    if entry.warned.get() {
                        continue;
                    }
                    set_dirty_dot(&entry.page, dirty.contains_key(path));
                }
                *editor.git_dirty.borrow_mut() = dirty;
            }
            if editor.git_refresh.finish() {
                editor.sync_git_state();
            }
        });
    }

    /// Flip a tab between its editable face and the changes face.
    fn set_changes_view(self: &Rc<Self>, path: &Path, page: &Rc<EditorPage>, on: bool) {
        // A review tab has exactly one face. There is no file behind it to
        // edit and no buffer worth previewing, so the other two faces would
        // be an empty document pretending to be the branch's.
        if page.review.is_some() && !on {
            return;
        }
        page.changes_view.set(on);
        self.publish_state();
        if on {
            page.stack.set_visible_child_name("changes");
            self.refresh_changes(path, page);
        } else {
            self.show_face(path, page);
        }
    }

    /// The face a file shows when its changes are not: its source, its
    /// rendered preview, or for an SVG the picture (made if it is not yet).
    fn show_face(&self, path: &Path, page: &EditorPage) {
        let name = match (self.wysiwyg_active(path, page), is_svg(path)) {
            (true, true) => {
                if page.svg.borrow().is_none() {
                    self.show_svg(page);
                }
                "image"
            }
            (true, false) if is_html(path) => {
                if page.html.borrow().is_none() {
                    self.show_html(path, page);
                }
                "web"
            }
            (true, false) if is_notebook(path) => "preview",
            (true, false) => "document",
            _ => "edit",
        };
        page.stack.set_visible_child_name(name);
    }

    /// Open (or focus) one file of a review: the branch's blob against the
    /// merge target's, read out of the object database.
    ///
    /// This is NOT `open_changes` with a different base. `open_changes`
    /// reads a file from disk into an editable buffer and diffs it against
    /// HEAD, which is the right answer for your own uncommitted work and
    /// the wrong one for someone else's branch — a file the branch added
    /// is not on disk at all, and one you have edited would show your edit
    /// rather than theirs. A review tab has no file behind it.
    pub fn open_review_diff(self: &Rc<Self>, rel: &Path, branch: &str, target: &str) {
        let source = ReviewSource {
            branch: branch.to_string(),
            target: target.to_string(),
            rel: rel.to_path_buf(),
            root: self.workspace.root().to_path_buf(),
        };
        let key = review_key(branch, rel);
        // A review is read in the user's own checkout, which is where
        // published branches land — so the tabs belong to the home set and
        // the selection never has to move to show one.
        self.follow_to_owner(&key);
        if let Some(existing) = self.pages.borrow().get(&key).cloned() {
            self.tabs().set_selected_page(&existing.page);
            self.set_changes_view(&key, &existing, true);
            self.sync_toggle_to_selection();
            return;
        }
        // No disk read: there is no file to read. The buffer stays empty
        // and unreachable — the edit face of a review tab is never shown.
        self.create_page(&key, String::new(), None, Some(source), None);
        let page = self.pages.borrow().get(&key).cloned();
        if let Some(page) = page {
            self.set_changes_view(&key, &page, true);
            self.sync_toggle_to_selection();
        }
    }

    /// Close every review tab.
    ///
    /// Leaving a review — going home, or a merge landing the branch —
    /// takes its tabs with it. They are views of a branch the user has just
    /// finished with, and a diff left behind would keep answering a
    /// question nobody is asking any more.
    pub fn close_review_tabs(self: &Rc<Self>) {
        let keys: Vec<PathBuf> = self
            .pages
            .borrow()
            .iter()
            .filter(|(_, page)| page.review.is_some())
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            let Some(page) = self.pages.borrow_mut().remove(&key) else {
                continue;
            };
            // A review page may be in another environment's view rather
            // than on screen; close it wherever it actually is.
            match self.view_of(&page.page) {
                Some(view) => view.close_page(&page.page),
                None => self.tabs().close_page(&page.page),
            }
        }
        self.publish_state();
    }

    /// Rebuild the changes face: HEAD content ↔ current buffer, diffed on
    /// a blocking thread.
    fn refresh_changes(self: &Rc<Self>, path: &Path, page: &Rc<EditorPage>) {
        if let Some(source) = page.review.clone() {
            self.refresh_review_diff(page, source);
            return;
        }
        let now = page
            .buffer
            .text(&page.buffer.start_iter(), &page.buffer.end_iter(), false)
            .to_string();
        // The file's OWN checkout, which is what `origin_root` is for and
        // the same bound a write to this page takes. It used to be the
        // user's workspace root for every tab, so a file open from another
        // environment's clone was asked of a repository that has no such
        // path: `head_content` answered `None`, `unwrap_or_default` made
        // that an empty left side, and an empty left side renders as every
        // line of the file being new (David, 2026-09-17: "In non-personal
        // envs, the diff view always seems to show full file creation").
        let worktree = worktree_at(&page.origin_root, &page.files);
        let file = path.to_path_buf();
        let encoding = page.encoding.get();
        let weak_page = Rc::downgrade(page);
        glib::spawn_future_local(async move {
            let handle = crate::runtime::runtime()
                .spawn_blocking(move || changes_face(&worktree, &file, now, encoding));
            let Ok(face) = handle.await else { return };
            let Some(page) = weak_page.upgrade() else {
                return;
            };
            if page.changes_view.get() {
                render_changes(&page.changes_holder, face);
            }
        });
    }

    /// Rebuild a review tab's diff: the merge base's blob against the
    /// branch's, both read off the main thread.
    fn refresh_review_diff(self: &Rc<Self>, page: &Rc<EditorPage>, source: ReviewSource) {
        let weak_page = Rc::downgrade(page);
        glib::spawn_future_local(async move {
            let handle = crate::runtime::runtime().spawn_blocking(move || {
                let blobs = match taste_git::GitWorkspace::discover(&source.root) {
                    Some(git) => git.review_blobs(&source.branch, &source.target, &source.rel),
                    None => Err(anyhow::anyhow!("this workspace is not a git repository")),
                };
                // What the attributes say is read where the branch's own
                // `.gitattributes` and config are: this checkout, the
                // peer, through git, which reads a pattern and runs nothing.
                let display = taste_devcontainer::Worktree::Local(source.root.clone())
                    .diff_display(
                        &source.rel,
                        &format!("{}...{}", source.target, source.branch),
                    );
                match blobs {
                    Ok(_) if display.binary => ChangesFace::Note(BINARY_BY_ATTRIBUTE.into()),
                    Ok(blobs) if blobs.binary => {
                        ChangesFace::Note("Binary file — nothing to show as lines.".into())
                    }
                    Ok(blobs) if blobs.absent() => ChangesFace::Note(format!(
                        "{} is on neither side of this comparison.",
                        source.rel.display()
                    )),
                    Ok(blobs) => ChangesFace::Diff(
                        crate::chatdoc::Edit {
                            path: source.rel.clone(),
                            old: blobs.base.unwrap_or_default(),
                            new: blobs.head.unwrap_or_default(),
                        },
                        display,
                    ),
                    // Say why rather than render an empty diff that reads
                    // as "the agent changed nothing".
                    Err(e) => ChangesFace::Note(format!("Cannot read this branch: {e}")),
                }
            });
            let Ok(face) = handle.await else { return };
            let Some(page) = weak_page.upgrade() else {
                return;
            };
            if page.changes_view.get() {
                render_changes(&page.changes_holder, face);
            }
        });
    }
}

/// Agent-facing buffer access — the ACP `fs/read_text_file` and
/// `fs/write_text_file` path.
///
/// A file the user has open is read and written as the buffer they can see,
/// so the agent gets their unsaved edits and their tab stays put. A file
/// they have NOT opened never becomes a widget: it is text plus a
/// [`FileFormat`], written through the same `taste_core::textfile` code the
/// editor's own saves use. So this whole path runs without a realized view,
/// without a display, and is exercised by taste-core's tests.
///
/// The ACP handlers are the caller, through `taste_core::ui_probe`. The
/// settle helpers below (`has_unsaved`, `buffer_save`, and `buffer_revert`)
/// are the conflict-resolution half and have no caller yet, so the block carries its own allow rather than leaving the build
/// noisy.
#[allow(dead_code)]
impl Editor {
    /// What the agent should see: the live buffer when the user has one
    /// open (unsaved edits included), else `None` for "read the file
    /// yourself" — the disk, which is what the agent's shell last left.
    pub fn buffer_text(&self, path: &Path) -> Option<String> {
        let pages = self.pages.borrow();
        let page = pages.get(path)?;
        let (start, end) = page.buffer.bounds();
        Some(page.buffer.text(&start, &end, true).to_string())
    }

    /// Whether `path` has edits the user has not saved. Only a real tab
    /// can be: an agent's write to an unopened file is saved as it is
    /// made.
    pub fn has_unsaved(&self, path: &Path) -> bool {
        self.pages
            .borrow()
            .get(path)
            .is_some_and(|page| page.buffer.is_modified())
    }

    /// Replace `path`'s contents and save.
    ///
    /// A file the user has open takes the change in the buffer they are
    /// looking at, as the lines that differ — one step of their undo
    /// history — and the buffer is saved, their unsaved typing with it.
    /// The agent read that typing (`buffer_text`), so what it wrote was
    /// written with it in view, and the disk then holds what the agent
    /// believes it does, which is what its next shell command reads. This
    /// is how VS Code's own agent edits, and the choice David made
    /// (2026-10-05). Until then an open, unsaved file had its DISK written
    /// behind it, and the conflict bar asked the user to choose.
    /// `literal`: saved as sent ([`FileFormat::literal`]) rather than as
    /// the user's own save of it would be, `.editorconfig` applied.
    pub fn buffer_write(self: &Rc<Self>, path: &Path, text: &str, literal: bool) -> Saving<()> {
        if let Some(page) = self.pages.borrow().get(path).cloned() {
            let (start, end) = page.buffer.bounds();
            let current = page.buffer.text(&start, &end, true).to_string();
            apply_minimal(&page.buffer, &current, text);
            // `persist_page`, not `save_page`: an agent writing a file in
            // its OWN environment is not the user editing a file they are
            // watching, and the read-only rule is about the second. The
            // agent's authority was already checked against its own
            // environment before this request was made.
            return self.persist_page_as(path, &page, agent_format(&page.file_format(), literal));
        }
        let text = text.to_string();
        self.write_headless(path, literal, move |buffer| {
            buffer.text = text;
            Ok(())
        })
    }

    /// Replace one exact string in `path` and save
    /// (`taste_core::agentedit::replace`): matched against the buffer the
    /// user is looking at when the file is open, and applied there as
    /// [`Self::buffer_write`] applies a whole text; against the disk
    /// otherwise.
    pub fn buffer_edit(
        self: &Rc<Self>,
        path: &Path,
        old: &str,
        new: &str,
        all: bool,
        literal: bool,
    ) -> Saving<taste_core::agentedit::Replaced> {
        if let Some(page) = self.pages.borrow().get(path).cloned() {
            let (start, end) = page.buffer.bounds();
            let current = page.buffer.text(&start, &end, true).to_string();
            let done = match taste_core::agentedit::replace(&current, old, new, all) {
                Ok(done) => done,
                Err(e) => return Box::pin(std::future::ready(Err(e))),
            };
            apply_minimal(&page.buffer, &current, &done.text);
            let saved =
                self.persist_page_as(path, &page, agent_format(&page.file_format(), literal));
            return Box::pin(async move { saved.await.map(|()| done) });
        }
        let (old, new) = (old.to_string(), new.to_string());
        self.write_headless(path, literal, move |buffer| {
            let done = taste_core::agentedit::replace(&buffer.text, &old, &new, all)?;
            buffer.text = done.text.clone();
            Ok(done)
        })
    }

    /// Load `path` from the disk, apply `edit`, and write it out, in the
    /// write lane and off the main thread: the load, the edit, and the
    /// write are one step there, so no other write of the editor's lands
    /// between them. No GTK on this path at all.
    fn write_headless<T: Send + 'static>(
        self: &Rc<Self>,
        path: &Path,
        literal: bool,
        edit: impl FnOnce(&mut HeadlessBuffer) -> Result<T, String> + Send + 'static,
    ) -> Saving<T> {
        let files = files_among(path, &self.access());
        // Same rule as an open page: the file's own checkout bounds the
        // write. An agent in `calm-1` writing a file it has not asked the
        // user to open still writes inside `calm-1`.
        let root = match self.owning_environment(path) {
            Some((_, root)) => root,
            None => self.workspace.checkout_path(),
        };
        let path = path.to_path_buf();
        let events = self.workspace.events.clone();
        self.lane.run(move || {
            Box::pin(async move {
                let written = crate::runtime::runtime()
                    .spawn_blocking(move || {
                        // Loaded even though the caller usually replaces the
                        // text: detection plus .editorconfig is what lets the
                        // write preserve line endings, BOM, and whitespace
                        // policy.
                        let (text, format) =
                            textfile::load_via(&files, &path).map_err(|e| e.to_string())?;
                        let mut buffer = HeadlessBuffer { text, format };
                        let outcome = edit(&mut buffer)?;
                        let format = agent_format(&buffer.format, literal);
                        textfile::save_via(&files, &root, &path, &buffer.text, &format)?;
                        Ok(outcome)
                    })
                    .await
                    .map_err(|e| format!("the write did not finish: {e}"))?;
                if written.is_ok() {
                    // Own changes are announced, not just watched for.
                    events.publish(taste_core::Event::GitStatusChanged);
                }
                written
            })
        })
    }
}

impl Editor {
    /// Mirror open files + dirty + active + mode into the shared IDE
    /// state, in the strip's order, which is the order a restart reopens
    /// them in.
    fn publish_state(&self) {
        let active = self
            .tabs()
            .selected_page()
            .and_then(|tab| self.page_by_tab(&tab).map(|(path, _)| path));
        // What the user has open is what is on screen: another
        // environment's stowed tabs are that environment's, and reporting
        // them here would describe an editor nobody is looking at.
        let files = (0..self.tabs().n_pages())
            .filter_map(|index| self.page_by_tab(&self.tabs().nth_page(index)))
            .map(|(path, page)| taste_core::ide_state::OpenFile {
                mode: self.tab_mode(&path, &page),
                dirty: page.buffer.is_modified(),
                active: Some(&path) == active.as_ref(),
                path,
            })
            .collect();
        self.workspace.ide.set_open_files(files);
    }

    /// How a tab shows its file now.
    fn tab_mode(&self, path: &Path, page: &EditorPage) -> taste_core::ide_state::TabMode {
        use taste_core::ide_state::TabMode;
        if page.changes_view.get() {
            TabMode::Changes
        } else if self.wysiwyg_active(path, page) {
            TabMode::Preview
        } else {
            TabMode::Edit
        }
    }

    /// The modes the tabs a restart reopens were left in: each is put back
    /// as its tab opens, whenever that is — at once, or once the checkout
    /// that holds it arrives (`await_checkout`).
    pub fn restore_modes(&self, modes: HashMap<PathBuf, taste_core::ide_state::TabMode>) {
        *self.restore_modes.borrow_mut() = modes;
    }

    /// Show `page` in `mode`, as the mode menu would.
    fn apply_mode(
        self: &Rc<Self>,
        path: &Path,
        page: &Rc<EditorPage>,
        mode: taste_core::ide_state::TabMode,
    ) {
        use taste_core::ide_state::TabMode;
        if self.tab_mode(path, page) == mode {
            return;
        }
        match mode {
            TabMode::Changes => self.set_changes_view(path, page, true),
            TabMode::Edit | TabMode::Preview => {
                page.raw_source.set(mode == TabMode::Edit);
                self.set_changes_view(path, page, false);
                self.refresh_markdown_mode(path, page);
            }
        }
        self.sync_toggle_to_selection();
    }

    /// A burst of files changed on disk: [`Self::on_file_changed`] for
    /// each one a tab has open, and nothing for the rest. The open tabs are
    /// a handful and the burst can be tens of thousands, so the tabs'
    /// paths are gathered once and each changed path costs one lookup —
    /// asking every path of a 28,126-file burst the whole question held the
    /// main thread 207 ms (2026-12-14).
    pub fn on_files_changed(self: &Rc<Self>, paths: &[PathBuf]) {
        let open: std::collections::HashSet<PathBuf> = {
            let pages = self.pages.borrow();
            let surfaces = self.surfaces.borrow();
            pages
                .keys()
                .cloned()
                .chain(surfaces.iter().filter_map(|(key, surface)| {
                    match &surface.kind {
                        SurfaceKind::View(_) => key
                            .to_str()
                            .and_then(|key| key.strip_prefix("view:"))
                            .map(PathBuf::from),
                        _ => None,
                    }
                }))
                .collect()
        };
        if open.is_empty() {
            return;
        }
        for path in paths {
            if open.contains(path) {
                self.on_file_changed(path);
            }
        }
    }

    /// A file changed on disk (agent, container build, terminal). Clean
    /// buffers reload in place; dirty buffers are flagged, never clobbered.
    /// The disk is read BEFORE deciding anything: our own saves echo back
    /// through the watcher, and only the content can tell an echo (not a
    /// conflict, even if the user typed since) from a real external change.
    pub fn on_file_changed(self: &Rc<Self>, path: &Path) {
        // A viewer does not follow its file: when the bytes on disk are no
        // longer the ones it shows, it says so and offers the reload.
        let viewer =
            self.surfaces
                .borrow()
                .get(&viewer_key(path))
                .and_then(|surface| match &surface.kind {
                    SurfaceKind::View(page) => Some((page.clone(), surface.tab.clone())),
                    _ => None,
                });
        if let Some((page, tab)) = viewer {
            let files = files_among(path, &self.access());
            let read_path = path.to_path_buf();
            let weak = Rc::downgrade(&page);
            let editor = Rc::downgrade(self);
            glib::spawn_future_local(async move {
                let handle = crate::runtime::runtime().spawn_blocking(move || {
                    files
                        .read(&read_path)
                        .map(|b| crate::viewer::fingerprint(&b))
                });
                let Ok(Ok(fingerprint)) = handle.await else {
                    return;
                };
                if let Some(page) = weak.upgrade() {
                    if page.file_changed(fingerprint) {
                        if let Some(editor) = editor.upgrade() {
                            editor.note_unseen_change(&tab);
                        }
                    }
                }
            });
            return;
        }
        let Some((files, saves)) = self
            .pages
            .borrow()
            .get(path)
            .map(|page| (page.files.clone(), page.saves.get()))
        else {
            return;
        };
        let weak = Rc::downgrade(self);
        let path = path.to_path_buf();
        glib::spawn_future_local(async move {
            let read_path = path.clone();
            let handle = crate::runtime::runtime()
                .spawn_blocking(move || textfile::read_text(&files, &read_path));
            let Ok(Ok((raw, encoding))) = handle.await else {
                return; // deleted or unreadable; the tree reflects that
            };
            let Some(editor) = weak.upgrade() else { return };
            let Some(page) = editor.pages.borrow().get(&path).cloned() else {
                return; // closed meanwhile
            };
            // Saved while this read was out: what it read may be the file
            // from before that save, and it says nothing about the file
            // now. It is read again. Judged as it stood, it read as a
            // change from outside, the page reloaded its own older text,
            // and the next save — an agent's edit to the same file, a
            // second later — wrote that over the edit between. An agent
            // editing a document open in a tab, a few edits a second, each
            // reported as made, found three of them gone the next day
            // (David, 2026-11-11: "What kind of lost edits? I haven't made
            // any changes").
            // A save still out may have written what this read: until it
            // answers, the page cannot tell its own bytes from anyone
            // else's. It looks again then (`Editor::persist_page_as`).
            if page.saving.get() > 0 {
                page.recheck.set(true);
                return;
            }
            if page.saves.get() != saves {
                editor.on_file_changed(&path);
                return;
            }
            if page.saved_hash.get() == Some(content_hash(&raw)) {
                // Our own last save echoing back — or an external write that
                // restored exactly those bytes. Either way disk equals the
                // last save, so a conflict warning no longer applies.
                if page.warned.replace(false) {
                    page.conflict_bar.set_revealed(false);
                    page.page.set_indicator_icon(gtk::gio::Icon::NONE);
                    set_dirty_dot(&page.page, editor.git_dirty.borrow().contains_key(&path));
                    page.page.set_tooltip(&editor.shown_path(&path));
                }
                return;
            }
            if page.buffer.is_modified() {
                page.warned.set(true);
                page.page
                    .set_indicator_icon(Some(&gtk::gio::ThemedIcon::new(
                        "dialog-warning-symbolic",
                    )));
                page.page.set_tooltip(&format!(
                    "{} changed on disk while you have unsaved edits",
                    editor.shown_path(&path)
                ));
                page.page.set_indicator_activatable(true);
                page.page.set_indicator_tooltip(
                    "Changed on disk while you have unsaved edits — the bar above the \
                     file says what each choice does",
                );
                page.conflict_bar
                    .set_title("This file changed on disk while you have unsaved edits");
                page.conflict_bar.set_revealed(true);
                editor.note_unseen_change(&page.page);
                return;
            }
            // The buffer will now mirror these bytes: a later write of the
            // very same content (a revert) must not read as "our echo".
            page.saved_hash.set(Some(content_hash(&raw)));
            let (content, crlf, bom) = normalize_load(&raw);
            // Identical content (a touch, a same-bytes rewrite): a set_text
            // would force a full re-highlight — comments flash white. Skip.
            let current =
                page.buffer
                    .text(&page.buffer.start_iter(), &page.buffer.end_iter(), true);
            if current == content {
                return;
            }
            page.crlf.set(crlf);
            page.bom.set(bom);
            if encoding.is_some() {
                page.encoding.set(encoding);
            }
            let held = hold_scroll(&page.view, &page.scroller);
            dismiss_suggestion(&page);
            // Re-evaluate the performance guard: an agent may have rewritten
            // a small file into a huge one (or vice versa).
            let was_plain = page.plain.get();
            page.plain.set(!highlighting_ok(&path, &content));
            // As the lines that differ, in one step Ctrl+Z takes back — a
            // `sed`, a `git checkout`, or a tool run in the container is
            // as undoable as an edit the agent made through the IDE — and
            // the cursor, like every mark, stays with the text it was in.
            apply_minimal(&page.buffer, current.as_str(), &content);
            page.buffer.set_modified(false);
            editor.note_unseen_change(&page.page);
            // The reload resolves any earlier conflict warning.
            if page.warned.replace(false) {
                page.conflict_bar.set_revealed(false);
                page.page.set_indicator_icon(gtk::gio::Icon::NONE);
                page.page.set_tooltip(&editor.shown_path(&path));
            }
            restore_scroll(&page.view, &page.scroller, held);
            if was_plain != page.plain.get() || editor.wysiwyg_active(&path, &page) {
                editor.refresh_markdown_mode(&path, &page);
            }
            if page.changes_view.get() {
                editor.refresh_changes(&path, &page);
            }
        });
    }

    /// A tab's file changed — reloaded by itself, or waiting on the user —
    /// while the tab was not the one in front: it needs attention, which
    /// the tab bar draws as a line under the tab, or lights the bar's edge
    /// when the tab is scrolled out of sight (`AdwTabPage:needs-attention`,
    /// the way GNOME Console marks a terminal's activity). Selecting the
    /// tab clears it. A tab in front is being looked at, and gets nothing
    /// (David, 2026-10-05: "Tabs with (1) changes to the file outside the
    /// IDE or (2) where the IDE has auto-reloaded the file but it hasn't
    /// been viewed yet should have some sort of indicator or badge").
    fn note_unseen_change(&self, tab: &adw::TabPage) {
        if self.tabs().selected_page().as_ref() != Some(tab) {
            tab.set_needs_attention(true);
        }
    }

    /// Save on the USER's behalf (Ctrl+S, save-and-close). Another
    /// environment's file is saved into that environment's checkout, as
    /// Personal's is into Personal's: what was once refused here, the user
    /// may do in any environment (David, 2026-10-26: "There really isn't
    /// any reason to not let humans leverage the other envs more
    /// directly"). An agent working there meanwhile meets the edit as it
    /// meets any other change to its files.
    fn save_page(self: &Rc<Self>, path: &Path, page: &Rc<EditorPage>) -> Saving<()> {
        // A review tab is a pair of blobs, not a file. There is nowhere for
        // a save to go, and the key it is filed under is not a path.
        if let Some(source) = &page.review {
            let message = format!(
                "Read-only: this is {}, read from the repository — not a file on disk. \
                 Merge the branch to bring its work into your checkout.",
                source.comparison()
            );
            self.flag_save_failure(page, &message);
            return Box::pin(std::future::ready(Err(message)));
        }
        self.persist_page(path, page)
    }

    /// Write the buffer out. On failure the tab is flagged AND the caller
    /// learns about it — a failed save must never let a close path discard
    /// the buffer.
    ///
    /// Bounded by the file's OWN checkout and that checkout's mode, not by
    /// the window's: an agent working in `calm-1` writes files under
    /// `calm-1`, and applying its edit through the buffer the user is
    /// watching must not be refused for being outside the user's
    /// workspace. The write policy still applies — it is simply the
    /// policy of the environment that owns the file.
    fn persist_page(self: &Rc<Self>, path: &Path, page: &Rc<EditorPage>) -> Saving<()> {
        self.persist_page_as(path, page, page.file_format())
    }

    /// [`Self::persist_page`] in `format`: an agent's literal write is the
    /// one save of an open page that is not in the page's own.
    ///
    /// The text is taken now, and written in the editor's write lane off
    /// the main thread, where a file in a VM is a round trip over ssh: the
    /// window does not wait on it, and saves answer in the order they were
    /// made. The page is told when the write answers.
    fn persist_page_as(
        self: &Rc<Self>,
        path: &Path,
        page: &Rc<EditorPage>,
        format: FileFormat,
    ) -> Saving<()> {
        let (start, end) = page.buffer.bounds();
        let text = page.buffer.text(&start, &end, true).to_string();
        let edits = page.edits.get();
        let files = page.files.clone();
        let root = page.origin_root.clone();
        page.saving.set(page.saving.get() + 1);
        let weak = Rc::downgrade(self);
        let page = page.clone();
        let path = path.to_path_buf();
        self.lane.run(move || {
            Box::pin(async move {
                let target = path.clone();
                // Rendering the bytes, and refusing what the write policy
                // refuses, is the same code the agent's write path uses —
                // one implementation so the two can never drift.
                let written = crate::runtime::runtime()
                    .spawn_blocking(move || {
                        textfile::save_via(&files, &root, &target, &text, &format)
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("the save did not finish: {e}")));
                page.saving.set(page.saving.get() - 1);
                let Some(editor) = weak.upgrade() else {
                    return written.map(|_| ());
                };
                let answered = editor.saved(&path, &page, written, edits);
                if page.saving.get() == 0 && page.recheck.replace(false) {
                    editor.on_file_changed(&path);
                }
                answered
            })
        })
    }

    /// What a save of `page` that answered `written` leaves on it. The
    /// buffer is clean only if `edits` is still its count of changes:
    /// typing while the write was out is unsaved.
    fn saved(
        &self,
        path: &Path,
        page: &EditorPage,
        written: Result<u64, String>,
        edits: u64,
    ) -> Result<(), String> {
        match written {
            Ok(hash) => {
                if page.edits.get() == edits {
                    page.buffer.set_modified(false);
                }
                page.saved_hash.set(Some(hash));
                page.saves.set(page.saves.get() + 1);
                // Saving resolves a disk conflict in your favor.
                page.conflict_bar.set_revealed(false);
                if page.warned.replace(false) {
                    // The warning covered the git dot; the file was just
                    // written with new content, so dirty is the safe bet
                    // until the next status sync corrects it.
                    page.page.set_indicator_icon(gtk::gio::Icon::NONE);
                    set_dirty_dot(&page.page, true);
                    page.page.set_tooltip(&self.shown_path(path));
                }
                // Own changes are announced, not just watched for: the
                // Dirty filter and status badges update immediately.
                self.workspace
                    .events
                    .publish(taste_core::Event::GitStatusChanged);
                Ok(())
            }
            Err(message) => {
                self.flag_save_failure(page, &message);
                Err(message)
            }
        }
    }

    fn flag_save_failure(&self, page: &EditorPage, message: &str) {
        page.warned.set(true);
        page.page.set_tooltip(message);
        page.page
            .set_indicator_icon(Some(&gtk::gio::ThemedIcon::new("dialog-warning-symbolic")));
        page.page.set_indicator_activatable(true);
        page.page.set_indicator_tooltip(message);
    }

    /// A file as its tab's tooltip names it: its path in its checkout, and
    /// the environment when that is not Personal's. Where the checkout
    /// sits — a directory in a VM, `/var/home/core/taste/<key>/primary/…`
    /// — means nothing on this machine.
    pub(crate) fn shown_path(&self, path: impl AsRef<Path>) -> String {
        shown_path_in(self.workspace.root(), path.as_ref())
    }
}

/// The format an agent's write of a file in `format` is saved in: as sent
/// when `literal`, else the file's own, as the user's save would be.
fn agent_format(format: &FileFormat, literal: bool) -> FileFormat {
    if literal {
        format.literal()
    } else {
        format.clone()
    }
}

/// [`Editor::shown_path`] for the workspace at `root`.
fn shown_path_in(root: &Path, path: &Path) -> String {
    let guest = taste_devcontainer::provision::guest_workspace_dir(root);
    if let Ok(rest) = path.strip_prefix(&guest) {
        let mut parts = rest.components();
        if let Some(env) = parts.next() {
            let env = env.as_os_str().to_string_lossy();
            let rel = parts.as_path().display();
            return if env == "primary" {
                rel.to_string()
            } else {
                format!("{rel} · {env}")
            };
        }
    }
    match path.strip_prefix(root) {
        Ok(rel) => rel.display().to_string(),
        Err(_) => path.display().to_string(),
    }
}

impl Editor {
    /// Apply an already-read `.editorconfig`: indentation on the view now,
    /// whitespace policy recorded for save time.
    ///
    /// Pure widget work. The file walk that produced `config` happened
    /// once, off the main thread — it used to happen twice, here, because
    /// the save-time half read the file a second time.
    fn apply_editorconfig(&self, config: &taste_core::textfile::EditorConfig, page: &EditorPage) {
        if let Some(spaces) = config.indent_spaces {
            page.view.set_insert_spaces_instead_of_tabs(spaces);
        }
        // A width of -1 is `indent_size = tab`: follow tab_width.
        if let Some(width) = config.indent_width {
            page.view.set_indent_width(width);
        }
        if let Some(width) = config.tab_width {
            page.view.set_tab_width(width);
        }
        // The save-time half follows the same rules the agent's writes do:
        // one reader, one answer.
        let mut format = page.file_format();
        config.apply_to(&mut format);
        page.set_file_format(&format);
        // max_line_length: the right-margin guide line.
        if let Some(width) = config.max_line_len {
            page.view.set_right_margin_position(width);
            page.view.set_show_right_margin(true);
        }
    }

    fn wysiwyg_active(&self, path: &Path, page: &EditorPage) -> bool {
        // A notebook is drawn whatever its size and however long its lines
        // — a picture output is one line of base64 — since it is parsed
        // off this thread (`crate::notebook`).
        if is_notebook(path) {
            return !page.raw_source.get();
        }
        // An SVG is drawn by the helper, whatever its lines — a path's
        // data is often one long line, which makes the file plain — and an
        // HTML page by WebKit, minified or not.
        if is_svg(path) || is_html(path) {
            return !page.raw_source.get();
        }
        is_markdown(path)
            && !page.raw_source.get()
            && !page.plain.get()
            && page.buffer.char_count() <= MAX_WYSIWYG_CHARS
    }

    /// Go to `line` of an open page: the source's cursor there, and a
    /// document on its preview the preview's place for it in view, the
    /// preview kept — a search result clicked into a previewed document
    /// turned it to its source, which is not where the reader was (David,
    /// 2026-11-15: "Clicking on search results doesn't go the right part
    /// of markdown files in preview mode").
    fn jump_in(self: &Rc<Self>, path: &Path, page: &Rc<EditorPage>, line: u32) {
        jump_to_line(&page.view, &page.buffer, line);
        self.reveal_in_preview(path, page, line);
    }

    /// `line` of a Markdown document on its preview face, put in view on
    /// it (`doc_text::DocView::reveal_line`) — once the text read in, or
    /// edited, is drawn, when its restyle is still on its way.
    fn reveal_in_preview(&self, path: &Path, page: &EditorPage, line: u32) {
        if is_markdown(path)
            && !is_notebook(path)
            && !page.changes_view.get()
            && self.wysiwyg_active(path, page)
        {
            page.doc.reveal_line(line, page.restyle_queued.get());
        }
    }

    /// Reconcile language + styling with the page's markdown mode.
    fn refresh_markdown_mode(&self, path: &Path, page: &EditorPage) {
        // Minimapping a plain-guard giant file would cost what the guard
        // exists to avoid.
        page.map.set_visible(!page.plain.get());
        if page.plain.get() {
            // Performance guard: no syntax regexes, no restyling.
            page.buffer.set_language(None);
            page.view.set_show_line_numbers(true);
            page.view.set_editable(true);
            // A notebook's face is drawn whatever its source's lines —
            // its pictures are base64 on one line each — and an SVG's,
            // whose path data is one, and an HTML page's, minified or
            // not; anything else plain has no other face.
            if !is_notebook(path) && !is_svg(path) && !is_html(path) {
                return;
            }
        } else {
            // The edit face is always a real, highlighted source editor.
            page.buffer.set_language(source_language(path).as_ref());
            page.view.set_show_line_numbers(true);
            // Every environment's file is edited here, another's as well
            // as Personal's.
            page.view.set_editable(true);
        }
        if is_svg(path) {
            if self.wysiwyg_active(path, page) {
                self.show_svg(page);
            }
        } else if is_html(path) {
            if self.wysiwyg_active(path, page) {
                self.show_html(path, page);
            }
        } else if self.wysiwyg_active(path, page) {
            // Full-quality preview: a Markdown document written into a
            // read-only text view (`crate::doc_text`), a notebook into its
            // cells' widgets.
            let text = page
                .buffer
                .text(&page.buffer.start_iter(), &page.buffer.end_iter(), true)
                .to_string();
            // An MDX document's Markdown, without what only its compiler
            // could run (`crate::mdx`).
            let text = if crate::mdx::is_mdx(path) {
                crate::mdx::prose(&text)
            } else {
                text
            };
            let events = self.workspace.events.clone();
            let on_link: std::rc::Rc<dyn Fn(&str)> = std::rc::Rc::new(move |url: &str| {
                events.publish(taste_core::Event::OpenUrlRequested(url.to_string()));
            });
            // With its place, so its images are read from beside it —
            // through this page's own files service, bounded by its own
            // checkout.
            let open_events = self.workspace.events.clone();
            let images = crate::markdown_view::DocumentBase {
                files: page.files.clone(),
                dir: path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| page.origin_root.clone()),
                root: page.origin_root.clone(),
                open_file: std::rc::Rc::new(move |path, at| {
                    open_events.publish(taste_core::Event::OpenFileRequested { path, at });
                }),
            };
            // Double-buffered: the next rendering is built beside the one
            // on screen and takes its place in one step once its pictures
            // and diagrams are in — or after a moment, whichever is first —
            // so an edit or a reload never shows the page torn down, half
            // empty, or jumping as images fill in and the scroll is
            // clamped (David, 2026-10-09: "Ensure Markdown preview updates
            // get double-buffered to avoid jank"). The first rendering has
            // nothing to stand behind, and shows as it fills.
            if !is_notebook(path) {
                page.doc.present(&text, on_link, images, PREVIEW_SWAP_WAIT);
                if !page.changes_view.get() {
                    self.show_face(path, page);
                }
                return;
            }
            let (fresh, ready) = self
                .notebook_session(path, page)
                .render(text, images, on_link);
            let generation = page.preview_generation.get() + 1;
            page.preview_generation.set(generation);
            let holder = page.preview_holder.clone();
            let swap: Rc<dyn Fn()> = {
                let holder = holder.clone();
                let latest = page.preview_generation.clone();
                Rc::new(move || {
                    if latest.get() != generation || fresh.parent().is_some() {
                        return;
                    }
                    let adjustment = holder
                        .ancestor(gtk::ScrolledWindow::static_type())
                        .and_downcast::<gtk::ScrolledWindow>()
                        .map(|scroller| scroller.vadjustment());
                    let held = adjustment.as_ref().map(|a| a.value());
                    while let Some(child) = holder.first_child() {
                        holder.remove(&child);
                    }
                    holder.append(&fresh);
                    if let (Some(adjustment), Some(value)) = (adjustment, held) {
                        adjustment.set_value(value);
                        // And after the new rendering's first layout, which
                        // is when its height is known.
                        glib::idle_add_local_once(move || {
                            let top = (adjustment.upper() - adjustment.page_size()).max(0.0);
                            adjustment.set_value(value.min(top));
                        });
                    }
                })
            };
            if holder.first_child().is_none() {
                swap();
            } else {
                let on_ready = swap.clone();
                ready.when_ready(move || on_ready());
                glib::timeout_add_local_once(PREVIEW_SWAP_WAIT, move || swap());
            }
        }
        if !page.changes_view.get() {
            self.show_face(path, page);
        }
    }

    /// An HTML file's preview: the buffer as WebKit draws it, with what it
    /// links to read from beside it in its own checkout.
    fn show_html(&self, path: &Path, page: &EditorPage) {
        let text = page
            .buffer
            .text(&page.buffer.start_iter(), &page.buffer.end_iter(), true)
            .to_string();
        let existing = page.html.borrow().clone();
        let preview = match existing {
            Some(preview) => preview,
            None => {
                let open_events = self.workspace.events.clone();
                let base = crate::markdown_view::DocumentBase {
                    files: page.files.clone(),
                    dir: path
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| page.origin_root.clone()),
                    root: page.origin_root.clone(),
                    open_file: Rc::new(move |path, at| {
                        open_events.publish(taste_core::Event::OpenFileRequested { path, at });
                    }),
                };
                let url_events = self.workspace.events.clone();
                let preview = crate::html_view::HtmlPreview::new(
                    base,
                    path,
                    Rc::new(move |url: &str| {
                        url_events.publish(taste_core::Event::OpenUrlRequested(url.to_string()));
                    }),
                );
                page.stack.add_named(&preview.view, Some("web"));
                *page.html.borrow_mut() = Some(preview.clone());
                preview
            }
        };
        preview.show(text);
    }

    /// An SVG's preview: the buffer drawn by the confined helper — the
    /// IDE's process never parses it — at the window's scale, and again at
    /// a zoom's when one goes past it, sharp at any size.
    fn show_svg(&self, page: &EditorPage) {
        let svg = page
            .buffer
            .text(&page.buffer.start_iter(), &page.buffer.end_iter(), true)
            .to_string();
        // Out of the cell before the match: the arm that makes one writes
        // it, and a borrow held through the match would still be there.
        let existing = page.svg.borrow().clone();
        let image = match existing {
            Some(image) => image,
            None => {
                let image = crate::viewer::ZoomImage::new(
                    &gtk::gdk::Paintable::new_empty(1, 1),
                    (1.0, 1.0),
                );
                page.stack.add_named(&image.scroller, Some("image"));
                // Its zoom menu closing gives the picture the keyboard back.
                let scroller = image.scroller.downgrade();
                image.connect_zoom_closed(Rc::new(move || {
                    if let Some(scroller) = scroller.upgrade() {
                        scroller.grab_focus();
                    }
                }));
                *page.svg.borrow_mut() = Some(image.clone());
                image
            }
        };
        let family = crate::mermaid::interface_family();
        let svg = std::sync::Arc::new(svg);
        let latest = page.svg_generation.clone();
        let weak = Rc::downgrade(&image);
        let draw: Rc<dyn Fn(f64)> = Rc::new(move |scale: f64| {
            let generation = latest.get() + 1;
            latest.set(generation);
            let (svg, family, latest, weak) =
                (svg.clone(), family.clone(), latest.clone(), weak.clone());
            glib::spawn_future_local(async move {
                let drawn = crate::runtime::runtime()
                    .spawn_blocking(move || crate::mermaid::svg_pixels(&svg, &family, scale as f32))
                    .await
                    .unwrap_or_else(|e| Err(format!("the renderer stopped: {e}")));
                let Some(image) = weak.upgrade() else { return };
                if latest.get() != generation {
                    return;
                }
                match drawn {
                    Ok(pixels) if pixels.width > 0 && pixels.height > 0 => {
                        let natural = (
                            f64::from(pixels.logical_width),
                            f64::from(pixels.logical_width) * f64::from(pixels.height)
                                / f64::from(pixels.width),
                        );
                        let stride = pixels.width as usize * 4;
                        let texture = gtk::gdk::MemoryTexture::new(
                            pixels.width as i32,
                            pixels.height as i32,
                            gtk::gdk::MemoryFormat::R8g8b8a8Premultiplied,
                            &glib::Bytes::from_owned(pixels.rgba),
                            stride,
                        );
                        image.set_picture(&texture, natural, scale);
                    }
                    Ok(_) => image.show_error("it has no size"),
                    Err(why) => image.show_error(&why),
                }
            });
        });
        image.set_redraw(draw.clone());
        draw(f64::from(crate::mermaid::display_scale()));
    }

    /// The page's notebook session, made the first time it is asked for:
    /// its kernel runs in the container of the environment the notebook is
    /// in, another environment's as much as the user's own, and its cells
    /// are run and saved there.
    fn notebook_session(&self, path: &Path, page: &EditorPage) -> Rc<crate::notebook::Session> {
        if let Some(session) = page.notebook.borrow().as_ref() {
            return session.clone();
        }
        let env = page
            .foreign_env
            .clone()
            .unwrap_or_else(taste_core::environment::EnvironmentId::primary);
        // Its kernel runs in the container of the environment it belongs
        // to, another environment's as much as the user's own.
        let exec = match &page.foreign_env {
            None => Some(self.workspace.exec.clone()),
            Some(foreign) => self
                .environments
                .borrow()
                .as_ref()
                .and_then(|environments| environments.get(foreign))
                .map(|supervisor| supervisor.exec().clone()),
        };
        let env_for_session = env.clone();
        let hook = self.on_prompt_agent.borrow().clone();
        let on_prompt: Rc<dyn Fn(String, (String, String))> = Rc::new(move |prompt, attachment| {
            if let Some(hook) = hook.as_ref() {
                hook(env.clone(), prompt, Some(attachment));
            }
        });
        let session = crate::notebook::Session::new(
            path.to_path_buf(),
            env_for_session,
            exec,
            true,
            page.buffer.clone(),
            on_prompt,
        );
        *page.notebook.borrow_mut() = Some(session.clone());
        // Its kernel bar over the whole page, map and all.
        page.notice.append(session.bar());
        // Its kernel is one of its environment's Tasks entry's.
        crate::kernels::kernels().register(&session);
        session
    }

    /// Where a notebook's Prompt Agent goes: the window hands the prompt
    /// and its attachment to the environment's agent.
    pub fn set_on_prompt_agent(
        &self,
        hook: Rc<dyn Fn(taste_core::environment::EnvironmentId, String, Option<(String, String)>)>,
    ) {
        *self.on_prompt_agent.borrow_mut() = Some(hook);
    }

    // --- AI ghost text (Tab accepts, Esc dismisses) ---------------------

    /// Show a suggestion in the selected page. Not yet wired to ACP.
    #[allow(dead_code)]
    pub fn show_suggestion(self: &Rc<Self>, text: &str) {
        let Some((_, page)) = self.selected() else {
            return;
        };
        dismiss_suggestion(&page);
        let mark = page.buffer.get_insert();
        let mut iter = page.buffer.iter_at_mark(&mark);
        let offset = iter.offset();
        page.buffer.insert(&mut iter, text);
        let tag = suggestion_tag(&page.buffer);
        let start = page.buffer.iter_at_offset(offset);
        let end = page
            .buffer
            .iter_at_offset(offset + text.chars().count() as i32);
        page.buffer.apply_tag(&tag, &start, &end);
        page.buffer
            .place_cursor(&page.buffer.iter_at_offset(offset));
        *page.suggestion.borrow_mut() = Some((offset, text.to_string()));
    }

    fn install_page_keys(self: &Rc<Self>, path: PathBuf, page: &Rc<EditorPage>) {
        let controller = gtk::EventControllerKey::new();
        controller.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        let weak_page = Rc::downgrade(page);
        controller.connect_key_pressed(move |_, key, _, modifier| {
            let (Some(editor), Some(page)) = (weak.upgrade(), weak_page.upgrade()) else {
                return glib::Propagation::Proceed;
            };
            if key == gtk::gdk::Key::s && modifier.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
                // Failure feedback lands on the tab (⚠ + tooltip).
                glib::spawn_future_local(editor.save_page(&path, &page));
                return glib::Propagation::Stop;
            }
            if page.suggestion.borrow().is_some() {
                match key {
                    gtk::gdk::Key::Tab => {
                        accept_suggestion(&page);
                        return glib::Propagation::Stop;
                    }
                    gtk::gdk::Key::Escape => {
                        dismiss_suggestion(&page);
                        return glib::Propagation::Stop;
                    }
                    _ => dismiss_suggestion(&page),
                }
            }
            glib::Propagation::Proceed
        });
        page.view.add_controller(controller);
    }
}

/// What the changes face shows: a diff, or a sentence about why not.
/// The checkouts one dirty-dot pass has to cover: the window's own, plus
/// every open page's, each exactly once.
///
/// The window's is always among them even with no page from it, because a
/// page created between two passes reads the map this fills for its first
/// dot, and the user's own checkout is where most pages come from. The
/// rest are the environments whose files are open — a fleet's worth of
/// tabs is a handful of roots, not one per tab, and a `status` that
/// recurses untracked directories is not a thing to run twice for the
/// same one.
fn status_roots<'a>(window: &Path, pages: impl Iterator<Item = &'a PathBuf>) -> Vec<PathBuf> {
    let mut roots = vec![window.to_path_buf()];
    for root in pages {
        if !roots.contains(root) {
            roots.push(root.clone());
        }
    }
    roots
}

/// The changes face for one file: what HEAD has for it in its own
/// checkout, against what the buffer holds now.
///
/// `root` is the file's checkout, not the window's — see
/// [`Editor::refresh_changes`]. The two ways of not having a left side are
/// kept apart on purpose: a file HEAD does not carry is genuinely new, and
/// all of it IS added, while a repository that cannot be found or a file
/// outside it is a question this cannot answer — and answering it with an
/// empty left side is how a diff comes to claim the user wrote a file they
/// did not touch.
fn changes_face(
    worktree: &Worktree,
    file: &Path,
    now: String,
    encoding: Option<&'static textfile::Encoding>,
) -> ChangesFace {
    let Some(workdir) = worktree.workdir() else {
        return ChangesFace::Note("This file's checkout is not a git repository.".into());
    };
    let Ok(rel) = file.strip_prefix(&workdir) else {
        return ChangesFace::Note(
            "This file is outside its checkout, so there is nothing to compare it with.".into(),
        );
    };
    // A file kept in another encoding in the repository itself is decoded
    // as the page was; one kept as UTF-8 there and converted only in the
    // working tree (`working-tree-encoding`) is UTF-8 in HEAD already.
    let old = worktree
        .head_content(rel)
        .or_else(|| {
            let bytes = worktree.head_bytes(rel)?;
            let (text, malformed) = encoding?.decode_without_bom_handling(&bytes);
            (!malformed).then(|| normalize_load(&text).0)
        })
        .unwrap_or_default();
    if old == now {
        return ChangesFace::Note("No changes since the last commit.".into());
    }
    let display = worktree.diff_display(rel, "HEAD");
    if display.binary {
        return ChangesFace::Note(BINARY_BY_ATTRIBUTE.into());
    }
    ChangesFace::Diff(
        crate::chatdoc::Edit {
            path: file.to_path_buf(),
            old,
            new: now,
        },
        display,
    )
}

/// What the changes face says of a file the repository's attributes mark
/// `-diff` or `binary`.
const BINARY_BY_ATTRIBUTE: &str =
    "Marked binary in .gitattributes, so there are no lines to compare.";

enum ChangesFace {
    /// The diff, shown as the file's attributes say ([`DiffDisplay`]).
    Diff(crate::chatdoc::Edit, DiffDisplay),
    Note(String),
}

/// Draw the changes face: the path and its counts over the diff (side by
/// side or unified as the width allows), or the note.
fn render_changes(holder: &gtk::Box, face: ChangesFace) {
    while let Some(child) = holder.first_child() {
        holder.remove(&child);
    }
    match face {
        ChangesFace::Note(text) => {
            holder.append(
                &gtk::Label::builder()
                    .label(text)
                    .xalign(0.0)
                    .wrap(true)
                    .css_classes(["dim-label"])
                    .build(),
            );
        }
        ChangesFace::Diff(edit, display) => {
            let named = |from: usize, len: usize| display.function_for(from, len).map(String::from);
            let view =
                crate::chatdoc::diff_view_named(&edit, None, crate::chatdoc::Layout::Auto, &named);
            holder.append(&crate::chatdoc::diff_header(
                &edit,
                view.added,
                view.removed,
                None,
            ));
            if !display.generated {
                holder.append(&view.widget);
                return;
            }
            // A generated file's diff is folded: its lines are a tool's,
            // and its counts above say how much it moved. One click shows
            // it all the same.
            let folded = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            folded.append(
                &gtk::Label::builder()
                    .label("Generated, as .gitattributes marks it (linguist-generated).")
                    .xalign(0.0)
                    .hexpand(true)
                    .wrap(true)
                    .css_classes(["dim-label"])
                    .build(),
            );
            let show = gtk::Button::builder()
                .label("Show Diff")
                .valign(gtk::Align::Center)
                .build();
            folded.append(&show);
            holder.append(&folded);
            let (holder, diff) = (holder.clone(), view.widget.clone());
            show.connect_clicked(move |_| {
                holder.remove(&folded);
                holder.append(&diff);
            });
        }
    }
}

fn is_notebook(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()) == Some("ipynb")
}

/// Whether a file has a face besides its source: Markdown's preview, a
/// notebook's cells, an SVG's picture, an HTML file's page.
fn has_preview(path: &Path) -> bool {
    is_markdown(path) || is_notebook(path) || is_svg(path) || is_html(path)
}

/// A plain text file, whose lines may be wrapped from its tab bar (David,
/// 2026-10-21: "Have a toggle for open txt files to wrap or not").
fn is_text_file(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ["txt", "text", "log"]
            .iter()
            .any(|t| e.eq_ignore_ascii_case(t))
    })
}

fn wrap_mode(wrap: bool) -> gtk::WrapMode {
    if wrap {
        gtk::WrapMode::WordChar
    } else {
        gtk::WrapMode::None
    }
}

thread_local! {
    /// Whether a text file wraps, as the toggle last left it: the next one
    /// opened follows.
    static LAST_WRAP: Cell<bool> = const { Cell::new(true) };
}

/// An SVG file: XML to edit, a picture to preview (David, 2026-10-20: "I
/// want SVG viewing").
fn is_svg(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
}

/// An HTML file: markup to edit, a page to preview, drawn by WebKit
/// (`crate::html_view`).
fn is_html(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ["html", "htm", "xhtml"]
            .iter()
            .any(|h| e.eq_ignore_ascii_case(h))
    })
}

/// Markdown, or MDX, which is edited and previewed as Markdown
/// (`crate::mdx`).
fn is_markdown(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("md") | Some("markdown")
    ) || crate::mdx::is_mdx(path)
}

fn jump_to_line(view: &sourceview5::View, buffer: &sourceview5::Buffer, line: u32) {
    let mut iter = buffer
        .iter_at_line(line.saturating_sub(1) as i32)
        .unwrap_or_else(|| buffer.end_iter());
    buffer.place_cursor(&iter);
    view.scroll_to_iter(&mut iter, 0.1, false, 0.0, 0.3);
}

fn accept_suggestion(page: &EditorPage) {
    let Some((offset, text)) = page.suggestion.borrow_mut().take() else {
        return;
    };
    let tag = suggestion_tag(&page.buffer);
    let start = page.buffer.iter_at_offset(offset);
    let end = page
        .buffer
        .iter_at_offset(offset + text.chars().count() as i32);
    page.buffer.remove_tag(&tag, &start, &end);
    page.buffer.place_cursor(&end);
}

fn dismiss_suggestion(page: &EditorPage) {
    let Some((offset, text)) = page.suggestion.borrow_mut().take() else {
        return;
    };
    let mut start = page.buffer.iter_at_offset(offset);
    let mut end = page
        .buffer
        .iter_at_offset(offset + text.chars().count() as i32);
    page.buffer.delete(&mut start, &mut end);
}

fn suggestion_tag(buffer: &sourceview5::Buffer) -> gtk::TextTag {
    let table = buffer.tag_table();
    match table.lookup("ai-suggestion") {
        Some(tag) => tag,
        None => {
            let tag = gtk::TextTag::builder()
                .name("ai-suggestion")
                .foreground(crate::palette::MUTED)
                .style(gtk::pango::Style::Italic)
                .build();
            table.add(&tag);
            tag
        }
    }
}

/// Follow the libadwaita dark/light preference with matching Adwaita schemes.
pub(crate) fn apply_scheme_for_style(buffer: &sourceview5::Buffer) {
    let dark = adw::StyleManager::default().is_dark();
    let scheme_id = if dark { "Adwaita-dark" } else { "Adwaita" };
    // Re-setting the same scheme forces a full re-highlight (comments
    // flash unstyled); only act on a real change.
    if buffer.style_scheme().map(|s| s.id().to_string()) == Some(scheme_id.to_string()) {
        return;
    }
    if let Some(scheme) = sourceview5::StyleSchemeManager::default().scheme(scheme_id) {
        buffer.set_style_scheme(Some(&scheme));
    }
}

/// TASTE_PROBE_SELECT: the preview's longest selectable label selected from
/// its start further each frame, 240 frames to its end, and each frame's
/// work (the frame clock's update to its after-paint) and the time between
/// frames printed as p50/p95/max — the measure of "selecting text in a
/// preview bogs down the UI". `no_map` hides the overview strip first.
fn select_bench(holder: &gtk::Box, no_map: bool) {
    use std::time::Instant;
    let mut labels = Vec::new();
    let mut stack = vec![holder.clone().upcast::<gtk::Widget>()];
    while let Some(widget) = stack.pop() {
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            if label.is_selectable() {
                labels.push(label.clone());
            }
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            stack.push(c.clone());
            child = c.next_sibling();
        }
    }
    let Some(label) = labels.into_iter().max_by_key(|l| l.text().len()) else {
        println!("select bench: no selectable label");
        return;
    };
    if no_map {
        if let Some(body) = holder
            .ancestor(gtk::ScrolledWindow::static_type())
            .and_then(|s| s.parent())
        {
            if let Some(map) = body.last_child() {
                map.set_visible(false);
            }
        }
    }
    let Some(clock) = label.frame_clock() else {
        println!("select bench: no frame clock");
        return;
    };
    let chars = label.text().chars().count() as i32;
    println!(
        "select bench: a label of {chars} characters, {}px tall, opening {:?}; the strip {}",
        label.height(),
        label.text().chars().take(120).collect::<String>(),
        if no_map { "hidden" } else { "shown" }
    );
    let begun: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
    let last: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
    let frames: Rc<RefCell<Vec<(f64, f64)>>> = Rc::new(RefCell::new(Vec::new()));
    let ms = |a: Instant, b: Instant| b.duration_since(a).as_secs_f64() * 1000.0;
    let update = {
        let begun = begun.clone();
        clock.connect_update(move |_| begun.set(Some(Instant::now())))
    };
    let after = {
        let (begun, last, frames) = (begun.clone(), last.clone(), frames.clone());
        clock.connect_after_paint(move |_| {
            let now = Instant::now();
            if let Some(start) = begun.take() {
                let gap = last.get().map(|end| ms(end, now)).unwrap_or(0.0);
                frames.borrow_mut().push((ms(start, now), gap));
            }
            last.set(Some(now));
        })
    };
    let handlers = RefCell::new(Some([update, after]));
    let step = Cell::new(0);
    let started = Instant::now();
    label.add_tick_callback(move |label, clock| {
        let n = step.get() + 1;
        step.set(n);
        if n <= 240 {
            label.select_region(0, chars * n / 240);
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
        let frames = frames.borrow().clone();
        let work = quantiles(frames.iter().map(|f| f.0).collect());
        let gap = quantiles(frames.iter().skip(1).map(|f| f.1).collect());
        println!(
            "select bench: {} frames in {:.1}s; ms p50/p95/max — work {:.1}/{:.1}/{:.1}, \
             between frames {:.1}/{:.1}/{:.1}",
            frames.len(),
            started.elapsed().as_secs_f64(),
            work.0,
            work.1,
            work.2,
            gap.0,
            gap.1,
            gap.2,
        );
        glib::ControlFlow::Break
    });
}

#[cfg(test)]
mod tests {
    /// A tab the folder could not hold — an ignored file, only in the
    /// checkout — opens once the checkout has arrived, and in front when
    /// it was; and one handed over after the checkout moved opens at once.
    /// Switching environments while a tab's close animation runs — the
    /// startup tab going as a new environment's panes take over — and
    /// switching again before it ends, in a window that draws: no bar is
    /// handed another view, so no animation ends on a tab its bar has
    /// forgotten. With one bar whose view was swapped, this segfaulted in
    /// libadwaita (2026-10-24).
    #[test]
    fn switching_while_a_tab_closes_is_safe() {
        crate::gtk_test::on_gtk_thread("switch while closing: no display — skipped", || {
            use gtk::prelude::*;
            let dir = std::env::temp_dir().join(format!("taste-switch-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            crate::languages::register();
            let editor = super::Editor::new(taste_core::Workspace::open(dir.clone()));
            let window = gtk::Window::builder()
                .default_width(900)
                .default_height(600)
                .child(&editor.widget)
                .build();
            window.present();
            let pump = |ms: u64| {
                let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
                while std::time::Instant::now() < until {
                    gtk::glib::MainContext::default().iteration(false);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            };
            pump(300);
            let away = taste_core::environment::EnvironmentId::parse("i-away").unwrap();
            let home = taste_core::environment::EnvironmentId::primary();
            for _ in 0..4 {
                editor.show_startup(crate::startup::StartupPage::new());
                pump(100);
                editor.hide_startup();
                editor.aim_at(&away);
                pump(20);
                editor.aim_at(&home);
                pump(20);
                editor.aim_at(&away);
            }
            pump(1000);
            editor.aim_at(&home);
            pump(300);
            window.close();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// A start is offered, never put in front, and holds nothing: the file
    /// the user is in stays selected, the tab is never pinned, it closes
    /// while busy and stays closed for that start, and a failure offers it
    /// again, marked (docs/spikes/async-bringup.md).
    #[test]
    fn a_start_is_offered_beside_what_the_user_has_open() {
        crate::gtk_test::on_gtk_thread("startup offered: no display — skipped", || {
            use taste_core::event::DevcontainerStateEvent as S;
            let dir = std::env::temp_dir().join(format!("taste-offered-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            crate::languages::register();
            let editor = super::Editor::new(taste_core::Workspace::open(dir.clone()));
            let primary = taste_core::environment::EnvironmentId::primary();
            editor.open_log(&primary, crate::logview::LogKind::Vm, Vec::new());
            let log = editor.tabs().selected_page().unwrap();
            let page = crate::startup::StartupPage::new();
            page.on_state(&S::Building, false);
            editor.show_startup(page.clone());
            let tab = editor.startup_tab.borrow().clone().unwrap();
            assert_eq!(editor.tabs().selected_page().as_ref(), Some(&log));
            assert!(
                !tab.is_pinned() && tab.is_loading(),
                "busy: spinning, never pinned"
            );
            // A click on it, and back: nothing holds the selection.
            editor.tabs().set_selected_page(&tab);
            editor.tabs().set_selected_page(&log);
            assert_eq!(editor.tabs().selected_page().as_ref(), Some(&log));
            // Closed while busy: gone, and the start going on does not
            // bring it back.
            editor.tabs().close_page(&tab);
            assert!(editor.startup_tab.borrow().is_none());
            assert!(!editor.in_strip(&tab));
            page.on_state(&S::Starting, false);
            editor.show_startup(page.clone());
            assert!(editor.startup_tab.borrow().is_none(), "closed stays closed");
            // It fails: offered again, marked, and closable.
            page.on_state(
                &S::Failed {
                    message: "the build failed".into(),
                },
                false,
            );
            editor.show_startup(page.clone());
            let tab = editor
                .startup_tab
                .borrow()
                .clone()
                .expect("a failure is offered");
            assert!(!tab.is_pinned() && !tab.is_loading());
            assert!(tab.needs_attention());
            assert_eq!(editor.tabs().selected_page().as_ref(), Some(&log));
            editor.tabs().close_page(&tab);
            assert!(editor.startup_tab.borrow().is_none());
            // The next start is offered again.
            editor.hide_startup();
            let next = crate::startup::StartupPage::new();
            next.on_state(&S::Building, false);
            editor.show_startup(next);
            assert!(
                editor.startup_tab.borrow().is_some(),
                "a new start is offered"
            );
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// A build's tab fills as it nears the last build's time, never empty
    /// and never full before it is built, and glides where nothing says how
    /// far; and every icon it can name is one the app ships.
    #[test]
    fn a_builds_tab_says_how_far_it_is() {
        use super::{build_icon, BUILD_FILL, BUILD_GLIDE};
        use crate::startup::BuildGlyph::{Built, Timed, Untimed};
        let icon = |glyph| build_icon(glyph, 0, true);
        assert_eq!(icon(Timed(0.0)), "taste-build-fill-1-symbolic");
        assert_eq!(icon(Timed(0.5)), "taste-build-fill-7-symbolic");
        assert_eq!(icon(Timed(1.0)), "taste-build-fill-13-symbolic");
        assert_eq!(icon(Built), "taste-build-fill-14-symbolic");
        let glide: Vec<String> = (0..=2 * (BUILD_GLIDE - 1))
            .map(|tick| build_icon(Untimed, tick, true))
            .collect();
        assert_eq!(glide.first(), glide.last(), "across, and back");
        assert_eq!(glide[10], "taste-build-glide-10-symbolic");
        assert_eq!(glide[11], "taste-build-glide-9-symbolic");
        assert_eq!(
            build_icon(Untimed, 0, false),
            build_icon(Untimed, 7, false),
            "still, where the desktop asks for no animation"
        );
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../data/icons/hicolor/scalable/status");
        let fills = (1..=BUILD_FILL).map(|n| format!("taste-build-fill-{n}-symbolic"));
        for name in fills.chain(glide) {
            assert!(dir.join(format!("{name}.svg")).is_file(), "{name}");
        }
    }

    /// A rebuild beside the running container is offered and pinned — no
    /// close button — from its build through the wait for the agent's turn
    /// and the swap, and closes once it ends, ready or failed; the file
    /// the user is in stays selected throughout (David, 2026-12-13).
    #[test]
    fn a_rebuild_beside_is_pinned_until_it_ends() {
        crate::gtk_test::on_gtk_thread("rebuild beside: no display — skipped", || {
            use taste_core::event::{Change, ChangePhase, DevcontainerStateEvent as S};
            let change = |phase| Change {
                from_baseline: false,
                phase,
            };
            let dir = std::env::temp_dir().join(format!("taste-beside-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            crate::languages::register();
            let editor = super::Editor::new(taste_core::Workspace::open(dir.clone()));
            let primary = taste_core::environment::EnvironmentId::primary();
            editor.open_log(&primary, crate::logview::LogKind::Vm, Vec::new());
            let log = editor.tabs().selected_page().unwrap();
            let offered = |editor: &std::rc::Rc<super::Editor>| {
                editor
                    .surfaces
                    .borrow()
                    .get(&super::offered_startup_key(&primary))
                    .map(|s| s.tab.clone())
            };
            let page = crate::startup::StartupPage::new();
            let phases: [(&str, &dyn Fn()); 4] = [
                ("building", &|| {
                    page.on_change(&change(ChangePhase::Building))
                }),
                ("built, waiting for the turn", &|| {
                    page.on_change(&change(ChangePhase::Built))
                }),
                ("swapping: its teardown", &|| {
                    page.on_state(&S::Building, false)
                }),
                ("swapping: the new container starting", &|| {
                    page.on_state(&S::Starting, false)
                }),
            ];
            for (phase, step) in phases {
                step();
                assert!(page.runs_on() || phase.starts_with("swapping"));
                editor.offer_startup(&primary, page.clone());
                let tab = offered(&editor).expect("offered");
                let icon = tab
                    .icon()
                    .and_then(|i| gtk::prelude::Cast::downcast::<gtk::gio::ThemedIcon>(i).ok())
                    .map(|i| i.names()[0].to_string())
                    .unwrap_or_default();
                // Nothing timed this image before, so only the built one is
                // a full line.
                let drawn = if phase.starts_with("built") {
                    icon == format!("taste-build-fill-{}-symbolic", super::BUILD_FILL)
                } else {
                    icon.starts_with("taste-build-glide-")
                };
                assert!(
                    tab.is_pinned() && !tab.is_loading() && drawn,
                    "{phase}: pinned, so it has no close button, and the build's glyph ({icon})"
                );
                assert!(
                    editor.startup_tab.borrow().is_none(),
                    "{phase}: never in front"
                );
                assert_eq!(editor.tabs().selected_page().as_ref(), Some(&log));
                // A close asked of it anyway is refused.
                editor.tabs().close_page(&tab);
                assert!(offered(&editor).is_some(), "{phase}: still there");
            }
            // Ready: unpinned, and closable.
            page.on_state(
                &S::Running {
                    container_id: "c".into(),
                    change: None,
                },
                false,
            );
            page.mark_settled();
            assert!(!page.holds_tab());
            editor.offer_startup(&primary, page.clone());
            let tab = offered(&editor).unwrap();
            assert!(!tab.is_pinned() && !tab.is_loading(), "ready: closable");
            editor.withdraw_startup_offer(&page);
            assert!(offered(&editor).is_none(), "gone after its linger");

            // A build that fails: unpinned, marked, and closable.
            let page = crate::startup::StartupPage::new();
            page.on_change(&change(ChangePhase::Building));
            editor.offer_startup(&primary, page.clone());
            assert!(offered(&editor).unwrap().is_pinned());
            page.on_change(&change(ChangePhase::Failed {
                reason: "podman build failed: exit status: 1".into(),
            }));
            assert!(page.offer_failed() && !page.holds_tab() && !page.runs_on());
            editor.offer_startup(&primary, page.clone());
            let tab = offered(&editor).unwrap();
            assert!(
                !tab.is_pinned() && tab.needs_attention(),
                "failed: to be read"
            );
            editor.tabs().close_page(&tab);
            assert!(offered(&editor).is_none(), "failed: closed when asked");

            // A build that lost the network: unpinned, closable, and not
            // marked, since nothing failed that anyone has to read.
            let page = crate::startup::StartupPage::new();
            page.on_change(&change(ChangePhase::Building));
            editor.offer_startup(&primary, page.clone());
            page.on_change(&change(ChangePhase::Offline {
                line: "Could not resolve host: mirrors.fedoraproject.org".into(),
            }));
            assert!(!page.offer_failed() && !page.holds_tab() && !page.runs_on());
            editor.offer_startup(&primary, page.clone());
            let tab = offered(&editor).unwrap();
            assert!(
                !tab.is_pinned() && !tab.needs_attention(),
                "offline: no failure"
            );
            editor.tabs().close_page(&tab);
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn the_startup_page_stays_in_the_strip_when_the_panes_move() {
        crate::gtk_test::on_gtk_thread("startup strip: no display — skipped", || {
            let dir = std::env::temp_dir().join(format!("taste-startup-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            crate::languages::register();
            let editor = super::Editor::new(taste_core::Workspace::open(dir.clone()));
            let env = taste_core::environment::EnvironmentId::parse("i-start").unwrap();
            // A new environment's start, in front, and then its panes.
            editor.show_startup(crate::startup::StartupPage::new());
            let tab = editor.startup_tab.borrow().clone().unwrap();
            editor.aim_at(&env);
            assert!(editor.in_strip(&tab), "the start went with Personal's tabs");
            editor.show_startup(crate::startup::StartupPage::new());
            assert_eq!(editor.tabs().selected_page().as_ref(), Some(&tab));
            // Back to Personal, and the start over: gone from every strip.
            editor.aim_at(&taste_core::environment::EnvironmentId::primary());
            assert!(editor.in_strip(&tab));
            editor.hide_startup();
            assert!(!editor.in_strip(&tab));
            assert!(editor.surfaces.borrow().is_empty());
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// An open that finishes after the user has gone to another
    /// environment, or one made in the background, lands in its own
    /// environment's view and moves nothing; the tab is there when the
    /// user goes back. Restored tabs finishing late took the panes back to
    /// Personal (2026-10-24).
    #[test]
    fn an_open_that_lands_late_does_not_move_the_panes() {
        crate::gtk_test::on_gtk_thread("late open: no display — skipped", || {
            let dir = std::env::temp_dir().join(format!("taste-late-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("restored.md"), "restored\n").unwrap();
            std::fs::write(dir.join("asked.md"), "asked\n").unwrap();
            crate::languages::register();
            let editor = super::Editor::new(taste_core::Workspace::open(dir.clone()));
            let moved = std::rc::Rc::new(std::cell::Cell::new(0));
            {
                let moved = moved.clone();
                editor.set_on_open_environment(move |_| moved.set(moved.get() + 1));
            }
            let wait_for = |path: &std::path::Path| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !editor.pages.borrow().contains_key(path)
                    && std::time::Instant::now() < deadline
                {
                    gtk::glib::MainContext::default().iteration(false);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                editor
                    .pages
                    .borrow()
                    .get(path)
                    .map(|page| page.page.clone())
            };
            let away = taste_core::environment::EnvironmentId::parse("i-away").unwrap();
            let home = taste_core::environment::EnvironmentId::primary();

            // Restored while the user is elsewhere.
            editor.aim_at(&away);
            editor.open_in_background(&dir.join("restored.md"), None);
            let restored = wait_for(&dir.join("restored.md")).expect("it opens");
            assert_eq!(
                *editor.aimed.borrow(),
                away,
                "the panes stay where they are"
            );
            assert!(!editor.in_strip(&restored), "not in the strip on screen");

            // Asked for at home, and the user left before it was read.
            editor.aim_at(&home);
            assert!(editor.in_strip(&restored), "home has it");
            editor.open_at(&dir.join("asked.md"), None);
            editor.aim_at(&away);
            let asked = wait_for(&dir.join("asked.md")).expect("it opens");
            assert_eq!(*editor.aimed.borrow(), away);
            assert_eq!(moved.get(), 0, "nothing asked the window to move");
            editor.aim_at(&home);
            assert!(editor.in_strip(&asked));
            assert_eq!(editor.tabs().selected_page().as_ref(), Some(&asked));
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn a_tab_the_folder_lacks_opens_when_the_checkout_arrives() {
        crate::gtk_test::on_gtk_thread("await_checkout: no display — skipped", || {
            let dir = std::env::temp_dir().join(format!("taste-await-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let folder = dir.join("folder");
            let checkout = dir.join("checkout");
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::create_dir_all(&checkout).unwrap();
            std::fs::write(checkout.join(".env"), "SECRET=1\n").unwrap();
            std::fs::write(checkout.join("notes.md"), "notes\n").unwrap();
            // As the app does before any editor: the editor loads the
            // language list, after which no language can be added to it,
            // and these tests share one GTK thread.
            crate::languages::register();
            let workspace = taste_core::Workspace::open(folder.clone());
            let editor = super::Editor::new(workspace.clone());
            let wait_for = |path: &std::path::Path| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !editor.pages.borrow().contains_key(path)
                    && std::time::Instant::now() < deadline
                {
                    gtk::glib::MainContext::default().iteration(false);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                editor.pages.borrow().contains_key(path)
            };
            editor.await_checkout(&folder, vec![".env".into()], Some(".env".into()));
            assert!(
                editor.pages.borrow().is_empty(),
                "nothing opens before the checkout moves"
            );
            workspace.set_checkout(
                taste_core::environment::Checkout::Local(checkout.clone()),
                taste_core::files::Files::Local,
            );
            editor.relocate_checkout(&folder, &checkout);
            assert!(
                wait_for(&checkout.join(".env")),
                "the held tab opens in the checkout"
            );
            // Handed over late, after the move: opened at once.
            editor.await_checkout(&folder, vec!["notes.md".into()], None);
            assert!(wait_for(&checkout.join("notes.md")));
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// A restart's tabs open over the folder and move to the checkout once
    /// it is placed; each keeps the face it was left on through the move,
    /// the one waiting for the checkout included.
    #[test]
    fn a_tab_keeps_its_mode_when_the_checkout_moves() {
        crate::gtk_test::on_gtk_thread("relocate modes: no display — skipped", || {
            use taste_core::ide_state::TabMode;
            let dir = std::env::temp_dir().join(format!("taste-modes-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let folder = dir.join("folder");
            let checkout = dir.join("checkout");
            for root in [&folder, &checkout] {
                std::fs::create_dir_all(root.join("dist")).unwrap();
                std::fs::write(root.join("README.md"), "# Read me\n\nsome words\n").unwrap();
            }
            std::fs::write(checkout.join("dist/BACKLOG.md"), "# Backlog\n").unwrap();
            crate::languages::register();
            let workspace = taste_core::Workspace::open(folder.clone());
            let editor = super::Editor::new(workspace.clone());
            let wait_for = |path: &std::path::Path| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !editor.pages.borrow().contains_key(path)
                    && std::time::Instant::now() < deadline
                {
                    gtk::glib::MainContext::default().iteration(false);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                editor.pages.borrow().contains_key(path)
            };
            let mode_of = |path: &std::path::Path| {
                let page = editor.pages.borrow().get(path).cloned().unwrap();
                editor.tab_mode(path, &page)
            };
            editor.restore_modes(
                [
                    (folder.join("README.md"), TabMode::Preview),
                    (folder.join("dist/BACKLOG.md"), TabMode::Preview),
                ]
                .into_iter()
                .collect(),
            );
            editor.open_at(&folder.join("README.md"), None);
            assert!(wait_for(&folder.join("README.md")));
            assert_eq!(mode_of(&folder.join("README.md")), TabMode::Preview);
            editor.await_checkout(&folder, vec!["dist/BACKLOG.md".into()], None);

            workspace.set_checkout(
                taste_core::environment::Checkout::Local(checkout.clone()),
                taste_core::files::Files::Local,
            );
            editor.relocate_checkout(&folder, &checkout);
            assert!(wait_for(&checkout.join("README.md")));
            assert!(wait_for(&checkout.join("dist/BACKLOG.md")));
            assert_eq!(mode_of(&checkout.join("README.md")), TabMode::Preview);
            assert_eq!(
                mode_of(&checkout.join("dist/BACKLOG.md")),
                TabMode::Preview,
                "the mode that waited for the checkout"
            );
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// An agent's write to a file the user has not opened keeps no copy:
    /// a script that rewrites the file afterwards is what the agent's next
    /// read and its next edit see, never the text it wrote before.
    #[test]
    fn an_unopened_file_is_read_from_the_disk_after_the_agent_writes_it() {
        crate::gtk_test::on_gtk_thread("buffer_write: no display — skipped", || {
            let dir = std::env::temp_dir().join(format!("taste-unopened-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            // `.devcontainer/` is writable in safe mode, which is the mode
            // a workspace with no container is in.
            let notes = dir.join(".devcontainer/notes.md");
            std::fs::create_dir_all(notes.parent().unwrap()).unwrap();
            std::fs::write(&notes, "one\n").unwrap();
            crate::languages::register();
            let editor = super::Editor::new(taste_core::Workspace::open(dir.clone()));
            let context = gtk::glib::MainContext::default();
            context
                .block_on(editor.buffer_write(&notes, "two\n", true))
                .unwrap();
            assert_eq!(std::fs::read_to_string(&notes).unwrap(), "two\n");
            // The renumbering script, in the agent's shell.
            std::fs::write(&notes, "three\n").unwrap();
            assert_eq!(
                editor.buffer_text(&notes),
                None,
                "an unopened file is read from the disk"
            );
            context
                .block_on(editor.buffer_edit(&notes, "three", "four", false, true))
                .unwrap();
            assert_eq!(std::fs::read_to_string(&notes).unwrap(), "four\n");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// A save of an open file writes off the main thread and answers
    /// later: what was typed while it was out is still unsaved after it,
    /// and writes queued together land in the order they were made.
    #[test]
    fn a_save_leaves_what_was_typed_meanwhile_unsaved_and_writes_land_in_order() {
        crate::gtk_test::on_gtk_thread("save lane: no display — skipped", || {
            use gtk::prelude::*;
            let dir = std::env::temp_dir().join(format!("taste-lane-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let notes = dir.join(".devcontainer/notes.txt");
            std::fs::create_dir_all(notes.parent().unwrap()).unwrap();
            std::fs::write(&notes, "one\n").unwrap();
            crate::languages::register();
            let editor = super::Editor::new(taste_core::Workspace::open(dir.clone()));
            let context = gtk::glib::MainContext::default();
            editor.open_at(&notes, None);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !editor.pages.borrow().contains_key(&notes)
                && std::time::Instant::now() < deadline
            {
                context.iteration(false);
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let page = editor.pages.borrow().get(&notes).cloned().expect("opened");
            page.buffer.set_text("two\n");
            let saving = editor.save_page(&notes, &page);
            // Typed before the write answers.
            page.buffer.insert(&mut page.buffer.end_iter(), "three\n");
            context.block_on(saving).unwrap();
            assert_eq!(std::fs::read_to_string(&notes).unwrap(), "two\n");
            assert!(
                page.buffer.is_modified(),
                "what was typed meanwhile is unsaved"
            );
            context.block_on(editor.save_page(&notes, &page)).unwrap();
            assert_eq!(std::fs::read_to_string(&notes).unwrap(), "two\nthree\n");
            assert!(!page.buffer.is_modified());
            // Two writes asked for together: the second is what stays.
            let first = editor.buffer_write(&notes, "four\n", true);
            let second = editor.buffer_write(&notes, "five\n", true);
            context.block_on(second).unwrap();
            context.block_on(first).unwrap();
            assert_eq!(std::fs::read_to_string(&notes).unwrap(), "five\n");
            assert!(!page.buffer.is_modified());
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// A tab's tooltip names the file in its checkout, and the
    /// environment when it is not Personal's — never the checkout's place
    /// in the VM.
    #[test]
    fn a_tab_names_its_file_in_its_checkout() {
        let root = std::path::Path::new("/home/u/Projects/deck");
        let guest = taste_devcontainer::provision::guest_workspace_dir(root);
        assert_eq!(
            super::shown_path_in(root, &guest.join("primary/tpl/README.md")),
            "tpl/README.md"
        );
        assert_eq!(
            super::shown_path_in(root, &guest.join("i-0003/main.typ")),
            "main.typ · i-0003"
        );
        assert_eq!(super::shown_path_in(root, &root.join("a.md")), "a.md");
        assert_eq!(
            super::shown_path_in(root, std::path::Path::new("/etc/x")),
            "/etc/x"
        );
    }

    /// A change applied to a buffer is the lines that differ, as one step
    /// of the undo history, and the cursor stays with the text it was in:
    /// how an agent's edit and a reload from the disk both land.
    #[test]
    fn a_change_lands_as_one_undo_step_and_the_cursor_stays_put() {
        crate::gtk_test::on_gtk_thread("apply_minimal: no display — skipped", || {
            use gtk::prelude::*;
            let buffer = sourceview5::Buffer::new(None);
            let old = "one\ntwo\nthree\nfour\nfive\n";
            buffer.set_text(old);
            // The cursor in "four", which no change touches.
            let at = buffer.iter_at_line_offset(3, 2).unwrap();
            buffer.place_cursor(&at);
            let new = "zero\none\nTWO\nthree\nfour\nfive";
            super::apply_minimal(&buffer, old, new);
            let text = |b: &sourceview5::Buffer| {
                let (start, end) = b.bounds();
                b.text(&start, &end, true).to_string()
            };
            assert_eq!(text(&buffer), new);
            let cursor = buffer.iter_at_mark(&buffer.get_insert());
            assert_eq!(
                (cursor.line(), cursor.line_offset()),
                (4, 2),
                "still in \"four\""
            );
            assert!(buffer.can_undo());
            buffer.undo();
            assert_eq!(text(&buffer), old, "one undo takes the whole change back");
        });
    }

    use super::{highlighting_ok, source_language};
    use std::path::Path;

    /// Every checkout with a tab open gets a pass, and none gets two.
    ///
    /// The dot map is keyed by absolute path, so a root that is never
    /// asked has no entries and its tabs read as clean — which is how a
    /// file open from an environment's clone showed no dirty dot however
    /// far its agent had edited it.
    /// A reload holds the view's place: the line at the top stays at the
    /// top, and a view at the end — following a file being written —
    /// stays at the end as the file grows.
    #[test]
    fn a_reload_holds_the_line_at_the_top_and_the_end() {
        crate::gtk_test::on_gtk_thread("scroll hold: no display — skipped", || {
            use gtk::glib;
            use gtk::prelude::*;
            let view = sourceview5::View::new();
            let scroller = gtk::ScrolledWindow::builder().child(&view).build();
            let window = gtk::Window::builder()
                .default_width(400)
                .default_height(300)
                .child(&scroller)
                .build();
            window.present();
            let lines = |n: usize| (0..n).map(|i| format!("line {i}\n")).collect::<String>();
            let settle = || {
                for _ in 0..200 {
                    while glib::MainContext::default().iteration(false) {}
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            };
            let top_line = || {
                let (iter, _) = view.line_at_y(view.visible_rect().y());
                iter.line()
            };
            view.buffer().set_text(&lines(400));
            settle();
            let at = view.buffer().iter_at_line(120).unwrap();
            let (y, _) = view.line_yrange(&at);
            scroller.vadjustment().set_value(f64::from(y));
            settle();
            assert_eq!(top_line(), 120);
            let held = super::hold_scroll(&view, &scroller);
            view.buffer().set_text(&lines(420));
            super::restore_scroll(&view, &scroller, held);
            settle();
            assert_eq!(top_line(), 120, "the same line at the top");
            // At the end, the file grows: the view follows it.
            let adjustment = scroller.vadjustment();
            adjustment.set_value(adjustment.upper() - adjustment.page_size());
            settle();
            let held = super::hold_scroll(&view, &scroller);
            view.buffer().set_text(&lines(500));
            super::restore_scroll(&view, &scroller, held);
            settle();
            let adjustment = scroller.vadjustment();
            assert!(
                adjustment.value() + adjustment.page_size() >= adjustment.upper() - 2.0,
                "still at the end"
            );
            window.close();
        });
    }

    #[test]
    fn the_status_pass_covers_every_open_checkout_once() {
        use super::status_roots;
        use std::path::{Path, PathBuf};

        let window = Path::new("/home/dev/project");
        let env_one = PathBuf::from("/state/environments/ws/i-0001/repo");
        let env_two = PathBuf::from("/state/environments/ws/i-0002/repo");

        // No tabs at all: the window's own is still asked, because the
        // next page opened reads this map before any pass runs for it.
        assert_eq!(status_roots(window, [].iter()), vec![window.to_path_buf()]);

        // Two environments, four tabs, one of them the user's own.
        let pages = [
            env_one.clone(),
            window.to_path_buf(),
            env_two.clone(),
            env_one.clone(),
        ];
        assert_eq!(
            status_roots(window, pages.iter()),
            vec![window.to_path_buf(), env_one, env_two],
            "each checkout once, the window's first"
        );
    }

    /// A left side this cannot READ is not a left side that is empty.
    ///
    /// The difference is the whole of the bug: an unanswerable question
    /// answered with `""` renders as the file having just been written,
    /// which is what every tab over another environment's clone showed.
    #[test]
    fn a_checkout_that_cannot_be_read_says_so_rather_than_claiming_creation() {
        use super::{changes_face, ChangesFace};
        use std::path::Path;

        // A directory that is in no repository at all. `/proc` is the one
        // place on a Linux host guaranteed to exist, be a directory, and
        // have no `.git` above it — a temp dir under a checkout would
        // discover that checkout.
        let outside = Path::new("/proc");
        let face = changes_face(
            &super::Worktree::Local(outside.to_path_buf()),
            &outside.join("cpuinfo"),
            "text\n".into(),
            None,
        );
        match face {
            ChangesFace::Note(note) => assert!(note.contains("not a git repository"), "{note}"),
            ChangesFace::Diff(edit, _) => {
                panic!(
                    "claimed a diff of {} instead of saying why",
                    edit.path.display()
                )
            }
        }

        // A repository that does not contain the file: the shape the old
        // code hit every time, asking the user's checkout about a path in
        // an environment's clone. Posed with this crate's own directory,
        // so it needs the tests to be running from a checkout — and says
        // nothing rather than something wrong when they are not.
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        if taste_git::GitWorkspace::discover(root).is_some() {
            let face = changes_face(
                &super::Worktree::Local(root.to_path_buf()),
                Path::new("/proc/cpuinfo"),
                "text\n".into(),
                None,
            );
            match face {
                ChangesFace::Note(note) => assert!(note.contains("outside its checkout"), "{note}"),
                ChangesFace::Diff(edit, _) => {
                    panic!(
                        "claimed a diff of {} instead of saying why",
                        edit.path.display()
                    )
                }
            }
        }
    }

    #[test]
    fn normal_source_files_highlight() {
        assert!(highlighting_ok(
            Path::new("main.rs"),
            "fn main() {\n    println!(\"hi\");\n}\n"
        ));
    }

    #[test]
    fn very_long_lines_disable_highlighting() {
        let minified = format!("var x = [{}];", "1,".repeat(10_000));
        assert!(!highlighting_ok(Path::new("app.min.js"), &minified));
    }

    #[test]
    fn very_large_files_disable_highlighting() {
        let big = "short line\n".repeat(1_000_000);
        assert!(!highlighting_ok(Path::new("big.txt"), &big));
        assert!(!highlighting_ok(Path::new("big.ipynb"), &big));
    }

    /// A notebook's picture lines do not turn its highlighting off, and it
    /// is highlighted with the IDE's notebook grammar.
    #[test]
    fn a_notebook_highlights_whatever_its_pictures() {
        let picture = format!("  \"image/png\": \"{}\"\n", "A".repeat(200_000));
        assert!(highlighting_ok(Path::new("figures.ipynb"), &picture));
        crate::gtk_test::on_gtk_thread("editor: no display — skipped", || {
            crate::languages::register();
            let language = source_language(Path::new("figures.ipynb")).expect("a language");
            assert_eq!(language.id(), "ipynb");
        });
    }

    /// What highlighting a notebook full of pictures costs: the figures
    /// fixture, highlighted whole.
    /// `cargo test -p taste-app perf_notebook_json_highlight -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn perf_notebook_json_highlight() {
        crate::gtk_test::on_gtk_thread("editor: no display — skipped", || {
            use gtk::prelude::*;
            use sourceview5::prelude::*;
            let text = std::fs::read_to_string(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../build-aux/headless/fixtures/figures.ipynb"
            ))
            .unwrap();
            crate::languages::register();
            let buffer = sourceview5::Buffer::new(None);
            buffer.set_language(source_language(Path::new("figures.ipynb")).as_ref());
            assert_eq!(buffer.language().map(|l| l.id()).as_deref(), Some("ipynb"));
            buffer.set_text(&text);
            let started = std::time::Instant::now();
            buffer.ensure_highlight(&buffer.start_iter(), &buffer.end_iter());
            println!(
                "perf: {} bytes, longest line {}, highlighted in {:?}",
                text.len(),
                text.lines().map(str::len).max().unwrap_or(0),
                started.elapsed()
            );
        });
    }

    mod review_tabs {
        use super::super::{review_key, tab_set_of, ReviewSource};
        use std::path::{Path, PathBuf};

        fn source(branch: &str, rel: &str) -> ReviewSource {
            ReviewSource {
                branch: branch.to_string(),
                target: "main".to_string(),
                rel: PathBuf::from(rel),
                root: PathBuf::from("/work/project"),
            }
        }

        /// The tab says which two things it is comparing, in the order a
        /// diff reads: the target on the left, the branch on the right.
        #[test]
        fn the_comparison_names_both_sides() {
            assert_eq!(
                source("agents/wry-4", "src/main.rs").comparison(),
                "agents/wry-4 vs main"
            );
        }

        /// A review key must never collide with the ordinary tab for the
        /// same file — the whole point is that they can be open at once and
        /// show different things.
        #[test]
        fn a_review_key_is_not_the_file_it_reviews() {
            let rel = Path::new("crates/taste-app/src/editor.rs");
            let key = review_key("agents/wry-4", rel);
            assert_ne!(key, rel);
            assert_ne!(key, PathBuf::from("/work/project").join(rel));
            // ...and two branches' versions of one file are two tabs.
            assert_ne!(key, review_key("agents/calm-1", rel));
            // Same branch and file is the same tab, so a second click
            // focuses rather than duplicates.
            assert_eq!(key, review_key("agents/wry-4", rel));
        }

        /// Reviews are read in the user's own checkout, so their tabs
        /// belong to the home set: showing one must never drag the window
        /// into another environment.
        #[test]
        fn review_tabs_live_in_the_home_set() {
            let checkouts = vec![
                (
                    taste_core::environment::EnvironmentId::primary(),
                    PathBuf::from("/work/project"),
                ),
                (
                    taste_core::environment::EnvironmentId::parse("calm-1").unwrap(),
                    PathBuf::from("/state/environments/calm-1"),
                ),
            ];
            let key = review_key("agents/calm-1", Path::new("src/main.rs"));
            assert!(tab_set_of(&key, &checkouts).is_primary());
        }
    }

    mod tab_sets {
        use super::super::tab_set_of;
        use std::path::{Path, PathBuf};
        use taste_core::environment::EnvironmentId;

        fn env(slug: &str) -> EnvironmentId {
            EnvironmentId::parse(slug).unwrap()
        }

        fn checkouts() -> Vec<(EnvironmentId, PathBuf)> {
            vec![
                (EnvironmentId::primary(), PathBuf::from("/work/project")),
                (env("calm-1"), PathBuf::from("/state/environments/calm-1")),
                (env("spry-2"), PathBuf::from("/state/environments/spry-2")),
            ]
        }

        /// Which set a tab shows in is decided by whose checkout the file
        /// is in — the same predicate that makes it read-only, so a tab
        /// cannot be visible in one environment and owned by another.
        #[test]
        fn a_tab_belongs_to_the_environment_whose_checkout_holds_it() {
            let checkouts = checkouts();
            let set = |path: &str| tab_set_of(Path::new(path), &checkouts);
            assert_eq!(set("/work/project/src/main.rs"), EnvironmentId::primary());
            assert_eq!(set("/state/environments/calm-1/src/main.rs"), env("calm-1"));
            assert_eq!(set("/state/environments/spry-2/README.md"), env("spry-2"));
        }

        /// A file in no environment's checkout at all — something opened
        /// from elsewhere on disk — is the user's, not a clone's. Nothing
        /// gets stranded in a set that is never shown.
        #[test]
        fn a_file_outside_every_checkout_is_the_users() {
            assert_eq!(
                tab_set_of(Path::new("/etc/hosts"), &checkouts()),
                EnvironmentId::primary()
            );
        }

        /// The predicate does not depend on what is on screen: the same
        /// path answers the same environment however the panes are aimed,
        /// which is what lets a tab be stowed and restored without anyone
        /// re-deciding whose it is.
        #[test]
        fn the_answer_does_not_depend_on_what_is_selected() {
            let checkouts = checkouts();
            let path = Path::new("/state/environments/calm-1/src/main.rs");
            let first = tab_set_of(path, &checkouts);
            // Same call, any number of times, any order of checkouts.
            let mut reordered = checkouts.clone();
            reordered.reverse();
            assert_eq!(first, tab_set_of(path, &reordered));
            assert_eq!(first, env("calm-1"));
        }
    }
}
