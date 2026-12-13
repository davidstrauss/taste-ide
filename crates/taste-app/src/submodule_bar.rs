//! The file tree's banner for the folder's submodules that are not yet the
//! commit the project records, with the one button that sets them up
//! (`taste_git::submodule_setup`): cloned, fetched, or moved forward, in
//! the folder with the user's keys, after which the sync gives them to
//! Personal (David, 2026-10-13: "I'd prefer a banner with a one-click fix if
//! any submodules need initialization or fix-up").
//!
//! Drawn as every bar over a pane is (`.changed-bar`), in the warning colour:
//! the sentence at the start, wrapping, and the answer at the end. Its
//! edges are the tree's own column (`CHROME_INSET`), so the glyph stands
//! over the project folder's.
//!
//! While the setup runs the sentence says where it is ("Setting up 3 of 16:
//! ext/lib") and a second, dim line under it says what git last reported
//! for that step ("Receiving objects: 42% (1234/2938), 3.1 MiB | 2.2
//! MiB/s"), both on one line each so the bar keeps its height from one
//! update to the next. A button beside Set Up opens the Git log, which
//! tails the whole of it (David, 2026-12-13: "This should show progress,
//! even open (or have a button to open) logs tailing the process").

use std::cell::Cell;

use gtk::prelude::*;
use taste_git::submodule_setup::{SubmoduleNeed, SubmoduleSetup};

pub struct SubmoduleBar {
    pub widget: gtk::Revealer,
    title: gtk::Label,
    /// What git last said, under the sentence while a setup runs.
    line: gtk::Label,
    pub button: gtk::Button,
    /// Opens the Git log.
    pub log_button: gtk::Button,
    /// A setup is running, and the sentence is its progress rather than
    /// the snapshot's.
    running: Cell<bool>,
}

/// Where a setup is: which step of how many, and what it is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    /// The pass: 0 for the first, which counts every submodule that needed
    /// setting up; later ones are the moving forward that a clone or a
    /// fetch left to do.
    pub round: usize,
    /// This step, from 1.
    pub step: usize,
    /// The steps in this pass.
    pub total: usize,
    pub path: String,
}

impl SubmoduleBar {
    pub fn new(inset: i32, button: gtk::Button) -> Self {
        let glyph = gtk::Image::from_icon_name("dialog-warning-symbolic");
        glyph.add_css_class("warning");
        // On the sentence's first line, whatever it wraps to: the glyph is
        // 16 and the line 18, measured (`first_line` in a probe's dump).
        glyph.set_valign(gtk::Align::Start);
        glyph.set_margin_top(1);
        let title = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .build();
        // One line, cut with an ellipsis: a clone's progress is a line git
        // rewrites a few times a second, and a bar that wrapped it would
        // change height with it.
        let line = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .single_line_mode(true)
            .visible(false)
            .css_classes(["dim-label", "caption"])
            .build();
        // The log tab's own glyph, which says "a log" wherever it is seen;
        // the Git row's transfer arrows beside a setup read as a second
        // sync button.
        let log_button = gtk::Button::from_icon_name(crate::logview::LOG_ICON);
        log_button.add_css_class("flat");
        log_button.set_valign(gtk::Align::Center);
        log_button.set_tooltip_text(Some(
            "Show the Git log: what git says while it sets these up",
        ));
        button.add_css_class("suggested-action");
        button.remove_css_class("flat");
        button.set_valign(gtk::Align::Center);
        button.set_margin_end(inset);
        button.set_tooltip_text(Some(
            "Clone, fetch, or move each one to the commit this project records, in this \
             folder with your keys; the checkout in the VM then gets them",
        ));
        // The glyph and the sentence together, centred against the button:
        // the glyph then stands on the first line at one line or two. The
        // gap is the project folder's row's, so the sentence starts where
        // its name does.
        let said = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        said.set_valign(gtk::Align::Center);
        said.set_hexpand(true);
        said.set_margin_start(inset);
        let words = gtk::Box::new(gtk::Orientation::Vertical, 0);
        words.set_hexpand(true);
        // Shrinkable, so a long path or a long progress line ellipsizes
        // against the buttons rather than pushing them out of the column.
        words.set_size_request(0, -1);
        words.append(&title);
        words.append(&line);
        said.append(&glyph);
        said.append(&words);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.add_css_class("changed-bar");
        row.add_css_class("submodule-setup");
        row.append(&said);
        row.append(&log_button);
        row.append(&button);
        let widget = gtk::Revealer::builder()
            .child(&row)
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .reveal_child(false)
            .build();
        Self {
            widget,
            title,
            line,
            button,
            log_button,
            running: Cell::new(false),
        }
    }

    /// Show the bar for `setups`, or put it away when there are none — unless
    /// a setup is running, which keeps it where it is until it ends, and
    /// keeps its own sentence: the files a clone writes move the status as
    /// it goes, and each refresh would otherwise put the count back.
    pub fn show(&self, setups: &[SubmoduleSetup], busy: bool) {
        if !setups.is_empty() && !self.running.get() {
            self.title.set_label(&sentence(setups));
            self.title.set_tooltip_text(Some(&details(setups)));
        }
        self.widget.set_reveal_child(busy || !setups.is_empty());
    }

    /// A setup begins: the sentence on one line, and the line under it.
    pub fn begin(&self) {
        self.running.set(true);
        self.title.set_wrap(false);
        self.title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        self.title.set_tooltip_text(None);
        self.line.set_visible(true);
        self.set_line("Waiting for git…");
    }

    /// The step the setup is on.
    pub fn set_step(&self, progress: &Progress) {
        self.title.set_label(&progress_sentence(progress));
        self.set_line("Waiting for git…");
    }

    /// What git last said for this step. Not set when it says what is
    /// already there, so a redraw of the same words costs nothing.
    pub fn set_line(&self, text: &str) {
        if self.line.label() != text {
            self.line.set_label(text);
            self.line.set_tooltip_text(Some(text));
        }
    }

    /// The setup is over: the bar says what the snapshot says again.
    pub fn end(&self, setups: &[SubmoduleSetup]) {
        self.running.set(false);
        self.title.set_ellipsize(gtk::pango::EllipsizeMode::None);
        self.title.set_wrap(true);
        self.line.set_visible(false);
        self.line.set_label("");
        self.show(setups, false);
    }
}

/// What the bar says while a setup runs: the step of the first pass out of
/// every submodule that needed one, and the passes after it as what they
/// are — the moving forward that a clone or a fetch left to do — counted
/// among their own, since the first pass's total is not theirs.
pub fn progress_sentence(progress: &Progress) -> String {
    let Progress {
        round,
        step,
        total,
        path,
    } = progress;
    if *round == 0 {
        format!("Setting up {step} of {total}: {path}")
    } else {
        format!("Moving forward {step} of {total}: {path}")
    }
}

/// What the bar says.
pub fn sentence(setups: &[SubmoduleSetup]) -> String {
    match setups {
        [one] => {
            let name = one.path.display();
            match one.need {
                SubmoduleNeed::Clone => format!("The submodule {name} isn't cloned in this folder"),
                SubmoduleNeed::Fetch => {
                    format!("The submodule {name} doesn't have the commit this project records")
                }
                SubmoduleNeed::Advance => {
                    format!("The submodule {name} is behind the commit this project records")
                }
            }
        }
        many => format!("{} submodules aren't set up in this folder", many.len()),
    }
}

/// Each one and what it needs, a line apiece: the bar's tooltip.
pub fn details(setups: &[SubmoduleSetup]) -> String {
    setups
        .iter()
        .map(|setup| {
            let need = match setup.need {
                SubmoduleNeed::Clone => "not cloned",
                SubmoduleNeed::Fetch => "missing the commit this project records",
                SubmoduleNeed::Advance => "behind the commit this project records",
            };
            format!("{}: {need}", setup.path.display())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// TASTE_PROBE_CHECK only: `TASTE_PROBE_SUBMODULES=tpl:clone,ext/lib:behind`
/// poses those submodules as needing setup (`clone`, `fetch`, or `behind`),
/// since the folder a probe opens has none.
pub fn posed_for_probe() -> Option<Vec<SubmoduleSetup>> {
    std::env::var_os("TASTE_PROBE_CHECK")?;
    let posed = std::env::var("TASTE_PROBE_SUBMODULES").ok()?;
    Some(
        posed
            .split(',')
            .filter_map(|item| {
                let (path, need) = item.split_once(':')?;
                let need = match need {
                    "clone" => SubmoduleNeed::Clone,
                    "fetch" => SubmoduleNeed::Fetch,
                    "behind" => SubmoduleNeed::Advance,
                    _ => return None,
                };
                Some(SubmoduleSetup {
                    path: path.into(),
                    need,
                    pin: taste_git::Oid::ZERO_SHA1,
                    url: None,
                })
            })
            .collect(),
    )
}

/// TASTE_PROBE_CHECK only:
/// `TASTE_PROBE_SUBMODULE_PROGRESS="3/16:ext/lib:Receiving objects:  42%
/// (1234/2938), 3.1 MiB | 2.2 MiB/s"` poses the banner as a setup running
/// is drawn, at step 3 of 16 on `ext/lib` with git's last line under it
/// (everything after the second colon, which may hold colons of its own);
/// a leading `again:` poses a later pass. The pose is of the bar alone and
/// runs nothing.
pub fn posed_progress_for_probe() -> Option<(Progress, String)> {
    std::env::var_os("TASTE_PROBE_CHECK")?;
    let posed = std::env::var("TASTE_PROBE_SUBMODULE_PROGRESS").ok()?;
    let (posed, round) = match posed.strip_prefix("again:") {
        Some(rest) => (rest.to_string(), 1),
        None => (posed, 0),
    };
    let mut parts = posed.splitn(3, ':');
    let (step, total) = parts.next()?.split_once('/')?;
    let path = parts.next()?;
    let line = parts.next().unwrap_or_default();
    Some((
        Progress {
            round,
            step: step.trim().parse().ok()?,
            total: total.trim().parse().ok()?,
            path: path.to_string(),
        },
        line.to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(path: &str, need: SubmoduleNeed) -> SubmoduleSetup {
        SubmoduleSetup {
            path: path.into(),
            need,
            pin: taste_git::Oid::ZERO_SHA1,
            url: None,
        }
    }

    #[test]
    fn one_submodule_is_named_with_its_need_and_several_are_counted() {
        assert_eq!(
            sentence(&[setup("amutable-typst-template", SubmoduleNeed::Clone)]),
            "The submodule amutable-typst-template isn't cloned in this folder"
        );
        let two = [
            setup("tpl", SubmoduleNeed::Clone),
            setup("ext/lib", SubmoduleNeed::Advance),
        ];
        assert_eq!(sentence(&two), "2 submodules aren't set up in this folder");
        assert_eq!(
            details(&two),
            "tpl: not cloned\next/lib: behind the commit this project records"
        );
    }

    #[test]
    fn the_progress_sentence_counts_the_first_pass_and_names_the_later_ones() {
        let first = Progress {
            round: 0,
            step: 3,
            total: 16,
            path: "ext/lib".into(),
        };
        assert_eq!(progress_sentence(&first), "Setting up 3 of 16: ext/lib");
        let later = Progress {
            round: 1,
            step: 1,
            total: 2,
            path: "tpl".into(),
        };
        assert_eq!(progress_sentence(&later), "Moving forward 1 of 2: tpl");
    }
}
