//! The window, closing: what is left to do before it can go, over the
//! whole window (David, 2026-10-03: "On close, I'd like the current
//! sync/cloud status to take over the entire window to show remaining
//! work before shutdown").
//!
//! A close is not instant: the tabs and chats are saved, the VMs are left
//! to finish their work and stop by themselves, Personal's uncommitted
//! work is snapshotted, and
//! the folder is brought up to date with it — bounded, so a VM that does
//! not answer cannot hold the window open (`window.rs`). That used to
//! happen behind a window that simply did not close for a while. Now the
//! window's content gives way to this page: the steps as a checklist, in
//! the startup page's own rows (`startup::StepRow`), so a window's start
//! and its end read as one kind of page; and under them the title bar's
//! cloud popover itself, moved here rather than copied (`SyncStatus::
//! take_over`), so the transfer under way, its bar, and the connection are
//! the same widgets the user has been reading all along.
//!
//! "Close Now" is there because the wait is the IDE's, not the user's:
//! what it skips stays safe in Personal's checkout, and the folder catches
//! up at the next launch.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;

use crate::startup::{Status, StepRow};

/// What a close does, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The open tabs and the chats, written to the workspace's state.
    Save,
    /// The workspace's VMs left to their guests, which stop once the IDE
    /// has been gone a while, with a watcher for the marked ones.
    StopVms,
    /// A move to another VM under way, let finish: cut off, it carries on
    /// at the next launch, but its environment is down until then.
    Move,
    /// Personal's uncommitted work kept as a snapshot.
    Snapshot,
    /// The folder brought up to date with Personal.
    Sync,
    /// Every other environment that is up brings its work here: its
    /// commits into its peer, its uncommitted work as a snapshot
    /// (`EnvironmentRegistry::bring_home_for_close`). Before anything that
    /// hands the environments over for the IDE's absence, so what the user
    /// has seen is here first.
    Environments,
    /// The agents handed to the keeper, which serves them while no window
    /// is open (`taste_serve::keeper`): the messages waiting behind their
    /// turns given to their hosts, the folder's lock let go, and the
    /// keeper waited for until it says it is serving.
    Handover,
    /// The VMs looked at, and each whose work is all on this machine
    /// recorded as synced at IDE exit (`taste_devcontainer::disposable`).
    Mark,
}

impl Step {
    pub const ALL: [Step; 8] = [
        Step::Save,
        Step::StopVms,
        Step::Move,
        Step::Snapshot,
        Step::Sync,
        Step::Environments,
        Step::Handover,
        Step::Mark,
    ];

    fn title(self) -> &'static str {
        match self {
            Step::Save => "Save your tabs and chats",
            Step::StopVms => "Leave the VMs to finish their work",
            Step::Move => "Finish moving to the new VM",
            Step::Snapshot => "Keep Personal's uncommitted work",
            Step::Sync => "Bring your folder up to date",
            Step::Environments => "Bring the environments' work here",
            Step::Handover => "Keep the agents working without the window",
            Step::Mark => "Record which VMs are synced at exit",
        }
    }
}

pub struct ClosingPage {
    pub widget: gtk::Widget,
    rows: Vec<(Step, StepRow)>,
    close_now: gtk::Button,
    on_close_now: RefCell<Option<Rc<dyn Fn()>>>,
}

impl ClosingPage {
    /// The page, around `status` — the cloud popover's content, taken
    /// over. `mirrored` is whether the folder mirrors a checkout in a VM;
    /// when it does not, there is nothing to snapshot or bring over, and
    /// those steps are not listed. `moving` is whether an environment is
    /// moving to another VM; when none is, that step is not listed.
    /// `environments` is whether any environment besides Personal is up;
    /// when none is, there is nothing of theirs to bring here.
    pub fn new(status: &gtk::Widget, mirrored: bool, moving: bool, environments: bool) -> Rc<Self> {
        let icon = gtk::Image::builder()
            .icon_name("taste-cloud-symbolic")
            .pixel_size(48)
            .css_classes(["dim-label"])
            .build();
        let heading = gtk::Label::builder()
            .label("Finishing before closing")
            .css_classes(["title-2"])
            .build();
        let lede = gtk::Label::builder()
            .label("Your work is put where it belongs first. The window closes when it is done.")
            .css_classes(["dim-label"])
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();

        let steps = gtk::Box::new(gtk::Orientation::Vertical, 12);
        let rows: Vec<(Step, StepRow)> = Step::ALL
            .into_iter()
            .filter(|step| {
                mirrored
                    || matches!(
                        step,
                        Step::Save | Step::StopVms | Step::Move | Step::Environments
                    )
            })
            .filter(|step| moving || *step != Step::Move)
            .filter(|step| environments || *step != Step::Environments)
            .map(|step| {
                let row = StepRow::titled(step.title());
                steps.append(&row.row);
                (step, row)
            })
            .collect();

        let close_now = gtk::Button::builder()
            .label("Close Now")
            .css_classes(["pill"])
            .halign(gtk::Align::Center)
            .tooltip_text(
                "Close without waiting: nothing is lost, since your work stays in Personal's \
                 checkout, and your folder catches up the next time this project opens",
            )
            .build();

        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(24)
            .margin_top(48)
            .margin_bottom(48)
            .margin_start(16)
            .margin_end(16)
            .halign(gtk::Align::Center)
            .width_request(360)
            .build();
        let top = gtk::Box::new(gtk::Orientation::Vertical, 12);
        top.append(&icon);
        top.append(&heading);
        top.append(&lede);
        column.append(&top);
        column.append(&steps);
        column.append(&close_now);
        column.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        column.append(status);
        let clamp = adw::Clamp::builder()
            .maximum_size(420)
            .child(&column)
            .build();
        let scroller = gtk::ScrolledWindow::builder()
            .child(&clamp)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build();
        // The window keeps its title bar, and with it its controls: the
        // page is the window's content, not a replacement for the window.
        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.set_content(Some(&scroller));
        // A probe target of its own: `window.closing`.
        view.set_widget_name("closing");
        view.add_css_class("background");
        // Focus on the one thing the page offers, so Enter closes now and
        // no label of what was taken over is left selected by GTK's
        // first-focus.
        let focus = close_now.clone();
        view.connect_map(move |_| {
            focus.grab_focus();
        });

        let page = Rc::new(Self {
            widget: view.upcast(),
            rows,
            close_now,
            on_close_now: RefCell::new(None),
        });
        let weak = Rc::downgrade(&page);
        page.close_now.connect_clicked(move |button| {
            button.set_sensitive(false);
            let Some(page) = weak.upgrade() else { return };
            let hook = page.on_close_now.borrow().clone();
            if let Some(hook) = hook {
                hook();
            }
        });
        page
    }

    pub fn set_on_close_now(&self, hook: impl Fn() + 'static) {
        *self.on_close_now.borrow_mut() = Some(Rc::new(hook));
    }

    fn row(&self, step: Step) -> Option<&StepRow> {
        self.rows
            .iter()
            .find(|(s, _)| *s == step)
            .map(|(_, row)| row)
    }

    /// `step` is under way, doing `what` if it says.
    pub fn begin(&self, step: Step, what: Option<&str>) {
        if let Some(row) = self.row(step) {
            row.set(Status::Active, what);
        }
    }

    /// `step` is done, and came to `conclusion`.
    pub fn finish(&self, step: Step, conclusion: &str) {
        if let Some(row) = self.row(step) {
            row.conclude(conclusion);
        }
    }

    /// `step` did not finish, for `why`; the close goes on regardless.
    pub fn fail(&self, step: Step, why: &str) {
        if let Some(row) = self.row(step) {
            row.set(Status::Failed, Some(why));
        }
    }
}

/// What bringing the environments' work here came to, as the step's line,
/// and whether it is a failure: how many came, and each that did not, by
/// name and why — what it holds stays in its checkout, and comes when the
/// project next opens.
pub fn environments_summary(
    came: &[(taste_core::EnvironmentId, Result<(), String>)],
) -> (String, bool) {
    let failed: Vec<String> = came
        .iter()
        .filter_map(|(id, result)| result.as_ref().err().map(|why| format!("{id}: {why}")))
        .collect();
    if failed.is_empty() {
        return (
            match came.len() {
                1 => "1 environment's work is here: its commits, and its uncommitted work as a \
                      snapshot"
                    .to_string(),
                n => format!(
                    "{n} environments' work is here: their commits, and their uncommitted work \
                     as snapshots"
                ),
            },
            false,
        );
    }
    (
        format!(
            "{} of {} brought here; not {} — what is not here stays in its checkout",
            came.len() - failed.len(),
            came.len(),
            failed.join("; ")
        ),
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::Step;

    /// The environments' work is brought here after Personal's, and before
    /// the VMs are recorded as synced — which looks at what is in their
    /// peers — and before anything after that hands them over.
    #[test]
    fn the_environments_come_home_after_personal_and_before_the_record() {
        let at = |step: Step| Step::ALL.iter().position(|s| *s == step).unwrap();
        assert!(at(Step::Sync) < at(Step::Environments));
        assert!(at(Step::Environments) < at(Step::Handover));
        assert!(at(Step::Handover) < at(Step::Mark));
        assert_eq!(Step::ALL.last(), Some(&Step::Mark));
    }

    /// Its line names how many came, and each that did not with why.
    #[test]
    fn the_environments_line_names_each_that_did_not_come() {
        let id = |slug: &str| taste_core::EnvironmentId::parse(slug).unwrap();
        let (line, failed) = super::environments_summary(&[(id("i-0001"), Ok(()))]);
        assert!(!failed);
        assert_eq!(
            line,
            "1 environment's work is here: its commits, and its uncommitted work as a snapshot"
        );
        let (line, failed) = super::environments_summary(&[
            (id("i-0001"), Ok(())),
            (id("i-0002"), Err("did not answer in 20 s".into())),
        ]);
        assert!(failed);
        assert!(line.starts_with("1 of 2 brought here"), "{line}");
        assert!(line.contains("i-0002: did not answer in 20 s"), "{line}");
    }

    #[test]
    fn steps_are_named_as_acts_and_in_order() {
        assert_eq!(Step::ALL[0], Step::Save);
        assert_eq!(Step::ALL[4], Step::Sync);
        // A move finishes before Personal is snapshotted: mid-move, there
        // is no one checkout to snapshot.
        assert!(
            Step::ALL.iter().position(|s| *s == Step::Move)
                < Step::ALL.iter().position(|s| *s == Step::Snapshot)
        );
        for step in Step::ALL {
            let title = step.title();
            assert!(title.chars().next().unwrap().is_uppercase(), "{title}");
            assert!(!title.ends_with('.'), "{title}");
        }
    }
}
