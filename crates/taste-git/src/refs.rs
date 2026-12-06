//! Arbitrary-ref read/write, and the branch data a review inbox renders.
//!
//! Two things live here, both plumbing for docs/ENVIRONMENTS.md:
//!
//! - **The `refs/taste/*` substrate.** The IDE's bookkeeping lives on refs
//!   in the user's checkout, so the IDE must be able to commit a tree to a
//!   ref it chooses **without touching HEAD, the index, or the working
//!   tree** — the user is working in that checkout, and bookkeeping must be
//!   invisible to them.
//!   Ref updates are compare-and-swap against the tip the new commit's parent
//!   was read from, so two writers racing produce a chain, never a silent
//!   overwrite.
//! - **Branch enumeration by prefix**, plus merge base and ahead/behind — the
//!   per-row data of the published-`agents/*` review inbox.
//!
//! Everything is libgit2 and runs no hooks (see [`crate::mediate`]), takes
//! its repository as a parameter, and blocks: callers wrap it in
//! `spawn_blocking`.

use crate::Oid;
use anyhow::{bail, Context, Result};

use crate::GitWorkspace;

/// One change to a ref's tree. `content: None` deletes the path; deleting a
/// path that is not there is a no-op, so callers can be idempotent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefFile {
    /// Repository-relative path, forward slashes. Nested paths are fine.
    pub path: String,
    pub content: Option<Vec<u8>>,
}

impl RefFile {
    pub fn write(path: impl Into<String>, content: impl Into<Vec<u8>>) -> Self {
        Self {
            path: path.into(),
            content: Some(content.into()),
        }
    }

    pub fn delete(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            content: None,
        }
    }
}

/// One blob in the tree at a ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefTreeEntry {
    /// Full path from the tree root, forward slashes.
    pub path: String,
    pub oid: Oid,
    pub size: usize,
}

/// The file listing at a ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefTree {
    /// The commit the ref points at.
    pub commit: Oid,
    /// Blobs, sorted by path.
    pub entries: Vec<RefTreeEntry>,
}

impl RefTree {
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.path.as_str())
    }
}

/// A branch as a review-inbox row wants it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchInfo {
    /// Shorthand name, e.g. `agents/env-1/topic`.
    pub name: String,
    pub oid: Oid,
    /// Committer time of the tip, seconds since the epoch.
    pub last_commit_time: i64,
    /// Subject line of the tip commit.
    pub summary: String,
}

/// How a branch stands against a base — the whole of a review row's
/// "3 ahead, 1 behind, forked at abc1234".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BranchRelation {
    /// `None` when the histories are unrelated.
    pub merge_base: Option<Oid>,
    /// Commits on the branch that the base does not have.
    pub ahead: usize,
    /// Commits on the base that the branch does not have.
    pub behind: usize,
}

impl GitWorkspace {
    /// Where a ref points, or `None` when it does not exist. Symbolic refs
    /// resolve.
    pub fn read_ref(&self, name: &str) -> Result<Option<Oid>> {
        match self.repo()?.find_reference(name) {
            Ok(reference) => Ok(reference.resolve()?.target().map(Oid::from_git2)),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {name}")),
        }
    }

    /// Where a ref points, read through a repository handle opened for the
    /// purpose.
    ///
    /// [`GitWorkspace::read_ref`] is the one to use everywhere else — this
    /// exists only for the compare-and-swap below, where a cached answer is
    /// not merely stale but wrong.
    /// Errors are errors, never "absent": a failure to look is not a
    /// licence to overwrite, and the caller must retry rather than assume
    /// the ref is not there.
    fn read_ref_uncached(&self, name: &str) -> Result<Option<git2::Oid>> {
        self.repo()?;
        let repo = git2::Repository::open(&self.git_dir)
            .with_context(|| format!("re-opening {} to read {name}", self.git_dir.display()))?;
        let target = match repo.find_reference(name) {
            Ok(reference) => reference.resolve()?.target(),
            Err(e) if e.code() == git2::ErrorCode::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("reading {name}")),
        };
        Ok(target)
    }

    /// Commit `changes` onto `name`'s tip, without touching HEAD, the index,
    /// or the working tree.
    ///
    /// The parent is whatever `name` points at right now (no parent when it
    /// does not exist yet), and the tree is that parent's tree with `changes`
    /// overlaid. The ref update is compare-and-swap against that parent: if
    /// another writer moved the ref in between, this fails rather than
    /// dropping their commit, and the caller can retry on the new tip.
    ///
    /// Returns the new commit's id.
    ///
    /// Refuses `name`s that are not full ref names and the repository's
    /// checked-out branch (committing there behind the user's back would
    /// leave their working tree looking like an uncommitted revert).
    pub fn commit_to_ref(&self, name: &str, changes: &[RefFile], message: &str) -> Result<Oid> {
        self.commit_to_ref_at(name, self.read_ref(name)?, changes, message)
    }

    /// [`GitWorkspace::commit_to_ref`], but onto the tip the caller decided
    /// against rather than whatever the ref points at by the time it runs.
    ///
    /// This is the one to use whenever the *content* of a write depends on
    /// what was read — an id allocated as "one past the highest", a record
    /// numbered after the last, a state changed only because the old one
    /// was seen. `commit_to_ref` reads the tip for itself, which quietly
    /// replays those changes onto a newer tree: the ref grows a perfectly
    /// well-formed chain in which the second writer's file lands on top of
    /// the first writer's, no compare-and-swap fires, and a record is gone.
    /// The swap has to be against the tip the decision was made on, or it
    /// is not guarding the decision.
    ///
    /// `expected` is `None` when the caller read no ref at all.
    pub fn commit_to_ref_at(
        &self,
        name: &str,
        expected: Option<Oid>,
        changes: &[RefFile],
        message: &str,
    ) -> Result<Oid> {
        self.check_ref_writable(name)?;
        let expected = expected.map(Oid::to_git2).transpose()?;

        let parent = match expected {
            Some(oid) => Some(
                self.repo()?
                    .find_commit(oid)
                    .with_context(|| format!("{name} does not point at a commit"))?,
            ),
            None => None,
        };
        let base_tree = match &parent {
            Some(commit) => commit.tree()?,
            None => {
                let empty = self.repo()?.treebuilder(None)?.write()?;
                self.repo()?.find_tree(empty)?
            }
        };

        let mut builder = git2::build::TreeUpdateBuilder::new();
        for change in changes {
            if change.path.is_empty() {
                bail!("empty path in a ref write");
            }
            match &change.content {
                Some(bytes) => {
                    let blob = self.repo()?.blob(bytes)?;
                    builder.upsert(&change.path, blob, git2::FileMode::Blob);
                }
                None => {
                    // Idempotent: only remove what is actually there, since
                    // removing an absent path is an error in libgit2.
                    if base_tree
                        .get_path(std::path::Path::new(&change.path))
                        .is_ok()
                    {
                        builder.remove(&change.path);
                    }
                }
            }
        }
        let tree_id = builder
            .create_updated(self.repo()?, &base_tree)
            .with_context(|| format!("building the tree for {name}"))?;
        let tree = self.repo()?.find_tree(tree_id)?;

        self.commit_tree_to_ref(name, expected, parent.as_ref(), &tree, message)
            .map(Oid::from_git2)
    }

    /// Whether this ref may be written at all: a full ref name, and not the
    /// branch the user has checked out (committing there behind their back
    /// would leave their working tree looking like an uncommitted revert).
    pub(crate) fn check_ref_writable(&self, name: &str) -> Result<()> {
        if !git2::Reference::is_valid_name(name) || !name.starts_with("refs/") {
            bail!("{name} is not a valid ref name");
        }
        if self.head_ref_name().as_deref() == Some(name) {
            bail!("refusing to commit onto the checked-out branch {name}");
        }
        Ok(())
    }

    /// Commit a tree that is already in the object database onto `name`,
    /// compare-and-swapping against `expected`.
    ///
    /// The one copy of this: every `refs/taste/*` writer goes through it,
    /// so the locking discipline below is stated once. `parent` is separate
    /// from `expected` because they are not always the same commit — a
    /// worktree snapshot parents itself on HEAD the first time, when the
    /// ref it is swapping against does not exist yet.
    pub(crate) fn commit_tree_to_ref(
        &self,
        name: &str,
        expected: Option<git2::Oid>,
        parent: Option<&git2::Commit<'_>>,
        tree: &git2::Tree<'_>,
        message: &str,
    ) -> Result<git2::Oid> {
        let signature = self.ref_signature()?;
        let parents: Vec<&git2::Commit> = parent.into_iter().collect();
        // `None` for the ref: this commit lands nowhere until the
        // compare-and-swap below says it may.
        let commit = self
            .repo()?
            .commit(None, &signature, &signature, message, tree, &parents)
            .with_context(|| format!("committing to {name}"))?;
        self.swap_ref(name, expected, commit, message)?;
        Ok(commit)
    }

    /// Move `name` from `expected` to `commit`, or fail without moving it.
    /// `commit` must already be in the object database.
    pub(crate) fn swap_ref(
        &self,
        name: &str,
        expected: Option<git2::Oid>,
        commit: git2::Oid,
        message: &str,
    ) -> Result<()> {
        // The compare-and-swap, under the ref's own lock.
        //
        // Two things here are load-bearing, and both were learned the hard
        // way from two writers creating the same ref at the same moment:
        //
        // 1. `Repository::reference*` is not enough on its own. It tests
        //    whether the ref may be written *before* it takes the lock, so
        //    two writers that both found no ref can both create it and the
        //    first one's commit is dropped in silence. A transaction locks
        //    first and lets us check afterwards, which is the only order in
        //    which the answer is still true when we act on it.
        // 2. **The check has to read through a handle that has not seen the
        //    old state.** libgit2 caches references per `git_repository`,
        //    and a handle that looked at this ref before another thread
        //    created it goes on reporting it absent — under the lock, which
        //    makes the lock worthless. Opening the repository for the
        //    verification is a few microseconds on a path taken once per
        //    ref write, and it is the difference between a compare-and-swap
        //    and a coin toss.
        let mut tx = self
            .repo()?
            .transaction()
            .with_context(|| format!("locking {name}"))?;
        tx.lock_ref(name)
            .with_context(|| format!("{name} is locked by another writer; retry"))?;
        let current = self.read_ref_uncached(name)?;
        if current != expected {
            bail!(
                "{name} moved under this write; retry on its tip (expected {}, found {})",
                expected.map(|o| o.to_string()).unwrap_or("nothing".into()),
                current.map(|o| o.to_string()).unwrap_or("nothing".into()),
            );
        }
        tx.set_target(name, commit, None, message)
            .with_context(|| format!("writing {name}"))?;
        tx.commit().with_context(|| format!("committing {name}"))?;
        Ok(())
    }

    /// The file listing at a ref, or `None` when the ref does not exist.
    pub fn read_tree_at_ref(&self, name: &str) -> Result<Option<RefTree>> {
        let Some(oid) = self.read_ref(name)? else {
            return Ok(None);
        };
        let commit = self
            .repo()?
            .find_commit(oid.to_git2()?)
            .with_context(|| format!("{name} does not point at a commit"))?;
        let tree = commit.tree()?;
        let mut entries = Vec::new();
        let mut walk_error = None;
        let repo = self.repo()?;
        tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
            if entry.kind() != Some(git2::ObjectType::Blob) {
                return git2::TreeWalkResult::Ok;
            }
            let Some(entry_name) = entry.name().ok() else {
                return git2::TreeWalkResult::Ok;
            };
            match repo.find_blob(entry.id()) {
                Ok(blob) => entries.push(RefTreeEntry {
                    path: format!("{dir}{entry_name}"),
                    oid: Oid::from_git2(entry.id()),
                    size: blob.content().len(),
                }),
                Err(e) => {
                    walk_error = Some(e);
                    return git2::TreeWalkResult::Abort;
                }
            }
            git2::TreeWalkResult::Ok
        })?;
        if let Some(e) = walk_error {
            return Err(e).with_context(|| format!("reading the tree at {name}"));
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Some(RefTree {
            commit: oid,
            entries,
        }))
    }

    /// One file's bytes at a ref, or `None` when either the ref or the path
    /// is absent.
    pub fn read_file_at_ref(&self, name: &str, path: &str) -> Result<Option<Vec<u8>>> {
        let Some(oid) = self.read_ref(name)? else {
            return Ok(None);
        };
        let tree = self.repo()?.find_commit(oid.to_git2()?)?.tree()?;
        let Ok(entry) = tree.get_path(std::path::Path::new(path)) else {
            return Ok(None);
        };
        let Ok(blob) = self.repo()?.find_blob(entry.id()) else {
            return Ok(None);
        };
        Ok(Some(blob.content().to_vec()))
    }

    /// Raw bytes of a blob, for entries a listing already named.
    pub fn read_blob(&self, oid: Oid) -> Result<Vec<u8>> {
        Ok(self.repo()?.find_blob(oid.to_git2()?)?.content().to_vec())
    }

    /// Delete a ref, ignoring one that is already gone.
    /// Point `name` at `oid`, creating or moving it. For refs the IDE owns
    /// outright — a peer's branch mirrored from its checkout in a VM —
    /// where the history is whatever the other side says it is.
    pub fn set_ref(&self, name: &str, oid: Oid) -> Result<()> {
        if !git2::Reference::is_valid_name(name) || !name.starts_with("refs/") {
            bail!("{name} is not a valid ref name");
        }
        self.repo()?
            .reference(name, oid.to_git2()?, true, "taste-ide: set")
            .with_context(|| format!("setting {name}"))?;
        Ok(())
    }

    /// Whether the IDE was the last to move `name`: its reflog's newest
    /// entry is the IDE's (`taste-ide: …`, as [`Self::set_ref`] and the
    /// mirror write them) and the ref is still where that entry left it.
    /// A commit, a reset, a rebase, or a pull of the user's writes an entry
    /// of its own, so a ref this says yes to holds nothing the user put
    /// there — the checkout's copy of a branch, which may follow the
    /// checkout wherever it goes, rewrites included (David, 2026-10-05: a
    /// submodule rebased in Personal whose folder copy stayed on the old
    /// commit, its files carried and its branch not). No reflog, or an
    /// empty one, says no: nothing is known about who moved it.
    pub fn moved_only_by_ide(&self, name: &str) -> Result<bool> {
        let Some(now) = self.read_ref(name)? else {
            return Ok(false);
        };
        let Ok(reflog) = self.repo()?.reflog(name) else {
            return Ok(false);
        };
        Ok(reflog.get(0).is_some_and(|entry| {
            Oid::from_git2(entry.id_new()) == now
                && entry
                    .message()
                    .ok()
                    .flatten()
                    .is_some_and(|message| message.starts_with("taste-ide"))
        }))
    }

    /// The first parent of `commit`, or `None` for a root commit. A
    /// snapshot commit's first parent is the HEAD it was taken on.
    pub fn first_parent(&self, commit: Oid) -> Result<Option<Oid>> {
        let commit = self
            .repo()?
            .find_commit(commit.to_git2()?)
            .with_context(|| format!("finding commit {commit}"))?;
        Ok(commit.parent_id(0).ok().map(Oid::from_git2))
    }

    /// Every ref under `prefix` (a namespace such as `refs/taste/vm/`),
    /// with what it points at, sorted by name.
    pub fn refs_under(&self, prefix: &str) -> Result<Vec<(String, Oid)>> {
        let mut out = Vec::new();
        for reference in self.repo()?.references_glob(&format!("{prefix}*"))? {
            let reference = reference?;
            if let (Some(name), Some(oid)) = (reference.name().ok(), reference.target()) {
                out.push((name.to_string(), Oid::from_git2(oid)));
            }
        }
        out.sort();
        Ok(out)
    }

    /// Pin every ref under `from` whose commit the same-named branch here
    /// does not contain — a branch Personal moved past or away from the
    /// folder's — under `to` and its name, so nothing that later moves the
    /// ref under `from` leaves those commits unnamed. How many were pinned.
    /// `from` is a namespace such as `refs/taste/vm/`; `to` one such as
    /// `refs/taste/moved/<vm>/`.
    pub fn pin_uncontained(&self, from: &str, to: &str) -> Result<usize> {
        let mut pinned = 0;
        let repo = self.repo()?;
        for (name, oid) in self.refs_under(from)? {
            let branch = &name[from.len()..];
            let contained = self
                .read_ref(&format!("refs/heads/{branch}"))?
                .is_some_and(|tip| {
                    tip == oid
                        || match (tip.to_git2(), oid.to_git2()) {
                            (Ok(tip), Ok(oid)) => {
                                repo.graph_descendant_of(tip, oid).unwrap_or(false)
                            }
                            _ => false,
                        }
                });
            if !contained {
                self.set_ref(&format!("{to}{branch}"), oid)?;
                pinned += 1;
            }
        }
        Ok(pinned)
    }

    pub fn delete_ref(&self, name: &str) -> Result<()> {
        if self.head_ref_name().as_deref() == Some(name) {
            bail!("refusing to delete the checked-out branch {name}");
        }
        match self.repo()?.find_reference(name) {
            Ok(mut reference) => {
                reference.delete()?;
                Ok(())
            }
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("deleting {name}")),
        }
    }

    /// Local branches whose shorthand starts with `prefix` (e.g. `agents/`),
    /// newest tip first — the review inbox's rows, in the order it shows
    /// them. An empty prefix means every local branch.
    pub fn branches_matching(&self, prefix: &str) -> Result<Vec<BranchInfo>> {
        let mut out = Vec::new();
        for branch in self.repo()?.branches(Some(git2::BranchType::Local))? {
            let (branch, _) = branch?;
            let Some(name) = branch.name()?.map(str::to_string) else {
                continue; // non-UTF-8 branch name
            };
            if !name.starts_with(prefix) {
                continue;
            }
            let Ok(tip) = branch.get().peel_to_commit() else {
                continue;
            };
            out.push(BranchInfo {
                name,
                oid: Oid::from_git2(tip.id()),
                last_commit_time: tip.time().seconds(),
                summary: tip.summary().ok().flatten().unwrap_or("").to_string(),
            });
        }
        out.sort_by(|a, b| {
            b.last_commit_time
                .cmp(&a.last_commit_time)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(out)
    }

    /// Merge base of two revisions (branch names, full refs, or ids).
    /// `None` when the histories are unrelated.
    pub fn merge_base(&self, a: &str, b: &str) -> Result<Option<Oid>> {
        let a = self.resolve_commit(a)?;
        let b = self.resolve_commit(b)?;
        match self.repo()?.merge_base(a, b) {
            Ok(oid) => Ok(Some(Oid::from_git2(oid))),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(e) => Err(e).context("computing the merge base"),
        }
    }

    /// Merge base of a revision with HEAD — the diff base a review row opens
    /// against.
    pub fn merge_base_with(&self, rev: &str) -> Result<Option<Oid>> {
        self.merge_base("HEAD", rev)
    }

    /// How many commits `rev` has that `base` does not, and vice versa.
    /// Cheap: libgit2 walks only the symmetric difference.
    pub fn ahead_behind(&self, rev: &str, base: &str) -> Result<(usize, usize)> {
        let rev = self.resolve_commit(rev)?;
        let base = self.resolve_commit(base)?;
        Ok(self.repo()?.graph_ahead_behind(rev, base)?)
    }

    /// Merge base and ahead/behind in one call — a whole review-inbox row.
    pub fn relation_to(&self, rev: &str, base: &str) -> Result<BranchRelation> {
        let (ahead, behind) = self.ahead_behind(rev, base)?;
        Ok(BranchRelation {
            merge_base: self.merge_base(rev, base)?,
            ahead,
            behind,
        })
    }

    fn resolve_commit(&self, rev: &str) -> Result<git2::Oid> {
        Ok(self
            .repo()?
            .revparse_single(rev)
            .with_context(|| format!("resolving {rev}"))?
            .peel_to_commit()
            .with_context(|| format!("{rev} does not name a commit"))?
            .id())
    }

    /// Signature for IDE bookkeeping commits. The project's author when it
    /// names one; otherwise [`crate::NOBODY_NAME`] rather than failing a
    /// bookkeeping write — never the host's identity or the IDE's name,
    /// since a push can carry these commits. Unlike
    /// [`GitWorkspace::commit`], nothing here is the user's authored work.
    pub(crate) fn ref_signature(&self) -> Result<git2::Signature<'static>> {
        self.project_signature()
            .or_else(|_| crate::nobody_signature())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Personal's copy of a branch the folder's branch contains is left
    /// alone; one ahead of it, or on a branch the folder lacks, is pinned.
    #[test]
    fn what_the_folders_branch_lacks_is_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        let sig = git2::Signature::now("t", "t@t").unwrap();
        let tree = repo.treebuilder(None).unwrap().write().unwrap();
        let tree = repo.find_tree(tree).unwrap();
        let first = repo.commit(None, &sig, &sig, "first", &tree, &[]).unwrap();
        let parent = repo.find_commit(first).unwrap();
        let second = repo
            .commit(None, &sig, &sig, "second", &tree, &[&parent])
            .unwrap();
        let ws = crate::GitWorkspace::discover(dir.path()).unwrap();
        ws.set_ref("refs/heads/main", Oid::from_git2(second))
            .unwrap();
        ws.set_ref("refs/heads/topic", Oid::from_git2(first))
            .unwrap();
        // Behind the folder's main: contained. Ahead of topic: not.
        ws.set_ref("refs/taste/vm/main", Oid::from_git2(first))
            .unwrap();
        ws.set_ref("refs/taste/vm/topic", Oid::from_git2(second))
            .unwrap();
        ws.set_ref("refs/taste/vm/agents/i-0001", Oid::from_git2(first))
            .unwrap();
        assert_eq!(
            ws.pin_uncontained("refs/taste/vm/", "refs/taste/moved/vm1/")
                .unwrap(),
            2
        );
        assert_eq!(ws.read_ref("refs/taste/moved/vm1/main").unwrap(), None);
        assert_eq!(
            ws.read_ref("refs/taste/moved/vm1/topic").unwrap(),
            Some(Oid::from_git2(second))
        );
        assert_eq!(
            ws.read_ref("refs/taste/moved/vm1/agents/i-0001").unwrap(),
            Some(Oid::from_git2(first))
        );
    }

    /// A ref the IDE set, and nobody moved since, is the IDE's; one the
    /// user committed to is theirs.
    #[test]
    fn a_ref_last_moved_by_the_ide_is_known_as_such() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        let sig = git2::Signature::now("t", "t@t").unwrap();
        let tree = repo.treebuilder(None).unwrap().write().unwrap();
        let tree = repo.find_tree(tree).unwrap();
        let first = repo
            .commit(Some("HEAD"), &sig, &sig, "first", &tree, &[])
            .unwrap();
        let ws = crate::GitWorkspace::discover(dir.path()).unwrap();
        ws.set_ref("refs/heads/side", Oid::from_git2(first))
            .unwrap();
        assert!(ws.moved_only_by_ide("refs/heads/side").unwrap());
        let parent = repo.find_commit(first).unwrap();
        repo.commit(
            Some("refs/heads/side"),
            &sig,
            &sig,
            "mine",
            &tree,
            &[&parent],
        )
        .unwrap();
        assert!(
            !ws.moved_only_by_ide("refs/heads/side").unwrap(),
            "the user committed"
        );
        assert!(!ws.moved_only_by_ide("refs/heads/none").unwrap());
    }
    use std::fs;
    use std::path::Path;

    const REF: &str = "refs/taste/example";

    fn temp_repo() -> (tempfile::TempDir, GitWorkspace) {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Test").unwrap();
        config
            .set_str("user.email", "test@example.invalid")
            .unwrap();
        drop(repo);
        let ws = GitWorkspace::discover(dir.path()).unwrap();
        fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        ws.stage(Path::new("a.txt")).unwrap();
        ws.commit("base").unwrap();
        (dir, ws)
    }

    #[test]
    fn missing_refs_read_as_absent() {
        let (_dir, ws) = temp_repo();
        assert_eq!(ws.read_ref(REF).unwrap(), None);
        assert_eq!(ws.read_tree_at_ref(REF).unwrap(), None);
        assert_eq!(ws.read_file_at_ref(REF, "notes/1.md").unwrap(), None);
        ws.delete_ref(REF).unwrap(); // idempotent
    }

    #[test]
    fn commit_to_ref_chains_and_leaves_head_alone() {
        let (dir, ws) = temp_repo();
        let head_ref = ws.head_ref_name().unwrap();
        let head_oid = ws.read_ref(&head_ref).unwrap();
        assert!(head_oid.is_some());

        let first = ws
            .commit_to_ref(
                REF,
                &[RefFile::write(
                    "notes/1.md",
                    "---\nstate: open\n---\nfix it\n",
                )],
                "note 1 written",
            )
            .unwrap();
        assert_eq!(ws.read_ref(REF).unwrap(), Some(first));

        let second = ws
            .commit_to_ref(
                REF,
                &[RefFile::write("notes/2.md", "second\n")],
                "note 2 written",
            )
            .unwrap();
        assert_ne!(first, second);

        // Parent chain, oldest last.
        let repo = git2::Repository::open(dir.path()).unwrap();
        let tip = repo.find_commit(second.to_git2().unwrap()).unwrap();
        assert_eq!(tip.parent(0).unwrap().id(), first.to_git2().unwrap());
        assert_eq!(tip.parent(0).unwrap().parent_count(), 0);

        // HEAD, index and working tree are exactly as they were.
        assert_eq!(ws.head_ref_name().unwrap(), head_ref);
        assert_eq!(ws.read_ref(&head_ref).unwrap(), head_oid);
        assert!(ws.status().unwrap().is_empty(), "working tree stayed clean");
        assert!(!ws.has_staged_changes().unwrap());
        let mut names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec![".git".to_string(), "a.txt".to_string()]);
        assert_eq!(
            fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "one\n"
        );
    }

    #[test]
    fn sequential_writers_chain_on_each_others_tips() {
        let (dir, first_handle) = temp_repo();
        // A second handle on the same repository, as a second blocking task
        // would hold.
        let second_handle = GitWorkspace::discover(dir.path()).unwrap();

        let a = first_handle
            .commit_to_ref(REF, &[RefFile::write("a", "a")], "a")
            .unwrap();
        let b = second_handle
            .commit_to_ref(REF, &[RefFile::write("b", "b")], "b")
            .unwrap();
        let c = first_handle
            .commit_to_ref(REF, &[RefFile::write("c", "c")], "c")
            .unwrap();

        let repo = git2::Repository::open(dir.path()).unwrap();
        let tip = repo.find_commit(c.to_git2().unwrap()).unwrap();
        assert_eq!(tip.parent(0).unwrap().id(), b.to_git2().unwrap());
        assert_eq!(
            tip.parent(0).unwrap().parent(0).unwrap().id(),
            a.to_git2().unwrap()
        );

        // Every write is still in the tree: nobody clobbered anybody.
        let tree = first_handle.read_tree_at_ref(REF).unwrap().unwrap();
        let paths: Vec<&str> = tree.paths().collect();
        assert_eq!(paths, vec!["a", "b", "c"]);
    }

    #[test]
    fn a_stale_parent_is_refused_rather_than_clobbering() {
        let (dir, ws) = temp_repo();
        let first = ws
            .commit_to_ref(REF, &[RefFile::write("a", "a")], "a")
            .unwrap();

        // Someone else moves the ref between our read and our write. The
        // compare-and-swap is what makes that safe; here we drive it
        // directly, since the public API always reads the tip itself.
        let repo = git2::Repository::open(dir.path()).unwrap();
        let other = ws
            .commit_to_ref(REF, &[RefFile::write("b", "b")], "b")
            .unwrap();
        assert!(
            repo.reference_matching(
                REF,
                first.to_git2().unwrap(),
                true,
                first.to_git2().unwrap(),
                "stale"
            )
            .is_err(),
            "a write expecting the old tip must fail"
        );
        assert_eq!(ws.read_ref(REF).unwrap(), Some(other));
    }

    #[test]
    fn tree_round_trips_content_and_deletes() {
        let (_dir, ws) = temp_repo();
        let body = "---\nstate: open\nenv: env-1\n---\n\nUnicode: café 🍰\n";
        ws.commit_to_ref(
            REF,
            &[
                RefFile::write("notes/1.md", body),
                RefFile::write("notes/nested/deep/2.md", "deep\n"),
                RefFile::write("index.json", vec![0u8, 159, 146, 150]), // non-UTF-8
            ],
            "seed",
        )
        .unwrap();

        let tree = ws.read_tree_at_ref(REF).unwrap().unwrap();
        let paths: Vec<&str> = tree.paths().collect();
        assert_eq!(
            paths,
            vec!["index.json", "notes/1.md", "notes/nested/deep/2.md"]
        );
        assert_eq!(
            ws.read_file_at_ref(REF, "notes/1.md").unwrap().unwrap(),
            body.as_bytes()
        );
        assert_eq!(
            ws.read_file_at_ref(REF, "notes/nested/deep/2.md")
                .unwrap()
                .unwrap(),
            b"deep\n"
        );
        let binary = tree
            .entries
            .iter()
            .find(|e| e.path == "index.json")
            .unwrap();
        assert_eq!(binary.size, 4);
        assert_eq!(ws.read_blob(binary.oid).unwrap(), vec![0u8, 159, 146, 150]);

        // Update one file, delete another, and delete an absent one.
        ws.commit_to_ref(
            REF,
            &[
                RefFile::write("notes/1.md", "closed\n"),
                RefFile::delete("notes/nested/deep/2.md"),
                RefFile::delete("notes/never-existed.md"),
            ],
            "update",
        )
        .unwrap();
        let paths: Vec<String> = ws
            .read_tree_at_ref(REF)
            .unwrap()
            .unwrap()
            .paths()
            .map(str::to_string)
            .collect();
        assert_eq!(paths, vec!["index.json", "notes/1.md"]);
        assert_eq!(
            ws.read_file_at_ref(REF, "notes/1.md").unwrap().unwrap(),
            b"closed\n"
        );
    }

    #[test]
    fn commit_to_ref_refuses_head_and_bad_names() {
        let (_dir, ws) = temp_repo();
        let head = ws.head_ref_name().unwrap();
        assert!(ws
            .commit_to_ref(&head, &[RefFile::write("x", "x")], "nope")
            .is_err());
        assert!(ws.delete_ref(&head).is_err());
        for name in ["taste/notes", "refs/taste/bad name", "HEAD"] {
            assert!(
                ws.commit_to_ref(name, &[RefFile::write("x", "x")], "nope")
                    .is_err(),
                "{name} should be refused"
            );
        }
    }

    #[test]
    fn branches_matching_prefix_newest_first() {
        let (dir, ws) = temp_repo();
        let repo = git2::Repository::open(dir.path()).unwrap();
        let base = repo.head().unwrap().peel_to_commit().unwrap();
        let sig_time = |secs: i64| {
            git2::Signature::new("Test", "test@example.invalid", &git2::Time::new(secs, 0)).unwrap()
        };

        // Three branches with controlled commit times.
        let tree = base.tree().unwrap();
        let mut tips = Vec::new();
        for (i, name) in ["agents/env-1/alpha", "agents/env-2/beta", "feature/x"]
            .iter()
            .enumerate()
        {
            let sig = sig_time(1_700_000_000 + i as i64 * 100);
            let oid = repo
                .commit(
                    None,
                    &sig,
                    &sig,
                    &format!("work on {name}"),
                    &tree,
                    &[&base],
                )
                .unwrap();
            repo.reference(&format!("refs/heads/{name}"), oid, false, "test")
                .unwrap();
            tips.push(oid);
        }

        let agents = ws.branches_matching("agents/").unwrap();
        assert_eq!(agents.len(), 2, "{agents:?}");
        assert_eq!(agents[0].name, "agents/env-2/beta", "newest first");
        assert_eq!(agents[0].oid, Oid::from_git2(tips[1]));
        assert_eq!(agents[0].summary, "work on agents/env-2/beta");
        assert_eq!(agents[0].last_commit_time, 1_700_000_100);
        assert_eq!(agents[1].name, "agents/env-1/alpha");

        assert_eq!(ws.branches_matching("agents/env-1/").unwrap().len(), 1);
        assert!(ws.branches_matching("nothing/").unwrap().is_empty());
        assert!(
            ws.branches_matching("").unwrap().len() >= 4,
            "empty prefix means all branches"
        );
    }

    #[test]
    fn merge_base_and_ahead_behind() {
        let (dir, ws) = temp_repo();
        let repo = git2::Repository::open(dir.path()).unwrap();
        let base_branch = ws.branch_name().unwrap();
        let fork_point = repo.head().unwrap().peel_to_commit().unwrap().id();

        // Two commits on an agent branch off the fork point.
        ws.create_branch("agents/env-1/topic").unwrap();
        for text in ["two\n", "three\n"] {
            fs::write(dir.path().join("a.txt"), text).unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            ws.commit(text.trim()).unwrap();
        }
        // One commit on the base branch after the fork.
        ws.switch_branch(&base_branch).unwrap();
        fs::write(dir.path().join("b.txt"), "base moved\n").unwrap();
        ws.stage(Path::new("b.txt")).unwrap();
        ws.commit("base moved").unwrap();

        assert_eq!(
            ws.merge_base("agents/env-1/topic", &base_branch).unwrap(),
            Some(Oid::from_git2(fork_point))
        );
        assert_eq!(
            ws.merge_base_with("agents/env-1/topic").unwrap(),
            Some(Oid::from_git2(fork_point)),
            "merge_base_with is against HEAD"
        );
        assert_eq!(
            ws.ahead_behind("agents/env-1/topic", &base_branch).unwrap(),
            (2, 1)
        );
        let relation = ws.relation_to("agents/env-1/topic", &base_branch).unwrap();
        assert_eq!(relation.merge_base, Some(Oid::from_git2(fork_point)));
        assert_eq!((relation.ahead, relation.behind), (2, 1));

        // Unrelated histories have no merge base and are all-ahead.
        let sig = git2::Signature::now("Test", "test@example.invalid").unwrap();
        let empty = repo.treebuilder(None).unwrap().write().unwrap();
        let orphan = repo
            .commit(
                None,
                &sig,
                &sig,
                "orphan",
                &repo.find_tree(empty).unwrap(),
                &[],
            )
            .unwrap();
        repo.reference("refs/heads/orphan", orphan, false, "test")
            .unwrap();
        assert_eq!(ws.merge_base("orphan", &base_branch).unwrap(), None);
        assert_eq!(ws.ahead_behind("orphan", &base_branch).unwrap().0, 1);

        assert!(ws.ahead_behind("no-such-branch", &base_branch).is_err());
    }
}
