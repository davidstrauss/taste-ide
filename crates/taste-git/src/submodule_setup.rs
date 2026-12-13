//! The folder's submodules that are not yet the commit the parent records,
//! and the git that makes each one so, run in the folder with the user's
//! keys as a fetch is.
//!
//! A repository cloned without `--recurse-submodules` — `gh repo clone`'s
//! default — has each submodule as an empty directory. The sync gives
//! Personal only a submodule the folder has cloned, because nothing in the
//! VM can fetch, so until the folder has it neither side does, and the file
//! tree said "not checked out" with nothing to do about it (David,
//! 2026-10-13: "I'd prefer a banner with a one-click fix if any submodules
//! need initialization or fix-up").
//!
//! Only what can be done without a decision: cloned when it is not, fetched
//! when the recorded commit is not in the clone, and moved forward to that
//! commit when it is behind it. A submodule past the recorded commit is
//! worked in, and one diverged from it is the user's to settle; neither is
//! touched here.

use std::path::{Path, PathBuf};

use crate::Oid;

use crate::GitWorkspace;

/// What a submodule needs before it holds the commit its parent records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmoduleNeed {
    /// Not cloned in the folder.
    Clone,
    /// Cloned, without the recorded commit: fetched, then decided again.
    Fetch,
    /// Behind the recorded commit, or never checked out: moved to it.
    Advance,
}

/// One submodule to set up: where it is, what it needs, and the commit the
/// parent records for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmoduleSetup {
    pub path: PathBuf,
    pub need: SubmoduleNeed,
    pub pin: Oid,
    /// Where it is fetched from: `.gitmodules`'s URL, in the parent's
    /// scheme when it is on the parent's host ([`crate::transport`]). The
    /// remote whose keys the setup asks for.
    pub url: Option<String>,
}

impl GitWorkspace {
    /// Each submodule of this folder that is not yet the commit its parent
    /// records and can be made so without a decision, in `.gitmodules`
    /// order. The recorded commit is the index's, as `git submodule status`
    /// reads it; a path the index does not record as a submodule, or holds
    /// in conflict, is left out.
    ///
    /// The index's entries for every declared submodule are read in one
    /// `ls-files --stage`, and its URL is the one `git submodule update`
    /// would fetch: the repository's own config's once the submodule is
    /// initialised, else `.gitmodules`'s.
    pub fn submodules_to_set_up(&self) -> Vec<SubmoduleSetup> {
        let declared = self.declared_submodules();
        if declared.is_empty() {
            return Vec::new();
        }
        let mut args: Vec<String> = ["ls-files", "--stage", "-z", "--"]
            .map(String::from)
            .to_vec();
        args.extend(
            declared
                .iter()
                .map(|sub| format!(":(literal){}", sub.path.display())),
        );
        let Ok(staged) = self.git.run(&args) else {
            return Vec::new();
        };
        // Path → the commit a gitlink at stage 0 records.
        let mut pins: std::collections::HashMap<PathBuf, Oid> = std::collections::HashMap::new();
        for entry in String::from_utf8_lossy(&staged).split('\0') {
            // `<mode> <object> <stage>\t<path>`
            let Some((meta, path)) = entry.split_once('\t') else {
                continue;
            };
            let mut meta = meta.split(' ');
            let (Some(mode), Some(object), Some(stage)) = (meta.next(), meta.next(), meta.next())
            else {
                continue;
            };
            if mode != "160000" || stage != "0" {
                continue;
            }
            if let Ok(pin) = Oid::parse(object) {
                pins.insert(PathBuf::from(path), pin);
            }
        }
        let configured = self.configured_submodule_urls();
        let base = self.base_url();
        declared
            .into_iter()
            .filter_map(|sub| {
                let pin = *pins.get(&sub.path)?;
                let need = need_of(&self.workdir.join(&sub.path), pin)?;
                let url = configured
                    .get(&sub.name)
                    .cloned()
                    .or(sub.url)
                    .map(|url| crate::transport::aligned(base.as_deref(), &url));
                Some(SubmoduleSetup {
                    path: sub.path,
                    need,
                    pin,
                    url,
                })
            })
            .collect()
    }

    /// `submodule.<name>.url` as this repository's own config has it, by
    /// name: what `git submodule init` wrote, and what an update fetches.
    fn configured_submodule_urls(&self) -> std::collections::HashMap<String, String> {
        let Ok(out) = self.git.run(&[
            "config",
            "--local",
            "-z",
            "--get-regexp",
            r"^submodule\..*\.url$",
        ]) else {
            return Default::default();
        };
        out.split(|&b| b == 0)
            .filter_map(|entry| {
                let entry = String::from_utf8_lossy(entry);
                let (key, url) = entry.split_once('\n')?;
                let name = key.strip_prefix("submodule.")?.strip_suffix(".url")?;
                Some((name.to_string(), url.to_string()))
            })
            .collect()
    }

    /// The git that answers `setup`'s need, run as [`Self::fetch_all_command`]
    /// is. A clone is the parent's `submodule update --init`, recursive so a
    /// submodule's own come with it; a fetch is the submodule's own, of every
    /// remote ([`Self::submodule_fetch_command`]); a move forward
    /// fast-forwards the branch it is on, or checks the commit out where it
    /// is on none. A clone and a fetch reach the submodule's remote in the
    /// parent's scheme when it is on the parent's host ([`crate::transport`]).
    pub fn submodule_setup_command(&self, setup: &SubmoduleSetup) -> Option<(String, Vec<String>)> {
        let path = setup.path.to_str()?;
        match setup.need {
            SubmoduleNeed::Clone => {
                let mut args = self.align_args();
                // `--progress` because git reports progress only to a terminal
                // unless told to, and this runs with its stderr piped: the
                // banner and the Git log read the clone's progress from it.
                args.extend(
                    [
                        "submodule",
                        "update",
                        "--progress",
                        "--init",
                        "--recursive",
                        "--",
                        path,
                    ]
                    .map(String::from),
                );
                Some(self.git_command_owned(args))
            }
            SubmoduleNeed::Fetch => self.submodule_fetch_args(&setup.path, true),
            SubmoduleNeed::Advance => {
                let inner = GitWorkspace::open_at(&self.workdir.join(path))?;
                let pin = setup.pin.to_string();
                // On a branch with a commit on it: `branch_name` is `HEAD`
                // detached, and nothing on a branch yet to be born.
                let on_branch = inner.branch_name().is_some_and(|name| name != "HEAD");
                Some(if on_branch {
                    inner.git_command(&["merge", "--ff-only", "--quiet", &pin])
                } else {
                    inner.git_command(&["checkout", "--quiet", "--detach", &pin])
                })
            }
        }
    }

    /// The fetch of the submodule cloned at `path`, of every remote, as the
    /// parent's own fetch is — with the parent's rewrites, so a remote on the
    /// parent's host is reached in the parent's scheme ([`crate::transport`]).
    /// `None` when it is not cloned.
    pub fn submodule_fetch_command(&self, path: &Path) -> Option<(String, Vec<String>)> {
        self.submodule_fetch_args(path, false)
    }

    /// [`Self::submodule_fetch_command`], asking for git's progress when
    /// `progress`: the setup's, whose output is read as it comes. The
    /// background fetches keep their quiet stderr.
    fn submodule_fetch_args(&self, path: &Path, progress: bool) -> Option<(String, Vec<String>)> {
        let inner = GitWorkspace::open_at(&self.workdir.join(path))?;
        let mut args = self.align_args();
        args.push("fetch".to_string());
        if progress {
            args.push("--progress".to_string());
        }
        args.extend(["--all", "--prune"].map(String::from));
        Some(inner.git_command_owned(args))
    }
}

/// What the submodule cloned (or not) at `dir` needs to hold `pin`, if
/// anything it can be given without a decision.
fn need_of(dir: &Path, pin: Oid) -> Option<SubmoduleNeed> {
    if !dir.join(".git").exists() {
        return Some(SubmoduleNeed::Clone);
    }
    let git = crate::cli::Git::exactly(dir, None);
    let succeeds = |args: &[&str]| git.output(args, None).is_ok_and(|out| out.status.success());
    if !succeeds(&["cat-file", "-e", &format!("{pin}^{{commit}}")]) {
        return Some(SubmoduleNeed::Fetch);
    }
    let Ok(head) = git.text(&["rev-parse", "-q", "--verify", "HEAD^{commit}"]) else {
        // Cloned and never checked out.
        return Some(SubmoduleNeed::Advance);
    };
    let head = Oid::parse(&head).ok()?;
    // Behind: HEAD is an ancestor of the recorded commit, and not it.
    (head != pin && succeeds(&["merge-base", "--is-ancestor", head.as_str(), pin.as_str()]))
        .then_some(SubmoduleNeed::Advance)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn run(command: (String, Vec<String>)) {
        let (program, args) = command;
        let out = Command::new(program)
            .args(&args)
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The template's own repository at `dir/upstream`, two commits on
    /// main, and a parent at `dir/parent` recording the second; the
    /// parent's clone at `dir/folder` as `gh repo clone` leaves it, with
    /// the submodule never initialised. The first commit's id comes back.
    fn cloned_without_submodules(dir: &Path, format: &str) -> String {
        let upstream = dir.join("upstream");
        let object_format = format!("--object-format={format}");
        git(
            dir,
            &["init", "-q", "-b", "main", &object_format, "upstream"],
        );
        std::fs::write(upstream.join("lib.txt"), "one\n").unwrap();
        git(&upstream, &["add", "-A"]);
        git(&upstream, &["commit", "-q", "-m", "one"]);
        let first = git(&upstream, &["rev-parse", "HEAD"]);
        std::fs::write(upstream.join("lib.txt"), "two\n").unwrap();
        git(&upstream, &["commit", "-q", "-am", "two"]);
        git(dir, &["init", "-q", "-b", "main", &object_format, "parent"]);
        let parent = dir.join("parent");
        git(
            &parent,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                upstream.to_str().unwrap(),
                "tpl",
            ],
        );
        git(&parent, &["commit", "-q", "-m", "add the template"]);
        git(dir, &["clone", "-q", parent.to_str().unwrap(), "folder"]);
        first
    }

    #[test]
    fn a_submodule_never_initialised_is_cloned_and_then_needs_nothing() {
        for format in crate::cli::fixtures::FORMATS {
            let dir = tempfile::tempdir().unwrap();
            cloned_without_submodules(dir.path(), format);
            let folder = GitWorkspace::discover(&dir.path().join("folder")).unwrap();
            let needs = folder.submodules_to_set_up();
            assert_eq!(needs.len(), 1);
            assert_eq!(needs[0].need, SubmoduleNeed::Clone);
            assert_eq!(needs[0].path, PathBuf::from("tpl"));
            run(folder.submodule_setup_command(&needs[0]).unwrap());
            assert_eq!(
                std::fs::read_to_string(dir.path().join("folder/tpl/lib.txt")).unwrap(),
                "two\n"
            );
            assert!(folder.submodules_to_set_up().is_empty());
        }
    }

    /// A folder cloned over HTTPS whose `.gitmodules` names a submodule
    /// on the same host over SSH: the setup asks for the HTTPS remote's
    /// keys, and its clone and its fetch carry the rewrite that takes it
    /// there; the parent's own fetch, which reaches into submodules, too.
    #[test]
    fn a_submodule_on_the_parents_host_is_set_up_in_the_parents_scheme() {
        for format in crate::cli::fixtures::FORMATS {
            let dir = tempfile::tempdir().unwrap();
            cloned_without_submodules(dir.path(), format);
            let folder_dir = dir.path().join("folder");
            git(
                &folder_dir,
                &[
                    "remote",
                    "set-url",
                    "origin",
                    "https://github.com/org/deck.git",
                ],
            );
            git(
                &folder_dir,
                &[
                    "config",
                    "-f",
                    ".gitmodules",
                    "submodule.tpl.url",
                    "git@github.com:org/tpl.git",
                ],
            );
            let folder = GitWorkspace::discover(&folder_dir).unwrap();
            let needs = folder.submodules_to_set_up();
            assert_eq!(
                needs[0].url.as_deref(),
                Some("https://github.com/org/tpl.git")
            );
            let rewrite = "url.https://github.com/.insteadOf=git@github.com:".to_string();
            let (_, clone) = folder.submodule_setup_command(&needs[0]).unwrap();
            assert!(clone.contains(&rewrite), "{clone:?}");
            let (_, fetch) = folder.fetch_all_command();
            assert!(fetch.contains(&rewrite), "{fetch:?}");
        }
    }

    /// Git reports progress only to a terminal unless asked, and the setup
    /// runs with its output piped to the banner and the Git log, so its
    /// clone and its fetch ask; the background fetches, whose output nobody
    /// reads as it comes, do not.
    #[test]
    fn the_setups_clone_and_fetch_ask_for_progress_and_the_background_fetch_does_not() {
        let format = crate::cli::fixtures::FORMATS[0];
        let dir = tempfile::tempdir().unwrap();
        cloned_without_submodules(dir.path(), format);
        let folder_dir = dir.path().join("folder");
        let folder = GitWorkspace::discover(&folder_dir).unwrap();
        let needs = folder.submodules_to_set_up();
        assert_eq!(needs[0].need, SubmoduleNeed::Clone);
        let (_, clone) = folder.submodule_setup_command(&needs[0]).unwrap();
        assert!(clone.contains(&"--progress".to_string()), "{clone:?}");
        run((String::from("git"), clone));
        let fetch_need = SubmoduleSetup {
            need: SubmoduleNeed::Fetch,
            ..needs[0].clone()
        };
        let (_, fetch) = folder.submodule_setup_command(&fetch_need).unwrap();
        assert!(fetch.contains(&"--progress".to_string()), "{fetch:?}");
        let (_, quiet) = folder.submodule_fetch_command(&needs[0].path).unwrap();
        assert!(!quiet.contains(&"--progress".to_string()), "{quiet:?}");
    }

    #[test]
    fn a_submodule_behind_moves_forward_on_its_branch_or_detached() {
        for format in crate::cli::fixtures::FORMATS {
            let dir = tempfile::tempdir().unwrap();
            let first = cloned_without_submodules(dir.path(), format);
            let folder_dir = dir.path().join("folder");
            let folder = GitWorkspace::discover(&folder_dir).unwrap();
            run(folder
                .submodule_setup_command(&folder.submodules_to_set_up()[0])
                .unwrap());
            let tpl = folder_dir.join("tpl");
            // On a branch, behind: the branch is fast-forwarded and stays.
            git(&tpl, &["checkout", "-q", "-B", "main", &first]);
            let needs = folder.submodules_to_set_up();
            assert_eq!(needs[0].need, SubmoduleNeed::Advance);
            run(folder.submodule_setup_command(&needs[0]).unwrap());
            assert_eq!(git(&tpl, &["branch", "--show-current"]), "main");
            assert_eq!(
                std::fs::read_to_string(tpl.join("lib.txt")).unwrap(),
                "two\n"
            );
            // Detached, behind: checked out at the recorded commit.
            git(&tpl, &["checkout", "-q", "--detach", &first]);
            let needs = folder.submodules_to_set_up();
            run(folder.submodule_setup_command(&needs[0]).unwrap());
            assert_eq!(git(&tpl, &["rev-parse", "HEAD"]), needs[0].pin.to_string());
            assert!(folder.submodules_to_set_up().is_empty());
        }
    }

    #[test]
    fn a_submodule_past_or_beside_the_recorded_commit_is_left_alone() {
        for format in crate::cli::fixtures::FORMATS {
            let dir = tempfile::tempdir().unwrap();
            let first = cloned_without_submodules(dir.path(), format);
            let folder_dir = dir.path().join("folder");
            let folder = GitWorkspace::discover(&folder_dir).unwrap();
            run(folder
                .submodule_setup_command(&folder.submodules_to_set_up()[0])
                .unwrap());
            let tpl = folder_dir.join("tpl");
            // Past it: work in the submodule.
            git(&tpl, &["checkout", "-q", "-B", "work"]);
            std::fs::write(tpl.join("lib.txt"), "three\n").unwrap();
            git(&tpl, &["commit", "-q", "-am", "three"]);
            assert!(folder.submodules_to_set_up().is_empty());
            // Beside it: a decision, not a fix.
            git(&tpl, &["checkout", "-q", "-B", "other", &first]);
            std::fs::write(tpl.join("lib.txt"), "elsewhere\n").unwrap();
            git(&tpl, &["commit", "-q", "-am", "elsewhere"]);
            assert!(folder.submodules_to_set_up().is_empty());
        }
    }

    #[test]
    fn a_clone_without_the_recorded_commit_is_fetched() {
        for format in crate::cli::fixtures::FORMATS {
            let dir = tempfile::tempdir().unwrap();
            cloned_without_submodules(dir.path(), format);
            let folder_dir = dir.path().join("folder");
            let folder = GitWorkspace::discover(&folder_dir).unwrap();
            run(folder
                .submodule_setup_command(&folder.submodules_to_set_up()[0])
                .unwrap());
            // The upstream moves on, and the parent records its new commit
            // while the folder's clone of the submodule has not fetched it.
            let upstream = dir.path().join("upstream");
            std::fs::write(upstream.join("lib.txt"), "three\n").unwrap();
            git(&upstream, &["commit", "-q", "-am", "three"]);
            let three = git(&upstream, &["rev-parse", "HEAD"]);
            git(
                &folder_dir,
                &[
                    "update-index",
                    "--cacheinfo",
                    &format!("160000,{three},tpl"),
                ],
            );
            let needs = folder.submodules_to_set_up();
            assert_eq!(needs[0].need, SubmoduleNeed::Fetch);
            run(folder.submodule_setup_command(&needs[0]).unwrap());
            let needs = folder.submodules_to_set_up();
            assert_eq!(needs[0].need, SubmoduleNeed::Advance, "decided again");
            run(folder.submodule_setup_command(&needs[0]).unwrap());
            assert!(folder.submodules_to_set_up().is_empty());
        }
    }
}
