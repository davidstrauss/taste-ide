//! Merging a published branch into the one the user is standing on.
//!
//! The review inbox's one non-destructive bulk op. Two rules shape all of
//! it, both from docs/ENVIRONMENTS.md ("Review reuses the git-in-the-tree
//! UI") and ARCHITECTURE.md ("Conflicts are a first-class view"):
//!
//! - **A merge that would conflict changes nothing.** The merge is computed
//!   in memory first; conflicts come back as an *outcome* naming the files,
//!   and the working tree, the index and HEAD are exactly as they were. The
//!   IDE has one conflict surface — the Conflicts filter over a paused
//!   rebase — and reviewing published work is not the place to grow a
//!   second one.
//! - **A dirty working tree is refused, not merged over.** Every clean path
//!   below writes the working tree; discovering uncommitted work by
//!   overwriting it is not a merge strategy.
//! - **Review merges are fast-forward only.** An environment's branch of
//!   record lands on the user's branch by moving the ref, never by a merge
//!   commit: history stays linear, what was reviewed is exactly what
//!   lands, and a branch the target has moved past is refused with how
//!   far behind it is, so the environment rebases and publishes again
//!   (David, 2026-09-16: "pulling in good work from a subagent can only
//!   FF"). [`GitWorkspace::merge_branch`] keeps the merging shape for the
//!   callers that want it; the review flow calls
//!   [`GitWorkspace::fast_forward_branch`].
//!
//! libgit2 throughout, so no repository's hooks run — the same reason
//! [`crate::mediate`] gives.

use std::path::PathBuf;

use crate::Oid;
use anyhow::{bail, Context, Result};

use crate::{FileState, GitWorkspace};

/// What a merge did, or refused to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeStatus {
    /// The base already contains the branch. Nothing was written.
    AlreadyUpToDate,
    /// The base was an ancestor: HEAD moved to the branch tip, no merge
    /// commit.
    FastForward,
    /// A merge commit was created with both tips as parents.
    Merged,
    /// The trees conflict. **Nothing was written** — not HEAD, not the
    /// index, not the working tree.
    Conflicted,
    /// The base has commits the branch does not, and the caller asked for
    /// a fast-forward only. **Nothing was written.** `MergeOutcome::behind`
    /// says how many.
    NotFastForward,
}

/// Whether a merge that cannot fast-forward may record a merge commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergePolicy {
    /// Fast-forward when possible, a merge commit otherwise.
    Merge,
    /// Fast-forward or nothing: the review flow's rule.
    FastForwardOnly,
}

/// The result of one merge, in enough detail for the panel to say what
/// happened without asking git again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    /// The branch that was merged, as the caller named it.
    pub branch: String,
    pub status: MergeStatus,
    /// Where the current branch points afterwards. Unchanged on
    /// [`MergeStatus::Conflicted`] and [`MergeStatus::AlreadyUpToDate`].
    pub head: Oid,
    /// Conflicting paths, sorted. Empty unless the status is
    /// [`MergeStatus::Conflicted`].
    pub conflicts: Vec<PathBuf>,
    /// Commits the base has that the branch lacks. Zero unless the status
    /// is [`MergeStatus::NotFastForward`].
    pub behind: usize,
}

impl MergeOutcome {
    /// Whether the merge landed (or had nothing to do).
    pub fn clean(&self) -> bool {
        !matches!(
            self.status,
            MergeStatus::Conflicted | MergeStatus::NotFastForward
        )
    }

    /// Whether this merge moved the current branch.
    pub fn advanced(&self) -> bool {
        matches!(self.status, MergeStatus::FastForward | MergeStatus::Merged)
    }
}

impl GitWorkspace {
    /// Merge `branch` into the checked-out branch.
    ///
    /// `branch` is a shorthand (`agents/env/topic`) or a full ref name.
    /// Fast-forwards when it can, creates a merge commit when it must, and
    /// reports conflicts without writing anything.
    ///
    /// Errors (rather than outcomes) for: a detached or unborn HEAD, a
    /// branch that does not resolve, merging a branch into itself,
    /// unrelated histories, and a working tree with uncommitted changes.
    pub fn merge_branch(&self, branch: &str) -> Result<MergeOutcome> {
        self.merge_with(branch, MergePolicy::Merge)
    }

    /// Merge `branch` into the checked-out branch by fast-forward, or not
    /// at all: the review flow's merge. A branch the current one has moved
    /// past comes back as [`MergeStatus::NotFastForward`] with nothing
    /// written, naming how many commits it is behind.
    /// The branch HEAD names while it has no commit yet — a repository
    /// whose first commit has not happened — or `None` when HEAD names a
    /// commit or nothing at all.
    pub fn unborn_branch(&self) -> Option<String> {
        if self.repo().ok()?.head().is_ok() {
            return None;
        }
        self.head_ref_name()?
            .strip_prefix("refs/heads/")
            .map(str::to_string)
    }

    /// Bring a branch's first commit into a folder whose branch has none
    /// yet: the index set to `commit`'s tree, each file the folder does not
    /// have written from it, and the branch pointed at it last. A file the
    /// folder already has is never overwritten — a version of its own
    /// shows as a change, which is what it is.
    ///
    /// Moving only the branch, as the sync used to for a branch it took to
    /// be checked out elsewhere, left an empty index and the folder's files
    /// as they were, so every file of the commit the folder lacked read as
    /// one the folder had deleted — and the mirror sends the folder's
    /// changes to the checkout first (2026-10-04: a project's first commit,
    /// made in Personal, deleted its ten files there and then here).
    pub fn adopt_first_commit(&self, branch: &str, commit: Oid) -> Result<()> {
        let head = self
            .head_ref_name()
            .context("HEAD names no branch, so there is nothing to bring the commit to")?;
        if head != format!("refs/heads/{branch}") || self.repo()?.head().is_ok() {
            bail!("{branch} is not this folder's branch-without-commits");
        }
        let tree = self.repo()?.find_commit(commit.to_git2()?)?.tree()?;
        let mut index = self.repo()?.index()?;
        index.read_tree(&tree)?;
        index.write()?;
        let mut missing: Vec<(PathBuf, git2::Oid, i32)> = Vec::new();
        tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
            if entry.kind() == Some(git2::ObjectType::Blob) {
                let rel = PathBuf::from(dir).join(entry.name().unwrap_or_default());
                if std::fs::symlink_metadata(self.workdir.join(&rel)).is_err() {
                    missing.push((rel, entry.id(), entry.filemode()));
                }
            }
            git2::TreeWalkResult::Ok
        })?;
        // Through `beneath`: the commit came from the VM, and its paths do
        // not get to choose where on this host they are written — not out
        // of the folder, and not through a link an earlier entry made.
        for (rel, id, mode) in missing {
            let blob = self.repo()?.find_blob(id)?;
            if mode == i32::from(git2::FileMode::Link) {
                use std::os::unix::ffi::OsStrExt;
                crate::beneath::write_link(
                    &self.workdir,
                    &rel,
                    std::ffi::OsStr::from_bytes(blob.content()),
                )?;
            } else {
                crate::beneath::write_file(
                    &self.workdir,
                    &rel,
                    blob.content(),
                    mode == i32::from(git2::FileMode::BlobExecutable),
                )?;
            }
        }
        self.repo()?.reference(
            &head,
            commit.to_git2()?,
            true,
            "taste-ide: the branch's first commit, brought into the folder",
        )?;
        Ok(())
    }

    pub fn fast_forward_branch(&self, branch: &str) -> Result<MergeOutcome> {
        self.merge_with(branch, MergePolicy::FastForwardOnly)
    }

    fn merge_with(&self, branch: &str, policy: MergePolicy) -> Result<MergeOutcome> {
        let head_ref = self
            .head_ref_name()
            .context("HEAD is detached — check out a branch before merging")?;
        let theirs_ref = if branch.starts_with("refs/") {
            branch.to_string()
        } else {
            format!("refs/heads/{branch}")
        };
        if theirs_ref == head_ref {
            bail!("{branch} is the branch you are on");
        }
        let ours = self
            .repo()?
            .head()
            .and_then(|h| h.peel_to_commit())
            .context("the current branch has no commits yet")?;
        let theirs = self
            .repo()?
            .find_reference(&theirs_ref)
            .and_then(|r| r.peel_to_commit())
            .with_context(|| format!("{branch} does not name a commit"))?;

        let unchanged = |status| MergeOutcome {
            branch: branch.to_string(),
            status,
            head: Oid::from_git2(ours.id()),
            conflicts: Vec::new(),
            behind: 0,
        };
        if ours.id() == theirs.id() || self.repo()?.graph_descendant_of(ours.id(), theirs.id())? {
            return Ok(unchanged(MergeStatus::AlreadyUpToDate));
        }
        if self.repo()?.merge_base(ours.id(), theirs.id()).is_err() {
            bail!("{branch} shares no history with the current branch");
        }
        let fast_forward = self.repo()?.graph_descendant_of(theirs.id(), ours.id())?;
        if policy == MergePolicy::FastForwardOnly && !fast_forward {
            // Decided before the dirty check and before any tree is built:
            // the answer is about history, and nothing about the working
            // tree changes it.
            let (_, behind) = self.repo()?.graph_ahead_behind(theirs.id(), ours.id())?;
            return Ok(MergeOutcome {
                behind,
                ..unchanged(MergeStatus::NotFastForward)
            });
        }
        if self.dirty() {
            bail!(
                "commit or stash your changes first — merging writes the working tree, \
                 and there is uncommitted work in it"
            );
        }

        // The whole merge, computed in the object database. Conflicts are
        // discovered here, where discovering them costs nothing.
        let mut merged = self
            .repo()?
            .merge_commits(&ours, &theirs, None)
            .with_context(|| format!("merging {branch}"))?;
        if merged.has_conflicts() {
            let mut conflicts: Vec<PathBuf> = merged
                .conflicts()?
                .flatten()
                .filter_map(|c| c.our.or(c.their).or(c.ancestor))
                .filter_map(|entry| String::from_utf8(entry.path).ok())
                .map(PathBuf::from)
                .collect();
            conflicts.sort();
            conflicts.dedup();
            return Ok(MergeOutcome {
                branch: branch.to_string(),
                status: MergeStatus::Conflicted,
                head: Oid::from_git2(ours.id()),
                conflicts,
                behind: 0,
            });
        }

        // What the working tree becomes, before anything moves: the forced
        // checkout below would write over an untracked or ignored file
        // wherever the merge adds a tracked one — the dirty check sees
        // neither kind — and that version may exist nowhere else (the
        // sync's simulation lost one that way in the checkout's own git,
        // 2026-10-12). Refused, naming them, while nothing has changed.
        let target_tree = if fast_forward {
            theirs.tree_id()
        } else {
            merged
                .write_tree_to(self.repo()?)
                .context("writing the merged tree")?
        };
        let in_the_way =
            self.untracked_in_the_way(&ours.tree()?, &self.repo()?.find_tree(target_tree)?)?;
        if !in_the_way.is_empty() {
            bail!(
                "files of this folder's own that git does not track are where {branch} has \
                 files, and merging would write over them: {}",
                in_the_way
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }

        let short = theirs_ref
            .strip_prefix("refs/heads/")
            .unwrap_or(&theirs_ref)
            .to_string();
        // Fast-forward: their tip descends from ours, so the merge commit
        // would only add noise. Move the ref and check it out.
        let status = if fast_forward {
            self.repo()?
                .reference(
                    &head_ref,
                    theirs.id(),
                    true,
                    &format!("merge {short}: fast-forward"),
                )
                .with_context(|| format!("advancing {head_ref}"))?;
            MergeStatus::FastForward
        } else {
            let tree = self.repo()?.find_tree(target_tree)?;
            // The project's author: this is the user's merge, in the
            // project's repository, exactly like a commit from the composer.
            let sig = self.project_signature()?;
            self.repo()?
                .commit(
                    Some(&head_ref),
                    &sig,
                    &sig,
                    &format!("Merge branch '{short}'"),
                    &tree,
                    &[&ours, &theirs],
                )
                .context("recording the merge commit")?;
            MergeStatus::Merged
        };

        // The ref moved; bring the index and working tree with it. Force is
        // safe precisely because the dirty check above passed.
        let mut checkout = git2::build::CheckoutBuilder::new();
        checkout.force();
        self.repo()?
            .checkout_head(Some(&mut checkout))
            .context("checking out the merged tree")?;
        let head = self.repo()?.head()?.peel_to_commit()?.id();
        Ok(MergeOutcome {
            branch: branch.to_string(),
            status,
            head: Oid::from_git2(head),
            conflicts: Vec::new(),
            behind: 0,
        })
    }

    /// The files on disk that checking out `target` over `ours` would
    /// write over or remove, though `ours` does not track them: untracked
    /// or ignored, at a path `target` adds, or beneath a directory of
    /// `ours` that `target` makes a file.
    fn untracked_in_the_way(&self, ours: &git2::Tree, target: &git2::Tree) -> Result<Vec<PathBuf>> {
        let mut added: Vec<PathBuf> = Vec::new();
        target.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
            if entry.kind() != Some(git2::ObjectType::Tree) {
                let path = PathBuf::from(dir).join(entry.name().unwrap_or_default());
                let tracked = ours
                    .get_path(&path)
                    .is_ok_and(|e| e.kind() != Some(git2::ObjectType::Tree));
                if !tracked {
                    added.push(path);
                }
            }
            git2::TreeWalkResult::Ok
        })?;
        let mut out = Vec::new();
        for path in added {
            let at = self.workdir.join(&path);
            let Ok(meta) = std::fs::symlink_metadata(&at) else {
                continue;
            };
            if !meta.is_dir() {
                out.push(path);
                continue;
            }
            // A directory where the file goes: anything in it that `ours`
            // does not track goes with it.
            for found in walkdir_files(&at) {
                let rel = found
                    .strip_prefix(&self.workdir)
                    .unwrap_or(&found)
                    .to_path_buf();
                if ours.get_path(&rel).is_err() {
                    out.push(rel);
                }
            }
        }
        Ok(out)
    }

    /// Any uncommitted work in the tree (staged, modified, or conflicted).
    /// Untracked files do not count — a merge does not overwrite them, and
    /// refusing over a stray build artifact would make the op unusable.
    fn dirty(&self) -> bool {
        self.status().is_ok_and(|status| {
            status.values().any(|state| {
                matches!(
                    state,
                    FileState::Modified | FileState::Staged | FileState::Conflicted
                )
            })
        })
    }
}

/// Every file and link beneath `dir`, the repository's own left out.
fn walkdir_files(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(at) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&at) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_name() == ".git" {
                continue;
            }
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(entry.path()),
                Ok(_) => out.push(entry.path()),
                Err(_) => {}
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refs::RefFile;
    use std::path::Path;

    fn hub() -> (tempfile::TempDir, GitWorkspace) {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        // A merge commit is the user's authored work, so it needs the
        // user's identity — which a build host need not have.
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Test").unwrap();
        config
            .set_str("user.email", "test@example.invalid")
            .unwrap();
        std::fs::write(dir.path().join("base.txt"), "base\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("base.txt")).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("T", "t@example.invalid").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
            .unwrap();
        drop(tree);
        drop(index);
        let git = GitWorkspace::discover(dir.path()).unwrap();
        (dir, git)
    }

    /// A folder whose branch has no commit yet takes its first commit
    /// whole: the files it lacks written, the index the commit's, the
    /// branch at it — and nothing reads as deleted.
    #[test]
    fn a_first_commit_comes_into_a_folder_with_none() {
        // Where the commit is made: a second repository, as Personal is.
        let made = tempfile::tempdir().unwrap();
        let theirs = git2::Repository::init(made.path()).unwrap();
        std::fs::create_dir_all(made.path().join(".devcontainer")).unwrap();
        std::fs::write(made.path().join("Taskfile.yml"), "version: 3\n").unwrap();
        std::fs::write(made.path().join(".devcontainer/run"), "#!/bin/sh\n").unwrap();
        let mut index = theirs.index().unwrap();
        index.add_path(Path::new("Taskfile.yml")).unwrap();
        index.add_path(Path::new(".devcontainer/run")).unwrap();
        let tree = theirs.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("T", "t@example.invalid").unwrap();
        let commit = theirs
            .commit(None, &sig, &sig, "first", &tree, &[])
            .unwrap();

        // The folder: no commit, one file of its own, and none of the
        // commit's.
        let folder = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(folder.path()).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        std::fs::write(folder.path().join("notes.txt"), "mine\n").unwrap();
        // The commit's objects, as a fetch would bring them.
        let odb = repo.odb().unwrap();
        let their_odb = theirs.odb().unwrap();
        for oid in [commit, tree.id()] {
            let object = their_odb.read(oid).unwrap();
            odb.write(object.kind(), object.data()).unwrap();
        }
        for entry in ["Taskfile.yml", ".devcontainer/run"] {
            let id = tree.get_path(Path::new(entry)).unwrap().id();
            let object = their_odb.read(id).unwrap();
            odb.write(object.kind(), object.data()).unwrap();
        }
        let sub = tree.get_path(Path::new(".devcontainer")).unwrap().id();
        let object = their_odb.read(sub).unwrap();
        odb.write(object.kind(), object.data()).unwrap();

        let git = GitWorkspace::discover(folder.path()).unwrap();
        assert_eq!(git.unborn_branch().as_deref(), Some("main"));
        git.adopt_first_commit("main", Oid::from_git2(commit))
            .unwrap();
        assert_eq!(git.unborn_branch(), None);
        assert_eq!(
            git.read_ref("refs/heads/main").unwrap(),
            Some(Oid::from_git2(commit))
        );
        assert_eq!(
            std::fs::read_to_string(folder.path().join("Taskfile.yml")).unwrap(),
            "version: 3\n"
        );
        // Nothing of the commit reads as deleted or changed; the folder's
        // own file is still its own.
        let status = git.status().unwrap();
        assert_eq!(status.len(), 1, "{status:?}");
        assert!(status.contains_key(Path::new("notes.txt")));
    }

    /// A file the folder already has keeps the folder's version.
    #[test]
    fn a_first_commit_never_overwrites_the_folders_own_file() {
        let made = tempfile::tempdir().unwrap();
        let theirs = git2::Repository::init(made.path()).unwrap();
        std::fs::write(made.path().join("a.txt"), "theirs\n").unwrap();
        let mut index = theirs.index().unwrap();
        index.add_path(Path::new("a.txt")).unwrap();
        let tree = theirs.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("T", "t@example.invalid").unwrap();
        let commit = theirs
            .commit(None, &sig, &sig, "first", &tree, &[])
            .unwrap();
        let folder = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(folder.path()).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        std::fs::write(folder.path().join("a.txt"), "mine\n").unwrap();
        let odb = repo.odb().unwrap();
        let their_odb = theirs.odb().unwrap();
        for oid in [
            commit,
            tree.id(),
            tree.get_path(Path::new("a.txt")).unwrap().id(),
        ] {
            let object = their_odb.read(oid).unwrap();
            odb.write(object.kind(), object.data()).unwrap();
        }
        let git = GitWorkspace::discover(folder.path()).unwrap();
        git.adopt_first_commit("main", Oid::from_git2(commit))
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(folder.path().join("a.txt")).unwrap(),
            "mine\n"
        );
    }

    fn branch_with(git: &GitWorkspace, name: &str, files: &[(&str, &str)]) {
        let head = git.read_ref("refs/heads/main").unwrap().unwrap();
        git.repo()
            .unwrap()
            .reference(name, head.to_git2().unwrap(), true, "branch")
            .unwrap();
        let changes: Vec<RefFile> = files
            .iter()
            .map(|(p, c)| RefFile::write(*p, c.as_bytes().to_vec()))
            .collect();
        git.commit_to_ref(name, &changes, "agent work").unwrap();
    }

    #[test]
    fn a_clean_merge_fast_forwards_and_lands_the_files() {
        let (dir, git) = hub();
        branch_with(&git, "refs/heads/agents/one/topic", &[("new.txt", "hi\n")]);
        let outcome = git.merge_branch("agents/one/topic").unwrap();
        assert_eq!(outcome.status, MergeStatus::FastForward);
        assert!(outcome.advanced());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("new.txt")).unwrap(),
            "hi\n",
            "a fast-forward checks out the merged tree"
        );
        assert_eq!(git.branch_name().as_deref(), Some("main"));
    }

    #[test]
    fn diverged_but_compatible_branches_get_a_merge_commit() {
        let (dir, git) = hub();
        branch_with(
            &git,
            "refs/heads/agents/one/topic",
            &[("theirs.txt", "t\n")],
        );
        // The user moves main on independently, touching a different file.
        std::fs::write(dir.path().join("ours.txt"), "o\n").unwrap();
        git.stage(Path::new("ours.txt")).unwrap();
        git.commit("mine").unwrap();

        let outcome = git.merge_branch("agents/one/topic").unwrap();
        assert_eq!(outcome.status, MergeStatus::Merged);
        assert!(dir.path().join("theirs.txt").exists());
        assert!(dir.path().join("ours.txt").exists());
        let tip = git
            .repo()
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap();
        assert_eq!(tip.parent_count(), 2, "a merge commit has both parents");
    }

    /// The review flow's merge: a branch the target has moved past is
    /// refused with how far behind it is, nothing written, while the same
    /// branch rebased (or the target caught up) fast-forwards.
    #[test]
    fn a_review_merge_is_fast_forward_or_nothing() {
        let (dir, git) = hub();
        branch_with(
            &git,
            "refs/heads/agents/one/topic",
            &[("theirs.txt", "t\n")],
        );
        std::fs::write(dir.path().join("ours.txt"), "o\n").unwrap();
        git.stage(Path::new("ours.txt")).unwrap();
        git.commit("mine").unwrap();
        let before = git
            .repo()
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id();

        let refused = git.fast_forward_branch("agents/one/topic").unwrap();
        assert_eq!(refused.status, MergeStatus::NotFastForward);
        assert_eq!(refused.behind, 1);
        assert!(!refused.clean());
        assert!(!refused.advanced());
        assert_eq!(refused.head, Oid::from_git2(before), "HEAD did not move");
        assert!(!dir.path().join("theirs.txt").exists(), "nothing landed");
        assert_eq!(
            git.repo()
                .unwrap()
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .parent_count(),
            1,
            "no merge commit was recorded"
        );

        // A branch that IS a fast-forward goes through the same door.
        branch_with(&git, "refs/heads/agents/two", &[("two.txt", "2\n")]);
        let landed = git.fast_forward_branch("agents/two").unwrap();
        assert_eq!(landed.status, MergeStatus::FastForward);
        assert!(dir.path().join("two.txt").exists());
    }

    #[test]
    fn a_conflicting_merge_changes_nothing() {
        let (dir, git) = hub();
        branch_with(
            &git,
            "refs/heads/agents/one/topic",
            &[("base.txt", "theirs\n")],
        );
        std::fs::write(dir.path().join("base.txt"), "ours\n").unwrap();
        git.stage(Path::new("base.txt")).unwrap();
        git.commit("mine").unwrap();
        let before = git
            .repo()
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id();

        let outcome = git.merge_branch("agents/one/topic").unwrap();
        assert_eq!(outcome.status, MergeStatus::Conflicted);
        assert!(!outcome.clean());
        assert_eq!(outcome.conflicts, vec![PathBuf::from("base.txt")]);
        assert_eq!(
            git.repo()
                .unwrap()
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .id(),
            before,
            "HEAD must not move"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("base.txt")).unwrap(),
            "ours\n",
            "no conflict markers land in the working tree"
        );
        assert!(
            git.status()
                .unwrap()
                .values()
                .all(|s| *s != FileState::Conflicted),
            "the index is left clean"
        );
    }

    #[test]
    fn an_already_merged_branch_is_a_no_op() {
        let (_dir, git) = hub();
        let head = git.read_ref("refs/heads/main").unwrap().unwrap();
        git.repo()
            .unwrap()
            .reference(
                "refs/heads/agents/one/topic",
                head.to_git2().unwrap(),
                false,
                "at base",
            )
            .unwrap();
        let outcome = git.merge_branch("agents/one/topic").unwrap();
        assert_eq!(outcome.status, MergeStatus::AlreadyUpToDate);
        assert!(!outcome.advanced());
    }

    #[test]
    fn a_dirty_tree_is_refused_rather_than_merged_over() {
        let (dir, git) = hub();
        branch_with(&git, "refs/heads/agents/one/topic", &[("new.txt", "hi\n")]);
        std::fs::write(dir.path().join("base.txt"), "edited\n").unwrap();
        let error = git
            .merge_branch("agents/one/topic")
            .unwrap_err()
            .to_string();
        assert!(error.contains("commit or stash"), "{error}");
        assert!(!dir.path().join("new.txt").exists(), "nothing was written");
    }

    /// An ignored file where the branch has a tracked one is the user's,
    /// and git would count it expendable: the merge is refused, naming it,
    /// before anything moves.
    #[test]
    fn an_ignored_file_in_the_way_is_refused_rather_than_written_over() {
        let (dir, git) = hub();
        branch_with(
            &git,
            "refs/heads/agents/one/topic",
            &[("data.log", "theirs\n")],
        );
        std::fs::write(dir.path().join(".git/info/exclude"), "data.log\n").unwrap();
        std::fs::write(dir.path().join("data.log"), "mine, ignored\n").unwrap();
        let head = git.repo().unwrap().head().unwrap().target();
        let error = git
            .fast_forward_branch("agents/one/topic")
            .unwrap_err()
            .to_string();
        assert!(error.contains("data.log"), "{error}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("data.log")).unwrap(),
            "mine, ignored\n"
        );
        assert_eq!(
            git.repo().unwrap().head().unwrap().target(),
            head,
            "nothing moved"
        );
    }

    #[test]
    fn merging_the_current_branch_into_itself_is_refused() {
        let (_dir, git) = hub();
        let error = git.merge_branch("main").unwrap_err().to_string();
        assert!(error.contains("the branch you are on"), "{error}");
    }
}
