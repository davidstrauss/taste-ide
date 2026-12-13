//! Whether the branch checked out is already in the default branch, so the
//! file tree can say so and offer the way back (David, 2026-10-15: "I'd
//! like a banner if the branch I'm on has already been merged into the
//! default branch. Nudge me to switch back to the default").
//!
//! "Merged" three ways, as a forge leaves it. A merge commit or a
//! fast-forward leaves the branch's tip in the default branch's history. A
//! squash or a rebase merge leaves its changes there under other commits,
//! which a merge of the branch into the default branch shows as changing
//! nothing. And a forge that deletes a merged pull request's branch leaves
//! the branch's upstream gone, which is said as just that, since a branch
//! is also deleted unmerged.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use tracing_mutex::stdsync::Mutex;

use crate::Oid;

use crate::GitWorkspace;

/// How the branch is in the default branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Merged {
    /// Its tip is in the default branch's history, which has moved past it.
    Contained,
    /// It has commits of its own, and merging them into the default branch
    /// would change nothing: a squash or a rebase merge.
    Equivalent,
    /// Its upstream is gone from the remote, as a merged pull request's
    /// branch usually is.
    Gone,
}

/// The branch checked out, already in the default branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedInto {
    /// The branch checked out.
    pub branch: String,
    /// Its tip, which a dismissal of the banner is good for.
    pub tip: Oid,
    /// The default branch's name, as switching to it names it (`main`).
    pub default_branch: String,
    /// The remote's copy of it, as a person reads it (`origin/main`).
    pub tracking: String,
    pub how: Merged,
}

impl GitWorkspace {
    /// The remote's default branch: what `refs/remotes/<remote>/HEAD`
    /// names, else its `main` or its `master`. Its name and its tracking
    /// ref, in full.
    ///
    /// One `for-each-ref` over the three candidates, the symbolic one's
    /// target said beside it, rather than a lookup of each.
    pub fn default_branch(&self) -> Option<(String, String)> {
        let remote = self.default_remote();
        let prefix = format!("refs/remotes/{remote}/");
        let out = self
            .git()
            .text(&[
                "for-each-ref",
                "--format=%(refname)%00%(symref)",
                &format!("{prefix}HEAD"),
                &format!("{prefix}main"),
                &format!("{prefix}master"),
            ])
            .ok()?;
        let mut present: HashSet<String> = HashSet::new();
        let mut head_target = None;
        for line in out.lines() {
            let (name, symref) = line.split_once('\0')?;
            present.insert(name.to_string());
            if name == format!("{prefix}HEAD") && !symref.is_empty() {
                head_target = Some(symref.to_string());
            }
        }
        // A target that is not one of the three (`develop`) is asked of
        // git: it is the default branch only if it exists.
        let named = head_target.filter(|target| {
            present.contains(target) || self.read_ref(target).ok().flatten().is_some()
        });
        let tracking = named.or_else(|| {
            ["main", "master"]
                .iter()
                .map(|name| format!("{prefix}{name}"))
                .find(|name| present.contains(name))
        })?;
        let name = tracking.strip_prefix(&prefix)?.to_string();
        Some((name, tracking))
    }

    /// `branch`, if it is already in the default branch
    /// ([`Self::default_branch`]) — and is not that branch. A branch with
    /// nothing of its own at the default branch's tip, as one just made
    /// from it is, is not.
    pub fn merged_into_default(&self, branch: &str) -> Option<MergedInto> {
        let (default_branch, tracking_ref) = self.default_branch()?;
        if branch == default_branch {
            return None;
        }
        let tip = self.read_ref(&format!("refs/heads/{branch}")).ok()??;
        let theirs = self.read_ref(&tracking_ref).ok()??;
        let (ahead, behind) = self.ahead_behind(tip.as_str(), theirs.as_str()).ok()?;
        let gone = self.upstream_gone(branch);
        let how = if ahead == 0 && (behind > 0 || gone) {
            if self.started_inside(branch, tip, &default_branch, &tracking_ref) {
                return None;
            }
            Merged::Contained
        } else if ahead > 0 && self.merges_to_nothing(theirs, tip) {
            Merged::Equivalent
        } else if gone {
            Merged::Gone
        } else {
            return None;
        };
        Some(MergedInto {
            branch: branch.to_string(),
            tip,
            default_branch,
            tracking: tracking_ref
                .strip_prefix("refs/remotes/")
                .unwrap_or(&tracking_ref)
                .to_string(),
            how,
        })
    }

    /// Whether `branch` is in the default branch only because it began
    /// there: its tip is still the commit it was made at, and that commit
    /// was already in the default branch when it was made. A branch just
    /// made from main, before a commit of its own, falls behind as main
    /// moves on, and that is not a branch whose work has landed (David,
    /// 2026-12-13: it "should only fire if the branch has come to match by
    /// a change on the dev side"). What a branch was made at, and when, is
    /// its reflog's oldest entry; what the default branch held then is its
    /// remote-tracking ref's reflog, or the local default branch's, at that
    /// time. A branch made from a feature branch that has since been merged
    /// began outside, so it is still said; a branch with no reflog, or a
    /// default branch with none, is said as before, since nothing here can
    /// tell the two directions apart.
    fn started_inside(
        &self,
        branch: &str,
        tip: Oid,
        default_branch: &str,
        tracking_ref: &str,
    ) -> bool {
        // `log -g` walks a reflog newest first: each entry's new value and
        // its time.
        let entries = |reference: &str| -> Vec<(String, i64)> {
            self.git()
                .text(&["log", "-g", "--format=%H %ct", reference, "--"])
                .unwrap_or_default()
                .lines()
                .filter_map(|line| {
                    let (oid, at) = line.split_once(' ')?;
                    Some((oid.to_string(), at.trim().parse().ok()?))
                })
                .collect()
        };
        let Some((made_at, made_when)) = entries(&format!("refs/heads/{branch}")).pop() else {
            return false;
        };
        if made_at != tip.as_str() {
            return false;
        }
        [
            tracking_ref.to_string(),
            format!("refs/heads/{default_branch}"),
        ]
        .into_iter()
        .any(|reference| {
            let log = entries(&reference);
            // What the ref held when the branch was made: the newest
            // entry no later than that. A reflog that begins after says
            // nothing about then, and the branch is said as before.
            log.iter()
                .find(|(_, at)| *at <= made_when)
                .is_some_and(|(held, _)| {
                    self.git()
                        .output(&["merge-base", "--is-ancestor", &made_at, held], None)
                        .is_ok_and(|out| out.status.success())
                })
        })
    }

    /// One key of the repository's own config, the local level only: what
    /// a branch's upstream and a remote are set to is the repository's to
    /// say, and the machine's config is never read.
    fn merged_config(&self, key: &str) -> Option<String> {
        let out = self
            .git()
            .output(&["config", "--local", "--get", key], None)
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
            .filter(|value| !value.is_empty())
    }

    /// Whether `branch` was pushed to a remote that no longer has it: an
    /// upstream configured on a named remote, whose tracking ref the last
    /// fetch pruned. A branch never pushed has no upstream, and is not.
    fn upstream_gone(&self, branch: &str) -> bool {
        let Some(remote) = self.merged_config(&format!("branch.{branch}.remote")) else {
            return false;
        };
        let Some(merge) = self.merged_config(&format!("branch.{branch}.merge")) else {
            return false;
        };
        let Some(name) = merge.strip_prefix("refs/heads/") else {
            return false;
        };
        // A named remote has a URL; `.`, which a branch tracking a local
        // branch names, does not.
        self.merged_config(&format!("remote.{remote}.url"))
            .is_some()
            && matches!(
                self.read_ref(&format!("refs/remotes/{remote}/{name}")),
                Ok(None)
            )
    }

    /// Whether merging `tip` into `base` changes nothing: no conflict, and
    /// the merge's result is `base`'s tree. `git merge-tree --write-tree`
    /// does the merge without a working tree or an index, into a scratch
    /// object directory ([`crate::cli::Git::with_scratch_objects`]), so the
    /// repository is left with no object it did not have. Remembered per
    /// pair, since the file tree asks on every status refresh and the
    /// answer for two commits never changes.
    fn merges_to_nothing(&self, base: Oid, tip: Oid) -> bool {
        static SEEN: OnceLock<Mutex<HashMap<(Oid, Oid), bool>>> = OnceLock::new();
        let seen = SEEN.get_or_init(|| Mutex::new(HashMap::new()));
        if let Some(known) = seen.lock().unwrap().get(&(base, tip)) {
            return *known;
        }
        let question = |git: &crate::cli::Git| -> Option<bool> {
            let out = git
                .output(
                    &[
                        "merge-tree",
                        "--write-tree",
                        "--no-messages",
                        base.as_str(),
                        tip.as_str(),
                    ],
                    None,
                )
                .ok()?;
            match out.status.code() {
                Some(0) => {}
                // A conflict: not nothing.
                Some(1) => return Some(false),
                _ => return None,
            }
            let merged = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .map(str::to_string)?;
            let ours = self
                .git()
                .text(&["rev-parse", &format!("{base}^{{tree}}")])
                .ok()?;
            Some(merged == ours)
        };
        let answer = self
            .git()
            .with_scratch_objects(question)
            .flatten()
            .unwrap_or(false);
        seen.lock().unwrap().insert((base, tip), answer);
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::fixtures::FORMATS;
    use crate::cli::Git;
    use std::path::Path;

    fn git(cwd: &Path, args: &[&str]) {
        Git::at(cwd)
            .author("t", "t@t")
            .run(args)
            .unwrap_or_else(|e| panic!("git {args:?}: {e:#}"));
    }

    /// A remote with main, and a clone of it at `mine`, `origin/HEAD` set
    /// as a clone sets it.
    fn cloned(root: &Path, format: &str) -> std::path::PathBuf {
        git(
            root,
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                &format!("--object-format={format}"),
                "remote.git",
            ],
        );
        git(root, &["clone", "-q", "remote.git", "theirs"]);
        let theirs = root.join("theirs");
        std::fs::write(theirs.join("a.txt"), "one\n").unwrap();
        git(&theirs, &["add", "-A"]);
        git(&theirs, &["commit", "-q", "-m", "first"]);
        git(&theirs, &["push", "-q", "origin", "HEAD:main"]);
        git(root, &["clone", "-q", "remote.git", "mine"]);
        root.join("mine")
    }

    fn merged(mine: &Path, branch: &str) -> Option<Merged> {
        GitWorkspace::discover(mine)
            .unwrap()
            .merged_into_default(branch)
            .map(|m| m.how)
    }

    #[test]
    fn a_branch_just_made_is_not_merged_and_main_never_is() {
        for format in FORMATS {
            let dir = tempfile::tempdir().unwrap();
            let mine = cloned(dir.path(), format);
            git(&mine, &["switch", "-q", "-c", "topic"]);
            assert_eq!(merged(&mine, "topic"), None, "{format}");
            assert_eq!(merged(&mine, "main"), None);
            let ws = GitWorkspace::discover(&mine).unwrap();
            assert_eq!(
                ws.default_branch(),
                Some(("main".into(), "refs/remotes/origin/main".into()))
            );
        }
    }

    /// A branch made from main and given nothing of its own is not said
    /// to be merged when main moves on past it; one made from a feature
    /// branch is, once that feature branch lands, though its tip never
    /// moved here, since what moved it into main happened on its side.
    #[test]
    fn only_a_branch_whose_work_landed_is_said_to_be_merged() {
        for format in FORMATS {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let mine = cloned(root, format);
            let theirs = root.join("theirs");
            // The feature branch, on the remote before either branch here
            // is made.
            git(&theirs, &["switch", "-q", "-c", "feature"]);
            std::fs::write(theirs.join("f.txt"), "f\n").unwrap();
            git(&theirs, &["add", "-A"]);
            git(&theirs, &["commit", "-q", "-m", "f"]);
            git(&theirs, &["push", "-q", "origin", "feature"]);
            git(&mine, &["fetch", "-q"]);
            git(&mine, &["branch", "-q", "fresh", "origin/main"]);
            git(&mine, &["branch", "-q", "follows", "origin/feature"]);
            // Reflogs keep seconds: what lands next must be after.
            std::thread::sleep(std::time::Duration::from_millis(1100));
            git(&theirs, &["switch", "-q", "main"]);
            git(
                &theirs,
                &["merge", "-q", "--no-ff", "-m", "merge", "feature"],
            );
            git(&theirs, &["push", "-q", "origin", "HEAD:main"]);
            git(&mine, &["fetch", "-q"]);
            assert_eq!(merged(&mine, "fresh"), None, "{format}");
            assert_eq!(
                merged(&mine, "follows"),
                Some(Merged::Contained),
                "{format}"
            );
        }
    }

    /// Merged with a merge commit; squash-merged, its own commits never in
    /// main; and deleted on the remote unmerged, which is said as gone.
    #[test]
    fn a_branch_merged_squashed_or_deleted_on_the_remote_is_found() {
        for format in FORMATS {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let mine = cloned(root, format);
            let theirs = root.join("theirs");

            // A merge commit on the remote.
            git(&mine, &["switch", "-q", "-c", "merged"]);
            std::fs::write(mine.join("b.txt"), "b\n").unwrap();
            git(&mine, &["add", "-A"]);
            git(&mine, &["commit", "-q", "-m", "b"]);
            git(&mine, &["push", "-q", "-u", "origin", "merged"]);
            git(&theirs, &["fetch", "-q"]);
            git(
                &theirs,
                &["merge", "-q", "--no-ff", "-m", "merge", "origin/merged"],
            );
            git(&theirs, &["push", "-q", "origin", "HEAD:main"]);
            git(&mine, &["fetch", "-q"]);
            assert_eq!(merged(&mine, "merged"), Some(Merged::Contained), "{format}");

            // A squash merge, main moving on in another file after it.
            git(&mine, &["switch", "-q", "-c", "squashed", "origin/main"]);
            std::fs::write(mine.join("c.txt"), "c\n").unwrap();
            git(&mine, &["add", "-A"]);
            git(&mine, &["commit", "-q", "-m", "c one"]);
            std::fs::write(mine.join("c.txt"), "c\nc\n").unwrap();
            git(&mine, &["commit", "-qam", "c two"]);
            git(&mine, &["push", "-q", "-u", "origin", "squashed"]);
            git(&theirs, &["fetch", "-q"]);
            git(&theirs, &["merge", "-q", "--ff-only", "origin/main"]);
            git(&theirs, &["merge", "-q", "--squash", "origin/squashed"]);
            git(&theirs, &["commit", "-q", "-m", "c (squashed)"]);
            std::fs::write(theirs.join("d.txt"), "d\n").unwrap();
            git(&theirs, &["add", "-A"]);
            git(&theirs, &["commit", "-q", "-m", "d"]);
            git(&theirs, &["push", "-q", "origin", "HEAD:main"]);
            git(&mine, &["fetch", "-q"]);
            assert_eq!(merged(&mine, "squashed"), Some(Merged::Equivalent));
            // Asking leaves no object behind that the repository did not
            // have, and no scratch directory.
            let leftovers: Vec<_> = std::fs::read_dir(mine.join(".git"))
                .unwrap()
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .filter(|name| name.starts_with("taste-merge"))
                .collect();
            assert!(leftovers.is_empty(), "{leftovers:?}");

            // Unmerged, and still on the remote: nothing. Deleted there: gone.
            git(&mine, &["switch", "-q", "-c", "open", "origin/main"]);
            std::fs::write(mine.join("e.txt"), "e\n").unwrap();
            git(&mine, &["add", "-A"]);
            git(&mine, &["commit", "-q", "-m", "e"]);
            git(&mine, &["push", "-q", "-u", "origin", "open"]);
            assert_eq!(merged(&mine, "open"), None);
            git(&theirs, &["push", "-q", "origin", "--delete", "open"]);
            git(&mine, &["fetch", "-q", "--prune"]);
            assert_eq!(merged(&mine, "open"), Some(Merged::Gone));
        }
    }
}

#[cfg(test)]
mod scratch_tests {
    use crate::cli::fixtures::{diverged, object_count, FORMATS};
    use crate::cli::Git;
    use crate::{GitWorkspace, Oid};

    /// Whether a branch merges to nothing is asked of a merge whose objects
    /// never reach the repository, whichever the answer: its count is what
    /// it was, on both formats.
    #[test]
    fn asking_whether_a_merge_changes_nothing_writes_no_object() {
        for format in FORMATS {
            let (repo, main, other) = diverged(format);
            let ws = GitWorkspace::discover(repo.path()).unwrap();
            let oid = |name: &str| Oid::parse(name).unwrap();
            let before = object_count(repo.path());
            assert!(!ws.merges_to_nothing(oid(&main), oid(&other)), "{format}");
            assert_eq!(object_count(repo.path()), before, "{format}");

            // `other`'s change taken into `main` under a commit of its own,
            // as a squash leaves it: merging `other` then changes nothing.
            let git = Git::at(repo.path()).author("t", "t@example.invalid");
            std::fs::write(repo.path().join("theirs.txt"), "theirs\n").unwrap();
            std::fs::write(repo.path().join("both.txt"), "one\n2\nthree\n").unwrap();
            git.run(&["add", "theirs.txt", "both.txt"]).unwrap();
            git.run(&["commit", "-q", "-m", "squashed"]).unwrap();
            let squashed = git.text(&["rev-parse", "HEAD"]).unwrap();
            let before = object_count(repo.path());
            assert!(
                ws.merges_to_nothing(oid(&squashed), oid(&other)),
                "{format}"
            );
            assert_eq!(object_count(repo.path()), before, "{format}");
        }
    }
}
