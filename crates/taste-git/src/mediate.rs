//! Mediated publish: moving refs between two local repositories, host-side.
//!
//! The invariants this module exists to hold, all of them load-bearing (see
//! docs/ENVIRONMENTS.md, "Git topology: mediated publish"):
//!
//! - **Every inter-repo flow is host-side, IDE-run, between local paths.**
//!   No container ever writes git it does not own, and nothing here talks to
//!   a real remote. The only thing in this crate that reaches GitHub is
//!   [`GitWorkspace::push_command`], which the *user* triggers.
//! - **The host's `git`, constrained, and none of the other side's code.**
//!   Every command here is made by [`crate::cli::Git`]: no hooks, no
//!   fsmonitor, no machine config, no protocol but a path. A fetch from a
//!   local path runs `git upload-pack` in the source repository, which
//!   every repository here is to be distrusted as, and upload-pack is
//!   git's own server for untrusted repositories: it honours none of their
//!   hooks and none of their config that runs a command
//!   (git-upload-pack(1), SECURITY). libgit2 did this until 2026-12-06,
//!   for the same reason, and read SHA-1 only (docs/spikes/git-cli.md);
//!   the tests plant hooks and `uploadpack.packObjectsHook` on both sides
//!   and hold the command to running none of them.
//! - **The main checkout is the hub.** env → hub is publish
//!   ([`GitWorkspace::publish_from`], called on the hub); hub → env is update
//!   ([`GitWorkspace::update_refs_from`], called on the env clone). There is
//!   no env→env direction, mediated or otherwise.
//! - **Neither direction touches a working tree, an index, or HEAD.**
//!   Publish refuses to move the hub's checked-out branch; update refuses any
//!   refspec that would land under `refs/heads/`.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::Oid;
use anyhow::{bail, Context, Result};

use crate::GitWorkspace;

/// The hub→env refspec set the orchestrator integration flow depends on.
///
/// `agents/<env>` refs are ordinary branches in the hub, so this one mapping
/// carries both the user's branches and every environment's branch of record
/// down into the env clone as remote-tracking refs — a Phase 3 requirement,
/// not an orchestrator afterthought. `origin` is the name
/// [`crate::clone_local`] already gave the hub in every env clone.
pub const HUB_UPDATE_REFSPECS: &[&str] = &["+refs/heads/*:refs/remotes/origin/*"];

/// Whether the caller has already warned the user about a clobber.
///
/// Publish is fast-forward by default and *reports* divergence instead of
/// destroying it; [`PublishMode::Force`] is what the UI passes after the
/// human has seen what would be lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishMode {
    FastForward,
    Force,
}

/// What a publish did to the destination ref.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishStatus {
    /// The ref did not exist; it does now.
    Created,
    /// The ref existed and the new tip descends from it.
    FastForward,
    /// The ref already pointed at this tip. Nothing was written.
    Unchanged,
    /// The new tip does not descend from the old one, and
    /// [`PublishMode::FastForward`] was in force: **the ref was not moved.**
    Diverged,
    /// Divergence overwritten because the caller passed
    /// [`PublishMode::Force`].
    Forced,
}

/// The result of one publish, in enough detail for the UI to say what
/// happened and for the caller to offer a force retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishOutcome {
    /// Full destination ref name in the hub, e.g.
    /// `refs/heads/agents/<env>/<topic>`.
    pub dest_ref: String,
    pub status: PublishStatus,
    /// Where the destination ref pointed before, if it existed.
    pub old: Option<Oid>,
    /// The source branch tip. On [`PublishStatus::Diverged`] this is what
    /// *would* have been written, not what the ref points at.
    pub new: Oid,
}

impl PublishOutcome {
    /// Whether the destination ref actually moved.
    pub fn updated(&self) -> bool {
        matches!(
            self.status,
            PublishStatus::Created | PublishStatus::FastForward | PublishStatus::Forced
        )
    }

    /// Whether the caller should offer a force retry (after warning).
    pub fn needs_force(&self) -> bool {
        self.status == PublishStatus::Diverged
    }
}

/// One remote-tracking ref an update moved. Refs that were already current
/// do not appear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefUpdate {
    /// Full ref name in *this* repository, e.g. `refs/remotes/origin/main`.
    pub name: String,
    /// `None` when the ref was created by this update.
    pub old: Option<Oid>,
    /// The zero oid when the ref was pruned away.
    pub new: Oid,
}

impl RefUpdate {
    pub fn created(&self) -> bool {
        self.old.is_none() && !self.new.is_zero()
    }

    pub fn pruned(&self) -> bool {
        self.new.is_zero()
    }
}

/// Everything the staged half of a publish needs: what to fetch, where to
/// park it, and the decision inputs for moving the destination ref.
struct PublishPlan<'a> {
    source_path: &'a Path,
    source_ref: &'a str,
    /// Private ref the fetched tip lands on before any decision is made.
    staging: &'a str,
    dest_ref: &'a str,
    /// Destination tip as read before the fetch.
    old: Option<Oid>,
    /// Source tip as read before the fetch; a mismatch afterwards means the
    /// agent committed mid-publish.
    source_tip: Oid,
    mode: PublishMode,
}

/// Staging refs are per-call so two publishes running on separate blocking
/// threads cannot collide on one name.
static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

fn staging_ref() -> String {
    format!(
        "refs/taste/staging/{}-{}",
        std::process::id(),
        STAGING_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// Accept either a bare branch name or a full ref name.
fn as_branch_ref(name: &str) -> String {
    if name.starts_with("refs/") {
        name.to_string()
    } else {
        format!("refs/heads/{name}")
    }
}

/// The options every fetch between two local repositories runs with: no
/// tags, no `FETCH_HEAD`, no submodules, and no maintenance afterwards —
/// one ref set moved, and nothing else of either repository touched.
const LOCAL_FETCH: &[&str] = &[
    "fetch",
    "--quiet",
    "--no-tags",
    "--no-write-fetch-head",
    "--no-recurse-submodules",
    "--no-auto-gc",
];

impl GitWorkspace {
    /// Publish: fetch exactly one branch from a local repository into this
    /// one (the hub) at `dest_ref`.
    ///
    /// The mechanism under the `publish` MCP tool — the agent never pushes
    /// anywhere; the IDE fetches from its clone. `source_repo` is a path on
    /// this host, `source_branch` is either `topic` or `refs/heads/topic`,
    /// and `dest_ref` is a full ref name.
    ///
    /// Callers publishing an *environment's* work want
    /// [`GitWorkspace::publish_env`], which derives the destination from the
    /// environment rather than taking one: the branch of record is policy,
    /// and policy with a parameter beside it is policy that gets bypassed.
    /// This stays public because the ref-moving is the reusable half.
    ///
    /// Semantics:
    /// - Missing destination ref → [`PublishStatus::Created`].
    /// - Same tip → [`PublishStatus::Unchanged`], nothing written.
    /// - New tip descends from the old → [`PublishStatus::FastForward`].
    /// - Otherwise → [`PublishStatus::Diverged`] **without moving the ref**,
    ///   unless [`PublishMode::Force`] was passed ([`PublishStatus::Forced`]).
    ///
    /// Errors (rather than outcomes) for: a source repo that will not open, a
    /// source branch that does not exist, an invalid or non-`refs/`
    /// destination, and a destination that is this repository's checked-out
    /// branch — moving that would leave the user's index and working tree
    /// describing a revert nobody asked for.
    pub fn publish_from(
        &self,
        source_repo: &Path,
        source_branch: &str,
        dest_ref: &str,
        mode: PublishMode,
    ) -> Result<PublishOutcome> {
        if !dest_ref.starts_with("refs/") || !valid_ref_name(&self.git, dest_ref) {
            bail!("{dest_ref} is not a valid destination ref name");
        }
        if let Some(head) = self.head_ref_name() {
            if head == dest_ref {
                bail!("refusing to publish onto the checked-out branch {dest_ref}");
            }
        }

        let source_path = source_repo
            .canonicalize()
            .with_context(|| format!("resolving {}", source_repo.display()))?;
        let source = crate::clone::open_exactly(&source_path)
            .with_context(|| format!("opening source repository {}", source_path.display()))?;
        let source_ref = as_branch_ref(source_branch);
        let source_tip = crate::merge::commit_at(&source, &source_ref)?.with_context(|| {
            format!(
                "{source_ref} does not name a commit in {}",
                source_path.display()
            )
        })?;

        let old = crate::merge::ref_target(&self.git, dest_ref)?;
        if old == Some(source_tip) {
            // Nothing to fetch: the hub already has this tip under this name.
            return Ok(PublishOutcome {
                dest_ref: dest_ref.to_string(),
                status: PublishStatus::Unchanged,
                old,
                new: source_tip,
            });
        }

        // Fetch into a private staging ref first, so the destination only
        // ever moves after the fast-forward decision is made.
        let staging = staging_ref();
        let result = self.publish_staged(&PublishPlan {
            source_path: &source_path,
            source_ref: &source_ref,
            staging: &staging,
            dest_ref,
            old,
            source_tip,
            mode,
        });
        // Gone whether the publish went through or not; a staging ref the
        // fetch never made is not an error.
        let _ = self.git.output(&["update-ref", "-d", &staging], None);
        result
    }

    fn publish_staged(&self, plan: &PublishPlan<'_>) -> Result<PublishOutcome> {
        let PublishPlan {
            source_path,
            source_ref,
            staging,
            dest_ref,
            old,
            source_tip,
            mode,
        } = *plan;
        // From the path, never a named remote: an env clone must never
        // accumulate remote config pointing at host paths its container
        // cannot see.
        let refspec = format!("+{source_ref}:{staging}");
        let source_arg = source_path.to_string_lossy();
        let mut fetch: Vec<&str> = LOCAL_FETCH.to_vec();
        fetch.extend(["--", &source_arg, &refspec]);
        self.git
            .run(&fetch)
            .with_context(|| format!("fetching {source_ref} from {}", source_path.display()))?;

        let new = crate::merge::commit_at(&self.git, staging)?
            .context("fetched tip did not land in the staging ref")?;
        if new != source_tip {
            bail!("source branch moved during publish ({source_tip} → {new})");
        }

        // Each move names the value it expects the ref to hold, so a ref
        // someone else moved since it was read is refused, not overwritten;
        // the empty value is "must not exist yet".
        let message = format!("taste publish from {}", source_path.display());
        let move_from = |expected: &str| {
            self.git.run(&[
                "update-ref",
                "-m",
                &message,
                dest_ref,
                new.as_str(),
                expected,
            ])
        };
        let status = match old {
            None => {
                move_from("").with_context(|| format!("creating {dest_ref}"))?;
                PublishStatus::Created
            }
            Some(old_oid) if crate::merge::is_ancestor(&self.git, old_oid, new)? => {
                move_from(old_oid.as_str()).with_context(|| format!("advancing {dest_ref}"))?;
                PublishStatus::FastForward
            }
            Some(old_oid) => match mode {
                PublishMode::FastForward => PublishStatus::Diverged,
                PublishMode::Force => {
                    move_from(old_oid.as_str())
                        .with_context(|| format!("force-updating {dest_ref}"))?;
                    PublishStatus::Forced
                }
            },
        };
        Ok(PublishOutcome {
            dest_ref: dest_ref.to_string(),
            status,
            old,
            new,
        })
    }

    /// Update: fetch refs from the hub into *this* repository (an environment
    /// clone) as remote-tracking refs.
    ///
    /// This is the `update_from_main` direction. Pass
    /// [`HUB_UPDATE_REFSPECS`] for the standard set; every refspec is checked
    /// to land outside `refs/heads/`, so nothing here can move the branch the
    /// agent has checked out or disturb its working tree. Stale tracking refs
    /// are pruned, so a branch deleted in the hub stops showing up here.
    ///
    /// Returns only the refs that actually moved: those under the
    /// refspecs' destinations, read before the fetch and after it and
    /// compared.
    pub fn update_refs_from(
        &self,
        source_repo: &Path,
        refspecs: &[&str],
    ) -> Result<Vec<RefUpdate>> {
        for spec in refspecs {
            check_tracking_refspec(spec)?;
        }
        let source_path = source_repo
            .canonicalize()
            .with_context(|| format!("resolving {}", source_repo.display()))?;
        // A folder the IDE tracks privately is fetched from that repository.
        let source_path = match crate::clone::open_exactly(&source_path) {
            Ok(_) => source_path,
            Err(_) => crate::private::find_private(&source_path).unwrap_or(source_path),
        };
        // Opening it proves it is a repository before we fetch from it.
        crate::clone::open_exactly(&source_path)
            .with_context(|| format!("opening source repository {}", source_path.display()))?;

        let destinations: Vec<&str> = refspecs
            .iter()
            .filter_map(|spec| spec.trim_start_matches('+').split_once(':'))
            .map(|(_, dst)| dst)
            .collect();
        let before = self.refs_at(&destinations)?;
        let source_arg = source_path.to_string_lossy();
        let mut fetch: Vec<&str> = LOCAL_FETCH.to_vec();
        fetch.extend(["--prune", "--", &source_arg]);
        fetch.extend(refspecs.iter().copied());
        self.git
            .run(&fetch)
            .with_context(|| format!("fetching from {}", source_path.display()))?;
        let after = self.refs_at(&destinations)?;

        let mut names: Vec<&String> = before.keys().chain(after.keys()).collect();
        names.sort();
        names.dedup();
        Ok(names
            .into_iter()
            .filter_map(|name| {
                let old = before.get(name).copied();
                let new = after.get(name).copied();
                (old != new).then(|| RefUpdate {
                    name: name.clone(),
                    old,
                    // A ref pruned away goes to the name of no object, in
                    // the format of the one it held.
                    new: new.unwrap_or_else(|| old.map_or(Oid::ZERO_SHA1, |o| o.zero_like())),
                })
            })
            .collect())
    }

    /// The refs a fetch to the destinations `patterns` (a refspec's right
    /// side, `*` its one glob) may write, each where it points. Symbolic
    /// ones are left out, as a fetch writes none of them:
    /// `refs/remotes/origin/HEAD` follows `origin/main` without being
    /// moved, and an update reports what moved.
    fn refs_at(&self, patterns: &[&str]) -> Result<std::collections::HashMap<String, Oid>> {
        // Listed by the directory each glob sits in and matched here, since
        // `for-each-ref`'s own glob does not cross a `/` and a tracking
        // ref's name may hold several (`origin/agents/env-1/topic`).
        let wanted: Vec<(&str, bool)> = patterns
            .iter()
            .map(|pattern| match pattern.split_once('*') {
                Some((prefix, _)) => (prefix, true),
                None => (*pattern, false),
            })
            .collect();
        let mut args = vec![
            "for-each-ref".to_string(),
            "--format=%(objectname) %(refname) %(symref)".to_string(),
        ];
        for (prefix, glob) in &wanted {
            args.push(if *glob {
                prefix[..prefix.rfind('/').map_or(0, |at| at + 1)].to_string()
            } else {
                prefix.to_string()
            });
        }
        let mut refs = std::collections::HashMap::new();
        for line in self.git.text(&args)?.lines() {
            let mut fields = line.split(' ');
            let (Some(oid), Some(name)) = (fields.next(), fields.next()) else {
                continue;
            };
            if fields.next().is_some_and(|symref| !symref.is_empty()) {
                continue;
            }
            let matched = wanted.iter().any(|(prefix, glob)| {
                if *glob {
                    name.starts_with(prefix)
                } else {
                    name == *prefix
                }
            });
            if matched {
                refs.insert(name.to_string(), Oid::parse(oid)?);
            }
        }
        Ok(refs)
    }

    /// Every configured remote's fetch URL: what a `fetch --all` contacts.
    /// As `git remote -v` gives them under the user's config, as the
    /// transport runs the fetch: the `insteadOf` rewrites of the user's own
    /// `~/.gitconfig` applied beside the repository's
    /// ([`crate::transport::UserGit`]), since these are what the keys a
    /// fetch is offered are chosen for.
    pub fn remote_urls(&self) -> Vec<String> {
        self.user_git().fetch_urls()
    }

    /// Every URL the file tree's Fetch reaches: each remote's (`fetch
    /// --all`), and each cloned submodule's remotes, which its submodule
    /// fetches go to. Deduplicated, in that order. What the keys and the
    /// prompts a fetch may need are prepared for, so a URL left out here
    /// is a fetch that meets its key unprepared — a branch with no
    /// upstream once sent the whole Fetch to the desktop's agent, which
    /// could not ask for a security key's touch (2026-11-14).
    ///
    /// Each as the fetch reaches it: on the parent's host, in the parent's
    /// scheme ([`crate::transport`]), since that is what
    /// [`Self::fetch_all_command`] and the submodules' fetches rewrite it
    /// to. A submodule `.gitmodules` names over SSH, under a parent cloned
    /// over HTTPS, is fetched over HTTPS — listing its SSH URL here asked
    /// for a key's passphrase that nothing then used (2026-12-10).
    pub fn fetch_urls(&self) -> Vec<String> {
        let base = self.base_url();
        let mut urls = self.remote_urls();
        for (_, sub) in self.submodules() {
            if let Some(sub) = GitWorkspace::discover(&self.workdir().join(&sub)) {
                urls.extend(sub.remote_urls());
            }
        }
        let mut seen = std::collections::HashSet::new();
        urls.into_iter()
            .map(|url| crate::transport::aligned(base.as_deref(), &url))
            .filter(|url| seen.insert(url.clone()))
            .collect()
    }

    /// Configured remote names, sorted as `git remote` lists them
    /// (read-only; nothing here creates remotes).
    pub fn remotes(&self) -> Result<Vec<String>> {
        Ok(self
            .git
            .text(&["remote"])?
            .lines()
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// URL of a configured remote, if it has one; an error for a name no
    /// remote has.
    pub fn remote_url(&self, name: &str) -> Result<Option<String>> {
        if !self.remotes()?.iter().any(|remote| remote == name) {
            bail!("no remote named {name}");
        }
        let out = self.git.output(&["remote", "get-url", name], None)?;
        let url = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
        Ok((out.status.success() && !url.is_empty()).then_some(url))
    }

    /// Full ref name HEAD points at, for the "don't move the checked-out
    /// branch" guards. `None` when HEAD is detached or unborn-and-unnamed.
    pub(crate) fn head_ref_name(&self) -> Option<String> {
        // Symbolic even on an unborn branch, which is exactly the case a
        // publish onto refs/heads/main must still refuse.
        let name = self.git.text(&["symbolic-ref", "-q", "HEAD"]).ok()?;
        (!name.is_empty()).then_some(name)
    }
}

/// Whether git takes `name` as a ref name (`git check-ref-format`).
fn valid_ref_name(git: &crate::cli::Git, name: &str) -> bool {
    git.output(&["check-ref-format", name], None)
        .is_ok_and(|out| out.status.success())
}

/// A fetch refspec is safe here only if it writes somewhere that is not a
/// local branch: this repository's checked-out branch and working tree are
/// the agent's, and an update must never move them under it.
fn check_tracking_refspec(spec: &str) -> Result<()> {
    let spec = spec.strip_prefix('+').unwrap_or(spec);
    let Some((_, dst)) = spec.split_once(':') else {
        bail!("refspec {spec} has no destination");
    };
    if dst.is_empty() {
        bail!("refspec {spec} has an empty destination");
    }
    if dst == "HEAD" || dst.starts_with("refs/heads/") {
        bail!("refspec {spec} would write a local branch; updates land in tracking refs only");
    }
    if !dst.starts_with("refs/") {
        bail!("refspec {spec} destination must be a full ref name");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::fixtures::FORMATS;
    use crate::cli::Git;
    use crate::clone_local;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    /// The command, aimed at `dir`, committing as a test author.
    fn git_in(dir: &Path) -> Git {
        Git::exactly(dir, None).author("Test", "test@example.invalid")
    }

    /// `name` written with `content` and committed on whatever is checked
    /// out; the new tip.
    fn commit(dir: &Path, name: &str, content: &str) -> Oid {
        fs::write(dir.join(name), content).unwrap();
        let git = git_in(dir);
        git.run(&["add", name]).unwrap();
        git.run(&["commit", "-q", "-m", name]).unwrap();
        Oid::parse(&git.text(&["rev-parse", "HEAD"]).unwrap()).unwrap()
    }

    fn current_branch(dir: &Path) -> String {
        git_in(dir).text(&["branch", "--show-current"]).unwrap()
    }

    fn ref_of(ws: &GitWorkspace, name: &str) -> Option<Oid> {
        crate::merge::ref_target(ws.git(), name).unwrap()
    }

    /// A hub in `format` with one commit, plus an env clone of it.
    fn hub_and_clone(
        format: &str,
    ) -> (tempfile::TempDir, GitWorkspace, tempfile::TempDir, PathBuf) {
        let hub_dir = tempfile::tempdir().unwrap();
        git_in(hub_dir.path())
            .run(&["init", "-q", &format!("--object-format={format}")])
            .unwrap();
        commit(hub_dir.path(), "base", "base\n");
        let clone_dir = tempfile::tempdir().unwrap();
        let clone_path = clone_dir.path().join("env/repo");
        clone_local(hub_dir.path(), &clone_path).unwrap();
        let hub = GitWorkspace::discover(hub_dir.path()).unwrap();
        (hub_dir, hub, clone_dir, clone_path)
    }

    /// The remotes, each one's URL, and every fetch URL, as git keeps
    /// them; an unknown remote is an error rather than a URL-less one.
    #[test]
    fn remotes_and_their_urls_are_read_as_git_has_them() {
        for format in FORMATS {
            let repo = crate::cli::fixtures::repository(format);
            let git = git_in(repo.path());
            git.run(&["remote", "add", "origin", "git@github.com:example/app.git"])
                .unwrap();
            git.run(&["remote", "add", "fork", "ssh://git@example.org/me/app.git"])
                .unwrap();
            let ws = GitWorkspace::discover(repo.path()).unwrap();
            assert_eq!(ws.remotes().unwrap(), ["fork", "origin"], "{format}");
            assert_eq!(
                ws.remote_url("origin").unwrap().as_deref(),
                Some("git@github.com:example/app.git")
            );
            assert!(ws.remote_url("upstream").is_err());
            assert_eq!(
                ws.remote_urls(),
                [
                    "ssh://git@example.org/me/app.git",
                    "git@github.com:example/app.git",
                ]
            );
            assert_eq!(ws.head_ref_name().as_deref(), Some("refs/heads/main"));
            git.run(&["checkout", "-q", "--detach"]).unwrap();
            assert_eq!(ws.head_ref_name(), None, "a detached HEAD names no branch");
        }
    }

    /// The parent's remotes and a submodule's, each URL once.
    #[test]
    fn a_fetch_reaches_every_remote_and_each_submodules_once() {
        for format in FORMATS {
            let repo = crate::cli::fixtures::repository(format);
            let git = git_in(repo.path());
            // No upstream for the branch: what a fetch reaches is still
            // every remote, which is what the keys are prepared for.
            git.run(&["remote", "add", "origin", "git@github.com:example/app.git"])
                .unwrap();
            git.run(&["remote", "add", "fork", "ssh://git@example.org/me/app.git"])
                .unwrap();
            fs::write(
                repo.path().join(".gitmodules"),
                "[submodule \"lib\"]\n\tpath = lib\n\turl = git@github.com:example/lib.git\n",
            )
            .unwrap();
            let lib = repo.path().join("lib");
            fs::create_dir(&lib).unwrap();
            let sub = git_in(&lib);
            sub.run(&["init", "-q", &format!("--object-format={format}")])
                .unwrap();
            sub.run(&["remote", "add", "origin", "git@github.com:example/lib.git"])
                .unwrap();
            // The same URL as the parent's fork: listed once.
            sub.run(&["remote", "add", "mine", "ssh://git@example.org/me/app.git"])
                .unwrap();
            let ws = GitWorkspace::discover(repo.path()).unwrap();
            assert_eq!(
                ws.fetch_urls(),
                [
                    "ssh://git@example.org/me/app.git",
                    "git@github.com:example/app.git",
                    "git@github.com:example/lib.git",
                ],
                "{format}"
            );
        }
    }

    /// A parent cloned over HTTPS, as `gh repo clone` leaves it, whose
    /// submodule `.gitmodules` names over SSH on the same host: the fetch
    /// reaches the submodule over HTTPS, so no SSH URL is listed for keys
    /// to be loaded for. A remote on another host stays as it is.
    #[test]
    fn a_submodule_on_the_parents_host_is_listed_in_the_parents_scheme() {
        for format in FORMATS {
            let repo = crate::cli::fixtures::repository(format);
            let git = git_in(repo.path());
            git.run(&[
                "remote",
                "add",
                "origin",
                "https://github.com/example/app.git",
            ])
            .unwrap();
            fs::write(
                repo.path().join(".gitmodules"),
                "[submodule \"lib\"]\n\tpath = lib\n\turl = git@github.com:example/lib.git\n",
            )
            .unwrap();
            let lib = repo.path().join("lib");
            fs::create_dir(&lib).unwrap();
            let sub = git_in(&lib);
            sub.run(&["init", "-q", &format!("--object-format={format}")])
                .unwrap();
            sub.run(&["remote", "add", "origin", "git@github.com:example/lib.git"])
                .unwrap();
            sub.run(&[
                "remote",
                "add",
                "elsewhere",
                "git@gitlab.com:example/lib.git",
            ])
            .unwrap();
            let ws = GitWorkspace::discover(repo.path()).unwrap();
            assert_eq!(
                ws.fetch_urls(),
                [
                    "https://github.com/example/app.git",
                    "git@gitlab.com:example/lib.git",
                    "https://github.com/example/lib.git",
                ],
                "{format}"
            );
        }
    }

    const AGENT_REF: &str = "refs/heads/agents/env-1/topic";

    #[test]
    fn publish_creates_then_is_unchanged_then_fast_forwards() {
        for format in FORMATS {
            let (_hub_dir, hub, _clone_dir, clone_path) = hub_and_clone(format);
            let first = commit(&clone_path, "work", "one\n");
            let branch = current_branch(&clone_path);

            let created = hub
                .publish_from(&clone_path, &branch, AGENT_REF, PublishMode::FastForward)
                .unwrap();
            assert_eq!(created.status, PublishStatus::Created, "{format}");
            assert_eq!(created.old, None);
            assert_eq!(created.new, first);
            assert!(created.updated());
            assert_eq!(ref_of(&hub, AGENT_REF), Some(first));

            let again = hub
                .publish_from(&clone_path, &branch, AGENT_REF, PublishMode::FastForward)
                .unwrap();
            assert_eq!(again.status, PublishStatus::Unchanged);
            assert!(!again.updated());

            let second = commit(&clone_path, "work", "two\n");
            let ff = hub
                .publish_from(&clone_path, &branch, AGENT_REF, PublishMode::FastForward)
                .unwrap();
            assert_eq!(ff.status, PublishStatus::FastForward);
            assert_eq!(ff.old, Some(first));
            assert_eq!(ff.new, second);
            assert_eq!(ref_of(&hub, AGENT_REF), Some(second));
        }
    }

    #[test]
    fn publish_reports_divergence_and_force_overwrites() {
        for format in FORMATS {
            let (_hub_dir, hub, _clone_dir, clone_path) = hub_and_clone(format);
            let branch = current_branch(&clone_path);
            let first = commit(&clone_path, "work", "one\n");
            hub.publish_from(&clone_path, &branch, AGENT_REF, PublishMode::FastForward)
                .unwrap();

            // Rewrite history in the clone: reset to base, commit
            // differently.
            git_in(&clone_path)
                .run(&["reset", "-q", "--hard", "HEAD~1"])
                .unwrap();
            let rewritten = commit(&clone_path, "work", "rewritten\n");
            assert_ne!(rewritten, first);

            let diverged = hub
                .publish_from(&clone_path, &branch, AGENT_REF, PublishMode::FastForward)
                .unwrap();
            assert_eq!(diverged.status, PublishStatus::Diverged, "{format}");
            assert!(diverged.needs_force());
            assert!(!diverged.updated());
            assert_eq!(
                ref_of(&hub, AGENT_REF),
                Some(first),
                "divergence must not clobber"
            );

            let forced = hub
                .publish_from(&clone_path, &branch, AGENT_REF, PublishMode::Force)
                .unwrap();
            assert_eq!(forced.status, PublishStatus::Forced);
            assert_eq!(forced.old, Some(first));
            assert_eq!(ref_of(&hub, AGENT_REF), Some(rewritten));
        }
    }

    #[test]
    fn publish_rejects_a_missing_source_branch() {
        for format in FORMATS {
            let (_hub_dir, hub, _clone_dir, clone_path) = hub_and_clone(format);
            let err = hub
                .publish_from(
                    &clone_path,
                    "no-such-topic",
                    AGENT_REF,
                    PublishMode::FastForward,
                )
                .unwrap_err()
                .to_string();
            assert!(err.contains("refs/heads/no-such-topic"), "{err}");
            assert_eq!(ref_of(&hub, AGENT_REF), None);
        }
    }

    /// A source that is a folder inside a repository rather than one is
    /// refused, not read as the repository around it.
    #[test]
    fn publish_rejects_a_source_that_is_not_a_repository_of_its_own() {
        for format in FORMATS {
            let (_hub_dir, hub, _clone_dir, clone_path) = hub_and_clone(format);
            let inside = clone_path.join("sub");
            fs::create_dir(&inside).unwrap();
            let branch = current_branch(&clone_path);
            assert!(
                hub.publish_from(&inside, &branch, AGENT_REF, PublishMode::FastForward)
                    .is_err(),
                "{format}"
            );
            assert_eq!(ref_of(&hub, AGENT_REF), None);
        }
    }

    #[test]
    fn publish_rejects_bad_destinations() {
        for format in FORMATS {
            let (_hub_dir, hub, _clone_dir, clone_path) = hub_and_clone(format);
            let branch = current_branch(&clone_path);
            commit(&clone_path, "work", "one\n");

            for dest in ["agents/env/topic", "HEAD", "refs/heads/bad name"] {
                assert!(
                    hub.publish_from(&clone_path, &branch, dest, PublishMode::FastForward)
                        .is_err(),
                    "{dest} should be refused"
                );
            }

            // The hub's own checked-out branch is the one ref publish must
            // never move: the user's index and worktree describe it.
            let head = hub.head_ref_name().unwrap();
            let err = hub
                .publish_from(&clone_path, &branch, &head, PublishMode::Force)
                .unwrap_err()
                .to_string();
            assert!(err.contains("checked-out"), "{err}");
        }
    }

    /// Plant every hook `git` would run on a fetch between these two repos,
    /// each touching `marker`, plus the `uploadpack.packObjectsHook` config
    /// escape hatch. None of them may run: that is the property the whole
    /// mediated-publish design rests on.
    fn plant_hooks(repo_dir: &Path, marker: &Path) {
        let hooks = repo_dir.join(".git/hooks");
        fs::create_dir_all(&hooks).unwrap();
        let script = format!("#!/bin/sh\ntouch {}\n", marker.display());
        for hook in [
            "pre-receive",
            "update",
            "post-receive",
            "post-update",
            "reference-transaction",
            "post-upload-pack",
            "pre-push",
            "post-checkout",
            "post-merge",
            "fsmonitor-watchman",
        ] {
            let path = hooks.join(hook);
            fs::write(&path, &script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let git = git_in(repo_dir);
        let command = format!("touch {}", marker.display());
        git.run(&["config", "uploadpack.packObjectsHook", &command])
            .unwrap();
        git.run(&["config", "core.fsmonitor", &command]).unwrap();
    }

    #[test]
    fn publish_runs_no_hooks_and_leaves_no_staging_refs() {
        for format in FORMATS {
            let (hub_dir, hub, _clone_dir, clone_path) = hub_and_clone(format);
            let marker = hub_dir.path().join("hook-ran");
            // Both sides: the destination we write, and the untrusted
            // source we read from.
            plant_hooks(hub_dir.path(), &marker);
            plant_hooks(&clone_path, &marker);

            let branch = current_branch(&clone_path);
            commit(&clone_path, "work", "one\n");
            let outcome = hub
                .publish_from(&clone_path, &branch, AGENT_REF, PublishMode::FastForward)
                .unwrap();
            assert_eq!(outcome.status, PublishStatus::Created, "{format}");

            assert!(
                !marker.exists(),
                "a hook or a configured command of either repository ran"
            );
            let staging = hub
                .git()
                .text(&["for-each-ref", "--format=%(refname)", "refs/taste/staging/"])
                .unwrap();
            assert!(staging.is_empty(), "staging refs left behind: {staging}");
            // No remote config accumulated either: publish fetches from a
            // path, never a named remote.
            assert_eq!(hub.remotes().unwrap(), Vec::<String>::new());
        }
    }

    #[test]
    fn update_brings_hub_branches_and_agent_refs_without_touching_the_worktree() {
        for format in FORMATS {
            let (hub_dir, hub, _clone_dir, clone_path) = hub_and_clone(format);
            let env = GitWorkspace::discover(&clone_path).unwrap();

            // The agent has uncommitted work and a checked-out branch.
            let dirty = clone_path.join("scratch.txt");
            fs::write(&dirty, "half-finished\n").unwrap();
            let env_head_before = ref_of(&env, &env.head_ref_name().unwrap());

            // The hub gains a branch and a published agent branch (from a
            // second environment, as the orchestrator flow has it).
            let hub_tip = commit(hub_dir.path(), "hub-work", "hub\n");
            let hub_branch = current_branch(hub_dir.path());
            hub.git()
                .run(&["update-ref", AGENT_REF, hub_tip.as_str()])
                .unwrap();

            let updates = env
                .update_refs_from(hub_dir.path(), HUB_UPDATE_REFSPECS)
                .unwrap();
            let names: Vec<&str> = updates.iter().map(|u| u.name.as_str()).collect();
            assert!(
                names.contains(&"refs/remotes/origin/agents/env-1/topic"),
                "agents/* must come along: {names:?}"
            );
            assert!(
                names.contains(&format!("refs/remotes/origin/{hub_branch}").as_str()),
                "{names:?}"
            );
            assert!(
                !names.contains(&"refs/remotes/origin/HEAD"),
                "a symbolic ref moves with its target and is not reported: {names:?}"
            );
            let created = updates
                .iter()
                .find(|u| u.name == "refs/remotes/origin/agents/env-1/topic")
                .unwrap();
            assert!(created.created(), "{created:?}");
            assert_eq!(created.new, hub_tip);
            assert_eq!(
                ref_of(&env, "refs/remotes/origin/agents/env-1/topic"),
                Some(hub_tip)
            );

            // Untouched: checked-out branch, working tree, index.
            assert_eq!(
                ref_of(&env, &env.head_ref_name().unwrap()),
                env_head_before,
                "the env's own branch must not move"
            );
            assert_eq!(fs::read_to_string(&dirty).unwrap(), "half-finished\n");
            assert_eq!(
                fs::read_to_string(clone_path.join("base")).unwrap(),
                "base\n"
            );

            // Second update with nothing new reports nothing.
            assert!(env
                .update_refs_from(hub_dir.path(), HUB_UPDATE_REFSPECS)
                .unwrap()
                .is_empty());

            // A branch deleted in the hub is pruned from the tracking refs.
            hub.git().run(&["update-ref", "-d", AGENT_REF]).unwrap();
            let pruned = env
                .update_refs_from(hub_dir.path(), HUB_UPDATE_REFSPECS)
                .unwrap();
            let gone = pruned
                .iter()
                .find(|u| u.name == "refs/remotes/origin/agents/env-1/topic")
                .unwrap_or_else(|| panic!("{pruned:?}"));
            assert!(gone.pruned());
            assert_eq!(gone.old, Some(hub_tip));
            assert_eq!(gone.new.as_str().len(), hub_tip.as_str().len());
            assert_eq!(ref_of(&env, "refs/remotes/origin/agents/env-1/topic"), None);
        }
    }

    #[test]
    fn update_refuses_refspecs_that_would_write_local_branches() {
        for format in FORMATS {
            let (hub_dir, _hub, _clone_dir, clone_path) = hub_and_clone(format);
            let env = GitWorkspace::discover(&clone_path).unwrap();
            for spec in [
                "+refs/heads/*:refs/heads/*",
                "refs/heads/main:HEAD",
                "refs/heads/main",
                "+refs/heads/*:origin/*",
            ] {
                assert!(
                    env.update_refs_from(hub_dir.path(), &[spec]).is_err(),
                    "{spec} should be refused"
                );
            }
        }
    }

    #[test]
    fn update_runs_no_hooks_in_the_source_repository() {
        for format in FORMATS {
            let (hub_dir, _hub, _clone_dir, clone_path) = hub_and_clone(format);
            let marker = hub_dir.path().join("hook-ran");
            plant_hooks(hub_dir.path(), &marker);
            plant_hooks(&clone_path, &marker);
            commit(hub_dir.path(), "hub-work", "hub\n");

            let env = GitWorkspace::discover(&clone_path).unwrap();
            env.update_refs_from(hub_dir.path(), HUB_UPDATE_REFSPECS)
                .unwrap();
            assert!(!marker.exists(), "no hook may run on either side: {format}");
        }
    }
}
