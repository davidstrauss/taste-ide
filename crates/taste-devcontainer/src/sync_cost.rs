//! What Personal's sync costs on a real repository, measured: a launch's
//! pass and the quiet pass after it, between two copies of a folder on
//! this machine — one as the folder, one as Personal's checkout — with
//! the VM's side stood in for by this machine, and every cost counted
//! (docs/spikes/sync-cost.md).
//!
//! The fixture `peer::tests::perf_a_quiet_pass_with_nested_submodules`
//! counts is cheap where the real repository is not, so it says how many
//! of each thing a pass does and nothing of where the minutes go. This one
//! is run against a copy of the repository that took them:
//!
//! ```sh
//! cp -a --reflink=auto ~/Projects/busybar-sidecar target/synccost/pristine
//! cp -a --reflink=auto target/synccost/pristine target/synccost/folder
//! cp -a --reflink=auto target/synccost/pristine target/synccost/checkout
//! TASTE_PERF_FOLDER=$PWD/target/synccost/folder \
//! TASTE_PERF_CHECKOUT=$PWD/target/synccost/checkout \
//!   cargo test -p taste-devcontainer --lib perf_a_real_repository \
//!   -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Both copies are written to, as a pass writes the folder and the
//! checkout. Its first pass is the launch's — the first in a process,
//! which decides every path the mirror holds — and the passes after it are
//! the steady state. Run it a second time on the same two copies for a
//! launch with nothing changed since the last, which is what the user's
//! launches were. `TASTE_PERF_RTT_MS` adds that many milliseconds to each
//! of the files service's round trips, and `TASTE_PERF_SSH_MS` to each ssh
//! connection, for the VM's distance, which this machine does not have.
//! `TASTE_PERF_PLAIN=1` leaves the logging `git` and ssh out, for the wall
//! time alone.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use taste_core::files::{ExecOutput, Files, RemoteFiles};
use tracing_mutex::stdsync::Mutex;

use crate::keys::Keys;
use crate::provision::Vm;

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// One round trip to the files service: its kind, what it named, when it
/// began and ended (seconds since the epoch, as the logging `git` writes
/// them).
#[derive(Debug, Clone)]
struct Trip {
    kind: &'static str,
    what: String,
    began: f64,
    ended: f64,
}

/// The files service, as this machine's filesystem, every round trip
/// recorded, and slowed by `rtt` as the VM's distance would.
#[derive(Debug)]
struct MeteredFiles {
    trips: Mutex<Vec<Trip>>,
    rtt: Duration,
}

impl MeteredFiles {
    fn trip<T>(&self, kind: &'static str, what: &Path, f: impl FnOnce() -> T) -> T {
        let began = now();
        if !self.rtt.is_zero() {
            std::thread::sleep(self.rtt);
        }
        let out = f();
        self.trips.lock().unwrap().push(Trip {
            kind,
            what: what.display().to_string(),
            began,
            ended: now(),
        });
        out
    }

    fn taken(&self) -> Vec<Trip> {
        std::mem::take(&mut *self.trips.lock().unwrap())
    }
}

impl RemoteFiles for MeteredFiles {
    fn describe(&self) -> String {
        "this machine, metered".into()
    }
    fn stat(&self, path: &Path) -> std::io::Result<taste_core::files::Stat> {
        self.trip("stat", path, || Files::Local.stat(path))
    }
    fn list(&self, path: &Path) -> std::io::Result<Vec<taste_core::files::Entry>> {
        self.trip("list", path, || Files::Local.list(path))
    }
    fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        self.trip("read", path, || Files::Local.read(path))
    }
    fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        self.trip("write", path, || Files::Local.write(path, bytes))
    }
    fn mkdir_all(&self, path: &Path) -> std::io::Result<()> {
        self.trip("mkdir", path, || Files::Local.mkdir_all(path))
    }
    fn remove(&self, path: &Path, recursive: bool) -> std::io::Result<()> {
        self.trip("remove", path, || Files::Local.remove(path, recursive))
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.trip("rename", from, || Files::Local.rename(from, to))
    }
    fn exec(&self, cwd: &Path, argv: &[String]) -> std::io::Result<ExecOutput> {
        // What it ran, in a few words: a script by its first line that
        // says something, a program by its first two words.
        let what = match argv {
            [sh, c, script, ..] if sh == "sh" && c == "-c" => {
                let first = script
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("set "))
                    .unwrap_or("");
                format!("sh: {}", first.chars().take(40).collect::<String>())
            }
            _ => argv.iter().take(2).cloned().collect::<Vec<_>>().join(" "),
        };
        let began = now();
        if !self.rtt.is_zero() {
            std::thread::sleep(self.rtt);
        }
        let (program, args) = argv.split_first().expect("a program");
        let output = std::process::Command::new(program)
            .args(args)
            .current_dir(cwd)
            .env("TASTE_PERF_SIDE", "vm")
            .stdin(std::process::Stdio::null())
            .output()?;
        self.trips.lock().unwrap().push(Trip {
            kind: "exec",
            what: format!("{} in {}", what, cwd.display()),
            began,
            ended: now(),
        });
        Ok(ExecOutput {
            status: output.status.code().unwrap_or(-1),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}

/// A process the logging `git` or ssh recorded.
#[derive(Debug, Clone)]
struct Spawn {
    side: String,
    began: f64,
    ended: f64,
    cwd: String,
    verb: String,
}

fn read_spawns(log: &Path) -> Vec<Spawn> {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let mut out = Vec::new();
    for line in text.lines() {
        // side began ended cwd<TAB>args
        let Some((head, args)) = line.split_once('\t') else {
            continue;
        };
        let mut head = head.splitn(4, ' ');
        let (Some(side), Some(began), Some(ended), Some(cwd)) =
            (head.next(), head.next(), head.next(), head.next())
        else {
            continue;
        };
        let mut cwd = cwd.to_string();
        let verb = if side == "ssh" {
            args.split_whitespace()
                .next()
                .unwrap_or("?")
                .trim_matches('\'')
                .to_string()
        } else {
            let mut words = args.split_whitespace();
            let mut verb = "?".to_string();
            while let Some(word) = words.next() {
                match word {
                    "-C" | "--work-tree" => {
                        if let Some(dir) = words.next() {
                            cwd = dir.to_string();
                        }
                    }
                    "-c" | "--git-dir" => {
                        words.next();
                    }
                    w if w.starts_with('-') => {}
                    w => {
                        verb = w.to_string();
                        break;
                    }
                }
            }
            verb
        };
        out.push(Spawn {
            side: side.to_string(),
            began: began.parse().unwrap_or(0.0),
            ended: ended.parse().unwrap_or(0.0),
            cwd,
            verb,
        });
    }
    out
}

/// The repository a path is in, as the pass names it: the submodule's path
/// under `root`, or "(parent)".
fn repository_of(path: &str, root: &Path, submodules: &[String]) -> String {
    let path = Path::new(path);
    let Ok(rel) = path.strip_prefix(root) else {
        return "(elsewhere)".into();
    };
    // The deepest submodule holding it; `.git/modules/<name>` is its git
    // directory, which a git run with `--git-dir` names.
    let rel = rel.display().to_string();
    let mut best = "(parent)".to_string();
    for sub in submodules {
        if (rel == *sub || rel.starts_with(&format!("{sub}/"))) && sub.len() > best.len() {
            best = sub.clone();
        }
    }
    if best == "(parent)" {
        if let Some(rest) = rel.strip_prefix(".git/modules/") {
            return format!("(module {})", rest.split("/.git").next().unwrap_or(rest));
        }
    }
    best
}

/// Every submodule under `root`, nested ones included, by path.
fn submodules_of(root: &Path) -> Vec<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "submodule",
            "foreach",
            "--quiet",
            "--recursive",
            "echo $displaypath",
        ])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

/// A pass's phases, as its `say` named them, each with when it began.
type Phases = Vec<(String, f64)>;

/// The repository a `say` line is about, and the phase: the leading
/// `path: ` prefixes the submodules' passes put on their lines.
fn split_phase(line: &str) -> (String, String) {
    let mut repo = Vec::new();
    let mut rest = line;
    while let Some((head, tail)) = rest.split_once(": ") {
        if head.is_empty() || head.contains(char::is_whitespace) {
            break;
        }
        repo.push(head);
        rest = tail;
    }
    let repo = if repo.is_empty() {
        "(parent)".to_string()
    } else {
        repo.join("/")
    };
    let cut = rest.find(|c: char| c.is_ascii_digit() || c == '(');
    (repo, rest[..cut.unwrap_or(rest.len())].trim().to_string())
}

/// One measured pass: wall time, its phases by repository, and what the
/// processes and round trips in it cost.
#[allow(clippy::too_many_arguments)]
fn report(
    label: &str,
    took: Duration,
    began: f64,
    ended: f64,
    phases: &Phases,
    spawns: &[Spawn],
    trips: &[Trip],
    folder: &Path,
    checkout: &Path,
    submodules: &[String],
) {
    eprintln!("\n===== {label}: {:.1} s =====", took.as_secs_f64());
    // Each phase's time, to the next one's start, summed by repository.
    let mut by_repo: BTreeMap<String, (f64, BTreeMap<String, f64>)> = BTreeMap::new();
    for (i, (line, at)) in phases.iter().enumerate() {
        let until = phases.get(i + 1).map_or(ended, |(_, next)| *next);
        let (repo, phase) = split_phase(line);
        // "syncing the submodule X" is said in the parent's pass, and is
        // that submodule's first phase.
        let (repo, phase) = match phase.strip_prefix("syncing the submodule ") {
            Some(sub) => (
                if repo == "(parent)" {
                    sub.trim().to_string()
                } else {
                    format!("{repo}/{}", sub.trim())
                },
                "share remotes, discover".to_string(),
            ),
            None => (repo, phase),
        };
        let entry = by_repo.entry(repo).or_default();
        entry.0 += until - at;
        *entry.1.entry(phase).or_default() += until - at;
    }
    if let Some((_, first)) = phases.first() {
        eprintln!("before the first phase: {:.2} s", first - began);
    }
    let mut repos: Vec<_> = by_repo.into_iter().collect();
    repos.sort_by(|a, b| b.1 .0.total_cmp(&a.1 .0));
    eprintln!("-- phases, by repository (slowest first) --");
    for (repo, (total, phases)) in &repos {
        let mut phases: Vec<_> = phases.iter().collect();
        phases.sort_by(|a, b| b.1.total_cmp(a.1));
        let words: Vec<String> = phases.iter().map(|(p, t)| format!("{p} {t:.2}")).collect();
        eprintln!("{total:8.2} s  {repo}: {}", words.join(", "));
    }
    // Processes, by side and verb: how many, and how long.
    let mut verbs: BTreeMap<(String, String), (usize, f64)> = BTreeMap::new();
    for s in spawns {
        let e = verbs.entry((s.side.clone(), s.verb.clone())).or_default();
        e.0 += 1;
        e.1 += s.ended - s.began;
    }
    eprintln!("-- processes, by side and verb --");
    let mut sides: BTreeMap<String, (usize, f64)> = BTreeMap::new();
    let mut verbs: Vec<_> = verbs.into_iter().collect();
    verbs.sort_by(|a, b| b.1 .1.total_cmp(&a.1 .1));
    for ((side, verb), (n, t)) in &verbs {
        eprintln!("{side:5} {verb:20} {n:6} {t:9.2} s");
        let s = sides.entry(side.clone()).or_default();
        s.0 += n;
        s.1 += t;
    }
    for (side, (n, t)) in &sides {
        eprintln!("{side:5} TOTAL {n} processes, {t:.2} s");
    }
    // Host git by repository.
    let mut host_repo: BTreeMap<String, (usize, f64)> = BTreeMap::new();
    for s in spawns.iter().filter(|s| s.side == "host") {
        let repo = repository_of(&s.cwd, folder, submodules);
        let e = host_repo.entry(repo).or_default();
        e.0 += 1;
        e.1 += s.ended - s.began;
    }
    let mut host_repo: Vec<_> = host_repo.into_iter().collect();
    host_repo.sort_by(|a, b| b.1 .1.total_cmp(&a.1 .1));
    eprintln!("-- host git, by repository --");
    for (repo, (n, t)) in host_repo.iter().take(12) {
        eprintln!("{n:5} {t:8.2} s  {repo}");
    }
    // The ten slowest host gits, by what they were.
    let mut slow: Vec<&Spawn> = spawns.iter().filter(|s| s.side != "ssh").collect();
    slow.sort_by(|a, b| (b.ended - b.began).total_cmp(&(a.ended - a.began)));
    eprintln!("-- slowest processes --");
    for s in slow.iter().take(15) {
        let root = if s.side == "vm" { checkout } else { folder };
        eprintln!(
            "{:8.2} s  {} {} in {}",
            s.ended - s.began,
            s.side,
            s.verb,
            repository_of(&s.cwd, root, submodules)
        );
    }
    // Round trips, by kind.
    let mut kinds: BTreeMap<&str, (usize, f64)> = BTreeMap::new();
    for t in trips {
        let e = kinds.entry(t.kind).or_default();
        e.0 += 1;
        e.1 += t.ended - t.began;
    }
    eprintln!(
        "-- files service: {} round trips, {:.2} s --",
        trips.len(),
        trips.iter().map(|t| t.ended - t.began).sum::<f64>()
    );
    for (kind, (n, t)) in &kinds {
        eprintln!("{kind:7} {n:6} {t:9.2} s");
    }
    let mut execs: BTreeMap<String, (usize, f64)> = BTreeMap::new();
    for t in trips.iter().filter(|t| t.kind == "exec") {
        let what = t.what.split(" in ").next().unwrap_or("").to_string();
        let e = execs.entry(what).or_default();
        e.0 += 1;
        e.1 += t.ended - t.began;
    }
    for (what, (n, t)) in &execs {
        eprintln!("  exec {n:4} {t:8.2} s  {what}");
    }
    let mut slow_exec: Vec<&Trip> = trips.iter().filter(|t| t.kind == "exec").collect();
    slow_exec.sort_by(|a, b| (b.ended - b.began).total_cmp(&(a.ended - a.began)));
    for t in slow_exec.iter().take(8) {
        eprintln!("  {:8.2} s  {}", t.ended - t.began, t.what);
    }
}

/// See the module's comment for how to run it.
#[test]
#[ignore]
fn perf_a_real_repository() {
    let (Some(folder), Some(checkout)) = (
        std::env::var_os("TASTE_PERF_FOLDER").map(PathBuf::from),
        std::env::var_os("TASTE_PERF_CHECKOUT").map(PathBuf::from),
    ) else {
        eprintln!("TASTE_PERF_FOLDER and TASTE_PERF_CHECKOUT name the two copies; skipped");
        return;
    };
    let passes: usize = std::env::var("TASTE_PERF_PASSES")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(2);
    let ms = |name: &str| {
        Duration::from_millis(
            std::env::var(name)
                .ok()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0),
        )
    };
    let plain = std::env::var_os("TASTE_PERF_PLAIN").is_some();
    let scratch = folder.parent().unwrap().join("meter");
    let _ = std::fs::remove_dir_all(&scratch);
    let bin = scratch.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = scratch.join("spawns.log");
    let real = String::from_utf8(
        std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let exe = |path: &Path, text: String| {
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
    };
    // A `git` that says which side ran it, when, where, and what, after it
    // ran; and an ssh that runs git's far end here, slowed by the distance
    // asked for.
    exe(
        &bin.join("git"),
        format!(
            "#!/bin/bash\ns=$EPOCHREALTIME\n'{real}' \"$@\"\nrc=$?\na=\"$*\"\n\
             printf '%s %s %s %s\\t%s\\n' \"${{TASTE_PERF_SIDE:-host}}\" \"$s\" \
             \"$EPOCHREALTIME\" \"$PWD\" \"${{a//$'\\n'/ }}\" >> '{}'\nexit $rc\n",
            log.display()
        ),
    );
    let ssh_delay = ms("TASTE_PERF_SSH_MS").as_secs_f64();
    let ssh = scratch.join("ssh");
    exe(
        &ssh,
        format!(
            "#!/bin/bash\nfor last; do :; done\ns=$EPOCHREALTIME\nsleep {ssh_delay}\n\
             TASTE_PERF_SIDE=vm sh -c \"$last\"\nrc=$?\n\
             printf 'ssh %s %s %s\\t%s\\n' \"$s\" \"$EPOCHREALTIME\" \"$PWD\" \"$last\" >> '{}'\n\
             exit $rc\n",
            if plain {
                "/dev/null".into()
            } else {
                log.display().to_string()
            }
        ),
    );
    // Personal's copy takes pushes as the placed checkout does.
    let submodules = submodules_of(&folder);
    for side in std::iter::once(String::new()).chain(submodules.iter().cloned()) {
        let dir = checkout.join(&side);
        let out = std::process::Command::new(&real)
            .arg("-C")
            .arg(&dir)
            .args(["config", "receive.denyCurrentBranch", "updateInstead"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", dir.display());
    }
    eprintln!("{} submodules", submodules.len());
    let keys = Keys::at(scratch.join("keys")).with_ssh_for_tests(&ssh);
    let vm = Vm {
        domain: "test".into(),
        ssh: crate::provision::SshAddr::Loopback(22),
        workspace_root: folder.clone(),
        state: crate::provision::VmState::Running,
        cloud: None,
    };
    let metered = std::sync::Arc::new(MeteredFiles {
        trips: Mutex::new(Vec::new()),
        rtt: ms("TASTE_PERF_RTT_MS"),
    });
    let files = Files::Remote(metered.clone());
    let path = std::env::var_os("PATH").unwrap_or_default();
    if !plain {
        std::env::set_var(
            "PATH",
            format!("{}:{}", bin.display(), path.to_string_lossy()),
        );
    }
    for n in 1..=passes {
        let _ = std::fs::remove_file(&log);
        metered.taken();
        let phases: std::sync::Arc<Mutex<Phases>> = Default::default();
        let say = {
            let phases = phases.clone();
            move |line: &str| phases.lock().unwrap().push((line.to_string(), now()))
        };
        let began_at = now();
        let began = Instant::now();
        let sync = crate::peer::sync_primary_peer_with(
            &folder,
            &vm,
            &keys,
            &files,
            &checkout,
            None,
            &|_, _, _| {},
            &say,
        );
        let took = began.elapsed();
        let ended_at = now();
        let label = if n == 1 {
            "pass 1, the launch's".to_string()
        } else {
            format!("pass {n}, quiet")
        };
        let spawns = read_spawns(&log);
        let trips = metered.taken();
        report(
            &label,
            took,
            began_at,
            ended_at,
            &phases.lock().unwrap(),
            &spawns,
            &trips,
            &folder,
            &checkout,
            &submodules,
        );
        match sync {
            Ok(sync) => eprintln!(
                "sent {} received {} missed {} pushed {} conflicts {} note {:?}",
                sync.sent,
                sync.received,
                sync.missed,
                sync.pushed,
                sync.conflicts.len(),
                sync.note
            ),
            Err(e) => eprintln!("the pass failed: {e:#}"),
        }
    }
    std::env::set_var("PATH", path);
}

/// What one host git costs to start, by how it is started: through
/// `taste_git::cli::Git`, and bare, with and without its environment
/// cleared and with the program named by path, in a process with a heap
/// the size of the IDE's and without.
///
/// `cargo test -p taste-devcontainer --lib perf_a_spawn -- --ignored
/// --nocapture`
#[test]
#[ignore]
fn perf_a_spawn() {
    // A repository of its own, since a worktree's `.git` names a path
    // the devcontainer does not have.
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().to_path_buf();
    assert!(std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&dir)
        .status()
        .unwrap()
        .success());
    let n = 200;
    let time = |label: &str, f: &dyn Fn()| {
        let began = Instant::now();
        for _ in 0..n {
            f();
        }
        eprintln!(
            "{label:40} {:6.2} ms each",
            began.elapsed().as_secs_f64() * 1000.0 / n as f64
        );
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    let real = String::from_utf8(
        std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let run = |heap: &str| {
        time(&format!("{heap}: cli::Git"), &|| {
            taste_git::cli::Git::exactly(&dir, None)
                .text(&["rev-parse", "--git-dir"])
                .unwrap();
        });
        time(&format!("{heap}: git, env cleared, PATH"), &|| {
            std::process::Command::new("git")
                .args(["rev-parse", "--git-dir"])
                .env_clear()
                .env("PATH", &path)
                .output()
                .unwrap();
        });
        time(&format!("{heap}: git, env kept"), &|| {
            std::process::Command::new("git")
                .args(["rev-parse", "--git-dir"])
                .output()
                .unwrap();
        });
        time(&format!("{heap}: {real}, env cleared"), &|| {
            std::process::Command::new(&real)
                .args(["rev-parse", "--git-dir"])
                .env_clear()
                .env("PATH", &path)
                .output()
                .unwrap();
        });
    };
    run("small heap");
    // A heap of a gigabyte, touched, as a window's process has.
    let heap: Vec<Vec<u8>> = (0..256).map(|i| vec![i as u8; 4 << 20]).collect();
    run("1 GiB heap");
    drop(heap);
}
