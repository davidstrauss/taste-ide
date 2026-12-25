//! The sync, simulated: whole passes of the real folder-and-Personal sync
//! (`peer::sync_primary_peer_with`, both ways) between two repositories on
//! this machine, the VM's end stood in for by an ssh that runs git's far
//! end here, driven by a seeded schedule of what people and agents do —
//! writes, removals, renames of files and directories, a file becoming a
//! directory, symbolic links, the executable bit, edits and commits inside
//! a submodule, changes to `.gitignore` and to the `taste-sync` attribute,
//! branch switches, and commits on both sides at once — with those edits
//! made at every step of a pass, passes stopped partway, and writes made
//! to fail (docs/SYNC.md → "Making it hold", layer 3).
//!
//! What is checked is the specification, against what the actors did
//! rather than what the sync recorded:
//!
//! - **P1 by a ledger.** Every version an actor writes records what it
//!   replaced on its side. At the end every version ever written must be
//!   held — in a working copy, in a commit a branch reaches on either side
//!   (or in either side's submodule), or in a stash — or have been
//!   replaced, through that chain, by one that is. A resolved conflict, and
//!   a divergence the user merges, record the user's choice as that
//!   replacement.
//! - **Nothing the actors did not write** is in either working copy.
//! - **P4.** Left quiet, with every conflict answered and every divergence
//!   merged, the two sides hold the same files, modes, and links at every
//!   path in scope, are on the same branch at the same commit, with their
//!   submodules at the same commit, and a further pass writes nothing.
//! - **P7.** The always-ignored file on each side is that side's own.
//!
//! A seed of [`LIFECYCLES`] or more also closes the IDE and opens it again,
//! several times: the close's look as the VM answers it, what runs on after
//! and what the user does to the folder meanwhile — `.git` made again, in
//! either object format, or cloned afresh — the VM still up, shut down and
//! confirmed, or given up for room and its checkout placed anew. One of
//! [`RARITIES`] or more also comes to what those seldom do.
//!
//! A failure prints its seed and the schedule that led to it;
//! `TASTE_SYNC_SIM_SEED=<seed>` replays that one. The default run is a few
//! seeds; `cargo test -p taste-devcontainer sim_ -- --ignored` runs
//! `TASTE_SYNC_SIM_SEEDS` of them (default 50).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use std::io;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;

use taste_core::files::{Entry, ExecOutput, Files, RemoteFiles, Stat};

use crate::keys::Keys;
use crate::peer::{sync_primary_peer_with, PeerSync, Resolve, Side};
use crate::provision::{Vm, VmState};

/// Seeds from here on close the IDE and open it again; those before keep
/// the schedules they have always made.
const LIFECYCLES: u64 = 1_000_000;

/// Seeds from here on also do what those hardly ever came to, or never: the
/// IDE gone partway through the folder's win, a merge left under way in
/// Personal, and a submodule the user takes out of the index alone. Their
/// own number, so the ones that failed before replay as they failed.
const RARITIES: u64 = 2_000_000;

/// splitmix64: small, fast, and the same sequence from the same seed on
/// every machine, which is what replaying a seed needs.
struct Rng(Cell<u64>);

impl Rng {
    fn next(&self) -> u64 {
        let mut z = self.0.get().wrapping_add(0x9e37_79b9_7f4a_7c15);
        self.0.set(z);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn chance(&self, percent: u64) -> bool {
        self.next() % 100 < percent
    }

    fn pick<'a, T>(&self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Where {
    Folder,
    Checkout,
}

impl Where {
    fn dir(self) -> &'static str {
        match self {
            Where::Folder => "folder",
            Where::Checkout => "checkout",
        }
    }
}

/// A version of a path: its bytes and executable bit — a link's as "link
/// -> <target>" — or nothing there.
type Version = Option<(String, bool)>;

/// The paths the actors write: `a` and `a/q` so a file and a directory
/// meet; `d` and `d2` so a directory can be renamed onto a name with none;
/// `ign/f` under a rule the actors take in and out; and the submodule's.
/// One of them named as git quotes a name: a script that reads git's list
/// of paths a line at a time takes the quoted form for the path.
const PATHS: [&str; 11] = [
    "a",
    "b",
    "a/q",
    "d/x",
    "d/é \"y\"",
    "d/e/z",
    "d2/x",
    "c",
    "ign/f",
    "tpl/lib.txt",
    "tpl/n.txt",
];
/// Where links go: paths that are never a directory, so an actor's write
/// never travels through one.
const LINKS: [&str; 2] = ["b", "c"];
const IGNORED: &str = "build.log";
const SUB: &str = "tpl";
/// Three, so the two sides can each move to a different one: a position
/// both changed, which the sync says and leaves to the user.
const BRANCHES: [&str; 3] = ["main", "topic", "spike"];

/// A version as the ledger knows it: its bytes, the mode left out — git
/// merges a change of bytes on one side with a change of mode on the
/// other, cleanly, into a version neither wrote whole, and the mode is
/// held to agreeing by P4.
fn bytes_of(version: Version) -> Version {
    version.map(|(text, _)| (text, false))
}

/// How an operation of a pass fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// That one fails, having done nothing, and the next work.
    Once,
    /// The VM is out of reach from here to the end of the pass.
    Dead,
    /// It is done, and the word of it lost.
    Unsaid,
    /// A script is killed at one of its gits.
    Killed,
    /// One git of a script's fails, having done nothing, and its next work.
    Failed,
}

/// What an operation is asked of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    HostGit,
    Files,
    Script,
}

/// The fault a pass is to meet: the `left`th operation it makes from now —
/// a git of the host's, or anything asked of the files service — fails by
/// `kind`. One a pass, so a schedule that breaks names what broke it.
#[derive(Debug, Default)]
struct Faults {
    left: AtomicI64,
    /// The folder's win alone, of all the scripts.
    win_alone: AtomicBool,
    kind: tracing_mutex::stdsync::Mutex<Option<Fault>>,
    dead: AtomicBool,
    /// A file whose being there tells the stand-in ssh the same.
    dead_mark: PathBuf,
    /// What failed, for the schedule's log.
    met: tracing_mutex::stdsync::Mutex<Option<String>>,
}

impl Faults {
    fn arm(&self, kind: Fault, left: i64) {
        *self.kind.lock().unwrap() = Some(kind);
        self.left.store(left, Ordering::SeqCst);
    }

    /// Off, and what was met, if anything was.
    fn disarm(&self) -> Option<String> {
        self.win_alone.store(false, Ordering::SeqCst);
        *self.kind.lock().unwrap() = None;
        self.dead.store(false, Ordering::SeqCst);
        let _ = std::fs::remove_file(&self.dead_mark);
        self.met.lock().unwrap().take()
    }

    fn due(&self, asked: Asked, what: impl FnOnce() -> String) -> Option<Fault> {
        let kind = (*self.kind.lock().unwrap())?;
        // Counted among those it can happen to.
        match kind {
            Fault::Killed | Fault::Failed if asked != Asked::Script => return None,
            Fault::Unsaid if asked == Asked::HostGit => return None,
            _ => {}
        }
        let what = what();
        if self.win_alone.load(Ordering::SeqCst) && !what.contains("taste-folder-wins") {
            return None;
        }
        if self.left.fetch_sub(1, Ordering::SeqCst) != 1 {
            return None;
        }
        *self.met.lock().unwrap() = Some(format!("{kind:?}: {what}"));
        if kind == Fault::Dead {
            self.dead.store(true, Ordering::SeqCst);
            let _ = std::fs::write(&self.dead_mark, "");
        }
        Some(kind)
    }
}

/// The files service, failing as [`Faults`] says.
#[derive(Debug)]
struct Faulty {
    keeper: Arc<crate::keeper::Keeper>,
    faults: Arc<Faults>,
    /// Where the git that kills its script is, and the count it reads.
    killer: PathBuf,
    count: PathBuf,
}

impl Faulty {
    fn meet<T>(
        &self,
        what: &str,
        path: &Path,
        ask: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        let gone = || io::Error::new(io::ErrorKind::ConnectionReset, "the files service is gone");
        if self.faults.dead.load(Ordering::SeqCst) {
            return Err(gone());
        }
        match self
            .faults
            .due(Asked::Files, || format!("{what} {}", path.display()))
        {
            None => ask(),
            Some(Fault::Unsaid) => ask().and(Err(gone())),
            Some(_) => Err(gone()),
        }
    }
}

impl RemoteFiles for Faulty {
    fn describe(&self) -> String {
        self.keeper.describe()
    }
    fn stat(&self, path: &Path) -> io::Result<Stat> {
        self.meet("stat", path, || self.keeper.stat(path))
    }
    fn list(&self, path: &Path) -> io::Result<Vec<Entry>> {
        self.meet("list", path, || self.keeper.list(path))
    }
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.meet("read", path, || self.keeper.read(path))
    }
    fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.meet("write", path, || self.keeper.write(path, bytes))
    }
    fn mkdir_all(&self, path: &Path) -> io::Result<()> {
        self.meet("mkdir", path, || self.keeper.mkdir_all(path))
    }
    fn remove(&self, path: &Path, recursive: bool) -> io::Result<()> {
        self.meet("remove", path, || self.keeper.remove(path, recursive))
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.meet("rename", from, || self.keeper.rename(from, to))
    }
    fn exec(&self, cwd: &Path, argv: &[String]) -> io::Result<ExecOutput> {
        let gone = || io::Error::new(io::ErrorKind::ConnectionReset, "the files service is gone");
        if self.faults.dead.load(Ordering::SeqCst) {
            return Err(gone());
        }
        let name = argv.get(3).filter(|_| argv[0] == "sh").unwrap_or(&argv[0]);
        match self.faults.due(Asked::Script, || {
            format!("exec {name} in {}", cwd.display())
        }) {
            None => self.keeper.exec(cwd, argv),
            Some(Fault::Unsaid) => self.keeper.exec(cwd, argv).and(Err(gone())),
            Some(kind @ (Fault::Killed | Fault::Failed)) => {
                // In a session of its own, which is what the kill ends.
                let mut killed: Vec<String> = ["setsid", "-w", "env"].map(String::from).into();
                killed.push(format!(
                    "PATH={}:{}",
                    self.killer.display(),
                    std::env::var("PATH").unwrap_or_default()
                ));
                killed.push(format!("TASTE_KILL_COUNT={}", self.count.display()));
                if kind == Fault::Failed {
                    killed.push("TASTE_GIT_FAILS=1".into());
                }
                killed.extend(argv.iter().cloned());
                let out = self.keeper.exec(cwd, &killed);
                // A script with fewer gits than the count met nothing.
                let left = std::fs::read_to_string(&self.count).unwrap_or_default();
                if left.trim().parse::<i64>().is_ok_and(|n| n >= 0) {
                    *self.faults.met.lock().unwrap() = None;
                }
                out
            }
            Some(_) => Err(gone()),
        }
    }
}

/// A git at `at` that stops the script it is run by at the run
/// `$TASTE_KILL_COUNT` holds, counted from 0: killed with its whole
/// session, as a VM stopped under a script leaves it, or — with
/// `$TASTE_GIT_FAILS` — that one failing, having done nothing. The real
/// git is the next in PATH.
pub(crate) fn a_git_that_stops(at: &Path) {
    std::fs::write(
        at,
        "#!/bin/sh\nn=$(cat \"$TASTE_KILL_COUNT\")\necho $((n-1)) >\"$TASTE_KILL_COUNT\"\n\
         if [ \"$n\" = 0 ]; then\n\
         [ -n \"${TASTE_GIT_FAILS:-}\" ] || kill -9 0\n\
         echo \"fatal: failed by the simulation: git $*\" >&2; exit 128\nfi\n\
         PATH=${PATH#*:} exec git \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Marks a pass stopped on purpose; raised with `resume_unwind`, which
/// skips the panic hook, so a deliberate crash prints nothing.
struct Crash;

struct World {
    root: tempfile::TempDir,
    rng: Rng,
    seed: u64,
    vm: Vm,
    keys: Keys,
    /// The checkout as the sync reaches it: through the files service, held
    /// to what its container may do.
    files: Files,
    /// The fault the pass under way is to meet.
    faults: Arc<Faults>,
    /// Drawn from a stream of its own, so a seed's schedule of acts is the
    /// same with faults and without.
    fault_rng: Rng,
    /// Drawn from a stream of its own as well: when the IDE closes, and
    /// what is done to the two while it is.
    life_rng: Rng,
    /// And what only the seeds from [`RARITIES`] on do.
    rare_rng: Rng,
    /// The next pass is the one the IDE is gone in the middle of.
    win_stops: Cell<bool>,
    /// Versions the user threw away with the repository that held them:
    /// `.git` deleted, or the folder cloned afresh over its edits.
    thrown: RefCell<HashSet<(PathBuf, Version)>>,
    /// For each path, each version an actor wrote there and the versions it
    /// replaced.
    replaced: RefCell<HashMap<(PathBuf, Version), HashSet<Version>>>,
    /// Every (path, version) an actor wrote.
    written: RefCell<Vec<(PathBuf, Version)>>,
    /// The always-ignored file's last content on each side.
    ignored: RefCell<HashMap<Where, String>>,
    n: Cell<usize>,
    log: RefCell<Vec<String>>,
    /// A folder directory refuses writes for this pass: a fault for the
    /// sync, so the actors stay out of the folder meanwhile.
    locked: Cell<bool>,
    /// Passes run, for the one in three that skips no pair
    /// (`peer::full_passes`): counted rather than drawn, so the schedule
    /// every seed makes is the one it made before the skip.
    passes: Cell<usize>,
    /// The IDE was closed and opened again: every pass may skip a quiet
    /// pair, so that a skip trusting a mark nothing watched over is what
    /// the schedule's last check judges.
    reopened: Cell<bool>,
}

impl World {
    fn new(seed: u64) -> Self {
        let root = tempfile::tempdir().unwrap();
        let ssh = root.path().join("ssh");
        std::fs::write(
            &ssh,
            // Out of reach while the files service is ([`Fault::Dead`]).
            "#!/bin/sh\n[ ! -e \"${0%/*}/dead\" ] || exit 255\n\
             for last; do :; done\nexec sh -c \"$last\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let keys = Keys::at(root.path().join("keys")).with_ssh_for_tests(&ssh);
        let vm = Vm {
            domain: format!("sim-{seed}"),
            ssh: crate::provision::SshAddr::Loopback(22),
            workspace_root: root.path().join("folder"),
            state: VmState::Running,
            cloud: None,
        };
        // The VM's side: the directory the files service's container mounts.
        let mounted = root.path().join("vm");
        std::fs::create_dir_all(&mounted).unwrap();
        let faults = Arc::new(Faults {
            dead_mark: root.path().join("dead"),
            ..Faults::default()
        });
        let killer = root.path().join("killer");
        std::fs::create_dir_all(&killer).unwrap();
        a_git_that_stops(&killer.join("git"));
        let files = Files::Remote(Arc::new(Faulty {
            keeper: crate::keeper::Keeper::in_a_vm_for_tests(&mounted),
            faults: faults.clone(),
            killer,
            count: mounted.join("kill-count"),
        }));
        let world = World {
            root,
            rng: Rng(Cell::new(seed)),
            seed,
            vm,
            keys,
            files,
            faults,
            fault_rng: Rng(Cell::new(seed ^ 0xfa17_0000_0000_0001)),
            life_rng: Rng(Cell::new(seed ^ 0x11fe_0000_0000_0001)),
            rare_rng: Rng(Cell::new(seed ^ 0x5e1d_0000_0000_0001)),
            win_stops: Cell::new(false),
            thrown: RefCell::new(HashSet::new()),
            replaced: RefCell::new(HashMap::new()),
            written: RefCell::new(Vec::new()),
            ignored: RefCell::new(HashMap::new()),
            n: Cell::new(0),
            log: RefCell::new(Vec::new()),
            locked: Cell::new(false),
            passes: Cell::new(0),
            reopened: Cell::new(false),
        };
        // The submodule's upstream.
        let upstream = world.root.path().join("upstream");
        std::fs::create_dir_all(&upstream).unwrap();
        world.git_at(&upstream, &["init", "-q", "-b", "main"]);
        std::fs::write(upstream.join("lib.txt"), "the template\n").unwrap();
        world.git_at(&upstream, &["add", "-A"]);
        world.git_at(&upstream, &["commit", "-q", "-m", "template"]);
        // The folder: a few files, the rules, and the submodule.
        std::fs::create_dir_all(world.side(Where::Folder)).unwrap();
        world.git(Where::Folder, &["init", "-q", "-b", "main"]);
        world.write_rules(Where::Folder, false, true, false);
        for path in ["a", "b", "d/x"] {
            world.write(Where::Folder, path);
        }
        world.git(
            Where::Folder,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &upstream.display().to_string(),
                SUB,
            ],
        );
        world.record_over(
            Path::new("tpl/lib.txt"),
            Some(("the template\n".into(), false)),
            None,
        );
        let modules = world.held(Where::Folder, Path::new(".gitmodules"));
        world.record_over(Path::new(".gitmodules"), modules, None);
        world.git(Where::Folder, &["add", "-A"]);
        world.git(Where::Folder, &["commit", "-q", "-m", "start"]);
        // Personal: a clone, its submodule given it by the first pass.
        let folder = world.side(Where::Folder).display().to_string();
        let checkout = world.side(Where::Checkout).display().to_string();
        world.git_at(world.root.path(), &["clone", "-q", &folder, &checkout]);
        for side in [Where::Folder, Where::Checkout] {
            world.configure(side);
        }
        world.git(
            Where::Checkout,
            &["config", "receive.denyCurrentBranch", "updateInstead"],
        );
        world
    }

    fn configure(&self, side: Where) {
        // A project that names no author, for half the seeds: the actors
        // name themselves, and the sync must not need to.
        if self.seed.is_multiple_of(2) {
            self.git(side, &["config", "user.name", "sim"]);
            self.git(side, &["config", "user.email", "sim@sim"]);
        }
        self.git(side, &["config", "protocol.file.allow", "always"]);
    }

    fn side(&self, side: Where) -> PathBuf {
        match side {
            Where::Folder => self.root.path().join("folder"),
            Where::Checkout => self.root.path().join("vm/primary"),
        }
    }

    fn say(&self, line: impl Into<String>) {
        let mut line = line.into();
        // `TASTE_SYNC_SIM_WATCH=<path>` follows one path through a
        // schedule: what each side holds there, after every line.
        if let Some(watch) = std::env::var_os("TASTE_SYNC_SIM_WATCH") {
            let path = Path::new(&watch);
            let show = |side| match self.held(side, path) {
                Some((text, exec)) => {
                    format!("{:?}{}", text.trim_end(), if exec { " +x" } else { "" })
                }
                None => "-".to_string(),
            };
            let stashes = |side| {
                self.try_git(side, &["stash", "list"])
                    .map_or(0, |s| s.lines().count())
            };
            // The submodule's pointer: in the index, in the commit.
            let pointer = |side| {
                let has = |args: &[&str]| {
                    self.try_git(side, args)
                        .is_some_and(|out| out.starts_with("160000 "))
                };
                match (
                    has(&["ls-files", "--stage", "--", SUB]),
                    has(&["ls-tree", "HEAD", "--", SUB]),
                ) {
                    (true, true) => "recorded",
                    (true, false) => "staged",
                    (false, true) => "unstaged",
                    (false, false) => "none",
                }
            };
            line = format!(
                "{line}    [{}: folder {}, checkout {}; stashes {}, {}; {SUB} {}, {}]",
                path.display(),
                show(Where::Folder),
                show(Where::Checkout),
                stashes(Where::Folder),
                stashes(Where::Checkout),
                pointer(Where::Folder),
                pointer(Where::Checkout)
            );
        }
        self.log.borrow_mut().push(line);
    }

    /// git in `dir`; `None` when it fails, which an actor's git may.
    fn try_git_at(&self, dir: &Path, args: &[&str]) -> Option<String> {
        let out = git_in(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "sim")
            .env("GIT_AUTHOR_EMAIL", "sim@sim")
            .env("GIT_COMMITTER_NAME", "sim")
            .env("GIT_COMMITTER_EMAIL", "sim@sim")
            .env("GIT_MERGE_AUTOEDIT", "no")
            .output()
            // A directory that is not there — a submodule taken out — is
            // git failing there.
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn git_at(&self, dir: &Path, args: &[&str]) -> String {
        match self.try_git_at(dir, args) {
            Some(out) => out,
            None => self.fail(&format!("git {args:?} in {} failed", dir.display())),
        }
    }

    fn git(&self, side: Where, args: &[&str]) -> String {
        self.git_at(&self.side(side), args)
    }

    fn try_git(&self, side: Where, args: &[&str]) -> Option<String> {
        self.try_git_at(&self.side(side), args)
    }

    /// What `side` holds at `path`: a file's bytes and executable bit, a
    /// link's target, or nothing (a directory there holds no version of
    /// the path).
    fn held(&self, side: Where, path: &Path) -> Version {
        let at = self.side(side).join(path);
        let meta = std::fs::symlink_metadata(&at).ok()?;
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&at).ok()?;
            return Some((format!("link -> {}", target.display()), false));
        }
        if !meta.is_file() {
            return None;
        }
        let text = std::fs::read_to_string(&at).ok()?;
        Some((text, meta.permissions().mode() & 0o111 != 0))
    }

    /// An actor's act at `path` on `side`, recorded before it is done:
    /// `version` replaces what the side holds there now.
    fn record(&self, side: Where, path: &Path, version: Version) {
        let before = bytes_of(self.held(side, path));
        self.record_over(path, version, before);
    }

    /// `version` at `path` replacing `before`, whoever made it so.
    fn record_over(&self, path: &Path, version: Version, before: Version) {
        let version = bytes_of(version);
        if before == version {
            return;
        }
        self.replaced
            .borrow_mut()
            .entry((path.to_path_buf(), version.clone()))
            .or_default()
            .insert(before);
        self.written
            .borrow_mut()
            .push((path.to_path_buf(), version));
    }

    /// Every file and link under `dir` on `side`, relative to the side's
    /// root, the repositories' own directories left out.
    fn files_under(&self, side: Where, dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![self.side(side).join(dir)];
        while let Some(at) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&at) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if entry.file_name() == ".git" {
                    continue;
                }
                match entry.file_type() {
                    Ok(t) if t.is_dir() => stack.push(path),
                    Ok(_) => out.push(path.strip_prefix(self.side(side)).unwrap().to_path_buf()),
                    Err(_) => {}
                }
            }
        }
        out.sort();
        out
    }

    /// Remove `path` on `side` as an actor would: a file or a link, or a
    /// directory and everything in it, each removal recorded.
    fn remove(&self, side: Where, path: &Path) {
        let at = self.side(side).join(path);
        let Ok(meta) = std::fs::symlink_metadata(&at) else {
            return;
        };
        if meta.is_dir() {
            for file in self.files_under(side, path) {
                self.record(side, &file, None);
            }
            let _ = std::fs::remove_dir_all(&at);
        } else {
            self.record(side, path, None);
            let _ = std::fs::remove_file(&at);
        }
    }

    /// Make room for a file at `path` on `side`: a file or a link where a
    /// directory on the way should be removed, and a directory or a link
    /// where the file goes.
    fn clear_for(&self, side: Where, path: &Path) {
        for ancestor in path.ancestors().skip(1) {
            if ancestor.as_os_str().is_empty() {
                break;
            }
            if std::fs::symlink_metadata(self.side(side).join(ancestor)).is_ok_and(|m| !m.is_dir())
            {
                self.remove(side, ancestor);
            }
        }
        let at = self.side(side).join(path);
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.is_dir() => self.remove(side, path),
            // Removed without a record: the write that follows records
            // its replacing the link.
            Ok(m) if m.file_type().is_symlink() => {
                let _ = std::fs::remove_file(&at);
            }
            _ => {}
        }
    }

    fn fresh(&self) -> usize {
        let n = self.n.get() + 1;
        self.n.set(n);
        n
    }

    /// Write a new version at `path` on `side`, its bytes unique to this
    /// write.
    fn write(&self, side: Where, path: &str) {
        let path = Path::new(path);
        let before = bytes_of(self.held(side, path));
        let exec = self
            .held(side, path)
            .is_some_and(|(t, x)| x && !t.starts_with("link -> "));
        self.clear_for(side, path);
        let text = format!(
            "v{} by the {} at {}\n",
            self.fresh(),
            side.dir(),
            path.display()
        );
        self.record_over(path, Some((text.clone(), exec)), before);
        let at = self.side(side).join(path);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(&at, text).unwrap();
        if exec {
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// Make `path` on `side` a link to a target unique to this write,
    /// which nothing need hold.
    fn link(&self, side: Where, path: &str) {
        let path = Path::new(path);
        let before = bytes_of(self.held(side, path));
        self.clear_for(side, path);
        let at = self.side(side).join(path);
        if std::fs::symlink_metadata(&at).is_ok() {
            let _ = std::fs::remove_file(&at);
        }
        let target = format!("target-{}", self.fresh());
        self.record_over(path, Some((format!("link -> {target}"), false)), before);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &at).unwrap();
    }

    /// The rules, written on `side`: `build.log` always ignored, `c` and
    /// `ign/` ignored when asked, and `ign/` synced anyway when asked —
    /// each write unique, so the ledger tells them apart.
    fn write_rules(&self, side: Where, ignore_c: bool, ignore_ign: bool, sync_ign: bool) {
        let n = self.fresh();
        let mut ignore = format!("# rules v{n}\n{IGNORED}\n");
        if ignore_c {
            ignore.push_str("c\n");
        }
        if ignore_ign {
            ignore.push_str("/ign/\n");
        }
        let attributes = if sync_ign {
            format!("# attributes v{n}\n/ign/** taste-sync\n")
        } else {
            format!("# attributes v{n}\n")
        };
        for (file, text) in [(".gitignore", ignore), (".gitattributes", attributes)] {
            let path = Path::new(file);
            self.record(side, path, Some((text.clone(), false)));
            let at = self.side(side).join(path);
            if std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir()) {
                self.remove(side, path);
            }
            std::fs::write(&at, text).unwrap();
        }
    }

    /// The object format of `side`'s repository.
    fn format(&self, side: Where) -> String {
        self.git(side, &["rev-parse", "--show-object-format"])
    }

    /// The branch `side` is on, or `None` for a detached HEAD.
    fn branch(&self, side: Where) -> Option<String> {
        self.try_git(side, &["symbolic-ref", "--short", "-q", "HEAD"])
    }

    /// Commit everything on `side`, its submodule's pointer included.
    fn commit(&self, side: Where, why: &str) -> bool {
        // An agent's git that meets a lock says so and does nothing, until
        // the pass takes away one no git holds.
        if self.side(side).join(".git/index.lock").exists() {
            self.say(format!("{}: a lock is in the way of a commit", side.dir()));
            return false;
        }
        self.git(side, &["add", "-A"]);
        if self.git(side, &["status", "--porcelain"]).is_empty() {
            return false;
        }
        self.try_git(side, &["commit", "-q", "-m", why]).is_some()
    }

    /// Whether `side` has the submodule cloned.
    fn sub_here(&self, side: Where) -> bool {
        self.side(side).join(SUB).join(".git").exists()
    }

    /// One thing an actor does on `side`, chosen by the seed.
    fn act(&self, side: Where) {
        let path = *self.rng.pick(&PATHS);
        // Inside the submodule only while it is there: a file written where
        // it was taken out would be the parent's, at a submodule's path.
        if Path::new(path).starts_with(SUB) && !self.sub_here(side) {
            return;
        }
        match self.rng.below(18) {
            0..=4 => {
                self.say(format!("{}: write {path}", side.dir()));
                self.write(side, path);
            }
            5 => {
                self.say(format!("{}: remove {path}", side.dir()));
                self.remove(side, Path::new(path));
            }
            6 => {
                let Some((text, exec)) = self.held(side, Path::new(path)) else {
                    return;
                };
                if text.starts_with("link -> ") {
                    return;
                }
                self.say(format!("{}: chmod {path} to {}", side.dir(), !exec));
                self.record(side, Path::new(path), Some((text, !exec)));
                let at = self.side(side).join(path);
                let mode = if exec { 0o644 } else { 0o755 };
                std::fs::set_permissions(&at, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            7 => {
                let to = *self.rng.pick(&PATHS);
                if Path::new(to).starts_with(SUB) && !self.sub_here(side) {
                    return;
                }
                let (from, to) = (Path::new(path), Path::new(to));
                if from == to || from.starts_with(to) || to.starts_with(from) {
                    return;
                }
                let Some(version) = self.held(side, from) else {
                    return;
                };
                // A link only where links go.
                if version.0.starts_with("link -> ") && !LINKS.iter().any(|l| Path::new(l) == to) {
                    return;
                }
                self.say(format!(
                    "{}: rename {} to {}",
                    side.dir(),
                    from.display(),
                    to.display()
                ));
                let before = bytes_of(self.held(side, to));
                self.clear_for(side, to);
                self.record_over(to, Some(version), before);
                self.record(side, from, None);
                let target = self.side(side).join(to);
                std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                std::fs::rename(self.side(side).join(from), &target).unwrap();
            }
            8 => {
                // A directory renamed whole: one rename, its files moved.
                let (from, to) = if self.rng.chance(50) {
                    ("d", "d2")
                } else {
                    ("d2", "d")
                };
                let (src, dst) = (self.side(side).join(from), self.side(side).join(to));
                if !src.is_dir() || std::fs::symlink_metadata(&dst).is_ok() {
                    return;
                }
                self.say(format!("{}: rename directory {from} to {to}", side.dir()));
                for file in self.files_under(side, Path::new(from)) {
                    let rest = file.strip_prefix(from).unwrap();
                    let version = self.held(side, &file);
                    self.record(side, &Path::new(to).join(rest), version);
                    self.record(side, &file, None);
                }
                std::fs::rename(&src, &dst).unwrap();
            }
            9 => {
                let path = *self.rng.pick(&LINKS);
                self.say(format!("{}: link {path}", side.dir()));
                self.link(side, path);
            }
            10 => {
                let (c, ign, sync) = (
                    self.rng.chance(40),
                    self.rng.chance(60),
                    self.rng.chance(40),
                );
                self.say(format!(
                    "{}: rules: ignore c {c}, ignore ign/ {ign}, sync ign/ {sync}",
                    side.dir()
                ));
                self.write_rules(side, c, ign, sync);
            }
            11 => {
                let text = format!("ignored {} on the {}\n", self.fresh(), side.dir());
                self.say(format!("{}: write {IGNORED}", side.dir()));
                std::fs::write(self.side(side).join(IGNORED), &text).unwrap();
                self.ignored.borrow_mut().insert(side, text);
            }
            12 => {
                let sub = self.side(side).join(SUB);
                if !sub.join(".git").exists() {
                    return;
                }
                self.try_git_at(&sub, &["add", "-A"]);
                if self
                    .try_git_at(&sub, &["status", "--porcelain"])
                    .is_none_or(|s| s.is_empty())
                {
                    return;
                }
                self.say(format!("{}: commit in {SUB}", side.dir()));
                self.try_git_at(&sub, &["commit", "-q", "-m", "sim"]);
            }
            13 => {
                let to = *self.rng.pick(&BRANCHES);
                if self.branch(side).as_deref() == Some(to) {
                    return;
                }
                let exists = self
                    .try_git(
                        side,
                        &["rev-parse", "-q", "--verify", &format!("refs/heads/{to}")],
                    )
                    .is_some();
                // What the switch does to the working copy is the actor's
                // act, as a merge is the user's: git replaces an ignored
                // file with the branch's tracked one without a word.
                let before = self.copy(side);
                let switched = if exists {
                    self.try_git(side, &["switch", "-q", to]).is_some()
                } else {
                    self.try_git(side, &["switch", "-q", "-c", to]).is_some()
                };
                if switched {
                    self.say(format!("{}: switch to {to}", side.dir()));
                    let after = self.copy(side);
                    for path in before.keys().chain(after.keys()) {
                        let (was, now) = (
                            before.get(path).cloned().flatten(),
                            after.get(path).cloned().flatten(),
                        );
                        self.record_over(path, now, bytes_of(was));
                    }
                }
            }
            14 => {
                // The submodule taken out, as `git rm` takes one out: its
                // files gone from the working copy, its history kept in
                // `.git/modules`. git refuses one with edits of its own.
                if !self.sub_here(side) {
                    return;
                }
                let files = self.files_under(side, Path::new(SUB));
                let versions: Vec<(PathBuf, Version)> = files
                    .iter()
                    .map(|f| (f.clone(), self.held(side, f)))
                    .collect();
                let modules = Path::new(".gitmodules");
                let declared = self.held(side, modules);
                if self.try_git(side, &["rm", "-q", SUB]).is_none() {
                    return;
                }
                self.say(format!("{}: take {SUB} out", side.dir()));
                for (file, version) in versions {
                    self.record_over(&file, None, bytes_of(version));
                }
                // git rewrites `.gitmodules` without the submodule.
                self.record_over(modules, self.held(side, modules), bytes_of(declared));
            }
            15 => {
                // Put back, in the folder: only the folder can fetch one.
                // Nor into a SHA-256 repository, whose submodules are its own
                // format.
                if side != Where::Folder || self.sub_here(side) || self.format(side) != "sha1" {
                    return;
                }
                let before = self.copy(side);
                let upstream = self.root.path().join("upstream").display().to_string();
                let added = self.try_git(
                    side,
                    &[
                        "-c",
                        "protocol.file.allow=always",
                        "submodule",
                        "add",
                        "-q",
                        "--force",
                        &upstream,
                        SUB,
                    ],
                );
                if added.is_none() {
                    return;
                }
                self.say(format!("{}: put {SUB} back", side.dir()));
                let after = self.copy(side);
                for (path, now) in &after {
                    let was = before.get(path).cloned().flatten();
                    self.record_over(path, now.clone(), bytes_of(was));
                }
            }
            _ => {
                if self.commit(side, "sim") {
                    self.say(format!("{}: commit", side.dir()));
                }
            }
        }
    }

    /// A few acts on a side the seed picks.
    fn acts(&self) {
        let side = if self.rng.chance(50) && !self.locked.get() {
            Where::Folder
        } else {
            Where::Checkout
        };
        for _ in 0..1 + self.rng.below(3) {
            self.act(side);
        }
    }

    /// One pass of the real sync. With `chaos`, the actors act at every
    /// step it reports, the pass may be stopped at any of them, and a
    /// directory in the folder may refuse writes for its length. `None`
    /// when it was stopped.
    fn pass(&self, resolve: Option<&Resolve>, chaos: bool) -> Option<PeerSync> {
        let maybe = |at: &str| {
            if !chaos {
                return;
            }
            if self.rng.chance(25) {
                self.say(format!("  during the pass, at {at}:"));
                self.acts();
            }
            if self.rng.chance(4) {
                self.say(format!("  the pass stopped at {at}"));
                std::panic::resume_unwind(Box::new(Crash));
            }
        };
        let say = |line: &str| {
            // The position protocol's own steps, always in the schedule,
            // and a pair passed over as quiet, so the tally says how often
            // the skip was taken.
            if line.starts_with("moving Personal to")
                || line.starts_with("sending this folder")
                || line.ends_with(QUIET_SKIP)
                || line.contains("making Personal this folder's")
                || line.contains("keeping Personal's old one")
                || line.contains("finishing the folder's win")
            {
                self.say(format!("  {line}"));
            }
            maybe(line)
        };
        let on_send =
            |_: usize, _: usize, path: &Path| maybe(&format!("sending {}", path.display()));
        let locked = (chaos && self.rng.chance(10))
            .then(|| self.side(Where::Folder).join(self.rng.pick(&["d", "d2"])))
            .filter(|dir| dir.is_dir());
        if let Some(dir) = &locked {
            self.say(format!("  {} refuses writes this pass", dir.display()));
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            self.locked.set(true);
        }
        // Every third pass a whole one, whatever the quiet marks say: a
        // pair skipped while it had work is then found out mid-schedule,
        // not only at the end (`peer::quiet_print`).
        let n = self.passes.get();
        self.passes.set(n + 1);
        let run = || {
            sync_primary_peer_with(
                &self.side(Where::Folder),
                &self.vm,
                &self.keys,
                &self.files,
                &self.side(Where::Checkout),
                resolve,
                &on_send,
                &say,
            )
        };
        if self.win_stops.take() {
            let killed_at = self.rare_rng.below(60);
            std::fs::write(
                self.root.path().join("vm/kill-count"),
                format!("{killed_at}\n"),
            )
            .unwrap();
            self.faults.win_alone.store(true, Ordering::SeqCst);
            // The first by that name asks whether the two are the same already.
            self.faults.arm(Fault::Killed, 2);
        } else if chaos && self.fault_rng.chance(40) {
            let kind = *self.fault_rng.pick(&[
                Fault::Once,
                Fault::Once,
                Fault::Dead,
                Fault::Unsaid,
                Fault::Killed,
                Fault::Failed,
                Fault::Failed,
            ]);
            // A script to kill is one operation in many, so the count of
            // its gits is drawn as well.
            let killed_at = self.fault_rng.below(25);
            std::fs::write(
                self.root.path().join("vm/kill-count"),
                format!("{killed_at}\n"),
            )
            .unwrap();
            let among = match kind {
                Fault::Once | Fault::Dead => 110,
                Fault::Unsaid => 20,
                Fault::Killed | Fault::Failed => 6,
            };
            self.faults
                .arm(kind, 1 + self.fault_rng.below(among) as i64);
        }
        let faults = self.faults.clone();
        // A git of the host's outlives the VM; any other fault is that it
        // failed.
        let host_git = move |args: &str| {
            faults
                .due(Asked::HostGit, || format!("git {args}"))
                .is_some_and(|fault| fault != Fault::Dead)
        };
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            taste_git::cli::faults::during(host_git, || {
                if n % 3 == 2 && !self.reopened.get() {
                    crate::peer::full_passes(run)
                } else {
                    run()
                }
            })
        }));
        if let Some(met) = self.faults.disarm() {
            let said = match &ran {
                Ok(Ok(sync)) => sync.note.is_some() || sync.missed > 0,
                _ => true,
            };
            self.say(format!(
                "  a fault met{}: {met}",
                if said { "" } else { ", and nothing said" }
            ));
        }
        // Wherever the locked directory went: an actor may have renamed it
        // during the pass.
        if locked.is_some() {
            self.locked.set(false);
            for dir in ["d", "d2"] {
                let _ = std::fs::set_permissions(
                    self.side(Where::Folder).join(dir),
                    std::fs::Permissions::from_mode(0o755),
                );
            }
        }
        match ran {
            Ok(Ok(sync)) => {
                self.say(format!(
                    "  pass: sent {} received {} missed {} conflicts {:?}{}",
                    sync.sent,
                    sync.received,
                    sync.missed,
                    sync.conflicts,
                    sync.note
                        .as_deref()
                        .map(|n| format!(" ({n})"))
                        .unwrap_or_default()
                ));
                Some(sync)
            }
            Ok(Err(e)) if chaos => {
                self.say(format!("  the pass failed: {e:#}"));
                None
            }
            Ok(Err(e)) => self.fail(&format!("a quiet pass failed: {e:#}")),
            Err(payload) if payload.is::<Crash>() => None,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    /// Passes until one writes nothing; its account.
    fn settle(&self, resolve: Option<&Resolve>) -> PeerSync {
        let mut resolve = resolve;
        for _ in 0..8 {
            let sync = self.pass(resolve, false).unwrap();
            resolve = None;
            if sync.sent == 0 && sync.received == 0 && sync.missed == 0 && !sync.pushed {
                return sync;
            }
        }
        self.fail("still writing after eight quiet passes (P4)");
    }

    fn fail(&self, what: &str) -> ! {
        // `TASTE_SYNC_SIM_KEEP=1` leaves the repositories where they are,
        // for a look at what the schedule left.
        if std::env::var_os("TASTE_SYNC_SIM_KEEP").is_some() {
            let kept = self.root.path().to_path_buf();
            std::mem::forget(tempfile::TempDir::new());
            eprintln!(
                "seed {}: {what}\n{}\nkept {}",
                self.seed,
                self.log.borrow().join("\n"),
                kept.display()
            );
            std::process::exit(101);
        }
        panic!(
            "seed {}: {what}\nreplay with TASTE_SYNC_SIM_SEED={}\n{}",
            self.seed,
            self.seed,
            self.log.borrow().join("\n")
        );
    }

    /// Where the two sides stand: each one's branch and commit.
    #[allow(clippy::type_complexity)]
    fn positions(
        &self,
    ) -> (
        (Option<String>, Option<String>),
        (Option<String>, Option<String>),
    ) {
        // No commit on a branch that has none yet: a repository just made.
        let at = |side| {
            (
                self.branch(side),
                self.try_git(side, &["rev-parse", "-q", "--verify", "HEAD"]),
            )
        };
        (at(Where::Folder), at(Where::Checkout))
    }

    /// The user brings the folder to where Personal is, as a person would
    /// with the sync's note in front of them — in the submodule first, a
    /// pair of its own, then in the parent: their own work committed,
    /// Personal's branch checked out, and Personal's commits merged,
    /// keeping their own side where the two clash. Whatever the merge
    /// leaves in the folder is the user's choice, and recorded as such.
    fn user_merges(&self) {
        let before: BTreeMap<PathBuf, Version> = self.copy(Where::Folder);
        let folder = self.side(Where::Folder);
        let checkout = self.side(Where::Checkout);
        for (here, there) in [
            (folder.join(SUB), checkout.join(SUB)),
            (folder.clone(), checkout.clone()),
        ] {
            if !here.join(".git").exists() || !there.join(".git").exists() {
                continue;
            }
            let on = self.try_git_at(&there, &["symbolic-ref", "--short", "-q", "HEAD"]);
            let at = |p: &Path| self.try_git_at(p, &["rev-parse", "HEAD"]);
            let mine_branch = self.try_git_at(&here, &["symbolic-ref", "--short", "-q", "HEAD"]);
            if mine_branch == on && at(&here) == at(&there) {
                continue;
            }
            // Detached there, its commit is merged into where the folder is.
            let detached = on.is_none();
            let branch = on.unwrap_or_else(|| "commit".to_string());
            self.say(format!(
                "the user brings {} to Personal's {branch}",
                here.strip_prefix(self.root.path()).unwrap().display()
            ));
            self.try_git_at(&here, &["add", "-A"]);
            self.try_git_at(&here, &["commit", "-q", "-m", "the user's own"]);
            // Detached, the user's commit comes along to the branch.
            let own = mine_branch.is_none().then(|| at(&here)).flatten();
            let theirs = if detached {
                "refs/taste/vm-head".to_string()
            } else {
                format!("refs/taste/vm/{branch}")
            };
            let has_theirs = self
                .try_git_at(&here, &["rev-parse", "-q", "--verify", &theirs])
                .is_some();
            if !detached && mine_branch.as_deref() != Some(branch.as_str()) {
                let mine = format!("refs/heads/{branch}");
                if self
                    .try_git_at(&here, &["rev-parse", "-q", "--verify", &mine])
                    .is_some()
                {
                    self.try_git_at(&here, &["switch", "-q", &branch]);
                } else if has_theirs {
                    self.try_git_at(&here, &["switch", "-q", "-c", &branch, &theirs]);
                } else if own.is_some() {
                    self.try_git_at(&here, &["switch", "-q", "-c", &branch]);
                }
            }
            let mut merging = vec![];
            merging.extend(own.filter(|own| at(&here).as_deref() != Some(own)));
            if has_theirs {
                merging.push(theirs);
            }
            // Detached, Personal has its branch as well, which may be ahead
            // of the folder's: the note says so, and the user merges both.
            if let (true, Some(branch)) = (detached, &mine_branch) {
                let theirs = format!("refs/taste/vm/{branch}");
                if self
                    .try_git_at(&here, &["rev-parse", "-q", "--verify", &theirs])
                    .is_some()
                {
                    merging.push(theirs);
                }
            }
            for theirs in merging {
                let merged = self.try_git_at(
                    &here,
                    &[
                        "merge",
                        "-q",
                        "--no-edit",
                        "--allow-unrelated-histories",
                        "-X",
                        "ours",
                        &theirs,
                    ],
                );
                if merged.is_some() {
                    continue;
                }
                self.try_git_at(&here, &["add", "-A"]);
                // What `-X ours` does not settle — one side took a
                // submodule out while the other committed in it — the user
                // settles the same way, keeping their own side: taken out
                // where they took it out, kept where they kept it.
                // Ours is stage 2 of an unmerged entry: none, and the user's
                // side took it out.
                let unmerged = self
                    .try_git_at(&here, &["ls-files", "-u", "-z"])
                    .unwrap_or_default();
                let mut ours: BTreeMap<String, bool> = BTreeMap::new();
                for line in unmerged.split('\0') {
                    let Some((meta, path)) = line.split_once('\t') else {
                        continue;
                    };
                    let stage = meta.split_whitespace().nth(2);
                    *ours.entry(path.to_string()).or_default() |= stage == Some("2");
                }
                for (path, kept) in ours {
                    // Taken out before the merge, it has no clone to keep.
                    if kept && here.join(&path).join(".git").exists() {
                        self.try_git_at(&here, &["add", "--", &path]);
                    } else {
                        self.try_git_at(&here, &["rm", "-q", "--cached", "--", &path]);
                    }
                }
                self.try_git_at(&here, &["commit", "-q", "--no-edit"]);
            }
        }
        let after = self.copy(Where::Folder);
        for path in before.keys().chain(after.keys()) {
            let (was, now) = (
                before.get(path).cloned().flatten(),
                after.get(path).cloned().flatten(),
            );
            self.record_over(path, now, bytes_of(was));
        }
    }

    /// Personal's own files that its note says are in the way of a commit
    /// it would not take — an untracked or ignored file where the folder's
    /// commit has one — moved aside by the user, kept beside under
    /// `<name>.kept`: the sync says this and leaves it, never moving the
    /// checkout's files itself.
    fn user_moves_aside(&self, note: &str) {
        let Some(list) = ["merge:", "checkout:"]
            .iter()
            .find_map(|by| note.split(&format!("would be overwritten by {by}")).nth(1))
        else {
            return;
        };
        for line in list.lines() {
            let Some(name) = line.strip_prefix('\t') else {
                continue;
            };
            let path = Path::new(name.trim());
            let version = self.held(Where::Checkout, path);
            if version.is_none() {
                continue;
            }
            let aside = PathBuf::from(format!("{}.kept", path.display()));
            self.say(format!(
                "the user moves Personal's {} aside",
                path.display()
            ));
            self.record_over(&aside, version.clone(), None);
            self.record_over(path, None, bytes_of(version));
            let root = self.side(Where::Checkout);
            let _ = std::fs::rename(root.join(path), root.join(&aside));
        }
    }

    /// The submodule taken out on one side and left on the other — changed
    /// there since the two agreed, or with edits of its own — which the
    /// sync says and leaves: the user takes it out where it is left too,
    /// edits and all, which is their choice and recorded as such.
    fn user_takes_out(&self, note: &str) -> bool {
        if !note.contains(&format!("the submodule {SUB} was taken out")) {
            return false;
        }
        let side = match (self.sub_here(Where::Folder), self.sub_here(Where::Checkout)) {
            (true, false) => Where::Folder,
            (false, true) => Where::Checkout,
            _ => return false,
        };
        self.say(format!(
            "the user takes {SUB} out of the {} too",
            side.dir()
        ));
        for file in self.files_under(side, Path::new(SUB)) {
            self.record(side, &file, None);
        }
        let modules = Path::new(".gitmodules");
        let declared = self.held(side, modules);
        // One git no longer tracks — a stray a commit taking it out left
        // behind — is a directory to delete; its history is where git
        // keeps a removed submodule's.
        if self.try_git(side, &["rm", "-q", "-f", SUB]).is_none() {
            let _ = std::fs::remove_dir_all(self.side(side).join(SUB));
        }
        self.record_over(modules, self.held(side, modules), bytes_of(declared));
        true
    }

    /// A submodule the folder's commit records and `.gitmodules` declares,
    /// with no clone — a merge or a switch brings one back as an empty
    /// directory, and git clones nothing — is what the file tree's
    /// submodule banner offers to clone (`taste_git::submodule_setup`),
    /// and the user does: on history git kept, where it was taken out.
    fn user_clones(&self) -> bool {
        if !self.sub_not_cloned() {
            return false;
        }
        self.say(format!("the user clones {SUB} in the folder"));
        self.try_git(
            Where::Folder,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "--quiet",
                "update",
                "--init",
                "--",
                SUB,
            ],
        )
        .is_some()
    }

    /// Whether the folder's commit records the submodule, and it has none.
    fn sub_not_cloned(&self) -> bool {
        !self.sub_here(Where::Folder)
            && self.sub_declared()
            && self
                .try_git(Where::Folder, &["ls-tree", "HEAD", "--", SUB])
                .is_some_and(|out| out.starts_with("160000 "))
    }

    /// Whether Personal has the submodule staged, and the folder has none.
    fn sub_staged_there_alone(&self) -> bool {
        !self.sub_here(Where::Folder)
            && self.sub_here(Where::Checkout)
            && self
                .try_git(Where::Checkout, &["diff", "--cached", "--name-only"])
                .is_some_and(|out| out.lines().any(|line| line == SUB))
    }

    /// The submodule staged in Personal alone, the folder that gave it
    /// having been cloned afresh without it: a pointer no commit records is
    /// Personal's until one does, and the agent commits it.
    fn agent_commits_the_submodule(&self) -> bool {
        if !self.sub_staged_there_alone() {
            return false;
        }
        self.say(format!("checkout: commit, with {SUB} staged"));
        self.commit(Where::Checkout, "the submodule")
    }

    /// Told that `.gitmodules` names the submodule and the index does not,
    /// the user does what the note says.
    fn user_adds(&self, note: Option<&str>) -> bool {
        if !note.is_some_and(|note| note.contains(&format!("git add {SUB}"))) {
            return false;
        }
        self.say(format!("the user adds {SUB} in the folder"));
        self.try_git(Where::Folder, &["add", "--", SUB]).is_some()
    }

    /// Where each side's submodule stands: its clone's HEAD, `None` with
    /// no clone — never what git finds above an empty directory, which is
    /// the parent's.
    fn sub_positions(&self) -> (Option<String>, Option<String>) {
        let at = |side: Where| {
            self.sub_here(side)
                .then(|| self.try_git_at(&self.side(side).join(SUB), &["rev-parse", "HEAD"]))
                .flatten()
        };
        (at(Where::Folder), at(Where::Checkout))
    }

    /// Whether the folder's presence archive holds the submodule.
    fn sub_archived(&self) -> bool {
        self.try_git(
            Where::Folder,
            &[
                "log",
                "-1",
                "--format=%B",
                taste_git::submodule_presence::SUBMODULES_REF,
            ],
        )
        .is_some_and(|record| {
            record
                .lines()
                .any(|line| line.split('\t').nth(2) == Some(SUB))
        })
    }

    /// Whether the folder's `.gitmodules` declares the submodule. A merge
    /// can keep a submodule's pointer and drop its entry — git merges the
    /// two apart — and git's own submodule commands cannot place one with
    /// no entry, so neither can the sync; such a pointer is outside what
    /// it promises (P4).
    fn sub_declared(&self) -> bool {
        self.try_git(
            Where::Folder,
            &[
                "config",
                "-f",
                ".gitmodules",
                "--get",
                &format!("submodule.{SUB}.path"),
            ],
        )
        .is_some()
    }

    /// Every file and link on `side` and its version, but the always-
    /// ignored file.
    fn copy(&self, side: Where) -> BTreeMap<PathBuf, Version> {
        self.files_under(side, Path::new(""))
            .into_iter()
            .filter(|p| p != Path::new(IGNORED))
            .map(|p| {
                let v = self.held(side, &p);
                (p, v)
            })
            .collect()
    }

    /// Whether `path` is in the sync's scope by the folder's rules: not
    /// ignored, or synced anyway. The submodule's files are its own pair's,
    /// which ignores nothing — while there is a submodule: the folder
    /// declares it, or it is a stray the presence archive holds (a
    /// repository where the folder's commit records nothing), whose
    /// staying the sync decides. A clone neither names is the user's own
    /// repository, untracked, which the sync carries no more than git
    /// does: what a switch to a branch without the submodule leaves behind,
    /// git saying it could not remove the directory (seed 1047). And a
    /// pointer recorded with no entry is outside the promise, as
    /// [`Self::sub_declared`] says, archived or not (seed 1060).
    fn in_scope(&self, path: &Path) -> bool {
        if path.starts_with(SUB) {
            let recorded = self
                .try_git(Where::Folder, &["ls-tree", "HEAD", "--", SUB])
                .is_some_and(|out| out.starts_with("160000 "));
            // Its files, while it is declared: what the presence archive
            // holds of one no longer is whether it is there, which is the
            // same on both sides or it is in scope.
            let on_one_side = self.sub_here(Where::Folder) != self.sub_here(Where::Checkout);
            return self.sub_declared() || (on_one_side && !recorded && self.sub_archived());
        }
        let synced = || {
            let p = path.display().to_string();
            self.try_git(Where::Folder, &["check-attr", "taste-sync", "--", &p])
                .is_some_and(|out| out.ends_with(": set"))
        };
        !self.ignored_in(Where::Folder, path) || synced()
    }

    /// Whether `side`'s own rules ignore `path`.
    fn ignored_in(&self, side: Where, path: &Path) -> bool {
        std::process::Command::new("git")
            .current_dir(self.side(side))
            .args(["check-ignore", "-q", "--no-index", "--"])
            .arg(path)
            .status()
            .is_ok_and(|s| s.success())
    }

    /// The whole run: setup agreed, a schedule of acts and passes, then
    /// quiet, every conflict answered and every divergence merged, and
    /// every check.
    fn run(&self, steps: usize) {
        // The window is the user's while the checkout is placed
        // (docs/spikes/async-bringup.md): a save lands in the folder after
        // the seed's snapshot and before the folder's watch is live, and
        // the first pass, which the keeper's arrival starts for it
        // (`Supervisor::watch_folder_ahead`), is what carries it. Drawn
        // from a stream of its own, so every seed's schedule after it is
        // the one it was before this interleaving was added.
        let schedule = self.rng.0.get();
        self.rng.0.set(self.seed ^ 0x9ace_0000_0000_0001);
        if self.rng.chance(50) && !self.locked.get() {
            self.say("during placement:");
            for _ in 0..1 + self.rng.below(3) {
                self.act(Where::Folder);
            }
        }
        self.rng.0.set(schedule);
        self.settle(None);
        for _ in 0..steps {
            if self.seed >= LIFECYCLES && self.life_rng.chance(15) {
                self.close_and_open();
            }
            match self.rng.below(100) {
                0..=54 => self.acts(),
                55..=59 => self.user_merges(),
                _ => {
                    self.pass(None, true);
                }
            }
        }
        self.agent_ends_its_merge();
        if self.rare(10) {
            self.user_unstages_the_submodule();
        }
        self.say("quiet:");
        let mut sync = self.settle(None);
        for _ in 0..6 {
            self.at_rest(&sync);
            if !sync.conflicts.is_empty() {
                let keep = if self.rng.chance(50) {
                    Side::Folder
                } else {
                    Side::Checkout
                };
                self.say(format!(
                    "the user keeps the {keep:?}'s side of {:?}",
                    sync.conflicts
                ));
                // The user's choice is the kept version replacing the other.
                for path in &sync.conflicts {
                    let (kept, lost) = match keep {
                        Side::Folder => (
                            self.held(Where::Folder, path),
                            self.held(Where::Checkout, path),
                        ),
                        Side::Checkout => (
                            self.held(Where::Checkout, path),
                            self.held(Where::Folder, path),
                        ),
                    };
                    self.record_over(path, kept, bytes_of(lost));
                }
                let resolve = Resolve {
                    keep,
                    paths: sync.conflicts.iter().cloned().collect(),
                };
                sync = self.settle(Some(&resolve));
                continue;
            }
            // A submodule the sync left on one side, saying so, is the
            // user's to settle before anything is judged.
            if let Some(note) = sync.note.clone() {
                if self.user_takes_out(&note) {
                    sync = self.settle(None);
                    continue;
                }
            }
            if self.agent_commits_the_submodule()
                || self.user_clones()
                || self.user_adds(sync.note.as_deref())
            {
                sync = self.settle(None);
                continue;
            }
            let (here, there) = self.positions();
            let (sub_here, sub_there) = self.sub_positions();
            if here == there && (sub_here == sub_there || !self.sub_declared()) {
                break;
            }
            if let Some(note) = &sync.note {
                self.user_moves_aside(note);
            }
            self.user_merges();
            sync = self.settle(None);
        }
        // Judged after whole passes: settled by passes that may skip a pair
        // as quiet, the two must still be settled when no pair is skipped,
        // or a skip hid work (P4). Four passes more first: a pass that
        // fetched leaves no quiet mark, the next two see and confirm one,
        // and of the two after them at most one is a whole pass, so every
        // schedule ends over pairs its last state passed over.
        for _ in 0..4 {
            self.settle(None);
        }
        let sync = crate::peer::full_passes(|| self.settle(None));
        self.check(&sync);
        self.edited_while_closed();
    }

    /// The window closes, things happen, and it opens again: the close's
    /// last pass and its look, the VM left up or shut down and confirmed or
    /// cleared for room, what an agent did after the window went and what
    /// the user did to the folder, and the first pass of the return, the
    /// win it may be owed with it.
    fn close_and_open(&self) {
        let life = &self.life_rng;
        if life.chance(12) {
            self.agent_leaves_a_merge();
        }
        if self.rare(15) && !self.merging() {
            self.agent_branches_and_merges();
        }
        self.say("the window closes:");
        self.pass(None, life.chance(30));
        let vm_dir = self.root.path().join("vm");
        let look = || {
            crate::disposable::look_for_tests(&vm_dir, &self.side(Where::Folder))
                .unwrap_or_else(|e| self.fail(&format!("the close's look: {e:#}")))
        };
        let (closed, lacking, seen) = look();
        let synced = lacking.is_empty();
        self.say(if synced {
            "  Personal is recorded as synced".to_string()
        } else {
            format!("  Personal is not synced: {}", lacking.join("; "))
        });
        if life.chance(35) {
            self.say("  what the window left running goes on:");
            for _ in 0..1 + life.below(2) {
                self.act(Where::Checkout);
            }
            if life.chance(20) {
                self.detaches(Where::Checkout);
            }
        }
        let confirmed = synced && look().0 == closed;
        // A VM shut down and cleared for room, which only one confirmed is.
        let cleared = confirmed && life.chance(25);
        if cleared {
            self.say("  the VM is cleared for room");
            // What Personal ignores is derived, and goes with it, each
            // version it had there: by Personal's own rules, which are what
            // left it out of every look at it.
            let derived: HashSet<PathBuf> = self
                .written
                .borrow()
                .iter()
                .map(|(path, _)| path.clone())
                .filter(|path| !path.starts_with(SUB) && self.ignored_in(Where::Checkout, path))
                .collect();
            std::fs::remove_dir_all(self.side(Where::Checkout)).unwrap();
            self.ignored.borrow_mut().remove(&Where::Checkout);
            for lost in self.lost(true) {
                if !derived.contains(&lost.0) {
                    self.fail(&format!(
                        "the VM was recorded as synced and held the only {:?} of {} (P1)",
                        lost.1,
                        lost.0.display()
                    ));
                }
                self.thrown.borrow_mut().insert(lost);
            }
        }
        match life.below(12) {
            0..=2 => {
                self.say("  the user edits meanwhile:");
                for _ in 0..1 + life.below(3) {
                    self.act(Where::Folder);
                }
            }
            3..=4 => self.user_remakes("sha1", life.chance(75)),
            5 => self.user_remakes("sha256", life.chance(75)),
            6 => self.user_clones_afresh(false),
            7 => self.user_clones_afresh(true),
            8 => self.detaches(Where::Folder),
            _ => {}
        }
        if self.rare(15) {
            self.user_unstages_the_submodule();
        }
        // A git of Personal's that the VM's power-off took with it.
        let lock = self.side(Where::Checkout).join(".git/index.lock");
        let locked = !cleared && life.chance(12);
        if locked {
            self.say("  a lock of a git that is gone is left in Personal");
            let file = std::fs::File::create(&lock).unwrap();
            file.set_modified(std::time::UNIX_EPOCH).unwrap();
        }
        self.say(format!(
            "the window opens again{}:",
            if cleared {
                ", over a VM made anew"
            } else if confirmed {
                ", over a clean return"
            } else {
                ""
            }
        ));
        if cleared {
            self.place();
        } else if confirmed {
            if let Some(seen) = seen {
                crate::disposable::came_back_clean(&self.vm.domain, seen);
            }
            if life.chance(20) && !locked {
                self.say("  an agent acts as it opens:");
                self.act(Where::Checkout);
            }
        }
        if confirmed && !cleared && self.rare(60) {
            // The IDE gone partway through, and with it that a win is owed:
            // what Personal says of itself is all the next has to go by.
            self.win_stops.set(true);
            self.pass(None, true);
            crate::disposable::settle_clean_return(&self.vm.domain);
            let half = self
                .side(Where::Checkout)
                .join(".git/taste-folder-wins")
                .exists();
            self.say(format!(
                "  the window is gone{}, and opens once more:",
                if half { ", the win half made" } else { "" }
            ));
            if self.rare(50) {
                self.act(Where::Folder);
            }
        }
        let chaos = life.chance(70) && !locked;
        let ran = self.pass(None, chaos);
        if locked && lock.exists() {
            if ran.is_some() {
                self.fail("a pass went by, and the lock of a git that is gone is still there");
            }
            std::fs::remove_file(&lock).unwrap();
        }
        if life.chance(50) {
            self.agent_ends_its_merge();
        }
    }

    /// Drawn for the seeds from [`RARITIES`] on, and `false` for the rest.
    fn rare(&self, percent: u64) -> bool {
        self.seed >= RARITIES && self.rare_rng.chance(percent)
    }

    /// The submodule out of the folder's index, and its entry and its files
    /// left: `git rm --cached`, or a `git reset` before it was committed.
    fn user_unstages_the_submodule(&self) {
        if self.sub_here(Where::Folder)
            && self.sub_declared()
            && self
                .try_git(Where::Folder, &["rm", "-q", "--cached", "--", SUB])
                .is_some()
        {
            self.say(format!("  the user takes {SUB} out of the folder's index"));
            if self.rare(50) {
                self.say("  and commits what is staged");
                self.try_git(Where::Folder, &["commit", "-q", "-m", "the index alone"]);
            }
        }
    }

    /// An agent's merge of a commit that takes the last one back, left under
    /// way: one git always has something to do for.
    fn agent_branches_and_merges(&self) {
        self.with_ledger(Where::Checkout, || {
            let side = self.try_git(
                Where::Checkout,
                &["commit-tree", "HEAD~1^{tree}", "-p", "HEAD", "-m", "aside"],
            );
            if let Some(side) = side {
                self.try_git(
                    Where::Checkout,
                    &["merge", "-q", "--no-commit", "--no-ff", side.trim()],
                );
            }
        });
        if self.merging() {
            self.say("checkout: a merge of a commit aside left under way");
        }
    }

    /// An agent begins a merge of another branch in Personal and leaves it
    /// there, conflicted or not.
    fn agent_leaves_a_merge(&self) {
        let here = self.branch(Where::Checkout);
        let Some(other) = BRANCHES.iter().find(|b| {
            here.as_deref() != Some(**b)
                && self
                    .try_git(
                        Where::Checkout,
                        &["rev-parse", "-q", "--verify", &format!("refs/heads/{b}")],
                    )
                    .is_some()
        }) else {
            return;
        };
        self.with_ledger(Where::Checkout, || {
            self.try_git(
                Where::Checkout,
                &["merge", "-q", "--no-commit", "--no-ff", other],
            );
        });
        if self.merging() {
            self.say(format!("checkout: a merge of {other} left under way"));
        }
    }

    fn merging(&self) -> bool {
        self.side(Where::Checkout).join(".git/MERGE_HEAD").exists()
    }

    fn agent_ends_its_merge(&self) {
        if !self.merging() || self.side(Where::Checkout).join(".git/index.lock").exists() {
            return;
        }
        self.with_ledger(Where::Checkout, || {
            // Files changed since keep git from undoing it.
            if self
                .try_git(Where::Checkout, &["merge", "--abort"])
                .is_none()
            {
                self.git(Where::Checkout, &["add", "-A"]);
                self.git(Where::Checkout, &["commit", "-q", "-m", "merged"]);
            }
        });
        self.say("checkout: the merge ended");
    }

    /// `side`'s HEAD detached where it is.
    fn detaches(&self, side: Where) {
        if self.branch(side).is_some()
            && self
                .try_git(side, &["checkout", "-q", "--detach"])
                .is_some()
        {
            self.say(format!("{}: detach HEAD", side.dir()));
        }
    }

    /// `git`, whose doing on `side` is its actor's: what each path held
    /// replaced by what it holds after.
    fn with_ledger(&self, side: Where, git: impl FnOnce()) {
        let before = self.copy(side);
        git();
        let after = self.copy(side);
        for path in before.keys().chain(after.keys()) {
            let (was, now) = (
                before.get(path).cloned().flatten(),
                after.get(path).cloned().flatten(),
            );
            self.record_over(path, now, bytes_of(was));
        }
    }

    /// Versions held nowhere now went with what the user just did.
    fn user_threw_away_the_rest(&self) {
        let lost = self.lost(false);
        self.thrown.borrow_mut().extend(lost);
    }

    /// The user deletes the folder's `.git` and starts over in `format`,
    /// its files as they are, committed whole or not at all. A SHA-256
    /// repository cannot hold the submodule, so that goes.
    fn user_remakes(&self, format: &str, commit: bool) {
        let folder = self.side(Where::Folder);
        self.say(format!(
            "  the user makes the folder's .git again in {format}{}",
            if commit { ", and commits" } else { "" }
        ));
        // Its history is in the old `.git`, so it goes either way.
        if self.sub_here(Where::Folder) {
            for file in self.files_under(Where::Folder, Path::new(SUB)) {
                self.record(Where::Folder, &file, None);
            }
            std::fs::remove_dir_all(folder.join(SUB)).unwrap();
        }
        let modules = Path::new(".gitmodules");
        if self.held(Where::Folder, modules).is_some() {
            self.record(Where::Folder, modules, None);
            std::fs::remove_file(folder.join(modules)).unwrap();
        }
        std::fs::remove_dir_all(folder.join(".git")).unwrap();
        self.git(
            Where::Folder,
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={format}"),
            ],
        );
        self.configure(Where::Folder);
        if commit {
            self.commit(Where::Folder, "started over");
        }
        self.user_threw_away_the_rest();
    }

    /// The user deletes the folder and clones it again from where they push
    /// it, its branch as it was pushed and nothing uncommitted; `shallow`,
    /// its last commit alone.
    fn user_clones_afresh(&self, shallow: bool) {
        let folder = self.side(Where::Folder);
        if self
            .try_git(Where::Folder, &["rev-parse", "-q", "--verify", "HEAD"])
            .is_none()
        {
            return;
        }
        self.say(format!(
            "  the user clones the folder afresh{}",
            if shallow { ", shallow" } else { "" }
        ));
        let old = self.root.path().join("old-folder");
        let before = self.copy(Where::Folder);
        std::fs::rename(&folder, &old).unwrap();
        let (from, to) = (old.display().to_string(), folder.display().to_string());
        let url = format!("file://{from}");
        let clone: &[&str] = if shallow {
            &["clone", "-q", "--depth=1", &url, &to]
        } else {
            &["clone", "-q", &from, &to]
        };
        self.git_at(self.root.path(), clone);
        self.configure(Where::Folder);
        let pointer = self
            .try_git(
                Where::Folder,
                &["rev-parse", "-q", "--verify", &format!("HEAD:{SUB}")],
            )
            .filter(|_| self.sub_declared());
        if let Some(pointer) = pointer {
            // Where the submodule's commits were pushed, too.
            let modules = old.join(".git/modules").join(SUB);
            let source = [old.join(SUB), modules]
                .into_iter()
                .find(|dir| dir.join(".git").exists() || dir.join("HEAD").exists());
            if let Some(source) = source {
                let into = folder.join(SUB).display().to_string();
                if self
                    .try_git_at(
                        self.root.path(),
                        &["clone", "-q", "-n", &source.display().to_string(), &into],
                    )
                    .is_some()
                {
                    self.try_git_at(
                        &folder.join(SUB),
                        &["checkout", "-q", "-B", "main", &pointer],
                    );
                }
            }
        }
        if shallow {
            // What a clone cut short was cut from: the user's remote, which
            // has the rest of that branch still.
            let n = self.remotes().len();
            let remote = self.root.path().join(format!("remote-{n}"));
            let remote = remote.display().to_string();
            self.git_at(
                self.root.path(),
                &["clone", "-q", "--bare", "--single-branch", &from, &remote],
            );
        }
        std::fs::remove_dir_all(&old).unwrap();
        self.ignored.borrow_mut().remove(&Where::Folder);
        let after = self.copy(Where::Folder);
        for path in before.keys().chain(after.keys()) {
            let (was, now) = (
                before.get(path).cloned().flatten(),
                after.get(path).cloned().flatten(),
            );
            self.record_over(path, now, bytes_of(was));
        }
        self.user_threw_away_the_rest();
    }

    /// The remotes a shallow folder was cloned from.
    fn remotes(&self) -> Vec<PathBuf> {
        (0..)
            .map(|n| self.root.path().join(format!("remote-{n}")))
            .take_while(|remote| remote.is_dir())
            .collect()
    }

    /// Personal's checkout placed in a VM made anew, by the registry's own
    /// hand (`registry::seed_primary`).
    fn place(&self) {
        let folder = self.side(Where::Folder);
        if let Err(e) = crate::registry::seed_primary(
            &folder,
            &self.vm,
            &self.keys,
            &self.files,
            &self.side(Where::Checkout),
            &self.root.path().join("vm"),
            &|_| {},
            &mut |_| {},
        ) {
            self.fail(&format!("placing Personal: {e:#}"));
        }
        self.git(
            Where::Checkout,
            &["config", "protocol.file.allow", "always"],
        );
    }

    /// The IDE closes over a settled pair whose quiet marks are confirmed,
    /// files are written and removed on either side with nothing staged —
    /// the user in the folder, a build in Personal while the keeper serves
    /// — and no watcher sees them, and the IDE opens again. The marks are
    /// on disk and say quiet; the passes after must look anyway, since
    /// each reads both working trees for its print (`peer::quiet_print`),
    /// and the two must come to agree with no whole pass to catch a skip.
    fn edited_while_closed(&self) {
        self.say("while no IDE runs:");
        let mut touched: Vec<&Path> = Vec::new();
        for _ in 0..1 + self.rng.below(3) {
            let path = Path::new(*self.rng.pick(&PATHS));
            // One side's edit at a path, never both sides' at one path or
            // at a path and one inside it, which would be a conflict for
            // the user rather than an edit to carry.
            if touched
                .iter()
                .any(|t| t.starts_with(path) || path.starts_with(t))
            {
                continue;
            }
            let side = if self.rng.chance(50) {
                Where::Folder
            } else {
                Where::Checkout
            };
            if path.starts_with(SUB) && !self.sub_here(side) {
                continue;
            }
            touched.push(path);
            if self.held(side, path).is_some() && self.rng.chance(25) {
                self.say(format!("{}: remove {}", side.dir(), path.display()));
                self.remove(side, path);
            } else {
                self.say(format!("{}: write {}", side.dir(), path.display()));
                self.write(side, &path.to_string_lossy());
            }
        }
        self.say("the IDE opens again:");
        self.reopened.set(true);
        let sync = self.settle(None);
        self.check(&sync);
    }

    /// Every version in every commit a branch reaches in `dir`, its paths
    /// under `prefix`: what is committed is not lost, whatever the working
    /// copies hold. Only what a branch reaches: the sync's own snapshots
    /// and archive are commits too, and a version that only they hold is
    /// one the user cannot find.
    fn committed(&self, dir: &Path, prefix: &Path) -> Vec<(PathBuf, Version)> {
        let mut out = Vec::new();
        let mut blobs: HashMap<String, String> = HashMap::new();
        let Some(commits) = self.try_git_at(dir, &["rev-list", "--branches", "HEAD"]) else {
            return out;
        };
        for commit in commits.lines() {
            let listing = self.git_at(dir, &["ls-tree", "-r", "-z", commit]);
            for line in listing.split('\0') {
                let Some((meta, path)) = line.split_once('\t') else {
                    continue;
                };
                let mut fields = meta.split_whitespace();
                let (mode, kind, id) = (fields.next(), fields.next(), fields.next());
                if kind != Some("blob") {
                    continue;
                }
                let id = id.unwrap_or_default().to_string();
                let text = blobs
                    .entry(id.clone())
                    .or_insert_with(|| {
                        let out = git_in(dir)
                            .args(["cat-file", "blob", &id])
                            .output()
                            .unwrap();
                        String::from_utf8_lossy(&out.stdout).to_string()
                    })
                    .clone();
                let text = if mode == Some("120000") {
                    format!("link -> {text}")
                } else {
                    text
                };
                out.push((prefix.join(path), Some((text, mode == Some("100755")))));
            }
        }
        out
    }

    /// The repositories of Personal's kept on this machine when the
    /// folder's took their place.
    fn kept_repositories(&self) -> Vec<PathBuf> {
        let dir = taste_core::environment::env_dir(
            &self.vm.workspace_root,
            &taste_core::environment::EnvironmentId::primary(),
        )
        .join("replaced");
        let mut found = Vec::new();
        let mut stack = vec![dir];
        while let Some(at) = stack.pop() {
            for entry in std::fs::read_dir(at).into_iter().flatten().flatten() {
                if entry.path().join("HEAD").is_file() {
                    found.push(entry.path());
                } else if entry.path().is_dir() {
                    stack.push(entry.path());
                }
            }
        }
        found
    }

    /// Every file of every commit and tree the refs under `namespace` in
    /// `dir` hold, but those a submodule's meeting pins, which the working
    /// copies hold as well.
    fn pinned(&self, dir: &Path, namespace: &str, prefix: &Path) -> Vec<(PathBuf, Version)> {
        let refs = self
            .try_git_at(dir, &["for-each-ref", "--format=%(refname)", namespace])
            .unwrap_or_default();
        let mut trees: HashSet<String> = HashSet::new();
        for name in refs.lines().filter(|name| !name.contains("/kept/met-")) {
            // A tree is kept as one, with no commit around it.
            if self.try_git_at(dir, &["cat-file", "-t", name]).as_deref() == Some("tree") {
                trees.insert(name.to_string());
            } else if let Some(commits) = self.try_git_at(dir, &["rev-list", name]) {
                trees.extend(commits.lines().map(str::to_string));
            }
        }
        let mut out = Vec::new();
        for tree in trees {
            out.extend(self.tree_files(dir, &tree, prefix));
        }
        out
    }

    /// Every file and link of `tree` in `dir`.
    fn tree_files(&self, dir: &Path, tree: &str, prefix: &Path) -> Vec<(PathBuf, Version)> {
        let mut out = Vec::new();
        for line in self
            .try_git_at(dir, &["ls-tree", "-r", "-z", tree])
            .unwrap_or_default()
            .split('\0')
        {
            let Some((meta, path)) = line.split_once('\t') else {
                continue;
            };
            let mut fields = meta.split_whitespace();
            let (mode, kind, id) = (fields.next(), fields.next(), fields.next());
            if kind != Some("blob") {
                continue;
            }
            let blob = git_in(dir)
                .args(["cat-file", "blob", id.unwrap_or_default()])
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&blob.stdout).to_string();
            let text = if mode == Some("120000") {
                format!("link -> {text}")
            } else {
                text
            };
            out.push((prefix.join(path), Some((text, mode == Some("100755")))));
        }
        out
    }

    /// Every file in every stash in `dir`, tracked and untracked, its
    /// paths under `prefix`.
    fn stashed(&self, dir: &Path, prefix: &Path) -> Vec<(PathBuf, Version)> {
        let mut out = Vec::new();
        let count = self
            .try_git_at(dir, &["stash", "list"])
            .map_or(0, |s| s.lines().count());
        for i in 0..count {
            for commit in [format!("stash@{{{i}}}"), format!("stash@{{{i}}}^3")] {
                let Some(listing) = self.try_git_at(dir, &["ls-tree", "-r", "-z", &commit]) else {
                    continue;
                };
                for line in listing.split('\0') {
                    let Some((meta, path)) = line.split_once('\t') else {
                        continue;
                    };
                    let exec = meta.starts_with("100755");
                    let link = meta.starts_with("120000");
                    // The blob's bytes as they are: trimmed and given a
                    // newline back, an empty file — what `git rm` leaves of
                    // `.gitmodules` once its last submodule is out — read
                    // as one holding a newline, and so as lost (seed 1026).
                    let Ok(shown) = git_in(dir)
                        .args(["show", &format!("{commit}:{path}")])
                        .output()
                    else {
                        continue;
                    };
                    if !shown.status.success() {
                        continue;
                    }
                    let text = String::from_utf8_lossy(&shown.stdout).to_string();
                    let text = if link {
                        format!("link -> {text}")
                    } else {
                        text
                    };
                    out.push((prefix.join(path), Some((text, exec))));
                }
            }
        }
        out
    }

    /// What stands apart between the two, in words; `None` in step.
    fn apart(&self) -> Option<String> {
        let (here, there) = self.positions();
        if here != there {
            return Some(format!("{here:?} here, {there:?} there"));
        }
        let (here, there) = self.sub_positions();
        if here != there && self.sub_declared() {
            return Some(format!("{SUB} at {here:?} here, {there:?} there"));
        }
        let folder = self.copy(Where::Folder);
        let checkout = self.copy(Where::Checkout);
        let differ: Vec<&PathBuf> = folder
            .keys()
            .chain(checkout.keys())
            .filter(|p| folder.get(*p) != checkout.get(*p))
            .filter(|p| self.in_scope(p))
            .collect();
        (!differ.is_empty()).then(|| format!("different files at {differ:?}"))
    }

    /// The two at rest, `last` the pass that found nothing more to do: in
    /// step, or apart for a reason that pass gives (P13). Two states of the
    /// submodule are said elsewhere, by the file tree: one not cloned here,
    /// its banner's to offer, and one staged in Personal and in no commit
    /// yet, which is a change there like any other.
    fn at_rest(&self, last: &PeerSync) {
        if last.note.is_some() || !last.conflicts.is_empty() {
            return;
        }
        if self.sub_not_cloned() || self.sub_staged_there_alone() {
            return;
        }
        if let Some(apart) = self.apart() {
            self.fail(&format!("at rest, apart, and nothing said: {apart} (P13)"));
        }
    }

    fn check(&self, last: &PeerSync) {
        if !last.conflicts.is_empty() {
            self.fail(&format!(
                "conflicts left after answering: {:?}",
                last.conflicts
            ));
        }
        let (here, there) = self.positions();
        if here != there {
            self.fail(&format!(
                "the two sides stand apart after the user merged: {here:?} {there:?} (P4)"
            ));
        }
        let sub_heads = self.sub_positions();
        if sub_heads.0 != sub_heads.1 && self.sub_declared() {
            self.fail(&format!("the submodule stands apart: {sub_heads:?} (P4)"));
        }
        let folder = self.copy(Where::Folder);
        let checkout = self.copy(Where::Checkout);
        // P4: the same files, modes, and links at every path in scope.
        let differ: Vec<&PathBuf> = folder
            .keys()
            .chain(checkout.keys())
            .filter(|p| folder.get(*p) != checkout.get(*p))
            .filter(|p| self.in_scope(p))
            .collect();
        if !differ.is_empty() {
            self.fail(&format!("the two sides differ at {differ:?} (P4)"));
        }
        // Nothing the actors did not write. By bytes, wherever they are:
        // each write's bytes are its own, and git's merges carry a change
        // along a rename — a modification of `d/x` stashed over a commit
        // that renamed `d` comes back at `d2/x`.
        let written_bytes: HashSet<String> = self
            .written
            .borrow()
            .iter()
            .filter_map(|(_, v)| v.as_ref().map(|(text, _)| text.clone()))
            .collect();
        for (path, version) in folder.iter().chain(&checkout) {
            if !version
                .as_ref()
                .is_some_and(|(text, _)| written_bytes.contains(text))
            {
                self.fail(&format!(
                    "{} holds {version:?}, which no actor wrote",
                    path.display()
                ));
            }
        }
        // P1: every version written is held — in a working copy, in a
        // commit a branch reaches, or in a stash — or replaced by one that
        // is.
        if let Some((path, version)) = self.lost(false).first() {
            self.fail(&format!(
                "{} lost {version:?}: it is held nowhere, and nothing held replaced it (P1)",
                path.display()
            ));
        }
        // P7: the always-ignored file is each side's own.
        for (side, text) in self.ignored.borrow().iter() {
            let now = std::fs::read_to_string(self.side(*side).join(IGNORED)).ok();
            if now.as_deref() != Some(text.as_str()) {
                self.fail(&format!(
                    "the {}'s {IGNORED} is {now:?}, not {text:?} (P7)",
                    side.dir()
                ));
            }
        }
        // P4: a further pass writes nothing.
        let again = self.pass(None, false).unwrap();
        if again.sent + again.received + again.missed != 0 || again.pushed {
            self.fail(&format!(
                "a pass after settling wrote again: {again:?} (P4)"
            ));
        }
    }

    /// The versions written that are held nowhere, and that nothing held
    /// replaced, but those the user threw away. Held is in a working copy,
    /// in a commit a branch reaches, in a stash, under `refs/taste/kept`
    /// where the folder's win keeps what it takes the place of, or in a
    /// repository of Personal's kept on this machine — and, with
    /// `in_transit`, in the folder's copy of Personal's last snapshot and
    /// branches, which a placement keeps.
    fn lost(&self, in_transit: bool) -> Vec<(PathBuf, Version)> {
        let folder = self.copy(Where::Folder);
        let checkout = self.copy(Where::Checkout);
        let mut kept: Vec<(PathBuf, Version)> = Vec::new();
        for side in [Where::Folder, Where::Checkout] {
            let root = self.side(side);
            kept.extend(self.committed(&root, Path::new("")));
            kept.extend(self.committed(&root.join(SUB), Path::new(SUB)));
            kept.extend(self.stashed(&root, Path::new("")));
            kept.extend(self.stashed(&root.join(SUB), Path::new(SUB)));
            // A submodule taken out keeps its history where git keeps a
            // removed one's, which is where the user finds it again.
            let modules = root.join(".git/modules").join(SUB);
            if modules.is_dir() {
                kept.extend(self.committed(&modules, Path::new(SUB)));
                kept.extend(self.pinned(&modules, "refs/taste/kept", Path::new(SUB)));
                kept.extend(self.stashed(&modules, Path::new(SUB)));
            }
        }
        for side in [Where::Folder, Where::Checkout] {
            for (dir, prefix) in [("", ""), (SUB, SUB)] {
                let dir = self.side(side).join(dir);
                if !dir.join(".git").exists() {
                    continue;
                }
                kept.extend(self.pinned(&dir, "refs/taste/kept", Path::new(prefix)));
                if in_transit && side == Where::Folder {
                    for namespace in [
                        "refs/taste/snapshot",
                        "refs/taste/vm-snapshot",
                        "refs/taste/vm",
                        "refs/taste/vm-head",
                    ] {
                        kept.extend(self.pinned(&dir, namespace, Path::new(prefix)));
                    }
                }
            }
        }
        for repository in self.kept_repositories() {
            kept.extend(self.pinned(&repository, "refs", Path::new("")));
        }
        for remote in self.remotes() {
            kept.extend(self.committed(&remote, Path::new("")));
        }
        kept.extend(folder.iter().map(|(p, v)| (p.clone(), v.clone())));
        kept.extend(checkout.iter().map(|(p, v)| (p.clone(), v.clone())));
        // A path a working copy does not hold holds "absent" there, which a
        // removal wrote; so a removal that came back undone is found (P5).
        for (path, _) in self.written.borrow().iter() {
            for copy in [&folder, &checkout] {
                if !copy.contains_key(path) {
                    kept.push((path.clone(), None));
                }
            }
        }
        let replaced = self.replaced.borrow();
        let reach = |path: &PathBuf, from: &Version| -> HashSet<Version> {
            let mut seen: HashSet<Version> = HashSet::new();
            let mut stack = vec![from.clone()];
            while let Some(v) = stack.pop() {
                if !seen.insert(v.clone()) {
                    continue;
                }
                if let Some(before) = replaced.get(&(path.clone(), v)) {
                    stack.extend(before.iter().cloned());
                }
            }
            seen
        };
        let mut live: HashMap<PathBuf, HashSet<Version>> = HashMap::new();
        for (path, version) in &kept {
            let entry = live.entry(path.clone()).or_default();
            entry.extend(reach(path, &bytes_of(version.clone())));
        }
        // And a version's bytes held at any path are the version held, for
        // the same reason.
        let held_bytes: HashSet<String> = kept
            .iter()
            .filter_map(|(_, v)| v.as_ref().map(|(text, _)| text.clone()))
            .collect();
        let mut live_bytes: HashSet<String> = HashSet::new();
        for set in live.values() {
            live_bytes.extend(set.iter().flatten().map(|(text, _)| text.clone()));
        }
        // A version held by its bytes elsewhere is held at its own path as
        // well, and so is what it replaced there: git carries an edit along
        // a rename — a stash of `b`'s edit popped over a commit that renamed
        // `b` to `d/e/z` lands at `d/e/z` — and the version the edit
        // replaced at `b` was counted lost for want of a chain from `b`
        // (seed 1055). Until nothing more comes alive.
        loop {
            let mut grew = false;
            for (path, version) in self.written.borrow().iter() {
                let Some((text, _)) = version else { continue };
                let held = held_bytes.contains(text) || live_bytes.contains(text);
                if !held || live.get(path).is_some_and(|l| l.contains(version)) {
                    continue;
                }
                let more = reach(path, version);
                live_bytes.extend(more.iter().flatten().map(|(text, _)| text.clone()));
                live.entry(path.clone()).or_default().extend(more);
                grew = true;
            }
            if !grew {
                break;
            }
        }
        let thrown = self.thrown.borrow();
        self.written
            .borrow()
            .iter()
            .filter(|(path, version)| {
                let anywhere = version.as_ref().is_some_and(|(text, _)| {
                    held_bytes.contains(text) || live_bytes.contains(text)
                });
                !anywhere
                    && !live.get(path).is_some_and(|l| l.contains(version))
                    && !thrown.contains(&(path.clone(), version.clone()))
            })
            .cloned()
            .collect()
    }
}

/// What a run exercised, by the lines its schedule logged: so a long run
/// can say that the cases it claims to cover came up, and how often.
/// A git command run in `dir` — a working copy, or a git directory alone:
/// the history git keeps for a submodule taken out (`.git/modules/<name>`),
/// whose `core.worktree` names the directory that went with it, so git
/// refuses to run there at all ("cannot chdir") unless told where its work
/// tree is. Read there as nothing, a version only that history held — a
/// submodule's own stash — was counted lost (seed 1052).
fn git_in(dir: &Path) -> std::process::Command {
    let mut git = std::process::Command::new("git");
    git.current_dir(dir);
    if dir.join("HEAD").is_file() && dir.join("objects").is_dir() {
        git.env("GIT_DIR", dir).env("GIT_WORK_TREE", dir);
    }
    git
}

/// What a pass over a pair passed over as quiet says (`peer::quiet_print`).
const QUIET_SKIP: &str = "unchanged on both sides since the last pass";

const COVERAGE: [(&str, &str); 41] = [
    ("saves during placement", "during placement:"),
    ("links made", ": link "),
    ("rules changed", ": rules:"),
    ("branches switched", ": switch to "),
    ("submodule commits", ": commit in tpl"),
    ("commits", ": commit"),
    ("directories renamed", ": rename directory"),
    ("passes stopped", "the pass stopped"),
    ("operations failed", ": Once: "),
    ("VMs out of reach", ": Dead: "),
    ("replies lost", ": Unsaid: "),
    ("scripts killed", ": Killed: "),
    ("a script's git failed", ": Failed: "),
    ("divergences", "have diverged"),
    ("Personal followed a switch", "moving Personal to"),
    ("both moved", "since they last agreed on"),
    ("conflicts in the submodule", "conflicts [\"tpl/"),
    ("user merges", "the user brings "),
    ("files moved aside", "aside"),
    ("submodule taken out", ": take tpl out"),
    ("submodule put back", ": put tpl back"),
    ("removal crossed", "taking the submodule tpl out of"),
    ("the user took one out too", "the user takes tpl out"),
    ("the user cloned it back", "the user clones tpl"),
    ("the user added it back", "the user adds tpl"),
    ("quiet pairs passed over", QUIET_SKIP),
    ("edits while no IDE ran", "while no IDE runs:"),
    ("windows closed", "the window closes:"),
    ("clean returns", "over a clean return"),
    ("the folder's win made", "making Personal this folder's"),
    ("work after the close", "what the window left running"),
    ("VMs cleared", "the VM is cleared for room"),
    (".git made again", "makes the folder's .git again in sha1"),
    (
        ".git in another format",
        "makes the folder's .git again in sha256",
    ),
    ("folders cloned afresh", "clones the folder afresh"),
    (
        "folders cloned shallow",
        "clones the folder afresh, shallow",
    ),
    ("HEADs detached", ": detach HEAD"),
    ("merges left under way", "left under way"),
    ("stale locks", "a lock of a git that is gone"),
    ("Personal took the new one", "keeping Personal's old one"),
    ("a win finished later", "finishing the folder's win"),
];

static TALLY: tracing_mutex::stdsync::Mutex<[usize; COVERAGE.len()]> =
    tracing_mutex::stdsync::Mutex::new([0; COVERAGE.len()]);

fn run_seed(seed: u64, steps: usize) {
    let ran = std::panic::catch_unwind(|| {
        let world = World::new(seed);
        world.run(steps);
        // `TASTE_SYNC_SIM_LOG=1` prints a schedule that held, too.
        if std::env::var_os("TASTE_SYNC_SIM_LOG").is_some() {
            eprintln!("{}", world.log.borrow().join("\n"));
        }
        let mut tally = TALLY.lock().unwrap();
        for line in world.log.borrow().iter() {
            for (i, (_, needle)) in COVERAGE.iter().enumerate() {
                if line.contains(needle) {
                    tally[i] += 1;
                }
            }
        }
    });
    if let Err(payload) = ran {
        eprintln!("(seed {seed}; replay with TASTE_SYNC_SIM_SEED={seed})");
        std::panic::resume_unwind(payload);
    }
}

/// A few seeds, every test run: enough to keep the harness honest.
#[test]
fn a_few_seeded_schedules_hold_the_specification() {
    if let Ok(seed) = std::env::var("TASTE_SYNC_SIM_SEED") {
        run_seed(seed.parse().unwrap(), 16);
        return;
    }
    for seed in 1..=3 {
        run_seed(seed, 12);
    }
}

/// Many seeds, on request: `cargo test -p taste-devcontainer sim_ --
/// --ignored`, `TASTE_SYNC_SIM_SEEDS` of them (default 50) from
/// `TASTE_SYNC_SIM_FROM` (default 1000).
#[test]
#[ignore]
fn sim_many_seeded_schedules_hold_the_specification() {
    let count: u64 = std::env::var("TASTE_SYNC_SIM_SEEDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(50);
    let from: u64 = std::env::var("TASTE_SYNC_SIM_FROM")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(1000);
    for seed in from..from + count {
        run_seed(seed, 16);
    }
    let tally = TALLY.lock().unwrap();
    eprintln!("{count} seeds from {from}; what they exercised:");
    for ((what, _), n) in COVERAGE.iter().zip(tally.iter()) {
        eprintln!("  {what}: {n}");
    }
}
