//! A log as a document: the page a Logs row in the file tree opens in the
//! editor's strip.
//!
//! David, 2026-09-06: logs are listed in the left bar beside the files and
//! "open like files (but started at the bottom and tailing by default)".
//! So this is a read-only text page that opens scrolled to its end and
//! follows new lines as they arrive — until the reader scrolls up, which
//! is the gesture for "let me read this part", at which point new lines
//! collect below and a floating button says so (the chat's own
//! stick-to-bottom convention). Follow is also a mode in the editor's
//! display-mode menu, the same menu that switches a Markdown file between
//! Edit and Preview.
//!
//! The lines come from wherever the log lives — the environment's
//! supervisor ring, the IDE's own `app_log` — through
//! [`LogPage::append`]; this page owns none of the sources and does no IO.
//! It is capped, and trims from the top: a build that logs forever must not
//! grow a text buffer forever.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::hover::FullTextOnHover;
use adw::prelude::*;
use gtk::glib;

/// Which log a page shows. The set is small on purpose: what the tree
/// lists is what exists, and it is the same for every environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogKind {
    /// The environment's build and lifecycle stream — the supervisor's
    /// ring, the same lines the console streamed while a build ran.
    Environment,
    /// What happens in the container: its main process's output, followed
    /// with `podman logs` while it runs; podman's events about it — started,
    /// died and how, OOM; and the commands agents run in it, with their
    /// exits. The main process alone is `sleep infinity` for nearly every
    /// devcontainer and says nothing, which is why the other two are here
    /// (`Supervisor::sync_log_follower`).
    Container,
    /// The VM the environment runs in: the provisioner's steps as the IDE
    /// takes them, and the guest's own serial console as it boots
    /// (`EnvironmentRegistry::vm_log_tail`). Per environment in name, per
    /// VM in fact — every environment in one VM shows the same story.
    Vm,
    /// The git the IDE runs on this host with the user's keys: what a
    /// submodule's setup says while it clones and fetches
    /// (`taste_core::git_log`), which a banner's spinner never could.
    Git,
    /// The IDE's own log: GLib/GTK warnings and the app's tracing, what
    /// `ide_app_log` serves to agents.
    Ide,
}

impl LogKind {
    /// Every log, in the order the tree lists them: from the deepest
    /// layer under the desktop running the IDE to the shallowest — what
    /// the container's own process writes, then the container's build and
    /// lifecycle, then the VM the container is in, then the git the IDE
    /// runs on the host itself, then the IDE (David, 2026-09-21: "The
    /// order will be from deepest to shallowest from the desktop system
    /// running the IDE"). The git runs beside the IDE, on the host, and
    /// is the IDE's to run, so it sits just before the IDE's own log.
    pub const ALL: [LogKind; 5] = [
        LogKind::Container,
        LogKind::Environment,
        LogKind::Vm,
        LogKind::Git,
        LogKind::Ide,
    ];

    /// The row's title in the tree and the tab's.
    pub fn title(self) -> &'static str {
        match self {
            LogKind::Environment => "Environment Build",
            LogKind::Container => "Environment Runtime",
            LogKind::Vm => "Virtual Machine",
            LogKind::Git => "Git",
            LogKind::Ide => "Taste IDE",
        }
    }

    /// One line under the title, saying what the log carries.
    pub fn subtitle(self) -> &'static str {
        match self {
            LogKind::Environment => "Container build and lifecycle",
            LogKind::Container => "What happens in the container",
            LogKind::Vm => "The VM's provisioning and boot console",
            LogKind::Git => "Fetches and submodule setup in this folder, with your keys",
            LogKind::Ide => "The app's own warnings and tracing",
        }
    }

    /// Each log's own glyph, monochrome like the rest of the column (David,
    /// 2026-09-08: "For logs, use an icon for each one, keeping it
    /// monochrome. Use the IDE's icon for the IDE"): the build log a
    /// hammer (not a container — both logs are a container's; David:
    /// "Use something like a hammer icon for build"), the runtime log a
    /// play mark, the IDE its own carrot in symbolic form.
    pub fn icon(self) -> &'static str {
        match self {
            LogKind::Environment => "taste-build-symbolic",
            LogKind::Container => "media-playback-start-symbolic",
            LogKind::Vm => "computer-symbolic",
            LogKind::Git => "network-transmit-receive-symbolic",
            LogKind::Ide => "taste-ide-symbolic",
        }
    }

    /// The stable part of the tab's key (`log:<env>/<slug>`).
    pub fn slug(self) -> &'static str {
        match self {
            LogKind::Environment => "environment",
            LogKind::Container => "container",
            LogKind::Vm => "vm",
            LogKind::Git => "git",
            LogKind::Ide => "ide",
        }
    }

    /// Whether this log is one per environment (the tree shows the
    /// selected environment's) or one for the whole IDE.
    pub fn per_environment(self) -> bool {
        !matches!(self, LogKind::Git | LogKind::Ide)
    }
}

/// One line onto the end of the buffer: over the last one when it is open
/// and this one redraws it, so a progress bar stays on its line as it does
/// in a terminal (`taste_core::redraw`), and below it otherwise.
fn put_line(buffer: &gtk::TextBuffer, open: &Cell<bool>, line: &str) {
    let read = taste_core::redraw::read(line);
    // Each line ends in a `\n`, so the buffer's last line is the empty one
    // after it, and the open line the one before.
    let lines = buffer.line_count();
    if read.redraw && open.get() && lines >= 2 {
        if let Some(mut from) = buffer.iter_at_line(lines - 2) {
            let mut to = buffer.end_iter();
            buffer.delete(&mut from, &mut to);
        }
    }
    let mut end = buffer.end_iter();
    insert_line(buffer, &mut end, read.text);
    open.set(read.open);
}

/// One line into the buffer, in colour: its ANSI escapes read as styled
/// spans (`crate::ansi`), and a tracing line's level word tinted when the
/// line carries no colour of its own (David, 2026-09-21: "Logs should be
/// in color"). Tags are made on first use and named for their style, so
/// a buffer holds one tag per style rather than one per span.
fn insert_line(buffer: &gtk::TextBuffer, end: &mut gtk::TextIter, line: &str) {
    let spans = crate::ansi::spans(line);
    let plain = spans.iter().all(|(_, style)| style.is_plain());
    if plain {
        let text: String = spans.into_iter().map(|(t, _)| t).collect();
        match crate::ansi::level_span(&text) {
            Some((start, stop, style)) => {
                buffer.insert(end, &text[..start]);
                insert_styled(buffer, end, &text[start..stop], &style);
                buffer.insert(end, &text[stop..]);
            }
            None => buffer.insert(end, &text),
        }
    } else {
        for (text, style) in spans {
            if style.is_plain() {
                buffer.insert(end, &text);
            } else {
                insert_styled(buffer, end, &text, &style);
            }
        }
    }
    buffer.insert(end, "\n");
}

fn insert_styled(
    buffer: &gtk::TextBuffer,
    end: &mut gtk::TextIter,
    text: &str,
    style: &crate::ansi::Style,
) {
    let name = style.tag_name();
    let table = buffer.tag_table();
    let tag = match table.lookup(&name) {
        Some(tag) => tag,
        None => {
            let tag = gtk::TextTag::new(Some(&name));
            if let Some(colour) = style.fg {
                let (r, g, b) = colour.rgb();
                tag.set_foreground_rgba(Some(&gtk::gdk::RGBA::new(
                    f32::from(r) / 255.0,
                    f32::from(g) / 255.0,
                    f32::from(b) / 255.0,
                    if style.dim { 0.7 } else { 1.0 },
                )));
            } else if style.dim {
                // No colour of its own: the theme's foreground, thinned.
                let (r, g, b) = crate::ansi::Color::Index(8).rgb();
                tag.set_foreground_rgba(Some(&gtk::gdk::RGBA::new(
                    f32::from(r) / 255.0,
                    f32::from(g) / 255.0,
                    f32::from(b) / 255.0,
                    1.0,
                )));
            }
            if style.bold {
                tag.set_weight(700);
            }
            if style.italic {
                tag.set_style(gtk::pango::Style::Italic);
            }
            if style.underline {
                tag.set_underline(gtk::pango::Underline::Single);
            }
            table.add(&tag);
            tag
        }
    };
    buffer.insert_with_tags(end, text, &[&tag]);
}

/// How much each log has been saying lately — one series per environment
/// and log, in the backlog's own buckets (`taste_core::activity`), so the
/// Logs rows carry the same sparkline the environment rows do (David,
/// 2026-09-06: "sparklines on the logs for activity"). Counts of lines,
/// never the lines.
#[derive(Default)]
pub struct LogActivity {
    series: RefCell<
        std::collections::HashMap<
            (taste_core::environment::EnvironmentId, LogKind),
            taste_core::activity::Series,
        >,
    >,
    /// A task's runs are a log of their own (`LogPage::titled`), and its
    /// row in the Tasks section carries the same line (David, 2026-10-22:
    /// "Tasks should have activity sparklines like logs and ports").
    tasks: RefCell<
        std::collections::HashMap<
            (taste_core::environment::EnvironmentId, String),
            taste_core::activity::Series,
        >,
    >,
    epoch: std::cell::OnceCell<std::time::Instant>,
}

impl LogActivity {
    fn bucket(&self) -> u64 {
        let epoch = *self.epoch.get_or_init(std::time::Instant::now);
        epoch.elapsed().as_secs() / taste_core::activity::BUCKET.as_secs()
    }

    /// `lines` more lines arrived in `env`'s `kind` log, now. The IDE log
    /// is keyed under the primary, since it is one for the window.
    pub fn record(
        &self,
        env: &taste_core::environment::EnvironmentId,
        kind: LogKind,
        lines: usize,
    ) {
        if lines == 0 {
            return;
        }
        let bucket = self.bucket();
        let mut series = self.series.borrow_mut();
        let entry = series
            .entry((env.clone(), kind))
            .or_insert_with(|| taste_core::activity::Series::new(bucket));
        for _ in 0..lines.min(u16::MAX as usize) {
            entry.record(bucket);
        }
    }

    /// The last five minutes of one log, oldest first; all zeros for a log
    /// nothing has been written to.
    pub fn samples(
        &self,
        env: &taste_core::environment::EnvironmentId,
        kind: LogKind,
    ) -> [taste_core::activity::Count; taste_core::activity::BUCKETS] {
        let bucket = self.bucket();
        self.series
            .borrow()
            .get(&(env.clone(), kind))
            .map(|series| series.samples(bucket))
            .unwrap_or([0; taste_core::activity::BUCKETS])
    }

    /// `lines` more lines of `env`'s task `name`'s output, now.
    pub fn record_task(
        &self,
        env: &taste_core::environment::EnvironmentId,
        name: &str,
        lines: usize,
    ) {
        if lines == 0 {
            return;
        }
        let bucket = self.bucket();
        let mut tasks = self.tasks.borrow_mut();
        let entry = tasks
            .entry((env.clone(), name.to_string()))
            .or_insert_with(|| taste_core::activity::Series::new(bucket));
        for _ in 0..lines.min(u16::MAX as usize) {
            entry.record(bucket);
        }
    }

    /// The last five minutes of `env`'s task `name`'s output, oldest first.
    pub fn task_samples(
        &self,
        env: &taste_core::environment::EnvironmentId,
        name: &str,
    ) -> [taste_core::activity::Count; taste_core::activity::BUCKETS] {
        let bucket = self.bucket();
        self.tasks
            .borrow()
            .get(&(env.clone(), name.to_string()))
            .map(|series| series.samples(bucket))
            .unwrap_or([0; taste_core::activity::BUCKETS])
    }
}

/// The glyph every log surface wears: the tree section, the rows, the tab.
pub const LOG_ICON: &str = "format-justify-fill-symbolic";

/// Lines kept on screen; older ones are trimmed from the top.
const MAX_LINES: i32 = 5000;

pub struct LogPage {
    pub widget: gtk::Widget,
    view: gtk::TextView,
    scroller: gtk::ScrolledWindow,
    /// Following: new lines scroll into view. Cleared when the reader
    /// scrolls up, set again by the jump button, the mode menu, or
    /// scrolling back to the end by hand.
    follow: Rc<Cell<bool>>,
    /// The last line is open: a progress bar's, which the next redraw
    /// takes the place of (`taste_core::redraw`).
    open: Rc<Cell<bool>>,
    /// "New lines below — jump to end", shown while not following and
    /// something has arrived.
    jump: gtk::Revealer,
    /// Set by our own scroll-to-end so the value-changed handler does not
    /// read it as the user scrolling.
    scrolling: Rc<Cell<bool>>,
    /// The fewest lines of text the view is ever shorter than
    /// ([`Self::set_min_lines`]), and whether its realize is watched for it.
    min_lines: Rc<Cell<Option<u32>>>,
    state: gtk::Label,
    /// The bar, for an action a page of one kind offers (`add_action`).
    bar: gtk::Box,
    on_follow_changed: RefCell<Option<Box<dyn Fn(bool)>>>,
}

impl LogPage {
    pub fn new(kind: LogKind, environment: &str, seed: &[String]) -> Rc<Self> {
        let what = if kind.per_environment() {
            format!("{} · {environment}", kind.subtitle())
        } else {
            kind.subtitle().to_string()
        };
        Self::titled(&what, LOG_ICON, seed)
    }

    /// A log page whose bar says `what` beside `icon`: a task's output
    /// (tasks.rs) is a log of its own that is none of the [`LogKind`]s.
    pub fn titled(what: &str, icon: &str, seed: &[String]) -> Rc<Self> {
        // A slim bar like the review tab's: what this is, since the tab is
        // one word and the text below could be anything.
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.add_css_class("review-bar");
        let icon = gtk::Image::from_icon_name(icon);
        icon.add_css_class("dim-label");
        icon.set_pixel_size(12);
        bar.append(&icon);
        let what = gtk::Label::builder()
            .label(what)
            .css_classes(["caption-heading"])
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .xalign(0.0)
            .hexpand(true)
            .build()
            .full_text_on_hover();
        bar.append(&what);
        let state = gtk::Label::builder()
            .label("following")
            .css_classes(["caption", "dim-label"])
            .build();
        bar.append(&state);

        let view = gtk::TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .monospace(true)
            // Folds, never scrolls sideways: a log line is as long as
            // somebody's path, and a horizontal scrollbar hides the end of
            // exactly the lines that matter.
            .wrap_mode(gtk::WrapMode::WordChar)
            .left_margin(8)
            .right_margin(8)
            .top_margin(6)
            .bottom_margin(6)
            .build();
        let open = Rc::new(Cell::new(false));
        if !seed.is_empty() {
            let buffer = view.buffer();
            for line in seed {
                put_line(&buffer, &open, line);
            }
        }
        let scroller = gtk::ScrolledWindow::builder()
            .child(&view)
            .hexpand(true)
            .vexpand(true)
            .build();
        crate::viewport_matches::watch(&view);

        // New lines while the reader is up the page: the floating jump
        // (inset.rs) on the bottom edge, the chat's shape exactly.
        let jump_pill = crate::inset::Jump::new(
            crate::inset::Edge::Bottom,
            "go-bottom-symbolic",
            "Jump to latest",
            "New lines below — scroll to the end and follow again",
        );
        let jump = jump_pill.widget.clone();
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&scroller));
        overlay.add_overlay(&jump);
        overlay.set_vexpand(true);

        let inner = gtk::Box::new(gtk::Orientation::Vertical, 0);
        inner.append(&bar);
        inner.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        inner.append(&overlay);
        // Its width is the editor's to give, never this text's to demand:
        // see `chat_column`. The floor is the editor pane's own.
        let widget = crate::chat_column::ChatColumn::with_widths(&inner, 200, 600);

        let page = Rc::new(Self {
            widget: widget.upcast(),
            view,
            scroller,
            follow: Rc::new(Cell::new(true)),
            open,
            jump,
            scrolling: Rc::new(Cell::new(false)),
            min_lines: Rc::new(Cell::new(None)),
            state,
            bar,
            on_follow_changed: RefCell::new(None),
        });

        // Scrolling up leaves follow; scrolling back to the end resumes it.
        //
        // A resize is not a scroll. A shorter view keeps its top line where
        // it was, so the end falls below the view with no scroll at all,
        // and the next value change read the view as scrolled up and
        // paused a log the reader was following (David, 2026-09-28: "the
        // resize causes the scroll frame to show the same *start* of
        // content, but the smaller area no longer shows the end"). So a
        // change of extent or page puts a following view back at its end,
        // and a value change that arrives with one is the geometry's, not
        // the reader's.
        let extent = Rc::new(Cell::new((0.0_f64, 0.0_f64)));
        {
            let weak = Rc::downgrade(&page);
            let extent = extent.clone();
            page.scroller
                .vadjustment()
                .connect_changed(move |adjustment| {
                    let Some(page) = weak.upgrade() else { return };
                    extent.set((adjustment.upper(), adjustment.page_size()));
                    if page.follow.get() {
                        page.scroll_to_end();
                    }
                });
        }
        {
            let weak = Rc::downgrade(&page);
            let adjustment = page.scroller.vadjustment();
            adjustment.connect_value_changed(move |adjustment| {
                let Some(page) = weak.upgrade() else { return };
                if page.scrolling.get() {
                    return;
                }
                let now = (adjustment.upper(), adjustment.page_size());
                if extent.replace(now) != now {
                    if page.follow.get() {
                        page.scroll_to_end();
                    }
                    return;
                }
                let at_end =
                    adjustment.value() + adjustment.page_size() >= adjustment.upper() - 2.0;
                if at_end != page.follow.get() {
                    page.set_follow(at_end);
                }
            });
        }
        {
            let weak = Rc::downgrade(&page);
            jump_pill.connect_clicked(move || {
                if let Some(page) = weak.upgrade() {
                    page.set_follow(true);
                }
            });
        }
        // Opened at the end, once the view has a size to scroll within.
        let weak = Rc::downgrade(&page);
        glib::idle_add_local_once(move || {
            if let Some(page) = weak.upgrade() {
                page.scroll_to_end();
            }
        });
        page
    }

    /// A button at the bar's end, after what the page is following: the
    /// one next step a log of some kind offers (a failed task's Prompt
    /// Agent). Hidden until its owner shows it.
    pub fn add_action(&self, label: &str, tooltip: &str) -> gtk::Button {
        let button = gtk::Button::builder()
            .label(label)
            .tooltip_text(tooltip)
            .css_classes(["suggested-action", "log-bar-action"])
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        self.bar.append(&button);
        button
    }

    /// Append lines, trimming the oldest past the cap. Scrolls when
    /// following; otherwise raises the jump button.
    pub fn append(&self, lines: &[String]) {
        if lines.is_empty() {
            return;
        }
        let buffer = self.view.buffer();
        for line in lines {
            put_line(&buffer, &self.open, line);
        }
        let extra = buffer.line_count() - MAX_LINES;
        if extra > 0 {
            let mut start = buffer.start_iter();
            if let Some(mut cut) = buffer.iter_at_line(extra) {
                buffer.delete(&mut start, &mut cut);
            }
        }
        if self.follow.get() {
            self.scroll_to_end();
        } else {
            self.jump.set_reveal_child(true);
        }
    }

    /// Everything on screen, for the editor's listing to search.
    pub fn text(&self) -> String {
        let buffer = self.view.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string()
    }

    /// Select the query's first match on a line and scroll to it — a hit
    /// chosen in the listing. Following stops, or the next line arriving
    /// would scroll the hit back out of view.
    pub fn highlight_line(&self, line: u32, query: &taste_core::search::Query) {
        self.set_follow(false);
        let buffer = self.view.buffer();
        let Some(mut start) = buffer.iter_at_line(line.saturating_sub(1) as i32) else {
            return;
        };
        let mut end = start;
        if !end.ends_line() {
            end.forward_to_line_end();
        }
        let text = buffer.text(&start, &end, false);
        if let Some(&(from, to)) = query.ranges(&text).first() {
            let chars_before = text[..from].chars().count() as i32;
            let chars_in = text[from..to].chars().count() as i32;
            start.set_line_offset(chars_before);
            end = start;
            end.forward_chars(chars_in);
        }
        crate::palette::highlight_range(&buffer, &start, &end);
        self.view.scroll_to_iter(&mut start, 0.2, false, 0.0, 0.0);
    }

    /// Never shorter than `lines` of text, measured in the view's own
    /// font once it has one — the floor a page that holds this log beside
    /// other things shrinks it to before it scrolls itself instead.
    ///
    /// Said again as often as a page needs — the startup page moves it with
    /// its own height — and measured again at realize, once a font is in
    /// force, from one handler however often it is said.
    pub fn set_min_lines(&self, lines: u32) {
        let first = self.min_lines.replace(Some(lines)).is_none();
        let apply = {
            let (scroller, wanted) = (self.scroller.clone(), self.min_lines.clone());
            move |view: &gtk::TextView| {
                let lines = wanted.get().unwrap_or(1).max(1) as usize;
                let text = vec!["X"; lines].join("\n");
                let (_, height) = view.create_pango_layout(Some(&text)).pixel_size();
                scroller.set_min_content_height(height + view.top_margin() + view.bottom_margin());
            }
        };
        apply(&self.view);
        if first {
            self.view.connect_realize(move |view| apply(view));
        }
    }

    pub fn is_following(&self) -> bool {
        self.follow.get()
    }

    /// Turn following on (scrolls to the end now) or off (the view stays
    /// where it is and new lines collect below).
    pub fn set_follow(&self, follow: bool) {
        if self.follow.replace(follow) == follow && !follow {
            return;
        }
        self.state
            .set_label(if follow { "following" } else { "paused" });
        if follow {
            self.jump.set_reveal_child(false);
            self.scroll_to_end();
        }
        if let Some(hook) = self.on_follow_changed.borrow().as_ref() {
            hook(follow);
        }
    }

    /// The editor's mode menu mirrors the follow state; this is how it
    /// hears about a change the reader made by scrolling.
    pub fn set_on_follow_changed(&self, hook: impl Fn(bool) + 'static) {
        *self.on_follow_changed.borrow_mut() = Some(Box::new(hook));
    }

    fn scroll_to_end(&self) {
        // After allocation: a value set on an adjustment that has not been
        // sized for the new text is clamped to the old extent.
        let scrolling = self.scrolling.clone();
        let adjustment = self.scroller.vadjustment();
        scrolling.set(true);
        glib::idle_add_local_once(move || {
            adjustment.set_value(adjustment.upper() - adjustment.page_size());
            scrolling.set(false);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run the main context for a while, frames included, so a window
    /// is mapped and laid out and the idles after it have run.
    fn pump(ms: u64) {
        let context = glib::MainContext::default();
        let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        while std::time::Instant::now() < until {
            while context.iteration(false) {}
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn a_progress_bar_draws_over_its_own_line() {
        crate::gtk_test::on_gtk_thread("log redraw: no display — skipped", || {
            let seed = ["STEP 1/2".to_string(), " 10%\r".to_string()];
            let page = LogPage::new(LogKind::ALL[0], "primary", &seed);
            // Seeded open, the bar is redrawn by what follows; closed, it
            // stays; and a note between two bars sends the next below it.
            let lines = ["\r 50%\r", "\r100%", "STEP 2/2", "x\r", "note", "\ry"];
            page.append(&lines.map(String::from));
            assert_eq!(page.text(), "STEP 1/2\n100%\nSTEP 2/2\nx\nnote\ny\n");
        });
    }

    #[test]
    fn a_resize_keeps_a_followed_log_following_and_a_scroll_up_does_not() {
        crate::gtk_test::on_gtk_thread("log follow: no display — skipped", || {
            let page = LogPage::new(LogKind::ALL[0], "primary", &[]);
            let window = gtk::Window::builder()
                .default_width(900)
                .default_height(600)
                .child(&page.widget)
                .build();
            window.present();
            pump(300);
            let lines: Vec<String> = (0..500)
                .map(|n| {
                    format!(
                        "line {n}: {}",
                        "words that wrap when the window narrows ".repeat(3)
                    )
                })
                .collect();
            page.append(&lines);
            pump(300);
            let adjustment = page.scroller.vadjustment();
            let at_end = |a: &gtk::Adjustment| a.value() + a.page_size() >= a.upper() - 2.0;
            assert!(page.is_following());
            assert!(at_end(&adjustment), "not at the end before the resize");
            // Narrower and shorter: the text rewraps taller, the view shrinks.
            window.set_default_size(420, 300);
            pump(500);
            assert!(page.is_following(), "a resize paused the log");
            assert!(
                at_end(&adjustment),
                "a resize left the log short of its end"
            );
            // And back.
            window.set_default_size(900, 600);
            pump(500);
            assert!(page.is_following(), "growing the window paused the log");
            assert!(
                at_end(&adjustment),
                "growing the window left it short of its end"
            );
            // Moved to another parent, as a rung of the responsive ladder
            // moves the panes: unrealized and realized again, and laid out
            // afresh in its new place.
            window.set_child(None::<&gtk::Widget>);
            pump(100);
            let holder = gtk::Box::new(gtk::Orientation::Vertical, 0);
            holder.append(&page.widget);
            window.set_child(Some(&holder));
            pump(500);
            assert!(page.is_following(), "moving the view paused the log");
            assert!(
                at_end(&adjustment),
                "moving the view left it short of its end"
            );
            // Squeezed to a sliver and given its room back, as a pane is
            // when a rung stacks it under another.
            holder.set_size_request(-1, -1);
            page.widget.set_size_request(-1, 4);
            page.widget.set_vexpand(false);
            pump(300);
            page.widget.set_vexpand(true);
            pump(500);
            assert!(page.is_following(), "a squeeze paused the log");
            assert!(at_end(&adjustment), "a squeeze left it short of its end");
            // A reader's scroll up still pauses it.
            adjustment.set_value(adjustment.lower());
            pump(100);
            assert!(!page.is_following(), "scrolling up did not pause the log");
            window.destroy();
        });
    }
}
