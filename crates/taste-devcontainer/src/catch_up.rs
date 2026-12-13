//! Personal's checkout catching up with the folder at a launch, while the
//! container and the agent start beside it.
//!
//! A checkout already in the VM is brought in step with the folder by one
//! pass (`crate::peer::sync_primary_peer`), and on a project of many
//! submodules that pass is minutes: one of 26 submodules and 107k files
//! took twenty (2026-12-13). The agent used to wait it out. It no longer
//! does (David, 2026-12-13: "Move up starting Claude Code, but let it know
//! if the sync is incomplete on its side (i.e., stuff on the host it can't
//! see yet) -- and let it know when done. I believe the other direction is
//! irrelevant to it"), so what it is told comes from here: which of the
//! folder's repositories the pass has landed in the checkout — the
//! project's own first, then each submodule in the order the pass takes
//! them — and so which are still on their way. The pass's own state, not
//! the transfer marks (`crate::transfers`): while a submodule is cloned
//! those fill with the clone's own writes, which go nowhere, and a list of
//! them would name files that are not pending at all.
//!
//! The same reading draws the startup page's ring and time left. A
//! repository costs its files and a fixed share besides
//! ([`REPOSITORY_FILES`]); the rate is what the landed ones took, and the
//! one under way is credited with the time it has been at it, held short of
//! its whole share, so the ring moves between landings without ever saying
//! one is done before the pass does.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A repository's fixed share of a pass, in tracked files' worth: what a
/// pass costs a repository before any file is compared — a fetch, the
/// snapshot in the VM, the status walks. On 2026-12-13's pass a nine-file
/// submodule took 14.7 s and the largest about 430 s for tens of thousands
/// of files, which puts the fixed share near a thousand files.
const REPOSITORY_FILES: f64 = 1000.0;

/// How long the pass must have run, and landed something, before a time
/// left is said: one small repository's pace is not a rate.
const RATE_AFTER: Duration = Duration::from_secs(5);

/// One of the folder's repositories, as the pass takes them.
#[derive(Debug, Clone)]
pub struct Repo {
    /// Its path in the folder; empty for the project itself.
    pub path: PathBuf,
    /// Its share of the pass: its tracked files, and
    /// [`REPOSITORY_FILES`] for it and each repository nested in it.
    pub units: f64,
}

/// What the agent is told is still on its way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pending {
    /// The project's own files have not landed yet: any file may be out of
    /// date.
    Everything,
    /// These submodules, the rest having landed.
    Under(Vec<PathBuf>),
}

/// The catch-up, as the pass has said it so far.
#[derive(Debug)]
pub struct CatchUp {
    began: Instant,
    /// Empty until [`Self::measured`].
    repos: Vec<Repo>,
    /// The repository under way, by index: the ones before it have landed.
    at: usize,
    at_since: Instant,
    /// The repository the pass last named within the one under way, when
    /// it is a nested one.
    within: Option<PathBuf>,
    landed: f64,
    landed_at: Option<Instant>,
    /// The fraction last drawn, which never goes back.
    drawn: f64,
    countdown: taste_core::eta::Countdown,
}

impl CatchUp {
    pub fn new(now: Instant) -> Self {
        Self {
            began: now,
            repos: Vec::new(),
            at: 0,
            at_since: now,
            within: None,
            landed: 0.0,
            landed_at: None,
            drawn: 0.0,
            countdown: taste_core::eta::Countdown::default(),
        }
    }

    /// The repositories and their shares, once [`measure`] has counted
    /// them.
    pub fn measured(&mut self, repos: Vec<Repo>) {
        self.repos = repos;
    }

    /// A line the pass said (`crate::peer::Say`). "syncing the submodule
    /// lib/x (3 of 9)" at the top level moves the pass on to that
    /// submodule, landing the project's own files and every submodule
    /// before it; a nested one names what is under way within it.
    pub fn said(&mut self, line: &str, now: Instant) {
        let Some((outer, path, index)) = submodule_line(line) else {
            return;
        };
        match outer {
            None => {
                let to = index;
                if to > self.at {
                    let landed: f64 = self
                        .repos
                        .get(self.at..to.min(self.repos.len()))
                        .map(|repos| repos.iter().map(|r| r.units).sum())
                        .unwrap_or(0.0);
                    self.landed += landed;
                    self.landed_at = Some(now);
                    self.at = to;
                    self.at_since = now;
                    self.within = None;
                }
            }
            Some(outer) => self.within = Some(outer.join(path)),
        }
    }

    /// What has not landed yet.
    pub fn pending(&self) -> Pending {
        if self.at == 0 || self.repos.is_empty() {
            return Pending::Everything;
        }
        Pending::Under(
            self.repos
                .iter()
                .skip(self.at)
                .map(|r| r.path.clone())
                .collect(),
        )
    }

    /// The pass's rate, in shares a second, once there is one to give.
    fn rate(&self) -> Option<f64> {
        let at = self.landed_at?;
        let took = at.saturating_duration_since(self.began);
        (self.landed > 0.0 && took >= RATE_AFTER).then(|| self.landed / took.as_secs_f64())
    }

    /// How far along, and the step's detail: the repository under way,
    /// which of how many, and the time left once the pace is known —
    /// "lib/tinyusb (12 of 26) · about 3 min left".
    pub fn progress(&mut self, now: Instant) -> (f64, String) {
        if self.repos.is_empty() {
            return (0.0, "comparing the folder with Personal".to_string());
        }
        let total: f64 = self.repos.iter().map(|r| r.units).sum();
        let current = self.repos.get(self.at).map_or(0.0, |r| r.units);
        let rate = self.rate();
        // The one under way, credited with its time so far at the pace of
        // the rest, and never with all of it.
        let partial = rate.map_or(0.0, |rate| {
            (now.saturating_duration_since(self.at_since).as_secs_f64() * rate)
                .min(current * taste_core::eta::HELD_SHORT)
        });
        let fraction = if total > 0.0 {
            ((self.landed + partial) / total).min(taste_core::eta::HELD_SHORT)
        } else {
            0.0
        };
        self.drawn = self.drawn.max(fraction);
        let name = match (self.repos.get(self.at), &self.within) {
            (_, Some(within)) => within.display().to_string(),
            (Some(repo), None) if !repo.path.as_os_str().is_empty() => {
                repo.path.display().to_string()
            }
            _ => "the project's own files".to_string(),
        };
        let mut detail = format!(
            "{name} ({} of {})",
            (self.at + 1).min(self.repos.len()),
            self.repos.len()
        );
        if let Some(rate) = rate {
            let left = (total - self.landed - partial).max(0.0) / rate;
            let shown = self.countdown.observe(now, Duration::from_secs_f64(left));
            detail.push_str(" · ");
            detail.push_str(&taste_core::eta::left_words(shown));
        }
        (self.drawn, detail)
    }
}

/// A submodule's line as the pass says it — "syncing the submodule lib/x
/// (3 of 9)", or within one, "lib/x: syncing the submodule y (1 of 2)" —
/// as (the repository it is within, its path, its index counting the
/// project as 0), or `None` for any other line.
fn submodule_line(line: &str) -> Option<(Option<PathBuf>, PathBuf, usize)> {
    const SAID: &str = "syncing the submodule ";
    let at = line.find(SAID)?;
    let outer = line[..at].trim_end().trim_end_matches(':');
    let rest = &line[at + SAID.len()..];
    let (path, count) = rest.rsplit_once(" (")?;
    let (index, _) = count.strip_suffix(')')?.split_once(" of ")?;
    let index: usize = index.trim().parse().ok()?;
    let outer = (!outer.is_empty()).then(|| PathBuf::from(outer.replace(": ", "/")));
    Some((outer, PathBuf::from(path), index))
}

/// The folder's repositories and their shares, in the order a pass takes
/// them: the project's own, then each submodule `.gitmodules` declares,
/// counted by the folder's git (`git ls-files`, the nested ones' files
/// with their parent's). Blocking: a git per repository, which is about a
/// second on 107k files.
pub fn measure(folder: &Path) -> Vec<Repo> {
    let Some(git) = taste_git::GitWorkspace::discover(folder) else {
        return Vec::new();
    };
    let files = |git: &taste_git::GitWorkspace, recurse: bool| -> f64 {
        let mut args = vec!["ls-files", "-z"];
        if recurse {
            args.push("--recurse-submodules");
        }
        git.git()
            .run(&args)
            .map(|out| out.iter().filter(|b| **b == 0).count() as f64)
            .unwrap_or(0.0)
    };
    let mut repos = vec![Repo {
        path: PathBuf::new(),
        units: REPOSITORY_FILES + files(&git, false),
    }];
    for (_, sub) in git.submodules() {
        let clone = folder.join(&sub);
        let own = taste_git::GitWorkspace::discover(&clone)
            .filter(|inner| inner.workdir().canonicalize().ok() == clone.canonicalize().ok());
        let units = match own {
            Some(inner) => REPOSITORY_FILES * (1 + nested(&inner, 0)) as f64 + files(&inner, true),
            None => REPOSITORY_FILES,
        };
        repos.push(Repo { path: sub, units });
    }
    repos
}

/// How many repositories are nested in `git`'s, at any depth that is
/// checked out.
fn nested(git: &taste_git::GitWorkspace, depth: u8) -> usize {
    if depth > 4 {
        return 0;
    }
    git.submodules()
        .into_iter()
        .filter_map(|(_, sub)| {
            let clone = git.workdir().join(&sub);
            clone.join(".git").exists().then_some(clone)
        })
        .map(|clone| {
            1 + taste_git::GitWorkspace::discover(&clone)
                .map_or(0, |inner| nested(&inner, depth + 1))
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repos(units: &[(&str, f64)]) -> Vec<Repo> {
        units
            .iter()
            .map(|(path, units)| Repo {
                path: PathBuf::from(path),
                units: *units,
            })
            .collect()
    }

    #[test]
    fn a_submodule_line_is_read_and_others_are_not() {
        assert_eq!(
            submodule_line("syncing the submodule lib/tinyusb (12 of 26)"),
            Some((None, PathBuf::from("lib/tinyusb"), 12))
        );
        assert_eq!(
            submodule_line("lib/a: syncing the submodule b (1 of 2)"),
            Some((Some(PathBuf::from("lib/a")), PathBuf::from("b"), 1))
        );
        assert_eq!(
            submodule_line("lib/a: b: syncing the submodule c (2 of 3)"),
            Some((Some(PathBuf::from("lib/a/b")), PathBuf::from("c"), 2))
        );
        assert_eq!(
            submodule_line("bringing Personal's working copy into this folder"),
            None
        );
        assert_eq!(submodule_line("syncing the submodule tpl"), None);
    }

    /// Nothing lands until the project's own files have; then each
    /// submodule the pass moves past; and a nested line names what is
    /// under way without landing anything.
    #[test]
    fn what_is_pending_follows_the_pass() {
        let start = Instant::now();
        let mut catch_up = CatchUp::new(start);
        assert_eq!(catch_up.pending(), Pending::Everything);
        catch_up.measured(repos(&[
            ("", 1000.0),
            ("lib/a", 2000.0),
            ("lib/b", 1000.0),
            ("lib/c", 4000.0),
        ]));
        assert_eq!(catch_up.pending(), Pending::Everything);
        let (fraction, detail) = catch_up.progress(start);
        assert_eq!(fraction, 0.0);
        assert_eq!(detail, "the project's own files (1 of 4)");

        let ten = start + Duration::from_secs(10);
        catch_up.said("syncing the submodule lib/a (1 of 3)", ten);
        assert_eq!(
            catch_up.pending(),
            Pending::Under(vec!["lib/a".into(), "lib/b".into(), "lib/c".into()])
        );
        catch_up.said("lib/a: syncing the submodule deep (1 of 1)", ten);
        let (fraction, detail) = catch_up.progress(ten);
        assert!((fraction - 1000.0 / 8000.0).abs() < 1e-9, "{fraction}");
        // A thousand shares in ten seconds; seven thousand to go.
        assert_eq!(detail, "lib/a/deep (2 of 4) · about 70 s left");

        // Skipped past lib/b, which neither side held: landed all the same.
        let thirty = start + Duration::from_secs(30);
        catch_up.said("syncing the submodule lib/c (3 of 3)", thirty);
        assert_eq!(catch_up.pending(), Pending::Under(vec!["lib/c".into()]));
        // An earlier one said again, by a pass going again, moves nothing.
        catch_up.said("syncing the submodule lib/a (1 of 3)", thirty);
        assert_eq!(catch_up.pending(), Pending::Under(vec!["lib/c".into()]));
    }

    /// The one under way is credited with its time, never with all of it,
    /// and what is drawn never goes back.
    #[test]
    fn the_ring_moves_between_landings_and_stops_short() {
        let start = Instant::now();
        let mut catch_up = CatchUp::new(start);
        catch_up.measured(repos(&[("", 1000.0), ("big", 9000.0)]));
        catch_up.said(
            "syncing the submodule big (1 of 1)",
            start + Duration::from_secs(10),
        );
        let (early, _) = catch_up.progress(start + Duration::from_secs(20));
        let (later, _) = catch_up.progress(start + Duration::from_secs(60));
        assert!(early > 0.1 && later > early, "{early} {later}");
        let (much_later, detail) = catch_up.progress(start + Duration::from_secs(3600));
        assert!(much_later <= taste_core::eta::HELD_SHORT, "{much_later}");
        assert!(detail.starts_with("big (2 of 2)"), "{detail}");
    }

    /// No time is said until something has landed and the pass has run
    /// long enough for a pace.
    #[test]
    fn no_time_before_a_pace() {
        let start = Instant::now();
        let mut catch_up = CatchUp::new(start);
        catch_up.measured(repos(&[("", 1000.0), ("a", 1000.0)]));
        catch_up.said(
            "syncing the submodule a (1 of 1)",
            start + Duration::from_secs(2),
        );
        let (_, detail) = catch_up.progress(start + Duration::from_secs(3));
        assert_eq!(detail, "a (2 of 2)");
    }
}
