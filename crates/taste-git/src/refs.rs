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
//! Everything runs the host's `git` through [`crate::cli::Git`], so it reads a
//! SHA-1 and a SHA-256 repository alike, runs no hooks (see
//! [`crate::mediate`]), and blocks: callers wrap it in `spawn_blocking`. A
//! tree is built in an index of its own ([`ScratchIndex`]), never the
//! user's, and a question that libgit2 answered a ref at a time is one
//! `for-each-ref` or `cat-file --batch`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};

use crate::cli::Git;
use crate::{GitWorkspace, Oid};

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

/// The last line `git` said on its standard error, which is the one that
/// names what went wrong.
pub(crate) fn said(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("git failed")
        .trim()
        .to_string()
}

/// [`Git::run_with_input`], for input that may be larger than a pipe holds.
///
/// `run_with_input` writes everything before it reads anything, which
/// deadlocks once git has printed a pipe's worth of answers to a list of
/// questions longer than that: it stops reading, and the writer stops
/// writing. Here the input goes in from a thread of its own while the
/// output is collected.
pub(crate) fn run_fed<S: AsRef<str>>(git: &Git, args: &[S], input: Vec<u8>) -> Result<Vec<u8>> {
    let mut command = git.command(args);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().context("running git")?;
    let mut stdin = child.stdin.take().context("git's standard input")?;
    // A git that stops reading early (it failed) is an answer the exit
    // status gives, not an error of the write.
    let feeder = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let output = child.wait_with_output().context("waiting for git");
    let _ = feeder.join();
    let output = output?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let verb = args.first().map(|a| a.as_ref()).unwrap_or("git");
    bail!("git {verb}: {}", said(&output.stderr))
}

/// One object as `git cat-file --batch` answers for it: its type and
/// bytes, or `None` when there is no such object.
pub(crate) type Cat = Option<(String, Vec<u8>)>;

/// Every one of `specs` (`<oid>`, `<oid>:<path>`) read in one `cat-file
/// --batch`, in order.
pub(crate) fn cat_batch(git: &Git, specs: &[String]) -> Result<Vec<Cat>> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let mut input = Vec::new();
    for spec in specs {
        if spec.contains('\n') {
            bail!("{spec:?} is not an object name");
        }
        input.extend_from_slice(spec.as_bytes());
        input.push(b'\n');
    }
    let out = run_fed(git, &["cat-file", "--batch"], input)?;
    let mut at = 0;
    let mut answers = Vec::with_capacity(specs.len());
    for _ in specs {
        let end = out[at..]
            .iter()
            .position(|b| *b == b'\n')
            .map(|n| n + at)
            .context("git cat-file stopped before answering every name")?;
        let header = std::str::from_utf8(&out[at..end]).context("git cat-file's header")?;
        at = end + 1;
        if header.ends_with(" missing") || header.ends_with(" ambiguous") {
            answers.push(None);
            continue;
        }
        let mut fields = header.rsplitn(3, ' ');
        let size: usize = fields
            .next()
            .and_then(|n| n.parse().ok())
            .with_context(|| format!("git cat-file's header {header:?}"))?;
        let kind = fields
            .next()
            .with_context(|| format!("git cat-file's header {header:?}"))?
            .to_string();
        let bytes = out
            .get(at..at + size)
            .context("git cat-file ended inside an object")?
            .to_vec();
        at += size + 1;
        answers.push(Some((kind, bytes)));
    }
    Ok(answers)
}

/// An index of its own in the repository's directory, for a tree built
/// without touching the user's: a command run through [`ScratchIndex::git`]
/// reads and writes this one and never `index`. Removed, with any lock
/// left beside it, when dropped.
pub(crate) struct ScratchIndex {
    path: PathBuf,
}

impl ScratchIndex {
    pub(crate) fn new(git_dir: &Path, workdir: &Path) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = if git_dir.is_absolute() {
            git_dir.to_path_buf()
        } else {
            workdir.join(git_dir)
        };
        let path = dir.join(format!(
            "taste-index.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // Git refuses an index file that exists and is not one; a name
        // left by a process that died is not ours to read.
        let _ = std::fs::remove_file(&path);
        Self { path }
    }

    /// `git`, with this index named as its own.
    pub(crate) fn git(&self, git: &Git) -> Git {
        git.clone()
            .env("GIT_INDEX_FILE", &self.path.to_string_lossy())
    }
}

impl Drop for ScratchIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let mut lock = self.path.clone().into_os_string();
        lock.push(".lock");
        let _ = std::fs::remove_file(lock);
    }
}

/// A revision that is safe to hand to a command as an argument: not an
/// option, and one line.
fn rev_arg(rev: &str) -> Result<()> {
    if rev.is_empty() || rev.starts_with('-') || rev.contains('\n') {
        bail!("{rev:?} is not a revision");
    }
    Ok(())
}

impl GitWorkspace {
    /// Where a ref points, or `None` when it does not exist. Symbolic refs
    /// resolve.
    pub fn read_ref(&self, name: &str) -> Result<Option<Oid>> {
        rev_arg(name)?;
        let out = self
            .git()
            .output(&["rev-parse", "--verify", "--quiet", name], None)?;
        match out.status.code() {
            Some(0) => Ok(Some(Oid::parse(&String::from_utf8_lossy(&out.stdout))?)),
            // `--quiet`'s way of saying there is no such ref.
            Some(1) => Ok(None),
            _ => bail!("reading {name}: {}", said(&out.stderr)),
        }
    }

    /// The full name of the ref HEAD points at, even on an unborn branch,
    /// which is exactly the case a publish onto `refs/heads/main` must
    /// still refuse; `None` when HEAD is detached. Read here, with the
    /// writes that guard on it, so the guard does not wait on what the
    /// rest of the crate has moved.
    fn refs_head_ref(&self) -> Option<String> {
        let out = self
            .git()
            .output(&["symbolic-ref", "--quiet", "HEAD"], None)
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
            .filter(|name| !name.is_empty())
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
    ///
    /// The tree is built in an index of its own (`GIT_INDEX_FILE`): the
    /// parent's tree read into it, the changes laid over it as blobs
    /// written straight to the object database, `write-tree` after. The
    /// user's index is never opened.
    pub fn commit_to_ref_at(
        &self,
        name: &str,
        expected: Option<Oid>,
        changes: &[RefFile],
        message: &str,
    ) -> Result<Oid> {
        self.check_ref_writable(name)?;
        if changes.iter().any(|change| change.path.is_empty()) {
            bail!("empty path in a ref write");
        }

        let scratch = ScratchIndex::new(self.git_dir(), self.workdir());
        let git = scratch.git(self.git());
        if let Some(parent) = expected {
            self.git()
                .text(&[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{parent}^{{commit}}"),
                ])
                .with_context(|| format!("{name} does not point at a commit"))?;
            git.run(&["read-tree", parent.as_str()])
                .with_context(|| format!("reading the tree at {name}"))?;
        }

        // `--index-info`, NUL-terminated: `<mode> <oid>\t<path>`, where mode
        // 0 removes the path — and removing one that is not there is
        // nothing, which is the idempotence a caller counts on. An entry
        // a directory or a file stands in the way of is replaced, as a tree
        // of paths means.
        let mut info: Vec<u8> = Vec::new();
        for change in changes {
            match (&change.content, expected) {
                (Some(bytes), _) => {
                    let blob = self
                        .git()
                        .run_with_input(&["hash-object", "-w", "--no-filters", "--stdin"], bytes)?;
                    let blob = Oid::parse(&String::from_utf8_lossy(&blob))?;
                    info.extend_from_slice(format!("100644 {blob}\t{}\0", change.path).as_bytes());
                }
                (None, Some(parent)) => {
                    info.extend_from_slice(
                        format!("0 {}\t{}\0", parent.zero_like(), change.path).as_bytes(),
                    );
                }
                // Nothing there to delete from.
                (None, None) => {}
            }
        }
        if !info.is_empty() {
            run_fed(&git, &["update-index", "-z", "--index-info"], info)
                .with_context(|| format!("building the tree for {name}"))?;
        }
        let tree = git
            .text(&["write-tree"])
            .with_context(|| format!("building the tree for {name}"))?;

        self.commit_tree_to_ref(name, expected, expected, Oid::parse(&tree)?, message)
    }

    /// Whether this ref may be written at all: a full ref name, and not the
    /// branch the user has checked out (committing there behind their back
    /// would leave their working tree looking like an uncommitted revert).
    pub(crate) fn check_ref_writable(&self, name: &str) -> Result<()> {
        self.refs_check_name(name)?;
        if self.refs_head_ref().as_deref() == Some(name) {
            bail!("refusing to commit onto the checked-out branch {name}");
        }
        Ok(())
    }

    /// `name` is a full ref name, as `git check-ref-format` reads one.
    fn refs_check_name(&self, name: &str) -> Result<()> {
        let valid = name.starts_with("refs/")
            && self
                .git()
                .output(&["check-ref-format", name], None)
                .is_ok_and(|out| out.status.success());
        if !valid {
            bail!("{name} is not a valid ref name");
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
        expected: Option<Oid>,
        parent: Option<Oid>,
        tree: Oid,
        message: &str,
    ) -> Result<Oid> {
        let (author, email) = self.ref_author();
        let git = self.git().clone().author(&author, &email);
        let mut args = vec!["commit-tree".to_string(), tree.to_string()];
        if let Some(parent) = parent {
            args.push("-p".into());
            args.push(parent.to_string());
        }
        // The message goes in on standard input, which commit-tree takes
        // as it stands: no newline added, nothing cleaned up. The commit
        // lands nowhere until the swap below says it may.
        let commit = git
            .run_with_input(&args, message.as_bytes())
            .with_context(|| format!("committing to {name}"))?;
        let commit = Oid::parse(&String::from_utf8_lossy(&commit))?;
        self.swap_ref(name, expected, commit, message)?;
        Ok(commit)
    }

    /// Move `name` from `expected` to `commit`, or fail without moving it.
    /// `commit` must already be in the object database.
    ///
    /// `update-ref` with the old value is the compare-and-swap: git takes
    /// the ref's lock, reads what is there under it, and writes only if it
    /// is `expected` (the zero name for "must not exist"), so two writers
    /// that both found no ref cannot both create it, and no handle's cache
    /// of the ref can answer for the lock — the two faults this once had to
    /// be built around by hand.
    pub(crate) fn swap_ref(
        &self,
        name: &str,
        expected: Option<Oid>,
        commit: Oid,
        message: &str,
    ) -> Result<()> {
        let old = expected.unwrap_or_else(|| commit.zero_like());
        let out = self.git().output(
            &[
                "update-ref",
                "-m",
                message,
                name,
                commit.as_str(),
                old.as_str(),
            ],
            None,
        )?;
        if !out.status.success() {
            bail!(
                "{name} moved under this write, or is locked by another writer; retry on its \
                 tip (expected {}: {})",
                expected
                    .map(|o| o.to_string())
                    .unwrap_or_else(|| "nothing".into()),
                said(&out.stderr)
            );
        }
        Ok(())
    }

    /// The file listing at a ref, or `None` when the ref does not exist.
    pub fn read_tree_at_ref(&self, name: &str) -> Result<Option<RefTree>> {
        let Some(oid) = self.read_ref(name)? else {
            return Ok(None);
        };
        // One `ls-tree`: every blob with its size, which the long format
        // gives beside the name (`<mode> <type> <oid> <size>\t<path>`).
        let out = self
            .git()
            .run(&["ls-tree", "-r", "-z", "-l", oid.as_str()])
            .with_context(|| format!("{name} does not point at a commit"))?;
        let mut entries = Vec::new();
        for record in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let Some(tab) = record.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let Ok(path) = std::str::from_utf8(&record[tab + 1..]) else {
                continue; // non-UTF-8 path
            };
            let meta = String::from_utf8_lossy(&record[..tab]);
            let mut fields = meta.split_whitespace();
            let (_mode, kind, id, size) =
                (fields.next(), fields.next(), fields.next(), fields.next());
            if kind != Some("blob") {
                continue;
            }
            let (Some(id), Some(size)) = (id, size.and_then(|n| n.parse().ok())) else {
                bail!("reading the tree at {name}: unreadable entry {meta:?}");
            };
            entries.push(RefTreeEntry {
                path: path.to_string(),
                oid: Oid::parse(id)?,
                size,
            });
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
        let found = cat_batch(self.git(), &[format!("{oid}:{path}")])?;
        Ok(found
            .into_iter()
            .next()
            .flatten()
            .filter(|(kind, _)| kind == "blob")
            .map(|(_, bytes)| bytes))
    }

    /// Raw bytes of a blob, for entries a listing already named.
    pub fn read_blob(&self, oid: Oid) -> Result<Vec<u8>> {
        match cat_batch(self.git(), &[oid.to_string()])?
            .into_iter()
            .next()
        {
            Some(Some((kind, bytes))) if kind == "blob" => Ok(bytes),
            _ => bail!("{oid} is not a blob in this repository"),
        }
    }

    /// Point `name` at `oid`, creating or moving it. For refs the IDE owns
    /// outright — a peer's branch mirrored from its checkout in a VM —
    /// where the history is whatever the other side says it is.
    pub fn set_ref(&self, name: &str, oid: Oid) -> Result<()> {
        self.refs_check_name(name)?;
        self.git()
            .run(&["update-ref", "-m", "taste-ide: set", name, oid.as_str()])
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
        // The newest entry of the reflog: the commit it left the ref at,
        // and its message.
        let Ok(out) = self.git().output(
            &[
                "log",
                "--walk-reflogs",
                "-1",
                "--no-abbrev",
                "--format=%H%x00%gs",
                name,
                "--",
            ],
            None,
        ) else {
            return Ok(false);
        };
        if !out.status.success() {
            return Ok(false);
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let Some((id, message)) = text.trim_end().split_once('\0') else {
            return Ok(false);
        };
        Ok(Oid::parse(id).is_ok_and(|id| id == now) && message.starts_with("taste-ide"))
    }

    /// The first parent of `commit`, or `None` for a root commit. A
    /// snapshot commit's first parent is the HEAD it was taken on.
    pub fn first_parent(&self, commit: Oid) -> Result<Option<Oid>> {
        let out = self
            .git()
            .text(&["rev-list", "--parents", "-n1", commit.as_str()])
            .with_context(|| format!("finding commit {commit}"))?;
        Ok(out
            .split_whitespace()
            .nth(1)
            .and_then(|parent| Oid::parse(parent).ok()))
    }

    /// Every ref under `prefix` (a namespace such as `refs/taste/vm/`),
    /// with what it points at, sorted by name. A symbolic ref has no
    /// target of its own and is left out.
    pub fn refs_under(&self, prefix: &str) -> Result<Vec<(String, Oid)>> {
        // `for-each-ref` takes a directory as a pattern, everything below it
        // at any depth (its `*` stops at a slash); a prefix that ends
        // partway through a name is the directory it is in, and the names
        // that do not start with it are dropped below.
        let directory = prefix.rfind('/').map_or("", |at| &prefix[..=at]);
        let mut args = vec![
            "for-each-ref",
            "--format=%(refname)%00%(symref)%00%(objectname)",
        ];
        if !directory.is_empty() {
            args.push(directory);
        }
        let out = self.git().text(&args)?;
        let mut refs = Vec::new();
        for line in out.lines() {
            let mut fields = line.split('\0');
            let (Some(name), Some(symref), Some(id)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if !symref.is_empty() || !name.starts_with(prefix) {
                continue;
            }
            refs.push((name.to_string(), Oid::parse(id)?));
        }
        refs.sort();
        Ok(refs)
    }

    /// Pin every ref under `from` whose commit the same-named branch here
    /// does not contain — a branch Personal moved past or away from the
    /// folder's — under `to` and its name, so nothing that later moves the
    /// ref under `from` leaves those commits unnamed. How many were pinned.
    /// `from` is a namespace such as `refs/taste/vm/`; `to` one such as
    /// `refs/taste/moved/<vm>/`.
    pub fn pin_uncontained(&self, from: &str, to: &str) -> Result<usize> {
        // Every branch's tip in one listing, rather than one read each.
        let tips: std::collections::HashMap<String, Oid> =
            self.refs_under("refs/heads/")?.into_iter().collect();
        let mut pinned = 0;
        for (name, oid) in self.refs_under(from)? {
            let branch = &name[from.len()..];
            let contained = tips
                .get(&format!("refs/heads/{branch}"))
                .is_some_and(|tip| {
                    *tip == oid
                        || self
                            .git()
                            .output(
                                &["merge-base", "--is-ancestor", oid.as_str(), tip.as_str()],
                                None,
                            )
                            .is_ok_and(|out| out.status.success())
                });
            if !contained {
                self.set_ref(&format!("{to}{branch}"), oid)?;
                pinned += 1;
            }
        }
        Ok(pinned)
    }

    /// Delete a ref, ignoring one that is already gone.
    pub fn delete_ref(&self, name: &str) -> Result<()> {
        rev_arg(name)?;
        if self.refs_head_ref().as_deref() == Some(name) {
            bail!("refusing to delete the checked-out branch {name}");
        }
        self.git()
            .run(&["update-ref", "-d", name])
            .with_context(|| format!("deleting {name}"))?;
        Ok(())
    }

    /// Local branches whose shorthand starts with `prefix` (e.g. `agents/`),
    /// newest tip first — the review inbox's rows, in the order it shows
    /// them. An empty prefix means every local branch.
    pub fn branches_matching(&self, prefix: &str) -> Result<Vec<BranchInfo>> {
        let out = self.git().text(&[
            "for-each-ref",
            "--format=%(refname:lstrip=2)%00%(objectname)%00%(committerdate:unix)%00%(contents:subject)",
            "refs/heads/",
        ])?;
        let mut branches = Vec::new();
        for line in out.lines() {
            let mut fields = line.splitn(4, '\0');
            let (Some(name), Some(id), Some(time), summary) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if !name.starts_with(prefix) {
                continue;
            }
            branches.push(BranchInfo {
                name: name.to_string(),
                oid: Oid::parse(id)?,
                last_commit_time: time.parse().unwrap_or(0),
                summary: summary.unwrap_or("").to_string(),
            });
        }
        branches.sort_by(|a, b| {
            b.last_commit_time
                .cmp(&a.last_commit_time)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(branches)
    }

    /// Merge base of two revisions (branch names, full refs, or ids).
    /// `None` when the histories are unrelated.
    pub fn merge_base(&self, a: &str, b: &str) -> Result<Option<Oid>> {
        rev_arg(a)?;
        rev_arg(b)?;
        let out = self.git().output(
            &[
                "merge-base",
                &format!("{a}^{{commit}}"),
                &format!("{b}^{{commit}}"),
            ],
            None,
        )?;
        match out.status.code() {
            Some(0) => Ok(Some(Oid::parse(&String::from_utf8_lossy(&out.stdout))?)),
            // Unrelated histories: no base, and nothing wrong.
            Some(1) => Ok(None),
            _ => bail!(
                "computing the merge base of {a} and {b}: {}",
                said(&out.stderr)
            ),
        }
    }

    /// Merge base of a revision with HEAD — the diff base a review row opens
    /// against.
    pub fn merge_base_with(&self, rev: &str) -> Result<Option<Oid>> {
        self.merge_base("HEAD", rev)
    }

    /// How many commits `rev` has that `base` does not, and vice versa.
    /// Cheap: git walks only the symmetric difference.
    pub fn ahead_behind(&self, rev: &str, base: &str) -> Result<(usize, usize)> {
        rev_arg(rev)?;
        rev_arg(base)?;
        let out = self
            .git()
            .text(&[
                "rev-list",
                "--left-right",
                "--count",
                &format!("{rev}^{{commit}}...{base}^{{commit}}"),
                "--",
            ])
            .with_context(|| format!("counting {rev} against {base}"))?;
        let mut counts = out.split_whitespace().map(|n| n.parse::<usize>());
        match (counts.next(), counts.next()) {
            (Some(Ok(ahead)), Some(Ok(behind))) => Ok((ahead, behind)),
            _ => bail!("counting {rev} against {base}: unreadable answer {out:?}"),
        }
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

    /// Who an IDE bookkeeping commit is by: the project's author when it
    /// names one (the repository's own `user.name` and `user.email`, the
    /// local level only); otherwise [`crate::NOBODY_NAME`] rather than
    /// failing a bookkeeping write — never the host's identity or the IDE's
    /// name, since a push can carry these commits. Unlike
    /// [`GitWorkspace::commit`], nothing here is the user's authored work.
    pub(crate) fn ref_author(&self) -> (String, String) {
        let local = |key: &str| {
            self.git()
                .output(&["config", "--local", "--get", key], None)
                .ok()
                .filter(|out| out.status.success())
                .and_then(|out| String::from_utf8(out.stdout).ok())
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        match (local("user.name"), local("user.email")) {
            (Some(name), Some(email)) => (name, email),
            _ => (
                crate::NOBODY_NAME.to_string(),
                crate::NOBODY_EMAIL.to_string(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::fixtures::{repository, FORMATS};
    use std::fs;

    const REF: &str = "refs/taste/example";

    /// `git` in `dir`, as the tests' author, its output as text.
    fn g(dir: &Path, args: &[&str]) -> String {
        Git::at(dir)
            .author("Test", "test@example.invalid")
            .text(args)
            .unwrap()
    }

    /// A repository on `main` in `format`, made by git: README.md and `a.txt`
    /// committed, the repository naming its own author.
    fn temp_repo(format: &str) -> (tempfile::TempDir, GitWorkspace) {
        let dir = repository(format);
        g(dir.path(), &["config", "user.name", "Test"]);
        g(
            dir.path(),
            &["config", "user.email", "test@example.invalid"],
        );
        fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        g(dir.path(), &["add", "a.txt"]);
        g(dir.path(), &["commit", "-q", "-m", "base"]);
        let ws = GitWorkspace::discover(dir.path()).unwrap();
        (dir, ws)
    }

    /// A commit of HEAD's tree on `parent`, not on any ref.
    fn commit_on(dir: &Path, parent: Option<&str>, message: &str) -> Oid {
        let tree = g(dir, &["rev-parse", "HEAD^{tree}"]);
        let mut args = vec!["commit-tree", tree.as_str()];
        if let Some(parent) = parent {
            args.extend(["-p", parent]);
        }
        args.extend(["-m", message]);
        Oid::parse(&g(dir, &args)).unwrap()
    }

    /// Personal's copy of a branch the folder's branch contains is left
    /// alone; one ahead of it, or on a branch the folder lacks, is pinned.
    #[test]
    fn what_the_folders_branch_lacks_is_pinned() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            let first = commit_on(dir.path(), None, "first");
            let second = commit_on(dir.path(), Some(first.as_str()), "second");
            ws.set_ref("refs/heads/main", second).unwrap();
            ws.set_ref("refs/heads/topic", first).unwrap();
            // Behind the folder's main: contained. Ahead of topic: not.
            ws.set_ref("refs/taste/vm/main", first).unwrap();
            ws.set_ref("refs/taste/vm/topic", second).unwrap();
            ws.set_ref("refs/taste/vm/agents/i-0001", first).unwrap();
            assert_eq!(
                ws.pin_uncontained("refs/taste/vm/", "refs/taste/moved/vm1/")
                    .unwrap(),
                2,
                "{format}"
            );
            assert_eq!(ws.read_ref("refs/taste/moved/vm1/main").unwrap(), None);
            assert_eq!(
                ws.read_ref("refs/taste/moved/vm1/topic").unwrap(),
                Some(second)
            );
            assert_eq!(
                ws.read_ref("refs/taste/moved/vm1/agents/i-0001").unwrap(),
                Some(first)
            );
            let listed = ws.refs_under("refs/taste/moved/vm1/").unwrap();
            let names: Vec<&str> = listed.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(
                names,
                vec![
                    "refs/taste/moved/vm1/agents/i-0001",
                    "refs/taste/moved/vm1/topic"
                ]
            );
        }
    }

    /// A ref the IDE set, and nobody moved since, is the IDE's; one the
    /// user committed to is theirs.
    #[test]
    fn a_ref_last_moved_by_the_ide_is_known_as_such() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            let first = ws.read_ref("HEAD").unwrap().unwrap();
            ws.set_ref("refs/heads/side", first).unwrap();
            assert!(ws.moved_only_by_ide("refs/heads/side").unwrap(), "{format}");
            g(dir.path(), &["switch", "-q", "side"]);
            g(dir.path(), &["commit", "-q", "--allow-empty", "-m", "mine"]);
            assert!(
                !ws.moved_only_by_ide("refs/heads/side").unwrap(),
                "the user committed"
            );
            assert!(!ws.moved_only_by_ide("refs/heads/none").unwrap());
        }
    }

    #[test]
    fn missing_refs_read_as_absent() {
        for format in FORMATS {
            let (_dir, ws) = temp_repo(format);
            assert_eq!(ws.read_ref(REF).unwrap(), None);
            assert_eq!(ws.read_tree_at_ref(REF).unwrap(), None);
            assert_eq!(ws.read_file_at_ref(REF, "notes/1.md").unwrap(), None);
            ws.delete_ref(REF).unwrap(); // idempotent
        }
        // An unborn branch has no HEAD to read.
        let dir = tempfile::tempdir().unwrap();
        Git::at(dir.path())
            .run(&["init", "-q", "--object-format=sha256"])
            .unwrap();
        let ws = GitWorkspace::discover(dir.path()).unwrap();
        assert_eq!(ws.read_ref("HEAD").unwrap(), None);
    }

    #[test]
    fn commit_to_ref_chains_and_leaves_head_alone() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            let head_oid = ws.read_ref("refs/heads/main").unwrap();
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
            assert_eq!(first.is_sha256(), format == "sha256");

            let second = ws
                .commit_to_ref(
                    REF,
                    &[RefFile::write("notes/2.md", "second\n")],
                    "note 2 written",
                )
                .unwrap();
            assert_ne!(first, second);

            // Parent chain, oldest last.
            assert_eq!(
                g(dir.path(), &["rev-parse", &format!("{second}^")]),
                first.as_str()
            );
            assert_eq!(
                g(
                    dir.path(),
                    &["rev-list", "--parents", "-n1", first.as_str()]
                ),
                first.as_str(),
                "the first has no parent"
            );
            // The message went in as written, and the author is the
            // project's.
            assert_eq!(
                g(
                    dir.path(),
                    &["log", "-1", "--format=%an|%B", second.as_str()]
                )
                .trim_end(),
                "Test|note 2 written"
            );

            // HEAD, index and working tree are exactly as they were.
            assert_eq!(ws.read_ref("refs/heads/main").unwrap(), head_oid);
            assert_eq!(g(dir.path(), &["status", "--porcelain"]), "");
            assert_eq!(g(dir.path(), &["diff", "--cached", "--name-only"]), "");
            let mut names: Vec<String> = fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                .collect();
            names.sort();
            assert_eq!(names, vec![".git", "README.md", "a.txt"]);
            let leftovers: Vec<String> = fs::read_dir(dir.path().join(".git"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                .filter(|n| n.starts_with("taste-index"))
                .collect();
            assert!(leftovers.is_empty(), "{leftovers:?}");
        }
    }

    #[test]
    fn sequential_writers_chain_on_each_others_tips() {
        for format in FORMATS {
            let (dir, first_handle) = temp_repo(format);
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

            assert_eq!(g(dir.path(), &["rev-parse", &format!("{c}^")]), b.as_str());
            assert_eq!(g(dir.path(), &["rev-parse", &format!("{c}^^")]), a.as_str());

            // Every write is still in the tree: nobody clobbered anybody.
            let tree = first_handle.read_tree_at_ref(REF).unwrap().unwrap();
            let paths: Vec<&str> = tree.paths().collect();
            assert_eq!(paths, vec!["a", "b", "c"]);
        }
    }

    #[test]
    fn a_stale_parent_is_refused_rather_than_clobbering() {
        for format in FORMATS {
            let (_dir, ws) = temp_repo(format);
            let first = ws
                .commit_to_ref(REF, &[RefFile::write("a", "a")], "a")
                .unwrap();

            // Someone else moves the ref between our read and our write. The
            // compare-and-swap is what makes that safe; here we drive it
            // directly, since the public API always reads the tip itself.
            let other = ws
                .commit_to_ref(REF, &[RefFile::write("b", "b")], "b")
                .unwrap();
            let stale = ws.commit_tree_to_ref(
                REF,
                Some(first),
                Some(first),
                ws.git()
                    .text(&["rev-parse", "HEAD^{tree}"])
                    .map(|t| Oid::parse(&t).unwrap())
                    .unwrap(),
                "stale",
            );
            assert!(stale.is_err(), "a write expecting the old tip must fail");
            // And a create over a ref that exists is the same refusal.
            assert!(ws.swap_ref(REF, None, first, "stale").is_err());
            assert_eq!(ws.read_ref(REF).unwrap(), Some(other));
        }
    }

    #[test]
    fn tree_round_trips_content_and_deletes() {
        for format in FORMATS {
            let (_dir, ws) = temp_repo(format);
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
            assert_eq!(ws.read_file_at_ref(REF, "notes").unwrap(), None, "a tree");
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
    }

    #[test]
    fn commit_to_ref_refuses_head_and_bad_names() {
        for format in FORMATS {
            let (_dir, ws) = temp_repo(format);
            let head = "refs/heads/main";
            assert!(ws
                .commit_to_ref(head, &[RefFile::write("x", "x")], "nope")
                .is_err());
            assert!(ws.delete_ref(head).is_err());
            for name in ["taste/notes", "refs/taste/bad name", "HEAD", "-x"] {
                assert!(
                    ws.commit_to_ref(name, &[RefFile::write("x", "x")], "nope")
                        .is_err(),
                    "{name} should be refused"
                );
            }
            assert!(ws
                .commit_to_ref(REF, &[RefFile::write("", "x")], "nope")
                .is_err());
        }
    }

    #[test]
    fn branches_matching_prefix_newest_first() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            let base = ws.read_ref("HEAD").unwrap().unwrap();
            let tree = g(dir.path(), &["rev-parse", "HEAD^{tree}"]);

            // Three branches with controlled commit times.
            let mut tips = Vec::new();
            for (i, name) in ["agents/env-1/alpha", "agents/env-2/beta", "feature/x"]
                .iter()
                .enumerate()
            {
                let date = format!("{} +0000", 1_700_000_000 + i as i64 * 100);
                let oid = Git::at(dir.path())
                    .author("Test", "test@example.invalid")
                    .env("GIT_COMMITTER_DATE", &date)
                    .env("GIT_AUTHOR_DATE", &date)
                    .text(&[
                        "commit-tree",
                        &tree,
                        "-p",
                        base.as_str(),
                        "-m",
                        &format!("work on {name}"),
                    ])
                    .unwrap();
                g(
                    dir.path(),
                    &["update-ref", &format!("refs/heads/{name}"), &oid],
                );
                tips.push(Oid::parse(&oid).unwrap());
            }

            let agents = ws.branches_matching("agents/").unwrap();
            assert_eq!(agents.len(), 2, "{agents:?}");
            assert_eq!(agents[0].name, "agents/env-2/beta", "newest first");
            assert_eq!(agents[0].oid, tips[1]);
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
    }

    #[test]
    fn merge_base_and_ahead_behind() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            let base_branch = "main";
            let fork_point = ws.read_ref("HEAD").unwrap().unwrap();

            // Two commits on an agent branch off the fork point.
            g(dir.path(), &["switch", "-q", "-c", "agents/env-1/topic"]);
            for text in ["two\n", "three\n"] {
                fs::write(dir.path().join("a.txt"), text).unwrap();
                g(dir.path(), &["commit", "-q", "-a", "-m", text.trim()]);
            }
            // One commit on the base branch after the fork.
            g(dir.path(), &["switch", "-q", base_branch]);
            fs::write(dir.path().join("b.txt"), "base moved\n").unwrap();
            g(dir.path(), &["add", "b.txt"]);
            g(dir.path(), &["commit", "-q", "-m", "base moved"]);

            assert_eq!(
                ws.merge_base("agents/env-1/topic", base_branch).unwrap(),
                Some(fork_point)
            );
            assert_eq!(
                ws.merge_base_with("agents/env-1/topic").unwrap(),
                Some(fork_point),
                "merge_base_with is against HEAD"
            );
            assert_eq!(
                ws.ahead_behind("agents/env-1/topic", base_branch).unwrap(),
                (2, 1)
            );
            let relation = ws.relation_to("agents/env-1/topic", base_branch).unwrap();
            assert_eq!(relation.merge_base, Some(fork_point));
            assert_eq!((relation.ahead, relation.behind), (2, 1));

            // Unrelated histories have no merge base and are all-ahead.
            let empty = g(dir.path(), &["hash-object", "-t", "tree", "/dev/null"]);
            let orphan = g(dir.path(), &["commit-tree", &empty, "-m", "orphan"]);
            g(dir.path(), &["update-ref", "refs/heads/orphan", &orphan]);
            assert_eq!(ws.merge_base("orphan", base_branch).unwrap(), None);
            assert_eq!(ws.ahead_behind("orphan", base_branch).unwrap().0, 1);

            assert!(ws.ahead_behind("no-such-branch", base_branch).is_err());
            assert!(ws.merge_base("--all", base_branch).is_err());
            assert_eq!(
                ws.first_parent(fork_point).unwrap(),
                Some(
                    Oid::parse(&g(dir.path(), &["rev-parse", &format!("{fork_point}^")])).unwrap()
                )
            );
            let root = Oid::parse(&orphan).unwrap();
            assert_eq!(ws.first_parent(root).unwrap(), None);
        }
    }
}
