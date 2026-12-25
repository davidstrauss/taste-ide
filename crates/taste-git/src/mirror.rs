//! The user's folder as a mirror of the working copy of record.
//!
//! The primary environment's checkout lives in a VM, and the folder the
//! user opened is its peer. Until 2026-09-23 the folder only ever moved by
//! fast-forward — its own branch, when it was clean — so opening the IDE,
//! editing a file, and closing it left the folder exactly as it was unless
//! a commit happened in between (David: "I should be able to just open up
//! Taste, edit and save some files, and close it"; "I specifically want my
//! local checkout to switch branches with Personal and get working copy
//! changes (other than what's ignored) from the VM, too").
//!
//! So the folder follows the checkout, whole: its HEAD onto the checkout's
//! branch at the checkout's commit, its index to that commit's tree when
//! HEAD moves, and its working tree to the checkout's — observed as a
//! snapshot (`crate::snapshot`), which is `git status`'s definition of the
//! working copy, so what `.gitignore` excludes is never written and never
//! removed.
//!
//! **Both ways, and never over anyone's own edits.** This is Unison's
//! design (docs/SYNC.md): an archive of what the two last agreed on
//! ([`MIRROR_REF`]), each side's changes measured from it, and every path
//! decided by `crate::plan` — a change on one side goes to the other, the
//! same change on both is agreement, and different changes on both are a
//! conflict, written on neither side until the user answers (David: "If
//! there isn't a conflict, I want the sync to be two-way"; "Stop and
//! ask"). Both directions go in one pass. Every write lands only while
//! its side still holds what the pass observed there, checked at the last
//! moment before the rename, so a save made during a pass is kept and
//! decided by the next; and the archive records, per path, only what
//! landed, so a pass stopped anywhere loses nothing.
//!
//! **Only a snapshot of the tip it is on.** A snapshot names the HEAD it
//! was taken against; one taken before the checkout switched branch or
//! committed describes a working copy that no longer exists, and is
//! [`Mirror::Stale`]: nothing is written until a fresh one arrives. A
//! snapshot whose tree IS the tip's (a clean checkout just after a commit,
//! which writes no new snapshot) is current whatever it names.
//!
//! **What it must guarantee** — safety, propagation, convergence, and the
//! rest, under every interleaving of edits on both sides — is
//! docs/SYNC.md, which this module is measured against.
//!
//! **Through the host's `git`, in either object format.** Every question
//! the mirror asks of the folder's repository, and every object it writes
//! there, goes through `crate::cli` — the user's own `git`, constrained
//! as every command the IDE runs on this host is — so a folder in SHA-256
//! mirrors as a SHA-1 one does (docs/spikes/git-cli.md, batch 5). Where a
//! pass once asked libgit2 a question per path, it asks `git` once for the
//! lot: a tree's entries in one `ls-tree`, what changed in one `diff-tree`
//! per side, what the folder ignores in one `check-ignore`, and the blobs
//! it writes through one `cat-file --batch` kept open for the pass
//! ([`Objects`]). Trees are built in a scratch index of the mirror's own
//! (`GIT_INDEX_FILE`), never the user's.

use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use crate::Oid;
use anyhow::{bail, Context, Result};

use crate::cli;
use crate::GitWorkspace;

/// A tree entry's mode, as `ls-tree` and `diff-tree` print it in octal: a
/// file, an executable one, a link, and a submodule's pointer.
const MODE_EXECUTABLE: i32 = 0o100755;
const MODE_LINK: i32 = 0o120000;
const MODE_POINTER: i32 = 0o160000;

/// The rules a pass decides scope by: the folder's sync lines, and the
/// checkout's, with what the checkout ignores, read from its snapshot.
struct ScopeRules {
    folder: crate::sync_ignored::Rules,
    theirs: crate::sync_ignored::Rules,
    theirs_ignore: crate::sync_ignored::Ignores,
}

/// What the last pass in this process decided by, kept for the next: the
/// rules, and the trees they were read from. While no `.gitignore` or
/// `.gitattributes` has changed in either tree since, the folder's
/// `info/` files are as they were, and the archive is the one that pass
/// recorded, the next pass decides only the paths that changed
/// ([`GitWorkspace::changed_entries`]). That is exact: every path the
/// archive holds was in scope when recorded, under these same rules, so
/// the full pass would neither write nor let go of any path all three hold
/// alike, and a write cannot meet such a path as file against directory,
/// since neither side's tree can hold both. Anything else — the first pass
/// in this process, a rule changed, an archive another process recorded —
/// reads the rules afresh and decides every path, as every pass did before
/// (docs/SYNC.md → "The design as built"). What scope the user's global
/// excludes file adds is not watched: a path it newly ignores that both
/// sides hold unchanged stays in the archive until either side changes it,
/// which comes to the same writes.
struct RulesSeen {
    archive: Oid,
    folder_tree: Oid,
    target: Oid,
    extra: Vec<u8>,
    rules: ScopeRules,
}

impl RulesSeen {
    /// Whether the rules kept still hold for a pass over these trees.
    fn holds(
        &self,
        git: &GitWorkspace,
        archive: Oid,
        folder_tree: Oid,
        target: Oid,
        extra: &[u8],
    ) -> bool {
        let untouched = |from: Oid, to: Oid| -> bool {
            from == to || git.rule_files_untouched(from, to).unwrap_or(false)
        };
        self.archive == archive
            && self.extra == extra
            && untouched(self.folder_tree, folder_tree)
            && untouched(self.target, target)
    }
}

/// The rules each working copy's last pass decided by, by its root.
static RULES_SEEN: std::sync::LazyLock<
    tracing_mutex::stdsync::Mutex<std::collections::HashMap<PathBuf, RulesSeen>>,
> = std::sync::LazyLock::new(Default::default);

/// The rules `root`'s last pass kept, taken: a pass that fails partway
/// leaves none, and the next reads them afresh.
fn take_rules_seen(root: &Path) -> Option<RulesSeen> {
    RULES_SEEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(root)
}

fn keep_rules_seen(root: &Path, seen: RulesSeen) {
    RULES_SEEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(root.to_path_buf(), seen);
}

/// What the mirror last wrote into the folder: a commit whose tree is the
/// folder's working copy as the mirror left it.
pub const MIRROR_REF: &str = "refs/taste/mirror/primary";

/// Where an earlier version kept what the folder had sent since the two
/// last agreed, as a second archive beside [`MIRROR_REF`]; the archive is
/// one ref, recorded per path, since 2026-10-12 (docs/SYNC.md → "The
/// design as built"), and a stale one is deleted when found.
const RETIRED_SENT_REF: &str = "refs/taste/mirror/sent";

pub use crate::plan::{Resolve, Side};

/// A path's entry in a working copy, as a tree holds it: its blob and its
/// mode.
pub type Entry = (Oid, i32);

/// A working copy's entries, path by path.
pub(crate) type Entries = std::collections::BTreeMap<PathBuf, Entry>;

/// One of the folder's writes for the checkout: the entry, with its bytes,
/// and what the checkout must still hold at its path for it to land
/// (docs/SYNC.md, P1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Send {
    pub change: Change,
    pub expect: Option<Entry>,
}

/// What carries a pass's writes into the checkout, wherever it is.
pub trait CheckoutWriter {
    /// Land each of `sends` whose path the checkout still holds as its
    /// `expect`, checked at the write, and say which landed, in order. The
    /// directories a removal empties go too (P11). A write that did not
    /// land is not an error: its side changed, and the next pass decides
    /// it again.
    fn apply(&self, sends: &[Send]) -> Result<Vec<bool>>;
}

/// How the mirror's baseline commit names the branch the folder was on
/// when it was recorded.
const RECORDED_ON: &str = "taste mirror on ";

/// How the mirror's baseline commit names the commit that branch was at.
const RECORDED_TIP: &str = "Tip: ";

/// How the archive names the snapshot the pass that recorded it observed
/// the checkout through, and says that pass wrote into the checkout.
const RECORDED_SNAPSHOT: &str = "Snapshot: ";
const RECORDED_WROTE: &str = "Wrote the checkout.";

/// What a side's HEAD names, which is where it stands. Whatever commit-ish
/// is checked out — a branch, a tag, a remote branch, `HEAD~2`, a hash —
/// HEAD ends up holding one of two things: a branch, or the commit the
/// commit-ish resolved to, detached. The folder and Personal follow each
/// other by that alone, as `git checkout <commit-ish>` does: onto the
/// branch when it is one, detached at the commit otherwise (David,
/// 2026-10-04: "detached heads should still work"; "something more
/// generic like git's 'commit-ish' concept").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Head {
    Branch(String),
    Commit(Oid),
}

impl Head {
    /// What HEAD's own file says, read as git reads it: `ref:
    /// refs/heads/<branch>`, or a commit id.
    pub fn parse(head_file: &str) -> Option<Self> {
        let text = head_file.trim();
        match text.strip_prefix("ref: ") {
            Some(target) => target
                .strip_prefix("refs/heads/")
                .map(|b| Head::Branch(b.to_string())),
            None => Oid::parse(text).ok().map(Head::Commit),
        }
    }

    /// The commit-ish that puts the other side here: the branch's name, or
    /// the commit's id.
    pub fn commitish(&self) -> String {
        match self {
            Head::Branch(name) => name.clone(),
            Head::Commit(oid) => oid.to_string(),
        }
    }

    /// How it reads in a sentence: the branch's name, or "the commit
    /// 1a2b3c4".
    pub fn describe(&self) -> String {
        match self {
            Head::Branch(name) => name.clone(),
            Head::Commit(oid) => {
                let id = oid.to_string();
                format!("the commit {}", &id[..7.min(id.len())])
            }
        }
    }
}

/// How the mirror's baseline records a detached HEAD in place of a branch.
const DETACHED: &str = "HEAD";

/// What a mirror pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mirror {
    /// The pass ran: every path decided, every write that could land
    /// landed, the archive recorded per path.
    Done(Pass),
    /// The snapshot is of another commit than the branch's tip: wait for a
    /// fresh one.
    Stale,
    /// The folder is in the middle of something of git's or the user's own
    /// — a merge, a rebase, a branch the user switched to here — or its
    /// disk cannot take what the pass would write. Nothing was written or
    /// sent; `reason` says what to do.
    Paused { reason: String },
}

/// What a pass that ran did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pass {
    /// The checkout's changes written into the folder.
    pub received: usize,
    /// The folder's changes written into the checkout.
    pub sent: usize,
    /// Writes not made, because their side changed the path after the
    /// pass observed it: the next pass decides those again.
    pub missed: usize,
    /// The first few of those, for the log line that says why a pass went
    /// again.
    pub missed_paths: Vec<PathBuf>,
    /// Paths both sides changed, differently, since they last agreed:
    /// written on neither, until the user answers.
    pub conflicts: Vec<PathBuf>,
    /// The folder was switched onto the checkout's branch.
    pub switched: bool,
    /// A `.gitignore` or `.gitattributes` was written, either way: what is
    /// in scope has changed on the side that took it, and an ignored file
    /// its new line syncs is in that side's tree only from its next look.
    /// A file the user made in the folder, ignored, once waited two passes
    /// for an attribute the agent added in Personal — a minute and a half
    /// on a large project, which the agent took for never (2026-12-13).
    pub rules_moved: bool,
}

/// One path's new state in the folder, for the checkout to take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: PathBuf,
    /// The file's bytes, and whether it is executable; `None` when the
    /// folder deleted it. (A link is carried as its target's bytes with
    /// `link` set.)
    pub content: Option<Vec<u8>>,
    pub executable: bool,
    pub link: bool,
}

/// Where the mirror once kept paths it held back after a `.gitignore`
/// change; removed when found (`mirror_at`), since nothing is held now.
const RETIRED_HELD_FILE: &str = "taste-mirror-held";

/// The commit a snapshot names in its message ("taste snapshot against
/// <oid>"), if it names one.
fn snapshot_base(message: &str) -> Option<Oid> {
    let rest = message.trim().strip_prefix("taste snapshot against ")?;
    Oid::parse(rest.split_whitespace().next()?).ok()
}

/// A directory with no file or link anywhere under it: nothing, to git and
/// so to a snapshot and the plan. One left behind where the other side's
/// file of that name was to go missed that write on every pass (the sync's
/// simulation, 2026-10-12).
fn holds_nothing(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut entries| {
        entries.all(|e| {
            e.is_ok_and(|e| e.file_type().is_ok_and(|t| t.is_dir()) && holds_nothing(&e.path()))
        })
    })
}

/// The empty directories at and under `dir`, deepest first. One that is not
/// empty by the time it is reached — a file just written into it — stays.
fn remove_empty_dirs(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                remove_empty_dirs(&e.path());
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
}

/// A commit as the mirror reads one: its tree and its message, which is
/// where the archive keeps what it records beside the tree.
#[derive(Debug, Clone)]
struct Commit {
    tree: Oid,
    message: String,
}

impl Commit {
    /// A commit object's bytes, as `cat-file` gives them: the headers, a
    /// blank line, and the message exactly as it was written.
    fn parse(raw: &[u8]) -> Result<Self> {
        let text = String::from_utf8_lossy(raw);
        let (headers, message) = text.split_once("\n\n").unwrap_or((&text, ""));
        let tree = headers
            .lines()
            .find_map(|line| line.strip_prefix("tree "))
            .context("a commit with no tree")?;
        Ok(Self {
            tree: Oid::parse(tree)?,
            message: message.to_string(),
        })
    }
}

/// Where a repository's HEAD is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Standing {
    /// The branch it is on, with a commit or without; "HEAD" when it is
    /// detached.
    pub shown: Option<String>,
    /// That branch, when it has no commit yet.
    pub unborn: Option<String>,
    /// The branch, or the commit HEAD is detached at; `None` on a branch
    /// with no commit yet.
    pub head: Option<Head>,
}

/// Where the folder's HEAD stands: the branch it names, in full, when it
/// names one, and the commit it resolves to, when it resolves — a branch
/// with no commit yet has the first and not the second, a detached HEAD
/// the second and not the first.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HeadNow {
    branch: Option<String>,
    commit: Option<Oid>,
}

/// What a failed git command said, for an error: its last line on
/// standard error.
fn said(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("git failed")
        .trim()
        .to_string()
}

/// `args`, with `input` on standard input, written from a thread of its
/// own while the output is read: a question as long as a tree's paths,
/// whose answer is as long, cannot meet git's on a full pipe the way a
/// write-everything-then-read does. What git exited with is the caller's
/// to judge, since some commands answer with it (`check-ignore`).
pub(crate) fn feed(git: &cli::Git, args: &[&str], input: Vec<u8>) -> Result<std::process::Output> {
    let mut command = git.command(args);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().context("running git")?;
    let mut stdin = child.stdin.take().context("git's standard input")?;
    // A write that fails is git having stopped reading, which its exit
    // says better than the broken pipe does.
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let output = child.wait_with_output().context("waiting for git")?;
    let _ = writer.join();
    Ok(output)
}

/// [`feed`], refusing anything but success.
pub(crate) fn fed(git: &cli::Git, args: &[&str], input: Vec<u8>) -> Result<Vec<u8>> {
    let output = feed(git, args, input)?;
    if !output.status.success() {
        bail!("git {}: {}", args.first().unwrap_or(&""), said(&output));
    }
    Ok(output.stdout)
}

/// The objects `ids` name, in order, read through one `cat-file --batch`:
/// each blob's bytes, or `None` for one the repository does not have.
pub(crate) fn read_blobs(git: &cli::Git, ids: &[Oid]) -> Result<Vec<Option<Vec<u8>>>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut input = Vec::new();
    for id in ids {
        input.extend_from_slice(id.as_str().as_bytes());
        input.push(b'\n');
    }
    let out = fed(git, &["cat-file", "--batch"], input)?;
    let mut reader = BufReader::new(out.as_slice());
    ids.iter()
        .map(|_| read_batch_object(&mut reader).context("reading cat-file's answer"))
        .map(|object| object.map(|o| o.and_then(|(kind, bytes)| (kind == "blob").then_some(bytes))))
        .collect()
}

/// One object of `cat-file --batch`'s output: its header line, then — for
/// one the repository has — that many bytes and a newline. Its type and
/// bytes, or `None` for a name that names nothing here.
fn read_batch_object(reader: &mut impl BufRead) -> std::io::Result<Option<(String, Vec<u8>)>> {
    let mut header = String::new();
    if reader.read_line(&mut header)? == 0 {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    let header = header.trim_end();
    if header.ends_with(" missing") || header.ends_with(" ambiguous") {
        return Ok(None);
    }
    let mut words = header.split(' ');
    let (_, kind, size) = (words.next(), words.next(), words.next());
    let (Some(kind), Some(size)) = (kind, size.and_then(|s| s.parse::<usize>().ok())) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("cat-file said {header:?}"),
        ));
    };
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes)?;
    let mut newline = [0u8];
    reader.read_exact(&mut newline)?;
    Ok(Some((kind.to_string(), bytes)))
}

/// A git command kept running for a run of questions, asked one at a time
/// on its standard input and each answered before the next is asked — so
/// a pass, or a watcher's stream of events, pays for one process rather
/// than one a question. `GIT_FLUSH` makes git answer each as it comes. A
/// process that fails is let go and the next question starts another; one
/// that is done with is killed, which is safe because every command run
/// this way only reads.
pub(crate) struct Coprocess {
    git: cli::Git,
    args: Vec<String>,
    running: Option<Running>,
}

struct Running {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Coprocess {
    pub(crate) fn new(git: &cli::Git, args: &[&str]) -> Self {
        Self {
            git: git.clone().env("GIT_FLUSH", "1"),
            args: args.iter().map(|a| a.to_string()).collect(),
            running: None,
        }
    }

    /// Write `question`, and read its answer with `answer`.
    pub(crate) fn ask<T>(
        &mut self,
        question: &[u8],
        answer: impl FnOnce(&mut BufReader<ChildStdout>) -> std::io::Result<T>,
    ) -> Result<T> {
        if self.running.is_none() {
            let mut command = self.git.command(&self.args);
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut child = command.spawn().context("running git")?;
            let stdin = child.stdin.take().context("git's standard input")?;
            let stdout = BufReader::new(child.stdout.take().context("git's standard output")?);
            self.running = Some(Running {
                child,
                stdin,
                stdout,
            });
        }
        let running = self.running.as_mut().expect("started above");
        let answered = running
            .stdin
            .write_all(question)
            .and_then(|()| running.stdin.flush())
            .and_then(|()| answer(&mut running.stdout));
        answered.or_else(|e| {
            self.stop();
            Err(e).with_context(|| format!("git {}", self.args.join(" ")))
        })
    }

    /// Let the process go; the next question starts another.
    pub(crate) fn stop(&mut self) {
        if let Some(mut running) = self.running.take() {
            drop(running.stdin);
            let _ = running.child.kill();
            let _ = running.child.wait();
        }
    }
}

impl Drop for Coprocess {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The repository's objects, read through one `cat-file --batch` kept open
/// for a pass: the commits it starts from and every blob it writes.
struct Objects(Coprocess);

impl Objects {
    fn new(git: &cli::Git) -> Self {
        Self(Coprocess::new(git, &["cat-file", "--batch"]))
    }

    /// What `name` names, as its type and bytes; `None` when it names
    /// nothing here.
    fn read(&mut self, name: &str) -> Result<Option<(String, Vec<u8>)>> {
        if name.contains(['\n', '\r']) {
            bail!("{name:?} is not an object name");
        }
        self.0
            .ask(format!("{name}\n").as_bytes(), read_batch_object)
    }

    fn blob(&mut self, id: Oid) -> Result<Vec<u8>> {
        match self.read(id.as_str())? {
            Some((kind, bytes)) if kind == "blob" => Ok(bytes),
            _ => bail!("{id} is not a blob in this repository"),
        }
    }

    fn commit(&mut self, id: Oid) -> Result<Commit> {
        match self.read(id.as_str())? {
            Some((kind, bytes)) if kind == "commit" => Commit::parse(&bytes),
            _ => bail!("{id} is not a commit in this repository"),
        }
    }
}

/// What files on this host hash to as blobs, through one `hash-object`
/// kept open for a pass: the file's own bytes, unfiltered, as the
/// checkout's snapshot takes them.
struct Hasher {
    git: cli::Git,
    files: Coprocess,
}

impl Hasher {
    fn new(git: &cli::Git) -> Self {
        Self {
            git: git.clone(),
            files: Coprocess::new(git, &["hash-object", "--no-filters", "--stdin-paths"]),
        }
    }

    /// The blob the file at `path` (absolute) is now. A path that would
    /// not read back as one line — a newline or a carriage return in it —
    /// goes C-quoted, which `--stdin-paths` takes.
    fn file(&mut self, path: &Path) -> Result<Oid> {
        let bytes = path.as_os_str().as_bytes();
        let mut line = Vec::with_capacity(bytes.len() + 3);
        if bytes.iter().any(|b| matches!(b, b'\n' | b'\r' | b'"')) {
            line.push(b'"');
            for b in bytes {
                match b {
                    b'"' => line.extend_from_slice(b"\\\""),
                    b'\\' => line.extend_from_slice(b"\\\\"),
                    b'\n' => line.extend_from_slice(b"\\n"),
                    b'\r' => line.extend_from_slice(b"\\r"),
                    b => line.push(*b),
                }
            }
            line.push(b'"');
        } else {
            line.extend_from_slice(bytes);
        }
        line.push(b'\n');
        let answer = self.files.ask(&line, |out| {
            let mut text = String::new();
            out.read_line(&mut text)?;
            Ok(text)
        })?;
        Oid::parse(&answer)
    }

    /// The blob `bytes` are: a link's target, which a path would follow.
    fn bytes(&self, bytes: &[u8]) -> Result<Oid> {
        let out = self.git.run_with_input(
            &["hash-object", "-t", "blob", "--no-filters", "--stdin"],
            bytes,
        )?;
        Oid::parse(&String::from_utf8_lossy(&out))
    }
}

/// An index of the mirror's own, in the repository's directory beside the
/// user's and never it, for building a tree; gone when dropped.
struct ScratchIndex(PathBuf);

impl ScratchIndex {
    fn new(git_dir: &Path) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(git_dir.join(format!("taste-mirror-index.{}.{n}", std::process::id())))
    }

    /// The repository's `git`, reading and writing this index.
    fn git(&self, git: &cli::Git) -> cli::Git {
        git.clone().env("GIT_INDEX_FILE", &self.0.to_string_lossy())
    }
}

impl Drop for ScratchIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let mut lock = self.0.clone().into_os_string();
        lock.push(".lock");
        let _ = std::fs::remove_file(lock);
    }
}

/// The records of a `-z` listing, each with its trailing NUL gone.
pub(crate) fn records(out: &[u8]) -> impl Iterator<Item = &[u8]> {
    out.split(|b| *b == 0).filter(|record| !record.is_empty())
}

/// A path as git printed it under `-z`: its bytes.
pub(crate) fn path_of(bytes: &[u8]) -> PathBuf {
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

/// A mode and an object name as a listing prints them, as an entry of a
/// working copy: `None` for no entry (the zero mode) and for anything that
/// is not a file or a link — a submodule's pointer is a commit in another
/// repository, synced as a pair of its own (`taste_devcontainer::peer`).
fn entry_of(mode: &str, id: &str) -> Result<Option<Entry>> {
    let mode = i32::from_str_radix(mode, 8).with_context(|| format!("the mode {mode:?}"))?;
    if mode == 0 || mode == MODE_POINTER || mode & 0o170000 == 0o040000 {
        return Ok(None);
    }
    Ok(Some((Oid::parse(id)?, mode)))
}

impl GitWorkspace {
    /// Make this folder and the checkout each other's mirror, one pass
    /// (docs/SYNC.md): HEAD onto `branch` at `tip`, and each working copy
    /// onto the other's changes since they last agreed, the checkout's
    /// observed as `snapshot`. `resolve` is the user's answer to a
    /// conflict; `checkout` carries the folder's writes over there.
    pub fn mirror_from(
        &self,
        branch: &str,
        tip: Oid,
        snapshot: Oid,
        resolve: Option<&Resolve>,
        checkout: &dyn CheckoutWriter,
    ) -> Result<Mirror> {
        self.mirror_from_within(branch, tip, snapshot, resolve, checkout, &|_| None)
    }

    /// [`Self::mirror_from`], asking `room` before anything is written
    /// whether the folder's disk can take the bytes this pass would write
    /// there; a reason back pauses the pass with it, and nothing is
    /// written. The checkout is the agent's, and a file it makes is a file
    /// this host stores a second time, so what the mirror brings in is
    /// bounded by the desktop's free space rather than by the VM's.
    pub fn mirror_from_within(
        &self,
        branch: &str,
        tip: Oid,
        snapshot: Oid,
        resolve: Option<&Resolve>,
        checkout: &dyn CheckoutWriter,
        room: &dyn Fn(u64) -> Option<String>,
    ) -> Result<Mirror> {
        let local = format!("refs/heads/{branch}");
        if !self.valid_ref_name(&local) {
            bail!("{branch} is not a branch name");
        }
        self.mirror_at(Some(&local), Some(tip), snapshot, resolve, checkout, room)
    }

    /// [`Self::mirror_from_within`] for a branch with no commit yet on
    /// either side: the checkout's HEAD on `branch` and unborn, and the
    /// folder's too. Nothing is committed for either to stand on, so the
    /// working copies are mirrored as they are, against an empty archive
    /// the first time, and HEAD is left where it is; the first commit,
    /// made on either side, is carried by the peer sync, and the passes
    /// after it are [`Self::mirror_from_within`]'s.
    ///
    /// Without this, a project opened before its first commit synced
    /// nothing either way, and said nothing (David, 2026-11-10: a PDF
    /// dropped into a fresh `git init`'s folder never reached Personal).
    pub fn mirror_unborn_within(
        &self,
        branch: &str,
        snapshot: Oid,
        resolve: Option<&Resolve>,
        checkout: &dyn CheckoutWriter,
        room: &dyn Fn(u64) -> Option<String>,
    ) -> Result<Mirror> {
        let local = format!("refs/heads/{branch}");
        if !self.valid_ref_name(&local) {
            bail!("{branch} is not a branch name");
        }
        let head = self.head_now()?;
        if head.commit.is_some() || head.branch.as_deref() != Some(local.as_str()) {
            bail!("this folder is not on {branch} with no commit yet");
        }
        self.mirror_at(Some(&local), None, snapshot, resolve, checkout, room)
    }

    /// [`Self::mirror_from_within`] for a checkout whose HEAD is detached
    /// at `tip`: the folder detached there too.
    pub fn mirror_detached_within(
        &self,
        tip: Oid,
        snapshot: Oid,
        resolve: Option<&Resolve>,
        checkout: &dyn CheckoutWriter,
        room: &dyn Fn(u64) -> Option<String>,
    ) -> Result<Mirror> {
        self.mirror_at(None, Some(tip), snapshot, resolve, checkout, room)
    }

    /// The pass itself, onto the branch `local` names or — `None` — onto
    /// `tip` with no branch: the three working copies observed, every path
    /// decided (`crate::plan`), each write landed only where its side
    /// still holds what the pass observed, and the archive recorded per
    /// path for what landed. No `tip` is a branch with no commit yet on
    /// either side ([`Self::mirror_unborn_within`]), which always names
    /// one.
    fn mirror_at(
        &self,
        local: Option<&str>,
        tip: Option<Oid>,
        snapshot: Oid,
        resolve: Option<&Resolve>,
        checkout: &dyn CheckoutWriter,
        room: &dyn Fn(u64) -> Option<String>,
    ) -> Result<Mirror> {
        let branch = local.map(|l| l.trim_start_matches("refs/heads/").to_string());
        let mut objects = Objects::new(self.git());
        let tip_commit = tip
            .map(|tip| {
                objects
                    .commit(tip)
                    .with_context(|| format!("finding the checkout's tip {tip}"))
            })
            .transpose()?;
        let snap = objects
            .commit(snapshot)
            .with_context(|| format!("finding the snapshot {snapshot}"))?;
        if let Some(reason) = self.mirror_paused() {
            return Ok(Mirror::Paused { reason });
        }
        // A list of held paths an earlier version kept; nothing reads it.
        let _ = std::fs::remove_file(self.git_dir.join(RETIRED_HELD_FILE));
        let target = snap.tree;
        let message = snap.message.as_str();
        let current = match (&tip_commit, tip) {
            (Some(tip_commit), Some(tip)) => {
                snapshot_base(message) == Some(tip) || target == tip_commit.tree
            }
            // A snapshot taken before the checkout's first commit, and only
            // one: after it, the snapshot names the commit.
            _ => message.trim() == crate::snapshot::UNBORN_SNAPSHOT,
        };
        if !current {
            return Ok(Mirror::Stale);
        }
        // The snapshot the last pass decided on, when that pass wrote into
        // the checkout, is from before those writes: it would read each of
        // them as the checkout changing the path back, and the write that
        // carried that "change" here would pass its check, since the folder
        // holds what the pass expected — and the folder's edit would be
        // gone from both sides a pass later. The check at the write guards
        // the side written; only a fresh look guards the side read from.
        // TLC found this (docs/models, SyncNotFresh); every pass takes a
        // fresh snapshot, and this holds it to that.
        let recorded = self.recorded()?;
        if recorded.as_ref().and_then(observation) == Some((snapshot, true)) {
            return Ok(Mirror::Stale);
        }

        // A folder switched here to a branch of its own is not followed
        // back to Personal's: the switch is the folder's act, and the peer
        // sync carries it to Personal (`taste_devcontainer::peer`), which
        // then records the two agreeing on it (`record_followed`). Until
        // then there is nothing to mirror.
        let head = self.head_now()?;
        if let (Some(local), Some(branch)) = (local, branch.as_deref()) {
            if switched_here(&head, recorded.as_ref(), local) {
                let here = head.branch.clone().unwrap_or_default();
                return Ok(Mirror::Paused {
                    reason: format!(
                        "this folder is on {} and Personal on {branch}; Personal follows the \
                         folder once it can",
                        here.trim_start_matches("refs/heads/")
                    ),
                });
            }
        }
        // The archive: what the two last agreed on, or — the first time —
        // the folder's own HEAD, which a folder with no uncommitted work
        // matches and one with some does not.
        let archive_tree = match (&recorded, head.commit) {
            (Some(last), _) => last.tree,
            (None, Some(commit)) => objects.commit(commit)?.tree,
            (None, None) => self.empty_tree()?,
        };
        let folder_tree = self.worktree_tree()?;
        // Each side's rules, its own: the folder's from its disk, the
        // checkout's — what it ignores and what syncs anyway — from its
        // snapshot. A path is in scope only where both sides have it so.
        // Pooled, a sync rule only the folder had took a path the checkout
        // ignores for in scope; the checkout's snapshot, by its own rules,
        // left the path out; and the sync, rightly refusing to read that
        // snapshot as the checkout removing the path, stood still (the
        // sync's simulation, P4). While the two disagree — a rule changed on
        // one side and not yet agreed — such a path is left as it is on
        // both, and a rule's change reaches its paths a pass after the
        // rule itself has.
        //
        // Kept from the last pass, with the paths it decides narrowed to
        // the ones that changed, while that holds (`RulesSeen`); read
        // afresh, and every path decided, otherwise.
        let extra = self.rule_extras();
        let seen = take_rules_seen(&self.workdir)
            .filter(|seen| seen.holds(self, archive_tree, folder_tree, target, &extra));
        let scoped = seen.is_some();
        let rules = match seen {
            Some(seen) => seen.rules,
            None => {
                let (attributes, theirs_ignore) =
                    crate::sync_ignored::tree_rules(self.git(), target)?;
                let mut theirs = crate::sync_ignored::Rules::default();
                theirs.add_set(attributes);
                ScopeRules {
                    folder: self.sync_rules()?,
                    theirs,
                    theirs_ignore,
                }
            }
        };
        let (archive, folder, theirs) = if scoped {
            self.changed_entries(archive_tree, folder_tree, target)?
        } else {
            (
                self.entries(archive_tree)?,
                self.entries(folder_tree)?,
                self.entries(target)?,
            )
        };
        // A file the folder's working copy leaves out and its disk holds is
        // ignored there, whatever the rules read here say. A directory is
        // not: what is beneath it is in the copy, or is not, on its own.
        let unseen: std::collections::BTreeSet<PathBuf> = archive
            .keys()
            .chain(theirs.keys())
            .filter(|path| !folder.contains_key(*path))
            .filter(|path| {
                std::fs::symlink_metadata(self.workdir.join(path)).is_ok_and(|m| !m.is_dir())
            })
            .cloned()
            .collect();
        // In scope only where neither side ignores the path without
        // syncing it: the checkout's own `.gitignore` files, from its
        // snapshot, as well as the folder's. While the two disagree — a
        // rule changed on one side, or both, and not yet agreed — a path
        // one of them ignores is left as it is on both, rather than taken
        // for removed on the side whose snapshot left it out; the sync's
        // simulation found a write into the checkout refused forever by
        // the checkout's ignored copy there (P4, P7). What the folder
        // ignores is asked of git once, for every path the pass holds.
        let ignored_here = self.ignored_unsynced_among(
            archive
                .keys()
                .chain(folder.keys())
                .chain(theirs.keys())
                .map(PathBuf::as_path),
            &rules.folder,
        )?;
        let plan = crate::plan::plan(
            &crate::plan::Observed {
                archive: &archive,
                folder: &folder,
                checkout: &theirs,
                folder_unseen: &unseen,
            },
            |path| {
                !ignored_here.contains(path)
                    && !(rules.theirs_ignore.ignored(path) && !rules.theirs.syncs(path))
            },
            resolve,
        );
        if let Some(reason) = room(self.bytes_of(&plan.to_folder)?) {
            return Ok(Mirror::Paused { reason });
        }

        // The folder's changes to the checkout, then the checkout's to the
        // folder: neither order is safer, since every write checks its own
        // side first, and a pass stopped between them records nothing.
        let sends = plan
            .to_checkout
            .iter()
            .map(|w| {
                Ok(Send {
                    change: change_for(&mut objects, &w.path, w.entry)?,
                    expect: w.expect,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let landed_checkout = if sends.is_empty() {
            Vec::new()
        } else {
            checkout.apply(&sends)?
        };
        if landed_checkout.len() != sends.len() {
            bail!(
                "the checkout answered for {} of {} writes",
                landed_checkout.len(),
                sends.len()
            );
        }
        let landed_folder = self.apply_to_folder(&plan.to_folder, &mut objects)?;

        // The position: on the branch — or, for a detached checkout,
        // detached too — at the checkout's tip, and the index there when
        // HEAD moved. An index the user staged in, at the tip already, is
        // theirs and stays.
        let head = self.head_now()?;
        let on_branch = head.branch.as_deref() == local;
        let at_tip = head.commit == tip;
        // With no tip there is nowhere to move to: the folder is on the
        // branch already ([`Self::mirror_unborn_within`]), with no commit.
        if let (Some(tip), Some(tip_commit), false) = (tip, &tip_commit, on_branch && at_tip) {
            let index_links = self.index_submodules()?;
            match (local, branch.as_deref()) {
                (Some(local), Some(branch)) => {
                    self.set_ref(local, tip)?;
                    if !on_branch {
                        self.git()
                            .run(&["symbolic-ref", "-m", "taste-ide: mirror", "HEAD", local])
                            .with_context(|| format!("switching this folder to {branch}"))?;
                    }
                }
                _ => {
                    self.git()
                        .run(&[
                            "update-ref",
                            "--no-deref",
                            "-m",
                            "taste-ide: mirror",
                            "HEAD",
                            tip.as_str(),
                        ])
                        .with_context(|| format!("detaching this folder at {tip}"))?;
                }
            }
            // The index is the tip's tree: the checkout's changes read as
            // changes here, as they do there. What it has STAGED is not
            // carried — a snapshot holds a working copy, not an index.
            // `--reset` keeps what git knows of each file the tip holds as
            // the index did, so the next status reads only what changed,
            // and drops a conflict's stages rather than refusing them.
            self.git()
                .run(&["read-tree", "--reset", tip_commit.tree.as_str()])
                .context("setting this folder's index to the tip")?;
            self.make_room_for_submodules(&index_links)?;
            self.restage_submodules(&index_links, tip_commit.tree)?;
        }

        let next = crate::plan::archived(
            &archive,
            &plan,
            |i| landed_folder[i],
            |i| landed_checkout[i],
        );
        let tree = self.tree_updated(archive_tree, &archive, &next)?;
        let wrote_checkout = landed_checkout.iter().any(|l| *l);
        self.record_observed(tree, local, tip, Some((snapshot, wrote_checkout)))?;
        keep_rules_seen(
            &self.workdir,
            RulesSeen {
                archive: tree,
                folder_tree,
                target,
                extra,
                rules,
            },
        );
        let landed = |l: &[bool]| l.iter().filter(|x| **x).count();
        let missed_paths = plan
            .to_checkout
            .iter()
            .zip(&landed_checkout)
            .chain(plan.to_folder.iter().zip(&landed_folder))
            .filter(|(_, landed)| !**landed)
            .map(|(write, _)| write.path.clone())
            .take(5)
            .collect();
        let rules_moved = plan
            .to_checkout
            .iter()
            .zip(&landed_checkout)
            .chain(plan.to_folder.iter().zip(&landed_folder))
            .any(|(write, landed)| {
                *landed
                    && write
                        .path
                        .file_name()
                        .is_some_and(|name| name == ".gitignore" || name == ".gitattributes")
            });
        Ok(Mirror::Done(Pass {
            received: landed(&landed_folder),
            sent: landed(&landed_checkout),
            missed: landed_folder.len() + landed_checkout.len()
                - landed(&landed_folder)
                - landed(&landed_checkout),
            missed_paths,
            conflicts: plan.conflicts,
            switched: !on_branch,
            rules_moved,
        }))
    }

    /// Why the mirror should leave the folder alone this pass, if it
    /// should: git is partway through something here, which git says by
    /// the files it keeps in the repository's directory while it is (as
    /// `git status` reads them). A detached HEAD is not a pause: it is a
    /// position the two follow each other into. A switch to a branch of
    /// the folder's own is not a pause any more: the folder goes back to
    /// Personal's branch (`switched_here`).
    fn mirror_paused(&self) -> Option<String> {
        let has = |name: &str| self.git_dir.join(name).exists();
        if has("index.lock") {
            return Some("git is working in this folder".into());
        }
        let what = if has("rebase-merge") || has("rebase-apply") {
            "a rebase"
        } else if has("MERGE_HEAD") {
            "a merge"
        } else if has("REVERT_HEAD") {
            "a revert"
        } else if has("CHERRY_PICK_HEAD") {
            "a cherry-pick"
        } else if has("BISECT_LOG") {
            "a bisect"
        } else {
            return None;
        };
        Some(format!(
            "{what} is in progress in this folder; the folder follows Personal again once it is \
             finished or aborted"
        ))
    }

    /// The submodule pointers this folder's index holds. A file's place in
    /// the index is a copy of bytes the working tree keeps whatever the
    /// index becomes; a submodule's is its pointer, which is nowhere else —
    /// a `git submodule add` not yet committed has it only here.
    pub(crate) fn index_submodules(&self) -> Result<Vec<(Oid, String)>> {
        let listed = self.git().run(&["ls-files", "--stage", "-z"])?;
        let mut links = Vec::new();
        for record in listed.split(|b| *b == 0) {
            let record = String::from_utf8_lossy(record);
            let Some((meta, path)) = record.split_once('\t') else {
                continue;
            };
            let words: Vec<&str> = meta.split(' ').collect();
            // Stage 0 only: a conflict's stages are dropped, as before.
            if words.len() == 3 && words[0] == "160000" && words[2] == "0" {
                links.push((Oid::parse(words[1])?, path.to_string()));
            }
        }
        Ok(links)
    }

    /// The pointer `treeish` records for a submodule at exactly `path`.
    fn recorded_link(&self, treeish: Oid, path: &str) -> Result<Option<Oid>> {
        let spec = format!(":(literal){path}");
        let out = self
            .git()
            .run(&["ls-tree", "-z", treeish.as_str(), "--", &spec])?;
        for record in out.split(|b| *b == 0) {
            let record = String::from_utf8_lossy(record);
            let Some((meta, at)) = record.split_once('\t') else {
                continue;
            };
            let words: Vec<&str> = meta.split(' ').collect();
            if at == path && words.first() == Some(&"160000") {
                return Ok(words.get(2).and_then(|w| Oid::parse(w).ok()));
            }
        }
        Ok(None)
    }

    /// [`Self::index_submodules`] put back over the tip's index: each whose
    /// clone still stands, where the tip records it nowhere or elsewhere.
    /// Dropped with the rest of the index, a submodule the user had put
    /// back while Personal's commit that took it out came in stood in the
    /// folder as a repository nothing recorded, and the share, finding no
    /// pointer, never placed it in Personal again (the sync's simulation,
    /// seed 1182). One the tip's commit took out while the folder left it
    /// alone is put back here too, and taken out right after, with its
    /// pointer, by the presence decision (`taste_git::submodule_presence`),
    /// which is the decision that is that commit's to make.
    pub(crate) fn restage_submodules(&self, links: &[(Oid, String)], tip: Oid) -> Result<()> {
        for (staged, path) in links {
            if !self.workdir.join(path).join(".git").exists() {
                continue;
            }
            if self.recorded_link(tip, path)? == Some(*staged) {
                continue;
            }
            // The tip made plain files of the submodule, which an index
            // cannot hold beside its pointer: the tip's stand, and the
            // presence decision takes the clone out (seed 2001536).
            let beneath = format!(":(literal){path}/");
            if !self
                .git()
                .run(&["ls-files", "-z", "--", &beneath])?
                .is_empty()
            {
                continue;
            }
            let info = format!("160000,{staged},{path}");
            self.git()
                .run(&["update-index", "--add", "--cacheinfo", &info])
                .with_context(|| format!("keeping the submodule {path} staged"))?;
        }
        Ok(())
    }

    /// An empty directory for each submodule the index now records and did
    /// not among `before`, where nothing is: what git leaves for one it has
    /// not cloned. Without it the submodule read as deleted here, and the
    /// user's next `git add -A` took it out of the project (the sync's
    /// simulation, seed 1001350). One the index had already is not made
    /// again: its directory is gone because someone removed it.
    pub(crate) fn make_room_for_submodules(&self, before: &[(Oid, String)]) -> Result<()> {
        for (_, path) in self.index_submodules()? {
            if before.iter().any(|(_, had)| *had == path) {
                continue;
            }
            let Ok(dir) = crate::beneath::checked(&self.workdir, Path::new(&path)) else {
                continue;
            };
            if dir.symlink_metadata().is_ok() {
                continue;
            }
            std::fs::create_dir_all(&dir)
                .with_context(|| format!("making a directory for the submodule {path}"))?;
        }
        Ok(())
    }

    /// Where the folder's HEAD stands now ([`HeadNow`]).
    fn head_now(&self) -> Result<HeadNow> {
        let symbolic = self.git().output(&["symbolic-ref", "-q", "HEAD"], None)?;
        let branch = match symbolic.status.code() {
            Some(0) => Some(String::from_utf8_lossy(&symbolic.stdout).trim().to_string()),
            // Detached.
            Some(1) => None,
            _ => bail!("reading this folder's HEAD: {}", said(&symbolic)),
        };
        // None of a branch with no commit yet.
        let commit = self
            .git()
            .ask(&["rev-parse", "--verify", "-q", "HEAD^{commit}"])
            .context("reading this folder's HEAD")?
            .map(|id| Oid::parse(&String::from_utf8_lossy(&id)))
            .transpose()?;
        Ok(HeadNow { branch, commit })
    }

    /// Whether `name` is a ref name git takes.
    fn valid_ref_name(&self, name: &str) -> bool {
        self.git()
            .output(&["check-ref-format", name], None)
            .is_ok_and(|out| out.status.success())
    }

    /// The commit `id` names: its tree and its message.
    fn commit_named(&self, id: Oid) -> Result<Commit> {
        let raw = self
            .git()
            .run(&["cat-file", "commit", id.as_str()])
            .with_context(|| format!("reading the commit {id}"))?;
        Commit::parse(&raw)
    }

    /// The archive's commit: what the mirror last recorded, if it has.
    fn recorded(&self) -> Result<Option<Commit>> {
        self.read_ref(MIRROR_REF)?
            .map(|id| self.commit_named(id))
            .transpose()
    }

    /// The tree with nothing in it, in this repository's format.
    fn empty_tree(&self) -> Result<Oid> {
        let out = self.git().run_with_input(&["mktree"], b"")?;
        Oid::parse(&String::from_utf8_lossy(&out))
    }

    /// Record that Personal followed this folder to `head`, off the commit
    /// `from`, its uncommitted work with it. The files the two agreed on stay
    /// so, and those the move itself changed are agreed on as `head` has
    /// them: an edit the folder has made and not sent is still its own, and
    /// a file one side then deleted is not one the other made.
    pub fn record_followed(&self, head: &Head, from: Option<Oid>) -> Result<()> {
        let (local, tip) = match head {
            Head::Branch(branch) => {
                let local = format!("refs/heads/{branch}");
                let Some(tip) = self.read_ref(&local)? else {
                    bail!("this folder has no branch {branch}");
                };
                (Some(local), tip)
            }
            Head::Commit(tip) => (None, *tip),
        };
        let to_tree = self.commit_named(tip)?.tree;
        let tree = match (self.recorded()?, from) {
            (Some(last), Some(from)) => {
                let to = self.entries(to_tree)?;
                let from = self.entries(self.commit_named(from)?.tree)?;
                let mut agreed = self.entries(last.tree)?;
                for path in from.keys().chain(to.keys()) {
                    if from.get(path) == to.get(path) {
                        continue;
                    }
                    match to.get(path) {
                        Some(entry) => agreed.insert(path.clone(), *entry),
                        None => agreed.remove(path),
                    };
                }
                self.tree_updated(to_tree, &to, &agreed)?
            }
            _ => to_tree,
        };
        self.record_at(tree, local.as_deref(), local.is_none().then_some(tip))
    }

    /// Record that Personal was given this folder whole: the two agree at
    /// `head` on the files `given` holds, a commit's or a snapshot's. What
    /// they agreed on before stays agreed where `given` says nothing of a
    /// file that is here — one that is ignored and syncs anyway, which no
    /// commit or snapshot holds. Never of one that is not here: put back
    /// as it was, it would read as one Personal had then deleted.
    pub fn record_given(&self, given: Oid, head: &Head) -> Result<()> {
        let tree = self.commit_named(given)?.tree;
        let tree = match self.recorded()? {
            None => tree,
            Some(last) => {
                let base = self.entries(tree)?;
                let mut whole = base.clone();
                for (path, entry) in self.entries(last.tree)? {
                    // Not where `given` has a file for its directory, or a
                    // directory for it.
                    let inside = base
                        .range(path.clone()..)
                        .next()
                        .is_some_and(|(next, _)| next.starts_with(&path));
                    let under = path
                        .ancestors()
                        .skip(1)
                        .any(|above| base.contains_key(above));
                    let here = self.workdir().join(&path).symlink_metadata().is_ok();
                    if here && !inside && !under {
                        whole.insert(path, entry);
                    }
                }
                self.tree_updated(tree, &base, &whole)?
            }
        };
        match head {
            Head::Branch(branch) => {
                self.record_at(tree, Some(&format!("refs/heads/{branch}")), None)
            }
            Head::Commit(tip) => self.record_at(tree, None, Some(*tip)),
        }
    }

    /// Record what a Personal made anew starts from: a checkout in a new
    /// VM, which holds `given` — a commit, or a snapshot of the folder's
    /// uncommitted work or of the last Personal's — at the folder's `head`.
    ///
    /// The record there was is of a Personal that is gone. Kept, everything
    /// it names that the new one was not given reads as deleted there, and
    /// the next pass deletes it here: an ignored file that syncs anyway,
    /// which no commit or snapshot holds. So the two agree on `given` — or,
    /// where that is the last Personal's snapshot (`restored`), on what they
    /// agreed on before less the files it could not have held, so that what
    /// either side had changed since is still that side's change.
    ///
    /// Which submodules both hold is let go whole: a pointer only the folder's
    /// index has is given to no commit or snapshot, and the new checkout, not
    /// having it yet, would have taken the submodule out.
    pub fn record_placed(&self, given: Oid, head: &Head, restored: bool) -> Result<()> {
        self.forget_submodules_agreed()?;
        let mut tree = self.commit_named(given)?.tree;
        if restored {
            let Some(last) = self.recorded()? else {
                // Taken against the folder's own commit: what it changed is
                // Personal's change, and not yet the folder's.
                return self.forget_agreement();
            };
            let placed = self.entries(tree)?;
            let agreed = self.entries(last.tree)?;
            // By git's rules alone, "syncs anyway" left out of it: that
            // is what a snapshot leaves out.
            let unheld = self.ignored_unsynced_among(
                agreed
                    .keys()
                    .filter(|path| !placed.contains_key(*path))
                    .map(PathBuf::as_path),
                &crate::sync_ignored::Rules::default(),
            )?;
            let mut kept = agreed.clone();
            kept.retain(|path, _| !unheld.contains(path));
            tree = self.tree_updated(last.tree, &agreed, &kept)?;
        }
        match head {
            Head::Branch(branch) => {
                self.record_at(tree, Some(&format!("refs/heads/{branch}")), None)
            }
            Head::Commit(tip) => self.record_at(tree, None, Some(*tip)),
        }
    }

    /// Let go of what the two last agreed on, with the copy it was agreed
    /// with: the next pass meets the other side as it met it first.
    pub fn forget_agreement(&self) -> Result<()> {
        self.forget_submodules_agreed()?;
        if self.read_ref(MIRROR_REF)?.is_some() {
            self.delete_ref(MIRROR_REF)?;
        }
        Ok(())
    }

    fn forget_submodules_agreed(&self) -> Result<()> {
        let archive = crate::submodule_presence::SUBMODULES_REF;
        if self.read_ref(archive)?.is_some() {
            self.delete_ref(archive)?;
        }
        Ok(())
    }

    /// Whether `commit`'s tree is the folder's working copy as it is now.
    pub fn files_are(&self, commit: Oid) -> Result<bool> {
        Ok(self.commit_named(commit)?.tree == self.worktree_tree()?)
    }

    /// Whether the snapshot `commit` was taken against the commit the folder
    /// is at.
    pub fn snapshot_is_against_head(&self, commit: Oid) -> Result<bool> {
        let head = self.head_now()?.commit;
        Ok(head.is_some() && snapshot_base(&self.commit_named(commit)?.message) == head)
    }

    /// Whether the two have a record of having agreed on anything.
    pub fn has_agreed(&self) -> Result<bool> {
        Ok(self.read_ref(MIRROR_REF)?.is_some())
    }

    /// What the folder's HEAD names: its branch, or the commit it is
    /// detached at; `None` for a branch with no commit yet.
    ///
    /// `None` as well when git could not say, which is for what is only
    /// shown: what decides anything asks [`Self::standing`].
    pub fn checked_out(&self) -> Option<Head> {
        self.standing().ok()?.head
    }

    /// Where this repository stands, or why git could not say.
    pub fn standing(&self) -> Result<Standing> {
        let now = self.head_now()?;
        let branch = now
            .branch
            .as_deref()
            .map(|b| b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
        Ok(match (branch, now.commit) {
            (Some(branch), Some(_)) => Standing {
                shown: Some(branch.clone()),
                unborn: None,
                head: Some(Head::Branch(branch)),
            },
            (Some(branch), None) => Standing {
                shown: Some(branch.clone()),
                unborn: Some(branch),
                head: None,
            },
            (None, commit) => Standing {
                shown: commit.map(|_| "HEAD".to_string()),
                unborn: None,
                head: commit.map(Head::Commit),
            },
        })
    }

    /// Where the mirror last recorded the two agreeing: a branch, or a
    /// commit with no branch.
    pub fn mirror_recorded_head(&self) -> Result<Option<Head>> {
        let Some(last) = self.recorded()? else {
            return Ok(None);
        };
        let message = last.message.as_str();
        let Some(on) = message
            .strip_prefix(RECORDED_ON)
            .and_then(|m| m.lines().next())
        else {
            return Ok(None);
        };
        if on == DETACHED {
            return Ok(message
                .lines()
                .find_map(|line| line.strip_prefix(RECORDED_TIP))
                .and_then(|tip| Oid::parse(tip).ok())
                .map(Head::Commit));
        }
        Ok(on
            .strip_prefix("refs/heads/")
            .map(|b| Head::Branch(b.to_string())))
    }

    /// [`Self::record_mirror`] for either position: the branch `local`
    /// names, or — `None` — a HEAD detached at `tip`.
    fn record_at(&self, tree: Oid, local: Option<&str>, tip: Option<Oid>) -> Result<()> {
        self.record_observed(tree, local, tip, None)
    }

    /// [`Self::record_at`], with the snapshot a pass observed the checkout
    /// through and whether it wrote there, which the next pass reads
    /// ([`observation`]).
    fn record_observed(
        &self,
        tree: Oid,
        local: Option<&str>,
        tip: Option<Oid>,
        observed: Option<(Oid, bool)>,
    ) -> Result<()> {
        let observed = observed
            .map(|(snapshot, wrote)| {
                let wrote = if wrote {
                    format!("\n{RECORDED_WROTE}")
                } else {
                    String::new()
                };
                format!("\n\n{RECORDED_SNAPSHOT}{snapshot}{wrote}")
            })
            .unwrap_or_default();
        match (local, tip) {
            (Some(local), _) => self.record_mirror(tree, local, &observed),
            (None, Some(tip)) => self.record_mirror_detached(tree, tip, &observed),
            (None, None) => bail!("a detached HEAD is always at a commit"),
        }
    }

    /// The snapshot the last pass observed the checkout through, when that
    /// pass wrote there: the one the next pass refuses, and so the one the
    /// checkout's next snapshot must not be
    /// ([`crate::snapshot::script_avoiding`]).
    pub fn snapshot_written_over(&self) -> Result<Option<Oid>> {
        Ok(self
            .recorded()?
            .as_ref()
            .and_then(observation)
            .and_then(|(snapshot, wrote)| wrote.then_some(snapshot)))
    }

    fn record_mirror_detached(&self, tree: Oid, tip: Oid, observed: &str) -> Result<()> {
        self.let_retired_sent_go()?;
        let message = format!(
            "{RECORDED_ON}{DETACHED}\n\nThe folder as the IDE last wrote it.\n\n{RECORDED_TIP}{tip}{observed}"
        );
        self.record_commit(tree, &message)
    }

    /// The branch the mirror last recorded the two agreeing on.
    pub fn mirror_recorded_branch(&self) -> Result<Option<String>> {
        let Some(last) = self.recorded()? else {
            return Ok(None);
        };
        Ok(last
            .message
            .strip_prefix(RECORDED_ON)
            .and_then(|m| m.lines().next())
            .and_then(|r| r.strip_prefix("refs/heads/"))
            .map(str::to_string))
    }

    /// The tip the mirror last recorded `branch` at, when its baseline is
    /// of that branch and says: the point both sides last agreed on.
    pub fn mirror_recorded_tip(&self, branch: &str) -> Result<Option<Oid>> {
        let Some(last) = self.recorded()? else {
            return Ok(None);
        };
        let message = last.message.as_str();
        if message.lines().next() != Some(format!("{RECORDED_ON}refs/heads/{branch}").as_str()) {
            return Ok(None);
        }
        Ok(message
            .lines()
            .find_map(|line| line.strip_prefix(RECORDED_TIP))
            .and_then(|tip| Oid::parse(tip).ok()))
    }

    /// The paths where `to` differs from `from`, as git's tree diff lists
    /// them — every file and link, and every submodule's pointer — each
    /// with its entry on either side: what was there, and what is there
    /// now. The diff never opens a subtree the two trees share, so a pass
    /// over a tree php-src's size reads what changed rather than 28,000
    /// paths three times over (2026-10-26).
    #[allow(clippy::type_complexity)]
    fn diff_entries(
        &self,
        from: Oid,
        to: Oid,
    ) -> Result<Vec<(PathBuf, Option<Entry>, Option<Entry>)>> {
        let out = self.git().run(&[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--no-abbrev",
            from.as_str(),
            to.as_str(),
        ])?;
        let mut changes = Vec::new();
        let mut fields = records(&out);
        while let Some(meta) = fields.next() {
            let path = fields.next().context("diff-tree named no path")?;
            let meta = String::from_utf8_lossy(meta);
            let words: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            let [old_mode, new_mode, old_id, new_id, ..] = words[..] else {
                bail!("diff-tree said {meta:?}");
            };
            changes.push((
                path_of(path),
                entry_of(old_mode, old_id)?,
                entry_of(new_mode, new_id)?,
            ));
        }
        Ok(changes)
    }

    /// The entries of the archive, the folder, and the checkout at every
    /// path where either working copy differs from the archive: every path
    /// a pass has anything to decide about while the rules hold
    /// ([`RulesSeen`]) — one the archive, the folder, and the checkout all
    /// hold alike is nothing to write, and in scope by the rules it was
    /// recorded under. One diff a side, which names the archive's entry and
    /// that side's; where only the other side's diff names a path, this
    /// side holds it as the archive does.
    fn changed_entries(
        &self,
        base: Oid,
        folder_tree: Oid,
        target: Oid,
    ) -> Result<(Entries, Entries, Entries)> {
        let mut archive = Entries::new();
        let mut sides = [Entries::new(), Entries::new()];
        let mut named = [
            std::collections::BTreeSet::new(),
            std::collections::BTreeSet::new(),
        ];
        for (side, tree) in [folder_tree, target].into_iter().enumerate() {
            for (path, was, now) in self.diff_entries(base, tree)? {
                if let Some(was) = was {
                    archive.insert(path.clone(), was);
                }
                if let Some(now) = now {
                    sides[side].insert(path.clone(), now);
                }
                named[side].insert(path);
            }
        }
        for (side, entries) in sides.iter_mut().enumerate() {
            for (path, entry) in &archive {
                if !named[side].contains(path) {
                    entries.insert(path.clone(), *entry);
                }
            }
        }
        let [folder, theirs] = sides;
        Ok((archive, folder, theirs))
    }

    /// Whether no `.gitignore` or `.gitattributes` differs between two
    /// trees.
    fn rule_files_untouched(&self, from: Oid, to: Oid) -> Result<bool> {
        let out = self.git().run(&[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-only",
            from.as_str(),
            to.as_str(),
        ])?;
        let touched = records(&out).any(|path| {
            path_of(path)
                .file_name()
                .is_some_and(|name| name == ".gitignore" || name == ".gitattributes")
        });
        Ok(!touched)
    }

    /// The archive's tree with `before` — its entries at the paths a pass
    /// decided, every path for a pass that decided them all — replaced by
    /// `after`, and everything else as it was: the submodule pointers the
    /// sync leaves where they are among it. Built in a scratch index that
    /// starts as `base`, where a file that takes a directory's place, or a
    /// pointer's, replaces it, as `update-index` replaces an entry; written
    /// out with `write-tree`.
    fn tree_updated(&self, base: Oid, before: &Entries, after: &Entries) -> Result<Oid> {
        let mut removed: Vec<&PathBuf> = Vec::new();
        let mut written: Vec<(&PathBuf, &Entry)> = Vec::new();
        for path in before.keys().chain(after.keys()) {
            if before.get(path) == after.get(path) {
                continue;
            }
            match after.get(path) {
                Some(entry) => written.push((path, entry)),
                None => removed.push(path),
            }
        }
        if removed.is_empty() && written.is_empty() {
            return Ok(base);
        }
        removed.sort();
        removed.dedup();
        written.sort();
        written.dedup();
        // Removals first, so one beneath a path a file now takes is gone
        // before the file comes, as it would be with it.
        let zero = base.zero_like();
        let mut input = Vec::new();
        for path in removed {
            input.extend_from_slice(format!("0 {zero}\t").as_bytes());
            input.extend_from_slice(path.as_os_str().as_bytes());
            input.push(0);
        }
        for (path, (id, mode)) in written {
            input.extend_from_slice(format!("{mode:o} {id}\t").as_bytes());
            input.extend_from_slice(path.as_os_str().as_bytes());
            input.push(0);
        }
        let index = ScratchIndex::new(&self.git_dir);
        let git = index.git(self.git());
        git.run(&["read-tree", base.as_str()])
            .context("reading the archive into a scratch index")?;
        fed(&git, &["update-index", "-z", "--index-info"], input)
            .context("updating the archive's entries")?;
        Oid::parse(
            &git.text(&["write-tree"])
                .context("writing the archive's tree")?,
        )
    }

    /// What decides scope that neither tree holds: the folder's own
    /// `info/exclude` and `info/attributes`, as their bytes.
    fn rule_extras(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for file in ["info/exclude", "info/attributes"] {
            out.extend(std::fs::read(self.git_dir.join(file)).unwrap_or_default());
            out.push(0);
        }
        out
    }

    /// A tree's working copy as the sync sees it ([`tree_entries`]).
    fn entries(&self, tree: Oid) -> Result<Entries> {
        tree_entries(self.git(), tree)
    }

    /// Whether this folder's `branch` is where the mirror last left it: no
    /// commit, reset, or rebase made here since the two last agreed. A
    /// branch that diverged from the checkout's while this holds was
    /// rewritten THERE — the agent rebased it — and the folder has nothing
    /// of its own to lose by following; one that does not hold has work of
    /// its own, and divergence is the user's to settle.
    ///
    /// A baseline from before the tip was recorded is judged by its tree:
    /// the folder's working copy as the mirror wrote it, which is the
    /// branch's tree plus what git does not track, so a tip whose tree it
    /// only adds to is the tip it was written at.
    pub fn unmoved_since_mirror(&self, branch: &str) -> Result<bool> {
        let local = format!("refs/heads/{branch}");
        let Some(mine) = self.read_ref(&local)? else {
            return Ok(false);
        };
        let Some(last) = self.recorded()? else {
            return Ok(false);
        };
        let message = last.message.as_str();
        if message.lines().next() != Some(format!("{RECORDED_ON}{local}").as_str()) {
            return Ok(false);
        }
        if let Some(tip) = message
            .lines()
            .find_map(|line| line.strip_prefix(RECORDED_TIP))
        {
            return Ok(Oid::parse(tip).ok() == Some(mine));
        }
        let out = self.git().run(&[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-status",
            mine.as_str(),
            last.tree.as_str(),
        ])?;
        // Status and path alternate; every status an addition.
        let added = records(&out).step_by(2).all(|status| status == b"A");
        Ok(added)
    }

    /// Record `tree` as the folder the mirror and the checkout agree on,
    /// with the branch the folder is on (`local`), which is how a switch
    /// the user makes here is told from one the checkout made
    /// ([`switched_here`]). What was sent before is agreement now.
    fn record_mirror(&self, tree: Oid, local: &str, observed: &str) -> Result<()> {
        self.let_retired_sent_go()?;
        // The tip too: a folder still at it has made no commit, reset, or
        // rebase since, which is what lets a rebase in the checkout be
        // taken here rather than read as a divergence (`unmoved_since_mirror`).
        let tip = self
            .read_ref(local)?
            .map(|oid| format!("\n\n{RECORDED_TIP}{oid}"))
            .unwrap_or_default();
        let message =
            format!("{RECORDED_ON}{local}\n\nThe folder as the IDE last wrote it.{tip}{observed}");
        self.record_commit(tree, &message)
    }

    /// The archive moved to a commit of `tree` saying `message` — unless it
    /// is one already. The commit is `nobody`'s, with no parent; it is the
    /// IDE's own bookkeeping, and never signed, whatever the repository's
    /// config asks of commits.
    fn record_commit(&self, tree: Oid, message: &str) -> Result<()> {
        if let Some(last) = self.recorded()? {
            if last.tree == tree && last.message == message {
                return Ok(());
            }
        }
        let out = self
            .git()
            .clone()
            .author(crate::NOBODY_NAME, crate::NOBODY_EMAIL)
            .run_with_input(
                &["commit-tree", "--no-gpg-sign", tree.as_str()],
                message.as_bytes(),
            )
            .context("recording the mirror's archive")?;
        let commit = Oid::parse(&String::from_utf8_lossy(&out))?;
        self.set_ref(MIRROR_REF, commit)
    }

    /// The ref an earlier version kept beside the archive, deleted.
    fn let_retired_sent_go(&self) -> Result<()> {
        if self.read_ref(RETIRED_SENT_REF)?.is_some() {
            self.git()
                .run(&["update-ref", "-d", RETIRED_SENT_REF])
                .context("deleting the retired sent ref")?;
        }
        Ok(())
    }

    /// The bytes `writes` would put in the folder: every file whole — the
    /// room a write needs at its peak, since each is staged beside its old
    /// copy before replacing it. One `cat-file --batch-check` for them all.
    fn bytes_of(&self, writes: &[crate::plan::Write<Entry>]) -> Result<u64> {
        let mut input = Vec::new();
        for (id, _) in writes.iter().filter_map(|w| w.entry) {
            input.extend_from_slice(id.as_str().as_bytes());
            input.push(b'\n');
        }
        if input.is_empty() {
            return Ok(0);
        }
        let out = fed(self.git(), &["cat-file", "--batch-check"], input)?;
        Ok(String::from_utf8_lossy(&out)
            .lines()
            .filter_map(|line| line.split(' ').nth(2)?.parse::<u64>().ok())
            .fold(0u64, u64::saturating_add))
    }

    /// What the folder's disk holds at `rel` now, as an entry: `Ok(None)`
    /// for nothing there, `Err` for something no entry describes — a
    /// directory, a socket — or that could not be read, which no write
    /// expects.
    fn on_disk(&self, rel: &Path, hasher: &mut Hasher) -> Result<Option<Entry>, ()> {
        let absolute = self.workdir.join(rel);
        let meta = match std::fs::symlink_metadata(&absolute) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(()),
        };
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&absolute).map_err(|_| ())?;
            let id = hasher
                .bytes(target.as_os_str().as_bytes())
                .map_err(|_| ())?;
            return Ok(Some((id, MODE_LINK)));
        }
        if meta.is_dir() && holds_nothing(&absolute) {
            return Ok(None);
        }
        if !meta.is_file() {
            return Err(());
        }
        let mode = if meta.permissions().mode() & 0o111 != 0 {
            MODE_EXECUTABLE
        } else {
            0o100644
        };
        let id = hasher.file(&absolute).map_err(|_| ())?;
        Ok(Some((id, mode)))
    }

    /// Land the checkout's changes in the folder, each only while the
    /// folder still holds at its path what the pass observed there —
    /// checked again after the new file is staged and before it is renamed
    /// into place, which is the last moment there is (docs/SYNC.md, P1):
    /// a save the user made since the pass read the folder is kept, and
    /// decided by the next pass. Removals first, deepest first, then
    /// writes, shallowest first, so a file and a directory never meet at
    /// one path (P12). Through `beneath`, which refuses a path out of the
    /// folder, a directory on the way that is a link, and a staging name
    /// planted as one — the checkout chose these paths, and it does not get
    /// to choose where on this host they land. Which landed, in order.
    fn apply_to_folder(
        &self,
        writes: &[crate::plan::Write<Entry>],
        objects: &mut Objects,
    ) -> Result<Vec<bool>> {
        let mut landed = vec![false; writes.len()];
        let hasher = std::cell::RefCell::new(Hasher::new(self.git()));
        let still = |w: &crate::plan::Write<Entry>| {
            self.on_disk(&w.path, &mut hasher.borrow_mut()) == Ok(w.expect)
        };
        let mut removals: Vec<usize> = (0..writes.len())
            .filter(|i| writes[*i].entry.is_none())
            .collect();
        removals.sort_by(|a, b| writes[*b].path.cmp(&writes[*a].path));
        // A write that fails — a path `beneath` refuses, a directory that
        // appeared at the last moment — costs that path, said in the log,
        // and not the pass: it did not land, so the archive does not
        // record it, and the next pass decides it again (P10).
        let failed = |w: &crate::plan::Write<Entry>, e: anyhow::Error| {
            tracing::warn!("not writing {} in the folder: {e:#}", w.path.display());
            false
        };
        for i in removals {
            let w = &writes[i];
            if still(w) {
                landed[i] = match self.remove_in_worktree(&w.path) {
                    Ok(()) => true,
                    Err(e) => failed(w, e),
                };
            }
        }
        let mut puts: Vec<usize> = (0..writes.len())
            .filter(|i| writes[*i].entry.is_some())
            .collect();
        puts.sort_by(|a, b| writes[*a].path.cmp(&writes[*b].path));
        for i in puts {
            let w = &writes[i];
            let Some((id, mode)) = w.entry else { continue };
            if !still(w) {
                continue;
            }
            // A directory holding nothing reads as nothing (`on_disk`), so
            // it gives way to the file.
            if let Ok(dir) = crate::beneath::checked(&self.workdir, &w.path) {
                if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
                    remove_empty_dirs(&dir);
                }
            }
            let blob = objects.blob(id)?;
            let ready = || still(w);
            let written = if mode == MODE_LINK {
                crate::beneath::write_link_if(
                    &self.workdir,
                    &w.path,
                    std::ffi::OsStr::from_bytes(&blob),
                    &ready,
                )
            } else {
                crate::beneath::write_file_if(
                    &self.workdir,
                    &w.path,
                    &blob,
                    mode == MODE_EXECUTABLE,
                    &ready,
                )
            };
            landed[i] = written.unwrap_or_else(|e| failed(w, e));
        }
        Ok(landed)
    }

    /// A path inside the working tree, refused when it would reach outside
    /// it, into `.git`, or through a link ([`crate::beneath::checked`]).
    fn checked_path(&self, rel: &Path) -> Result<PathBuf> {
        crate::beneath::checked(&self.workdir, rel)
    }

    fn remove_in_worktree(&self, rel: &Path) -> Result<()> {
        let absolute = self.checked_path(rel)?;
        match std::fs::remove_file(&absolute) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", absolute.display())),
        }
        // The folders it leaves empty go too, up to the working tree.
        let mut dir = absolute.parent();
        while let Some(at) = dir {
            if at == self.workdir || std::fs::remove_dir(at).is_err() {
                break;
            }
            dir = at.parent();
        }
        Ok(())
    }
}

/// A tree's working copy as the sync sees it: every file and link, path by
/// path, from one listing. A submodule's pointer is a commit in another
/// repository, synced as a pair of its own (`taste_devcontainer::peer`),
/// and is not in it.
pub(crate) fn tree_entries(git: &cli::Git, tree: Oid) -> Result<Entries> {
    let out = git.run(&["ls-tree", "-r", "-z", "--full-tree", tree.as_str()])?;
    let mut entries = Entries::new();
    for record in records(&out) {
        let tab = record
            .iter()
            .position(|b| *b == b'\t')
            .context("ls-tree printed an entry with no path")?;
        let meta = String::from_utf8_lossy(&record[..tab]);
        let mut words = meta.split(' ');
        let (Some(mode), Some(kind), Some(id)) = (words.next(), words.next(), words.next()) else {
            bail!("ls-tree said {meta:?}");
        };
        if kind != "blob" {
            continue;
        }
        if let Some(entry) = entry_of(mode, id)? {
            entries.insert(path_of(&record[tab + 1..]), entry);
        }
    }
    Ok(entries)
}

/// The entry at `path` as the checkout should take it: its bytes, its
/// executable bit, a link as a link, absent as a removal.
fn change_for(objects: &mut Objects, path: &Path, entry: Option<Entry>) -> Result<Change> {
    Ok(match entry {
        Some((id, mode)) => Change {
            path: path.to_path_buf(),
            content: Some(objects.blob(id)?),
            executable: mode == MODE_EXECUTABLE,
            link: mode == MODE_LINK,
        },
        None => Change {
            path: path.to_path_buf(),
            content: None,
            executable: false,
            link: false,
        },
    })
}

/// The snapshot the pass that recorded the archive `last` observed the
/// checkout through, and whether that pass wrote into the checkout.
fn observation(last: &Commit) -> Option<(Oid, bool)> {
    let message = last.message.as_str();
    message
        .lines()
        .find_map(|line| line.strip_prefix(RECORDED_SNAPSHOT))
        .and_then(|id| Oid::parse(id.trim()).ok())
        .map(|id| (id, message.lines().any(|line| line == RECORDED_WROTE)))
}

/// Whether the folder was switched, here, to a branch of its own: on
/// neither Personal's branch (`local`) nor the one the mirror last left
/// it on (the archive `recorded`). A folder still on the recorded branch
/// while Personal moved is Personal's switch, which the folder follows
/// with its edits sent first, as ever.
fn switched_here(head: &HeadNow, recorded: Option<&Commit>, local: &str) -> bool {
    let Some(here) = head.branch.as_deref() else {
        return false;
    };
    let on = recorded.and_then(|last| {
        last.message
            .strip_prefix(RECORDED_ON)?
            .lines()
            .next()
            .map(str::to_string)
    });
    on.is_some_and(|on| here != on && here != local)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::fixtures::FORMATS;
    use std::cell::RefCell;
    use std::fs;

    /// `git` in `dir`, constrained as every command the IDE runs is, with
    /// the tests' own author.
    fn git(dir: &Path, args: &[&str]) -> String {
        cli::Git::exactly(dir, None)
            .author("Test", "test@example.com")
            .text(args)
            .unwrap()
    }

    /// A folder: a repository in `format`, made by `git`, with no commit.
    fn repo(format: &str) -> (tempfile::TempDir, GitWorkspace) {
        let dir = tempfile::tempdir().unwrap();
        git(
            dir.path(),
            &["init", "-q", &format!("--object-format={format}")],
        );
        let ws = GitWorkspace::discover(dir.path()).unwrap();
        (dir, ws)
    }

    /// `paths` committed in `dir`, as its HEAD's next commit.
    fn commit(dir: &Path, paths: &[&str], message: &str) -> Oid {
        let mut add = vec!["add", "--"];
        add.extend_from_slice(paths);
        git(dir, &add);
        git(dir, &["commit", "-q", "-m", message]);
        Oid::parse(&git(dir, &["rev-parse", "HEAD"])).unwrap()
    }

    /// The checkout's snapshot of its working copy, taken the way the
    /// checkout takes it in the VM: the snapshot script, run by `sh` in it,
    /// with nothing of this machine's git config.
    fn snapshot(dir: &Path) -> Oid {
        let script = crate::snapshot::script("refs/taste/snapshot/primary").unwrap();
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let last = stdout.lines().rev().find(|l| !l.trim().is_empty()).unwrap();
        Oid::parse(last.split_whitespace().next().unwrap()).unwrap()
    }

    /// The checkout's side, for these tests: every write lands, and is
    /// kept to be looked at; `during` runs first, which is the moment
    /// between a pass's decision and the folder's writes.
    #[derive(Default)]
    struct Took {
        sends: RefCell<Vec<Send>>,
        during: RefCell<Option<Box<dyn FnOnce()>>>,
    }

    impl CheckoutWriter for Took {
        fn apply(&self, sends: &[Send]) -> Result<Vec<bool>> {
            if let Some(during) = self.during.borrow_mut().take() {
                during();
            }
            self.sends.borrow_mut().extend(sends.iter().cloned());
            Ok(vec![true; sends.len()])
        }
    }

    impl Took {
        /// What was sent, path by path: the bytes, or `None` for a removal.
        fn sent(&self) -> Vec<(String, Option<String>)> {
            let mut out: Vec<_> = self
                .sends
                .borrow()
                .iter()
                .map(|s| {
                    (
                        s.change.path.display().to_string(),
                        s.change
                            .content
                            .as_ref()
                            .map(|b| String::from_utf8_lossy(b).to_string()),
                    )
                })
                .collect();
            out.sort();
            out
        }
    }

    fn done(outcome: Mirror) -> Pass {
        match outcome {
            Mirror::Done(pass) => pass,
            other => panic!("the pass did not run: {other:?}"),
        }
    }

    /// A second repository standing in for the checkout in the VM — a
    /// clone of the folder, `edit` made to it, and its snapshot taken —
    /// its objects fetched into the folder the way the sync does.
    fn checkout_state(folder_dir: &Path, edit: impl FnOnce(&Path)) -> (Oid, Oid) {
        let vm = tempfile::tempdir().unwrap();
        let from = folder_dir.to_str().unwrap();
        git(vm.path(), &["clone", "-q", from, "."]);
        edit(vm.path());
        let tip = Oid::parse(&git(vm.path(), &["rev-parse", "HEAD"])).unwrap();
        let snap = snapshot(vm.path());
        git(
            folder_dir,
            &[
                "fetch",
                "-q",
                vm.path().to_str().unwrap(),
                "+refs/heads/*:refs/taste/vm/*",
                "+refs/taste/snapshot/*:refs/taste/snapshot/*",
            ],
        );
        (tip, snap)
    }

    /// A folder in `format` with `a.txt` committed, mirrored once with a
    /// checkout that matches it: the archive in place.
    fn agreed(format: &str) -> (tempfile::TempDir, GitWorkspace, String) {
        let (dir, ws) = repo(format);
        fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        commit(dir.path(), &["a.txt"], "first");
        let (tip, snap) = checkout_state(dir.path(), |_| {});
        done(
            ws.mirror_from("main", tip, snap, None, &Took::default())
                .unwrap(),
        );
        (dir, ws, "main".to_string())
    }

    /// An ignored path whose `taste-sync` is set is carried to the folder —
    /// and other ignored files still are not — and the folder's edit to it
    /// is sent back like any change of its own.
    #[test]
    fn an_ignored_path_set_to_sync_syncs_both_ways() {
        for format in FORMATS {
            let (dir, ws) = repo(format);
            fs::write(dir.path().join(".gitignore"), "data/\n").unwrap();
            commit(dir.path(), &[".gitignore"], "ignore data");
            let checkout = |vm: &Path| {
                let attributes = crate::sync_ignored::with_path("", Path::new("data/keep"), true);
                fs::write(vm.join(".gitattributes"), attributes).unwrap();
                fs::create_dir_all(vm.join("data/keep")).unwrap();
                fs::write(vm.join("data/keep/model.bin"), "weights\n").unwrap();
                fs::write(vm.join("data/other.bin"), "not this\n").unwrap();
            };
            // The rule first: until the folder has it, the folder ignores
            // data/ outright, and a path one side ignores is left on both.
            let (tip, snap) = checkout_state(dir.path(), checkout);
            done(
                ws.mirror_from("main", tip, snap, None, &Took::default())
                    .unwrap(),
            );
            assert!(dir.path().join(".gitattributes").exists());
            assert!(!dir.path().join("data/keep/model.bin").exists());
            // Then what it brings back.
            let (tip, snap) = checkout_state(dir.path(), checkout);
            done(
                ws.mirror_from("main", tip, snap, None, &Took::default())
                    .unwrap(),
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("data/keep/model.bin")).unwrap(),
                "weights\n",
                "{format}"
            );
            assert!(
                !dir.path().join("data/other.bin").exists(),
                "not set to sync"
            );

            fs::write(dir.path().join("data/keep/model.bin"), "retrained\n").unwrap();
            let (tip, snap) = checkout_state(dir.path(), checkout);
            let took = Took::default();
            done(ws.mirror_from("main", tip, snap, None, &took).unwrap());
            assert_eq!(
                took.sent(),
                vec![("data/keep/model.bin".into(), Some("retrained\n".into()))]
            );
        }
    }

    #[test]
    fn the_folder_follows_branch_commit_and_working_copy() {
        for format in FORMATS {
            let (dir, ws) = repo(format);
            fs::write(dir.path().join("a.txt"), "one\n").unwrap();
            fs::write(dir.path().join(".gitignore"), "secret\n").unwrap();
            commit(dir.path(), &["a.txt", ".gitignore"], "first");
            fs::write(dir.path().join("secret"), "mine\n").unwrap();

            let (tip, snap) = checkout_state(dir.path(), |vm| {
                git(vm, &["switch", "-q", "-c", "feature"]);
                fs::write(vm.join("b.txt"), "committed\n").unwrap();
                commit(vm, &["b.txt"], "second");
                fs::write(vm.join("a.txt"), "edited, uncommitted\n").unwrap();
                fs::create_dir_all(vm.join("new/dir")).unwrap();
                fs::write(vm.join("new/dir/c.txt"), "untracked\n").unwrap();
            });

            let pass = done(
                ws.mirror_from("feature", tip, snap, None, &Took::default())
                    .unwrap(),
            );
            assert!(pass.switched, "{pass:?}");
            assert_eq!(ws.checked_out(), Some(Head::Branch("feature".into())));
            assert_eq!(
                git(dir.path(), &["rev-parse", "HEAD"]),
                tip.to_string(),
                "{format}"
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("a.txt")).unwrap(),
                "edited, uncommitted\n"
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("b.txt")).unwrap(),
                "committed\n"
            );
            assert!(dir.path().join("new/dir/c.txt").exists());
            // Ignored, so never written or removed.
            assert_eq!(
                fs::read_to_string(dir.path().join("secret")).unwrap(),
                "mine\n"
            );
            // The changes read as changes, as they do in the checkout.
            let status = git(
                dir.path(),
                &["status", "--porcelain", "--untracked-files=all"],
            );
            assert!(
                status.lines().any(|l| l == " M a.txt"),
                "{format}: {status}"
            );
            assert!(!status.contains("b.txt"), "{format}: {status}");
            // Again: nothing to do.
            assert_eq!(
                done(
                    ws.mirror_from("feature", tip, snap, None, &Took::default())
                        .unwrap()
                ),
                Pass::default()
            );
        }
    }

    /// The folder is "unmoved" while its branch is at the tip the mirror
    /// recorded, and stops being so the moment a commit is made here —
    /// which is what tells a rebase in the checkout (taken) from a
    /// divergence of the folder's own (asked about).
    #[test]
    fn the_folder_is_unmoved_until_it_commits_on_its_own() {
        for format in FORMATS {
            let (dir, ws) = repo(format);
            fs::write(dir.path().join("a.txt"), "one\n").unwrap();
            commit(dir.path(), &["a.txt"], "first");
            assert!(!ws.unmoved_since_mirror("main").unwrap(), "never mirrored");
            let (tip, snap) = checkout_state(dir.path(), |vm| {
                fs::write(vm.join("b.txt"), "two\n").unwrap();
                commit(vm, &["b.txt"], "second");
            });
            done(
                ws.mirror_from("main", tip, snap, None, &Took::default())
                    .unwrap(),
            );
            assert!(ws.unmoved_since_mirror("main").unwrap(), "{format}");
            assert_eq!(ws.mirror_recorded_tip("main").unwrap(), Some(tip));
            assert_eq!(
                ws.mirror_recorded_branch().unwrap().as_deref(),
                Some("main")
            );
            assert_eq!(
                ws.mirror_recorded_head().unwrap(),
                Some(Head::Branch("main".into()))
            );
            // The archive is the IDE's bookkeeping, and nobody's.
            assert_eq!(
                git(dir.path(), &["log", "-1", "--format=%an <%ae>", MIRROR_REF]),
                format!("{} <{}>", crate::NOBODY_NAME, crate::NOBODY_EMAIL)
            );
            fs::write(dir.path().join("c.txt"), "mine\n").unwrap();
            commit(dir.path(), &["c.txt"], "the folder's own");
            assert!(!ws.unmoved_since_mirror("main").unwrap());
            assert!(!ws.unmoved_since_mirror("elsewhere").unwrap());
        }
    }

    /// A baseline written before the tip was recorded is judged by its
    /// tree: the folder's working copy, which only ADDS untracked files to
    /// the tip it was written at.
    #[test]
    fn a_baseline_without_a_tip_is_judged_by_its_tree() {
        for format in FORMATS {
            let (dir, ws) = repo(format);
            fs::write(dir.path().join("a.txt"), "one\n").unwrap();
            commit(dir.path(), &["a.txt"], "first");
            // The old format: the folder with an untracked file, no Tip line.
            fs::write(dir.path().join("untracked.txt"), "loose\n").unwrap();
            let tree = ws.worktree_tree().unwrap();
            let old = cli::Git::exactly(dir.path(), None)
                .author(crate::NOBODY_NAME, crate::NOBODY_EMAIL)
                .run_with_input(
                    &["commit-tree", tree.as_str()],
                    format!("{RECORDED_ON}refs/heads/main\n\nThe folder as the IDE last wrote it.")
                        .as_bytes(),
                )
                .unwrap();
            let old = String::from_utf8(old).unwrap();
            git(dir.path(), &["update-ref", MIRROR_REF, old.trim()]);
            assert!(ws.unmoved_since_mirror("main").unwrap(), "{format}");
            fs::write(dir.path().join("a.txt"), "changed\n").unwrap();
            commit(dir.path(), &["a.txt"], "moved");
            assert!(!ws.unmoved_since_mirror("main").unwrap());
        }
    }

    /// Both ways in one pass: a file dropped into the folder goes to the
    /// checkout, and the checkout's edit elsewhere comes in, neither
    /// waiting on the other (docs/SYNC.md, P3).
    #[test]
    fn a_file_dropped_in_here_goes_out_as_the_checkouts_edit_comes_in() {
        for format in FORMATS {
            let (dir, ws, main) = agreed(format);
            fs::write(dir.path().join("dropped.txt"), "mine\n").unwrap();
            let (tip, snap) = checkout_state(dir.path(), |vm| {
                fs::write(vm.join("a.txt"), "the vm moved on\n").unwrap();
            });
            let took = Took::default();
            let pass = done(ws.mirror_from(&main, tip, snap, None, &took).unwrap());
            assert_eq!((pass.sent, pass.received, pass.missed), (1, 1, 0));
            assert_eq!(
                took.sent(),
                vec![("dropped.txt".into(), Some("mine\n".into()))]
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("a.txt")).unwrap(),
                "the vm moved on\n"
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("dropped.txt")).unwrap(),
                "mine\n"
            );
            // The checkout as it now is: the two agree, and nothing moves.
            let (tip, snap) = checkout_state(dir.path(), |vm| {
                fs::write(vm.join("a.txt"), "the vm moved on\n").unwrap();
                fs::write(vm.join("dropped.txt"), "mine\n").unwrap();
            });
            let took = Took::default();
            assert_eq!(
                done(ws.mirror_from(&main, tip, snap, None, &took).unwrap()),
                Pass::default()
            );
            assert!(took.sent().is_empty());
        }
    }

    /// What goes to the checkout carries the folder's bits and links as
    /// they are: an executable file as executable, and a link as its
    /// target, never the file it points at.
    #[test]
    fn an_executable_and_a_link_go_out_as_they_are() {
        for format in FORMATS {
            let (dir, ws, main) = agreed(format);
            let run = dir.path().join("run.sh");
            fs::write(&run, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink("a.txt", dir.path().join("link")).unwrap();
            let (tip, snap) = checkout_state(dir.path(), |_| {});
            let took = Took::default();
            done(ws.mirror_from(&main, tip, snap, None, &took).unwrap());
            let sends = took.sends.borrow();
            let by_path = |p: &str| {
                sends
                    .iter()
                    .find(|s| s.change.path == Path::new(p))
                    .unwrap()
                    .change
                    .clone()
            };
            let run = by_path("run.sh");
            assert!(run.executable && !run.link, "{format}");
            let link = by_path("link");
            assert!(link.link, "{format}");
            assert_eq!(link.content.as_deref(), Some(&b"a.txt"[..]));
        }
    }

    /// A path both sides changed, differently, is written on neither and
    /// asked about, while everything else still goes; and the answer
    /// writes the paths it was about and no others (P2).
    #[test]
    fn the_same_path_changed_on_both_sides_is_asked_about() {
        for format in FORMATS {
            let (dir, ws, main) = agreed(format);
            fs::write(dir.path().join("a.txt"), "edited in the folder\n").unwrap();
            fs::write(dir.path().join("new.txt"), "unasked\n").unwrap();
            let checkout = |vm: &Path| {
                fs::write(vm.join("a.txt"), "edited in the vm\n").unwrap();
            };
            let (tip, snap) = checkout_state(dir.path(), checkout);
            let took = Took::default();
            let pass = done(ws.mirror_from(&main, tip, snap, None, &took).unwrap());
            assert_eq!(pass.conflicts, vec![PathBuf::from("a.txt")], "{format}");
            assert_eq!(
                took.sent(),
                vec![("new.txt".into(), Some("unasked\n".into()))]
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("a.txt")).unwrap(),
                "edited in the folder\n",
                "never written over on a guess"
            );

            // Answered: keep Personal's, for a.txt.
            let resolve = Resolve {
                keep: Side::Checkout,
                paths: [PathBuf::from("a.txt")].into(),
            };
            let (tip, snap) = checkout_state(dir.path(), |vm| {
                checkout(vm);
                fs::write(vm.join("new.txt"), "unasked\n").unwrap();
            });
            let took = Took::default();
            let pass = done(
                ws.mirror_from(&main, tip, snap, Some(&resolve), &took)
                    .unwrap(),
            );
            assert!(pass.conflicts.is_empty(), "{pass:?}");
            assert!(took.sent().is_empty());
            assert_eq!(
                fs::read_to_string(dir.path().join("a.txt")).unwrap(),
                "edited in the vm\n"
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("new.txt")).unwrap(),
                "unasked\n"
            );
        }
    }

    /// Saved again before the checkout's snapshot came back with the first
    /// save: the folder's to send, never a conflict with itself (P6).
    #[test]
    fn a_second_save_after_a_send_is_the_folders_not_a_conflict() {
        for format in FORMATS {
            let (dir, ws, main) = agreed(format);
            fs::write(dir.path().join("a.txt"), "v1\n").unwrap();
            let (tip, snap) = checkout_state(dir.path(), |_| {});
            let took = Took::default();
            done(ws.mirror_from(&main, tip, snap, None, &took).unwrap());
            assert_eq!(took.sent(), vec![("a.txt".into(), Some("v1\n".into()))]);

            fs::write(dir.path().join("a.txt"), "v2\n").unwrap();
            let (tip, snap) = checkout_state(dir.path(), |vm| {
                fs::write(vm.join("a.txt"), "v1\n").unwrap();
            });
            let took = Took::default();
            let pass = done(ws.mirror_from(&main, tip, snap, None, &took).unwrap());
            assert!(pass.conflicts.is_empty(), "{pass:?}");
            assert_eq!(took.sent(), vec![("a.txt".into(), Some("v2\n".into()))]);
        }
    }

    /// A file dropped in, sent, and renamed before the two agree: the
    /// rename goes out whole — the new name and the old one's removal — and
    /// the checkout's copy under the old name is never written back (P5).
    #[test]
    fn a_file_renamed_after_it_was_sent_is_not_written_back() {
        for format in FORMATS {
            let (dir, ws, main) = agreed(format);
            fs::write(dir.path().join("activity.qfx"), "statement\n").unwrap();
            let (tip, snap) = checkout_state(dir.path(), |_| {});
            done(
                ws.mirror_from(&main, tip, snap, None, &Took::default())
                    .unwrap(),
            );

            // Renamed here; the checkout has the file under its first name.
            fs::rename(dir.path().join("activity.qfx"), dir.path().join("amex.qfx")).unwrap();
            let (tip, snap) = checkout_state(dir.path(), |vm| {
                fs::write(vm.join("activity.qfx"), "statement\n").unwrap();
            });
            let took = Took::default();
            done(ws.mirror_from(&main, tip, snap, None, &took).unwrap());
            assert_eq!(
                took.sent(),
                vec![
                    ("activity.qfx".into(), None),
                    ("amex.qfx".into(), Some("statement\n".into()))
                ]
            );

            // The checkout took both, and the two agree.
            let (tip, snap) = checkout_state(dir.path(), |vm| {
                fs::write(vm.join("amex.qfx"), "statement\n").unwrap();
            });
            done(
                ws.mirror_from(&main, tip, snap, None, &Took::default())
                    .unwrap(),
            );
            assert!(
                !dir.path().join("activity.qfx").exists(),
                "not written back"
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("amex.qfx")).unwrap(),
                "statement\n"
            );
        }
    }

    /// A save the user makes after the pass observed the folder, and
    /// before its write to that path lands, is kept: the write checks the
    /// folder at the last moment, does not land, and the next pass finds
    /// the two sides both changed (P1).
    #[test]
    fn a_save_during_the_pass_is_never_written_over() {
        for format in FORMATS {
            let (dir, ws, main) = agreed(format);
            // Something to send, so the checkout's side runs — which is the
            // moment between the pass's decision and its writes here.
            fs::write(dir.path().join("dropped.txt"), "mine\n").unwrap();
            let checkout = |vm: &Path| {
                fs::write(vm.join("a.txt"), "from the vm\n").unwrap();
            };
            let (tip, snap) = checkout_state(dir.path(), checkout);
            let took = Took::default();
            let saved = dir.path().join("a.txt");
            *took.during.borrow_mut() = Some(Box::new(move || {
                fs::write(&saved, "saved meanwhile\n").unwrap();
            }));
            let pass = done(ws.mirror_from(&main, tip, snap, None, &took).unwrap());
            assert_eq!(
                (pass.sent, pass.received, pass.missed),
                (1, 0, 1),
                "{format}"
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("a.txt")).unwrap(),
                "saved meanwhile\n"
            );
            let (tip, snap) = checkout_state(dir.path(), |vm| {
                checkout(vm);
                fs::write(vm.join("dropped.txt"), "mine\n").unwrap();
            });
            let pass = done(
                ws.mirror_from(&main, tip, snap, None, &Took::default())
                    .unwrap(),
            );
            assert_eq!(pass.conflicts, vec![PathBuf::from("a.txt")]);
            assert_eq!(
                fs::read_to_string(dir.path().join("a.txt")).unwrap(),
                "saved meanwhile\n"
            );
        }
    }

    #[test]
    fn a_branch_the_user_switched_to_here_pauses_the_mirror() {
        for format in FORMATS {
            let (dir, ws, main) = agreed(format);
            git(dir.path(), &["branch", "mine"]);
            git(dir.path(), &["symbolic-ref", "HEAD", "refs/heads/mine"]);
            fs::write(dir.path().join("a.txt"), "on my branch\n").unwrap();
            let (tip, snap) = checkout_state(dir.path(), |_| {});
            assert!(matches!(
                ws.mirror_from(&main, tip, snap, None, &Took::default())
                    .unwrap(),
                Mirror::Paused { .. }
            ));
            assert_eq!(
                fs::read_to_string(dir.path().join("a.txt")).unwrap(),
                "on my branch\n"
            );
            assert_eq!(ws.checked_out(), Some(Head::Branch("mine".into())));
        }
    }

    /// A merge in progress in the folder pauses the mirror, and nothing is
    /// written; git's own files say so, as `git status` reads them.
    #[test]
    fn a_merge_in_progress_pauses_the_mirror() {
        for format in FORMATS {
            let (dir, ws, main) = agreed(format);
            let head = git(dir.path(), &["rev-parse", "HEAD"]);
            fs::write(dir.path().join(".git/MERGE_HEAD"), format!("{head}\n")).unwrap();
            let (tip, snap) = checkout_state(dir.path(), |vm| {
                fs::write(vm.join("a.txt"), "from the vm\n").unwrap();
            });
            let outcome = ws
                .mirror_from(&main, tip, snap, None, &Took::default())
                .unwrap();
            assert!(
                matches!(&outcome, Mirror::Paused { reason } if reason.starts_with("a merge")),
                "{format}: {outcome:?}"
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("a.txt")).unwrap(),
                "one\n"
            );
        }
    }

    /// Personal detached at a commit — any commit-ish that is not a branch
    /// — puts the folder there too, detached, its working copy Personal's,
    /// and the mirror records that position as where the two agree.
    #[test]
    fn a_detached_checkout_detaches_the_folder() {
        for format in FORMATS {
            let (dir, ws) = repo(format);
            fs::write(dir.path().join("a.txt"), "one\n").unwrap();
            let first = commit(dir.path(), &["a.txt"], "first");
            let (tip, snap) = checkout_state(dir.path(), |_| {});
            done(
                ws.mirror_from("main", tip, snap, None, &Took::default())
                    .unwrap(),
            );

            let (tip2, snap2) = checkout_state(dir.path(), |vm| {
                fs::write(vm.join("b.txt"), "two\n").unwrap();
                commit(vm, &["b.txt"], "second");
                git(vm, &["checkout", "-q", "--detach", first.as_str()]);
                fs::write(vm.join("a.txt"), "edited while detached\n").unwrap();
            });
            assert_eq!(tip2, first);
            done(
                ws.mirror_detached_within(tip2, snap2, None, &Took::default(), &|_| None)
                    .unwrap(),
            );
            assert_eq!(ws.checked_out(), Some(Head::Commit(first)), "{format}");
            assert_eq!(
                ws.mirror_recorded_head().unwrap(),
                Some(Head::Commit(first))
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("a.txt")).unwrap(),
                "edited while detached\n"
            );
            assert!(!dir.path().join("b.txt").exists());
            // Again: nothing to do, and a detached folder is not a paused one.
            assert_eq!(
                done(
                    ws.mirror_detached_within(tip2, snap2, None, &Took::default(), &|_| None)
                        .unwrap()
                ),
                Pass::default()
            );
            // And the folder following Personal back onto main is recorded
            // as a switch the two agree on.
            git(dir.path(), &["switch", "-q", "main"]);
            ws.record_followed(&Head::Branch("main".into()), Some(first))
                .unwrap();
            assert_eq!(
                ws.mirror_recorded_head().unwrap(),
                Some(Head::Branch("main".into()))
            );
            ws.record_followed(&Head::Commit(first), Some(tip2))
                .unwrap();
            assert_eq!(
                ws.mirror_recorded_head().unwrap(),
                Some(Head::Commit(first))
            );
        }
    }

    /// A directory the checkout held untracked, and the folder then came to
    /// ignore, is never sent to the checkout as deleted: the files are
    /// still in the folder, and ignored paths are not the mirror's in either
    /// direction (2026-10-04: a Drupal install deleted from Personal).
    #[test]
    fn what_the_folder_ignores_is_never_sent_as_deleted() {
        for format in FORMATS {
            let (dir, ws, main) = agreed(format);
            let installed = |vm: &Path| {
                fs::create_dir_all(vm.join("dep/sub")).unwrap();
                fs::write(vm.join("dep/sub/x.txt"), "installed\n").unwrap();
            };
            let (tip, snap) = checkout_state(dir.path(), installed);
            done(
                ws.mirror_from(&main, tip, snap, None, &Took::default())
                    .unwrap(),
            );
            assert!(dir.path().join("dep/sub/x.txt").exists());

            fs::write(dir.path().join(".gitignore"), "/dep/\n").unwrap();
            let (tip, snap) = checkout_state(dir.path(), installed);
            let took = Took::default();
            done(ws.mirror_from(&main, tip, snap, None, &took).unwrap());
            assert_eq!(
                took.sent(),
                vec![(".gitignore".into(), Some("/dep/\n".into()))],
                "{format}"
            );
            assert!(dir.path().join("dep/sub/x.txt").exists());
        }
    }

    #[test]
    fn heads_read_as_git_writes_them() {
        for oid in ["0123456789abcdef0123456789abcdef01234567", &"ab".repeat(32)] {
            assert_eq!(
                Head::parse("ref: refs/heads/main\n"),
                Some(Head::Branch("main".into()))
            );
            assert_eq!(
                Head::parse(&format!("{oid}\n")),
                Some(Head::Commit(Oid::parse(oid).unwrap()))
            );
            let detached = Head::Commit(Oid::parse(oid).unwrap());
            assert_eq!(detached.commitish(), oid);
            assert_eq!(detached.describe(), format!("the commit {}", &oid[..7]));
        }
    }

    #[test]
    fn a_snapshot_of_another_commit_is_stale() {
        for format in FORMATS {
            let (dir, ws) = repo(format);
            fs::write(dir.path().join("a.txt"), "one\n").unwrap();
            commit(dir.path(), &["a.txt"], "first");
            let (_, old_snap) = checkout_state(dir.path(), |vm| {
                fs::write(vm.join("a.txt"), "dirty\n").unwrap();
            });
            let (new_tip, _) = checkout_state(dir.path(), |vm| {
                fs::write(vm.join("b.txt"), "two\n").unwrap();
                commit(vm, &["b.txt"], "second");
            });
            assert_eq!(
                ws.mirror_from("main", new_tip, old_snap, None, &Took::default())
                    .unwrap(),
                Mirror::Stale,
                "{format}"
            );
        }
    }

    #[test]
    fn a_pass_the_disk_cannot_take_writes_nothing() {
        for format in FORMATS {
            let (dir, ws, main) = agreed(format);
            fs::write(dir.path().join("dropped.txt"), "mine\n").unwrap();
            let (tip, snap) = checkout_state(dir.path(), |vm| {
                fs::write(vm.join("big.bin"), vec![7u8; 4096]).unwrap();
            });
            let asked = std::cell::Cell::new(0u64);
            let took = Took::default();
            let result = ws
                .mirror_from_within(&main, tip, snap, None, &took, &|bytes| {
                    asked.set(bytes);
                    Some("no room".into())
                })
                .unwrap();
            assert_eq!(
                result,
                Mirror::Paused {
                    reason: "no room".into()
                }
            );
            assert_eq!(asked.get(), 4096, "the bytes the pass would write");
            assert!(!dir.path().join("big.bin").exists());
            assert!(took.sent().is_empty(), "nor anything sent");
        }
    }

    #[test]
    fn a_directory_the_checkout_made_a_file_is_replaced() {
        for format in FORMATS {
            let (dir, ws) = repo(format);
            fs::create_dir_all(dir.path().join("a")).unwrap();
            fs::write(dir.path().join("a/b"), "inside\n").unwrap();
            commit(dir.path(), &["a/b"], "first");
            let (tip, snap) = checkout_state(dir.path(), |_| {});
            done(
                ws.mirror_from("main", tip, snap, None, &Took::default())
                    .unwrap(),
            );

            let (tip2, snap2) = checkout_state(dir.path(), |vm| {
                fs::remove_dir_all(vm.join("a")).unwrap();
                fs::write(vm.join("a"), "a file now\n").unwrap();
            });
            let pass = done(
                ws.mirror_from("main", tip2, snap2, None, &Took::default())
                    .unwrap(),
            );
            assert_eq!((pass.received, pass.missed), (2, 0), "{format}: {pass:?}");
            assert_eq!(
                fs::read_to_string(dir.path().join("a")).unwrap(),
                "a file now\n"
            );
            let strays: Vec<_> = fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".taste-mirror"))
                .collect();
            assert!(strays.is_empty(), "no staging file is left behind");
            // And the archive holds the file where the directory was.
            let archived = git(dir.path(), &["ls-tree", "-r", "--name-only", MIRROR_REF]);
            assert_eq!(archived.lines().collect::<Vec<_>>(), ["a"]);
        }
    }

    /// A directory with nothing in it is nothing to git, so the plan
    /// writes the checkout's file of that name as onto an empty path; the
    /// directory gives way rather than missing that write on every pass.
    #[test]
    fn an_empty_directory_here_gives_way_to_the_checkouts_file() {
        for format in FORMATS {
            let (dir, ws, main) = agreed(format);
            fs::create_dir_all(dir.path().join("e/inner")).unwrap();
            let (tip, snap) = checkout_state(dir.path(), |vm| {
                fs::write(vm.join("e"), "a file there\n").unwrap();
            });
            let pass = done(
                ws.mirror_from(&main, tip, snap, None, &Took::default())
                    .unwrap(),
            );
            assert_eq!((pass.received, pass.missed), (1, 0), "{format}: {pass:?}");
            assert_eq!(
                fs::read_to_string(dir.path().join("e")).unwrap(),
                "a file there\n"
            );
        }
    }

    #[test]
    fn a_tree_path_outside_the_folder_is_refused() {
        let (_dir, ws) = repo("sha1");
        assert!(ws.checked_path(Path::new("../escape")).is_err());
        assert!(ws.checked_path(Path::new(".git/config")).is_err());
        assert!(
            ws.checked_path(Path::new("sub/.git/config")).is_err(),
            "any component"
        );
        assert!(
            ws.checked_path(Path::new("sub/.GIT/config")).is_err(),
            "any case"
        );
        assert!(ws.checked_path(Path::new("sub/.git./config")).is_err());
        assert!(ws.checked_path(Path::new("sub/git~1/config")).is_err());
        assert!(ws.checked_path(Path::new("ok/file")).is_ok());
        assert!(ws.checked_path(Path::new("ok/.gitignore")).is_ok());
    }

    /// An ignored file is never written over; once the rule that ignored
    /// it is gone, it is an ordinary path, and the folder's version and
    /// the checkout's are two sides of it — different, so asked about,
    /// with neither sent over the other (P7).
    #[test]
    fn an_unignored_file_on_both_sides_is_asked_about_never_overwritten() {
        for format in FORMATS {
            let (dir, ws) = repo(format);
            fs::write(dir.path().join(".gitignore"), ".env\n").unwrap();
            fs::write(dir.path().join("a.txt"), "one\n").unwrap();
            commit(dir.path(), &[".gitignore", "a.txt"], "first");
            fs::write(dir.path().join(".env"), "SECRET=mine\n").unwrap();

            // The checkout un-ignores .env and writes one of its own.
            let checkout = |vm: &Path| {
                fs::write(vm.join(".gitignore"), "").unwrap();
                fs::write(vm.join(".env"), "SECRET=theirs\n").unwrap();
            };
            let (tip, snap) = checkout_state(dir.path(), checkout);
            done(
                ws.mirror_from("main", tip, snap, None, &Took::default())
                    .unwrap(),
            );
            assert_eq!(
                fs::read_to_string(dir.path().join(".env")).unwrap(),
                "SECRET=mine\n",
                "an ignored file is not written over"
            );
            // The rule is gone here too now: the two versions are a conflict.
            let (tip, snap) = checkout_state(dir.path(), checkout);
            let took = Took::default();
            let pass = done(ws.mirror_from("main", tip, snap, None, &took).unwrap());
            assert_eq!(pass.conflicts, vec![PathBuf::from(".env")], "{format}");
            assert!(took.sent().is_empty());
            assert_eq!(
                fs::read_to_string(dir.path().join(".env")).unwrap(),
                "SECRET=mine\n"
            );
        }
    }

    /// A rule taken out in the checkout takes effect here outright: what it
    /// kept in this folder alone goes to the checkout on the next pass,
    /// whether or not the rule was ever committed (David, 2026-10-09:
    /// "Honor every removal outright").
    #[test]
    fn a_removed_rule_sends_what_it_kept_here() {
        for format in FORMATS {
            let (dir, ws) = repo(format);
            fs::write(dir.path().join(".gitignore"), "").unwrap();
            fs::write(dir.path().join("a.txt"), "one\n").unwrap();
            commit(dir.path(), &[".gitignore", "a.txt"], "first");

            // Personal ignores ext/ in its working copy, uncommitted...
            let ignoring = |vm: &Path| {
                fs::write(vm.join(".gitignore"), "/ext/\n").unwrap();
            };
            let (tip, snap) = checkout_state(dir.path(), ignoring);
            done(
                ws.mirror_from("main", tip, snap, None, &Took::default())
                    .unwrap(),
            );
            fs::create_dir_all(dir.path().join("ext")).unwrap();
            fs::write(dir.path().join("ext/notes.txt"), "mine\n").unwrap();
            let (tip, snap) = checkout_state(dir.path(), ignoring);
            let took = Took::default();
            done(ws.mirror_from("main", tip, snap, None, &took).unwrap());
            assert!(took.sent().is_empty(), "ignored for now");

            // ...and takes the rule back out.
            let unignoring = |vm: &Path| {
                fs::write(vm.join(".gitignore"), "").unwrap();
            };
            let (tip, snap) = checkout_state(dir.path(), unignoring);
            done(
                ws.mirror_from("main", tip, snap, None, &Took::default())
                    .unwrap(),
            );
            let (tip, snap) = checkout_state(dir.path(), unignoring);
            let took = Took::default();
            done(ws.mirror_from("main", tip, snap, None, &took).unwrap());
            assert!(
                took.sent().iter().any(|(path, _)| path == "ext/notes.txt"),
                "{format}: {:?}",
                took.sent()
            );
            assert!(!dir.path().join(".git").join(RETIRED_HELD_FILE).exists());
        }
    }

    /// The snapshot a pass decided on is stale once that pass wrote into
    /// the checkout: decided on again, it would read the pass's own writes
    /// as the checkout changing back (TLC's SyncNotFresh).
    #[test]
    fn a_snapshot_from_before_the_passs_own_writes_is_stale() {
        for format in FORMATS {
            let (dir, ws, main) = agreed(format);
            fs::write(dir.path().join("a.txt"), "two\n").unwrap();
            let (tip, snap) = checkout_state(dir.path(), |_| {});
            let took = Took::default();
            assert_eq!(
                done(ws.mirror_from(&main, tip, snap, None, &took).unwrap()).sent,
                1
            );
            assert_eq!(ws.snapshot_written_over().unwrap(), Some(snap), "{format}");
            assert_eq!(
                ws.mirror_from(&main, tip, snap, None, &Took::default())
                    .unwrap(),
                Mirror::Stale
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("a.txt")).unwrap(),
                "two\n"
            );
            // A fresh look, holding the write, is decided as ever.
            let (tip, snap) = checkout_state(dir.path(), |vm| {
                fs::write(vm.join("a.txt"), "two\n").unwrap();
            });
            assert_eq!(
                done(
                    ws.mirror_from(&main, tip, snap, None, &Took::default())
                        .unwrap()
                ),
                Pass::default()
            );
            assert_eq!(ws.snapshot_written_over().unwrap(), None);
        }
    }

    /// A ref an earlier version kept beside the archive is let go at the
    /// first record.
    #[test]
    fn the_retired_sent_ref_is_deleted() {
        for format in FORMATS {
            let (dir, ws) = repo(format);
            fs::write(dir.path().join("a.txt"), "one\n").unwrap();
            let first = commit(dir.path(), &["a.txt"], "first");
            git(
                dir.path(),
                &["update-ref", RETIRED_SENT_REF, first.as_str()],
            );
            let (tip, snap) = checkout_state(dir.path(), |_| {});
            done(
                ws.mirror_from("main", tip, snap, None, &Took::default())
                    .unwrap(),
            );
            assert_eq!(ws.read_ref(RETIRED_SENT_REF).unwrap(), None, "{format}");
        }
    }

    /// The archive is the IDE's own record, and a repository whose config
    /// asks for every commit to be signed — by a program it names — has
    /// it recorded all the same, unsigned, the program never run.
    #[test]
    fn the_archive_is_recorded_unsigned_whatever_the_config_asks() {
        for format in FORMATS {
            let (dir, ws) = repo(format);
            fs::write(dir.path().join("a.txt"), "one\n").unwrap();
            commit(dir.path(), &["a.txt"], "first");
            let marker = dir.path().join("signer-ran");
            let signer = dir.path().join("signer.sh");
            fs::write(
                &signer,
                format!("#!/bin/sh\ntouch {}\nexit 1\n", marker.display()),
            )
            .unwrap();
            fs::set_permissions(&signer, fs::Permissions::from_mode(0o755)).unwrap();
            git(dir.path(), &["config", "commit.gpgSign", "true"]);
            git(
                dir.path(),
                &["config", "gpg.program", signer.to_str().unwrap()],
            );
            let (tip, snap) = checkout_state(dir.path(), |_| {});
            done(
                ws.mirror_from("main", tip, snap, None, &Took::default())
                    .unwrap(),
            );
            assert!(ws.read_ref(MIRROR_REF).unwrap().is_some(), "{format}");
            assert!(!marker.exists(), "the repository's signer ran");
        }
    }

    /// Before either side's first commit, the two working copies are
    /// mirrored as they are: a file dropped into the folder goes to the
    /// checkout and the checkout's comes here, HEAD stays on the branch with
    /// no commit, and the checkout's first commit, once the folder has
    /// taken it, leaves nothing to write.
    #[test]
    fn a_branch_with_no_commit_on_either_side_is_mirrored() {
        for format in FORMATS {
            let (dir, ws) = repo(format);
            let branch = "main".to_string();
            fs::write(dir.path().join("report.pdf"), "%PDF\n").unwrap();
            let vm = tempfile::tempdir().unwrap();
            git(
                vm.path(),
                &["init", "-q", &format!("--object-format={format}")],
            );
            fs::create_dir_all(vm.path().join(".devcontainer")).unwrap();
            fs::write(vm.path().join(".devcontainer/devcontainer.json"), "{}\n").unwrap();
            let fetch = |refspecs: &[&str]| {
                let mut args = vec!["fetch", "-q", vm.path().to_str().unwrap()];
                args.extend_from_slice(refspecs);
                git(dir.path(), &args);
            };
            let snapshot = || {
                let snap = snapshot(vm.path());
                fetch(&["+refs/taste/snapshot/*:refs/taste/snapshot/*"]);
                snap
            };
            let snap = snapshot();
            let took = Took::default();
            let pass = done(
                ws.mirror_unborn_within(&branch, snap, None, &took, &|_| None)
                    .unwrap(),
            );
            assert_eq!(
                (pass.sent, pass.received, pass.switched),
                (1, 1, false),
                "{format}"
            );
            assert_eq!(
                took.sent(),
                vec![("report.pdf".into(), Some("%PDF\n".into()))]
            );
            assert_eq!(
                fs::read_to_string(dir.path().join(".devcontainer/devcontainer.json")).unwrap(),
                "{}\n"
            );
            assert_eq!(ws.checked_out(), None, "still on a branch with no commit");

            // The checkout as it now is: the two agree, and nothing moves.
            fs::write(vm.path().join("report.pdf"), "%PDF\n").unwrap();
            let snap = snapshot();
            let took = Took::default();
            assert_eq!(
                done(
                    ws.mirror_unborn_within(&branch, snap, None, &took, &|_| None)
                        .unwrap()
                ),
                Pass::default()
            );

            // A snapshot that names a commit is not of this branch-without-one.
            commit(vm.path(), &[".devcontainer/devcontainer.json"], "first");
            let snap = snapshot();
            assert_eq!(
                ws.mirror_unborn_within(&branch, snap, None, &Took::default(), &|_| None)
                    .unwrap(),
                Mirror::Stale
            );

            // The first commit taken here, the passes after it are the usual
            // ones, and find the two already agreeing.
            fetch(&["+refs/heads/*:refs/taste/vm/*"]);
            let tip = Oid::parse(&git(vm.path(), &["rev-parse", "HEAD"])).unwrap();
            ws.adopt_first_commit(&branch, tip).unwrap();
            let took = Took::default();
            assert_eq!(
                done(ws.mirror_from(&branch, tip, snap, None, &took).unwrap()),
                Pass::default()
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("report.pdf")).unwrap(),
                "%PDF\n"
            );
            // And a folder with a commit is refused the unborn pass.
            assert!(ws
                .mirror_unborn_within(&branch, snap, None, &Took::default(), &|_| None)
                .is_err());
        }
    }

    #[test]
    fn the_base_a_snapshot_names_is_read() {
        for oid in ["0123456789abcdef0123456789abcdef01234567", &"cd".repeat(32)] {
            assert_eq!(
                snapshot_base(&format!("taste snapshot against {oid}")),
                Some(Oid::parse(oid).unwrap())
            );
        }
        assert_eq!(
            snapshot_base("taste snapshot against an unborn branch"),
            None
        );
    }

    /// A pass decides only the paths that changed while the rules hold,
    /// and every path once they change: a tracked file the archive records
    /// that a new `.gitignore` then covers is out of scope and let go (P7)
    /// — and since it is still in both working copies, unchanged, a pass
    /// over the changed paths alone would never reach it.
    #[test]
    fn a_rule_change_decides_every_path_again() {
        for format in FORMATS {
            let (dir, ws) = repo(format);
            let root = dir.path();
            fs::write(root.join("a.txt"), "a\n").unwrap();
            fs::write(root.join("b.log"), "kept\n").unwrap();
            let tip = commit(root, &["a.txt", "b.log"], "base");
            let pass = || {
                let snap = snapshot(root);
                done(
                    ws.mirror_from("main", tip, snap, None, &Took::default())
                        .unwrap(),
                );
            };
            let archived = |path: &str| {
                !git(root, &["ls-tree", "--name-only", MIRROR_REF, "--", path]).is_empty()
            };
            pass();
            assert!(archived("b.log"), "both sides hold it");
            // Nothing changed: decided over the changed paths alone, and the
            // archive is as it was.
            pass();
            assert!(archived("b.log"));
            assert!(archived("a.txt"));
            // A change of the folder's own, decided over the changed paths.
            fs::write(root.join("c.txt"), "c\n").unwrap();
            pass();
            assert!(archived("c.txt"), "{format}");
            // Ignored now, on both sides, and still tracked on both: nothing
            // about the file changed.
            fs::write(root.join(".gitignore"), "*.log\n").unwrap();
            pass();
            assert!(!archived("b.log"), "{format}: out of scope: let go");
            assert!(archived("a.txt"));
            assert!(root.join("b.log").exists(), "and never removed");
        }
    }

    /// Profiling harness (run on demand):
    /// `cargo test -p taste-git perf_mirror -- --ignored --nocapture`.
    /// A pass with nothing to do over a tree php-src's size — 28,000
    /// files in 1,000 directories, a `.gitignore` in each tenth — and the
    /// parts of it, each on its own.
    #[test]
    #[ignore]
    fn perf_mirror_pass_over_a_large_tree() {
        use std::time::Instant;
        let (dir, ws) = repo("sha1");
        let root = dir.path();
        fs::write(root.join(".gitignore"), "*.o\n/out/\n").unwrap();
        for d in 0..1000 {
            let sub = root.join(format!("ext/m{}/d{d}", d % 40));
            fs::create_dir_all(&sub).unwrap();
            if d % 10 == 0 {
                fs::write(sub.join(".gitignore"), "*.lo\n").unwrap();
            }
            for f in 0..28 {
                fs::write(sub.join(format!("f{f}.c")), format!("int f{d}_{f};\n")).unwrap();
            }
        }
        let tip = commit(root, &["."], "base");
        let time = |what: &str, f: &mut dyn FnMut()| {
            let start = Instant::now();
            f();
            println!("{what}: {:?}", start.elapsed());
        };
        let first = snapshot(root);
        time("first pass (records the archive)", &mut || {
            done(
                ws.mirror_from("main", tip, first, None, &Took::default())
                    .unwrap(),
            );
        });
        let second = snapshot(root);
        time("a pass with nothing to do", &mut || {
            done(
                ws.mirror_from("main", tip, second, None, &Took::default())
                    .unwrap(),
            );
        });
        time("  the folder's working tree", &mut || {
            ws.worktree_tree().unwrap();
        });
        time("  the folder's sync rules", &mut || {
            ws.sync_rules().unwrap();
        });
        let target = ws.commit_named(second).unwrap().tree;
        time("  the snapshot's rules", &mut || {
            crate::sync_ignored::tree_rules(ws.git(), target).unwrap();
        });
        let mut all = Entries::new();
        time("  one tree's entries", &mut || {
            all = ws.entries(target).unwrap();
        });
        let rules = ws.sync_rules().unwrap();
        time("  every path's scope in the folder", &mut || {
            ws.ignored_unsynced_among(all.keys().map(PathBuf::as_path), &rules)
                .unwrap();
        });
        let (_, ignores) = crate::sync_ignored::tree_rules(ws.git(), target).unwrap();
        time("  every path's scope in the snapshot", &mut || {
            for path in all.keys() {
                ignores.ignored(path);
            }
        });
        time("  the archive's tree, rebuilt", &mut || {
            ws.tree_updated(target, &Entries::new(), &all).unwrap();
        });
        println!("{} paths", all.len());
    }
}
