//! The environment branch of record, and the one mergedness fact.
//!
//! **Strictly one branch per environment.** An environment is a clone, a
//! container, an agent session and a unit of review; giving it more than one
//! branch means the thing the user merges is no longer the thing they
//! destroy. So the branch name is *derived* from the environment id and
//! nothing chooses it — [`env_branch`] is the whole naming policy, and
//! publishing twice moves that one ref rather than growing a second.
//!
//! This replaces the `agents/<env>/<topic>` generation, in which one
//! environment could publish any number of topic branches and review was a
//! list of refs rather than a list of environments. Those branches are a
//! **dead generation**: nothing writes them, nothing migrates them, and
//! [`GitWorkspace::dead_generation_branches`] reports them so a user with
//! some left over is told rather than silently ignored (alpha rules — see
//! docs/ENVIRONMENTS.md).
//!
//! The second thing here is [`Mergedness`]: "is this branch's work already
//! in the merge target". It is one query the review surfaces ask in
//! several places that must never disagree, so it is one function, not
//! several implementations of `ahead == 0`.
//!
//! The third is how a branch is *read*: [`GitWorkspace::changed_since_base`]
//! lists what one branch changed against its merge base. It works in the
//! object database — no checkout, no working tree — so reading another
//! environment's branch never disturbs the user's own edits.
//!
//! Nothing here writes. Reviewing is reading; merging and rejecting are
//! separate, explicit calls the user makes ([`crate::merge`],
//! [`crate::GitWorkspace::delete_ref`]).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::cli::Git;
use crate::mediate::{PublishMode, PublishOutcome};
use crate::refs::{BranchInfo, BranchRelation};
use crate::relation::{
    ahead_behind_of, commit_oid, empty_tree, is_ancestor, merge_base_oid, raw_changes, read_blobs,
    ref_oid,
};
use crate::GitWorkspace;
use crate::Oid;
use anyhow::{bail, Context, Result};

/// Where environment branches of record live. One prefix, everywhere.
pub const ENV_BRANCH_PREFIX: &str = "agents/";

/// The branch of record for an environment: `agents/<env>`.
///
/// Deterministic and total — there is no per-publish naming decision to
/// make, which is exactly the property that lets the review surfaces key
/// on the environment instead of on whatever an agent felt like calling its
/// work today.
pub fn env_branch(env: &str) -> String {
    format!("{ENV_BRANCH_PREFIX}{env}")
}

/// ...as a full ref name.
pub fn env_branch_ref(env: &str) -> String {
    format!("refs/heads/{}", env_branch(env))
}

/// The environment a branch of record belongs to, or `None` when the name
/// is not one.
///
/// A nested name (`agents/calm-1/topic`) answers `None` on purpose: that is
/// the dead generation, and calling it "calm-1's branch" would let a stale
/// ref masquerade as the one the review surfaces track.
pub fn env_of_branch(branch: &str) -> Option<&str> {
    let rest = branch
        .strip_prefix("refs/heads/")
        .unwrap_or(branch)
        .strip_prefix(ENV_BRANCH_PREFIX)?;
    (!rest.is_empty() && !rest.contains('/')).then_some(rest)
}

impl GitWorkspace {
    /// Reject an environment id that could not be half of a ref name.
    ///
    /// Environment ids are already validated where they are minted
    /// (`taste_core::EnvironmentId`), but this crate takes strings and
    /// refuses to build a ref name it has not looked at; git says whether
    /// the name it makes is a valid one.
    fn check_env(&self, env: &str) -> Result<()> {
        if env.is_empty() {
            bail!("an environment branch needs an environment id");
        }
        if env.contains('/') {
            bail!(
                "environment id {env:?} contains '/', which would nest it under another env's branch"
            );
        }
        let valid = self
            .git()
            .output(&["check-ref-format", &env_branch_ref(env)], None)
            .is_ok_and(|out| out.status.success());
        if !valid {
            bail!("environment id {env:?} does not make a valid branch name");
        }
        Ok(())
    }
}

/// One branch checked against a merge target — the whole of "is this work
/// already in".
///
/// The single mergedness fact in the codebase: the review surfaces ask it
/// about an environment's branch to say whether its work has landed. Two
/// answers to that question is one answer too many.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mergedness {
    /// The branch this is about, as a short name.
    pub branch: String,
    /// What was actually compared: the branch's tip, `None` when the
    /// branch is gone.
    pub checked: Option<Oid>,
    /// Commits the branch has that the target does not.
    pub ahead: usize,
    /// Commits the target has that the branch does not. Zero means the
    /// target can fast-forward to the branch, which is the only merge the
    /// review flow performs ([`GitWorkspace::fast_forward_branch`]).
    pub behind: usize,
    /// `ahead == 0` — everything on it is reachable from the target.
    ///
    /// Note what this does NOT assume: a target that is force-moved
    /// backwards stops containing the work, and this goes back to `false`.
    /// Mergedness is a query about the repository as it is now, never a
    /// latch.
    pub merged: bool,
    /// Why the answer is what it is, when that needs saying.
    pub note: Option<String>,
}

impl GitWorkspace {
    /// Is `branch`'s work already reachable from `target`? A branch that is
    /// gone is not a yes: there is nothing left to look at.
    pub fn mergedness(&self, branch: &str, target: &str) -> Result<Mergedness> {
        let repo = self.git();
        let short = branch.strip_prefix("refs/heads/").unwrap_or(branch);
        let checked = ref_oid(repo, &as_head_ref(short));
        let Some(tip) = checked else {
            return Ok(Mergedness {
                branch: short.to_string(),
                checked: None,
                ahead: 0,
                behind: 0,
                merged: false,
                note: Some("the branch is gone, so its mergedness cannot be verified".to_string()),
            });
        };
        let target_tip = commit_oid(repo, target).with_context(|| format!("resolving {target}"))?;
        let (ahead, behind) = ahead_behind_of(repo, tip.as_str(), target_tip.as_str())
            .with_context(|| format!("comparing {short} with {target}"))?;
        Ok(Mergedness {
            branch: short.to_string(),
            checked,
            ahead,
            behind,
            merged: ahead == 0,
            // The only note is the branch being gone, which is not this
            // case: a note explaining a fallback would be noise once the
            // answer is yes, and there is no fallback.
            note: None,
        })
    }

    /// An environment's branch of record, checked against `target`. `None`
    /// when the environment has never published.
    pub fn env_mergedness(&self, env: &str, target: &str) -> Result<Option<Mergedness>> {
        self.check_env(env)?;
        let branch = env_branch(env);
        if ref_oid(self.git(), &env_branch_ref(env)).is_none() {
            return Ok(None);
        }
        self.mergedness(&branch, target).map(Some)
    }
}

/// One environment's published work, as the review list renders it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvBranch {
    /// The environment id, from the branch name.
    pub env: String,
    pub branch: BranchInfo,
    pub relation: BranchRelation,
}

impl EnvBranch {
    /// Nothing on this branch the target does not already have.
    pub fn merged(&self) -> bool {
        self.relation.ahead == 0
    }
}

/// What one file did between the merge base and a branch's tip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    Other,
}

impl ChangeKind {
    /// One-character badge, matching the changed-files list's vocabulary.
    pub fn badge(self) -> &'static str {
        match self {
            ChangeKind::Added => "A",
            ChangeKind::Modified => "M",
            ChangeKind::Deleted => "D",
            ChangeKind::Renamed => "R",
            ChangeKind::Other => "",
        }
    }
}

/// One row of a review's changed-files list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    /// Repository-relative path, as the branch leaves it (the new side of
    /// a rename).
    pub path: PathBuf,
    pub kind: ChangeKind,
}

/// One file's two sides in a review: what the merge base has, and what the
/// branch made of it.
///
/// The left side is the **merge base**, exactly as
/// [`GitWorkspace::changed_since_base`] uses it. That is not a detail: a
/// diff that disagreed with the list it was opened from would be worse
/// than no diff at all, and diffing against the target's *tip* would show
/// every commit the user made in the meantime as the agent deleting their
/// work.
///
/// Both sides come out of the object database. Reviewing a branch checks
/// nothing out and touches no working tree, which is the whole reason a
/// review can be read while the user has uncommitted edits of their own —
/// the bug this replaces was showing exactly those edits instead of the
/// agent's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewBlobs {
    /// The merge base's text. `None` when the branch added the file.
    pub base: Option<String>,
    /// The branch tip's text. `None` when the branch deleted the file.
    pub head: Option<String>,
    /// A side that is present but not valid UTF-8. Both texts read `None`
    /// then: there is nothing to show as lines, and mojibake is not a
    /// diff.
    pub binary: bool,
}

impl ReviewBlobs {
    /// Neither side has the file — the path is not in this review at all.
    pub fn absent(&self) -> bool {
        !self.binary && self.base.is_none() && self.head.is_none()
    }
}

impl GitWorkspace {
    /// The two sides of one reviewed file: the merge base's blob and the
    /// branch's blob.
    ///
    /// `path` is repository-relative. A path missing from a side is `None`
    /// there rather than an error — that is what an added or deleted file
    /// looks like, and the review list offers both.
    pub fn review_blobs(&self, branch: &str, base: &str, path: &Path) -> Result<ReviewBlobs> {
        let repo = self.git();
        let tip = commit_oid(repo, branch).with_context(|| format!("resolving {branch}"))?;
        // Unrelated histories have no merge base; the honest left side is
        // then nothing on either side of the file.
        let base_commit = merge_base_oid(repo, branch, base)?;

        // Both sides in one `cat-file --batch`: a path missing from a
        // side, or a directory or a submodule there, is `None`.
        let path = path.to_string_lossy();
        let mut specs = vec![format!("{tip}:{path}")];
        specs.extend(base_commit.map(|oid| format!("{oid}:{path}")));
        let mut blobs = read_blobs(repo, &specs)
            .with_context(|| format!("reading {path} at {branch}"))?
            .into_iter();
        let head_bytes = blobs.next().flatten();
        let base_bytes = blobs.next().flatten();

        let unreadable =
            |bytes: &Option<Vec<u8>>| bytes.as_deref().is_some_and(|b| str::from_utf8(b).is_err());
        if unreadable(&base_bytes) || unreadable(&head_bytes) {
            return Ok(ReviewBlobs {
                base: None,
                head: None,
                binary: true,
            });
        }
        // Both sides are known-good UTF-8 by the check above.
        Ok(ReviewBlobs {
            base: base_bytes.and_then(|b| String::from_utf8(b).ok()),
            head: head_bytes.and_then(|b| String::from_utf8(b).ok()),
            binary: false,
        })
    }
}

impl GitWorkspace {
    /// Every environment branch of record in this checkout, with its
    /// relation to `target` — the review list, as data.
    ///
    /// Nested `agents/<x>/<y>` names are not here: they are the dead
    /// generation, reported by [`GitWorkspace::dead_generation_branches`].
    pub fn env_branches(&self, target: &str) -> Result<Vec<EnvBranch>> {
        let mut out = Vec::new();
        for branch in self.branches_matching(ENV_BRANCH_PREFIX)? {
            let Some(env) = env_of_branch(&branch.name) else {
                continue;
            };
            let env = env.to_string();
            let relation = self
                .relation_to(&branch.name, target)
                .with_context(|| format!("comparing {} with {target}", branch.name))?;
            out.push(EnvBranch {
                env,
                branch,
                relation,
            });
        }
        out.sort_by(|a, b| a.env.cmp(&b.env));
        Ok(out)
    }

    /// What `branch` changed since it forked from `base`: the file list a
    /// review row opens.
    ///
    /// Against the merge base, not against `base`'s tip — otherwise every
    /// commit the user made in the meantime would show up as the agent
    /// having deleted their work. Unrelated histories diff against the
    /// empty tree, which is the honest reading of "everything on it is new".
    pub fn changed_since_base(&self, branch: &str, base: &str) -> Result<Vec<ChangedFile>> {
        let repo = self.git();
        let tip = commit_oid(repo, branch).with_context(|| format!("resolving {branch}"))?;
        let from = match merge_base_oid(repo, branch, base)? {
            Some(oid) => oid.to_string(),
            None => empty_tree(repo)?,
        };
        // Without rename detection: a rename is a delete and an add, as the
        // list has always shown it, and each path is one row.
        let out = repo
            .run(&[
                "diff-tree",
                "-r",
                "-z",
                "--raw",
                "--no-renames",
                &from,
                tip.as_str(),
            ])
            .context("diffing the branch against its merge base")?;

        // A BTreeSet keys the list by path: the review list wants one row
        // per file.
        let mut seen = BTreeSet::new();
        let mut files = Vec::new();
        for change in raw_changes(&out) {
            let kind = match change.status {
                'A' | 'C' => ChangeKind::Added,
                'D' => ChangeKind::Deleted,
                'R' => ChangeKind::Renamed,
                'M' | 'T' => ChangeKind::Modified,
                _ => ChangeKind::Other,
            };
            let path = PathBuf::from(change.path);
            if seen.insert(path.clone()) {
                files.push(ChangedFile { path, kind });
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    /// Branches left over from the `agents/<env>/<topic>` generation.
    ///
    /// Alpha rules: nothing migrates these. They are reported so a user who
    /// has some is told what they are and can merge or delete them by hand,
    /// rather than finding refs that no view accounts for.
    pub fn dead_generation_branches(&self) -> Result<Vec<BranchInfo>> {
        Ok(self
            .branches_matching(ENV_BRANCH_PREFIX)?
            .into_iter()
            .filter(|b| env_of_branch(&b.name).is_none())
            .collect())
    }

    /// Publish: move `env`'s branch of record in this checkout (the hub) to
    /// what the environment's clone has.
    ///
    /// This is the whole of publish. There is no topic and no second
    /// branch: the destination is [`env_branch_ref`] and every publish from
    /// this environment moves that one ref. `source_branch` is the branch in
    /// the clone to take (`None` = whatever its HEAD is on), and the
    /// fast-forward/divergence/force semantics are
    /// [`GitWorkspace::publish_from`]'s unchanged — host-side libgit2, no
    /// hooks, no working tree touched on either side.
    pub fn publish_env(
        &self,
        source_repo: &Path,
        source_branch: Option<&str>,
        env: &str,
        mode: PublishMode,
    ) -> Result<PublishOutcome> {
        self.check_env(env)?;
        let dest = env_branch_ref(env);

        // A leftover `agents/<env>/<topic>` makes `agents/<env>` unwritable
        // — git cannot hold a ref and a directory of the same name — so say
        // that in words rather than letting libgit2 report a lock failure.
        let nested = format!("{}/", env_branch(env));
        let blocking: Vec<String> = self
            .branches_matching(&nested)?
            .into_iter()
            .map(|b| b.name)
            .collect();
        if !blocking.is_empty() {
            bail!(
                "cannot publish to {dest}: this checkout still holds {} from the \
                 agents/<env>/<topic> generation, and git cannot have both a branch and a \
                 directory of that name. Those branches are dead — merge or delete them \
                 (git branch -D {}) and publish again.",
                blocking.join(", "),
                blocking.join(" "),
            );
        }

        let branch = match source_branch {
            Some(branch) => branch.to_string(),
            None => head_branch_of(source_repo)?,
        };
        self.publish_from(source_repo, &branch, &dest, mode)
    }
}

/// Whether an environment's branch could be reviewed and merged as it
/// stands — before anything is published.
///
/// Review merges are fast-forward only ([`GitWorkspace::fast_forward_branch`]),
/// so a `publish { ready: true }` is a promise that the target's every
/// commit is already on the branch. This asks that question in the
/// **clone**, where the branch lives, against the target tip the hub
/// holds — so a refusal moves nothing, and an agent that has not fetched
/// the target's current tip is told that rather than told it is behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishReadiness {
    /// The target can fast-forward to the branch: `ahead` commits, none
    /// missing.
    FastForward { ahead: usize },
    /// The target has `behind` commits the branch lacks; a rebase is
    /// needed before the branch can be reviewed.
    Behind { ahead: usize, behind: usize },
    /// The clone does not have the target's current tip at all — it has
    /// not fetched since the target moved — so nothing can be said about
    /// the history until it does.
    TargetUnseen,
}

impl GitWorkspace {
    /// Is `source_branch` in the clone at `source_repo` a fast-forward of
    /// `target` in this repository? `None` for the branch means whatever
    /// the clone has checked out, as [`GitWorkspace::publish_env`] takes it.
    pub fn publish_readiness(
        &self,
        source_repo: &Path,
        source_branch: Option<&str>,
        target: &str,
    ) -> Result<PublishReadiness> {
        let target_tip = commit_oid(self.git(), target)
            .with_context(|| format!("{target} does not name a commit in the user's checkout"))?;
        let branch = match source_branch {
            Some(branch) => branch.to_string(),
            None => head_branch_of(source_repo)?,
        };
        let branch_ref = if branch.starts_with("refs/") {
            branch.clone()
        } else {
            format!("refs/heads/{branch}")
        };
        let clone = Git::exactly(source_repo, None);
        let tip = commit_oid(&clone, &branch_ref).with_context(|| {
            format!(
                "{branch_ref} does not name a commit in {}",
                source_repo.display()
            )
        })?;
        // A target tip the clone cannot name — in another object format, or
        // not fetched since the target moved — is one it has not seen.
        let seen = clone
            .output(
                &["cat-file", "-e", &format!("{target_tip}^{{commit}}")],
                None,
            )
            .is_ok_and(|out| out.status.success());
        if !seen {
            return Ok(PublishReadiness::TargetUnseen);
        }
        let (ahead, behind) = ahead_behind_of(&clone, tip.as_str(), target_tip.as_str())
            .with_context(|| format!("comparing {branch} with {target}"))?;
        Ok(if behind == 0 {
            PublishReadiness::FastForward { ahead }
        } else {
            PublishReadiness::Behind { ahead, behind }
        })
    }
}

/// Whether a diverged `ready: true` publish is the rebase the readiness
/// gate asked for — the same change, rebuilt on the target's tip — and so
/// may move the branch of record without asking the user.
///
/// The publish rule says nothing the user can already see is overwritten
/// without their yes. The readiness rule says a `ready: true` branch must
/// be a fast-forward of the target. An agent that checkpoints, falls
/// behind, and rebases is caught between them: the rebase is what the
/// second rule demanded, and the first rule then asks the user whether
/// the agent may have done it. That question was answered when the rule
/// was set — so this recognises the exact shape and answers it (David,
/// 2026-09-16: "You should definitely allow envs to publish w/ force push
/// for this scenario"). The shape is tight on purpose: the old tip was
/// behind the target, the new tip is a fast-forward of it, and the change
/// each carries against its own merge base with the target is identical,
/// compared by patch id. A rebase that also resolved a conflict, or edited
/// anything on the way, fails the last check and still asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebasedPublish {
    /// The rewrite is the gate's own: the same change on the target's tip.
    SameChange,
    /// The old tip already contained the target, so nothing asked for a
    /// rebase; this is a history rewrite of some other kind.
    NotBehind,
    /// The new tip is not a fast-forward of the target, so it is not the
    /// rebase the gate asked for either.
    NotFastForward,
    /// Rebased onto the target, but the change itself is different.
    ContentChanged,
    /// One of the tips shares no history with the target.
    Unrelated,
}

impl RebasedPublish {
    pub fn accepted(self) -> bool {
        self == RebasedPublish::SameChange
    }

    /// Why it was not accepted, for the refusal the agent reads.
    pub fn reason(self) -> &'static str {
        match self {
            RebasedPublish::SameChange => "the same change, rebased onto the target",
            RebasedPublish::NotBehind => {
                "the published tip already contained the target, so this rewrite is not the \
                 rebase the ready gate asks for"
            }
            RebasedPublish::NotFastForward => {
                "the new tip is not a fast-forward of the target, so it is not the rebase \
                 the ready gate asks for"
            }
            RebasedPublish::ContentChanged => {
                "the change itself differs from what was published — a rebase that also \
                 edited something, or resolved a conflict — so it is not a pure rebase"
            }
            RebasedPublish::Unrelated => "one of the tips shares no history with the target",
        }
    }
}

impl GitWorkspace {
    /// Is moving the branch of record from `old` to `new` the rebase the
    /// readiness gate asked for, against `target`? Both tips must be in
    /// this repository's object database — which, after a publish attempt,
    /// they are: the fetch lands the objects whether or not the ref moved.
    pub fn rebased_publish(&self, old: Oid, new: Oid, target: &str) -> Result<RebasedPublish> {
        let repo = self.git();
        let target_tip =
            commit_oid(repo, target).with_context(|| format!("{target} does not name a commit"))?;
        if old == target_tip || is_ancestor(repo, target_tip, old)? {
            return Ok(RebasedPublish::NotBehind);
        }
        if new != target_tip && !is_ancestor(repo, target_tip, new)? {
            return Ok(RebasedPublish::NotFastForward);
        }
        // The change a tip carries against its merge base with the target,
        // as the patch id names it: the same for two diffs that are the
        // same, whatever their parents. A diff of nothing has no id, and
        // two of them are the same.
        let change_of = |tip: Oid| -> Result<Option<String>> {
            let Some(base) = merge_base_oid(repo, tip.as_str(), target_tip.as_str())? else {
                return Ok(None);
            };
            let patch = repo.run(&[
                "diff-tree",
                "-p",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                base.as_str(),
                tip.as_str(),
            ])?;
            let id = repo.run_with_input(&["patch-id", "--stable"], &patch)?;
            let id = String::from_utf8_lossy(&id);
            Ok(Some(
                id.split_whitespace().next().unwrap_or_default().to_string(),
            ))
        };
        match (change_of(old)?, change_of(new)?) {
            (Some(before), Some(after)) if before == after => Ok(RebasedPublish::SameChange),
            (Some(_), Some(_)) => Ok(RebasedPublish::ContentChanged),
            _ => Ok(RebasedPublish::Unrelated),
        }
    }
}

/// The branch a repository has checked out, for a publish that was not told
/// which one to take.
fn head_branch_of(repo_path: &Path) -> Result<String> {
    let repo = Git::exactly(repo_path, None);
    let out = repo
        .output(&["symbolic-ref", "-q", "HEAD"], None)
        .with_context(|| format!("opening {}", repo_path.display()))?;
    match out.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&out.stdout).trim().to_string()),
        // Not symbolic: `symbolic-ref -q` says so with 1, and that it is no
        // repository, or has no HEAD, with more.
        Some(1) => bail!(
            "{} has a detached HEAD, so there is no branch to publish — say which \
             branch, or check one out",
            repo_path.display()
        ),
        _ => bail!(
            "opening {}: {}",
            repo_path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

fn as_head_ref(short: &str) -> String {
    if short.starts_with("refs/") {
        short.to_string()
    } else {
        format!("refs/heads/{short}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::fixtures::{repository, FORMATS};
    use std::fs;

    fn git(dir: &Path) -> Git {
        Git::at(dir).author("Test", "test@example.invalid")
    }

    fn run(dir: &Path, args: &[&str]) -> String {
        git(dir).text(args).unwrap()
    }

    fn head(dir: &Path) -> Oid {
        Oid::parse(&run(dir, &["rev-parse", "HEAD"])).unwrap()
    }

    /// Write `name` and commit it on what is checked out, its message
    /// `name`.
    fn commit(dir: &Path, name: &str, content: &str) -> Oid {
        fs::write(dir.join(name), content).unwrap();
        run(dir, &["add", name]);
        run(dir, &["commit", "-q", "-m", name]);
        head(dir)
    }

    /// The formats the tests of `publish_env` and the branch listing run
    /// in until `mediate.rs` and `refs.rs`, which they call, have moved to
    /// the git command (batch 6: then this is [`FORMATS`]).
    const UNTIL_PUBLISH_MOVES: [&str; 1] = ["sha1"];

    /// A hub (the user's checkout, on `main` with one commit) and a clone
    /// of it in an environment's directory.
    fn hub_and_clone(
        format: &str,
    ) -> (tempfile::TempDir, GitWorkspace, tempfile::TempDir, PathBuf) {
        let hub_dir = repository(format);
        let clone_dir = tempfile::tempdir().unwrap();
        let clone_path = clone_dir.path().join("env/repo");
        fs::create_dir_all(clone_path.parent().unwrap()).unwrap();
        git(clone_dir.path())
            .run(&[
                "clone",
                "-q",
                &hub_dir.path().to_string_lossy(),
                &clone_path.to_string_lossy(),
            ])
            .unwrap();
        let hub = GitWorkspace::discover(hub_dir.path()).unwrap();
        (hub_dir, hub, clone_dir, clone_path)
    }

    /// What publishing does, arranged by the command so a test of what is
    /// read does not rest on what writes: the clone's `branch` becomes the
    /// hub's `dest`, objects and all.
    fn land(hub: &Path, clone: &Path, branch: &str, dest: &str) {
        run(
            hub,
            &[
                "fetch",
                "-q",
                &clone.to_string_lossy(),
                &format!("+refs/heads/{branch}:{dest}"),
            ],
        );
    }

    /// The clone has what the hub's `main` has now, as a fetch leaves it.
    fn fetch_hub_into(clone: &Path, hub: &Path) {
        run(
            clone,
            &[
                "fetch",
                "-q",
                &hub.to_string_lossy(),
                "+refs/heads/*:refs/remotes/origin/*",
            ],
        );
    }

    #[test]
    fn the_branch_name_is_derived_and_reversible() {
        assert_eq!(env_branch("calm-1"), "agents/calm-1");
        assert_eq!(env_branch_ref("calm-1"), "refs/heads/agents/calm-1");
        assert_eq!(env_of_branch("agents/calm-1"), Some("calm-1"));
        assert_eq!(env_of_branch("refs/heads/agents/calm-1"), Some("calm-1"));
        // The dead generation is not an environment branch.
        assert_eq!(env_of_branch("agents/calm-1/topic"), None);
        assert_eq!(env_of_branch("agents/"), None);
        assert_eq!(env_of_branch("main"), None);
        for format in FORMATS {
            let repo = repository(format);
            let ws = GitWorkspace::discover(repo.path()).unwrap();
            assert!(ws.check_env("calm-1").is_ok(), "{format}");
            assert!(ws.check_env("has/slash").is_err());
            assert!(ws.check_env("").is_err());
            // Git's own rules for a ref name, not a list of ours.
            assert!(ws.check_env("two..dots").is_err());
            assert!(ws.check_env("ends.lock").is_err());
            assert!(ws.check_env("sp ace").is_err());
        }
    }

    /// The property the whole redesign rests on: publishing twice moves ONE
    /// ref rather than leaving two behind.
    #[test]
    fn publishing_twice_moves_one_branch() {
        for format in UNTIL_PUBLISH_MOVES {
            let (_hub_dir, hub, _clone_dir, clone_path) = hub_and_clone(format);
            let first = commit(&clone_path, "work", "one\n");

            let created = hub
                .publish_env(&clone_path, None, "calm-1", PublishMode::FastForward)
                .unwrap();
            assert_eq!(created.dest_ref, "refs/heads/agents/calm-1");
            assert_eq!(created.new, first, "{format}");
            assert_eq!(
                hub.read_ref("refs/heads/agents/calm-1").unwrap(),
                Some(first)
            );

            let second = commit(&clone_path, "work", "two\n");
            let moved = hub
                .publish_env(&clone_path, None, "calm-1", PublishMode::FastForward)
                .unwrap();
            assert_eq!(moved.dest_ref, created.dest_ref, "the same ref, moved");
            assert_eq!(
                hub.read_ref("refs/heads/agents/calm-1").unwrap(),
                Some(second)
            );
            // ...and exactly one branch exists for this environment.
            let names: Vec<String> = hub
                .branches_matching(ENV_BRANCH_PREFIX)
                .unwrap()
                .into_iter()
                .map(|b| b.name)
                .collect();
            assert_eq!(names, vec!["agents/calm-1".to_string()], "{names:?}");
        }
    }

    /// The command must still run no hooks: the publish path changed its
    /// destination, not its mechanism.
    #[test]
    fn publish_env_runs_no_hooks() {
        for format in UNTIL_PUBLISH_MOVES {
            let (hub_dir, hub, _clone_dir, clone_path) = hub_and_clone(format);
            let marker = hub_dir.path().join("hook-ran");
            for repo_dir in [hub_dir.path(), clone_path.as_path()] {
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
                ] {
                    let path = hooks.join(hook);
                    fs::write(&path, &script).unwrap();
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
                }
                run(
                    repo_dir,
                    &[
                        "config",
                        "uploadpack.packObjectsHook",
                        &format!("touch {}", marker.display()),
                    ],
                );
            }
            commit(&clone_path, "work", "one\n");
            hub.publish_env(&clone_path, None, "calm-1", PublishMode::FastForward)
                .unwrap();
            assert!(
                !marker.exists(),
                "publish must execute no repository's hooks ({format})"
            );
        }
    }

    /// A leftover topic branch makes the env branch unwritable. Say so in
    /// words — this is the one place a user meets the dead generation.
    #[test]
    fn a_dead_generation_branch_is_reported_not_worked_around() {
        for format in UNTIL_PUBLISH_MOVES {
            let (hub_dir, hub, _clone_dir, clone_path) = hub_and_clone(format);
            commit(&clone_path, "work", "one\n");
            // A leftover from the previous generation, pointing at whatever
            // the hub already has.
            run(
                hub_dir.path(),
                &["update-ref", "refs/heads/agents/calm-1/old", "HEAD"],
            );

            let dead: Vec<String> = hub
                .dead_generation_branches()
                .unwrap()
                .into_iter()
                .map(|b| b.name)
                .collect();
            assert_eq!(dead, vec!["agents/calm-1/old".to_string()], "{format}");
            // ...and it is not mistaken for an environment branch.
            assert!(hub.env_branches("HEAD").unwrap().is_empty());

            let refused = hub
                .publish_env(&clone_path, None, "calm-1", PublishMode::FastForward)
                .unwrap_err()
                .to_string();
            assert!(refused.contains("agents/calm-1/old"), "{refused}");
            assert!(refused.contains("dead"), "{refused}");
        }
    }

    #[test]
    fn env_branches_pair_each_environment_with_its_relation() {
        for format in UNTIL_PUBLISH_MOVES {
            let (hub_dir, hub, _clone_dir, clone_path) = hub_and_clone(format);
            commit(&clone_path, "work", "one\n");
            land(
                hub_dir.path(),
                &clone_path,
                "main",
                "refs/heads/agents/calm-1",
            );
            commit(&clone_path, "more", "two\n");
            land(
                hub_dir.path(),
                &clone_path,
                "main",
                "refs/heads/agents/spry-2",
            );

            let rows = hub.env_branches("HEAD").unwrap();
            let envs: Vec<&str> = rows.iter().map(|r| r.env.as_str()).collect();
            assert_eq!(envs, vec!["calm-1", "spry-2"], "{format}");
            assert_eq!(rows[0].relation.ahead, 1);
            assert_eq!(rows[1].relation.ahead, 2);
            assert!(!rows[0].merged());
        }
    }

    /// `ready: true` is a promise the branch is a fast-forward of the
    /// target, asked in the clone before anything moves: an unfetched
    /// target is "unseen", a fetched one the branch lacks is "behind", and
    /// a rebase onto it is what turns the answer into a fast-forward.
    #[test]
    fn readiness_is_asked_in_the_clone_against_the_targets_tip() {
        for format in FORMATS {
            let (hub_dir, hub, _clone_dir, clone_path) = hub_and_clone(format);
            let target_short = "main";
            commit(&clone_path, "work", "one\n");
            assert_eq!(
                hub.publish_readiness(&clone_path, None, target_short)
                    .unwrap(),
                PublishReadiness::FastForward { ahead: 1 },
                "{format}"
            );

            // The user moves the target on. The clone has not fetched, so
            // it cannot even see the commit it is missing.
            let moved = commit(hub_dir.path(), "user", "theirs\n");
            assert_eq!(
                hub.publish_readiness(&clone_path, None, target_short)
                    .unwrap(),
                PublishReadiness::TargetUnseen,
                "{format}"
            );

            // Fetched, it is behind by that one commit...
            fetch_hub_into(&clone_path, hub_dir.path());
            assert_eq!(
                hub.publish_readiness(&clone_path, None, target_short)
                    .unwrap(),
                PublishReadiness::Behind {
                    ahead: 1,
                    behind: 1
                },
                "{format}"
            );

            // ...and rebased onto it (the work redone on top of the
            // target's tip, which is what a rebase amounts to) it is a
            // fast-forward.
            run(
                &clone_path,
                &["checkout", "-q", "-B", "rebased", moved.as_str()],
            );
            commit(&clone_path, "work", "one\n");
            assert_eq!(
                hub.publish_readiness(&clone_path, Some("rebased"), target_short)
                    .unwrap(),
                PublishReadiness::FastForward { ahead: 1 },
                "{format}"
            );
            // The number the review row shows is the same fact from the
            // hub's side once it is published.
            land(
                hub_dir.path(),
                &clone_path,
                "rebased",
                "refs/heads/agents/calm-1",
            );
            let facts = hub.mergedness("agents/calm-1", target_short).unwrap();
            assert_eq!((facts.ahead, facts.behind), (1, 0), "{format}");
        }
    }

    /// A clone with no branch to take, or one that is not a repository, is
    /// said so in words.
    #[test]
    fn a_clone_that_cannot_be_read_is_said_so() {
        let (_hub_dir, hub, clone_dir, clone_path) = hub_and_clone("sha1");
        run(&clone_path, &["checkout", "-q", "--detach"]);
        let detached = hub
            .publish_readiness(&clone_path, None, "main")
            .unwrap_err()
            .to_string();
        assert!(detached.contains("detached HEAD"), "{detached}");
        let nowhere = hub
            .publish_readiness(&clone_dir.path().join("nothing"), None, "main")
            .unwrap_err()
            .to_string();
        assert!(nowhere.contains("nothing"), "{nowhere}");
        let missing = hub
            .publish_readiness(&clone_path, Some("nope"), "main")
            .unwrap_err()
            .to_string();
        assert!(missing.contains("refs/heads/nope"), "{missing}");
    }

    /// The one rewrite `ready: true` accepts without asking: the change the
    /// user already saw, rebuilt on the target's tip. Anything else about
    /// the rewrite — not behind, not onto the target, different content —
    /// still asks.
    #[test]
    fn a_pure_rebase_onto_the_target_is_the_gates_own_rewrite() {
        for format in FORMATS {
            let (hub_dir, hub, _clone_dir, clone_path) = hub_and_clone(format);
            let target_short = "main";
            let checkpoint = commit(&clone_path, "work", "one\n");

            // The target moves; the clone fetches it.
            let moved = commit(hub_dir.path(), "user", "theirs\n");
            fetch_hub_into(&clone_path, hub_dir.path());

            // Rebased: the same file, the same content, on the new tip.
            let rebase = |name: &str, content: &str| -> Oid {
                run(&clone_path, &["checkout", "-q", "-B", name, moved.as_str()]);
                commit(&clone_path, "work", content)
            };
            let same = rebase("same", "one\n");
            let edited = rebase("edited", "one, edited\n");
            // The objects reach the hub the way a publish attempt lands
            // them.
            for branch in ["same", "edited"] {
                land(
                    hub_dir.path(),
                    &clone_path,
                    branch,
                    &format!("refs/heads/scratch/{branch}"),
                );
            }
            land(
                hub_dir.path(),
                &clone_path,
                "main",
                "refs/heads/scratch/checkpoint",
            );

            assert_eq!(
                hub.rebased_publish(checkpoint, same, target_short).unwrap(),
                RebasedPublish::SameChange,
                "{format}"
            );
            assert_eq!(
                hub.rebased_publish(checkpoint, edited, target_short)
                    .unwrap(),
                RebasedPublish::ContentChanged,
                "{format}"
            );
            // A rewrite whose old tip already had the target is not the
            // gate's doing, whatever it contains.
            assert_eq!(
                hub.rebased_publish(same, edited, target_short).unwrap(),
                RebasedPublish::NotBehind,
                "{format}"
            );
            // ...and a rewrite that does not land on the target's tip is
            // not the rebase that was asked for.
            assert_eq!(
                hub.rebased_publish(checkpoint, checkpoint, target_short)
                    .unwrap(),
                RebasedPublish::NotFastForward,
                "{format}"
            );
        }
    }

    /// Merged, not merged, and merged-then-un-merged by a target that moved
    /// backwards. The last one is why this is a query and not a latch.
    #[test]
    fn mergedness_is_a_query_about_the_repository_as_it_is_now() {
        for format in FORMATS {
            let (hub_dir, hub, _clone_dir, clone_path) = hub_and_clone(format);
            let base = head(hub_dir.path());
            let tip = commit(&clone_path, "work", "one\n");
            land(
                hub_dir.path(),
                &clone_path,
                "main",
                "refs/heads/agents/calm-1",
            );

            // A target that does not have it.
            let before = hub.mergedness("agents/calm-1", "main").unwrap();
            assert!(!before.merged);
            assert_eq!(before.ahead, 1);
            assert_eq!(before.checked, Some(tip), "{format}");

            // Merge it: now it is in.
            run(
                hub_dir.path(),
                &["merge", "-q", "--ff-only", "agents/calm-1"],
            );
            let after = hub.mergedness("agents/calm-1", "main").unwrap();
            assert!(after.merged, "{after:?}");
            assert_eq!(after.note, None);

            // Force the target backwards, as a reset would: the same branch
            // is no longer in it, and the fact says so rather than staying
            // true.
            run(hub_dir.path(), &["reset", "-q", "--hard", base.as_str()]);
            let regressed = hub.mergedness("agents/calm-1", "main").unwrap();
            assert!(!regressed.merged, "a force-moved target un-merges the work");
        }
    }

    /// The branch is gone: not a yes, and it says why.
    #[test]
    fn a_deleted_branch_is_not_merged() {
        for format in FORMATS {
            let (hub_dir, hub, _clone_dir, clone_path) = hub_and_clone(format);
            commit(&clone_path, "work", "one\n");
            land(
                hub_dir.path(),
                &clone_path,
                "main",
                "refs/heads/agents/calm-1",
            );
            run(
                hub_dir.path(),
                &["merge", "-q", "--ff-only", "agents/calm-1"],
            );
            run(hub_dir.path(), &["branch", "-q", "-D", "agents/calm-1"]);

            let gone = hub.mergedness("agents/calm-1", "main").unwrap();
            assert!(!gone.merged, "nothing to look at is not a yes");
            assert!(gone.note.unwrap().contains("cannot be verified"));

            // env_mergedness answers None for an environment that never
            // published — absent is not "not merged".
            assert_eq!(
                hub.env_mergedness("never-1", "main").unwrap(),
                None,
                "{format}"
            );
        }
    }

    /// A repo checked out on `work`, with `main` beside it at the same base
    /// commit — so a test can advance `main` and a branch without the
    /// working tree being theirs.
    fn hub_beside_main(format: &str) -> (tempfile::TempDir, GitWorkspace) {
        let dir = repository(format);
        commit(dir.path(), "base.txt", "base\n");
        run(dir.path(), &["checkout", "-q", "-b", "work"]);
        let ws = GitWorkspace::discover(dir.path()).unwrap();
        (dir, ws)
    }

    /// Commit `files` onto `ref_name`, parented on its tip (or main's, when
    /// the ref is new), leaving `work` checked out as it was.
    fn commit_on(dir: &Path, ref_name: &str, files: &[(&str, Option<&str>)]) {
        let branch = ref_name.strip_prefix("refs/heads/").unwrap();
        let exists = git(dir)
            .output(&["rev-parse", "--verify", "--quiet", ref_name], None)
            .unwrap()
            .status
            .success();
        if exists {
            run(dir, &["checkout", "-q", branch]);
        } else {
            run(dir, &["checkout", "-q", "-b", branch, "main"]);
        }
        for (path, content) in files {
            match content {
                Some(text) => {
                    fs::write(dir.join(path), text).unwrap();
                    run(dir, &["add", path]);
                }
                None => {
                    run(dir, &["rm", "-q", path]);
                }
            }
        }
        run(dir, &["commit", "-q", "-m", "work"]);
        run(dir, &["checkout", "-q", "work"]);
    }

    #[test]
    fn changed_files_are_against_the_merge_base_not_the_base_tip() {
        for format in FORMATS {
            let (dir, git) = hub_beside_main(format);
            commit_on(
                dir.path(),
                "refs/heads/agents/one",
                &[("added.txt", Some("new")), ("base.txt", Some("edited\n"))],
            );
            // The user moves on independently; that must not show up as
            // the agent having touched their file.
            commit_on(dir.path(), "refs/heads/main", &[("mine.txt", Some("mine"))]);

            let changed = git.changed_since_base("agents/one", "main").unwrap();
            let paths: Vec<String> = changed
                .iter()
                .map(|c| c.path.display().to_string())
                .collect();
            assert_eq!(paths, vec!["added.txt", "base.txt"], "{format}: {paths:?}");
            assert_eq!(changed[0].kind, ChangeKind::Added);
            assert_eq!(changed[1].kind, ChangeKind::Modified);
        }
    }

    #[test]
    fn deletions_report_the_path_that_went_away() {
        for format in FORMATS {
            let (dir, git) = hub_beside_main(format);
            commit_on(dir.path(), "refs/heads/agents/one", &[("base.txt", None)]);
            let changed = git.changed_since_base("agents/one", "main").unwrap();
            assert_eq!(changed.len(), 1, "{format}");
            assert_eq!(changed[0].path, PathBuf::from("base.txt"));
            assert_eq!(changed[0].kind, ChangeKind::Deleted);
        }
    }

    /// Histories with nothing in common diff against the empty tree: all
    /// of the branch is new.
    #[test]
    fn unrelated_histories_are_all_new() {
        for format in FORMATS {
            let (dir, git) = hub_beside_main(format);
            run(dir.path(), &["checkout", "-q", "--orphan", "agents/orphan"]);
            run(dir.path(), &["rm", "-rf", "-q", "."]);
            commit(dir.path(), "solo.txt", "alone\n");
            run(dir.path(), &["checkout", "-q", "work"]);

            let changed = git.changed_since_base("agents/orphan", "main").unwrap();
            let paths: Vec<String> = changed
                .iter()
                .map(|c| c.path.display().to_string())
                .collect();
            assert_eq!(paths, vec!["solo.txt"], "{format}");
            assert_eq!(changed[0].kind, ChangeKind::Added);
            let blobs = git
                .review_blobs("agents/orphan", "main", Path::new("solo.txt"))
                .unwrap();
            assert_eq!((blobs.base, blobs.head.as_deref()), (None, Some("alone\n")));
        }
    }

    /// The bug this exists to kill: the two sides of a review are the merge
    /// base's blob and the branch's blob, and NOTHING about the working
    /// tree — which here is dirtied with something neither side has.
    #[test]
    fn review_blobs_are_the_two_commits_never_the_working_tree() {
        for format in FORMATS {
            let (dir, git) = hub_beside_main(format);
            commit_on(
                dir.path(),
                "refs/heads/agents/one",
                &[("base.txt", Some("agent's line\n"))],
            );
            // The user's own uncommitted noise, which used to be what a
            // review showed.
            fs::write(dir.path().join("base.txt"), "MY UNSAVED EDIT\n").unwrap();

            let blobs = git
                .review_blobs("agents/one", "main", Path::new("base.txt"))
                .unwrap();
            assert_eq!(blobs.base.as_deref(), Some("base\n"), "{format}");
            assert_eq!(blobs.head.as_deref(), Some("agent's line\n"));
            assert!(!blobs.binary);
            assert!(!blobs.absent());
        }
    }

    /// Added, deleted, and never-there — the three shapes the review list
    /// can hand the editor, each with an honest `None` rather than an
    /// error.
    #[test]
    fn a_missing_side_is_absence_not_an_error() {
        for format in FORMATS {
            let (dir, git) = hub_beside_main(format);
            commit_on(
                dir.path(),
                "refs/heads/agents/one",
                &[("added.txt", Some("new\n")), ("base.txt", None)],
            );

            let added = git
                .review_blobs("agents/one", "main", Path::new("added.txt"))
                .unwrap();
            assert_eq!(added.base, None, "an added file has no base side");
            assert_eq!(added.head.as_deref(), Some("new\n"), "{format}");

            let deleted = git
                .review_blobs("agents/one", "main", Path::new("base.txt"))
                .unwrap();
            assert_eq!(deleted.base.as_deref(), Some("base\n"));
            assert_eq!(deleted.head, None, "a deleted file has no branch side");

            let never = git
                .review_blobs("agents/one", "main", Path::new("nowhere.txt"))
                .unwrap();
            assert!(never.absent());

            // A directory is not a blob: nothing to show as text.
            let directory = git
                .review_blobs("agents/one", "main", Path::new("."))
                .unwrap();
            assert!(directory.absent(), "{directory:?}");
        }
    }

    /// A side that is not UTF-8 is binary, and both texts are then empty.
    #[test]
    fn a_side_that_is_not_text_is_binary() {
        for format in FORMATS {
            let (dir, git) = hub_beside_main(format);
            run(dir.path(), &["checkout", "-q", "-b", "agents/one", "main"]);
            fs::write(dir.path().join("blob.bin"), [0xff_u8, 0xfe, 0x00, 0x01]).unwrap();
            run(dir.path(), &["add", "blob.bin"]);
            run(dir.path(), &["commit", "-q", "-m", "binary"]);
            run(dir.path(), &["checkout", "-q", "work"]);

            let blobs = git
                .review_blobs("agents/one", "main", Path::new("blob.bin"))
                .unwrap();
            assert!(blobs.binary, "{format}");
            assert_eq!((blobs.base, blobs.head), (None, None));
        }
    }

    /// The user's later commits are not the agent's doing: the left side
    /// is the merge base, so what the diff shows is only what the branch
    /// did.
    #[test]
    fn review_blobs_read_the_merge_base_not_the_target_tip() {
        for format in FORMATS {
            let (dir, git) = hub_beside_main(format);
            commit_on(
                dir.path(),
                "refs/heads/agents/one",
                &[("base.txt", Some("agent's line\n"))],
            );
            commit_on(
                dir.path(),
                "refs/heads/main",
                &[("base.txt", Some("mine\n"))],
            );

            let blobs = git
                .review_blobs("agents/one", "main", Path::new("base.txt"))
                .unwrap();
            assert_eq!(
                blobs.base.as_deref(),
                Some("base\n"),
                "the merge base's blob, not main's tip ({format})"
            );
            assert_eq!(blobs.head.as_deref(), Some("agent's line\n"));
        }
    }
}
