//! Merging a published branch into the one the user is standing on.
//!
//! The review inbox's one non-destructive bulk op. Two rules shape all of
//! it, both from docs/ENVIRONMENTS.md ("Review reuses the git-in-the-tree
//! UI") and ARCHITECTURE.md ("Conflicts are a first-class view"):
//!
//! - **A merge that would conflict changes nothing.** The merge is computed
//!   in the object database first (`merge-tree --write-tree`); conflicts
//!   come back as an *outcome* naming the files, and the working tree, the
//!   index and HEAD are exactly as they were. The IDE has one conflict
//!   surface — the Conflicts filter over a paused rebase — and reviewing
//!   published work is not the place to grow a second one.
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
//! The host's `git` throughout, as [`crate::cli`] runs it, so no
//! repository's hooks run — the same reason [`crate::mediate`] gives — and
//! none of the filter or merge drivers its config names either
//! ([`without_drivers`]): libgit2, which did this until 2026-12-06, ran
//! none of them, and a merge is no occasion to start.
//!
//! **What moves the working tree is git's two-way merge, never a forced
//! checkout.** `read-tree -m -u` from the current commit to the new one
//! refuses, writing nothing, wherever a file it would change holds an edit
//! or an untracked file stands where a tracked one goes. The checks before
//! it are the explanation the user is given; it is the guarantee, so an
//! edit made between a check and the write is refused rather than lost.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::Oid;
use anyhow::{bail, Context, Result};

use crate::{cli, GitWorkspace};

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

    /// The branch HEAD names while it has no commit yet — a repository
    /// whose first commit has not happened — or `None` when HEAD names a
    /// commit or nothing at all.
    pub fn unborn_branch(&self) -> Option<String> {
        if ref_target(&self.git, "HEAD").ok()?.is_some() {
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
        if head != format!("refs/heads/{branch}") || ref_target(&self.git, "HEAD")?.is_some() {
            bail!("{branch} is not this folder's branch-without-commits");
        }
        let commit = commit_at(&self.git, commit.as_str())?
            .with_context(|| format!("{} is not a commit here", commit.short(12)))?;
        self.git
            .run(&["read-tree", commit.as_str()])
            .context("setting the index to the commit's tree")?;
        let missing: Vec<TreeEntry> = list_tree(&self.git, commit.as_str(), false)?
            .into_iter()
            .filter(|entry| entry.kind == "blob")
            .filter(|entry| std::fs::symlink_metadata(self.workdir.join(&entry.path)).is_err())
            .collect();
        let contents = read_blobs(&self.git, missing.iter().map(|entry| entry.oid.as_str()))?;
        // Through `beneath`: the commit came from the VM, and its paths do
        // not get to choose where on this host they are written — not out
        // of the folder, and not through a link an earlier entry made.
        for (entry, content) in missing.iter().zip(contents) {
            if entry.mode == "120000" {
                use std::os::unix::ffi::OsStrExt;
                crate::beneath::write_link(
                    &self.workdir,
                    &entry.path,
                    std::ffi::OsStr::from_bytes(&content),
                )?;
            } else {
                crate::beneath::write_file(
                    &self.workdir,
                    &entry.path,
                    &content,
                    entry.mode == "100755",
                )?;
            }
        }
        // The empty old value: the branch must still have no commit, so
        // one that gained one meanwhile is refused rather than reset.
        self.git
            .run(&[
                "update-ref",
                "-m",
                "taste-ide: the branch's first commit, brought into the folder",
                &head,
                commit.as_str(),
                "",
            ])
            .with_context(|| format!("pointing {head} at the commit"))?;
        Ok(())
    }

    /// Merge `branch` into the checked-out branch by fast-forward, or not
    /// at all: the review flow's merge. A branch the current one has moved
    /// past comes back as [`MergeStatus::NotFastForward`] with nothing
    /// written, naming how many commits it is behind.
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
        let ours =
            commit_at(&self.git, "HEAD")?.context("the current branch has no commits yet")?;
        let theirs = commit_at(&self.git, &theirs_ref)?
            .with_context(|| format!("{branch} does not name a commit"))?;

        let unchanged = |status| MergeOutcome {
            branch: branch.to_string(),
            status,
            head: ours,
            conflicts: Vec::new(),
            behind: 0,
        };
        if ours == theirs || is_ancestor(&self.git, theirs, ours)? {
            return Ok(unchanged(MergeStatus::AlreadyUpToDate));
        }
        if !shares_history(&self.git, ours, theirs)? {
            bail!("{branch} shares no history with the current branch");
        }
        let fast_forward = is_ancestor(&self.git, ours, theirs)?;
        if policy == MergePolicy::FastForwardOnly && !fast_forward {
            // Decided before the dirty check and before any tree is built:
            // the answer is about history, and nothing about the working
            // tree changes it.
            let behind = self
                .git
                .text(&["rev-list", "--count", &format!("{theirs}..{ours}")])?
                .parse()
                .context("counting the commits the branch lacks")?;
            return Ok(MergeOutcome {
                behind,
                ..unchanged(MergeStatus::NotFastForward)
            });
        }
        let git = without_drivers(&self.git)?;
        if dirty(&git)? {
            bail!(
                "commit or stash your changes first — merging writes the working tree, \
                 and there is uncommitted work in it"
            );
        }

        // The whole merge, computed in the object database. Conflicts are
        // discovered here, where discovering them costs nothing.
        let target_tree = if fast_forward {
            format!("{theirs}^{{tree}}")
        } else {
            match merge_tree(&git, ours, theirs).with_context(|| format!("merging {branch}"))? {
                Merged::Tree(tree) => tree,
                Merged::Conflicts(conflicts) => {
                    return Ok(MergeOutcome {
                        conflicts,
                        ..unchanged(MergeStatus::Conflicted)
                    })
                }
            }
        };

        // What the working tree becomes, before anything moves: an
        // untracked or ignored file wherever the merge adds a tracked one
        // would be written over — the dirty check sees neither kind — and
        // that version may exist nowhere else (the sync's simulation lost
        // one that way in the checkout's own git, 2026-10-12). Refused,
        // naming them, while nothing has changed. `read-tree` refuses them
        // too; this is what says which.
        let in_the_way = self.untracked_in_the_way(&git, ours, &target_tree)?;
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
        // would only add noise. Otherwise a merge commit, by the project's
        // author: this is the user's merge, in the project's repository,
        // exactly like a commit from the composer.
        let (status, new, reflog) = if fast_forward {
            (
                MergeStatus::FastForward,
                theirs,
                format!("merge {short}: fast-forward"),
            )
        } else {
            let (name, email) = project_author(&self.git)?;
            let made = self
                .git
                .clone()
                .author(&name, &email)
                .text(&[
                    "commit-tree",
                    "--no-gpg-sign",
                    "-p",
                    ours.as_str(),
                    "-p",
                    theirs.as_str(),
                    "-m",
                    &format!("Merge branch '{short}'"),
                    &target_tree,
                ])
                .context("recording the merge commit")?;
            (
                MergeStatus::Merged,
                Oid::parse(&made)?,
                format!("merge {short}: merge commit"),
            )
        };

        // The index and the working tree first, then the branch: git's own
        // order, so a status read between the two sees the merge's files
        // staged rather than reverted. The stat information is refreshed
        // first, since a file whose bytes are the index's but whose
        // timestamp is not would otherwise be refused as changed.
        let _ = git.output(&["update-index", "-q", "--refresh"], None);
        git.run(&[
            "read-tree",
            "-m",
            "-u",
            "--no-recurse-submodules",
            ours.as_str(),
            new.as_str(),
        ])
        .context("checking out the merged tree")?;
        // From `ours` and nothing else: a branch someone moved meanwhile
        // is refused, and the working tree goes back to what it was.
        if let Err(moved) = self.git.run(&[
            "update-ref",
            "-m",
            &reflog,
            &head_ref,
            new.as_str(),
            ours.as_str(),
        ]) {
            let _ = git.run(&[
                "read-tree",
                "-m",
                "-u",
                "--no-recurse-submodules",
                new.as_str(),
                ours.as_str(),
            ]);
            return Err(moved).with_context(|| format!("advancing {head_ref}"));
        }
        Ok(MergeOutcome {
            branch: branch.to_string(),
            status,
            head: new,
            conflicts: Vec::new(),
            behind: 0,
        })
    }

    /// The files on disk that checking out `target` over `ours` would
    /// write over or remove, though `ours` does not track them: untracked
    /// or ignored, at a path `target` adds, or beneath a directory of
    /// `ours` that `target` makes a file.
    fn untracked_in_the_way(
        &self,
        git: &cli::Git,
        ours: Oid,
        target: &str,
    ) -> Result<Vec<PathBuf>> {
        // Every path `ours` has, and whether it is a directory there.
        let ours: HashMap<PathBuf, bool> = list_tree(git, ours.as_str(), true)?
            .into_iter()
            .map(|entry| (entry.path, entry.kind == "tree"))
            .collect();
        let added: Vec<PathBuf> = list_tree(git, target, false)?
            .into_iter()
            .map(|entry| entry.path)
            .filter(|path| ours.get(path) != Some(&false))
            .collect();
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
                if !ours.contains_key(&rel) {
                    out.push(rel);
                }
            }
        }
        Ok(out)
    }
}

/// Where `spec` points, as `rev-parse --verify` reads it — a ref's own
/// target, not peeled — or `None` when it names nothing.
pub(crate) fn ref_target(git: &cli::Git, spec: &str) -> Result<Option<Oid>> {
    resolved(git, spec)
}

/// The commit `spec` names, peeled through a tag; `None` when it names
/// nothing, or nothing that is a commit.
pub(crate) fn commit_at(git: &cli::Git, spec: &str) -> Result<Option<Oid>> {
    resolved(git, &format!("{spec}^{{commit}}"))
}

fn resolved(git: &cli::Git, spec: &str) -> Result<Option<Oid>> {
    let out = git.output(&["rev-parse", "--verify", "-q", spec], None)?;
    match out.status.code() {
        Some(0) => Ok(Some(Oid::parse(&String::from_utf8_lossy(&out.stdout))?)),
        // `-q`: what names nothing exits 1 and says nothing.
        Some(1) if out.stderr.is_empty() => Ok(None),
        _ => bail!(
            "git rev-parse {spec}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// Whether `ancestor` is `descendant` or in its history.
pub(crate) fn is_ancestor(git: &cli::Git, ancestor: Oid, descendant: Oid) -> Result<bool> {
    answer(
        git,
        &[
            "merge-base",
            "--is-ancestor",
            ancestor.as_str(),
            descendant.as_str(),
        ],
    )
}

/// Whether `a` and `b` have a commit in common.
fn shares_history(git: &cli::Git, a: Oid, b: Oid) -> Result<bool> {
    answer(git, &["merge-base", a.as_str(), b.as_str()])
}

/// A command whose exit is a yes (0) or a no (1); anything else is git
/// failing to answer, and an error.
fn answer(git: &cli::Git, args: &[&str]) -> Result<bool> {
    let out = git.output(args, None)?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "git {}: {}",
            args[0],
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// What merging two commits in the object database came to.
enum Merged {
    /// The merged tree, written.
    Tree(String),
    /// The paths that conflict, sorted.
    Conflicts(Vec<PathBuf>),
}

/// `ours` and `theirs` merged in the object database, with nothing of the
/// working tree, the index, or any ref touched.
fn merge_tree(git: &cli::Git, ours: Oid, theirs: Oid) -> Result<Merged> {
    let out = git.output(
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            ours.as_str(),
            theirs.as_str(),
        ],
        None,
    )?;
    let mut fields = out
        .stdout
        .split(|b| *b == 0)
        .filter(|field| !field.is_empty());
    let tree = fields
        .next()
        .map(|tree| String::from_utf8_lossy(tree).into_owned());
    match (out.status.code(), tree) {
        (Some(0), Some(tree)) => Ok(Merged::Tree(tree)),
        (Some(1), Some(_)) => {
            let mut conflicts: Vec<PathBuf> = fields.map(path_of).collect();
            conflicts.sort();
            conflicts.dedup();
            Ok(Merged::Conflicts(conflicts))
        }
        _ => bail!(
            "git merge-tree: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// Any uncommitted work in the tree: staged, changed, or conflicted, with
/// an error — and so a refusal — where git cannot say. Untracked files do
/// not count, in the folder or in a submodule — a merge does not
/// overwrite them, and refusing over a stray build artifact would make
/// the op unusable.
///
/// Asked of `git diff`, which compares a file whose timestamp moved by its
/// contents as git cleans them: an `ident` file whose `$Id: … $` was
/// expanded to another length is the index's, where a status calls it
/// changed (php-src's seven, after a move restored Personal's work,
/// 2026-10-26).
fn dirty(git: &cli::Git) -> Result<bool> {
    if !git.run(&["ls-files", "--unmerged", "-z"])?.is_empty() {
        return Ok(true);
    }
    const COMPARE: &[&str] = &[
        "--quiet",
        "--no-ext-diff",
        "--no-textconv",
        "--ignore-submodules=untracked",
    ];
    for against in [&["--cached", "HEAD"][..], &[][..]] {
        let mut args = vec!["diff"];
        args.extend(COMPARE);
        args.extend(against);
        args.push("--");
        // `--quiet` exits 0 for no difference and 1 for some.
        let same = answer(git, &args)?;
        if !same {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The project's author: the repository's own `user.name` and
/// `user.email`, never the machine's, which the runner does not read
/// (`crate::GitIdentity`).
fn project_author(git: &cli::Git) -> Result<(String, String)> {
    let get = |key: &str| {
        git.text(&["config", "--local", "--get", key])
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    match (get("user.name"), get("user.email")) {
        (Some(name), Some(email)) => Ok((name, email)),
        _ => bail!(
            "this project names no git author: set user.name and user.email in its \
             repository (git config --local)"
        ),
    }
}

/// `git` with every filter and merge driver its repository's config names
/// turned off, for the commands that read or write the working tree and
/// merge files: a filter's commands are emptied, which git takes as no
/// filter, and a merge driver becomes `false`, which git takes as a
/// conflict in that file — nothing written, rather than a command run.
/// What git does itself, `ident` and line endings among it, it still does.
/// The settings go in as `GIT_CONFIG_COUNT` entries, which outrank every
/// config file.
pub(crate) fn without_drivers(git: &cli::Git) -> Result<cli::Git> {
    let out = git.output(
        &[
            "config",
            "--name-only",
            "--get-regexp",
            r"^(filter|merge)\..+\.(smudge|clean|process|driver)$",
        ],
        None,
    )?;
    // Exit 1: nothing matched.
    if !out.status.success() && out.status.code() != Some(1) {
        bail!(
            "git config: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let mut settings: Vec<(String, &str)> = Vec::new();
    for key in String::from_utf8_lossy(&out.stdout).lines() {
        let Some((section, rest)) = key.split_once('.') else {
            continue;
        };
        let Some((name, _)) = rest.rsplit_once('.') else {
            continue;
        };
        let wanted: &[(&str, &str)] = match section {
            "filter" => &[
                ("smudge", ""),
                ("clean", ""),
                ("process", ""),
                ("required", "false"),
            ],
            "merge" => &[("driver", "false")],
            _ => continue,
        };
        for (variable, value) in wanted {
            let setting = (format!("{section}.{name}.{variable}"), *value);
            if !settings.contains(&setting) {
                settings.push(setting);
            }
        }
    }
    if settings.is_empty() {
        return Ok(git.clone());
    }
    let mut off = git
        .clone()
        .env("GIT_CONFIG_COUNT", &settings.len().to_string());
    for (i, (key, value)) in settings.iter().enumerate() {
        off = off
            .env(&format!("GIT_CONFIG_KEY_{i}"), key)
            .env(&format!("GIT_CONFIG_VALUE_{i}"), value);
    }
    Ok(off)
}

/// One entry of a tree, as `ls-tree` lists it.
struct TreeEntry {
    mode: String,
    /// `blob`, `tree`, or `commit` (a submodule).
    kind: String,
    oid: String,
    path: PathBuf,
}

/// Every entry beneath `tree` (a tree or a commit), recursively: files,
/// links, and submodules, and the directories themselves when `trees` is
/// asked for.
fn list_tree(git: &cli::Git, tree: &str, trees: bool) -> Result<Vec<TreeEntry>> {
    let mut args = vec!["ls-tree", "-r", "-z", "--full-tree"];
    if trees {
        args.push("-t");
    }
    args.push(tree);
    let listing = git.run(&args)?;
    let mut entries = Vec::new();
    for record in listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let tab = record
            .iter()
            .position(|b| *b == b'\t')
            .context("an ls-tree entry without its path")?;
        let head = String::from_utf8_lossy(&record[..tab]);
        let mut fields = head.split(' ');
        let (Some(mode), Some(kind), Some(oid)) = (fields.next(), fields.next(), fields.next())
        else {
            bail!("an ls-tree entry that is not mode, type, and name: {head}");
        };
        entries.push(TreeEntry {
            mode: mode.to_string(),
            kind: kind.to_string(),
            oid: oid.to_string(),
            path: path_of(&record[tab + 1..]),
        });
    }
    Ok(entries)
}

/// The contents of each blob `oids` names, in that order, read by one
/// `cat-file --batch` — as committed, with no filter run over them.
fn read_blobs<'a>(git: &cli::Git, oids: impl Iterator<Item = &'a str>) -> Result<Vec<Vec<u8>>> {
    let mut input = String::new();
    for oid in oids {
        input.push_str(oid);
        input.push('\n');
    }
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let out = git.run_with_input(&["cat-file", "--batch"], input.as_bytes())?;
    let mut blobs = Vec::new();
    let mut at = 0;
    while at < out.len() {
        let end = at
            + out[at..]
                .iter()
                .position(|b| *b == b'\n')
                .context("cat-file's header without its end")?;
        let header = String::from_utf8_lossy(&out[at..end]).into_owned();
        let mut fields = header.split(' ');
        let (Some(oid), Some(kind), Some(size)) = (fields.next(), fields.next(), fields.next())
        else {
            bail!("{header}: not an object here");
        };
        if kind != "blob" {
            bail!("{oid} is a {kind}, not a file's contents");
        }
        let size: usize = size.parse().context("cat-file's size")?;
        let start = end + 1;
        let content = out
            .get(start..start + size)
            .context("cat-file printed less than it said")?;
        blobs.push(content.to_vec());
        // The contents, then a newline of cat-file's own.
        at = start + size + 1;
    }
    Ok(blobs)
}

/// A path as git printed it, its bytes as they are.
fn path_of(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

/// Every file and link beneath `dir`, the repository's own left out.
fn walkdir_files(dir: &Path) -> Vec<PathBuf> {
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
    use crate::cli::fixtures::FORMATS;
    use crate::cli::Git;

    /// The command, aimed at `dir`, committing as a test author.
    fn git_in(dir: &Path) -> Git {
        Git::exactly(dir, None).author("T", "t@example.invalid")
    }

    fn head_of(dir: &Path) -> Oid {
        Oid::parse(&git_in(dir).text(&["rev-parse", "HEAD"]).unwrap()).unwrap()
    }

    fn ref_of(dir: &Path, name: &str) -> Option<Oid> {
        ref_target(&git_in(dir), name).unwrap()
    }

    fn commit_all(dir: &Path, message: &str) -> Oid {
        let git = git_in(dir);
        git.run(&["add", "-A"]).unwrap();
        git.run(&["commit", "-q", "-m", message]).unwrap();
        head_of(dir)
    }

    fn parents(dir: &Path) -> usize {
        git_in(dir)
            .text(&["rev-list", "--parents", "-n", "1", "HEAD"])
            .unwrap()
            .split_whitespace()
            .count()
            - 1
    }

    /// Lines of `git status --porcelain`, untracked files included.
    fn porcelain(dir: &Path) -> Vec<String> {
        git_in(dir)
            .text(&["status", "--porcelain", "--untracked-files=all"])
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// A repository in `format` on `main`, one commit of `base.txt`, its
    /// author set in its own config: a merge commit is the user's
    /// authored work, so it needs the project's identity — which a build
    /// host need not have.
    fn hub(format: &str) -> (tempfile::TempDir, GitWorkspace) {
        let dir = tempfile::tempdir().unwrap();
        let git = git_in(dir.path());
        git.run(&["init", "-q", &format!("--object-format={format}")])
            .unwrap();
        git.run(&["config", "user.name", "Test"]).unwrap();
        git.run(&["config", "user.email", "test@example.invalid"])
            .unwrap();
        std::fs::write(dir.path().join("base.txt"), "base\n").unwrap();
        commit_all(dir.path(), "base");
        let ws = GitWorkspace::discover(dir.path()).unwrap();
        (dir, ws)
    }

    /// `name` made at main's tip with one commit writing `files`, through
    /// an index of its own, so the working tree is not touched.
    fn branch_with(dir: &Path, name: &str, files: &[(&str, &str)]) -> Oid {
        let scratch = tempfile::tempdir().unwrap();
        let index = scratch.path().join("index");
        let git = git_in(dir).env("GIT_INDEX_FILE", &index.to_string_lossy());
        git.run(&["read-tree", "refs/heads/main"]).unwrap();
        for (path, content) in files {
            let blob = git
                .run_with_input(&["hash-object", "-w", "--stdin"], content.as_bytes())
                .unwrap();
            let blob = String::from_utf8(blob).unwrap();
            git.run(&[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{},{path}", blob.trim()),
            ])
            .unwrap();
        }
        let tree = git.text(&["write-tree"]).unwrap();
        let commit = git
            .text(&[
                "commit-tree",
                &tree,
                "-p",
                "refs/heads/main",
                "-m",
                "agent work",
            ])
            .unwrap();
        git.run(&["update-ref", name, &commit]).unwrap();
        Oid::parse(&commit).unwrap()
    }

    /// A repository with no commit on `main` yet, holding `own` files of
    /// its own, and `made`'s commit fetched in, as the sync fetches
    /// Personal's: the commit, and the repository it is in.
    fn unborn_folder(
        format: &str,
        own: &[(&str, &str)],
        made: &[(&str, &str, bool)],
    ) -> (tempfile::TempDir, tempfile::TempDir, Oid) {
        let theirs = tempfile::tempdir().unwrap();
        let git = git_in(theirs.path());
        git.run(&["init", "-q", &format!("--object-format={format}")])
            .unwrap();
        for (path, content, executable) in made {
            let at = theirs.path().join(path);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(&at, content).unwrap();
            if *executable {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let commit = commit_all(theirs.path(), "first");

        let folder = tempfile::tempdir().unwrap();
        let git = git_in(folder.path());
        git.run(&["init", "-q", &format!("--object-format={format}")])
            .unwrap();
        for (path, content) in own {
            std::fs::write(folder.path().join(path), content).unwrap();
        }
        git.run(&[
            "fetch",
            "-q",
            &theirs.path().to_string_lossy(),
            "refs/heads/main:refs/taste/vm/main",
        ])
        .unwrap();
        (folder, theirs, commit)
    }

    /// A folder whose branch has no commit yet takes its first commit
    /// whole: the files it lacks written, the index the commit's, the
    /// branch at it — and nothing reads as deleted.
    #[test]
    fn a_first_commit_comes_into_a_folder_with_none() {
        for format in FORMATS {
            let (folder, _theirs, commit) = unborn_folder(
                format,
                &[("notes.txt", "mine\n")],
                &[
                    ("Taskfile.yml", "version: 3\n", false),
                    (".devcontainer/run", "#!/bin/sh\n", true),
                ],
            );
            let git = GitWorkspace::discover(folder.path()).unwrap();
            assert_eq!(git.unborn_branch().as_deref(), Some("main"), "{format}");
            git.adopt_first_commit("main", commit).unwrap();
            assert_eq!(git.unborn_branch(), None);
            assert_eq!(ref_of(folder.path(), "refs/heads/main"), Some(commit));
            assert_eq!(
                std::fs::read_to_string(folder.path().join("Taskfile.yml")).unwrap(),
                "version: 3\n"
            );
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(folder.path().join(".devcontainer/run"))
                .unwrap()
                .permissions()
                .mode();
            assert_ne!(mode & 0o111, 0, "an executable comes in executable");
            // Nothing of the commit reads as deleted or changed; the
            // folder's own file is still its own.
            assert_eq!(porcelain(folder.path()), ["?? notes.txt"], "{format}");
        }
    }

    /// A file the folder already has keeps the folder's version, and a
    /// branch that gained a commit meanwhile is not taken over.
    #[test]
    fn a_first_commit_never_overwrites_the_folders_own_file() {
        for format in FORMATS {
            let (folder, _theirs, commit) = unborn_folder(
                format,
                &[("a.txt", "mine\n")],
                &[("a.txt", "theirs\n", false)],
            );
            let git = GitWorkspace::discover(folder.path()).unwrap();
            git.adopt_first_commit("main", commit).unwrap();
            assert_eq!(
                std::fs::read_to_string(folder.path().join("a.txt")).unwrap(),
                "mine\n"
            );
            assert_eq!(porcelain(folder.path()), [" M a.txt"], "{format}");
            let again = git.adopt_first_commit("main", commit).unwrap_err();
            assert!(
                again.to_string().contains("branch-without-commits"),
                "{again}"
            );
        }
    }

    #[test]
    fn a_clean_merge_fast_forwards_and_lands_the_files() {
        for format in FORMATS {
            let (dir, git) = hub(format);
            let tip = branch_with(
                dir.path(),
                "refs/heads/agents/one/topic",
                &[("new.txt", "hi\n")],
            );
            let outcome = git.merge_branch("agents/one/topic").unwrap();
            assert_eq!(outcome.status, MergeStatus::FastForward, "{format}");
            assert!(outcome.advanced());
            assert_eq!(outcome.head, tip);
            assert_eq!(head_of(dir.path()), tip);
            assert_eq!(
                std::fs::read_to_string(dir.path().join("new.txt")).unwrap(),
                "hi\n",
                "a fast-forward checks out the merged tree"
            );
            assert!(porcelain(dir.path()).is_empty(), "the index came along");
            assert_eq!(git.head_ref_name().as_deref(), Some("refs/heads/main"));
        }
    }

    #[test]
    fn diverged_but_compatible_branches_get_a_merge_commit() {
        for format in FORMATS {
            let (dir, git) = hub(format);
            branch_with(
                dir.path(),
                "refs/heads/agents/one/topic",
                &[("theirs.txt", "t\n")],
            );
            // The user moves main on independently, touching a different
            // file.
            std::fs::write(dir.path().join("ours.txt"), "o\n").unwrap();
            commit_all(dir.path(), "mine");

            let outcome = git.merge_branch("agents/one/topic").unwrap();
            assert_eq!(outcome.status, MergeStatus::Merged, "{format}");
            assert_eq!(outcome.head, head_of(dir.path()));
            assert!(dir.path().join("theirs.txt").exists());
            assert!(dir.path().join("ours.txt").exists());
            assert!(porcelain(dir.path()).is_empty(), "the index came along");
            assert_eq!(parents(dir.path()), 2, "a merge commit has both parents");
            assert_eq!(
                git_in(dir.path())
                    .text(&["log", "-1", "--format=%an <%ae> %s"])
                    .unwrap(),
                "Test <test@example.invalid> Merge branch 'agents/one/topic'",
                "the project's author, never the runner's or the machine's"
            );
        }
    }

    /// A project that names no author has its merge refused before
    /// anything moves, rather than signed by someone else.
    #[test]
    fn a_merge_commit_without_the_projects_author_is_refused() {
        for format in FORMATS {
            let (dir, git) = hub(format);
            git_in(dir.path())
                .run(&["config", "--unset", "user.email"])
                .unwrap();
            branch_with(
                dir.path(),
                "refs/heads/agents/one/topic",
                &[("theirs.txt", "t\n")],
            );
            std::fs::write(dir.path().join("ours.txt"), "o\n").unwrap();
            let before = commit_all(dir.path(), "mine");
            let error = git
                .merge_branch("agents/one/topic")
                .unwrap_err()
                .to_string();
            assert!(error.contains("names no git author"), "{error}");
            assert_eq!(head_of(dir.path()), before);
            assert!(!dir.path().join("theirs.txt").exists(), "{format}");
        }
    }

    /// The review flow's merge: a branch the target has moved past is
    /// refused with how far behind it is, nothing written, while the same
    /// branch rebased (or the target caught up) fast-forwards.
    #[test]
    fn a_review_merge_is_fast_forward_or_nothing() {
        for format in FORMATS {
            let (dir, git) = hub(format);
            branch_with(
                dir.path(),
                "refs/heads/agents/one/topic",
                &[("theirs.txt", "t\n")],
            );
            std::fs::write(dir.path().join("ours.txt"), "o\n").unwrap();
            let before = commit_all(dir.path(), "mine");

            let refused = git.fast_forward_branch("agents/one/topic").unwrap();
            assert_eq!(refused.status, MergeStatus::NotFastForward, "{format}");
            assert_eq!(refused.behind, 1);
            assert!(!refused.clean());
            assert!(!refused.advanced());
            assert_eq!(refused.head, before, "HEAD did not move");
            assert_eq!(head_of(dir.path()), before);
            assert!(!dir.path().join("theirs.txt").exists(), "nothing landed");
            assert_eq!(parents(dir.path()), 1, "no merge commit was recorded");

            // A branch that IS a fast-forward goes through the same door.
            branch_with(dir.path(), "refs/heads/agents/two", &[("two.txt", "2\n")]);
            let landed = git.fast_forward_branch("agents/two").unwrap();
            assert_eq!(landed.status, MergeStatus::FastForward);
            assert!(dir.path().join("two.txt").exists());
        }
    }

    #[test]
    fn a_conflicting_merge_changes_nothing() {
        for format in FORMATS {
            let (dir, git) = hub(format);
            branch_with(
                dir.path(),
                "refs/heads/agents/one/topic",
                &[("base.txt", "theirs\n")],
            );
            std::fs::write(dir.path().join("base.txt"), "ours\n").unwrap();
            let before = commit_all(dir.path(), "mine");

            let outcome = git.merge_branch("agents/one/topic").unwrap();
            assert_eq!(outcome.status, MergeStatus::Conflicted, "{format}");
            assert!(!outcome.clean());
            assert_eq!(outcome.conflicts, vec![PathBuf::from("base.txt")]);
            assert_eq!(outcome.head, before);
            assert_eq!(head_of(dir.path()), before, "HEAD must not move");
            assert_eq!(
                std::fs::read_to_string(dir.path().join("base.txt")).unwrap(),
                "ours\n",
                "no conflict markers land in the working tree"
            );
            assert!(porcelain(dir.path()).is_empty(), "the index is left clean");
        }
    }

    #[test]
    fn an_already_merged_branch_is_a_no_op() {
        for format in FORMATS {
            let (dir, git) = hub(format);
            let head = head_of(dir.path());
            git_in(dir.path())
                .run(&["update-ref", "refs/heads/agents/one/topic", head.as_str()])
                .unwrap();
            let outcome = git.merge_branch("agents/one/topic").unwrap();
            assert_eq!(outcome.status, MergeStatus::AlreadyUpToDate, "{format}");
            assert!(!outcome.advanced());
            assert_eq!(outcome.head, head);
        }
    }

    /// Uncommitted work of every kind — an edit, a staged change, a
    /// deletion — is refused rather than merged over, and nothing is
    /// written.
    #[test]
    fn a_dirty_tree_is_refused_rather_than_merged_over() {
        for format in FORMATS {
            for dirty in ["edited", "staged", "deleted"] {
                let (dir, git) = hub(format);
                branch_with(
                    dir.path(),
                    "refs/heads/agents/one/topic",
                    &[("new.txt", "hi\n")],
                );
                let before = head_of(dir.path());
                let base = dir.path().join("base.txt");
                match dirty {
                    "edited" => std::fs::write(&base, "edited\n").unwrap(),
                    "staged" => {
                        std::fs::write(&base, "staged\n").unwrap();
                        git_in(dir.path()).run(&["add", "base.txt"]).unwrap();
                    }
                    _ => std::fs::remove_file(&base).unwrap(),
                }
                let error = git
                    .merge_branch("agents/one/topic")
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.contains("commit or stash"),
                    "{format} {dirty}: {error}"
                );
                assert!(!dir.path().join("new.txt").exists(), "nothing was written");
                assert_eq!(head_of(dir.path()), before);
            }
        }
    }

    /// A file whose only difference from the index is the length of its
    /// `$Id$` expansion is the index's, as git cleans it: not uncommitted
    /// work, and no reason to refuse a fast-forward.
    #[test]
    fn a_file_differing_only_by_its_ident_expansion_is_not_uncommitted_work() {
        for format in FORMATS {
            let (dir, git) = hub(format);
            std::fs::write(dir.path().join(".gitattributes"), "*.c ident\n").unwrap();
            std::fs::write(dir.path().join("a.c"), "/* $Id$ */\n").unwrap();
            commit_all(dir.path(), "ident");
            let expanded = format!("/* $Id: {} $ */\n", "0".repeat(40));
            std::fs::write(dir.path().join("a.c"), &expanded).unwrap();
            branch_with(
                dir.path(),
                "refs/heads/agents/one/topic",
                &[("new.txt", "hi\n")],
            );
            let outcome = git.fast_forward_branch("agents/one/topic").unwrap();
            assert_eq!(outcome.status, MergeStatus::FastForward, "{format}");
            assert_eq!(
                std::fs::read_to_string(dir.path().join("a.c")).unwrap(),
                expanded,
                "the expanded file is left as it was"
            );
        }
    }

    /// An ignored file where the branch has a tracked one is the user's,
    /// and git would count it expendable: the merge is refused, naming it,
    /// before anything moves.
    #[test]
    fn an_ignored_file_in_the_way_is_refused_rather_than_written_over() {
        for format in FORMATS {
            let (dir, git) = hub(format);
            branch_with(
                dir.path(),
                "refs/heads/agents/one/topic",
                &[("data.log", "theirs\n"), ("dir/inner.txt", "theirs\n")],
            );
            std::fs::write(dir.path().join(".git/info/exclude"), "data.log\n").unwrap();
            std::fs::write(dir.path().join("data.log"), "mine, ignored\n").unwrap();
            let head = head_of(dir.path());
            let error = git
                .fast_forward_branch("agents/one/topic")
                .unwrap_err()
                .to_string();
            assert!(error.contains("data.log"), "{format}: {error}");
            assert_eq!(
                std::fs::read_to_string(dir.path().join("data.log")).unwrap(),
                "mine, ignored\n"
            );
            assert_eq!(head_of(dir.path()), head, "nothing moved");
            assert!(!dir.path().join("dir").exists(), "nothing was written");
        }
    }

    /// An untracked directory where the branch has a file: everything in
    /// it is named, and nothing moves.
    #[test]
    fn an_untracked_directory_where_a_file_goes_is_refused() {
        for format in FORMATS {
            let (dir, git) = hub(format);
            branch_with(
                dir.path(),
                "refs/heads/agents/one/topic",
                &[("build", "a file now\n")],
            );
            std::fs::create_dir_all(dir.path().join("build/out")).unwrap();
            std::fs::write(dir.path().join("build/out/app"), "binary\n").unwrap();
            let head = head_of(dir.path());
            let error = git
                .fast_forward_branch("agents/one/topic")
                .unwrap_err()
                .to_string();
            assert!(error.contains("build/out/app"), "{format}: {error}");
            assert!(dir.path().join("build/out/app").exists());
            assert_eq!(head_of(dir.path()), head);
        }
    }

    #[test]
    fn merging_the_current_branch_into_itself_is_refused() {
        for format in FORMATS {
            let (_dir, git) = hub(format);
            let error = git.merge_branch("main").unwrap_err().to_string();
            assert!(error.contains("the branch you are on"), "{error}");
        }
    }

    /// A filter or merge driver the repository's config names runs no
    /// command in a merge: not the clean filter a changed timestamp would
    /// have the dirty check run, not the smudge a checkout would, and not
    /// the merge driver a file changed on both sides would — that file
    /// comes back conflicted instead, with nothing written.
    #[test]
    fn a_merge_runs_no_filter_or_merge_driver_the_config_names() {
        for format in FORMATS {
            let (dir, git) = hub(format);
            let marker = dir.path().join("driver-ran");
            std::fs::write(
                dir.path().join(".gitattributes"),
                "*.txt filter=evil merge=evil\n",
            )
            .unwrap();
            std::fs::write(dir.path().join("both.txt"), "one\ntwo\nthree\n").unwrap();
            commit_all(dir.path(), "attributes");
            // Configured only now: the setup's own commands would run them.
            let run = format!("touch {}; cat", marker.display());
            let local = git_in(dir.path());
            for key in [
                "filter.evil.clean",
                "filter.evil.smudge",
                "merge.evil.driver",
            ] {
                local.run(&["config", key, &run]).unwrap();
            }
            local
                .run(&["config", "filter.evil.required", "true"])
                .unwrap();

            // A fast-forward that writes a filtered file, over a tracked
            // file whose timestamp moved.
            branch_with(
                dir.path(),
                "refs/heads/agents/one/topic",
                &[("new.txt", "hi\n")],
            );
            std::thread::sleep(std::time::Duration::from_millis(1100));
            std::fs::write(dir.path().join("base.txt"), "base\n").unwrap();
            let landed = git.fast_forward_branch("agents/one/topic").unwrap();
            assert_eq!(landed.status, MergeStatus::FastForward, "{format}");
            assert_eq!(
                std::fs::read_to_string(dir.path().join("new.txt")).unwrap(),
                "hi\n"
            );
            assert!(!marker.exists(), "a filter ran");

            // A file both sides changed, which only a merge driver merges.
            branch_with(
                dir.path(),
                "refs/heads/agents/two",
                &[("both.txt", "one\ntwo\nthree\nfour\n")],
            );
            std::fs::write(dir.path().join("both.txt"), "zero\none\ntwo\nthree\n").unwrap();
            let mine = local
                .clone()
                .env("GIT_CONFIG_COUNT", "2")
                .env("GIT_CONFIG_KEY_0", "filter.evil.clean")
                .env("GIT_CONFIG_VALUE_0", "")
                .env("GIT_CONFIG_KEY_1", "filter.evil.required")
                .env("GIT_CONFIG_VALUE_1", "false");
            mine.run(&["add", "both.txt"]).unwrap();
            mine.run(&["commit", "-q", "-m", "mine"]).unwrap();
            let before = head_of(dir.path());
            let merged = git.merge_branch("agents/two").unwrap();
            assert_eq!(merged.status, MergeStatus::Conflicted, "{format}");
            assert_eq!(merged.conflicts, vec![PathBuf::from("both.txt")]);
            assert_eq!(head_of(dir.path()), before);
            assert!(!marker.exists(), "a merge driver ran");
        }
    }
}
