//! The working copy as a ref: what `git status` shows, put somewhere it
//! can travel.
//!
//! Refs cross a network; a dirty working tree does not. That matters
//! because an agent's output is uncommitted for most of the time it is
//! interesting, and because docs/ENVIRONMENTS.md → "Isolation" commits the
//! IDE to a topology where an environment's files live where its containers
//! are — on another machine, and possibly on a spot instance that can be
//! reclaimed with thirty seconds' notice. A snapshot is how work in that
//! environment becomes durable without being committed to a branch.
//!
//! Three callers want exactly this one thing, which is why it is one
//! mechanism rather than three:
//!
//! - **Remote visibility.** The IDE shows what an environment has done
//!   without reading its filesystem.
//! - **Backups.** "The backup should basically be the working copy with
//!   gitignored things ignored. If git status shows it, I want it"
//!   (David, 2026-09-17).
//! - **Restore**, which is the same path whether the host was replaced, the
//!   VM went stale, the workspace is moving provisioner, or a spot instance
//!   was taken back.
//!
//! **The definition is `git status`, literally.** The tree is built from
//! what `git status` lists — untracked files with their directories
//! recursed, ignored files excluded — so there is no second opinion about
//! what belongs in a snapshot to disagree with the list the user is shown.
//! Tracked modifications, new files git would offer to add, and deletions
//! all land; anything `.gitignore` excludes never appears.
//!
//! **Nothing is staged and nothing is touched.** No index of the user's is
//! written, no HEAD moves, no file in the working tree changes: HEAD's tree
//! is read into an index of the snapshot's own (`GIT_INDEX_FILE`, a
//! [`ScratchIndex`]), the files' bytes are hashed straight into the object
//! database, and `write-tree` assembles the result, exactly as
//! `refs/taste/*` writes have always worked ([`crate::refs`]). A snapshot
//! of the checkout the user is typing in has to be invisible to them.
//!
//! **A file's own bytes, never a filter's.** Hashed with `--no-filters`:
//! nothing the repository's attributes name runs, and no end-of-line
//! conversion is applied, which is also what the checkout's snapshot in the
//! VM hashes.
//!
//! **Snapshots do not chain.** Each is parented on HEAD alone, so the ref
//! holds the working copy as it is now and nothing older. They chained once,
//! the parent the previous snapshot, for a walkable history nothing read —
//! and with files that sync though ignored (`crate::sync_ignored`) that
//! history was every version of a project's database and its backups,
//! reachable for ever: 2,311 snapshots, 3.4 GiB in the checkout and
//! 1.3 GiB in the folder, which gc could neither drop nor, in a 4 GiB
//! container, pack (2026-10-12). The snapshot a new one replaces is
//! unreachable, and git's own pruning takes it. Trees are
//! content-addressed, so a snapshot of an unchanged working copy writes
//! nothing at all and says so.

use std::collections::{BTreeSet, HashMap};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// What a snapshot of a branch with no commit yet says it is against, here
/// and in the script the checkout runs (`script_avoiding`).
pub(crate) const UNBORN_SNAPSHOT: &str = "taste snapshot against an unborn branch";

use crate::refs::{cat_batch, run_fed, ScratchIndex};
use crate::Oid;
use anyhow::{bail, Context, Result};

use crate::GitWorkspace;

/// Where snapshots live. One ref per environment, under the substrate every
/// other piece of IDE bookkeeping already uses.
pub const SNAPSHOT_REF_PREFIX: &str = "refs/taste/snapshot/";

/// The snapshot ref for one environment.
pub fn snapshot_ref(env: &str) -> String {
    format!("{SNAPSHOT_REF_PREFIX}{env}")
}

/// What a snapshot did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    /// The snapshot commit: the one just written, or the one already there
    /// when the working copy had not changed.
    pub commit: Oid,
    /// False when the working copy was byte-identical to the last snapshot,
    /// so nothing was written. Callers that snapshot on a timer use this to
    /// avoid reporting work that did not happen.
    pub wrote: bool,
}

/// A path as git's `--stdin-paths` takes one: C-quoted, so a name with a
/// newline in it is still one line.
fn c_quoted(path: &Path) -> Vec<u8> {
    let mut out = vec![b'"'];
    for &b in path.as_os_str().as_bytes() {
        match b {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0x20..=0x7e => out.push(b),
            _ => out.extend_from_slice(format!("\\{b:03o}").as_bytes()),
        }
    }
    out.push(b'"');
    out
}

impl GitWorkspace {
    /// HEAD's commit, or `None` on an unborn branch.
    fn snap_head_commit(&self) -> Result<Option<Oid>> {
        self.snap_verified("HEAD^{commit}")
    }

    /// `rev` as an object name, or `None` when git says there is no such
    /// thing (`rev-parse --verify --quiet`'s exit 1).
    fn snap_verified(&self, rev: &str) -> Result<Option<Oid>> {
        let out = self
            .git()
            .output(&["rev-parse", "--verify", "--quiet", rev], None)?;
        match out.status.code() {
            Some(0) => Ok(Some(Oid::parse(&String::from_utf8_lossy(&out.stdout))?)),
            Some(1) => Ok(None),
            _ => bail!("reading {rev}: {}", crate::refs::said(&out.stderr)),
        }
    }

    /// The paths `git status` lists — what a snapshot changes from HEAD's
    /// tree — each a file or a link, relative to the working tree: staged,
    /// unstaged, and untracked files with their directories recursed,
    /// ignored files left out. A directory (an untracked repository inside
    /// this one is listed as one) is not a path of its own here. Renames
    /// are not detected, so a rename is the old path gone and the new one
    /// there.
    ///
    /// With `quiet_submodules`, a submodule whose own working tree has
    /// changes is not looked inside (`--ignore-submodules=dirty`): a
    /// snapshot's tree keeps every submodule's entry as HEAD's whatever the
    /// status says of it ([`Self::worktree_tree`]), so the walk through
    /// each submodule's files bought nothing, and in a parent of 26
    /// submodules and 107,000 files it was most of every pass
    /// (2026-12-13, docs/spikes/sync-cost.md). A restore still asks
    /// without it, since its "changes of its own" are the user's to hear
    /// about wherever they are.
    fn snap_status_paths(&self, quiet_submodules: bool) -> Result<Vec<PathBuf>> {
        let mut args = vec![
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ];
        if quiet_submodules {
            args.push("--ignore-submodules=dirty");
        }
        let out = self.git().run(&args)?;
        let mut paths = Vec::new();
        for record in out.split(|b| *b == 0).filter(|r| r.len() >= 4) {
            let (code, path) = record.split_at(3);
            if &code[..2] == b"!!" || path.ends_with(b"/") {
                continue;
            }
            paths.push(PathBuf::from(std::ffi::OsString::from_vec(path.to_vec())));
        }
        Ok(paths)
    }

    /// A commit's tree and its message, as written.
    fn snap_tree_and_message(&self, commit: Oid) -> Result<(Oid, String)> {
        let raw = self.git().run(&["cat-file", "commit", commit.as_str()])?;
        let raw = String::from_utf8_lossy(&raw);
        let (header, message) = raw.split_once("\n\n").unwrap_or((&raw, ""));
        let tree = header
            .lines()
            .find_map(|line| line.strip_prefix("tree "))
            .context("a commit with no tree")?;
        Ok((Oid::parse(tree)?, message.to_string()))
    }

    /// Snapshot the working copy onto `name`.
    ///
    /// See the module docs for what is included and what is left alone.
    /// Idempotent: snapshotting an unchanged working copy returns the
    /// existing commit with `wrote: false`.
    pub fn snapshot_worktree(&self, name: &str) -> Result<Snapshot> {
        self.check_ref_writable(name)?;

        let head = self.snap_head_commit()?;
        let tree = self.worktree_tree()?;

        let expected = self.read_ref(name)?;
        let previous = match expected {
            Some(oid) => Some((
                oid,
                self.snap_tree_and_message(oid)
                    .with_context(|| format!("{name} does not point at a commit"))?,
            )),
            None => None,
        };
        // The message names the commit the working copy was sitting on, so
        // a restore can tell what this is a snapshot OF without reading
        // its parent.
        let message = match head {
            Some(commit) => format!("taste snapshot against {commit}"),
            None => UNBORN_SNAPSHOT.to_string(),
        };
        // Unchanged only when the tree AND the commit under it are: a
        // commit that leaves the working copy as it was (part of the
        // changes committed, an amended message) still moves what the
        // snapshot is of, and a snapshot naming the old commit held the
        // folder's mirror at Stale until the next edit (review,
        // 2026-09-23).
        if let Some((oid, (previous_tree, previous_message))) = &previous {
            if *previous_tree == tree && previous_message.trim() == message {
                return Ok(Snapshot {
                    commit: *oid,
                    wrote: false,
                });
            }
        }

        // Parent: HEAD, never the previous snapshot (see the module's
        // docs: a chain kept every version of every synced file).
        let commit = self.commit_tree_to_ref(name, expected, head, tree, &message)?;
        Ok(Snapshot {
            commit,
            wrote: true,
        })
    }

    /// The working copy as a tree object — the tree a snapshot would
    /// record, HEAD's with every change `git status` shows laid over it —
    /// written to the object database and nowhere else: no ref, no index of
    /// the user's, no file touched. What a snapshot commits, and what the
    /// mirror (`crate::mirror`) compares a folder against.
    pub fn worktree_tree(&self) -> Result<Oid> {
        // HEAD is the base the changes are overlaid on, so a snapshot's tree
        // is the whole working copy rather than only the diff — a restore
        // wants a checkout, not a patch. An unborn branch has no tree, and
        // the empty one is the honest base for a repository whose first
        // commit has not happened.
        let base = self.snap_verified("HEAD^{tree}")?;

        let mut paths = self
            .snap_status_paths(true)
            .context("reading status for a snapshot")?;
        // And what is ignored but syncs anyway (`crate::sync_ignored`).
        paths.extend(self.synced_ignored_files(&self.sync_rules()?)?);
        // And what git converts on its way out of the repository, whose
        // bytes are not HEAD's though status calls it unchanged
        // (`crate::converted`): its bytes are hashed, as the checkout's
        // snapshot hashes them.
        let converted =
            crate::converted::changed(self.git(), self.workdir(), self.git_dir(), base, &paths)
                .context("finding the files git converts")?;
        paths.extend(converted);
        paths.sort();
        paths.dedup();

        // The base is read into an index of the snapshot's own, and each
        // path's new state put over it by `--index-info`: a blob and a
        // mode, or mode 0 to take the path out. That index replaces a
        // directory a file now stands where, and a file a directory now
        // stands where — which a tree builder refused ("cannot replace
        // 'tree' with 'blob'", "D/F conflict"), so every snapshot failed
        // until the change was committed (docs/SYNC.md, P12).
        let scratch = ScratchIndex::new(self.git_dir(), self.workdir());
        let index = scratch.git(self.git());
        if let Some(base) = base {
            index
                .run(&["read-tree", base.as_str()])
                .context("reading HEAD's tree")?;
        }
        // With no base there is nothing to take a path out of.
        let zero = base.map(|base| base.zero_like());
        let mut info: Vec<u8> = Vec::new();
        let put = |info: &mut Vec<u8>, mode: &str, oid: Oid, rel: &Path| {
            info.extend_from_slice(format!("{mode} {oid}\t").as_bytes());
            info.extend_from_slice(rel.as_os_str().as_bytes());
            info.push(0);
        };
        let remove = |info: &mut Vec<u8>, rel: &Path| {
            if let Some(zero) = zero {
                put(info, "0", zero, rel);
            }
        };

        // What is to be hashed from disk, and what is already known.
        struct File {
            rel: PathBuf,
            absolute: PathBuf,
            meta: std::fs::Metadata,
            mode: &'static str,
            known: Option<Oid>,
        }
        let mut files: Vec<File> = Vec::new();
        let mut dirs: Vec<PathBuf> = Vec::new();
        for rel in &paths {
            let absolute = self.workdir().join(rel);
            // `symlink_metadata`, not `metadata`: a symlink is content to
            // record, not a thing to follow. Following one would copy a file
            // from outside the checkout into the snapshot, and a repo can
            // link anywhere.
            match std::fs::symlink_metadata(&absolute) {
                // Gone: out of the tree. A path the base never had is
                // nothing to take out, and an untracked file deleted
                // between the status and this loop is such a path.
                Err(_) => remove(&mut info, rel),
                // `status` recurses untracked directories, so entries are
                // files; a directory here is a file that became one, a
                // submodule, or the tree changing under the walk. Which is
                // decided below, once the base is asked.
                Ok(meta) if meta.is_dir() => dirs.push(rel.clone()),
                Ok(meta) if meta.file_type().is_symlink() => {
                    let target = std::fs::read_link(&absolute)
                        .with_context(|| format!("reading the link {}", absolute.display()))?;
                    let blob = self
                        .git()
                        .run_with_input(
                            &["hash-object", "-w", "--no-filters", "--stdin"],
                            target.as_os_str().as_bytes(),
                        )
                        .context("writing a symlink into the object database")?;
                    put(
                        &mut info,
                        "120000",
                        Oid::parse(&String::from_utf8_lossy(&blob))?,
                        rel,
                    );
                }
                Ok(meta) => {
                    // The executable bit is the only permission git keeps,
                    // and losing it would make a restored checkout fail to
                    // run its own scripts.
                    let mode = if meta.permissions().mode() & 0o111 != 0 {
                        "100755"
                    } else {
                        "100644"
                    };
                    let known = hashed_before_oid(&absolute, &meta);
                    files.push(File {
                        rel: rel.clone(),
                        absolute,
                        meta,
                        mode,
                        known,
                    });
                }
            }
        }

        // A hash remembered is believed only while its blob is still in the
        // object database: asked of all of them at once.
        let remembered: Vec<Oid> = files.iter().filter_map(|file| file.known).collect();
        if !remembered.is_empty() {
            let mut input = Vec::new();
            for oid in &remembered {
                input.extend_from_slice(oid.as_str().as_bytes());
                input.push(b'\n');
            }
            let answers = run_fed(self.git(), &["cat-file", "--batch-check"], input)
                .context("asking which blobs are already written")?;
            let answers = String::from_utf8_lossy(&answers);
            let missing: std::collections::HashSet<&str> = answers
                .lines()
                .filter(|line| line.ends_with(" missing"))
                .filter_map(|line| line.split(' ').next())
                .collect();
            for file in &mut files {
                if file.known.is_some_and(|oid| missing.contains(oid.as_str())) {
                    file.known = None;
                }
            }
        }

        // The file's own bytes, unfiltered — as the checkout's snapshot in
        // the VM takes them, where the repository's attributes are not read
        // (the files service's GIT_ATTR_SOURCE). A filtered hash applied
        // them here: under `* text=auto eol=lf` a CRLF file hashed as its LF
        // form, so the folder's copy of every such file read as a change of
        // the folder's and went to the checkout converted — 3,305 archived
        // .eml files in the finance checkout, rewritten with LF minutes
        // after each was saved (2026-10-11). Streamed by git, not read
        // whole, and every file in one `hash-object`.
        let unknown: Vec<usize> = (0..files.len())
            .filter(|i| files[*i].known.is_none())
            .collect();
        let mut hashed: HashMap<usize, Option<Oid>> = HashMap::new();
        if !unknown.is_empty() {
            let mut input = Vec::new();
            for &i in &unknown {
                input.extend_from_slice(&c_quoted(&files[i].absolute));
                input.push(b'\n');
            }
            let batch = run_fed(
                self.git(),
                &["hash-object", "-w", "--no-filters", "--stdin-paths"],
                input,
            )
            .ok()
            .map(|out| String::from_utf8_lossy(&out).into_owned())
            .filter(|out| out.lines().count() == unknown.len());
            match batch {
                Some(out) => {
                    for (&i, line) in unknown.iter().zip(out.lines()) {
                        hashed.insert(i, Some(Oid::parse(line)?));
                    }
                }
                // One file that cannot be read — gone since its metadata
                // was read, as a database's write-ahead log comes and goes
                // — fails the batch; each is then asked for alone, and one
                // that is gone is gone from the tree.
                None => {
                    for &i in &unknown {
                        let file = &files[i];
                        let out = self.git().text(&[
                            "hash-object",
                            "-w",
                            "--no-filters",
                            "--",
                            &file.absolute.to_string_lossy(),
                        ]);
                        match out {
                            Ok(line) => {
                                hashed.insert(i, Some(Oid::parse(&line)?));
                            }
                            Err(e) => match std::fs::symlink_metadata(&file.absolute) {
                                Err(gone) if gone.kind() == std::io::ErrorKind::NotFound => {
                                    hashed.insert(i, None);
                                }
                                _ => {
                                    return Err(e).with_context(|| {
                                        format!("reading {}", file.absolute.display())
                                    });
                                }
                            },
                        }
                    }
                }
            }
        }
        for (i, file) in files.iter().enumerate() {
            let oid = match file.known {
                Some(oid) => oid,
                None => match hashed.get(&i).copied().flatten() {
                    Some(oid) => {
                        remember_hashed(&file.absolute, &file.meta, oid);
                        oid
                    }
                    None => {
                        remove(&mut info, &file.rel);
                        continue;
                    }
                },
            };
            put(&mut info, file.mode, oid, &file.rel);
        }

        // A directory where the status named a path: when the base has a
        // file there, the file is gone from the tree — what is in the
        // directory is its own paths' business. A submodule's entry stays.
        if zero.is_some() {
            for chunk in dirs.chunks(500) {
                let mut args: Vec<String> = ["ls-files", "--stage", "-z", "--"]
                    .iter()
                    .map(|a| a.to_string())
                    .collect();
                args.extend(
                    chunk
                        .iter()
                        .map(|rel| format!(":(literal){}", rel.to_string_lossy())),
                );
                let listed = index.run(&args)?;
                for record in listed.split(|b| *b == 0).filter(|r| !r.is_empty()) {
                    let Some(tab) = record.iter().position(|b| *b == b'\t') else {
                        continue;
                    };
                    let path = Path::new(std::ffi::OsStr::from_bytes(&record[tab + 1..]));
                    let mode = record.split(|b| *b == b' ').next().unwrap_or_default();
                    if mode != b"160000" && chunk.iter().any(|rel| rel == path) {
                        remove(&mut info, path);
                    }
                }
            }
        }

        if !info.is_empty() {
            run_fed(&index, &["update-index", "-z", "--index-info"], info)
                .context("laying the working copy over HEAD's tree")?;
        }
        let tree = index
            .text(&["write-tree"])
            .context("building the snapshot tree")?;
        Oid::parse(&tree)
    }
}

/// A file's stat, as far as telling whether it changed goes: what git's
/// index compares, nanoseconds included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    ino: u64,
    dev: u64,
}

impl Stamp {
    fn of(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Stamp {
            len: meta.len(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
            ino: meta.ino(),
            dev: meta.dev(),
        }
    }
}

/// The blobs files hashed to, by path and stat, for this process's life.
///
/// What syncs though ignored (`crate::sync_ignored`) is in no index, so
/// nothing remembered its hashes, and every snapshot of the folder read and
/// compressed all of it again: 30 s a pass over a project's 1.7 GB of data,
/// several passes a sync, so a file dropped in the folder reached the
/// checkout minutes later (2026-10-12). A file whose stat is what it was
/// when it was hashed is the blob it was, as git's index has it; one
/// changed within the last two seconds is not remembered, since a write in
/// the same tick as the hash would leave its stat as it was.
static HASHED: std::sync::LazyLock<
    tracing_mutex::stdsync::Mutex<std::collections::HashMap<PathBuf, (Stamp, Oid)>>,
> = std::sync::LazyLock::new(Default::default);

/// How many files [`HASHED`] remembers before it starts over.
const HASHED_MAX: usize = 500_000;

/// What `path` hashed to when its stat was `meta`'s, if it is remembered.
pub(crate) fn hashed_before_oid(path: &Path, meta: &std::fs::Metadata) -> Option<Oid> {
    let hashed = HASHED.lock().unwrap_or_else(|e| e.into_inner());
    hashed
        .get(path)
        .filter(|(stamp, _)| *stamp == Stamp::of(meta))
        .map(|(_, oid)| *oid)
}

fn remember_hashed(path: &Path, meta: &std::fs::Metadata, oid: Oid) {
    let settled = meta
        .modified()
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age >= std::time::Duration::from_secs(2));
    let mut hashed = HASHED.lock().unwrap_or_else(|e| e.into_inner());
    if !settled {
        hashed.remove(path);
        return;
    }
    if hashed.len() >= HASHED_MAX {
        hashed.clear();
    }
    hashed.insert(path.to_path_buf(), (Stamp::of(meta), oid));
}

/// The snapshot, as a shell script for a working copy this process cannot
/// open — one in a VM, run there by the files service beside the files.
///
/// The same definition as [`GitWorkspace::snapshot_worktree`], spelled in
/// git's own plumbing: a temporary index seeded from HEAD's tree (so the
/// snapshot is the whole working copy and deletions land) — by
/// `read-tree -m` over the last snapshot's index, kept for it
/// (`taste-snapshot-cache` in the git directory), which keeps each
/// unchanged file's stat data, so `add -A` reads only the files that
/// changed: a plain `read-tree` keeps none, and php-src's 28,601 files were
/// read and hashed whole on every snapshot, two seconds of every pass
/// (2026-10-26) —, `add -A` (which
/// honours `.gitignore` for free and is exactly what `git status` would
/// show), `write-tree`, `commit-tree` parented on HEAD, `update-ref`. Neither HEAD nor the real index is touched; the
/// scratch index is the script's own — named for its process, so two
/// snapshots at once do not meet on one index lock, as six did after a
/// burst of ref moves (2026-10-02) — and is removed however the script
/// ends. A file that changes while it is read, the commonest of them, has
/// a second `add -A`, and a synced file one of its own
/// ([`crate::sync_ignored::snapshot_lines`]). Two at once still meet on the
/// ref: the one that loses the race compares its tree with the winner's and
/// tries again, where it once failed the snapshot ("cannot lock ref …
/// expected", 2026-10-12). A `write-tree` that fails takes the synced
/// files' kept index with it, since gc counts no such index as a reference
/// and a blob it named may be gone; the next snapshot builds it again.
/// Nothing in it takes an optional lock on the
/// repository the agent is working in (`GIT_OPTIONAL_LOCKS=0`). An unchanged working
/// copy writes nothing and says so. The last line is what
/// [`parse_script_output`] reads: the commit, and `wrote` or `unchanged`.
///
/// `name` is the ref, which is `refs/taste/snapshot/<env>` and therefore
/// safe to single-quote; anything else is refused here rather than
/// interpolated into a shell.
///
/// Its `add -A` is [`ADD_ALL_FN`]'s.
pub fn script(name: &str) -> Result<String> {
    script_avoiding(name, None)
}

/// A shell function, `add_all GIT…`: `GIT… add -A` from the top of the
/// working copy, less each repository in it that git cannot take for a
/// submodule — one with no commit yet, one in the other object format, and
/// one whose `.git` is not a repository — whose entry, if HEAD has one,
/// stays as it is.
///
/// git takes a clone it finds as a submodule and refuses, over one it
/// cannot, the whole `add`: so a `git init` an agent ran in a subdirectory
/// failed every snapshot, and with it every sync, until something was
/// committed in it; and a SHA-1 repository cloned into a SHA-256 project
/// failed them for good (the sync's simulation, 2026-12-24). The files in
/// such a repository are its own, as any clone's are.
///
/// Asked only once the plain `add` has failed, so a project without one
/// pays nothing. `GIT_INDEX_FILE` names the index to add to, exported.
pub const ADD_ALL_FN: &str = r#"add_all() {
  "$@" add -A -- . 2>/dev/null && return 0
  repos="$GIT_INDEX_FILE.repos"
  "$@" -c core.quotePath=false ls-files -o --directory --exclude-standard >"$repos" || return 1
  "$@" -c core.quotePath=false ls-files --stage >"$repos.known" || return 1
  sed -n 's/^160000 [^	]*	//p' "$repos.known" >>"$repos"
  top=$("$@" rev-parse --show-toplevel) || return 1
  ours=$("$@" rev-parse --show-object-format) || return 1
  set -- "$@" add -A -- .
  while IFS= read -r d; do
    d=${d%/}
    [ -e "$top/$d/.git" ] || continue
    if [ "$(git -C "$top/$d" rev-parse --show-toplevel 2>/dev/null)" = "$top/$d" ] \
       && [ "$(git -C "$top/$d" rev-parse --show-object-format 2>/dev/null)" = "$ours" ] \
       && git -C "$top/$d" rev-parse -q --verify HEAD >/dev/null 2>&1; then continue; fi
    set -- "$@" ":(exclude,literal)$d"
  done <"$repos"
  rm -f "$repos" "$repos.known"
  "$@"
}
"#;

/// [`script`], never answering with `avoid`: unchanged or not, the working
/// copy gets a new commit rather than that one. A mirror pass that wrote
/// into the checkout refuses the snapshot it observed through, which is
/// from before its writes (`taste_git::mirror`); but a checkout put back
/// exactly as it was — the file the pass wrote moved away again — has
/// that snapshot's very tree, and an unchanged snapshot is the old commit,
/// so every pass after was refused and the sync stood still (the sync's
/// simulation, 2026-10-12).
pub fn script_avoiding(name: &str, avoid: Option<Oid>) -> Result<String> {
    if !name.starts_with(SNAPSHOT_REF_PREFIX)
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
    {
        bail!("{name} is not a snapshot ref name this script will take");
    }
    let synced = crate::sync_ignored::snapshot_lines();
    let avoid = avoid.map(|oid| oid.to_string()).unwrap_or_default();
    // Shell-safe as they stand: a bare word and an address.
    let (nobody, nobody_email) = (crate::NOBODY_NAME, crate::NOBODY_EMAIL);
    let add_all = ADD_ALL_FN;
    Ok(format!(
        r#"set -eu
{add_all}export GIT_AUTHOR_NAME={nobody} GIT_AUTHOR_EMAIL={nobody_email}
export GIT_COMMITTER_NAME={nobody} GIT_COMMITTER_EMAIL={nobody_email}
export GIT_OPTIONAL_LOCKS=0
name='{name}'
avoid='{avoid}'
gitdir=$(git rev-parse --git-dir)
export GIT_INDEX_FILE="$gitdir/taste-snapshot-index.$$"
trap 'rm -f "$GIT_INDEX_FILE" "$GIT_INDEX_FILE".*' EXIT
rm -f "$GIT_INDEX_FILE"
prev=$(git rev-parse --verify -q "$name") || [ "$?" = 1 ]
head=$(git rev-parse --verify -q HEAD) || [ "$?" = 1 ]
cache="$gitdir/taste-snapshot-cache"
if [ -n "$head" ]; then
  cp -p "$cache" "$GIT_INDEX_FILE" 2>/dev/null || rm -f "$GIT_INDEX_FILE"
  git read-tree -m "$head" 2>/dev/null || {{ rm -f "$GIT_INDEX_FILE"; git read-tree "$head"; }}
fi
add_all git 2>/dev/null || add_all git
{synced}tree=$(git write-tree) || {{ rm -f "$gitdir/taste-synced-index"; exit 1; }}
mv -f "$GIT_INDEX_FILE" "$cache"
if [ -n "$head" ]; then msg="taste snapshot against $head"; else msg="taste snapshot against an unborn branch"; fi
tries=0
while :; do
  if [ -n "$prev" ] && [ "$prev" != "$avoid" ] && [ "$(git rev-parse "$prev^{{tree}}")" = "$tree" ] \
     && [ "$(git log -1 --format=%B "$prev")" = "$msg" ]; then
    printf '%s unchanged
' "$prev"
    exit 0
  fi
  if [ -n "$head" ]; then commit=$(git commit-tree "$tree" -p "$head" -m "$msg"); else commit=$(git commit-tree "$tree" -m "$msg"); fi
  # The same tree, parent, and message in the same second is the same
  # commit: the one to avoid, said apart by a line of its own.
  if [ "$commit" = "$avoid" ]; then
    again="Taken again after $avoid."
    if [ -n "$head" ]; then commit=$(git commit-tree "$tree" -p "$head" -m "$msg" -m "$again"); else commit=$(git commit-tree "$tree" -m "$msg" -m "$again"); fi
  fi
  if git update-ref "$name" "$commit" "$prev" 2>/dev/null; then break; fi
  tries=$((tries + 1))
  if [ "$tries" -ge 3 ]; then git update-ref "$name" "$commit" "$prev"; fi
  prev=$(git rev-parse --verify -q "$name") || [ "$?" = 1 ]
done
printf '%s wrote
' "$commit"
"#
    ))
}

/// What a checkout's git keeps after its snapshots have moved on, cleared:
/// run in the checkout, it removes loose objects and whole packs that no
/// ref, reflog, or index reaches and that are over half an hour old, and
/// the temporary packs a snapshot that ran out of room left; the last line
/// is `freed <bytes>`.
///
/// A snapshot is parented on HEAD alone, so the one it replaces is
/// unreachable at once; but git keeps what is unreachable two weeks, and a
/// big synced file's every version, each in a pack of its own, filled a
/// 16 GiB VM: 3.9 GB of packs for 2.3 GB of data, and 0.5 GB of temporary
/// packs from snapshots that failed for want of room (2026-10-12). Half an
/// hour is long past any git operation that has written an object and not
/// yet referenced it — and while one that can pause midway is in progress
/// (a rebase, a merge, a cherry-pick, a revert, a bisect), nothing is
/// removed. It touches only the checkout in the VM, never the user's
/// folder, whose git keeps its own two weeks.
///
/// Its sorts spill into the git directory (`sort -T`), never `/tmp`: the
/// files service cannot write there, and a repository the size of
/// php-src — 1.1 million objects — is past what sort holds in memory, so
/// every tidy of it failed and its replaced snapshots stayed (2026-10-26).
pub const TIDY_SCRIPT: &str = r#"set -eu
gd=$(git rev-parse --git-dir)
for s in rebase-merge rebase-apply MERGE_HEAD CHERRY_PICK_HEAD REVERT_HEAD BISECT_LOG sequencer; do
  if [ -e "$gd/$s" ]; then echo "freed 0"; exit 0; fi
done
before=$(du -sk "$gd/objects" | cut -f1)
git prune --expire=30.minutes.ago
reach="$gd/taste-reach.$$"
trap 'rm -f "$reach" "$reach.all" "$reach.pack"' EXIT
# Through files, not pipes: a rev-list that failed partway fed sort a list
# cut short, and every pack it had not come to was taken for unreachable.
git rev-list --objects --all --reflog --indexed-objects --no-object-names > "$reach.all"
LC_ALL=C sort -T "$gd" -u "$reach.all" > "$reach"
rm -f "$reach.all"
for idx in "$gd"/objects/pack/pack-*.idx; do
  [ -e "$idx" ] || continue
  base=${idx%.idx}
  [ -e "$base.pack" ] || continue
  [ -e "$base.keep" ] && continue
  [ -n "$(find "$base.pack" -mmin -30)" ] && continue
  git show-index < "$idx" > "$reach.pack" || continue
  if awk '{print $2}' "$reach.pack" | LC_ALL=C sort -T "$gd" | LC_ALL=C comm -12 - "$reach" | grep -q .; then
    continue
  fi
  rm -f "$base.pack" "$base.idx" "$base.rev" "$base.bitmap" "$base.mtimes"
done
find "$gd/objects/pack" -maxdepth 1 \( -name 'tmp_*' -o -name '.tmp-*' \) -mmin +30 -exec rm -f {} +
after=$(du -sk "$gd/objects" | cut -f1)
echo "freed $(( (before - after) * 1024 ))"
"#;

/// The bytes [`TIDY_SCRIPT`] says it freed.
pub fn tidy_freed(stdout: &str) -> u64 {
    stdout
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("freed "))
        .and_then(|n| n.trim().parse::<i64>().ok())
        .map_or(0, |n| n.max(0) as u64)
}

/// [`GitWorkspace::restore_snapshot`] as a shell script, for a working
/// copy this process cannot open: the snapshot's tree unpacked over the
/// working tree with `git archive`, the paths the snapshot removed
/// relative to HEAD removed, and HEAD and the index left exactly where
/// they were — so what comes back is uncommitted work, as `git status`
/// will show it. With `only_if_clean`, a working tree with changes of its
/// own is refused (exit 4) rather than written over; without a snapshot
/// to restore, exit 3.
pub fn restore_script(name: &str, only_if_clean: bool) -> Result<String> {
    if !name.starts_with(SNAPSHOT_REF_PREFIX)
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
    {
        bail!("{name} is not a snapshot ref name this script will take");
    }
    let clean_check = if only_if_clean {
        r#"changes=$(git status --porcelain --untracked-files=all); if [ -n "$changes" ]; then echo "the working tree has changes of its own" >&2; exit 4; fi"#
    } else {
        ""
    };
    Ok(format!(
        r#"set -eu
name='{name}'
snap=$(git rev-parse --verify -q "$name^{{tree}}") || [ "$?" = 1 ]
[ -n "$snap" ] || {{ echo "$name has no snapshot to restore" >&2; exit 3; }}
{clean_check}
head=$(git rev-parse --verify -q 'HEAD^{{tree}}') || [ "$?" = 1 ]
# Through files, not pipes: sh has no pipefail, so a git that failed
# halfway into a pipe left the script reporting "restored" over nothing.
gitdir=$(git rev-parse --git-dir)
removed="$gitdir/taste-restore-removed"
archive="$gitdir/taste-restore.tar"
trap 'rm -f "$removed" "$archive"' EXIT
if [ -n "$head" ]; then
  git diff-tree -r --name-only --diff-filter=D -z "$head" "$snap" >"$removed"
  # A submodule taken out is a directory: gone with its files, or left
  # to them.
  xargs -0 -r sh -c 'for p; do if [ -d "$p" ] && [ ! -L "$p" ]; then rmdir -- "$p" 2>/dev/null || :; else rm -f -- "$p"; fi; done' sh \
    <"$removed"
fi
git archive --format=tar -o "$archive" "$snap"
tar -xf "$archive"
printf '%s restored
' "$(git rev-parse "$name")"
"#
    ))
}

/// What [`script`] printed, as a [`Snapshot`].
pub fn parse_script_output(stdout: &str) -> Result<Snapshot> {
    let last = stdout
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .context("the snapshot script printed nothing")?;
    let mut words = last.split_whitespace();
    let commit = words
        .next()
        .and_then(|w| Oid::parse(w).ok())
        .with_context(|| format!("the snapshot script's last line is not a commit: {last:?}"))?;
    let wrote = match words.next() {
        Some("wrote") => true,
        Some("unchanged") => false,
        other => bail!("the snapshot script's last line is not understood: {other:?}"),
    };
    Ok(Snapshot { commit, wrote })
}

/// Whether a restore may write over a working tree that has changes of its
/// own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreMode {
    /// Refuse unless the working tree is clean. The default, and the right
    /// one for the case restore exists for — a checkout just created from
    /// an archive, which has nothing of its own to lose.
    OnlyIfClean,
    /// Write anyway. For a user who has been told what is there and said
    /// to go ahead.
    Overwrite,
}

/// What a restore did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    /// The snapshot commit that was materialised.
    pub commit: Oid,
    /// What the working tree now differs from HEAD by — the uncommitted
    /// work that came back, as `git status` will report it.
    pub uncommitted: usize,
}

impl GitWorkspace {
    /// Materialise a snapshot into the working tree.
    ///
    /// The other half of [`GitWorkspace::snapshot_worktree`], and the
    /// reason that one exists: a snapshot nobody can put back is a write-only
    /// mechanism.
    ///
    /// **HEAD does not move and the index is not touched.** That is what
    /// makes this a restore of *uncommitted work* rather than a commit of
    /// it: the snapshot's tree goes into the working tree, HEAD stays on the
    /// branch, and so everything the snapshot held that the branch does not
    /// reappears as exactly what it was — unstaged changes and untracked
    /// files, in `git status`, for the user to commit or discard as they
    /// would have.
    ///
    /// Ignored files are left alone. A snapshot never contained them (see
    /// the module docs), so a restore has no opinion about them, and
    /// deleting somebody's `target/` because it is not in a tree that was
    /// never going to hold it would be indefensible.
    ///
    /// **Written by the IDE, not by a checkout.** `git checkout` would
    /// smudge the files through the repository's filters, which run what
    /// the repository names, and `git archive` honours `export-ignore`
    /// and so drops files the snapshot holds. The paths that differ — the
    /// snapshot's against HEAD's, and what the working tree has changed
    /// since — are read from the snapshot's tree with one `cat-file
    /// --batch` and written as the bytes they are, through
    /// [`crate::beneath`], which a path out of the working tree, a link on
    /// the way, and a repository's own directory do not pass: the
    /// snapshot may have come from a VM.
    pub fn restore_snapshot(&self, name: &str, mode: RestoreMode) -> Result<Restored> {
        let Some(oid) = self.read_ref(name)? else {
            bail!("{name} has no snapshot to restore");
        };
        let tree = self
            .git()
            .text(&["rev-parse", "--verify", &format!("{oid}^{{tree}}")])
            .with_context(|| format!("{name} does not point at a commit"))?;
        let tree = Oid::parse(&tree)?;

        let dirty = self
            .snap_status_paths(false)
            .context("checking the working tree first")?;
        if mode == RestoreMode::OnlyIfClean && !dirty.is_empty() {
            bail!(
                "the working tree has {} change(s) of its own; restoring would \
                 overwrite them",
                dirty.len()
            );
        }

        // The snapshot's files, by path.
        let listing = self
            .git()
            .run(&["ls-tree", "-r", "-z", tree.as_str()])
            .context("reading the snapshot's tree")?;
        let mut entries: HashMap<PathBuf, (String, Oid)> = HashMap::new();
        for record in listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let Some(tab) = record.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let meta = String::from_utf8_lossy(&record[..tab]);
            let mut fields = meta.split_whitespace();
            let (Some(mode), Some(_kind), Some(id)) = (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            entries.insert(
                PathBuf::from(std::ffi::OsStr::from_bytes(&record[tab + 1..])),
                (mode.to_string(), Oid::parse(id)?),
            );
        }

        // What differs: the working tree's own changes, and the paths the
        // snapshot changed from HEAD.
        let mut affected: BTreeSet<PathBuf> = dirty.into_iter().collect();
        match self.snap_verified("HEAD^{tree}")? {
            Some(head) => {
                let out = self
                    .git()
                    .run(&[
                        "diff-tree",
                        "-r",
                        "-z",
                        "--name-only",
                        "--no-renames",
                        head.as_str(),
                        tree.as_str(),
                    ])
                    .context("comparing the snapshot with HEAD")?;
                for path in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
                    affected.insert(PathBuf::from(std::ffi::OsStr::from_bytes(path)));
                }
            }
            None => affected.extend(entries.keys().cloned()),
        }

        let root = self.workdir();
        // Files the snapshot does not have go, which is how a deletion is
        // restored. Untracked-and-not-ignored is exactly the set a snapshot
        // DOES carry, so anything in that set and absent from the tree was
        // absent when the snapshot was taken. Their folders go with them
        // when they are left empty.
        for rel in affected.iter().filter(|path| !entries.contains_key(*path)) {
            let absolute = crate::beneath::checked(root, rel)?;
            if std::fs::symlink_metadata(&absolute).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            match std::fs::remove_file(&absolute) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(e).with_context(|| format!("removing {}", absolute.display()))
                }
            }
            let mut dir = absolute.parent();
            while let Some(at) = dir {
                if at == root || std::fs::remove_dir(at).is_err() {
                    break;
                }
                dir = at.parent();
            }
        }

        let writes: Vec<(&PathBuf, &(String, Oid))> = affected
            .iter()
            .filter_map(|path| entries.get(path).map(|entry| (path, entry)))
            .filter(|(_, (mode, _))| mode != "160000")
            .collect();
        let specs: Vec<String> = writes.iter().map(|(_, (_, id))| id.to_string()).collect();
        let blobs = cat_batch(self.git(), &specs).context("reading the snapshot's files")?;
        for ((rel, (mode, _)), blob) in writes.into_iter().zip(blobs) {
            let Some((_, bytes)) = blob else {
                bail!("the snapshot's {} is not in this repository", rel.display());
            };
            // A file where a directory is wanted loses: the working tree is
            // being made to match the snapshot.
            let absolute = crate::beneath::checked(root, rel)?;
            let mut at = root.to_path_buf();
            for part in rel.parent().into_iter().flat_map(Path::components) {
                at.push(part);
                if std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_file()) {
                    std::fs::remove_file(&at)?;
                }
            }
            // A directory where the snapshot has a file has already lost
            // the tracked files the snapshot dropped, and with them the
            // folders they left empty (the deletions above). What is still
            // in it is ignored or untracked, which a restore never deletes,
            // so the restore stops and says so.
            if std::fs::symlink_metadata(&absolute).is_ok_and(|m| m.is_dir()) {
                std::fs::remove_dir(&absolute).with_context(|| {
                    format!(
                        "{name} has a file at {}, where the working tree has a folder \
                         holding files the snapshot does not account for",
                        rel.display()
                    )
                })?;
            }
            let written = if mode == "120000" {
                crate::beneath::write_link(root, rel, std::ffi::OsStr::from_bytes(&bytes))
            } else {
                crate::beneath::write_file(root, rel, &bytes, mode == "100755")
            };
            written.with_context(|| format!("writing {} from {name}", rel.display()))?;
        }
        let uncommitted = self
            .snap_status_paths(false)
            .map(|s| s.len())
            .unwrap_or_default();
        Ok(Restored {
            commit: oid,
            uncommitted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::fixtures::{repository, FORMATS};
    use crate::cli::Git;
    use std::fs;

    /// `git` in `dir`, as the tests' author, its output as text.
    fn git(dir: &Path, args: &[&str]) -> String {
        Git::at(dir)
            .author("Test", "test@example.invalid")
            .text(args)
            .unwrap_or_else(|e| panic!("{args:?}: {e:#}"))
    }

    /// `sh -c script` in `root`, with `env`.
    fn sh(root: &Path, script: &str, env: &[(&str, &str)]) -> std::process::Output {
        let mut command = std::process::Command::new("sh");
        command.arg("-c").arg(script).current_dir(root);
        for (key, value) in env {
            command.env(key, value);
        }
        command.output().unwrap()
    }

    /// What a repository in `format` has for an empty tree, which the
    /// keeper's `GIT_ATTR_SOURCE` names so that no attribute of the
    /// repository's applies.
    fn empty_tree(root: &Path) -> String {
        git(root, &["hash-object", "-t", "tree", "/dev/null"])
    }

    /// A file's bytes in `commit`, or `None` when it is not there.
    fn read(root: &Path, commit: Oid, path: &str) -> Option<Vec<u8>> {
        Git::at(root)
            .run(&["cat-file", "blob", &format!("{commit}:{path}")])
            .ok()
    }

    const REF: &str = "refs/taste/snapshot/env-1";

    /// A repository in `format` on `main`: README.md and `tracked.txt`
    /// committed, the repository naming its own author.
    fn temp_repo(format: &str) -> (tempfile::TempDir, GitWorkspace) {
        let dir = repository(format);
        git(dir.path(), &["config", "user.name", "Test"]);
        git(
            dir.path(),
            &["config", "user.email", "test@example.invalid"],
        );
        fs::write(dir.path().join("tracked.txt"), "one\n").unwrap();
        git(dir.path(), &["add", "tracked.txt"]);
        git(dir.path(), &["commit", "-q", "-m", "base"]);
        let ws = GitWorkspace::discover(dir.path()).unwrap();
        (dir, ws)
    }

    /// The paths in a snapshot's tree, sorted.
    fn listing(dir: &Path, commit: Oid) -> Vec<String> {
        let mut out: Vec<String> = git(dir, &["ls-tree", "-r", "--name-only", commit.as_str()])
            .lines()
            .map(str::to_string)
            .collect();
        out.sort();
        out
    }

    fn content(dir: &Path, commit: Oid, path: &str) -> String {
        String::from_utf8(read(dir, commit, path).unwrap()).unwrap()
    }

    /// A file git expands `$Id$` in on checkout is in the folder's snapshot
    /// as its bytes, as the checkout's snapshot has it — not as HEAD's
    /// blob, which status vouches for and the two sides then never agreed
    /// on (php-src, 2026-10-26).
    #[test]
    fn an_expanded_ident_file_is_snapshotted_as_its_bytes() {
        for format in FORMATS {
            let dir = repository(format);
            let root = dir.path();
            fs::write(root.join(".gitattributes"), "/cdb.c ident\n").unwrap();
            fs::write(root.join("cdb.c"), "/* $Id$ */\n").unwrap();
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "init"]);
            fs::remove_file(root.join("cdb.c")).unwrap();
            git(root, &["checkout", "--", "cdb.c"]);
            let bytes = fs::read(root.join("cdb.c")).unwrap();
            assert!(String::from_utf8_lossy(&bytes).contains("$Id: "));

            let ws = GitWorkspace::discover(root).unwrap();
            assert_eq!(
                git(root, &["status", "--porcelain"]),
                "",
                "status calls it unchanged"
            );
            let tree = ws.worktree_tree().unwrap();
            let entry = git(root, &["ls-tree", tree.as_str(), "cdb.c"]);
            let hashed = git(root, &["hash-object", "--no-filters", "--", "cdb.c"]);
            assert!(
                entry.contains(&hashed),
                "{format}: the tree has the file's bytes: {entry} against {hashed}"
            );
        }
    }

    #[test]
    fn a_commit_that_leaves_the_working_copy_as_it_was_is_a_new_snapshot() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            fs::write(dir.path().join("a"), "a\n").unwrap();
            git(dir.path(), &["add", "a"]);
            git(dir.path(), &["commit", "-qm", "first"]);
            fs::write(dir.path().join("a"), "edited\n").unwrap();
            fs::write(dir.path().join("b"), "b\n").unwrap();
            let before = ws.snapshot_worktree(REF).unwrap();
            assert!(before.wrote);
            // Part of it committed: the working copy is what it was, the
            // commit under it is not.
            git(dir.path(), &["add", "b"]);
            git(dir.path(), &["commit", "-qm", "b"]);
            let after = ws.snapshot_worktree(REF).unwrap();
            assert!(
                after.wrote,
                "a snapshot naming the old commit would be stale"
            );
            assert!(
                !ws.snapshot_worktree(REF).unwrap().wrote,
                "and then it is unchanged"
            );
        }
    }

    /// The tidy takes a replaced snapshot's big file — a pack of its own,
    /// unreachable, old — and stale temporary packs, and leaves what any
    /// ref reaches, what is new, and the repository whole.
    #[test]
    fn the_tidy_clears_what_replaced_snapshots_left() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        fs::write(root.join(".gitignore"), "data/\n").unwrap();
        fs::write(root.join(".gitattributes"), "/data/** taste-sync\n").unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        let text = script("refs/taste/snapshot/script").unwrap();
        let env = [
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "core.bigFileThreshold"),
            ("GIT_CONFIG_VALUE_0", "1k"),
        ];
        let run = |script: &str| {
            let out = sh(root, script, &env);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).to_string()
        };
        let packs = || -> Vec<PathBuf> {
            fs::read_dir(root.join(".git/objects/pack"))
                .map(|d| {
                    d.flatten()
                        .map(|e| e.path())
                        .filter(|p| p.extension().is_some_and(|x| x == "pack"))
                        .collect()
                })
                .unwrap_or_default()
        };
        // Two versions of a big file, each snapshotted into a pack of its
        // own; the first is then unreachable.
        fs::write(root.join("data/backup.bin"), vec![1u8; 64 * 1024]).unwrap();
        run(&text);
        let first = packs();
        assert_eq!(first.len(), 1, "a big file streams into a pack");
        fs::write(root.join("data/backup.bin"), vec![2u8; 64 * 1024]).unwrap();
        run(&text);
        assert_eq!(packs().len(), 2);
        let stale = root.join(".git/objects/pack/tmp_pack_leftover");
        fs::write(&stale, b"half a pack").unwrap();
        // New: nothing goes yet.
        run(TIDY_SCRIPT);
        assert_eq!(packs().len(), 2, "a new pack is never taken");
        // Aged past the half hour.
        // Git makes its packs read-only; touch sets their time all the same.
        for path in fs::read_dir(root.join(".git/objects/pack"))
            .unwrap()
            .flatten()
        {
            let ok = std::process::Command::new("touch")
                .args(["-d", "2 hours ago"])
                .arg(path.path())
                .status()
                .unwrap()
                .success();
            assert!(ok);
        }
        let freed = tidy_freed(&run(TIDY_SCRIPT));
        assert!(freed > 0, "{freed}");
        assert_eq!(packs().len(), 1, "the replaced snapshot's pack went");
        assert!(!first.iter().any(|p| p.exists()), "and it was the first");
        assert!(!stale.exists(), "the stale temporary pack went");
        git(root, &["fsck", "--connectivity-only"]);
        // While a rebase is under way, nothing is touched.
        fs::create_dir_all(root.join(".git/rebase-merge")).unwrap();
        assert_eq!(tidy_freed(&run(TIDY_SCRIPT)), 0);
    }

    /// Every sort the tidy runs keeps its spill in the git directory: the
    /// files service cannot write `/tmp`, and a large repository's object
    /// list is past what sort holds in memory.
    #[test]
    fn the_tidy_never_sorts_through_tmp() {
        let sorts: Vec<&str> = TIDY_SCRIPT
            .split('|')
            .filter(|part| part.contains(" sort"))
            .collect();
        assert_eq!(sorts.len(), 2, "{sorts:?}");
        for sort in sorts {
            assert!(sort.contains(r#"sort -T "$gd""#), "{sort}");
        }
    }

    /// A sync rule that matches nothing yet — a directory set to sync
    /// with no files in it — is a snapshot like any other, not a failure
    /// (the sync's simulation found every pass failing on one).
    #[test]
    fn a_sync_rule_matching_nothing_snapshots() {
        for format in FORMATS {
            let dir = repository(format);
            let root = dir.path();
            fs::write(root.join(".gitignore"), "/ign/\n").unwrap();
            fs::write(root.join(".gitattributes"), "/ign/** taste-sync\n").unwrap();
            fs::write(root.join("a.txt"), "a\n").unwrap();
            let text = script("refs/taste/snapshot/script").unwrap();
            let empty = empty_tree(root);
            for _ in 0..2 {
                let out = sh(root, &text, &[("GIT_ATTR_SOURCE", &empty)]);
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
    }

    /// A synced file that will not read — as one being written fails, and
    /// as an unreadable one does here — costs that file, not the snapshot:
    /// the rest land, new files with them, and it keeps the previous
    /// snapshot's copy rather than reading as deleted.
    #[test]
    fn a_synced_file_that_will_not_read_keeps_its_last_copy() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        fs::write(root.join(".gitignore"), "data/\n").unwrap();
        fs::write(root.join(".gitattributes"), "/data/** taste-sync\n").unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join("data/a.txt"), "a1").unwrap();
        fs::write(root.join("data/b.db"), "b1").unwrap();
        let text = script("refs/taste/snapshot/script").unwrap();
        let empty = empty_tree(root);
        let run = || {
            let out = sh(root, &text, &[("GIT_ATTR_SOURCE", &empty)]);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            parse_script_output(&String::from_utf8_lossy(&out.stdout)).unwrap()
        };
        run();
        fs::write(root.join("data/a.txt"), "a2").unwrap();
        fs::write(root.join("data/b.db"), "b2").unwrap();
        fs::write(root.join("data/c.txt"), "c1").unwrap();
        let db = root.join("data/b.db");
        fs::set_permissions(&db, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&db).is_ok() {
            eprintln!("SKIP: running as a user every file is readable to");
            return;
        }
        let second = run();
        fs::set_permissions(&db, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(second.wrote);
        assert_eq!(read(root, second.commit, "data/a.txt").unwrap(), b"a2");
        assert_eq!(read(root, second.commit, "data/c.txt").unwrap(), b"c1");
        assert_eq!(
            read(root, second.commit, "data/b.db").unwrap(),
            b"b1",
            "kept from the last snapshot"
        );
    }

    /// A file hashed once is not read again while its stat holds — and a
    /// rewrite is seen even when it keeps the length and the mtime, by its
    /// ctime.
    #[test]
    fn a_remembered_hash_gives_way_to_a_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        fs::write(root.join(".gitignore"), "data/\n").unwrap();
        fs::write(root.join(".gitattributes"), "/data/** taste-sync\n").unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        let file = root.join("data/a.db");
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let write = |text: &str| {
            fs::write(&file, text).unwrap();
            fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(old)
                .unwrap();
        };
        write("one");
        let ws = GitWorkspace::discover(root).unwrap();
        let blob_in =
            |tree: Oid| git(root, &["cat-file", "blob", &format!("{tree}:data/a.db")]).into_bytes();
        let first = ws.worktree_tree().unwrap();
        assert_eq!(blob_in(first), b"one");
        assert!(hashed_before_oid(&file, &fs::symlink_metadata(&file).unwrap()).is_some());
        assert_eq!(ws.worktree_tree().unwrap(), first, "unchanged, from memory");
        write("two");
        assert_eq!(blob_in(ws.worktree_tree().unwrap()), b"two");
    }

    /// The VM's snapshot keeps the synced files' index between runs: a
    /// rewritten file is read again, a deleted one leaves it, and a new
    /// one joins it.
    #[test]
    fn the_scripts_kept_index_follows_the_synced_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        fs::write(root.join(".gitignore"), "data/\n").unwrap();
        fs::write(root.join(".gitattributes"), "/data/** taste-sync\n").unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join("data/a.txt"), "a1").unwrap();
        fs::write(root.join("data/b.txt"), "b1").unwrap();
        let text = script("refs/taste/snapshot/script").unwrap();
        let empty = empty_tree(root);
        let run = || {
            let out = sh(root, &text, &[("GIT_ATTR_SOURCE", &empty)]);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            parse_script_output(&String::from_utf8_lossy(&out.stdout)).unwrap()
        };
        run();
        assert!(root.join(".git/taste-synced-index").exists());
        fs::write(root.join("data/a.txt"), "a2").unwrap();
        fs::remove_file(root.join("data/b.txt")).unwrap();
        fs::write(root.join("data/c.txt"), "c1").unwrap();
        let second = run();
        assert_eq!(
            read(root, second.commit, "data/a.txt").as_deref(),
            Some(&b"a2"[..])
        );
        assert_eq!(
            read(root, second.commit, "data/b.txt"),
            None,
            "deleted, so gone"
        );
        assert_eq!(
            read(root, second.commit, "data/c.txt").as_deref(),
            Some(&b"c1"[..])
        );
        let leftovers: Vec<_> = fs::read_dir(root.join(".git"))
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|name| name.starts_with("taste-snapshot-index"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// The VM's snapshot keeps its index between runs for the stat data,
    /// and that never changes what a snapshot holds: a file changed since
    /// is read again, and one the last snapshot's index had but HEAD no
    /// longer tracks — dropped from the repository and ignored — is not
    /// carried into the next.
    #[test]
    fn the_scripts_cached_index_changes_only_what_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "a1\n").unwrap();
        fs::write(root.join("junk.o"), "junk\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "base"]);
        let text = script("refs/taste/snapshot/script").unwrap();
        let run = || {
            let out = sh(root, &text, &[]);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            parse_script_output(&String::from_utf8_lossy(&out.stdout)).unwrap()
        };
        fs::write(root.join("a.txt"), "a2\n").unwrap();
        let first = run();
        assert!(root.join(".git/taste-snapshot-cache").exists());
        assert_eq!(
            read(root, first.commit, "a.txt").as_deref(),
            Some(&b"a2\n"[..])
        );
        assert_eq!(
            read(root, first.commit, "junk.o").as_deref(),
            Some(&b"junk\n"[..])
        );

        // Dropped from the repository and ignored, still on disk.
        git(root, &["rm", "-q", "--cached", "junk.o"]);
        fs::write(root.join(".gitignore"), "*.o\n").unwrap();
        git(root, &["add", ".gitignore"]);
        git(root, &["commit", "-qm", "ignore objects"]);
        // Changed again, by a write of the same length.
        fs::write(root.join("a.txt"), "a3\n").unwrap();
        let second = run();
        assert_eq!(
            read(root, second.commit, "a.txt").as_deref(),
            Some(&b"a3\n"[..])
        );
        assert_eq!(read(root, second.commit, "junk.o"), None);

        // Unchanged: nothing written, and the same tree.
        let third = run();
        assert!(!third.wrote);
        assert_eq!(third.commit, second.commit);
    }

    /// The script and the library agree byte for byte: run on the same
    /// dirty working copy, both produce the same tree, and the restore
    /// script puts it back. The script needs `git`, which the
    /// devcontainer has. `synced` adds the files an attribute sets to sync
    /// though ignored, which the library finds through the sync rules'
    /// own reading of the repository.
    fn script_and_library_agree(format: &str, synced: bool) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q", &format!("--object-format={format}")]);
        fs::write(root.join("kept.txt"), "kept\n").unwrap();
        fs::write(root.join("gone.txt"), "gone\n").unwrap();
        fs::write(root.join(".gitignore"), "target/\n*.pdf\n").unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-qm", "base"]);
        // Dirty it every way a snapshot has to notice.
        fs::write(root.join("kept.txt"), "changed\n").unwrap();
        fs::remove_file(root.join("gone.txt")).unwrap();
        fs::create_dir_all(root.join("new/deep")).unwrap();
        fs::write(root.join("new/deep/file.rs"), "fn f() {}\n").unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(root.join("target/ignored.o"), "x").unwrap();
        std::os::unix::fs::symlink("kept.txt", root.join("link")).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(root.join("run.sh"), "#!/bin/sh\n").unwrap();
            fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        }

        if synced {
            // Ignored but set to sync (`crate::sync_ignored`), by the
            // root's `.gitattributes` and by a nested one, beside ignored
            // files that are not; and a filter that fails if anything runs
            // it.
            fs::write(
                root.join(".gitattributes"),
                "* text=auto eol=lf\n/target/keep/** taste-sync\n*.bin filter=boom\n*.pdf taste-sync\n",
            )
            .unwrap();
            fs::create_dir_all(root.join("target/keep/deep")).unwrap();
            fs::write(root.join("target/keep/deep/w.bin"), "weights").unwrap();
            // A file with CRLF line endings under `eol=lf`: both snapshots
            // keep its bytes, unconverted. The library converted it once,
            // and the folder's copy then read as a change, sent to the
            // checkout as LF.
            fs::write(
                root.join("target/keep/message.eml"),
                "To: a\r\nSubject: b\r\n\r\nbody\r\n",
            )
            .unwrap();
            // A type's rule over files in folders git has never seen: one
            // with a source file beside it, and one holding nothing but
            // what is ignored — which git's `attr:` pathspec does not
            // enter, since it asks the folder's own attribute first
            // (2026-10-20: a new deck's PDF missing from the tree).
            fs::write(root.join("new/deep/deck.pdf"), "pdf").unwrap();
            fs::create_dir_all(root.join("fresh/out")).unwrap();
            fs::write(root.join("fresh/out/only.pdf"), "pdf").unwrap();
            fs::create_dir_all(root.join("sub/out")).unwrap();
            fs::write(root.join("sub/.gitignore"), "out/\n").unwrap();
            fs::write(root.join("sub/.gitattributes"), "/out/*.txt taste-sync\n").unwrap();
            fs::write(root.join("sub/out/a.txt"), "a").unwrap();
            fs::write(root.join("sub/out/b.o"), "b").unwrap();
            git(root, &["config", "filter.boom.clean", "false"]);
            git(root, &["config", "filter.boom.required", "true"]);
        } else {
            // Conversions the library must not apply either.
            fs::write(root.join(".gitattributes"), "* text=auto eol=lf\n").unwrap();
            fs::write(root.join("crlf.txt"), "one\r\ntwo\r\n").unwrap();
        }
        git(root, &["config", "user.name", "Test"]);
        git(root, &["config", "user.email", "test@example.invalid"]);

        let ws = GitWorkspace::discover(root).unwrap();
        let library = ws.snapshot_worktree("refs/taste/snapshot/lib").unwrap();
        assert!(library.wrote);

        let text = script("refs/taste/snapshot/script").unwrap();
        let empty = empty_tree(root);
        // As the keeper runs it: no attribute of the repository's.
        let env = [("GIT_ATTR_SOURCE", empty.as_str())];
        let out = sh(root, &text, &env);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let scripted = parse_script_output(&String::from_utf8_lossy(&out.stdout)).unwrap();
        assert!(scripted.wrote);

        assert_eq!(
            read(root, scripted.commit, "crlf.txt").is_some(),
            !synced,
            "{format}"
        );
        if !synced {
            assert_eq!(
                read(root, library.commit, "crlf.txt").unwrap(),
                b"one\r\ntwo\r\n",
                "the library keeps the file's bytes, unconverted"
            );
        }
        for (path, there) in [
            ("target/keep/deep/w.bin", synced),
            ("sub/out/a.txt", synced),
            ("new/deep/deck.pdf", synced),
            ("fresh/out/only.pdf", synced),
            ("target/ignored.o", false),
            ("sub/out/b.o", false),
        ] {
            assert_eq!(
                read(root, scripted.commit, path).is_some(),
                there,
                "{path} in the script's snapshot"
            );
        }
        if synced {
            assert_eq!(
                read(root, scripted.commit, "target/keep/message.eml").unwrap(),
                b"To: a\r\nSubject: b\r\n\r\nbody\r\n",
                "kept as its bytes"
            );
        }
        let tree_of = |commit: Oid| git(root, &["rev-parse", &format!("{commit}^{{tree}}")]);
        assert_eq!(
            tree_of(scripted.commit),
            tree_of(library.commit),
            "the script and the library must snapshot the same tree"
        );
        // Both chain on HEAD for the first snapshot...
        let head = git(root, &["rev-parse", "HEAD"]);
        assert_eq!(
            git(root, &["rev-parse", &format!("{}^", scripted.commit)]),
            head
        );
        assert_eq!(
            git(root, &["rev-parse", &format!("{}^", library.commit)]),
            head
        );
        // ...neither touched HEAD or the index...
        assert_eq!(git(root, &["rev-parse", "HEAD"]), head);
        assert!(!root.join(".git/taste-snapshot-index").exists());
        assert_eq!(git(root, &["diff", "--cached", "--name-only"]), "");
        // ...and an unchanged working copy writes nothing.
        let again = sh(root, &text, &env);
        let unchanged = parse_script_output(&String::from_utf8_lossy(&again.stdout)).unwrap();
        assert!(!unchanged.wrote);
        assert_eq!(unchanged.commit, scripted.commit);

        // The restore script puts that snapshot back as uncommitted work,
        // on a clean checkout of the same base — and refuses a dirty one.
        let other = tempfile::tempdir().unwrap();
        let other_root = other.path();
        git(
            root,
            &[
                "clone",
                "-q",
                &root.display().to_string(),
                &other_root.display().to_string(),
            ],
        );
        // The snapshot ref travels like any ref.
        git(
            other_root,
            &[
                "fetch",
                "-q",
                &root.display().to_string(),
                "refs/taste/snapshot/script:refs/taste/snapshot/script",
            ],
        );
        let restore = restore_script("refs/taste/snapshot/script", true).unwrap();
        let out = sh(other_root, &restore, &[]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read_to_string(other_root.join("kept.txt")).unwrap(),
            "changed\n"
        );
        assert!(
            !other_root.join("gone.txt").exists(),
            "the deletion came back"
        );
        assert!(other_root.join("new/deep/file.rs").exists());
        assert!(
            !other_root.join("target/ignored.o").exists(),
            "ignored files were never in it"
        );
        // HEAD did not move: the restored work is uncommitted.
        assert_eq!(git(other_root, &["rev-parse", "HEAD"]), head);
        assert_ne!(git(other_root, &["status", "--porcelain"]), "");
        // Now dirty, a second only-if-clean restore is refused.
        let refused = sh(other_root, &restore, &[]);
        assert_eq!(refused.status.code(), Some(4));
        assert!(restore_script("refs/heads/x", true).is_err());

        assert!(script("refs/heads/main").is_err(), "not a snapshot ref");
        assert!(script("refs/taste/snapshot/x'; rm -rf /").is_err());
        assert!(parse_script_output("").is_err());
        assert!(parse_script_output("not-an-oid wrote").is_err());
    }

    #[test]
    fn the_script_snapshots_exactly_what_the_library_does() {
        for format in FORMATS {
            script_and_library_agree(format, false);
        }
    }

    /// With the synced files too, which are found through the sync rules'
    /// own reading of the repository.
    #[test]
    fn the_script_and_the_library_agree_on_synced_files_too() {
        for format in FORMATS {
            script_and_library_agree(format, true);
        }
    }

    /// The definition is `git status`: modifications and new files in,
    /// ignored files out, and the whole checkout present rather than a diff.
    #[test]
    fn a_snapshot_is_what_git_status_shows() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            fs::write(dir.path().join(".gitignore"), "ignored/\n*.log\n").unwrap();
            fs::write(dir.path().join("tracked.txt"), "modified\n").unwrap();
            fs::write(dir.path().join("untracked.txt"), "new\n").unwrap();
            fs::create_dir(dir.path().join("ignored")).unwrap();
            fs::write(dir.path().join("ignored/secret.txt"), "no\n").unwrap();
            fs::write(dir.path().join("noisy.log"), "no\n").unwrap();
            fs::create_dir(dir.path().join("nested")).unwrap();
            fs::write(dir.path().join("nested/deep.txt"), "deep\n").unwrap();

            let snap = ws.snapshot_worktree(REF).unwrap();
            assert!(snap.wrote);
            assert_eq!(snap.commit.is_sha256(), format == "sha256");
            assert_eq!(
                listing(dir.path(), snap.commit),
                vec![
                    ".gitignore",
                    "README.md",
                    "nested/deep.txt",
                    "tracked.txt",
                    "untracked.txt"
                ],
                "ignored paths must not appear, and the tree is the whole checkout ({format})"
            );
            assert_eq!(
                content(dir.path(), snap.commit, "tracked.txt"),
                "modified\n"
            );
        }
    }

    /// Deletions are part of what status shows, so they are part of the
    /// snapshot: a restore has to be able to not-have a file.
    #[test]
    fn a_deleted_file_is_absent_from_the_snapshot() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            fs::remove_file(dir.path().join("tracked.txt")).unwrap();
            let snap = ws.snapshot_worktree(REF).unwrap();
            assert_eq!(
                listing(dir.path(), snap.commit),
                vec!["README.md"],
                "the file was deleted"
            );
        }
    }

    /// Nothing is staged, nothing moves, and the user's own view is
    /// untouched — a snapshot of the checkout someone is typing in has to be
    /// invisible to them.
    #[test]
    fn snapshotting_touches_neither_head_nor_the_index_nor_the_worktree() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            fs::write(dir.path().join("tracked.txt"), "modified\n").unwrap();
            fs::write(dir.path().join("untracked.txt"), "new\n").unwrap();

            let head_before = ws.read_ref("HEAD").unwrap();
            let status_before = git(dir.path(), &["status", "--porcelain"]);
            let index_before = fs::read(dir.path().join(".git/index")).unwrap();

            ws.snapshot_worktree(REF).unwrap();

            assert_eq!(ws.read_ref("HEAD").unwrap(), head_before, "HEAD moved");
            assert_eq!(
                git(dir.path(), &["status", "--porcelain"]),
                status_before,
                "the snapshot staged something"
            );
            assert_eq!(
                fs::read(dir.path().join(".git/index")).unwrap(),
                index_before,
                "the user's index was written"
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("tracked.txt")).unwrap(),
                "modified\n",
                "the working tree was rewritten"
            );
            let leftovers: Vec<String> = fs::read_dir(dir.path().join(".git"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                .filter(|n| n.starts_with("taste-index"))
                .collect();
            assert!(leftovers.is_empty(), "{leftovers:?}");
        }
    }

    /// An unchanged working copy writes nothing, and says so. Callers
    /// snapshot on a timer and on a preemption signal; neither should mint
    /// commits for work that did not happen.
    #[test]
    fn an_unchanged_working_copy_writes_no_second_commit() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            fs::write(dir.path().join("untracked.txt"), "new\n").unwrap();

            let first = ws.snapshot_worktree(REF).unwrap();
            assert!(first.wrote);
            let again = ws.snapshot_worktree(REF).unwrap();
            assert!(
                !again.wrote,
                "an identical working copy was committed twice"
            );
            assert_eq!(again.commit, first.commit);

            // A real change does write, on HEAD rather than on the first: the
            // snapshot it replaces is left unreachable, for git to prune.
            fs::write(dir.path().join("untracked.txt"), "changed\n").unwrap();
            let third = ws.snapshot_worktree(REF).unwrap();
            assert!(third.wrote);
            assert_ne!(third.commit, first.commit);
            assert_eq!(
                git(
                    dir.path(),
                    &["rev-list", "--parents", "-n1", third.commit.as_str()]
                ),
                format!("{} {}", third.commit, ws.read_ref("HEAD").unwrap().unwrap())
            );
        }
    }

    /// The first snapshot is rooted in the branch it came from, and says
    /// which commit it was taken against.
    #[test]
    fn the_first_snapshot_parents_itself_on_head() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            fs::write(dir.path().join("untracked.txt"), "new\n").unwrap();
            let head = ws.read_ref("HEAD").unwrap().unwrap();

            let snap = ws.snapshot_worktree(REF).unwrap();
            assert_eq!(
                git(dir.path(), &["rev-parse", &format!("{}^", snap.commit)]),
                head.as_str()
            );
            let message = git(
                dir.path(),
                &["log", "-1", "--format=%B", snap.commit.as_str()],
            );
            assert!(
                message.contains(&head.to_string()),
                "the message names the commit the working copy sat on"
            );
            // The author is the repository's own.
            assert_eq!(
                git(
                    dir.path(),
                    &["log", "-1", "--format=%an", snap.commit.as_str()]
                ),
                "Test"
            );
        }
    }

    /// A branch with no commit yet is snapshotted against nothing, and says so.
    #[test]
    fn an_unborn_branch_is_snapshotted_against_nothing() {
        for format in FORMATS {
            let dir = tempfile::tempdir().unwrap();
            git(
                dir.path(),
                &["init", "-q", &format!("--object-format={format}")],
            );
            fs::write(dir.path().join("first.txt"), "first\n").unwrap();
            let ws = GitWorkspace::discover(dir.path()).unwrap();
            let snap = ws.snapshot_worktree(REF).unwrap();
            assert_eq!(listing(dir.path(), snap.commit), vec!["first.txt"]);
            assert_eq!(
                git(
                    dir.path(),
                    &["log", "-1", "--format=%B", snap.commit.as_str()]
                ),
                UNBORN_SNAPSHOT
            );
            assert_eq!(
                git(
                    dir.path(),
                    &["log", "-1", "--format=%an <%ae>", snap.commit.as_str()]
                ),
                "nobody <nobody@localhost>",
                "no project author, so nobody"
            );
            assert!(!ws.snapshot_worktree(REF).unwrap().wrote);
        }
    }

    /// A committed file the working copy made a directory: the snapshot
    /// holds the directory's files and not the file.
    #[test]
    fn a_file_made_a_directory_is_snapshotted() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            fs::remove_file(dir.path().join("tracked.txt")).unwrap();
            fs::create_dir_all(dir.path().join("tracked.txt")).unwrap();
            fs::write(dir.path().join("tracked.txt/inside"), "now a directory\n").unwrap();
            let tree = ws.worktree_tree().unwrap();
            assert_eq!(
                git(
                    dir.path(),
                    &["cat-file", "blob", &format!("{tree}:tracked.txt/inside")]
                ),
                "now a directory"
            );
            assert_eq!(
                git(
                    dir.path(),
                    &["cat-file", "-t", &format!("{tree}:tracked.txt")]
                ),
                "tree"
            );
        }
    }

    /// A committed directory the working copy made a file, and a committed
    /// file it made an empty directory: the file is in the first
    /// snapshot, and the second holds nothing at that path.
    #[test]
    fn a_directory_made_a_file_and_a_file_made_an_empty_directory_are_snapshotted() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            fs::create_dir_all(dir.path().join("d")).unwrap();
            fs::write(dir.path().join("d/x"), "x\n").unwrap();
            fs::write(dir.path().join("d/y"), "y\n").unwrap();
            git(dir.path(), &["add", "d"]);
            git(dir.path(), &["commit", "-qm", "d"]);
            fs::remove_dir_all(dir.path().join("d")).unwrap();
            fs::write(dir.path().join("d"), "now a file\n").unwrap();
            fs::remove_file(dir.path().join("tracked.txt")).unwrap();
            fs::create_dir(dir.path().join("tracked.txt")).unwrap();

            let tree = ws.worktree_tree().unwrap();
            assert_eq!(
                git(dir.path(), &["cat-file", "blob", &format!("{tree}:d")]),
                "now a file"
            );
            let listed = git(dir.path(), &["ls-tree", "-r", "--name-only", tree.as_str()]);
            assert_eq!(listed.lines().collect::<Vec<_>>(), vec!["README.md", "d"]);
        }
    }

    /// A restore whose snapshot has a file where the working tree has a
    /// folder takes the folder's tracked files away and writes the file;
    /// a folder that still holds an ignored file is refused instead, and
    /// the ignored file is where it was, because a restore never deletes
    /// what a snapshot could not have held.
    #[test]
    fn a_folder_gives_way_to_a_restored_file_only_when_nothing_ignored_is_in_it() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            fs::write(dir.path().join("d"), "a file\n").unwrap();
            ws.snapshot_worktree(REF).unwrap();
            fs::remove_file(dir.path().join("d")).unwrap();
            fs::create_dir(dir.path().join("d")).unwrap();
            fs::write(dir.path().join("d/x"), "x\n").unwrap();
            git(dir.path(), &["add", "d"]);
            git(dir.path(), &["commit", "-qm", "d is a folder"]);

            ws.restore_snapshot(REF, RestoreMode::Overwrite).unwrap();
            assert_eq!(
                fs::read_to_string(dir.path().join("d")).unwrap(),
                "a file\n"
            );

            fs::remove_file(dir.path().join("d")).unwrap();
            git(dir.path(), &["checkout", "--", "d"]);
            fs::write(dir.path().join(".gitignore"), "*.log\n").unwrap();
            fs::write(dir.path().join("d/build.log"), "kept\n").unwrap();
            let refused = ws.restore_snapshot(REF, RestoreMode::Overwrite);
            assert!(refused.is_err(), "{format}: a folder with an ignored file");
            assert_eq!(
                fs::read_to_string(dir.path().join("d/build.log")).unwrap(),
                "kept\n"
            );
        }
    }

    /// The executable bit is the only permission git keeps, and a restored
    /// checkout whose scripts lost it does not run.
    #[test]
    fn the_executable_bit_survives() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            let script = dir.path().join("run.sh");
            fs::write(&script, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

            let snap = ws.snapshot_worktree(REF).unwrap();
            let entry = git(dir.path(), &["ls-tree", snap.commit.as_str(), "run.sh"]);
            assert!(entry.starts_with("100755 blob"), "{entry}");
        }
    }

    /// A symlink is recorded, never followed: a repository can link
    /// anywhere, and following one would pull a file from outside the
    /// checkout into a snapshot that then travels off the machine.
    #[test]
    fn a_symlink_is_recorded_rather_than_followed() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            let outside = dir.path().join("outside-the-checkout.txt");
            fs::write(&outside, "host secret\n").unwrap();
            std::os::unix::fs::symlink(&outside, dir.path().join("link")).unwrap();

            let snap = ws.snapshot_worktree(REF).unwrap();
            let entry = git(dir.path(), &["ls-tree", snap.commit.as_str(), "link"]);
            assert!(entry.starts_with("120000 blob"), "{entry}");
            assert_eq!(
                content(dir.path(), snap.commit, "link"),
                outside.display().to_string(),
                "the link's target is the content, not the file it points at"
            );
        }
    }

    /// A name with a newline and a quote in it is one path, snapshotted.
    #[test]
    fn an_awkward_name_is_one_path() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            let name = "two\nlines \"quoted\".txt";
            fs::write(dir.path().join(name), "odd\n").unwrap();
            let snap = ws.snapshot_worktree(REF).unwrap();
            assert_eq!(
                read(dir.path(), snap.commit, name).as_deref(),
                Some(&b"odd\n"[..])
            );
        }
    }

    /// The ref rules are the ref rules: a snapshot goes through the same
    /// gate every `refs/taste/*` write does.
    #[test]
    fn a_snapshot_will_not_write_a_branch_or_a_bad_name() {
        for format in FORMATS {
            let (_dir, ws) = temp_repo(format);
            for name in ["taste/snapshot/env-1", "refs/taste/bad name", "HEAD"] {
                assert!(
                    ws.snapshot_worktree(name).is_err(),
                    "{name} should be refused"
                );
            }
            assert!(
                ws.snapshot_worktree("refs/heads/main").is_err(),
                "the checked-out branch is not a snapshot target"
            );
        }
    }

    /// The point of the whole mechanism: uncommitted work goes away and
    /// comes back as uncommitted work.
    #[test]
    fn a_restore_brings_back_the_working_copy_as_uncommitted() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            fs::write(dir.path().join(".gitignore"), "ignored/\n").unwrap();
            fs::write(dir.path().join("tracked.txt"), "half-finished\n").unwrap();
            fs::write(dir.path().join("untracked.txt"), "new thought\n").unwrap();
            fs::create_dir(dir.path().join("ignored")).unwrap();
            fs::write(dir.path().join("ignored/build.o"), "artifact\n").unwrap();
            let before = git(dir.path(), &["status", "--porcelain"]);
            let head = ws.read_ref("HEAD").unwrap();

            ws.snapshot_worktree(REF).unwrap();

            // The machine goes away: the checkout comes back from the branch
            // alone, with none of the work in it.
            fs::write(dir.path().join("tracked.txt"), "one\n").unwrap();
            fs::remove_file(dir.path().join("untracked.txt")).unwrap();
            fs::remove_file(dir.path().join(".gitignore")).unwrap();

            let restored = ws
                .restore_snapshot(REF, RestoreMode::Overwrite)
                .expect("restoring onto a checkout with its own changes was asked for");

            assert_eq!(
                fs::read_to_string(dir.path().join("tracked.txt")).unwrap(),
                "half-finished\n",
                "the modification came back"
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("untracked.txt")).unwrap(),
                "new thought\n",
                "the untracked file came back"
            );
            // And it is uncommitted, not staged and not committed: the same
            // status the user had before their machine went away.
            assert_eq!(git(dir.path(), &["status", "--porcelain"]), before);
            assert!(restored.uncommitted >= 2, "{restored:?}");
            assert_eq!(ws.read_ref("HEAD").unwrap(), head, "HEAD did not move");
        }
    }

    /// A restore carries what a snapshot holds that a plain checkout would
    /// not: a script's executable bit, a link, and a file whose name an
    /// `export-ignore` would have dropped from an archive.
    #[test]
    fn a_restore_keeps_modes_links_and_export_ignored_files() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            fs::write(
                dir.path().join(".gitattributes"),
                "skipped.txt export-ignore\n",
            )
            .unwrap();
            fs::write(dir.path().join("skipped.txt"), "kept\n").unwrap();
            fs::write(dir.path().join("run.sh"), "#!/bin/sh\n").unwrap();
            fs::set_permissions(dir.path().join("run.sh"), fs::Permissions::from_mode(0o755))
                .unwrap();
            std::os::unix::fs::symlink("tracked.txt", dir.path().join("link")).unwrap();
            ws.snapshot_worktree(REF).unwrap();
            for gone in [".gitattributes", "skipped.txt", "run.sh", "link"] {
                let _ = fs::remove_file(dir.path().join(gone));
            }
            ws.restore_snapshot(REF, RestoreMode::OnlyIfClean).unwrap();
            assert_eq!(
                fs::read_to_string(dir.path().join("skipped.txt")).unwrap(),
                "kept\n"
            );
            assert_eq!(
                fs::metadata(dir.path().join("run.sh"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o111,
                0o111
            );
            assert_eq!(
                fs::read_link(dir.path().join("link")).unwrap(),
                Path::new("tracked.txt")
            );
        }
    }

    /// A deletion is part of the working copy, so restoring one means the
    /// file is absent afterwards.
    #[test]
    fn a_restore_reproduces_a_deletion() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            fs::remove_file(dir.path().join("tracked.txt")).unwrap();
            ws.snapshot_worktree(REF).unwrap();
            // The file is back, the way a fresh checkout would have it.
            fs::write(dir.path().join("tracked.txt"), "one\n").unwrap();

            ws.restore_snapshot(REF, RestoreMode::Overwrite).unwrap();
            assert!(
                !dir.path().join("tracked.txt").exists(),
                "the snapshot did not have this file"
            );
        }
    }

    /// Ignored files are nobody's business here. A snapshot never held
    /// them, so a restore must not read their absence as a deletion.
    #[test]
    fn a_restore_leaves_ignored_files_alone() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            fs::write(dir.path().join(".gitignore"), "ignored/\n").unwrap();
            ws.snapshot_worktree(REF).unwrap();
            fs::create_dir(dir.path().join("ignored")).unwrap();
            fs::write(dir.path().join("ignored/build.o"), "expensive\n").unwrap();

            ws.restore_snapshot(REF, RestoreMode::Overwrite).unwrap();
            assert_eq!(
                fs::read_to_string(dir.path().join("ignored/build.o")).unwrap(),
                "expensive\n",
                "a restore deleted a build artifact it was never carrying"
            );
        }
    }

    /// The default refuses rather than overwriting work it was not told
    /// about.
    #[test]
    fn a_restore_refuses_a_working_tree_with_its_own_changes() {
        for format in FORMATS {
            let (dir, ws) = temp_repo(format);
            fs::write(dir.path().join("untracked.txt"), "snapshotted\n").unwrap();
            ws.snapshot_worktree(REF).unwrap();
            fs::write(dir.path().join("mine.txt"), "not in the snapshot\n").unwrap();

            let refused = ws.restore_snapshot(REF, RestoreMode::OnlyIfClean);
            assert!(refused.is_err(), "it overwrote a dirty working tree");
            assert_eq!(
                fs::read_to_string(dir.path().join("mine.txt")).unwrap(),
                "not in the snapshot\n"
            );
            // And with nothing to restore, the same refusal in words.
            assert!(ws
                .restore_snapshot("refs/taste/snapshot/none", RestoreMode::Overwrite)
                .is_err());
        }
    }

    #[test]
    fn restoring_a_ref_that_has_no_snapshot_says_so() {
        for format in FORMATS {
            let (_dir, ws) = temp_repo(format);
            let missing = ws.restore_snapshot(REF, RestoreMode::OnlyIfClean);
            assert!(missing.is_err());
            assert!(
                format!("{:#}", missing.unwrap_err()).contains("no snapshot"),
                "the reason should name the absence"
            );
        }
    }

    #[test]
    fn the_ref_name_is_per_environment() {
        assert_eq!(snapshot_ref("i-0001"), "refs/taste/snapshot/i-0001");
    }
}
