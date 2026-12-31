//! The environment's startup, as a page: the ordered checklist of what
//! has to happen before the environment can be used, the log those steps
//! are writing, and the reason when the safe-mode environment is what is
//! coming up instead of the project's own.
//!
//! It takes the editor's strip over while it exists — a pinned tab, the
//! current one, ahead of every file — because almost nothing can be done
//! before at least a safe-mode container is up, and a banner's one line
//! over a strip of files the user cannot act on told them less than the
//! whole story would (David, 2026-09-22: "Take over the main code
//! view/editing panel/region ... an ordered checklist of what's done and
//! needs to be done before the env is available for use"). Under it, the
//! construction stripes the banner's bar wore, slowed right down: a
//! pattern this large moving at a walk would be the only thing in the
//! window anyone could look at.
//!
//! Two kinds of fallback are told apart, because they mean different
//! things for the person reading (David, same day). A project whose
//! devcontainer is missing or broken gets the safe-mode environment, and
//! the note says so and where the next step is: the banner, which offers
//! it once safe mode is up. The page itself offers no button, because it
//! goes when the start succeeds and a next step that vanishes with it is
//! no next step (David, 2026-09-23). The safe-mode environment itself
//! failing is the machine's setup, the VM provider, or a bug in the IDE —
//! said so, with no agent to prompt, since there is none.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use taste_core::event::DevcontainerStateEvent;

use crate::logview::{LogKind, LogPage};

/// How fast the stripes slide, in pixels per second: a page-sized pattern
/// wants to be seen moving only by someone who watches for it.
const STRIPE_SPEED: f64 = 2.0;

/// How long "Environment ready" stays on the page before it goes.
pub const READY_LINGER: std::time::Duration = std::time::Duration::from_millis(2000);

/// The steps, in the order they happen. Not every start does work at
/// every step — the guest image is fetched once per machine, the files
/// service's image built once per VM — and a step a start did not need is
/// simply checked, its conclusion under it saying so ("Already built in
/// this VM"). Each is named as the act, short (David, 2026-09-23, over
/// the states-to-be-in they were worded as from 2026-09-22): the
/// conclusion is what says whether the act was needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Step {
    /// A move's start: the container stopped and the work in progress
    /// saved. Shown only for a move, as are the other move rows.
    Leave,
    /// A move's volumes — the agent's home, the config's — copied out of
    /// the VM it leaves, onto this machine.
    CarryOut,
    /// Other projects' VMs that no window owns, stopped for the room.
    Sweep,
    /// The guest image fetched, unpacked, and verified — once per machine.
    GuestImage,
    /// The workspace's VM booted and answering.
    Vm,
    /// A move's volumes copied into the VM it moves to.
    CarryIn,
    /// The files service's image built in the VM — once per VM.
    ServiceImage,
    /// The files service connected.
    Files,
    /// The checkout placed in the VM and synced with the folder.
    Place,
    /// A move's old checkout, and the old VM once nothing is left in it,
    /// removed.
    Retire,
    /// The environment's image built.
    Build,
    /// The container started and its setup commands run.
    Start,
    /// The environment is up.
    Ready,
}

impl Step {
    pub const ALL: [Step; 13] = [
        Step::Leave,
        Step::CarryOut,
        Step::Sweep,
        Step::GuestImage,
        Step::Vm,
        Step::CarryIn,
        Step::ServiceImage,
        Step::Files,
        Step::Place,
        Step::Retire,
        Step::Build,
        Step::Start,
        Step::Ready,
    ];

    /// The step's name, for an environment of `containers` containers:
    /// a Compose project starts and stops several.
    fn title(self, containers: usize) -> &'static str {
        match self {
            Step::Leave if containers > 1 => "Stop containers and save work",
            Step::Start if containers > 1 => "Start containers",
            Step::Leave => "Stop container and save work",
            Step::CarryOut => "Copy volumes out of the old VM",
            Step::CarryIn => "Copy volumes into the new VM",
            Step::Retire => "Clear out the old VM",
            Step::Sweep => "Stop unused VMs and verify capacity",
            Step::GuestImage => "Download guest image",
            Step::Vm => "Start workspace VM",
            Step::ServiceImage => "Start files service in VM",
            Step::Files => "Connect to files service",
            Step::Place => "Sync checkout into VM",
            Step::Build => "Build environment image",
            Step::Start => "Start container",
            Step::Ready => "Environment ready",
        }
    }

    /// The steps only a move has, hidden for a start.
    const MOVE_ONLY: [Step; 4] = [Step::Leave, Step::CarryOut, Step::CarryIn, Step::Retire];

    /// Which log tells this step's story.
    fn log(self) -> LogKind {
        match self {
            Step::Build | Step::Start | Step::Ready => LogKind::Environment,
            _ => LogKind::Vm,
        }
    }

    /// The row a move's step belongs on (`EnvironmentRegistry::
    /// relocate_inner`'s words).
    fn of_move(step: &str) -> Step {
        if step.starts_with("stopping") || step.starts_with("saving") {
            Step::Leave
        } else if step.starts_with("carrying") && step.ends_with(" out") {
            Step::CarryOut
        } else if step.starts_with("carrying") && step.ends_with(" in") {
            Step::CarryIn
        } else if step.contains("checkout") || step.contains("stashes back") {
            Step::Place
        } else if step.contains("old VM") {
            Step::Retire
        } else {
            Step::Vm
        }
    }

    /// The step a `Preparing` state's words name.
    fn for_preparing(what: &str) -> Step {
        let what = what.to_lowercase();
        if what.contains("no window owns") {
            Step::Sweep
        } else if what.contains("guest image") {
            Step::GuestImage
        } else if what.contains("service image") {
            Step::ServiceImage
        } else if what.contains("files service") {
            Step::Files
        } else if what.contains("checkout") {
            Step::Place
        } else {
            Step::Vm
        }
    }
}

/// How a build under way draws on its tab ([`StartupPage::build_glyph`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BuildGlyph {
    /// This far along, of 1.
    Timed(f64),
    /// At work, with nothing to say how far.
    Untimed,
    /// Built, waiting to be switched to.
    Built,
}

/// Where a rebuild beside the running container is, as the page draws it
/// ([`StartupPage::on_change`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rebuild {
    /// No rebuild: a start, a move, or nothing.
    None,
    /// The new image building while the environment runs on.
    Building,
    /// Built, and waiting for the agent's turn to end.
    Built,
    /// The old container stopping and the new one starting, the state's
    /// own steps from here.
    Swapping,
    /// The build failed, and the environment runs on as it was.
    Failed,
    /// The build could not reach the network; the environment runs on as
    /// it was, and the build is tried again when the network answers.
    Offline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Pending,
    Active,
    Done,
    Failed,
}

/// One step of a checklist: a mark (a ring, a spinner, a check, or the
/// error sign), the step's name, and under it what it is doing or what it
/// came to. The closing page (`closing.rs`) lists its steps with it too,
/// so a window's start and its end read as one kind of page.
pub(crate) struct StepRow {
    pub(crate) row: gtk::Box,
    icon: gtk::Image,
    /// In the mark's place while the step is under way with a measure:
    /// the app's progress ring (`holdbutton::draw_ring`), filled to
    /// [`Self::fraction`], where a step with none spins.
    ring: gtk::DrawingArea,
    fraction: Rc<Cell<Option<f64>>>,
    title: gtk::Label,
    detail: gtk::Label,
    /// How long the active step has been at it, at the row's end.
    elapsed: gtk::Label,
    /// The time left by the last time the same step ran, under the
    /// detail: "About 2 min left, from the last build"
    /// ([`StartupPage::expect`]).
    estimate: gtk::Label,
    /// A checked step shows its title alone, its conclusion left out, on a
    /// page short of room ([`StartupPage::fit`]).
    terse: Cell<bool>,
    status: Cell<Status>,
    /// What the step came to, once it is done — shown under its check.
    conclusion: RefCell<Option<String>>,
}

impl StepRow {
    fn new(step: Step) -> Self {
        Self::titled(step.title(1))
    }

    pub(crate) fn titled(name: &str) -> Self {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let mark = gtk::Stack::builder()
            .hhomogeneous(true)
            .vhomogeneous(true)
            .valign(gtk::Align::Start)
            .build();
        let icon = gtk::Image::builder()
            .icon_name("radio-symbolic")
            .pixel_size(16)
            .build();
        let spinner = crate::spinner::image(16);
        let fraction: Rc<Cell<Option<f64>>> = Rc::default();
        let ring = gtk::DrawingArea::builder()
            .content_width(16)
            .content_height(16)
            .build();
        {
            let fraction = fraction.clone();
            ring.set_draw_func(move |area, cr, width, height| {
                crate::holdbutton::draw_ring(
                    area,
                    cr,
                    width,
                    height,
                    fraction.get().unwrap_or(0.0),
                );
            });
        }
        mark.add_named(&icon, Some("icon"));
        mark.add_named(&spinner, Some("spinner"));
        mark.add_named(&ring, Some("ring"));
        mark.set_visible_child_name("icon");
        let words = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let title = gtk::Label::builder()
            .label(name)
            .xalign(0.0)
            .wrap(true)
            .hexpand(true)
            .build();
        let detail = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            // Tabular figures: a detail carrying a percentage or a count
            // redraws each second, and proportional digits would shuffle
            // the words after them at every one.
            .css_classes(["caption", "dim-label", "numeric"])
            .visible(false)
            .build();
        let estimate = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["caption", "dim-label", "numeric"])
            .visible(false)
            .build();
        words.append(&title);
        words.append(&detail);
        words.append(&estimate);
        let elapsed = gtk::Label::builder()
            .valign(gtk::Align::Start)
            .css_classes(["caption", "dim-label", "numeric"])
            .visible(false)
            .build();
        row.append(&mark);
        row.append(&words);
        row.append(&elapsed);
        let this = Self {
            row,
            icon,
            ring,
            fraction,
            title,
            detail,
            elapsed,
            estimate,
            terse: Cell::new(false),
            status: Cell::new(Status::Pending),
            conclusion: RefCell::new(None),
        };
        this.set(Status::Pending, None);
        this
    }

    /// Whether a checked step leaves its conclusion out.
    fn set_terse(&self, terse: bool) {
        if self.terse.replace(terse) != terse && self.status.get() == Status::Done {
            self.set(Status::Done, None);
        }
    }

    /// How long the active step has been at it, shown from five seconds
    /// on as minutes and seconds: a step that is slow says it is still
    /// going, rather than looking stuck.
    pub(crate) fn show_elapsed(&self, took: std::time::Duration) {
        let secs = took.as_secs();
        if self.status.get() != Status::Active || secs < 5 {
            self.elapsed.set_visible(false);
            return;
        }
        let words = format!("{}:{:02}", secs / 60, secs % 60);
        if self.elapsed.label() != words {
            self.elapsed.set_label(&words);
        }
        self.elapsed.set_visible(true);
    }

    /// How far the step has got, where it has a measure: its ring in the
    /// spinner's place, filled that far; `None` spins again. Redrawn only
    /// when the fill moves by a pixel's worth or more.
    pub(crate) fn set_fraction(&self, fraction: Option<f64>) {
        let fraction = fraction.map(|f| f.clamp(0.0, 1.0));
        let before = self.fraction.replace(fraction);
        let moved = match (before, fraction) {
            (Some(a), Some(b)) => (a - b).abs() >= 0.005,
            (a, b) => a.is_some() != b.is_some(),
        };
        if before.is_some() != fraction.is_some() && self.status.get() == Status::Active {
            if let Some(mark) = self.icon.parent().and_downcast::<gtk::Stack>() {
                mark.set_visible_child_name(if fraction.is_some() {
                    "ring"
                } else {
                    "spinner"
                });
            }
        }
        if moved {
            self.ring.queue_draw();
        }
    }

    /// What a checked step came to, shown under its check.
    pub(crate) fn conclude(&self, text: &str) {
        self.conclusion.replace(Some(text.to_string()));
        self.set(Status::Done, None);
    }

    pub(crate) fn set(&self, status: Status, detail: Option<&str>) {
        self.status.set(status);
        let mark = self.icon.parent().and_downcast::<gtk::Stack>();
        for class in [
            "startup-step-pending",
            "startup-step-active",
            "startup-step-done",
            "startup-step-failed",
        ] {
            self.row.remove_css_class(class);
        }
        let (icon, class) = match status {
            Status::Pending => ("radio-symbolic", "startup-step-pending"),
            Status::Active => ("radio-symbolic", "startup-step-active"),
            Status::Done => ("object-select-symbolic", "startup-step-done"),
            Status::Failed => ("dialog-error-symbolic", "startup-step-failed"),
        };
        self.row.add_css_class(class);
        self.icon.set_icon_name(Some(icon));
        if let Some(mark) = mark {
            match (status, self.fraction.get()) {
                (Status::Active, Some(_)) => mark.set_visible_child_name("ring"),
                (Status::Active, None) => mark.set_visible_child_name("spinner"),
                _ => mark.set_visible_child_name("icon"),
            }
        }
        // The active step says what it is doing — its current substep,
        // "Step 2 of 9: RUN dnf install" — and a checked one what it came
        // to — "Stopped 2 unused VMs. 12.0 GiB of memory available for IDE
        // VMs." A pending step is its title alone, and so is a checked one
        // with no conclusion to give (David, 2026-09-22: "I would like
        // descriptions under the completed env rebuild steps, but I want
        // them to state the summary/conclusion"). A failed one says why.
        let show = |text: &str| {
            self.detail.set_label(&sentence_case(text));
            self.detail.set_visible(true);
        };
        match (status, detail) {
            (Status::Active | Status::Failed, Some(text)) if !text.is_empty() => show(text),
            (Status::Active, None) => {
                // Keep the last substep until the next one arrives.
            }
            (Status::Done, _) if self.terse.get() => self.detail.set_visible(false),
            (Status::Done, _) => match self.conclusion.borrow().as_deref() {
                Some(text) => show(text),
                None => self.detail.set_visible(false),
            },
            _ => self.detail.set_visible(false),
        }
        if status == Status::Active {
            self.title.add_css_class("heading");
        } else {
            self.title.remove_css_class("heading");
            self.elapsed.set_visible(false);
            self.estimate.set_visible(false);
        }
    }

    /// The time left by the last time, under the detail; `None` hides it.
    fn show_estimate(&self, words: Option<&str>) {
        match words {
            Some(words) => {
                if self.estimate.label() != words {
                    self.estimate.set_label(words);
                }
                self.estimate.set_visible(true);
            }
            None => self.estimate.set_visible(false),
        }
    }
}

pub struct StartupPage {
    pub widget: gtk::Widget,
    heading: gtk::Label,
    /// Whose start this is, as the heading names it: "Environment" for
    /// Personal's, the environment's own name for another's.
    subject: RefCell<String>,
    note: gtk::Label,
    /// Other projects' VMs, offered to be stopped when the host has no
    /// room for this workspace's ([`Self::offer_room`]).
    room: gtk::Box,
    room_list: gtk::ListBox,
    /// The fleet, for the room's list and its Stop: set by the window
    /// ([`Self::set_registry`]); a probe's page has none.
    registry: RefCell<Option<std::sync::Arc<taste_devcontainer::EnvironmentRegistry>>>,
    rows: Vec<StepRow>,
    /// The checked steps folded into one line, and the later ones into
    /// another, on a page too short for every row ([`Self::fit`]).
    folded_done: StepRow,
    folded_later: StepRow,
    card: gtk::Box,
    logs: gtk::Stack,
    vm_log: Rc<LogPage>,
    build_log: Rc<LogPage>,
    current: Cell<Option<Step>>,
    /// When the current step became current, for the conclusions the
    /// page works out itself — the build's and the container's.
    since: Cell<Option<std::time::Instant>>,
    /// A step still under way beside the current one, and since when: the
    /// checkout's catch-up with the folder, which the container and the
    /// agent no longer wait for (David, 2026-12-13: "Move up starting
    /// Claude Code"). Later steps do not check it off; its own conclusion
    /// does ([`Self::on_concluded`]), and the page stays until then.
    beside: Cell<Option<Step>>,
    beside_since: Cell<Option<std::time::Instant>>,
    /// How long steps of this start took the last time, with what they
    /// were ("build", "boot"): the ring and the time left drawn against
    /// it while the step runs ([`Self::expect`]).
    expected: RefCell<Vec<(Step, std::time::Duration, &'static str)>>,
    /// The guest image's last reading, for its rate: when, how far, in
    /// which phase, and the rate it gave, smoothed.
    guest_read: RefCell<Option<(std::time::Instant, taste_core::GuestImageFetch, f64)>>,
    guest_left: RefCell<taste_core::eta::Countdown>,
    /// The image build's step count and how many of them the cache
    /// answered, read off its log.
    build_steps: Cell<(u32, u32)>,
    /// How many containers the environment starts
    /// ([`Self::set_containers`]).
    containers: Cell<usize>,
    /// Whether a start is under way: set by the first transitional state,
    /// cleared when the page is reset for the next start.
    underway: Cell<bool>,
    /// The start reached Running and is lingering on "ready"; a new
    /// transitional state clears it (`begin`).
    settled: Cell<bool>,
    /// What is drawn is a move to another VM rather than a start
    /// ([`StartupPage::on_move`]).
    moving: Cell<bool>,
    /// What is drawn is a move getting ready while the environment runs
    /// on — its guest image downloading ([`StartupPage::on_move_fetch`]):
    /// nothing is blocked, so the page is offered as a tab, never put in
    /// front, and the environment's Running is not this page's end.
    preparing_move: Cell<bool>,
    /// The page's last word is a move that failed
    /// ([`StartupPage::on_move_failed`]), which stays up until the next
    /// start or move.
    move_failed: Cell<bool>,
    /// What is drawn is a rebuild beside the running container
    /// ([`StartupPage::on_change`]), and whether it is out of the
    /// baseline into the project's own environment.
    rebuild: Cell<Rebuild>,
    rebuild_from_baseline: Cell<bool>,
    area: gtk::DrawingArea,
    offset: Cell<f64>,
    tick: RefCell<Option<gtk::TickCallbackId>>,
    /// A fit is waiting for the frame's layout to end ([`Self::queue_fit`]).
    fit_queued: Cell<bool>,
    /// The page itself, for the fit it queues from `&self`.
    me: RefCell<std::rc::Weak<Self>>,
}

impl StartupPage {
    pub fn new() -> Rc<Self> {
        let area = gtk::DrawingArea::builder()
            .hexpand(true)
            .vexpand(true)
            .can_target(false)
            .build();

        let heading = gtk::Label::builder()
            .label("Environment starting")
            .css_classes(["title-2"])
            .xalign(0.0)
            .build();
        let note = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .visible(false)
            .build();
        // The VMs holding the host's memory, each with what it is doing
        // and, where no window holds it, a Stop (David, 2026-12-10: "This
        // needs to be able to shut down other VMs left lingering by other
        // closed Taste IDEs").
        let room_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let room = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(8)
            .visible(false)
            .build();
        room.append(
            &gtk::Label::builder()
                .label("Other projects' VMs")
                .xalign(0.0)
                .css_classes(["heading"])
                .build(),
        );
        room.append(&room_list);
        let list = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let folded_done = StepRow::titled("");
        folded_done.set(Status::Done, None);
        folded_done.row.set_visible(false);
        list.append(&folded_done.row);
        let rows: Vec<StepRow> = Step::ALL
            .iter()
            .map(|step| {
                let row = StepRow::new(*step);
                list.append(&row.row);
                row
            })
            .collect();
        let folded_later = StepRow::titled("");
        folded_later.row.set_visible(false);
        list.append(&folded_later.row);
        let card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(14)
            .css_classes(["startup-card"])
            .build();
        card.append(&heading);
        card.append(&note);
        card.append(&room);
        card.append(&list);
        // As wide as the log beneath it, on the same margins: two surfaces
        // of one page, not a centred card over a wider panel (David,
        // 2026-09-23: "Make these the same width by expanding the
        // checklist area").
        card.set_margin_top(24);
        card.set_margin_bottom(12);
        card.set_margin_start(24);
        card.set_margin_end(24);

        // The log the current step is writing, below the checklist: the
        // VM's story until the container's build begins, the environment's
        // build log from there.
        let vm_log = LogPage::new(LogKind::Vm, "primary", &[]);
        let build_log = LogPage::new(LogKind::Environment, "primary", &[]);
        let logs = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .vexpand(true)
            .css_classes(["startup-log"])
            // The log's header bar and text are square; the surface is
            // rounded, and its corners clip them.
            .overflow(gtk::Overflow::Hidden)
            .margin_start(24)
            .margin_end(24)
            .margin_bottom(24)
            .build();
        logs.add_named(&vm_log.widget, Some("vm"));
        logs.add_named(&build_log.widget, Some("build"));
        logs.set_visible_child_name("vm");

        // The log gives way first: it fills whatever the checklist leaves
        // and shrinks with the pane down to its last two lines; then the
        // checklist folds what is behind and well ahead of it
        // ([`Self::fit`]); and only below that does the page scroll as one
        // rather than run off the bottom of the pane, clipped (David,
        // 2026-09-22: "If you can't even show 5 lines, then the env rebuild
        // panel should be scrollable"; 2026-10-26: "abbreviate the startup
        // logs currently being tailed rather than disrupting the user's
        // editor/console layout").
        vm_log.set_min_lines(2);
        build_log.set_min_lines(2);
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&card);
        content.append(&logs);
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            // The page's natural height is still its content's, so the
            // editor's split is set as it was; only its minimum is the
            // scroller's.
            .propagate_natural_height(true)
            .child(&content)
            .build();
        let overlay = gtk::Overlay::builder().child(&area).build();
        overlay.add_overlay(&scroller);

        let this = Rc::new(Self {
            widget: overlay.upcast(),
            heading,
            subject: RefCell::new("Environment".to_string()),
            note,
            room,
            room_list,
            registry: RefCell::new(None),
            rows,
            folded_done,
            folded_later,
            card: card.clone(),
            logs,
            vm_log,
            build_log,
            current: Cell::new(None),
            since: Cell::new(None),
            beside: Cell::new(None),
            beside_since: Cell::new(None),
            expected: RefCell::new(Vec::new()),
            guest_read: RefCell::new(None),
            guest_left: RefCell::new(taste_core::eta::Countdown::default()),
            build_steps: Cell::new((0, 0)),
            containers: Cell::new(1),
            underway: Cell::new(false),
            settled: Cell::new(false),
            moving: Cell::new(false),
            area,
            offset: Cell::new(0.0),
            tick: RefCell::new(None),
            fit_queued: Cell::new(false),
            me: RefCell::new(std::rc::Weak::new()),
            preparing_move: Cell::new(false),
            move_failed: Cell::new(false),
            rebuild: Cell::new(Rebuild::None),
            rebuild_from_baseline: Cell::new(false),
        });
        {
            let weak = Rc::downgrade(&this);
            this.area.set_draw_func(move |_, cr, width, height| {
                let Some(this) = weak.upgrade() else { return };
                crate::stripes::draw(
                    cr,
                    width,
                    height,
                    1.0,
                    this.offset.get(),
                    adw::StyleManager::default().is_dark(),
                );
            });
        }
        *this.me.borrow_mut() = Rc::downgrade(&this);
        {
            // The page fits the strip it is given, as that strip is resized.
            let weak = Rc::downgrade(&this);
            this.area.connect_resize(move |_, _, _| {
                if let Some(this) = weak.upgrade() {
                    this.queue_fit();
                }
            });
        }
        this
    }

    /// The two logs, for the editor to wire their follow state to its
    /// toggle.
    pub fn logs(&self) -> (Rc<LogPage>, Rc<LogPage>) {
        (self.vm_log.clone(), self.build_log.clone())
    }

    /// The log on screen now — what the strip's follow toggle acts on.
    pub fn current_log(&self) -> Rc<LogPage> {
        if self.logs.visible_child_name().as_deref() == Some("build") {
            self.build_log.clone()
        } else {
            self.vm_log.clone()
        }
    }

    /// Name whose start this page draws, for an environment other than
    /// Personal's (the window keeps a page per environment).
    pub fn set_subject(&self, subject: &str) {
        *self.subject.borrow_mut() = subject.to_string();
        self.heading.set_label(&format!("{subject} starting"));
    }

    /// Whether a start is being drawn.
    pub fn underway(&self) -> bool {
        self.underway.get()
    }

    /// A fresh start: every step pending, the note gone, the stripes
    /// moving.
    fn begin(self: &Rc<Self>) {
        self.underway.set(true);
        self.settled.set(false);
        self.current.set(None);
        self.heading
            .set_label(&format!("{} starting", self.subject.borrow()));
        // A start has nothing to leave; a move shows the step (`on_move`).
        self.moving.set(false);
        self.preparing_move.set(false);
        self.move_failed.set(false);
        self.rebuild.set(Rebuild::None);
        for step in Step::MOVE_ONLY {
            self.row(step).row.set_visible(false);
        }
        self.note.set_visible(false);
        self.room.set_visible(false);
        self.since.set(None);
        self.beside.set(None);
        self.beside_since.set(None);
        self.expected.borrow_mut().clear();
        self.guest_read.replace(None);
        self.guest_left
            .replace(taste_core::eta::Countdown::default());
        self.build_steps.set((0, 0));
        for row in &self.rows {
            row.conclusion.replace(None);
            row.set_fraction(None);
            row.set(Status::Pending, None);
            row.detail.set_visible(false);
        }
        self.logs.set_visible_child_name("vm");
        self.start_animation();
    }

    /// The environment is ready and the page is lingering on the fact.
    pub fn mark_settled(&self) {
        self.settled.set(true);
    }

    pub fn settled(&self) -> bool {
        self.settled.get()
    }

    /// The start is over, one way or another: the stripes rest.
    pub fn end(&self) {
        self.underway.set(false);
        self.settled.set(false);
        if let Some(tick) = self.tick.borrow_mut().take() {
            tick.remove();
        }
    }

    fn start_animation(self: &Rc<Self>) {
        if self.tick.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let last: Cell<Option<i64>> = Cell::new(None);
        let id = self.area.add_tick_callback(move |area, clock| {
            let Some(this) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let now = clock.frame_time();
            if let Some(before) = last.get() {
                let dt = (now - before) as f64 / 1_000_000.0;
                this.offset
                    .set((this.offset.get() - STRIPE_SPEED * dt) % crate::stripes::PERIOD);
            }
            last.set(Some(now));
            area.queue_draw();
            if let (Some(step), Some(since)) = (this.current.get(), this.since.get()) {
                this.row(step).show_elapsed(since.elapsed());
                this.show_expected(step, since.elapsed());
            }
            if let (Some(step), Some(since)) = (this.beside.get(), this.beside_since.get()) {
                this.row(step).show_elapsed(since.elapsed());
            }
            glib::ControlFlow::Continue
        });
        *self.tick.borrow_mut() = Some(id);
    }

    /// [`Self::fit`], once the frame's layout is over, and once however
    /// often it is asked for in a frame. A resize arrives during layout,
    /// and folding there — rows shown and hidden, the log hidden, its floor
    /// moved — changed sizes GTK was in the middle of giving out, and the
    /// log's scrollbar was drawn with none ("Trying to snapshot GtkGizmo
    /// without a current allocation", 2026-10-27).
    ///
    /// Before the next frame rather than when the loop is idle: the
    /// stripes animate while the start is under way, and where a frame
    /// takes longer to draw than the clock gives it (llvmpipe, a busy
    /// machine) the loop is never idle, so a fit at idle priority never
    /// ran and the checklist ran off the bottom of a short strip, unfolded
    /// (2026-12-13). Between frames is still after the layout that asked.
    fn queue_fit(&self) {
        if self.fit_queued.replace(true) {
            return;
        }
        let weak = self.me.borrow().clone();
        glib::idle_add_local_full(glib::Priority::HIGH_IDLE, move || {
            if let Some(this) = weak.upgrade() {
                this.fit_queued.set(false);
                this.fit();
            }
            glib::ControlFlow::Break
        });
    }

    /// Fold the checklist until it and two lines of the log fit the page's
    /// height: first every checked step without its conclusion, then the
    /// checked steps folded into one line and those after the next two
    /// into another, and last every step still to come into that one. The
    /// step under way is always shown whole. What still does not fit
    /// scrolls.
    fn fit(&self) {
        let (width, height) = (self.area.width(), self.area.height());
        if width <= 0 || height <= 0 {
            return;
        }
        // The log at its last two lines while there is room for them; the
        // checklist folds before the log goes below that.
        self.logs.set_visible(true);
        self.log_lines(2);
        let fits = |this: &Self| {
            let card = this.card.measure(gtk::Orientation::Vertical, width).1;
            let log = this.logs.measure(gtk::Orientation::Vertical, width).0;
            card + log <= height
        };
        for level in 0..=3 {
            self.fold(level);
            if fits(self) {
                return;
            }
        }
        // Then the last line, and then none: the active step's own line is
        // the latest news, and a log the page has to scroll shows its top,
        // which is its oldest.
        self.log_lines(1);
        if !fits(self) {
            self.logs.set_visible(false);
        }
    }

    /// The fewest lines either log is shown at.
    fn log_lines(&self, lines: u32) {
        self.vm_log.set_min_lines(lines);
        self.build_log.set_min_lines(lines);
    }

    /// The checklist at a level of folding ([`Self::fit`]).
    fn fold(&self, level: u8) {
        let shown: Vec<(Step, &StepRow)> = Step::ALL
            .iter()
            .map(|step| (*step, self.row(*step)))
            .filter(|(step, _)| self.moving.get() || !Step::MOVE_ONLY.contains(step))
            // A move getting ready stops nothing to make room: that is the
            // move's own, after the stop, and ticked off here it read as
            // done.
            // Nor does a rebuild boot, connect, or place anything: the VM,
            // the files service, and the checkout are as they were.
            .filter(|(step, row)| {
                let skipped = (self.preparing_move.get() && *step == Step::Sweep)
                    || (self.rebuild.get() != Rebuild::None && *step < Step::Build);
                if skipped {
                    row.row.set_visible(false);
                }
                !skipped
            })
            .collect();
        let (mut done, mut later, mut pending_shown) = (0, 0, 0);
        for (_, row) in &shown {
            row.set_terse(level >= 1);
            let visible = match row.status.get() {
                Status::Done if level >= 2 => {
                    done += 1;
                    false
                }
                Status::Pending if level >= 2 => {
                    pending_shown += 1;
                    let ahead = if level >= 3 { 0 } else { 2 };
                    if pending_shown > ahead {
                        later += 1;
                    }
                    pending_shown <= ahead
                }
                _ => true,
            };
            row.row.set_visible(visible);
        }
        let say = |row: &StepRow, n: usize, what: &str| {
            row.row.set_visible(n > 0);
            row.title.set_label(&format!(
                "{n} {}{what}",
                if n == 1 { "step" } else { "steps" }
            ));
        };
        say(&self.folded_done, done, " done");
        say(&self.folded_later, later, " more");
    }

    /// How many containers the environment starts — one, or a Compose
    /// project's services (`Supervisor::containers`) — which the rows that
    /// name the container say in the singular or the plural.
    pub fn set_containers(&self, containers: usize) {
        if self.containers.replace(containers) == containers {
            return;
        }
        for step in [Step::Leave, Step::Start] {
            self.row(step).title.set_label(step.title(containers));
        }
    }

    fn row(&self, step: Step) -> &StepRow {
        &self.rows[Step::ALL.iter().position(|s| *s == step).unwrap_or(0)]
    }

    /// `step` is happening now: every step before it is checked — the
    /// one that was active is done, and the ones that never announced
    /// themselves were already true — and the log below switches to the
    /// one this step writes.
    ///
    /// Never backwards: a step announced after a later one has begun is
    /// one that has already happened, said late — lit again, it spun above
    /// a step that had finished after it (2026-10-05: "How did you connect
    /// to the files service when it's still starting?").
    fn activate(self: &Rc<Self>, step: Step, detail: Option<&str>) {
        if !self.underway.get() || self.settled.get() {
            self.begin();
        }
        let passed = Step::ALL
            .iter()
            .filter(|s| **s > step)
            .any(|later| matches!(self.row(*later).status.get(), Status::Active | Status::Done));
        if passed {
            return;
        }
        for earlier in Step::ALL.iter().filter(|s| **s < step) {
            let row = self.row(*earlier);
            // Under way beside the rest: its own conclusion checks it off.
            if self.beside.get() == Some(*earlier) && row.status.get() == Status::Active {
                if self.beside_since.get().is_none() {
                    self.beside_since.set(self.since.get());
                }
                continue;
            }
            if row.status.get() == Status::Active {
                self.conclude_own(*earlier);
            }
            if matches!(row.status.get(), Status::Pending | Status::Active) {
                row.set(Status::Done, None);
            }
        }
        let row = self.row(step);
        if row.status.get() != Status::Failed {
            row.set(Status::Active, detail);
        }
        if self.current.get() != Some(step) {
            self.since.set(Some(std::time::Instant::now()));
        }
        self.current.set(Some(step));
        self.logs.set_visible_child_name(match step.log() {
            LogKind::Environment => "build",
            _ => "vm",
        });
        self.queue_fit();
    }

    /// The conclusions the page works out from what it watched, for the
    /// steps that happen in the environment's own build rather than in
    /// the registry: how long, and — for the image — how much of it the
    /// cache already had.
    fn conclude_own(&self, step: Step) {
        let row = self.row(step);
        if row.conclusion.borrow().is_some() {
            return;
        }
        let Some(took) = self.since.get().map(|since| since.elapsed()) else {
            return;
        };
        let took = duration_words(took);
        let words = match step {
            Step::Build => match self.build_steps.get() {
                (0, _) => format!("Image ready in {took}."),
                // A FROM step never says "Using cache": the rest all did.
                (of, cached) if cached + 1 >= of => {
                    format!("Up to date: all {of} steps from the cache, in {took}.")
                }
                (of, 0) => format!("Built in {took}: {of} steps."),
                (of, cached) => format!("Built in {took}: {of} steps, {cached} from the cache."),
            },
            Step::Start => match self.containers.get() {
                1 => format!("Container up in {took}."),
                n => format!("{n} containers up in {took}."),
            },
            // A copy ends on what its last line said — "Carried its agent's
            // home out: 1.4 GiB in 21 s" — and the move's other rows on how
            // long they took.
            Step::CarryOut | Step::CarryIn
                if row.detail.is_visible() && row.detail.label().starts_with("Carried") =>
            {
                format!("{}.", row.detail.label())
            }
            Step::Leave | Step::CarryOut | Step::CarryIn | Step::Retire => {
                format!("Done in {took}.")
            }
            _ => return,
        };
        row.conclusion.replace(Some(words));
    }

    /// How long `step` took the last time it ran (`what`: "build",
    /// "boot"): while it runs, its ring fills against that time, held short
    /// of done, and the time left is said under its detail, until it runs
    /// past it, when that is said instead — never a number below nothing
    /// (`taste_core::eta::against_last`).
    fn expect(&self, step: Step, last: std::time::Duration, what: &'static str) {
        let mut expected = self.expected.borrow_mut();
        expected.retain(|(s, _, _)| *s != step);
        expected.push((step, last, what));
    }

    /// The image build took `last` the last time this config was built
    /// (`Supervisor::last_build`).
    pub fn expect_build(&self, last: std::time::Duration) {
        self.expect(Step::Build, last, "build");
    }

    /// The workspace's VM took `last` to boot the last time
    /// (`Event::StartupLast`).
    pub fn expect_boot(&self, last: std::time::Duration) {
        self.expect(Step::Vm, last, "boot");
    }

    /// The ring and the time left of `step`, `elapsed` into it, against its
    /// last time, where there is one. A row the guest image or a catch-up
    /// measures itself is left to that.
    fn show_expected(&self, step: Step, elapsed: std::time::Duration) {
        let row = self.row(step);
        if row.status.get() != Status::Active || self.beside.get() == Some(step) {
            return;
        }
        let Some((last, what)) = self
            .expected
            .borrow()
            .iter()
            .find(|(s, _, _)| *s == step)
            .map(|(_, last, what)| (*last, *what))
        else {
            return;
        };
        let (fraction, left) = taste_core::eta::against_last(elapsed, last);
        row.set_fraction(Some(fraction));
        let words = match left {
            Some(left) => sentence_case(&format!(
                "{}, from the last {what}",
                taste_core::eta::left_words(left)
            )),
            None => format!(
                "Longer than the last {what}, which took {}",
                duration_words(last)
            ),
        };
        row.show_estimate(Some(&words));
    }

    /// The guest image's reading as its step's detail and ring: what is
    /// under way, how far, and — once a rate is known — the time left,
    /// smoothed so it neither jumps with one slow second nor sticks.
    fn guest_reading(&self, fetch: &taste_core::GuestImageFetch) -> String {
        let now = std::time::Instant::now();
        let rate = match &*self.guest_read.borrow() {
            Some((at, previous, rate))
                if previous.phase == fetch.phase && fetch.done >= previous.done =>
            {
                let seconds = now.duration_since(*at).as_secs_f64();
                if seconds <= 0.0 {
                    *rate
                } else {
                    let instant = (fetch.done - previous.done) as f64 / seconds;
                    if *rate > 0.0 {
                        0.7 * rate + 0.3 * instant
                    } else {
                        instant
                    }
                }
            }
            _ => {
                self.guest_left
                    .replace(taste_core::eta::Countdown::default());
                0.0
            }
        };
        self.guest_read.replace(Some((now, fetch.clone(), rate)));
        let mut detail = fetch_detail(fetch);
        if rate > 0.0 && fetch.total > fetch.done {
            let left = std::time::Duration::from_secs_f64((fetch.total - fetch.done) as f64 / rate);
            let shown = self.guest_left.borrow_mut().observe(now, left);
            detail.push_str(" · ");
            detail.push_str(&taste_core::eta::left_words(shown));
        }
        detail
    }

    /// A step's conclusion as the registry says it, shown under its check
    /// once the step is done — now, when it already is.
    pub fn on_concluded(&self, stage: taste_core::StartupStage, summary: &str) {
        if !self.underway.get() {
            return;
        }
        let step = step_of_stage(stage);
        let row = self.row(step);
        // Whole, and wrapped if it must: a conclusion is read once and
        // does not move, so there is nothing to keep to one line.
        row.conclusion.replace(Some(summary.trim().to_string()));
        if self.beside.get() == Some(step) {
            self.beside.set(None);
            self.beside_since.set(None);
            row.set_fraction(None);
            // Behind the current step, it is done now; still the current
            // one, the next step checks it off as ever.
            if self.current.get() != Some(step) && row.status.get() == Status::Active {
                row.set(Status::Done, None);
            }
        }
        if row.status.get() == Status::Done {
            row.set(Status::Done, None);
        }
        self.queue_fit();
    }

    /// How far a step with a measure has got (`Event::StartupProgress`):
    /// its ring filled that far and `detail` under it. A step that says
    /// how far it has got runs until it says what it came to, so a later
    /// step's start does not check it off ([`Self::beside`]).
    pub fn on_progress(&self, stage: taste_core::StartupStage, fraction: f64, detail: &str) {
        if !self.underway.get() {
            return;
        }
        let step = step_of_stage(stage);
        let row = self.row(step);
        if row.status.get() != Status::Active {
            return;
        }
        if self.beside.get() != Some(step) {
            self.beside.set(Some(step));
            self.beside_since.set(
                self.since
                    .get()
                    .filter(|_| self.current.get() == Some(step)),
            );
        }
        row.set_fraction(Some(fraction));
        row.set(Status::Active, Some(detail));
    }

    /// Whether a step is still under way beside a start that has reached
    /// its end ([`Self::beside`]): the page stays up until it concludes.
    pub fn beside_running(&self) -> bool {
        self.underway.get()
            && self
                .beside
                .get()
                .is_some_and(|step| self.row(step).status.get() == Status::Active)
    }

    /// Every step done; the heading says so.
    fn finish(self: &Rc<Self>) {
        if let Some(step) = self.current.get() {
            if self.row(step).status.get() == Status::Active {
                self.conclude_own(step);
            }
        }
        for step in Step::ALL {
            let row = self.row(step);
            let beside = self.beside.get() == Some(step) && row.status.get() == Status::Active;
            if row.status.get() != Status::Failed && !beside {
                row.set(Status::Done, None);
            }
        }
        self.row(Step::Ready).set(Status::Done, None);
        self.current.set(Some(Step::Ready));
        self.queue_fit();
        self.heading
            .set_label(&format!("{} ready", self.subject.borrow()));
    }

    /// The state, as the supervisor tells it. `baseline` says whose
    /// container the state is about — the project's own, or the safe-mode
    /// environment's — which is what decides how a failure is read.
    pub fn on_state(self: &Rc<Self>, state: &DevcontainerStateEvent, baseline: bool) {
        match state {
            DevcontainerStateEvent::Preparing { what } => {
                match what
                    .split_once(": ")
                    .filter(|(head, _)| head.starts_with("moving "))
                {
                    Some((head, step)) => self.on_move(head, step),
                    None => self.activate(Step::for_preparing(what), None),
                }
            }
            DevcontainerStateEvent::Building => {
                self.swap_rebuild();
                self.activate(Step::Build, None)
            }
            DevcontainerStateEvent::Starting => {
                self.swap_rebuild();
                self.activate(Step::Start, None)
            }
            // Running on while its new image builds: the build drawn, from
            // the state like everything else.
            DevcontainerStateEvent::Running {
                change: Some(change),
                ..
            } => self.on_change(change),
            // Running on while its move gets ready is no start's end.
            DevcontainerStateEvent::Running { change: None, .. } => {
                if self.underway.get() && !self.runs_on() {
                    self.finish();
                    if self.rebuild.get() == Rebuild::Swapping {
                        self.rebuild.set(Rebuild::None);
                    }
                }
            }
            DevcontainerStateEvent::Failed { message } => {
                // A swap that fails is a start that failed, drawn as one.
                if self.rebuild.get() == Rebuild::Swapping {
                    self.rebuild.set(Rebuild::None);
                }
                if !self.underway.get() {
                    self.begin();
                }
                let first = message.lines().next().unwrap_or(message).trim().to_string();
                // On the step still running, which is not always the
                // current one: the guest image's fetch runs behind the VM's.
                let failed = Step::ALL
                    .into_iter()
                    .find(|step| {
                        self.row(*step).status.get() == Status::Active
                            && self.beside.get() != Some(*step)
                    })
                    .or(self.current.get())
                    .unwrap_or(Step::Build);
                self.row(failed).set(Status::Failed, Some(&first));
                if first.contains(taste_devcontainer::substrate::AT_CAPACITY) {
                    // The machine's memory, not the project: safe mode runs
                    // in a VM too, so nothing is coming up instead, and
                    // what frees the room is another project's VM stopping.
                    self.heading.set_label("No room for this workspace's VM");
                    self.set_note(&format!(
                        "{}. Safe mode runs in a VM too, so nothing comes up in its place.",
                        sentence_case(&first)
                    ));
                    self.look_for_room();
                } else if baseline {
                    // Not the project's doing: the safe-mode environment is
                    // the IDE's own, so this is the machine, the VM
                    // provider, or a bug in the IDE. No agent to hand it to.
                    self.heading
                        .set_label(&format!("{} failed", self.subject.borrow()));
                    self.set_note(&format!(
                        "The safe-mode environment itself could not start: {first}. This is \
                             not the project's configuration — it is this machine's setup, the \
                             VM provider, or a bug in the IDE. The Taste IDE log has the detail."
                    ));
                } else if first.contains("could not reach the network") {
                    // The connection, not the project: nothing to repair,
                    // and the build comes back on its own with the network
                    // (`Supervisor::watch_for_network`).
                    self.heading.set_label("Waiting for the network");
                    self.set_note(
                        "The project's environment could not be built: its build could not \
                         reach the network, even after trying again for two minutes. The \
                         safe-mode environment stands in meanwhile, and the project's \
                         environment is built again on its own once the connection is back.",
                    );
                } else {
                    self.heading.set_label("Falling back to safe mode");
                    self.set_note(&format!(
                        "The project's devcontainer failed: {first}. The safe-mode environment \
                             is coming up instead, with the tools to fix the definition and \
                             rebuild; once it is up, the banner above hands the agent the repair."
                    ));
                }
            }
            // Not a failure, and never worded as one: a project with no
            // definition yet is one to set up, and safe mode is where that
            // is done (David, 2026-09-22: "No devcontainer definition
            // should send us towards safe mode, but just to get the
            // devcontainer configured, not due to a failure").
            DevcontainerStateEvent::NoConfig => {
                if self.underway.get() || self.note.is_visible() {
                    self.heading
                        .set_label("Setting up this project's environment");
                }
                self.set_note(
                    "This project has no devcontainer definition yet. Safe mode is where one \
                     gets written: a generic container with .devcontainer/ writable, and a \
                     rebuild into the project's own environment once it exists. Once it is up, \
                     the banner above creates one or asks the agent to write it.",
                );
            }
            DevcontainerStateEvent::ConfigDetected | DevcontainerStateEvent::Stopped => {}
        }
    }

    /// A step of a move to another VM (`Supervisor::begin_move`), said as
    /// `head: step` — "moving to a VM on the current release: placing its
    /// checkout". Drawn as a start is, from leaving the old VM to the
    /// container up in the new one, under a heading that says it is a
    /// move: stopped, it read as an environment at rest, with nothing
    /// saying a move was minutes from done.
    fn on_move(self: &Rc<Self>, head: &str, step: &str) {
        if !self.underway.get() || self.settled.get() || !self.moving.get() {
            self.begin();
            self.moving.set(true);
            for step in Step::MOVE_ONLY {
                self.row(step).row.set_visible(true);
            }
        }
        self.heading
            .set_label(&format!("{} {head}", self.subject.borrow()));
        self.activate(Step::of_move(step), Some(step));
    }

    fn set_note(&self, text: &str) {
        self.note.set_label(text);
        self.note.set_visible(true);
    }

    /// The fleet, for the room's list and its Stop.
    pub fn set_registry(&self, registry: std::sync::Arc<taste_devcontainer::EnvironmentRegistry>) {
        self.registry.replace(Some(registry));
    }

    /// The host had no room for this workspace's VM: the other projects'
    /// VMs that hold it, asked for off the main thread and offered
    /// ([`Self::offer_room`]).
    fn look_for_room(self: &Rc<Self>) {
        let Some(registry) = self.registry.borrow().clone() else {
            return;
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let found = crate::runtime::runtime()
                .spawn(async move { registry.room_vms().await })
                .await
                .unwrap_or_default();
            if let Some(this) = weak.upgrade() {
                this.offer_room(found);
            }
        });
    }

    /// The wait for room, as the registry tells it (`Event::RoomWait`):
    /// the VMs it waits on and when each is stopped, or, empty, the wait
    /// over and the start going on.
    pub fn on_room_wait(self: &Rc<Self>, vms: Vec<taste_core::RoomVm>) {
        if vms.is_empty() {
            if self.room.is_visible() && !self.moving.get() {
                self.room.set_visible(false);
                self.note.set_visible(false);
                self.heading
                    .set_label(&format!("{} starting", self.subject.borrow()));
            }
            return;
        }
        if !self.underway.get() {
            self.begin();
        }
        self.activate(Step::Sweep, None);
        let next = vms
            .iter()
            .filter_map(|vm| Some((vm.stops_in_secs?, vm)))
            .min_by_key(|(secs, _)| *secs);
        if let Some((secs, vm)) = next {
            self.row(Step::Sweep).set(
                Status::Active,
                Some(&format!(
                    "Waiting for room: {}'s VM is stopped {}",
                    vm.project,
                    in_words(secs)
                )),
            );
        }
        self.heading.set_label("Waiting for room on this machine");
        self.set_note(&format!(
            "This machine's memory is committed to other projects' VMs. A VM whose \
             window has closed runs on for its work until that window has been closed for \
             {} minutes, then is stopped to make room here; Stop Now does not wait.",
            taste_devcontainer::provision::SPOT_AFTER.as_secs() / 60
        ));
        self.offer_room(vms);
    }

    /// The other projects' VMs, each with what it commits, who holds it,
    /// what is at work in it, and when it is stopped, and a Stop Now on
    /// each that no window holds: one a window holds is that window's to
    /// stop, and is listed so the memory it holds is accounted for.
    pub(crate) fn offer_room(self: &Rc<Self>, vms: Vec<taste_core::RoomVm>) {
        self.room_list.remove_all();
        self.room.set_visible(!vms.is_empty());
        for vm in vms {
            let row = adw::ActionRow::builder()
                .title(&vm.project)
                .subtitle(room_words(&vm))
                .use_markup(false)
                .build();
            if vm.holder != taste_core::RoomHolder::Window {
                let stopping = vm.stops_in_secs == Some(0);
                let button = gtk::Button::builder()
                    .label(if stopping { "Stopping…" } else { "Stop Now" })
                    .sensitive(!stopping)
                    .valign(gtk::Align::Center)
                    .build();
                let weak = Rc::downgrade(self);
                let row_for_stop = row.downgrade();
                let domain = vm.domain.clone();
                button.connect_clicked(move |button| {
                    if let (Some(this), Some(row)) = (weak.upgrade(), row_for_stop.upgrade()) {
                        this.stop_for_room(&domain, button, &row);
                    }
                });
                row.add_suffix(&button);
            }
            self.room_list.append(&row);
        }
        self.queue_fit();
    }

    /// Stop Now: the VM stopped for the room without waiting out its time
    /// (`EnvironmentRegistry::stop_for_room`). The wait's next picture, or
    /// the start that follows, redraws the page; a stop that was refused
    /// says why on its row.
    fn stop_for_room(&self, domain: &str, button: &gtk::Button, row: &adw::ActionRow) {
        let Some(registry) = self.registry.borrow().clone() else {
            return;
        };
        button.set_sensitive(false);
        button.set_label("Stopping…");
        let domain = domain.to_string();
        let button = button.downgrade();
        let row = row.downgrade();
        glib::spawn_future_local(async move {
            let stopped = crate::runtime::runtime()
                .spawn(async move { registry.stop_for_room(&domain).await })
                .await;
            let error = match stopped {
                Ok(Ok(())) => return,
                Ok(Err(e)) => format!("{e:#}"),
                Err(e) => e.to_string(),
            };
            if let (Some(button), Some(row)) = (button.upgrade(), row.upgrade()) {
                button.set_sensitive(true);
                button.set_label("Stop Now");
                row.set_subtitle(&format!("Not stopped: {error}"));
            }
        });
    }

    /// The guest image's fetch, unpack, or check: the first step, once per
    /// machine.
    pub fn on_guest_image(self: &Rc<Self>, fetch: &taste_core::GuestImageFetch) {
        // The image is fetched inside the VM's bring-up — only a VM being
        // made needs it — so its phases arrive after that step is
        // announced. The VM is not booting while its disk's image is still
        // on its way, so the page steps back to the image for the fetch
        // and returns to the VM once the image is verified.
        if !fetch.phase.active() {
            if self.row(Step::GuestImage).status.get() == Status::Active {
                self.row(Step::GuestImage)
                    .set(Status::Done, Some("fetched and verified"));
                if self.current.get() == Some(Step::GuestImage) {
                    self.activate(Step::Vm, Some("bringing up the workspace's VM"));
                }
            }
            return;
        }
        let detail = self.guest_reading(fetch);
        for later in Step::ALL.iter().filter(|s| **s > Step::GuestImage) {
            let row = self.row(*later);
            if row.status.get() == Status::Active {
                row.set(Status::Pending, None);
            }
        }
        self.row(Step::GuestImage).set_fraction(fetch.fraction());
        self.activate(Step::GuestImage, Some(&detail));
    }

    /// Whether the page draws a move getting ready while its environment
    /// runs on, which is offered as a tab and not put in front.
    pub fn preparing_move(&self) -> bool {
        self.preparing_move.get() && self.underway.get()
    }

    /// Whether a step of the start on the page failed: its tab, no longer
    /// busy, is marked for attention, and offered again if it was closed
    /// (`Editor::show_startup`).
    pub fn failed(&self) -> bool {
        self.underway.get()
            && self
                .rows
                .iter()
                .any(|row| row.status.get() == Status::Failed)
    }

    /// What a build's offered tab wears: how far the image build is against
    /// the last one; that nothing says how far, for a first build, one past
    /// its last time, and the swap; or that it is built and waiting for the
    /// agent's turn. `None` for anything that is not a build under way.
    pub fn build_glyph(&self) -> Option<BuildGlyph> {
        if !self.underway.get() {
            return None;
        }
        match self.rebuild.get() {
            Rebuild::Building => {
                let last = self
                    .expected
                    .borrow()
                    .iter()
                    .find(|(step, _, _)| *step == Step::Build)
                    .map(|(_, last, _)| *last);
                let measured = self.since.get().zip(last).and_then(|(since, last)| {
                    let (fraction, left) = taste_core::eta::against_last(since.elapsed(), last);
                    left.map(|_| fraction)
                });
                Some(measured.map_or(BuildGlyph::Untimed, BuildGlyph::Timed))
            }
            Rebuild::Swapping => Some(BuildGlyph::Untimed),
            Rebuild::Built => Some(BuildGlyph::Built),
            Rebuild::None | Rebuild::Failed | Rebuild::Offline => None,
        }
    }

    /// Whether a rebuild's new image is building, not yet built.
    pub fn rebuilding(&self) -> bool {
        self.underway.get() && self.rebuild.get() == Rebuild::Building
    }

    /// Whether the environment runs on while the page draws what is getting
    /// ready for it — a move's download, or a rebuild's new image — so its
    /// `Running` is not the page's end.
    pub fn runs_on(&self) -> bool {
        self.preparing_move()
            || (self.underway.get()
                && matches!(self.rebuild.get(), Rebuild::Building | Rebuild::Built))
    }

    /// Whether the page's tab, offered rather than put in front, is pinned
    /// and cannot be closed: a move getting ready, or a rebuild from its
    /// build to the new container up — the wait for the agent's turn and
    /// the swap included (David, 2026-12-13). Ready or failed, it closes.
    pub fn holds_tab(&self) -> bool {
        self.preparing_move()
            || (self.underway.get()
                && !self.settled.get()
                && matches!(
                    self.rebuild.get(),
                    Rebuild::Building | Rebuild::Built | Rebuild::Swapping
                ))
    }

    /// Whether the page's last word is work that failed while the
    /// environment ran on — a move, or a rebuild's build — which is
    /// offered to be read, marked for attention.
    pub fn offer_failed(&self) -> bool {
        self.move_failed.get() || self.rebuild.get() == Rebuild::Failed
    }

    /// The offered tab's tooltip, for what it draws.
    pub fn offer_tooltip(&self) -> &'static str {
        match (self.rebuild.get(), self.move_failed.get()) {
            (Rebuild::Failed, _) => "The environment's rebuild failed; it runs on as it was",
            (Rebuild::Offline, _) => {
                "The environment's rebuild waits for the network; it runs on as it was"
            }
            (Rebuild::Building | Rebuild::Built, _) => {
                "The environment rebuilding; it runs on until the new container is built"
            }
            (Rebuild::Swapping, _) => "The environment switching to its rebuilt container",
            (_, true) => "The environment's move failed; it runs on where it was",
            _ => "The environment getting ready to move; it runs on meanwhile",
        }
    }

    /// A rebuild of the running container, its new image built beside it
    /// (`Supervisor::reload`; the `change` of the state's `Running`): drawn
    /// as the start the swap becomes, from the build on, under a heading
    /// and a note that say the environment runs on meanwhile. The swap's
    /// own states take over from where this leaves the page
    /// ([`Self::swap_rebuild`]), so its steps and its log carry on rather
    /// than start over. Given every `Running` the state publishes, so a
    /// phase already drawn is left as it is.
    pub fn on_change(self: &Rc<Self>, change: &taste_core::event::Change) {
        use taste_core::event::ChangePhase;
        let drawn = match &change.phase {
            ChangePhase::Building => Rebuild::Building,
            ChangePhase::Built => Rebuild::Built,
            ChangePhase::Failed { .. } => Rebuild::Failed,
            ChangePhase::Offline { .. } => Rebuild::Offline,
        };
        if self.rebuild.get() == drawn {
            return;
        }
        let from_baseline = change.from_baseline;
        match &change.phase {
            ChangePhase::Building => {
                self.begin();
                self.rebuild.set(Rebuild::Building);
                self.rebuild_from_baseline.set(from_baseline);
                let subject = self.subject.borrow().clone();
                if from_baseline {
                    self.heading
                        .set_label(&format!("{subject} moving into its devcontainer"));
                    self.set_note(
                        "It runs on in the safe-mode environment while the project's image \
                         builds. The switch waits for the agent's turn to end.",
                    );
                } else {
                    self.heading.set_label(&format!("{subject} rebuilding"));
                    self.set_note(
                        "It runs on in its current container while the new image builds. The \
                         container is replaced once the image is built and the agent's turn \
                         has ended.",
                    );
                }
                self.activate(Step::Build, None);
            }
            ChangePhase::Built => {
                // Built before the page saw it build — a window that opened
                // on it — is drawn from its build's start.
                if !self.underway.get() || self.rebuild.get() != Rebuild::Building {
                    self.on_change(&taste_core::event::Change {
                        from_baseline,
                        phase: ChangePhase::Building,
                    });
                }
                self.rebuild.set(Rebuild::Built);
                self.set_note(
                    "Built. It runs on as it is until the agent's turn ends, and the new \
                     container takes its place then; the conversation continues there.",
                );
                self.activate(
                    Step::Start,
                    Some("Waiting for the agent's turn to end before switching"),
                );
            }
            ChangePhase::Failed { reason } => {
                self.rebuild_from_baseline.set(from_baseline);
                let first = reason.lines().next().unwrap_or(reason).trim().to_string();
                if !self.underway.get() {
                    self.begin();
                    self.activate(Step::Build, None);
                }
                let failed = Step::ALL
                    .into_iter()
                    .find(|step| self.row(*step).status.get() == Status::Active)
                    .or(self.current.get())
                    .unwrap_or(Step::Build);
                self.row(failed).set(Status::Failed, Some(&first));
                let subject = self.subject.borrow().clone();
                // A refusal, not a failed start: nothing that runs was
                // touched, so nothing falls back.
                if self.rebuild_from_baseline.get() {
                    self.heading
                        .set_label(&format!("{subject} stays in safe mode"));
                    self.set_note(
                        "The project's devcontainer did not build. Nothing running was \
                         touched: the safe-mode environment runs on as it was. The log below \
                         has the build's end.",
                    );
                } else {
                    self.heading.set_label(&format!("{subject} not rebuilt"));
                    self.set_note(
                        "The new image did not build. Nothing running was touched: the \
                         environment runs on in its current container, as it was. The log \
                         below has the build's end.",
                    );
                }
                self.queue_fit();
                self.end();
                self.rebuild.set(Rebuild::Failed);
            }
            ChangePhase::Offline { line } => {
                if !self.underway.get() {
                    self.begin();
                }
                self.rebuild_from_baseline.set(from_baseline);
                let waiting = format!("Waiting for the network: {}", line.trim());
                for step in Step::ALL {
                    if self.row(step).status.get() == Status::Active {
                        self.row(step).set(Status::Pending, None);
                    }
                }
                self.row(Step::Build).set(Status::Pending, Some(&waiting));
                let subject = self.subject.borrow().clone();
                self.heading
                    .set_label(&format!("{subject} waiting for the network"));
                self.set_note(
                    "The build could not reach the network. Nothing running was touched: the \
                     environment runs on as it was, and the build is tried again when the \
                     network answers.",
                );
                self.queue_fit();
                self.end();
                self.rebuild.set(Rebuild::Offline);
            }
        }
    }

    /// The swap after a build beside begins — the state's own `Building`
    /// at its teardown, or its `Starting`: the page carries on from where
    /// the build left it, still pinned, under a note that says so.
    fn swap_rebuild(&self) {
        if !self.underway.get() || !matches!(self.rebuild.get(), Rebuild::Building | Rebuild::Built)
        {
            return;
        }
        self.rebuild.set(Rebuild::Swapping);
        self.set_note(if self.rebuild_from_baseline.get() {
            "Switching to the project's devcontainer: the safe-mode environment stops, and the \
             agent continues in the new one."
        } else {
            "Switching to the rebuilt container: the old one stops, and the agent continues in \
             the new one."
        });
    }

    /// The guest image a move is waiting on, downloading while its
    /// environment runs on: the move's first step, before anything stops
    /// (`EnvironmentRegistry::relocate_inner`). Drawn as the start the
    /// move becomes would draw it, under a heading and a note that say the
    /// environment is still running; the stop that follows draws the move
    /// itself ([`Self::on_move`]).
    pub fn on_move_fetch(self: &Rc<Self>, fetch: &taste_core::GuestImageFetch) {
        if !fetch.phase.active() {
            if self.preparing_move() {
                self.row(Step::GuestImage)
                    .set(Status::Done, Some("fetched and verified"));
            }
            return;
        }
        if !self.preparing_move() {
            self.begin();
            self.preparing_move.set(true);
            self.heading
                .set_label(&format!("{} getting ready to move", self.subject.borrow()));
            self.set_note(&format!(
                "It keeps running while the guest image for Fedora CoreOS {} downloads. Its \
                 container stops for the move only once the image is in.",
                fetch.release
            ));
        }
        let detail = self.guest_reading(fetch);
        self.row(Step::GuestImage).set_fraction(fetch.fraction());
        self.activate(Step::GuestImage, Some(&detail));
    }

    /// The move failed, and the environment runs on where it was until it
    /// is tried again: said on the step it failed at — the download, or
    /// the move's own step — with the reason, and the stripes stopped.
    pub fn on_move_failed(self: &Rc<Self>, reason: &str, retry_minutes: u64) {
        let first = reason.lines().next().unwrap_or(reason).trim().to_string();
        let finished = self.current.get() == Some(Step::Ready);
        if !self.underway.get() {
            // Nothing drawn: it failed at the stop.
            self.begin();
            self.moving.set(true);
            for step in Step::MOVE_ONLY {
                self.row(step).row.set_visible(true);
            }
            self.row(Step::Leave).set(Status::Failed, Some(&first));
        } else if !finished {
            let failed = Step::ALL
                .into_iter()
                .find(|step| self.row(*step).status.get() == Status::Active)
                .or(self.current.get())
                .unwrap_or(Step::GuestImage);
            self.row(failed).set(Status::Failed, Some(&first));
        }
        self.heading
            .set_label(&format!("{} did not move", self.subject.borrow()));
        let when = if retry_minutes == 0 {
            "once the network answers".to_string()
        } else {
            format!("in {retry_minutes} minutes")
        };
        self.set_note(&format!(
            "The move failed: {first}. It runs on where it was, as it was, and the move is \
             tried again {when}."
        ));
        self.queue_fit();
        self.end();
        self.move_failed.set(true);
    }

    /// A line of the environment's build log: appended, and made the
    /// active step's substep — the image build's `STEP n/m: …` as "Step n
    /// of m: …", the container's start as the line itself.
    pub fn on_build_line(&self, line: &str) {
        self.build_log
            .append(std::slice::from_ref(&line.to_string()));
        let clean = crate::ansi::strip_escapes(line);
        let clean = clean.trim();
        if clean.is_empty() {
            return;
        }
        match self.current.get() {
            Some(Step::Build) if clean.starts_with("waiting for the network") => {
                // The build could not reach the network and is trying
                // again: said on its row, so the wait reads as one.
                self.row(Step::Build)
                    .set(Status::Active, Some(&substep_words(clean)));
            }
            Some(Step::Build) => {
                let (of, cached) = self.build_steps.get();
                if clean.starts_with("--> Using cache") {
                    self.build_steps.set((of, cached + 1));
                }
                if let Some((n, of, rest)) = build_step_words(clean) {
                    self.build_steps.set((of, self.build_steps.get().1));
                    self.row(Step::Build).set(
                        Status::Active,
                        Some(&format!("Step {n} of {of}: {}", substep_words(rest))),
                    );
                }
            }
            Some(Step::Start) => {
                self.row(Step::Start)
                    .set(Status::Active, Some(&substep_words(clean)));
            }
            _ => {}
        }
    }

    /// A line of the VM's story: appended, and — when it is the IDE's own
    /// step line rather than the guest's console — made the active step's
    /// substep.
    pub fn on_vm_line(&self, line: &str) {
        self.vm_log.append(std::slice::from_ref(&line.to_string()));
        let Some(step) = self.current.get() else {
            return;
        };
        if step.log() != LogKind::Vm {
            return;
        }
        // The IDE's own step lines are substeps; its markers in the story —
        // `— the guest's console starts over —` — are not, and say nothing
        // about what the step is doing.
        if let Some(said) = line
            .strip_prefix("[taste-ide] ")
            .filter(|said| !said.starts_with('—'))
        {
            // A line about one environment in a VM several share leads with
            // its name (`i-0042: carrying its agent's home in`); under that
            // environment's own step the name is already the heading's.
            let said = said
                .split_once(": ")
                .filter(|(who, _)| !who.contains(' '))
                .map_or(said, |(_, rest)| rest);
            let row = self.row(step);
            if row.status.get() == Status::Active {
                row.set(Status::Active, Some(&substep_words(said)));
            }
        }
    }

    /// How far the active step has got — git's progress through the
    /// checkout's seed — as its detail, in place of the last; the log
    /// below is not written, since each of these replaces the one before.
    pub fn on_vm_progress(&self, line: &str) {
        let Some(step) = self.current.get() else {
            return;
        };
        let row = self.row(step);
        if step.log() == LogKind::Vm && row.status.get() == Status::Active {
            row.set(Status::Active, Some(&substep_words(line)));
        }
    }

    /// TASTE_PROBE_CHECK only: pose the page at a stage —
    /// `TASTE_PROBE_STARTUP=vm|image|novm|service|place|catchup|catchup-ready|build|build-over|failed|full|full-failed|noconfig|ready|beside|beside-built|beside-swap|beside-failed` — with a few
    /// lines in its log, since a start is a minute of a machine's life and
    /// a shot has none of it.
    #[doc(hidden)]
    pub fn pose_for_probe(self: &Rc<Self>, kind: &str) {
        // `move`: an environment moving to a VM on the current release,
        // its work saved and its container stopped, the new VM booting.
        if kind == "move" {
            let head = "moving to a VM on the current release";
            for step in [
                "stopping its container",
                "saving its uncommitted work",
                "carrying its agent's home out",
            ] {
                self.on_move(head, step);
            }
            self.on_vm_line("[taste-ide] i-b72113: carried its agent's home out: 1.4 GiB in 21 s");
            self.on_move(head, "bringing up the VM it moves to");
            for line in [
                "[taste-ide] i-b72113: moving in from VM taste-ed69211e7a0eb5f1-77rb1w",
                "[taste-ide] starting under systemd-vmspawn as taste-vm-taste-ed69211e7a0eb5f1-k2v9pd.service: 14 vCPU, 10592 MiB",
                "[  OK  ] Started sshd.service - OpenSSH server daemon.",
                "[taste-ide] podman in the guest answers; the VM is ready",
            ] {
                self.on_vm_line(line);
            }
            self.on_move(head, "carrying its agent's home in");
            self.on_vm_progress(
                "carrying its agent's home in · 63% · 0.9 of 1.4 GiB · 84 MiB/s · 7 s left",
            );
            // A minute and a bit into the copy, so the shot shows the clock.
            self.since
                .set(std::time::Instant::now().checked_sub(std::time::Duration::from_secs(72)));
            return;
        }
        self.begin();
        for line in [
            "[taste-ide] the VM is already running",
            "[taste-ide] waiting for the guest's sshd over vsock CID 2271560481 (up to 240s)",
            "[  OK  ] Started sshd.service - OpenSSH server daemon.",
            "[taste-ide] sshd answers; forwarding the guest's podman socket and waiting for podman in it",
            "[taste-ide] podman in the guest answers; the VM is ready",
        ] {
            self.on_vm_line(line);
        }
        use taste_core::StartupStage as S;
        for (stage, words) in [
            (
                S::Sweep,
                "Stopped 2 unused VMs. 12.4 GiB of memory available for IDE VMs; one takes \
                 10.7 GiB.",
            ),
            (
                S::GuestImage,
                "976 MiB, released 2026-08-29 (44.20260829.3.1), verified 2026-09-20",
            ),
            (S::Vm, "Booted in 41 s: 8 vCPUs, 10.7 GiB."),
            (S::ServiceImage, "Already built in this VM."),
            (S::Files, "Connected in 38 ms, over ssh to the VM."),
            (
                S::Place,
                "Already in the VM, on main, in step with the folder.",
            ),
        ] {
            // The files service's image building is a pose of the steps
            // before the checkout's: none of them has ended yet.
            if kind == "service" && matches!(stage, S::ServiceImage | S::Files | S::Place) {
                continue;
            }
            self.on_concluded(stage, words);
        }
        match kind {
            // The files service's image building in the VM, partway, with
            // the build's own progress as the step's detail.
            "service" => {
                self.activate(Step::Vm, None);
                self.activate(
                    Step::ServiceImage,
                    Some("building the files service image (once per VM)"),
                );
                self.on_vm_line("[taste-ide] building the files service image in the guest");
                self.on_vm_progress(
                    "Step 2 of 4 · Installing: poppler-24.02.0-6.fc44.x86_64 100% | 1.2 MiB/s",
                );
            }
            "build" | "build-over" => {
                self.activate(Step::Vm, None);
                self.activate(Step::Files, None);
                self.activate(Step::Place, None);
                self.activate(Step::Build, None);
                // A minute and a half into a build that took four minutes
                // and ten seconds the last time — or, `build-over`, five
                // minutes into it, past its last time.
                self.expect_build(std::time::Duration::from_secs(250));
                let into = if kind == "build-over" { 300 } else { 95 };
                self.since.set(
                    std::time::Instant::now().checked_sub(std::time::Duration::from_secs(into)),
                );
                for line in [
                    "STEP 1/9: FROM registry.fedoraproject.org/fedora:44",
                    "STEP 2/9: RUN dnf install -y gcc git",
                    "STEP 3/9: RUN useradd -m dev",
                    "STEP 4/9: COPY . /workspaces/taste-ide",
                    "STEP 5/9: RUN audio-separator --download_model_only -m model.ckpt",
                ] {
                    self.on_build_line(line);
                }
                // A RUN's progress bars as tqdm writes them — `\r` before
                // each, a newline once one is done — through the reader's
                // own splitter: one download finished, its bar on one line,
                // and the next one partway, drawing over itself
                // (`taste_core::redraw`).
                let bar = |done: usize, of: usize| {
                    let filled = done * 20 / of;
                    format!(
                        "\r{:>3}%|{}{}| {done}M/{of}M [00:{:02}<00:{:02}, 34.2MiB/s]",
                        done * 100 / of,
                        "█".repeat(filled),
                        " ".repeat(20 - filled),
                        done / 34,
                        (of - done) / 34,
                    )
                };
                let mut stream = String::from("Downloading vocals_mel_band_roformer.ckpt\n");
                for done in (0..=913).step_by(83).chain([913]) {
                    stream.push_str(&bar(done, 913));
                }
                stream.push_str("\nModel downloaded\nDownloading model_data.yaml\n");
                // The last bar has no line end yet: the one before it is
                // what is drawn, open.
                for done in [420, 480] {
                    stream.push_str(&bar(done, 944));
                }
                let mut splitter = taste_core::redraw::Splitter::new();
                for line in splitter.push(stream.as_bytes()) {
                    self.on_build_line(&line);
                }
            }
            // A Compose project's start: its services' containers coming
            // up, which the step names in the plural.
            "compose" => {
                self.set_containers(3);
                self.activate(Step::Vm, None);
                self.activate(Step::Files, None);
                self.activate(Step::Place, None);
                self.activate(Step::Build, None);
                self.activate(Step::Start, None);
            }
            // `full`: waiting for room on the host, the other projects'
            // VMs that hold it listed — one whose window closed a while
            // ago, one a keeper serves, and one a window holds — and
            // `full-failed` the same with nothing left to wait for.
            "full" | "full-failed" => {
                // Fixtures only: a posed page asks the machine nothing,
                // and its Stop Now stops nothing real.
                self.registry.replace(None);
                let vm =
                    |project: &str, memory_mib, holder, closed: Option<u64>| taste_core::RoomVm {
                        domain: format!("taste-0000000000000000-{project}"),
                        folder: std::path::PathBuf::from(format!("/home/me/Projects/{project}")),
                        project: project.to_string(),
                        memory_mib: Some(memory_mib),
                        holder,
                        working: None,
                        closed_secs: closed,
                        refused: None,
                        stops_in_secs: closed.map(|closed| {
                            taste_devcontainer::provision::SPOT_AFTER
                                .as_secs()
                                .saturating_sub(closed)
                        }),
                    };
                let mut zanjero = vm("zanjero", 10_650, taste_core::RoomHolder::Nobody, Some(250));
                zanjero.working = Some("its containers were busy in the last few minutes".into());
                let mut remise = vm("remise", 10_650, taste_core::RoomHolder::Keeper, Some(70));
                remise.working = Some("an agent's turn".into());
                let good_job = vm("good_job", 5_325, taste_core::RoomHolder::Window, None);
                if kind == "full" {
                    self.on_room_wait(vec![zanjero, remise, good_job]);
                } else {
                    self.activate(Step::Vm, None);
                    self.on_state(
                        &DevcontainerStateEvent::Failed {
                            message: format!(
                                "{}: 2 VMs already committing 26.0 of 31.2 GiB; this \
                                 workspace's environments cannot start until one is stopped",
                                taste_devcontainer::substrate::AT_CAPACITY
                            ),
                        },
                        false,
                    );
                    self.offer_room(vec![good_job]);
                }
            }
            "failed" => {
                self.activate(Step::Vm, None);
                self.activate(Step::Files, None);
                self.activate(Step::Place, None);
                self.activate(Step::Build, None);
                self.on_build_line("STEP 2/9: RUN dnf install -y gcc gti");
                self.on_build_line("Error: Unable to find a match: gti");
                self.on_state(
                    &DevcontainerStateEvent::Failed {
                        message: "podman build: Error: Unable to find a match: gti".into(),
                    },
                    false,
                );
            }
            // `waiting`: a build that could not reach the network, trying
            // again; `offline`: the same after its last try, the baseline
            // standing in until the network is back.
            "waiting" | "offline" => {
                self.activate(Step::Vm, None);
                self.activate(Step::Files, None);
                self.activate(Step::Place, None);
                self.activate(Step::Build, None);
                self.on_build_line("STEP 2/6: RUN microdnf install -y php php-cli");
                self.on_build_line(
                    ">>> Curl error (6): Could not resolve hostname for \
                     https://mirrors.fedoraproject.org/metalink?repo=fedora-44",
                );
                self.on_build_line(
                    "waiting for the network: trying again in 30 s (2 of 3); the build could \
                     not reach it (Could not resolve host: mirrors.fedoraproject.org)",
                );
                if kind == "offline" {
                    self.on_state(
                        &DevcontainerStateEvent::Failed {
                            message: "the build could not reach the network — Curl error \
                                      (6): Could not resolve host: mirrors.fedoraproject.org"
                                .into(),
                        },
                        false,
                    );
                }
            }
            "noconfig" => {
                self.activate(Step::Vm, None);
                self.activate(Step::Files, None);
                self.activate(Step::Place, None);
                self.on_state(&DevcontainerStateEvent::NoConfig, false);
                self.activate(Step::Build, Some("the safe-mode environment"));
            }
            // A rebuild beside the running container, a minute and a half
            // into a build that took four minutes and ten seconds the last
            // time; `beside-built` the image built and waiting for the
            // agent's turn to end; `beside-swap` the swap under way, the
            // state's own steps carrying on from there; `beside-failed`
            // the build failing, nothing running touched; `beside-offline`
            // the build losing the network, which is waited out, not failed.
            "beside" | "beside-built" | "beside-swap" | "beside-failed" | "beside-offline" => {
                use taste_core::event::{Change, ChangePhase};
                let change = |phase| Change {
                    from_baseline: false,
                    phase,
                };
                self.on_change(&change(ChangePhase::Building));
                self.expect_build(std::time::Duration::from_secs(250));
                self.since
                    .set(std::time::Instant::now().checked_sub(std::time::Duration::from_secs(95)));
                let steps = [
                    "STEP 1/9: FROM registry.fedoraproject.org/fedora:44",
                    "--> Using cache 4f1c2a9e0b7d",
                    "STEP 2/9: RUN dnf install -y gcc git",
                    "--> Using cache 81d0e6b3c2aa",
                    "STEP 3/9: RUN useradd -m dev",
                    "--> Using cache 0c9e4d1f7a62",
                    "STEP 4/9: RUN dnf install -y python3-pip nodejs",
                    "Installing: nodejs-22.11.0-1.fc44.x86_64",
                ];
                let rest = [
                    "STEP 5/9: COPY requirements.txt /tmp/",
                    "STEP 6/9: RUN pip install -r /tmp/requirements.txt",
                    "STEP 7/9: RUN npm install -g pnpm",
                    "STEP 8/9: USER dev",
                    "STEP 9/9: WORKDIR /workspaces/taste-ide",
                    "COMMIT taste-img-3f8a91c2",
                ];
                for line in steps {
                    self.on_build_line(line);
                }
                match kind {
                    "beside-offline" => {
                        let line = "Curl error (6): Could not resolve hostname for \
                                    https://mirrors.fedoraproject.org/metalink?repo=fedora-45";
                        self.on_build_line(&format!(">>> {line}"));
                        self.on_change(&change(ChangePhase::Offline { line: line.into() }));
                    }
                    "beside-failed" => {
                        self.on_build_line(
                            "Error: building at STEP \"RUN dnf install -y python3-pip nodejs\": \
                             while running runtime: exit status 1",
                        );
                        self.on_change(&change(ChangePhase::Failed {
                            reason: "podman build failed: exit status: 1 — Error: building at \
                                     STEP \"RUN dnf install -y python3-pip nodejs\": while \
                                     running runtime: exit status 1"
                                .into(),
                        }));
                    }
                    "beside-built" | "beside-swap" => {
                        for line in rest {
                            self.on_build_line(line);
                        }
                        self.on_build_line(
                            "built; waiting for the agent's turn to end before switching (at \
                             most 5 min)",
                        );
                        self.on_change(&change(ChangePhase::Built));
                        if kind == "beside-swap" {
                            self.on_state(&DevcontainerStateEvent::Building, false);
                            self.on_build_line(
                                "removing the previous container (taste-primary), if there is one",
                            );
                            self.on_state(&DevcontainerStateEvent::Starting, false);
                            self.on_build_line("running postCreateCommand: pnpm install");
                        }
                    }
                    _ => {}
                }
            }
            // A move getting ready while its environment runs on: the
            // guest image downloading, partway; `premove-failed` is that
            // download failing.
            "premove" | "premove-failed" => {
                let fetch = taste_core::GuestImageFetch {
                    release: "45.20261118.3.1".into(),
                    phase: taste_core::GuestImagePhase::Fetching,
                    done: 612 * 1024 * 1024,
                    total: 847 * 1024 * 1024,
                };
                self.on_move_fetch(&fetch);
                if kind == "premove-failed" {
                    self.on_move_failed(
                        "fetching the guest image the move needs: downloading \
                         fedora-coreos-45.20261118.3.1-qemu.x86_64.qcow2.xz: connection reset \
                         by peer",
                        15,
                    );
                }
            }
            // The guest image arriving inside the VM's bring-up, as the
            // first VM on a machine has it; `novm` is the same bring-up
            // failing once the image is in, as a host with VT-x off in its
            // firmware does; `verify` is the unpacked image's digest being
            // checked, partway.
            "image" | "novm" | "verify" => {
                self.activate(Step::Vm, Some("bringing up the workspace's VM"));
                let fetch = |phase, done: u64, total: u64| taste_core::GuestImageFetch {
                    release: "44.20260829.3.1".into(),
                    phase,
                    done: done * 1024 * 1024,
                    total: total * 1024 * 1024,
                };
                // Ten seconds after a reading 100 MiB back, for the rate
                // and so the time left.
                self.guest_read.replace(Some((
                    std::time::Instant::now()
                        .checked_sub(std::time::Duration::from_secs(10))
                        .unwrap_or_else(std::time::Instant::now),
                    fetch(taste_core::GuestImagePhase::Fetching, 512, 976),
                    0.0,
                )));
                self.on_guest_image(&fetch(taste_core::GuestImagePhase::Fetching, 612, 976));
                if kind == "verify" {
                    self.on_guest_image(&fetch(taste_core::GuestImagePhase::Verifying, 812, 2003));
                }
                if kind == "novm" {
                    self.on_guest_image(&fetch(taste_core::GuestImagePhase::Ready, 0, 0));
                    self.on_state(
                        &DevcontainerStateEvent::Failed {
                            message: "the VM taste-799fd7acd369bf5c-wm6k0x exists for this \
                                      workspace but could not be brought up \
                                      (taste-799fd7acd369bf5c-wm6k0x went down while coming up: \
                                      qemu-kvm: failed to initialize kvm: No such file or \
                                      directory)"
                                .into(),
                        },
                        false,
                    );
                }
            }
            // The checkout already in the VM, the folder's changes
            // following it in beside the container's start: the catch-up
            // partway, its ring and time left, under the image's build
            // (`catchup`), or still going once the environment is ready
            // (`catchup-ready`).
            "catchup" | "catchup-ready" => {
                self.activate(Step::Vm, None);
                self.activate(Step::Files, None);
                self.activate(
                    Step::Place,
                    Some("syncing: looking at Personal's working copy"),
                );
                self.on_progress(
                    taste_core::StartupStage::Place,
                    0.46,
                    "lib/tinyusb (12 of 26) · about 3 min left",
                );
                self.activate(Step::Build, None);
                // A minute and a half into the catch-up, so the shot shows
                // its clock beside the time left.
                self.beside_since
                    .set(std::time::Instant::now().checked_sub(std::time::Duration::from_secs(95)));
                for line in [
                    "STEP 1/6: FROM registry.fedoraproject.org/fedora:44",
                    "STEP 2/6: RUN dnf install -y gcc git cmake",
                ] {
                    self.on_build_line(line);
                }
                if kind == "catchup-ready" {
                    self.activate(Step::Start, None);
                    self.finish();
                }
            }
            "place" => {
                self.activate(Step::Vm, None);
                self.activate(Step::Files, None);
                self.activate(Step::Place, None);
                self.on_vm_line("[taste-ide] seeding the checkout: counting objects, done");
                // As the registry says a seed's progress
                // (`Event::StartupProgress`): git's percent as the ring,
                // and the time left once its pace is known.
                self.on_progress(
                    taste_core::StartupStage::Place,
                    0.45,
                    "seeding the checkout: sending objects, 45% (1364 of 3031), 40.20 MiB · \
                     about 50 s left",
                );
            }
            "ready" => {
                self.activate(Step::Vm, None);
                self.activate(Step::Files, None);
                self.activate(Step::Place, None);
                self.activate(Step::Build, None);
                self.activate(Step::Start, None);
                self.finish();
            }
            // The VM booting, twelve seconds into a boot that took 41 the
            // last time.
            _ => {
                self.activate(Step::Vm, Some("bringing up the workspace's VM"));
                self.expect_boot(std::time::Duration::from_secs(41));
                self.since
                    .set(std::time::Instant::now().checked_sub(std::time::Duration::from_secs(12)));
            }
        }
    }
}

/// The row a stage of the registry's names.
fn step_of_stage(stage: taste_core::StartupStage) -> Step {
    use taste_core::StartupStage as S;
    match stage {
        S::Sweep => Step::Sweep,
        S::GuestImage => Step::GuestImage,
        S::Vm => Step::Vm,
        S::ServiceImage => Step::ServiceImage,
        S::Files => Step::Files,
        S::Place => Step::Place,
    }
}

/// `STEP 3/9: RUN …`, as podman prints an image build's steps, read as
/// (3, 9); anything else is not a step.
#[cfg(test)]
fn build_step(line: &str) -> Option<(u32, u32)> {
    build_step_words(line).map(|(n, of, _)| (n, of))
}

/// [`build_step`] with the step's own words — what follows the colon.
fn build_step_words(line: &str) -> Option<(u32, u32, &str)> {
    let rest = line.strip_prefix("STEP ")?;
    let (n, after) = rest.split_once('/')?;
    let digits = after
        .char_indices()
        .take_while(|(_, c)| c.is_ascii_digit())
        .map(|(i, c)| i + c.len_utf8())
        .last()
        .unwrap_or(0);
    let words = after[digits..].trim_start_matches(':').trim();
    Some((n.trim().parse().ok()?, after[..digits].parse().ok()?, words))
}

/// A guest image reading as a step's detail: what is under way, and how
/// far, where it has a measure.
fn fetch_detail(fetch: &taste_core::GuestImageFetch) -> String {
    use taste_core::GuestImagePhase as P;
    let mib = |bytes: u64| bytes / (1024 * 1024);
    let doing = match fetch.phase {
        P::Fetching => "downloading",
        P::Decompressing => "unpacking",
        P::Preparing => "preparing the base VMs boot from",
        _ => "verifying",
    };
    if fetch.total > 0 {
        format!("{doing} · {} of {} MiB", mib(fetch.done), mib(fetch.total))
    } else {
        doing.to_string()
    }
}

/// A duration as a conclusion says it: `41 s`, `3 min 2 s`.
fn duration_words(took: std::time::Duration) -> String {
    let secs = took.as_secs().max(1);
    match (secs / 60, secs % 60) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s} s"),
    }
}

/// Programs a line can begin with, spelled as their own names are: never
/// capitalised at the start of a step's detail.
const LOWERCASE_NAMES: &[&str] = &[
    "sshd",
    "ssh",
    "podman",
    "git",
    "dnf",
    "microdnf",
    "rpm",
    "crun",
    "conmon",
    "qemu",
    "qemu-kvm",
    "systemd",
    "systemd-vmspawn",
    "systemd-run",
    "systemctl",
    "machinectl",
    "passt",
    "pasta",
    "npm",
    "npx",
    "node",
    "cargo",
    "rustc",
    "go",
    "task",
    "just",
    "make",
    "pip",
    "curl",
    "zincati",
    "ignition",
    "rpm-ostree",
    "qemu-img",
];

/// A step's detail as a sentence: its first letter up, unless the first
/// word is a program's name, which keeps its own spelling. Every detail
/// goes through this — substeps, a failure's reason, and the IDE's own
/// words alike — because they arrive as log lines and error chains, which
/// begin in lowercase.
/// When a VM is stopped for the room, as a row says it.
fn in_words(secs: u64) -> String {
    match secs {
        0 => "now".to_string(),
        1..=59 => "in under a minute".to_string(),
        _ => {
            let minutes = secs.div_ceil(60);
            format!("in {minutes} minute{}", if minutes == 1 { "" } else { "s" })
        }
    }
}

/// A room row's line: what the VM commits, who holds it, what is at work
/// in it, and when it is stopped for the room.
fn room_words(vm: &taste_core::RoomVm) -> String {
    use taste_core::RoomHolder;
    let mut words = Vec::new();
    if let Some(mib) = vm.memory_mib {
        words.push(format!("{:.1} GiB", mib as f64 / 1024.0));
    }
    let closed = vm.closed_secs.map(|secs| match secs / 60 {
        0 => "window closed just now".to_string(),
        1 => "window closed a minute ago".to_string(),
        minutes => format!("window closed {minutes} minutes ago"),
    });
    match vm.holder {
        RoomHolder::Window => words.push("open in another window".to_string()),
        RoomHolder::Keeper => {
            words.extend(closed);
            words.push("a keeper serving its agents".to_string());
        }
        RoomHolder::Nobody => words.push(closed.unwrap_or_else(|| "no window open".to_string())),
    }
    words.push(
        vm.working
            .clone()
            .unwrap_or_else(|| "nothing at work in it".to_string()),
    );
    match vm.stops_in_secs {
        Some(0) => words.push("being stopped".to_string()),
        Some(secs) => words.push(format!("stopped {}", in_words(secs))),
        None => {}
    }
    let line = words.join(" · ");
    match &vm.refused {
        Some(why) => format!("Not stopped: {why} · {line}"),
        None => sentence_case(&line),
    }
}

fn sentence_case(text: &str) -> String {
    let first_word = text
        .split(|c: char| c.is_whitespace() || c == ':' || c == ';' || c == ',')
        .next()
        .unwrap_or("");
    let mut chars = text.chars();
    // A path keeps its own spelling too: "lib/tinyusb (12 of 26)".
    match chars.next() {
        Some(c) if !LOWERCASE_NAMES.contains(&first_word) && !first_word.contains('/') => {
            c.to_uppercase().collect::<String>() + chars.as_str()
        }
        _ => text.to_string(),
    }
}

/// A substep as one short line: the first line, its first letter up,
/// cut with an ellipsis where a log line runs on.
fn substep_words(text: &str) -> String {
    // One space between words: podman prints a continued RUN as one line
    // with the Containerfile's indentation still in it, which read as
    // gaps down the middle of the step ("install        golang").
    let first = text
        .lines()
        .next()
        .unwrap_or(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    // A sentence starts with a capital; a program's name keeps its own
    // spelling. The VM's lines begin with the programs they are about, and
    // capitalising them wrote "Sshd answers" and "Podman in the guest
    // answers" (David, 2026-09-23: "It should just be sshd, not Sshd").
    let mut out = sentence_case(&first);
    if out.chars().count() > 96 {
        out = out.chars().take(95).collect::<String>() + "…";
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_detail_is_a_sentence_unless_it_opens_on_a_program() {
        assert_eq!(
            super::sentence_case("could not provision a VM"),
            "Could not provision a VM"
        );
        assert_eq!(
            super::sentence_case("fetched and verified"),
            "Fetched and verified"
        );
        assert_eq!(
            super::sentence_case("systemd: unit failed"),
            "systemd: unit failed"
        );
        assert_eq!(
            super::sentence_case("machinectl poweroff: Failed"),
            "machinectl poweroff: Failed"
        );
        assert_eq!(
            super::sentence_case("systemd-run: unit exists"),
            "systemd-run: unit exists"
        );
        assert_eq!(super::sentence_case(""), "");
    }

    #[test]
    fn a_continued_run_reads_as_one_spaced_line() {
        assert_eq!(
            substep_words("RUN dnf -y install        golang go-task just      nodejs"),
            "RUN dnf -y install golang go-task just nodejs"
        );
    }

    /// A step said late — after a later one has begun — is not lit again:
    /// the files service's image announced once its connection had begun
    /// spun above the finished step (2026-10-05).
    #[test]
    fn a_step_announced_late_does_not_light_again() {
        crate::gtk_test::on_gtk_thread("startup steps: no display — skipped", || {
            let page = super::StartupPage::new();
            let preparing = |what: &str| taste_core::event::DevcontainerStateEvent::Preparing {
                what: what.into(),
            };
            page.on_state(&preparing("connecting the files service"), false);
            page.on_state(&preparing("placing the checkout in the VM"), false);
            page.on_state(
                &preparing("building the files service image (once per VM)"),
                false,
            );
            assert_eq!(page.row(Step::ServiceImage).status.get(), Status::Done);
            assert_eq!(page.row(Step::Files).status.get(), Status::Done);
            assert_eq!(page.row(Step::Place).status.get(), Status::Active);
        });
    }

    /// The checkout's catch-up runs on beside the build: a later step
    /// does not check it off, nor does the environment being ready, and a
    /// failure of the build is the build's; its own conclusion ends it.
    #[test]
    fn a_step_with_progress_runs_beside_the_rest() {
        crate::gtk_test::on_gtk_thread("startup beside: no display — skipped", || {
            let page = super::StartupPage::new();
            let preparing = |what: &str| taste_core::event::DevcontainerStateEvent::Preparing {
                what: what.into(),
            };
            page.on_state(&preparing("placing the checkout in the VM"), false);
            page.on_progress(taste_core::StartupStage::Place, 0.3, "lib/a (2 of 9)");
            page.on_state(&taste_core::event::DevcontainerStateEvent::Building, false);
            assert_eq!(page.row(Step::Place).status.get(), Status::Active);
            assert_eq!(page.row(Step::Build).status.get(), Status::Active);
            assert_eq!(page.row(Step::Place).detail.label(), "lib/a (2 of 9)");
            page.on_state(
                &taste_core::event::DevcontainerStateEvent::Running {
                    container_id: "c".into(),
                    change: None,
                },
                false,
            );
            assert_eq!(page.row(Step::Place).status.get(), Status::Active);
            assert!(page.beside_running());
            page.on_concluded(
                taste_core::StartupStage::Place,
                "Already in the VM, on main, in step with the folder.",
            );
            assert_eq!(page.row(Step::Place).status.get(), Status::Done);
            assert!(!page.beside_running());

            let page = super::StartupPage::new();
            page.on_state(&preparing("placing the checkout in the VM"), false);
            page.on_progress(taste_core::StartupStage::Place, 0.3, "lib/a (2 of 9)");
            page.on_state(&taste_core::event::DevcontainerStateEvent::Building, false);
            page.on_state(
                &taste_core::event::DevcontainerStateEvent::Failed {
                    message: "podman build: exit 1".into(),
                },
                false,
            );
            assert_eq!(page.row(Step::Build).status.get(), Status::Failed);
            assert_eq!(page.row(Step::Place).status.get(), Status::Active);
        });
    }

    /// A room row says when its VM is stopped, that it is being stopped,
    /// and, after a stop that did not happen, why.
    #[test]
    fn a_room_row_says_when_and_why_not() {
        assert_eq!(super::in_words(0), "now");
        assert_eq!(super::in_words(45), "in under a minute");
        assert_eq!(super::in_words(60), "in 1 minute");
        assert_eq!(super::in_words(536), "in 9 minutes");
        let mut vm = taste_core::RoomVm {
            domain: "taste-0-remise".into(),
            folder: "/p/remise".into(),
            project: "remise".into(),
            memory_mib: Some(10_650),
            holder: taste_core::RoomHolder::Keeper,
            working: None,
            closed_secs: Some(150),
            stops_in_secs: Some(450),
            refused: None,
        };
        assert_eq!(
            super::room_words(&vm),
            "10.4 GiB · window closed 2 minutes ago · a keeper serving its agents · \
             nothing at work in it · stopped in 8 minutes"
        );
        vm.stops_in_secs = Some(0);
        assert!(super::room_words(&vm).ends_with("· being stopped"));
        vm.refused = Some("remise is open in an IDE, which stops its VM itself".into());
        assert!(super::room_words(&vm)
            .starts_with("Not stopped: remise is open in an IDE, which stops its VM itself · "));
        vm.holder = taste_core::RoomHolder::Window;
        vm.refused = None;
        vm.stops_in_secs = None;
        assert_eq!(
            super::room_words(&vm),
            "10.4 GiB · open in another window · nothing at work in it"
        );
    }

    /// A Compose project starts and stops several containers, and the
    /// rows that name the container say so; every other row reads the
    /// same either way.
    #[test]
    fn the_container_rows_are_plural_for_a_compose_project() {
        assert_eq!(Step::Start.title(1), "Start container");
        assert_eq!(Step::Start.title(3), "Start containers");
        assert_eq!(Step::Leave.title(1), "Stop container and save work");
        assert_eq!(Step::Leave.title(2), "Stop containers and save work");
        for step in Step::ALL {
            if !matches!(step, Step::Start | Step::Leave) {
                assert_eq!(step.title(1), step.title(3), "{step:?}");
            }
        }
    }

    #[test]
    fn preparing_words_name_their_step_and_build_lines_their_number() {
        assert_eq!(
            Step::for_preparing("stopping other projects' VMs that no window owns"),
            Step::Sweep
        );
        assert_eq!(
            Step::for_preparing("building the files service image (once per VM)"),
            Step::ServiceImage
        );
        assert_eq!(
            Step::for_preparing("connecting the files service"),
            Step::Files
        );
        assert_eq!(
            Step::for_preparing("placing the checkout in the VM"),
            Step::Place
        );
        assert_eq!(
            Step::for_preparing("bringing up the workspace's VM"),
            Step::Vm
        );
        assert_eq!(build_step("STEP 3/9: RUN dnf install -y gcc"), Some((3, 9)));
        assert_eq!(build_step("Successfully tagged"), None);
        assert_eq!(
            build_step_words("STEP 3/9: RUN dnf install -y gcc"),
            Some((3, 9, "RUN dnf install -y gcc"))
        );
        assert_eq!(
            substep_words("waiting for the guest's sshd over vsock CID 2271560481"),
            "Waiting for the guest's sshd over vsock CID 2271560481"
        );
        assert_eq!(
            substep_words("sshd answers; forwarding the guest's podman socket"),
            "sshd answers; forwarding the guest's podman socket"
        );
        assert_eq!(
            substep_words("podman in the guest answers; the VM is ready"),
            "podman in the guest answers; the VM is ready"
        );
        assert!(Step::Sweep < Step::Vm && Step::Vm < Step::Build && Step::Build < Step::Ready);
    }
}
