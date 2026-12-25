//! **The peer and its checkout, kept in step over ssh.**
//!
//! An environment whose checkout is in a VM has two repositories: the
//! checkout over there, and its **peer** on this host holding the refs
//! (docs/ENVIRONMENTS.md → "The topology: remote by default"). They are
//! related by git's own transport — push and fetch over the VM's ssh
//! forward — and never by a file-level sync: divergence is then an
//! ordinary branch relationship the review surfaces already draw.
//!
//! # The `git` CLI, on purpose
//!
//! The IDE's own git (`taste_git::cli`) reaches no network, and stays so:
//! the user's own push goes through the `git` CLI with the user's config
//! so that ssh, its keys, and its prompts are the system's. This module
//! runs the same CLI with the **workspace's** identity and `known_hosts`
//! (`crate::keys`), never the user's — the VM is the project's, and so is
//! the trust. `receive-pack` and `upload-pack` run in the VM, which is the
//! untrusted side; this host runs only its own client.
//!
//! # No credential enters the VM
//!
//! The push carries refs. Nothing here ever runs `git push` FROM the VM to
//! anywhere: the user's remote is reached from the peer, on this host,
//! with the user's keys, which is the "no push, ever" the standard makes
//! (CLAUDE.md → the boundary is the host).

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use taste_core::podman::host_argv;

use taste_core::files::Files;

use crate::keys::Keys;
use crate::provision::{SshAddr, Vm, GUEST_USER};
pub use taste_git::mirror::{Resolve, Side};

/// The refspecs a checkout's peer tracks: the branches, the tags, and the
/// IDE's own refs — snapshots among them.
pub const PEER_REFSPECS: [&str; 3] = [
    "+refs/heads/*:refs/heads/*",
    "+refs/tags/*:refs/tags/*",
    "+refs/taste/*:refs/taste/*",
];

/// The URL of a repository at `path` in `vm`: over vsock, git's scp-like
/// form, `core@vsock%CID:/path`, the host systemd's proxy is reached by
/// (`Keys::git_ssh_command` gives git the proxy); through a cloud host's
/// tunnel, `ssh://` with its port.
pub fn guest_url(vm: &Vm, path: &Path) -> String {
    match vm.ssh {
        SshAddr::Vsock(_) => format!("{}:{}", vm.ssh.destination(), path.display()),
        SshAddr::Loopback(port) => {
            format!("ssh://{GUEST_USER}@127.0.0.1:{port}{}", path.display())
        }
    }
}

/// Push the peer's refs into the checkout at `path` in `vm`.
pub fn push_to_guest(
    peer: &Path,
    vm: &Vm,
    keys: &Keys,
    path: &Path,
    refspecs: &[&str],
) -> Result<()> {
    push_to_guest_with_progress(peer, vm, keys, path, refspecs, &mut |_| {})
}

/// [`push_to_guest`], handing each of git's progress lines to
/// `progress` as it is printed — the seed of a fresh checkout is the
/// whole repository over the VM's ssh, which is minutes of
/// silence without them (David, 2026-09-22: "It still seems to hang a
/// long time without feedback on checking out the workspace").
pub fn push_to_guest_with_progress(
    peer: &Path,
    vm: &Vm,
    keys: &Keys,
    path: &Path,
    refspecs: &[&str],
    progress: &mut dyn FnMut(&GitProgress),
) -> Result<()> {
    // git refuses a push whose patterns match nothing ("No refs in common
    // and none specified"), which is every pattern in a repository fresh
    // from `git init`, and the remotes' pattern in one with no remote.
    // Nothing to send is a push that is already done.
    if !sends_anything(peer, refspecs) {
        return Ok(());
    }
    let refspecs: Vec<String> = refspecs.iter().map(|s| s.to_string()).collect();
    push_streaming(peer, keys, vm, path, &["--progress"], &refspecs, progress)
        .with_context(|| format!("pushing to {} in {}", path.display(), vm.domain))
}

/// The push of `refspecs` from the repository at `from` to the one at `to`
/// in the VM.
///
/// From a shallow clone, where it fails, the commits its history begins at
/// go first, one push each, and then it is tried again: git's receive-pack
/// takes one new such commit at a time, and gives up on the refs after the
/// first where a push brings more ("remote failed to report status", git
/// 2.56). Once they are there, the push is one like any other.
fn push_streaming(
    from: &Path,
    keys: &Keys,
    vm: &Vm,
    to: &Path,
    flags: &[&str],
    refspecs: &[String],
    progress: &mut dyn FnMut(&GitProgress),
) -> Result<()> {
    let url = guest_url(vm, to);
    let mut args: Vec<String> = vec!["push".into(), RECEIVE_PACK.into()];
    args.extend(flags.iter().map(|flag| flag.to_string()));
    args.push(url.clone());
    args.extend(refspecs.iter().cloned());
    let Err(refused) = git_streaming(from, keys, vm.ssh, &args, progress) else {
        return Ok(());
    };
    let Some(beginnings) = push_beginnings(from, keys, vm, to)? else {
        return Err(refused);
    };
    git_streaming(from, keys, vm.ssh, &args, progress)?;
    beginnings.forget(from, keys, vm, to);
    Ok(())
}

/// Commits [`push_beginnings`] gave a name of their own over there.
pub(crate) struct Beginnings(Vec<String>);

impl Beginnings {
    /// The names taken away, once the branches hold the commits. One left
    /// behind only holds what a branch does.
    pub(crate) fn forget(self, from: &Path, keys: &Keys, vm: &Vm, to: &Path) {
        let mut args = vec!["push".to_string(), guest_url(vm, to)];
        args.extend(self.0.iter().map(|name| format!(":{name}")));
        if let Err(e) = git_streaming(from, keys, vm.ssh, &args, &mut |_| {}) {
            tracing::debug!("letting go of the names a shallow history went by: {e:#}");
        }
    }
}

/// The commits a shallow clone's history begins at, given to the repository
/// at `to` one push each; `None` for a whole one, with nothing done.
///
/// Before the first push of all into a checkout ([`crate::registry`]'s
/// placement), rather than once it has failed: git had by then written the
/// files of the branch checked out there, and refused the second try for
/// them ("Working directory has staged changes").
pub(crate) fn push_beginnings(
    from: &Path,
    keys: &Keys,
    vm: &Vm,
    to: &Path,
) -> Result<Option<Beginnings>> {
    let begins = shallow_commits(from)?;
    if begins.is_empty() {
        return Ok(None);
    }
    let url = guest_url(vm, to);
    let mut names = Vec::new();
    for commit in begins {
        let name = format!("refs/taste/shallow/{commit}");
        let args = [
            "push".to_string(),
            RECEIVE_PACK.into(),
            url.clone(),
            format!("+{commit}:{name}"),
        ];
        git_streaming(from, keys, vm.ssh, &args, &mut |_| {})?;
        names.push(name);
    }
    Ok(Some(Beginnings(names)))
}

/// The commits a shallow clone's history begins at; none for a whole one.
fn shallow_commits(repository: &Path) -> Result<Vec<String>> {
    let git = taste_git::cli::Git::exactly(repository, None);
    if git.text(&["rev-parse", "--is-shallow-repository"])? != "true" {
        return Ok(Vec::new());
    }
    let begins = git.text(&["rev-list", "--max-parents=0", "--all"])?;
    Ok(begins.lines().map(str::to_string).collect())
}

/// The far side of a push, told to take a shallow folder's history as the
/// folder has it: a repository refuses a push that would make it shallow
/// otherwise, and a folder cloned with `--depth` could never be placed.
const RECEIVE_PACK: &str = "--receive-pack=git -c receive.shallowUpdate=true receive-pack";

/// Whether `refspecs` name anything the peer has. A source that is not a
/// trailing-`*` pattern counts as something, for git to judge; the
/// patterns are looked up, less what a `^` pattern excludes.
fn sends_anything(peer: &Path, refspecs: &[&str]) -> bool {
    let mut include = Vec::new();
    let mut exclude = Vec::new();
    for spec in refspecs {
        if let Some(negative) = spec.strip_prefix('^') {
            match negative.strip_suffix('*') {
                Some(prefix) => exclude.push(prefix.to_string()),
                None => exclude.push(negative.to_string()),
            }
            continue;
        }
        let source = spec.trim_start_matches('+').split(':').next().unwrap_or("");
        match source.strip_suffix('*') {
            Some(prefix) if !prefix.contains('*') => include.push(prefix.to_string()),
            _ => return true,
        }
    }
    if include.is_empty() {
        return false;
    }
    let mut argv = taste_git::private::cli_prefix(peer);
    argv.extend(["for-each-ref".to_string(), "--format=%(refname)".into()]);
    argv.extend(include);
    let (program, argv) = host_argv(taste_core::podman::sandboxed(), "git", argv);
    let Ok(out) = std::process::Command::new(&program)
        .args(&argv)
        .stdin(std::process::Stdio::null())
        .output()
    else {
        return true;
    };
    if !out.status.success() {
        return true;
    }
    String::from_utf8_lossy(&out.stdout).lines().any(|name| {
        !exclude
            .iter()
            .any(|prefix| name.starts_with(prefix.as_str()))
    })
}

/// One of git's progress lines — `Writing objects:  45% (1364/3031),
/// 40.20 MiB | 12.00 MiB/s`, or `remote: Resolving deltas: 100%
/// (800/800), done.` — read into its parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitProgress {
    /// Git's own name for the phase: `Writing objects`.
    pub phase: String,
    /// The phase runs at the other end (`remote: `) — in the VM.
    pub remote: bool,
    pub percent: Option<u8>,
    /// Done of total, where git counts.
    pub count: Option<(u64, u64)>,
    /// How much has crossed so far, as git words it (`40.20 MiB`); the
    /// rate is left off, since it changes at every print.
    pub bytes: Option<String>,
    /// The phase's last print.
    pub done: bool,
}

impl GitProgress {
    /// The line read as a progress print, or `None` for anything else —
    /// `Total …`, `Delta compression using …`, an error.
    pub fn parse(line: &str) -> Option<Self> {
        let line = line.replace("\x1b[K", "");
        let line = line.trim();
        let (remote, line) = match line.strip_prefix("remote:") {
            Some(rest) => (true, rest.trim_start()),
            None => (false, line),
        };
        let (phase, rest) = line.split_once(':')?;
        if phase.is_empty() || !phase.chars().all(|c| c.is_ascii_alphabetic() || c == ' ') {
            return None;
        }
        let rest = rest.trim();
        let done = rest.ends_with("done.");
        let percent = rest
            .split_once('%')
            .and_then(|(n, _)| n.trim().parse::<u8>().ok());
        let count = rest
            .split_once('(')
            .and_then(|(_, after)| after.split_once(')'))
            .and_then(|(inside, _)| inside.split_once('/'))
            .and_then(|(a, b)| Some((a.trim().parse().ok()?, b.trim().parse().ok()?)));
        let bytes = rest
            .split_once("), ")
            .map(|(_, after)| after.split('|').next().unwrap_or(after))
            .map(|b| {
                b.trim_end_matches("done.")
                    .trim()
                    .trim_end_matches(',')
                    .trim()
            })
            .filter(|b| b.ends_with("iB") || b.ends_with(" bytes"))
            .map(str::to_string);
        // A phase with none of these is not progress: `Enumerating
        // objects: 3031, done.` has its done, anything without is words.
        if percent.is_none() && !done {
            return None;
        }
        Some(Self {
            phase: phase.to_string(),
            remote,
            percent,
            count,
            bytes,
            done,
        })
    }
}

impl GitProgress {
    /// The print as a person reads it: `sending objects, 45% (1364 of
    /// 3031), 40.20 MiB`. The phase in plain words, the measures git gave,
    /// and nothing that changes faster than the percentage does.
    pub fn words(&self) -> String {
        let phase = match (self.remote, self.phase.as_str()) {
            (false, "Enumerating objects" | "Counting objects") => "counting objects".to_string(),
            (false, "Writing objects") => "sending objects".to_string(),
            (true, "Resolving deltas") => "indexing them in the VM".to_string(),
            (true, "Unpacking objects") => "unpacking them in the VM".to_string(),
            (true, other) => format!("{} in the VM", other.to_lowercase()),
            (false, other) => other.to_lowercase(),
        };
        let mut out = phase;
        if let Some(percent) = self.percent {
            out.push_str(&format!(", {percent}%"));
        }
        if let Some((done, total)) = self.count.filter(|(_, total)| *total > 0) {
            out.push_str(&format!(" ({done} of {total})"));
        }
        if let Some(bytes) = &self.bytes {
            out.push_str(&format!(", {bytes}"));
        }
        if self.done {
            out.push_str(", done");
        }
        out
    }
}

/// Paces progress prints to what a person can read: a new phase and a
/// phase's end at once, and otherwise one a second — a percentage that
/// moves every frame is flicker, not information.
#[derive(Debug, Default)]
pub struct ProgressPace {
    last: Option<std::time::Instant>,
    phase: Option<(bool, String)>,
}

impl ProgressPace {
    pub fn due(&mut self, p: &GitProgress) -> bool {
        let phase = (p.remote, p.phase.clone());
        let now = std::time::Instant::now();
        let due = p.done
            || self.phase.as_ref() != Some(&phase)
            || self
                .last
                .is_none_or(|last| now.duration_since(last) >= std::time::Duration::from_secs(1));
        if due {
            self.last = Some(now);
            self.phase = Some(phase);
        }
        due
    }
}

/// [`git`] for a transfer: stdout discarded, stderr read as it is
/// written, each progress print (git redraws with `\r`) handed to
/// `progress`, and the rest kept for the error.
fn git_streaming(
    peer: &Path,
    keys: &Keys,
    to: SshAddr,
    args: &[String],
    progress: &mut dyn FnMut(&GitProgress),
) -> Result<()> {
    use std::io::Read;
    let mut argv = taste_git::private::cli_prefix(peer);
    argv.extend(args.iter().cloned());
    let (program, argv) = host_argv(taste_core::podman::sandboxed(), "git", argv);
    let mut child = std::process::Command::new(&program)
        .args(&argv)
        .env("GIT_SSH_COMMAND", keys.git_ssh_command(to))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("running {program}"))?;
    let mut stderr = child.stderr.take().context("git's stderr")?;
    let mut said: Vec<String> = Vec::new();
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    let mut take = |segment: &[u8], said: &mut Vec<String>| {
        let text = String::from_utf8_lossy(segment);
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        match GitProgress::parse(text) {
            Some(p) => progress(&p),
            None => {
                if said.len() >= 40 {
                    said.remove(0);
                }
                said.push(text.to_string());
            }
        }
    };
    loop {
        let n = match stderr.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).context("reading git's stderr"),
        };
        pending.extend_from_slice(&buf[..n]);
        while let Some(at) = pending.iter().position(|b| *b == b'\r' || *b == b'\n') {
            let segment: Vec<u8> = pending.drain(..=at).collect();
            take(&segment, &mut said);
        }
    }
    take(&pending, &mut said);
    let status = child
        .wait()
        .with_context(|| format!("waiting for {program}"))?;
    if !status.success() {
        bail!(
            "git {}: {}",
            args.first().map(String::as_str).unwrap_or_default(),
            git_reason(&said)
        );
    }
    Ok(())
}

/// What a failed transfer said that is the reason, from what it printed
/// that was not progress: the refusals, the errors, and the rejected refs,
/// each once, without git's account of what it packed and of every ref
/// that did go. A push of a few hundred remote-tracking refs into a partial
/// clone printed its "Delta compression" and "Total" first and its reason
/// four lines and a screen of `[new reference]` after, and the log's first
/// line was the chatter (2026-12-13). All of it, when nothing else is left.
fn git_reason(said: &[String]) -> String {
    let chatter = |line: &str| {
        let line = line.trim_start();
        line.starts_with("Delta compression")
            || line.starts_with("Total ")
            || line.starts_with("To ")
            || line.contains("[new reference]")
            || line.contains("[new branch]")
            || line.contains("[new tag]")
            || line.contains("[up to date]")
            || (line.contains("..") && line.contains(" -> ") && !line.contains('!'))
    };
    let mut kept: Vec<&str> = Vec::new();
    for line in said.iter().map(String::as_str) {
        if !chatter(line) && !kept.contains(&line) {
            kept.push(line);
        }
    }
    if kept.is_empty() {
        return said.join("\n");
    }
    kept.join("\n")
}

/// Fetch the checkout's refs at `path` in `vm` into the peer. The peer's
/// HEAD is parked on an unborn branch (`taste_git::strip_worktree`), so
/// every branch may be updated.
pub fn fetch_from_guest(
    peer: &Path,
    vm: &Vm,
    keys: &Keys,
    path: &Path,
    refspecs: &[&str],
) -> Result<()> {
    // Never into submodules: git would fetch a commit made in one from the
    // submodule's own remote, which does not have it, and fail the whole
    // fetch. A submodule is synced as a pair of its own (`sync_submodules`).
    let mut args = vec![
        "fetch".to_string(),
        "--quiet".into(),
        "--update-head-ok".into(),
        "--no-recurse-submodules".into(),
        guest_url(vm, path),
    ];
    args.extend(refspecs.iter().map(|s| s.to_string()));
    fetch_whole(peer, keys, vm.ssh, args, None)
        .with_context(|| format!("fetching from {} in {}", path.display(), vm.domain))
}

/// The fetch `args` ask for, with every ref they name brought: a shallow
/// clone's, whose history begins at a commit this repository does not have,
/// git leaves out with a warning and exits 0, and a pass read that as
/// having everything (the kept copy of a shallow Personal held no ref at
/// all, 2026-12-24). A shallow repository takes such a beginning, being one
/// already; a whole one is not cut short for it, and says so.
fn fetch_whole(
    into: &Path,
    keys: &Keys,
    from: SshAddr,
    mut args: Vec<String>,
    progress: Option<FetchProgress>,
) -> Result<()> {
    let left_out = |said: &str| said.contains("shallow roots are not allowed");
    if !left_out(&fetch_within_floor_reporting(
        into,
        keys,
        from,
        &args,
        progress.clone(),
    )?) {
        return Ok(());
    }
    if shallow_commits(into)?.is_empty() {
        bail!(
            "its history begins at a commit this repository does not have, as a shallow \
             clone's does; git fetch --unshallow there completes it"
        );
    }
    args.insert(1, "--update-shallow".into());
    fetch_within_floor_reporting(into, keys, from, &args, progress)?;
    Ok(())
}

/// Told each of git's progress prints as a fetch goes: called from the
/// thread reading git's stderr.
pub type FetchProgress = std::sync::Arc<dyn Fn(&GitProgress) + Send + Sync>;

/// [`fetch_from_guest`], handing git's progress to `progress` as it comes.
pub fn fetch_from_guest_reporting(
    peer: &Path,
    vm: &Vm,
    keys: &Keys,
    path: &Path,
    refspecs: &[&str],
    progress: FetchProgress,
) -> Result<()> {
    let mut args = vec![
        "fetch".to_string(),
        "--progress".into(),
        "--update-head-ok".into(),
        "--no-recurse-submodules".into(),
        guest_url(vm, path),
    ];
    args.extend(refspecs.iter().map(|s| s.to_string()));
    fetch_whole(peer, keys, vm.ssh, args, Some(progress))
        .with_context(|| format!("fetching from {} in {}", path.display(), vm.domain))
}

/// Every ref the repository at `path` in `vm` has, in the bare one at
/// `into`, which is a copy of it: its history as far as it has it.
pub(crate) fn copy_from_guest(into: &Path, vm: &Vm, keys: &Keys, path: &Path) -> Result<()> {
    let args = [
        "fetch",
        "--quiet",
        "--update-shallow",
        "--no-recurse-submodules",
        &guest_url(vm, path),
        "+refs/*:refs/*",
    ]
    .map(str::to_string);
    fetch_within_floor(into, keys, vm.ssh, &args)
        .with_context(|| format!("fetching from {} in {}", path.display(), vm.domain))?;
    Ok(())
}

/// Why `bytes` more on the disk holding `dir` would take it under the
/// desktop's floor (`taste_core::environment::MIN_FREE_DISK_BYTES`), or
/// `None` when they fit. A disk that will not say how full it is is let
/// through, as the IDE's other free-space checks do.
pub fn room_for(dir: &Path, bytes: u64, doing: &str) -> Option<String> {
    let floor = taste_core::environment::MIN_FREE_DISK_BYTES;
    let free = taste_core::environment::free_bytes(dir)?;
    if free.saturating_sub(bytes) >= floor {
        return None;
    }
    let gib = |b: u64| b as f64 / (1024.0 * 1024.0 * 1024.0);
    Some(format!(
        "{doing} needs {:.1} GiB and this disk has {:.1} GiB free; the IDE keeps {:.0} GiB \
         free for the desktop, so nothing was written — free some space and it continues",
        gib(bytes),
        gib(free),
        gib(floor)
    ))
}

/// A fetch from a checkout, which is the agent's: it decides how many bytes
/// come back, and they land in this host's repository before anything can
/// look at them. So the fetch is refused on a disk already under the floor,
/// and stopped — asked to stop, and killed if it will not — the moment the
/// disk crosses it, its half-received pack removed after (review,
/// 2026-09-23). Polled rather than capped: a pack's size is not known until
/// it has arrived, and the floor is the quantity that actually matters.
///
/// What git said, which may be a warning of something it did not do.
fn fetch_within_floor(peer: &Path, keys: &Keys, to: SshAddr, args: &[String]) -> Result<String> {
    fetch_within_floor_reporting(peer, keys, to, args, None)
}

/// [`fetch_within_floor`], handing each progress print to `progress`; the
/// rest of what git says is what it returns.
fn fetch_within_floor_reporting(
    peer: &Path,
    keys: &Keys,
    to: SshAddr,
    args: &[String],
    progress: Option<FetchProgress>,
) -> Result<String> {
    if let Some(reason) = room_for(peer, 0, "fetching from the VM") {
        bail!("{reason}");
    }
    let mut argv = taste_git::private::cli_prefix(peer);
    argv.extend(args.iter().cloned());
    let (program, argv) = host_argv(taste_core::podman::sandboxed(), "git", argv);
    let started = std::time::SystemTime::now();
    let mut child = std::process::Command::new(&program)
        .args(&argv)
        .env("GIT_SSH_COMMAND", keys.git_ssh_command(to))
        // Its words are read ([`fetch_whole`]).
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("running {program}"))?;
    // Read as it comes, so a chatty stderr cannot fill the pipe and stall
    // the fetch the loop below is waiting on.
    let stderr = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let Some(progress) = progress else {
                let mut text = String::new();
                let _ = std::io::Read::read_to_string(&mut pipe, &mut text);
                return text;
            };
            // Git redraws its progress with `\r`: each print a segment,
            // and every segment that is not one kept for the error.
            let mut kept = String::new();
            let mut pending: Vec<u8> = Vec::new();
            let mut buf = [0u8; 8192];
            let take = |segment: &[u8], kept: &mut String| {
                let text = String::from_utf8_lossy(segment);
                let text = text.trim();
                if text.is_empty() {
                    return;
                }
                match GitProgress::parse(text) {
                    Some(p) => progress(&p),
                    None => {
                        kept.push_str(text);
                        kept.push('\n');
                    }
                }
            };
            loop {
                let n = match std::io::Read::read(&mut pipe, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                pending.extend_from_slice(&buf[..n]);
                while let Some(at) = pending.iter().position(|b| *b == b'\r' || *b == b'\n') {
                    let segment: Vec<u8> = pending.drain(..=at).collect();
                    take(&segment, &mut kept);
                }
            }
            take(&pending, &mut kept);
            kept
        })
    });
    let mut stopped = None;
    // The disk is looked at every quarter second, but the fetch's end is
    // waited on rather than polled for: a sleep between polls made every
    // fetch take a quarter second at least, and a pass of a parent with
    // 26 submodules made 53 of them (2026-12-13, docs/spikes/sync-cost.md).
    let exited = ExitWatch::new(&child);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if stopped.is_none() {
            if let Some(reason) = room_for(peer, 0, "fetching from the VM") {
                // SIGTERM first: under the Flatpak the child is
                // `flatpak-spawn`, which forwards it to the host's git and
                // would leave that git running if killed outright.
                unsafe {
                    libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
                }
                stopped = Some((reason, std::time::Instant::now()));
            }
        } else if stopped
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() > std::time::Duration::from_secs(5))
        {
            let _ = child.kill();
        }
        exited.wait(std::time::Duration::from_millis(250));
    };
    let stderr = stderr
        .and_then(|reader| reader.join().ok())
        .unwrap_or_default();
    if let Some((reason, _)) = stopped {
        if let Some(git) = taste_git::GitWorkspace::discover(peer) {
            remove_partial_packs(git.git_dir(), started);
        }
        bail!("{reason}");
    }
    if !status.success() {
        bail!("git fetch: {}", stderr.trim());
    }
    Ok(stderr)
}

/// A child's exit, waited on with a timeout: its pidfd polled, which wakes
/// the moment it exits, or — on a kernel without pidfds — a plain sleep
/// of the timeout. It never reaps the child, so `try_wait` after it is
/// still the one that does, and a pid reused after that is never touched.
struct ExitWatch(Option<std::os::fd::OwnedFd>);

impl ExitWatch {
    fn new(child: &std::process::Child) -> Self {
        use std::os::fd::FromRawFd;
        // SAFETY: pidfd_open takes a pid and flags and returns a new file
        // descriptor or -1; the child is ours and not yet reaped.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) };
        // SAFETY: a non-negative return is a descriptor this process owns
        // and nothing else holds.
        Self((fd >= 0).then(|| unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) }))
    }

    /// Until the child exits or `timeout` passes, whichever is first.
    fn wait(&self, timeout: std::time::Duration) {
        use std::os::fd::AsRawFd;
        let Some(fd) = &self.0 else {
            std::thread::sleep(timeout);
            return;
        };
        let mut poll = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd, valid for the call.
        let ready = unsafe { libc::poll(&mut poll, 1, timeout.as_millis() as i32) };
        if ready < 0 {
            // Interrupted, or refused: fall back on the sleep, never a spin.
            std::thread::sleep(timeout);
        }
    }
}

/// The packs a stopped fetch was receiving (`objects/pack/tmp_pack_*`)
/// made since it started; nothing older, which is not this fetch's.
fn remove_partial_packs(git_dir: &Path, since: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(git_dir.join("objects/pack")) else {
        return;
    };
    for entry in entries.flatten() {
        let partial = entry.file_name().to_string_lossy().starts_with("tmp_");
        let recent = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|at| at >= since);
        if partial && recent {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The namespace a peer keeps its checkout's branches under while they
/// are compared with its own: `refs/taste/vm/<branch>`.
pub const VM_BRANCH_NAMESPACE: &str = "refs/taste/vm/";

/// The refspecs that bring a checkout's state home to a peer that is the
/// user's own folder: branches into the comparison namespace (the folder
/// has branches of its own), tags into one of their own, and of the IDE's
/// refs only Personal's snapshot, which is what the mirror reads
/// ([`VM_SNAPSHOT_NAMESPACE`]).
///
/// Nothing else comes from the VM, because nothing else is the
/// checkout's: the other environments' snapshots come from their own VMs,
/// and the mirror's baseline is the folder's alone. This fetched
/// `+refs/taste/*` once, which put the checkout's seed-time copies of the
/// folder's own refs over the folder's on every sync, and let the agent in
/// the checkout rewrite any of them with plain git (review, 2026-09-23).
/// Tags land apart and only a tag the folder does not have is made from
/// one (`adopt_tags`): forced into `refs/tags`, the checkout could replace
/// a release tag of the user's.
pub const PRIMARY_SYNC_REFSPECS: [&str; 3] = [
    "+refs/heads/*:refs/taste/vm/*",
    "+refs/tags/*:refs/taste/vm-tags/*",
    "+refs/taste/snapshot/*:refs/taste/vm-snapshot/*",
];

/// The remote every other environment's checkout has for Personal: its
/// branches, as the folder last fetched them (`refs/taste/vm/*`), pushed
/// in by the IDE whenever they move ([`share_personal`]), so a plain `git
/// pull` there takes what was committed in Personal. The checkout reaches
/// nothing to fetch from — no host, no other VM — so the remote is the
/// checkout itself (`url = .`), its fetch mapping the IDE-filled
/// `refs/remotes/personal/*` onto themselves: `git status` counts against
/// Personal before anyone fetches, and `git pull` merges what is there
/// (David, 2026-10-04: "When I commit something to my personal env, I'd
/// like to be able to easily pull it into a secondary/agent env with a
/// simple pull").
pub const PERSONAL_REMOTE: &str = "personal";

/// Where [`share_personal`] puts Personal's branches in a checkout. One
/// destination: a push writes a source ref to one of them only.
pub const PERSONAL_SHARE_REFSPECS: [&str; 1] = ["+refs/taste/vm/*:refs/remotes/personal/*"];

/// The remote an environment's checkout holds the folder's fetched
/// branches under: what the user's remote had when the IDE last fetched
/// it, beside `origin/*` — the folder's own branches, which move only when
/// the user's do (`update_from_main`) — and `personal/*`. Given with
/// Personal's branches ([`share_personal`]), whenever either moves: a fetch
/// is not the folder's branches moving, and an environment rebasing onto
/// `origin/main` was rebasing onto the user's local main, however long ago
/// that was pulled.
pub const UPSTREAM_REMOTE: &str = "upstream";

/// What [`share_personal`] pushes of the folder's remote-tracking branches:
/// its default remote's, as [`UPSTREAM_REMOTE`]'s. `None` when the folder
/// has fetched nothing from it.
pub fn upstream_share_refspec(folder: &taste_git::GitWorkspace) -> Option<String> {
    let remote = folder.default_remote();
    let fetched = folder.refs_under(&format!("refs/remotes/{remote}/")).ok()?;
    (!fetched.is_empty())
        .then(|| format!("+refs/remotes/{remote}/*:refs/remotes/{UPSTREAM_REMOTE}/*"))
}

/// Run in an environment's checkout after [`PERSONAL_SHARE_REFSPECS`] have
/// been pushed: the `personal` remote, the [`UPSTREAM_REMOTE`] — unless the
/// checkout has one of that name pointing elsewhere — and — when the branch checked out
/// has no upstream of its own and Personal has a branch of that name, which
/// is how an environment starts (`EnvironmentRegistry::create_on`) — that
/// branch as its upstream. An upstream the user or the agent set is kept.
pub const PERSONAL_REMOTE_SCRIPT: &str = r#"set -e
git config remote.personal.url .
git config remote.personal.fetch '+refs/remotes/personal/*:refs/remotes/personal/*'
url=$(git config remote.upstream.url || true)
if [ -z "$url" ] || [ "$url" = . ]; then
  git config remote.upstream.url .
  git config remote.upstream.fetch '+refs/remotes/upstream/*:refs/remotes/upstream/*'
fi
branch=$(git symbolic-ref --short -q HEAD) || exit 0
git config "branch.$branch.remote" >/dev/null && exit 0
git rev-parse -q --verify "refs/remotes/personal/$branch" >/dev/null || exit 0
git config "branch.$branch.remote" personal
git config "branch.$branch.merge" "refs/remotes/personal/$branch"
"#;

/// Run in Personal's checkout with the folder's remotes and upstreams as
/// key and value pairs (`GitWorkspace::tracking_config`): the checkout's own
/// are made exactly those — written only when they differ, so most runs
/// change nothing — and any the folder does not have are taken out,
/// whoever set them. Prints `changed` when it wrote.
pub const TRACKING_SCRIPT: &str = r#"set -e
re='^(remote\..+\.(url|fetch)|branch\..+\.(remote|merge|pushremote))$'
pairs() { while [ $# -ge 2 ]; do printf '%s %s\n' "$1" "$2"; shift 2; done; }
apply() { while [ $# -ge 2 ]; do git config --local --add "$1" "$2"; shift 2; done; }
have=$(git config --local --get-regexp "$re" || true)
[ "$(printf '%s\n' "$have" | sed '/^$/d' | sort)" = "$(pairs "$@" | sort)" ] && exit 0
printf '%s\n' "$have" | sed '/^$/d' | cut -d' ' -f1 | sort -u | while read -r key; do
  git config --local --unset-all "$key"
done
apply "$@"
echo changed
"#;

/// Held around every write the IDE makes to a checkout's own
/// `.git/config`, one at a time. The peer's sync shares the tracking under
/// its folder lock and a fetch shares it without, and two at once collided
/// on the checkout's `.git/config.lock` or interleaved their unsets and
/// adds (review, 2026-10-20); the project's author carried in
/// (`supervisor::carry_identity`) met the same lock while an environment
/// came up, and was not carried (2026-11-19).
pub(crate) static CHECKOUT_CONFIG: tracing_mutex::stdsync::Mutex<()> =
    tracing_mutex::stdsync::Mutex::new(());

/// Make Personal's checkout at `path` track what the user's folder tracks:
/// its remotes and its branches' upstreams, as the folder's config has them
/// (`TRACKING_SCRIPT`). The IDE's to set and nobody else's — an upstream
/// set in the checkout is replaced by the folder's at the next share —
/// so `git status` there counts against the same upstream as in the
/// folder (David, 2026-10-20: "I don't even want the agent to be able to
/// set it; I just want it to be correct").
pub fn share_tracking(folder: &Path, files: &Files, path: &Path) -> Result<()> {
    let _sharing = CHECKOUT_CONFIG.lock().unwrap_or_else(|e| e.into_inner());
    let Some(git) = taste_git::GitWorkspace::discover(folder) else {
        return Ok(());
    };
    let mut argv: Vec<String> = vec![
        "sh".into(),
        "-c".into(),
        TRACKING_SCRIPT.into(),
        "share-tracking".into(),
    ];
    for (key, value) in git.tracking_config() {
        argv.push(key);
        argv.push(value);
    }
    let out = files.exec(path, &argv)?;
    if !out.success() {
        bail!(
            "setting the checkout's remotes and upstreams in {}: {}",
            path.display(),
            out.stderr_utf8().trim()
        );
    }
    Ok(())
}

/// Push Personal's branches from the folder (`folder`, the primary's peer)
/// into the checkout at `path` in `vm`, pruning what Personal no longer
/// has, then set its `personal` remote up ([`PERSONAL_REMOTE_SCRIPT`]).
pub fn share_personal(
    folder: &Path,
    vm: &Vm,
    keys: &Keys,
    files: &Files,
    path: &Path,
) -> Result<()> {
    let mut refspecs: Vec<String> = PERSONAL_SHARE_REFSPECS
        .iter()
        .map(|s| s.to_string())
        .collect();
    refspecs.extend(
        taste_git::GitWorkspace::discover(folder).and_then(|git| upstream_share_refspec(&git)),
    );
    push_streaming(folder, keys, vm, path, &["--prune"], &refspecs, &mut |_| {})
        .with_context(|| format!("giving {} Personal's branches", path.display()))?;
    let out = files.exec(
        path,
        &["sh".into(), "-c".into(), PERSONAL_REMOTE_SCRIPT.into()],
    )?;
    if !out.success() {
        bail!(
            "setting up the personal remote in {}: {}",
            path.display(),
            out.stderr_utf8().trim()
        );
    }
    Ok(())
}

/// Where a submodule's repository is handed to Personal's checkout:
/// inside its git directory, so it is no part of the working tree, by the
/// submodule's name ([`submodule_staging`]).
const SUBMODULE_STAGING: &str = "taste/submodules";

/// [`SUBMODULE_STAGING`] in the checkout at `path`: under the git
/// directory its `.git` resolves to, never under `<path>/.git` itself. In a
/// submodule's own checkout — where the submodules nested in it are
/// shared from — `.git` is a file sending git to the parent's
/// `.git/modules/`, and a directory made beneath it was refused ("cannot
/// mkdir … File exists"), so no nested submodule was ever given to
/// Personal (2026-12-13, busybar's lib/mbedtls/framework among four).
/// Without its `..`s, since it is said in the log and kept as the
/// submodule's URL in Personal's config; a submodule's path is never
/// beneath a symbolic link, which git refuses, so the two name one place.
fn submodule_staging(files: &Files, path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for part in checkout_git_dir(files, path)?
        .join(SUBMODULE_STAGING)
        .components()
    {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    Ok(out)
}

/// Run in Personal's checkout for one submodule (name, path, staging,
/// mode, head), once the folder's clone of it has been pushed to the
/// staging repository: cloned from there into its path and absorbed into
/// the checkout's `.git` as `git submodule update` would leave it, then
/// put where the folder's clone is — `branch:<name>` on that branch, else
/// detached at the folder's HEAD — so the two start out agreeing and the
/// mirror carries every change after ([`sync_submodules`]). Nothing over
/// the network, no credential; the URL is the checkout's own
/// (`.git/config`), never `.gitmodules`, which is the project's. A
/// submodule already there is moved only by `meet`, at the two's first
/// meeting ([`share_submodules`]), and only when it holds no work of its
/// own (exit 4 when it does); after that, where it stands is the mirror's
/// to follow. One cloned and never checked out is not there yet. With
/// `check` as the mode, it only asks: 0 when the submodule is there, 1 when
/// it is not — which is how a sync that changes nothing pushes nothing —
/// and 8 when it is there holding less than its history: a partial or a
/// shallow clone, which the project's own tooling makes when it clones a
/// submodule in Personal before the IDE has given it (busybar's `fbt`
/// runs `git submodule update --init --recursive`, with a filter when
/// asked). Such a copy takes no push: git sends it packs thin against
/// objects its history names and it never fetched, and it cannot fetch
/// them from inside the push (2026-12-13: "could not fetch … from
/// promisor remote"). So the other modes complete it first, from the
/// staging repository — every object the folder's clone holds, which
/// came whole from its remote — and only when that leaves nothing its
/// refs, its index, and its history reach missing do they unmark it as
/// partial or shallow. One that still lacks something (a ref of its own
/// the folder has never had) stays as it was, exit 9, and is said. Exit 10 is git
/// failing at a question: nothing is concluded from it. Lazy
/// fetching is off throughout: nothing here reaches for the network.
pub const SUBMODULE_SCRIPT: &str = r#"set -e
name="$1"; path="$2"; staging="$3"; mode="$4"; head="$5"; staged="$6"; committed="$7"
export GIT_NO_LAZY_FETCH=1
promised='^(extensions\.partialclone|remote\..*\.(promisor|partialclonefilter))$'
incomplete() {
  [ "$(git -C "$path" rev-parse --is-shallow-repository)" = true ] && return 0
  git -C "$path" config --local --name-only --get-regexp "$promised" >/dev/null 2>&1
}
complete() {
  gd=$(git -C "$path" rev-parse --absolute-git-dir) || return 1
  git --git-dir="$staging" pack-objects -q --revs --all "$gd/objects/pack/pack" \
    </dev/null >/dev/null || return 1
  [ ! -f "$gd/shallow" ] || mv "$gd/shallow" "$gd/shallow.taste-held"
  if git -C "$path" rev-list --objects --all --indexed-objects --missing=print \
       >"$gd/taste-objects" && ! grep -q '^?' "$gd/taste-objects"; then
    rm -f "$gd/taste-objects" "$gd/shallow.taste-held"
    git -C "$path" config --local --name-only --get-regexp "$promised" | while read -r key; do
      git -C "$path" config --local --unset-all "$key"
    done
    return 0
  fi
  rm -f "$gd/taste-objects"
  [ ! -f "$gd/shallow.taste-held" ] || mv "$gd/shallow.taste-held" "$gd/shallow"
  return 1
}
# Not yet: Personal's own commit does not record the submodule — the
# parent's commit that adds it has not arrived — so nothing is made
# here, and a later pass, once it has, does the work. Cloning first left a
# repository git did not know as a submodule, which no absorb could take
# and every snapshot after failed on (2026-10-09). `staged` is where the
# folder's index points it, and `committed` whether the folder's commit
# records it. Staged and uncommitted, no commit is on its way: the
# folder's index is the only place the pointer is. And where Personal's
# own commit records it already, none is either: Personal's index lost it
# to a removal of Personal's own, which the folder has since undone by
# putting the submodule back (the sync's simulation, seed 1099; a removal
# the folder has NOT undone is held from the share, `held_from_share`).
# Either way Personal's index takes the folder's pointer before the clone
# — once the mirror has brought the folder's .gitmodules, without which
# git cannot name the submodule to absorb it (exit 7: a later pass).
listed=$(git ls-files --stage -- "$path") || exit 10
if ! printf '%s\n' "$listed" | grep -q '^160000 '; then
  [ -n "$staged" ] || exit 6
  if [ -n "$committed" ]; then
    recorded=$(git ls-tree HEAD -- "$path") || exit 10
    printf '%s\n' "$recorded" | grep -q '^160000 ' || exit 6
  fi
  [ "$(git config -f .gitmodules --get "submodule.$name.path" 2>/dev/null)" = "$path" ] || exit 7
  [ "$mode" = check ] && exit 1
  git update-index --add --cacheinfo "160000,$staged,$path"
fi
if [ -e "$path/.git" ]; then
  old=$(git -C "$path" rev-parse -q --verify HEAD) || [ "$?" = 1 ] || exit 10
  if [ -n "$old" ]; then
    if incomplete; then
      [ "$mode" = check ] && exit 8
      complete || exit 9
    fi
    [ "$mode" = meet ] || exit 0
    # A status that failed is not one that found nothing.
    edits=$(git -C "$path" status --porcelain) || exit 10
    [ -z "$edits" ] || exit 4
    # Commits made there before the two met: moved off below, and kept.
    git -C "$path" update-ref "refs/taste/kept/met-$old" "$old"
  else
    # Cloned and never checked out: a share that stopped between the two
    # left one, which counted as there and so stayed empty (2026-10-13).
    # Nothing in it is anyone's work; it is placed as a new one is.
    [ "$mode" = check ] && exit 1
  fi
  git -C "$path" fetch -q "$staging" "+refs/heads/*:refs/remotes/origin/*"
else
  [ "$mode" = check ] && exit 1
  rmdir "$path" 2>/dev/null || true
  git config "submodule.$name.url" "$staging"
  kept="$(git rev-parse --git-dir)/modules/$name"
  if [ -d "$kept" ]; then
    # Taken out before, its history kept where git keeps a removed
    # submodule's (taste_git::submodule_presence): placed again on that,
    # which a clone absorbed over it would refuse. Its directory first:
    # the kept history still names it as its working tree, and git will
    # not run there without it.
    mkdir -p "$path"
    git --git-dir="$kept" fetch -q "$staging" "+refs/heads/*:refs/remotes/origin/*"
    git submodule --quiet update --init --no-fetch -- "$path"
  else
    git clone -q --no-checkout "$staging" "$path"
    git submodule --quiet absorbgitdirs -- "$path"
  fi
fi
case "$head" in
  branch:*) b="${head#branch:}"
    old=$(git -C "$path" rev-parse -q --verify "refs/heads/$b") || [ "$?" = 1 ] || exit 10
    [ -z "$old" ] || git -C "$path" update-ref "refs/taste/kept/met-$old" "$old"
    git -C "$path" checkout -q -B "$b" "origin/$b" ;;
  *) git -C "$path" checkout -q --detach origin/taste-folder-head ;;
esac
"#;

/// A submodule's name as one file name: the staging repository it gets in
/// Personal's `.git` is named for it, and a name is `.gitmodules` text —
/// `ext/amutablectl` by git's own default, which is the submodule's path.
/// Every byte but a letter, a digit, `-`, `_`, or `.` is written `%XX`,
/// so no name holds a separator and two names never share a directory;
/// the plain names this used to insist on come out as they were, so a
/// staging repository already made keeps its name.
fn staging_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Give Personal's checkout the submodules the user has checked out in the
/// folder (David, 2026-10-05: "When I cloned into my folder (to basically
/// manually handle the submodule checkout), it doesn't seem to sync to the
/// VM workspace"). The mirror carries files and leaves a submodule's
/// pointer alone, so its contents never arrived; and nothing in the VM can
/// fetch it, holding none of the user's keys. So each one goes as a
/// repository: the folder's clone pushed, with the workspace's identity,
/// into a staging repository in the checkout's `.git`, and the checkout's
/// own `git submodule update` run against it — which writes the relative
/// paths git uses, so the container and the files service read one
/// submodule. A submodule not checked out in the folder is left alone.
#[allow(clippy::too_many_arguments)]
fn share_submodules(
    git: &taste_git::GitWorkspace,
    peer: &Path,
    vm: &Vm,
    keys: &Keys,
    files: &Files,
    path: &Path,
    say: Say,
    held: &std::collections::BTreeSet<PathBuf>,
    present: &std::collections::HashMap<PathBuf, bool>,
) -> Result<()> {
    let mut failed = Vec::new();
    let submodules = git.read_submodules()?;
    if submodules.is_empty() {
        return Ok(());
    }
    let count = submodules.len();
    let staging_root = submodule_staging(files, path)?;
    for (index, (name, sub)) in submodules.into_iter().enumerate() {
        if held.contains(&sub) {
            continue;
        }
        let of = (index + 1, count);
        let staging = staging_root.join(format!("{}.git", staging_name(&name)));
        // One submodule's failure is its own: the rest still go.
        // There as the check asks, by the pass's look: no check to run.
        let there = present.get(&sub).copied().unwrap_or(false);
        let shared = share_submodule(
            &name, &sub, of, &staging, peer, vm, keys, files, path, say, there,
        );
        if let Err(e) = shared {
            failed.push(format!("{}: {e:#}", sub.display()));
        }
    }
    if !failed.is_empty() {
        bail!("{}", failed.join("; "));
    }
    Ok(())
}

/// Which submodules each side holds, and what that decides
/// (`taste_git::submodule_presence`): the folder's from its disk,
/// Personal's from the snapshot this pass fetched. `None` before Personal
/// has a snapshot.
struct Presence {
    archive: Option<taste_git::submodule_presence::Archive>,
    folder: taste_git::submodule_presence::Seen,
    names: std::collections::BTreeMap<PathBuf, String>,
    checkout: taste_git::submodule_presence::Seen,
    decision: taste_git::submodule_presence::Decision,
}

fn submodule_presence(git: &taste_git::GitWorkspace) -> Result<Option<Presence>> {
    let Some(snapshot) = git.read_ref(&taste_git::snapshot_ref("primary"))? else {
        return Ok(None);
    };
    let tree = taste_git::Oid::parse(
        &git.git()
            .text(&["rev-parse", &format!("{snapshot}^{{tree}}")])
            .context("reading Personal's snapshot")?,
    )?;
    // With no record of what the two agreed on, the folder's own commit says
    // which submodules it had: one its index has no longer, the user took
    // out, before the first pass that would have recorded it (seed 2000625).
    let archive = match git.submodule_archive()? {
        Some(archive) => Some(archive),
        None => {
            let mut taken = git.submodules_taken_out()?;
            let there = git.submodules_in_snapshot(tree, Some(&taken))?;
            taken.retain(|path, _| there.contains_key(path));
            (!taken.is_empty()).then_some(taken)
        }
    };
    let (folder, names) = git.submodules_seen(archive.as_ref())?;
    let checkout = git.submodules_in_snapshot(tree, archive.as_ref())?;
    let decision = taste_git::submodule_presence::decide(archive.as_ref(), &folder, &checkout);
    Ok(Some(Presence {
        archive,
        folder,
        names,
        checkout,
        decision,
    }))
}

/// Take each submodule one side took out out of the other, where the other
/// left it as the two agreed, and record what the two now agree on; say
/// what was left, and why (David, 2026-12-07: "How do we handle removal
/// better?"). A submodule taken out keeps its history where git keeps a
/// removed one's, and one with edits of its own, or at another commit than
/// this pass observed, stays.
fn settle_presence(
    git: &taste_git::GitWorkspace,
    files: &Files,
    path: &Path,
    say: Say,
    sync: &mut PeerSync,
) {
    use taste_git::submodule_presence::{next_archive, Removed, REMOVE_SCRIPT};
    let presence = match submodule_presence(git) {
        Ok(Some(presence)) => presence,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!("reading which submodules each side holds: {e:#}");
            sync.note
                .get_or_insert_with(|| format!("which submodules each side holds: {e:#}"));
            return;
        }
    };
    let name_of = |sub: &Path| -> String {
        presence
            .archive
            .as_ref()
            .and_then(|a| a.get(sub))
            .map(|a| a.name.clone())
            .or_else(|| presence.names.get(sub).cloned())
            .unwrap_or_else(|| sub.display().to_string())
    };
    let mut removed = Vec::new();
    let mut left: Vec<String> = Vec::new();
    for (sub, expect) in &presence.decision.remove_in_folder {
        say(&format!(
            "taking the submodule {} out of this folder, as Personal did",
            sub.display()
        ));
        let why = match git.remove_submodule(sub, &name_of(sub), *expect) {
            Ok(Removed::Done) => {
                removed.push(sub.clone());
                continue;
            }
            Ok(Removed::Edited) => "has edits of its own here".to_string(),
            Ok(Removed::Moved) => "is at another commit here than it was".to_string(),
            Ok(Removed::Kept(why)) => why,
            Err(e) => format!("could not be taken out here: {e:#}"),
        };
        left.push(format!(
            "the submodule {} was taken out in Personal and {why}; it stays here",
            sub.display()
        ));
    }
    for (sub, expect) in &presence.decision.remove_in_checkout {
        say(&format!(
            "taking the submodule {} out of Personal, as this folder did",
            sub.display()
        ));
        let name = name_of(sub);
        let staging = submodule_staging(files, path)
            .map(|root| root.join(format!("{}.git", staging_name(&name))));
        let staging = match staging {
            Ok(staging) => staging,
            Err(e) => {
                left.push(format!(
                    "the submodule {} was taken out in this folder and could not be taken out \
                     there: {e:#}; it stays in Personal",
                    sub.display()
                ));
                continue;
            }
        };
        let out = files.exec(
            path,
            &[
                "sh".into(),
                "-c".into(),
                REMOVE_SCRIPT.into(),
                "taste-submodule-remove".into(),
                name,
                sub.display().to_string(),
                expect.map(|e| e.to_string()).unwrap_or_default(),
                staging.display().to_string(),
            ],
        );
        let why = match out {
            Ok(out) if out.status == 0 => {
                removed.push(sub.clone());
                continue;
            }
            Ok(out) if out.status == 4 => "has edits of its own there".to_string(),
            Ok(out) if out.status == 5 => "is at another commit there than it was".to_string(),
            Ok(out) if out.status == 3 => {
                "keeps its repository inside it, and the place to keep that is taken".to_string()
            }
            Ok(out) => format!("could not be taken out there: {}", out.stderr_utf8().trim()),
            Err(e) => format!("could not be taken out there: {e}"),
        };
        left.push(format!(
            "the submodule {} was taken out in this folder and {why}; it stays in Personal",
            sub.display()
        ));
    }
    for (sub, taken_out) in &presence.decision.conflicts {
        left.push(match taken_out {
            Side::Folder => format!(
                "the submodule {} was taken out here and changed in Personal since the two last \
                 agreed; it stays in Personal until it is taken out there too, or put back here",
                sub.display()
            ),
            Side::Checkout => format!(
                "the submodule {} was taken out in Personal and changed here since the two last \
                 agreed; it stays here until it is taken out here too (git rm {}), or put back \
                 in Personal",
                sub.display(),
                sub.display()
            ),
        });
    }
    let next = next_archive(
        presence.archive.as_ref(),
        &presence.folder,
        &presence.checkout,
        &presence.names,
        &removed,
    );
    if let Err(e) = git.record_submodule_archive(&next) {
        tracing::warn!("recording the submodules both sides hold: {e:#}");
        sync.note
            .get_or_insert_with(|| format!("recording the submodules both sides hold: {e:#}"));
    }
    if !left.is_empty() {
        for line in &left {
            tracing::info!("{line}");
        }
        // First, and beside whatever the pass said already rather than
        // under it: these wait on the user, and a note that stands on every
        // pass — a branch the folder is not on, left ahead — took the one
        // slot and hid them (seed 1043, a submodule kept in Personal for its
        // edits and never said).
        let said = left.join("; ");
        sync.note = Some(match sync.note.take() {
            Some(other) => format!("{said}; {other}"),
            None => said,
        });
    }
}

/// Where the folder's clone of a submodule is, as [`SUBMODULE_SCRIPT`]
/// takes it: `branch:<name>` on a branch, else `detached`. Not
/// `branch_name`, which was libgit2's shorthand and said "HEAD" for a
/// detached HEAD — the way `git submodule update` leaves every submodule —
/// so the script ran `checkout -B HEAD`, which git refuses, after the clone
/// and before anything was checked out (2026-10-13).
fn submodule_head_arg(head: Option<&taste_git::mirror::Head>) -> String {
    match head {
        Some(taste_git::mirror::Head::Branch(branch)) => format!("branch:{branch}"),
        _ => "detached".to_string(),
    }
}

/// Where the folder's index points the submodule at `sub`, and whether
/// its HEAD records a pointer there too. A submodule added with `git
/// submodule add` and not yet committed has its pointer only in the
/// folder's index (David, 2026-12-07: seven added in the folder, and none
/// of them reached Personal, which waited for a commit nobody had made):
/// the mirror carries files, and a pointer is no file. One HEAD records is
/// on its way to Personal in that commit, and the share waits for it as
/// before — unless Personal's commit records it already, which only
/// [`SUBMODULE_SCRIPT`] can see. `None` when the index has no pointer
/// there.
fn index_pointer(peer: &Path, sub: &Path) -> Result<Option<(String, bool)>> {
    let git = taste_git::cli::Git::exactly(peer, None);
    let spec = format!(":(literal){}", sub.display());
    let Some(want) = sub.to_str() else {
        return Ok(None);
    };
    // The entry at `sub` itself, never one beneath it, which a pathspec
    // naming a folder matches too.
    let pointer = |out: Vec<u8>| -> Option<String> {
        let out = String::from_utf8(out).ok()?;
        out.split('\0').find_map(|record| {
            let (meta, path) = record.split_once('\t')?;
            let mut words = meta.split(' ');
            (path == want && words.next()? == "160000").then_some(())?;
            // `ls-files --stage` prints "mode oid stage", `ls-tree`
            // "mode commit oid": the object name is whichever word is hex.
            words
                .find(|w| w.len() >= 40 && w.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(str::to_string)
        })
    };
    let Some(staged) = pointer(git.run(&["ls-files", "--stage", "-z", "--", &spec])?) else {
        return Ok(None);
    };
    // A branch with no commit yet records none.
    let committed = git.ask(&["rev-parse", "--verify", "-q", "HEAD"])?.is_some()
        && pointer(git.run(&["ls-tree", "-z", "HEAD", "--", &spec])?).is_some();
    Ok(Some((staged, committed)))
}

/// [`share_submodules`] for one: `name` and `sub` as `.gitmodules` gives
/// them, the path already checked to lie inside the folder.
#[allow(clippy::too_many_arguments)]
fn share_submodule(
    name: &str,
    sub: &Path,
    (index, count): (usize, usize),
    staging: &Path,
    peer: &Path,
    vm: &Vm,
    keys: &Keys,
    files: &Files,
    path: &Path,
    say: Say,
    there_already: bool,
) -> Result<()> {
    let clone = peer.join(sub);
    if !clone.join(".git").exists() {
        return Ok(());
    }
    let folder_git = taste_git::GitWorkspace::discover(&clone)
        .with_context(|| format!("{} is not a git working tree", clone.display()))?;
    let here = folder_git.standing()?.head;
    let head = submodule_head_arg(here.as_ref());
    let (staged, committed) = index_pointer(peer, sub)?
        .map(|(oid, committed)| (oid, if committed { "1" } else { "" }.to_string()))
        .unwrap_or_default();
    let script = |mode: &str| {
        files.exec(
            path,
            &[
                "sh".into(),
                "-c".into(),
                SUBMODULE_SCRIPT.into(),
                "taste-submodule".into(),
                name.to_string(),
                sub.display().to_string(),
                staging.display().to_string(),
                mode.into(),
                head.clone(),
                staged.clone(),
                committed.clone(),
            ],
        )
    };
    // There already: left as it is, except at the two's first meeting
    // — before the submodule's mirror has recorded anything — when
    // Personal's copy is not where the folder's clone is. One placed
    // before the pair existed was put at the parent's recorded
    // commit, detached, and the mirror would otherwise follow THAT
    // and take the folder's clone off its branch.
    let checked = if there_already {
        0
    } else {
        script("check")?.status
    };
    if checked == 7 {
        // Staged in the folder, and its .gitmodules entry not yet in
        // Personal's: the mirror, later in this pass, brings it.
        say(&format!(
            "the submodule {} waits for Personal to have the folder's .gitmodules",
            sub.display()
        ));
        return Ok(());
    }
    if checked == 6 && staged.is_empty() {
        // Nothing records it on either side: git merges `.gitmodules` and
        // the pointer apart, and one that keeps the entry and drops the
        // pointer leaves the clone untracked. No commit is on its way, so
        // the wait below would be for ever and unsaid (the sync's
        // simulation, seed 1373).
        bail!(
            "this folder's .gitmodules names it and its index does not, so git tracks no such \
             submodule: git add {} records it, and it syncs",
            sub.display()
        );
    }
    if checked == 6 {
        // Not recorded in Personal's commit yet: the next pass, once the
        // parent's commit has arrived.
        say(&format!(
            "the submodule {} waits for Personal to have the commit that adds it",
            sub.display()
        ));
        return Ok(());
    }
    if checked == 10 {
        bail!(
            "Personal's git could not say whether {} is there",
            sub.display()
        );
    }
    // There, and holding less than its history: completed from the
    // folder's clone, whatever else is due ([`SUBMODULE_SCRIPT`]).
    let incomplete = checked == 8;
    let present = checked == 0 || incomplete;
    // Moved, at the two's first meeting — before the submodule's mirror
    // has recorded anything — when Personal's copy is not where the
    // folder's clone is; Personal's HEAD there read only then, where it
    // was read on every pass, two round trips a submodule for nothing.
    let meet = present && {
        let first_meeting = folder_git
            .read_ref(taste_git::mirror::MIRROR_REF)?
            .is_none();
        first_meeting && here.is_some() && {
            let head = checkout_git_dir(files, &path.join(sub))?.join("HEAD");
            let there = files
                .read_to_string(&head)
                .with_context(|| format!("reading where Personal's {} is", sub.display()))?;
            here != taste_git::mirror::Head::parse(&there)
        }
    };
    if present && !incomplete && !meet {
        return Ok(());
    }
    // In the clone's own object format: git refuses a push between
    // repositories of two.
    let format = taste_git::cli::Git::exactly(&clone, None)
        .object_format()
        .with_context(|| format!("reading {}'s object format", clone.display()))?;
    let made = files.exec(
        path,
        &[
            "git".into(),
            "init".into(),
            "-q".into(),
            "--bare".into(),
            format!("--object-format={format}"),
            staging.display().to_string(),
        ],
    )?;
    if !made.success() {
        bail!(
            "making {}: {}",
            staging.display(),
            made.stderr_utf8().trim()
        );
    }
    say(&format!(
        "giving Personal the submodule {} ({index} of {count})",
        sub.display()
    ));
    let refspecs: Vec<String> = [
        "+refs/heads/*:refs/heads/*",
        "+refs/remotes/origin/*:refs/heads/origin/*",
        "+refs/tags/*:refs/tags/*",
        "+HEAD:refs/heads/taste-folder-head",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    // A whole repository can cross here — the first time, every object it
    // has — so git's own progress is what the step says while it goes.
    let mut pace = ProgressPace::default();
    let flags = ["--force", "--progress"];
    push_streaming(&clone, keys, vm, staging, &flags, &refspecs, &mut |p| {
        if pace.due(p) {
            say(&format!(
                "giving Personal the submodule {} ({index} of {count}): {}",
                sub.display(),
                p.words()
            ));
        }
    })
    .with_context(|| format!("pushing the folder's {} to Personal", sub.display()))?;
    if !present {
        // What the two last agreed on was agreed with a copy that is not
        // there: read against the one about to be, each file of the
        // folder's that no commit holds would be one Personal had deleted,
        // and the pass would delete it here (seed 1000126).
        keep_last_snapshot(&folder_git)?;
        folder_git.forget_agreement()?;
        forget_checkout(&clone, &folder_git)?;
    }
    let out = script(if meet { "meet" } else { "update" })?;
    match out.status {
        0 => {}
        4 => tracing::info!(
            "Personal's {} has uncommitted work; it stays where it is",
            sub.display()
        ),
        9 => bail!(
            "Personal's copy of {} is a partial or shallow clone made in the VM, and it holds \
             history this folder's clone does not have, so it cannot be completed from here; \
             it stays as it is, and takes none of this folder's fetched refs",
            sub.display()
        ),
        _ => bail!(
            "checking out {} in Personal: {}",
            sub.display(),
            out.stderr_utf8().trim()
        ),
    }
    if incomplete {
        tracing::info!(
            "Personal's copy of {} was a partial or shallow clone; it holds this folder's \
             objects now",
            sub.display()
        );
        // A push of the folder's fetched refs that the incomplete copy
        // refused is remembered, and not tried again until the refs move
        // ([`share_fetched_refs`]); the copy that refused it is gone,
        // so the next pass tries now.
        if let Ok(mark) = remotes_mark(&clone) {
            let _ = std::fs::remove_file(mark);
        }
    }
    Ok(())
}

/// The ref Personal's detached HEAD is pinned to in the checkout, so a
/// fetch can bring its commit, and where it lands in the folder.
const CHECKOUT_HEAD_PIN: &str = "refs/taste/head";
const VM_HEAD: &str = "refs/taste/vm-head";

/// Where the checkout's snapshots land; only Personal's is taken from here
/// (`adopt_snapshot`). A glob, because a fetch naming one ref fails
/// outright on a checkout that has not been snapshotted yet.
const VM_SNAPSHOT_NAMESPACE: &str = "refs/taste/vm-snapshot/";

/// Where the checkout's tags land in the folder before `adopt_tags`.
const VM_TAG_NAMESPACE: &str = "refs/taste/vm-tags/";

/// Where the folder's branch lands in the checkout while the checkout
/// fast-forwards to it (`push_ahead_into_checkout`); deleted after.
const PEER_STAGING: &str = "refs/taste/peer";

/// The refspecs that seed a checkout in the VM from the user's folder:
/// branches, tags, the IDE's refs (never the peer's own comparison
/// namespace), and the remote-tracking refs the sync flow rebases onto
/// over there.
pub const PRIMARY_SEED_REFSPECS: [&str; 8] = [
    "+refs/heads/*:refs/heads/*",
    "+refs/tags/*:refs/tags/*",
    "+refs/taste/*:refs/taste/*",
    "^refs/taste/vm/*",
    "^refs/taste/vm-tags/*",
    "^refs/taste/vm-snapshot/*",
    "^refs/taste/mirror/*",
    "+refs/remotes/*:refs/remotes/*",
];

/// The peer's remote-tracking refs, for a checkout about to rebase onto
/// one: fetched on this host with the user's keys, then pushed over.
pub const REMOTES_REFSPEC: &str = "+refs/remotes/*:refs/remotes/*";

/// What syncing the primary's peer with its checkout did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerSync {
    pub branch: Option<String>,
    /// The folder's working tree was fast-forwarded to the checkout's
    /// branch.
    pub fast_forwarded: bool,
    /// The folder's branch — the parent's, or a submodule's — was ahead
    /// of the checkout's and was pushed in. That pass's mirror waits for
    /// the commits to settle, so another pass is due.
    pub pushed: bool,
    /// Commits the folder has that the checkout does not, still.
    pub host_ahead: usize,
    /// Commits the checkout has that the folder's working tree does not,
    /// still — because the folder was dirty, or on another branch.
    pub host_behind: usize,
    /// Why the folder was left where it was, when it was.
    pub note: Option<String>,
    /// Damaged objects this pass found and repaired from the other copy
    /// (`crate::repair`), in a sentence.
    pub repaired: Option<String>,
    /// The folder was made the checkout's mirror (`taste_git::mirror`):
    /// its branch, index, and working tree now match the checkout's.
    pub mirrored: bool,
    /// The folder's own changes, written into the checkout this pass: the
    /// checkout has to be snapshotted and synced again for them to come
    /// back as agreement.
    pub sent: usize,
    /// Paths changed on both sides since the last mirror, to different
    /// content: nothing was written, and the user is asked.
    pub conflicts: Vec<PathBuf>,
    /// The checkout's changes written into the folder this pass.
    pub received: usize,
    /// Writes not made, either way, because their side changed the path
    /// after the pass observed it: another pass decides them again.
    pub missed: usize,
    /// The first few of those, for the log.
    pub missed_paths: Vec<PathBuf>,
    /// The folder was switched onto the checkout's branch this pass.
    pub switched: bool,
    /// A `.gitignore` or `.gitattributes` crossed, either way, in any of
    /// the repositories: an ignored file its new line syncs crosses on the
    /// next pass, which is due now rather than at the next change.
    pub rules_moved: bool,
}

/// Bring the user's folder — the primary's peer — up to date with the
/// checkout in the VM, and the checkout up to date with the folder.
///
/// The checkout is the working copy of record; the folder is a peer
/// (docs/ENVIRONMENTS.md → "The topology"). Its branches are fetched into
/// `refs/taste/vm/` and compared: a branch that is not checked out is
/// simply moved to what the checkout has; the checked-out one is
/// **fast-forwarded when the folder is clean** and left alone with a note
/// otherwise (David, 2026-09-20: fast-forward it when clean). A folder
/// whose branch is AHEAD — the user committed here with another tool — is
/// pushed into the checkout, which `receive.denyCurrentBranch=updateInstead`
/// lets land when the checkout's tree is clean. Two sides that both moved
/// are an ordinary divergence: named, and left for the person.
pub fn sync_primary_peer(
    peer: &Path,
    vm: &Vm,
    keys: &Keys,
    files: &Files,
    path: &Path,
    say: Say,
) -> Result<PeerSync> {
    let on_send = |done: usize, total: usize, next: &Path| {
        say(&format!(
            "sending {} to Personal ({done} of {total} done)",
            next.display()
        ))
    };
    sync_primary_peer_with(peer, vm, keys, files, path, None, &on_send, say)
}

/// Told of each of the folder's changes as it is sent to the checkout:
/// how many are done, of how many, and which is next.
pub type OnSend<'a> = &'a dyn Fn(usize, usize, &Path);

/// Told what the sync is doing now, in a few lowercase words — a phase,
/// or git's own progress through a transfer. The startup page shows it as
/// its step's detail and the title bar's sync as its running step, so a
/// pass that takes minutes is never one sentence for all of them (David,
/// 2026-10-09: "Could this show more progress detail?").
pub type Say<'a> = &'a dyn Fn(&str);

/// [`sync_primary_peer`], with `resolve` the user's answer to a conflict:
/// the side to keep, for the paths they were asked about.
///
/// Then the folder is made the checkout's MIRROR (`taste_git::mirror`):
/// HEAD onto the checkout's branch, and its working tree onto the
/// checkout's latest snapshot, both ways — the folder's own changes go to
/// the checkout first, and a path both changed is a conflict, asked about
/// (David, 2026-09-23: "I want Taste to keep my local checkout/working
/// copy updated from the VM data"; "If there isn't a conflict, I want the
/// sync to be two-way").
#[allow(clippy::too_many_arguments)]
pub fn sync_primary_peer_with(
    peer: &Path,
    vm: &Vm,
    keys: &Keys,
    files: &Files,
    path: &Path,
    resolve: Option<&Resolve>,
    on_send: OnSend,
    say: Say,
) -> Result<PeerSync> {
    sync_primary_peer_tracked(peer, vm, keys, files, path, resolve, on_send, say, None)
}

/// [`sync_primary_peer_with`], telling `transfers` how each file it moves
/// is getting on (`crate::transfers`): the file tree's progress rings.
///
/// A pass that fails on a damaged object — one either copy can no longer
/// read — repairs it from the other (`crate::repair`) and goes again, once:
/// the folder and the checkout each hold the whole history, so what one
/// has lost the other almost always has.
#[allow(clippy::too_many_arguments)]
pub fn sync_primary_peer_tracked(
    peer: &Path,
    vm: &Vm,
    keys: &Keys,
    files: &Files,
    path: &Path,
    resolve: Option<&Resolve>,
    on_send: OnSend,
    say: Say,
    transfers: Option<&crate::transfers::Transfers>,
) -> Result<PeerSync> {
    // The folder's win over a Personal back from a clean close, when it is
    // owed and did not land at the bring-up: before anything of Personal's
    // is brought here.
    if let Some(done) = make_the_win_owed(peer, vm, keys, files, path, say)? {
        tracing::info!("{}: {done}", vm.domain);
    }
    match sync_primary_peer_pass(
        peer, vm, keys, files, path, resolve, on_send, say, transfers,
    ) {
        Err(e) if crate::repair::damaged(&format!("{e:#}")) => {
            tracing::warn!("the sync found a damaged object: {e:#}");
            say("repairing a damaged object from the other copy");
            let repair = crate::repair::repair_pair(peer, files, path)
                .context("repairing the damaged objects")?;
            tracing::info!("repair: {repair:?}");
            // Nothing damaged on disk in either copy: what git read was
            // bad and is gone, and the pass is simply tried again.
            let mut sync = sync_primary_peer_pass(
                peer, vm, keys, files, path, resolve, on_send, say, transfers,
            )
            .map_err(|again| {
                if repair.lost.is_empty() {
                    again
                } else {
                    again.context(Lost(repair.words()))
                }
            })?;
            if repair.repaired_any() || !repair.lost.is_empty() {
                sync.repaired = Some(repair.words());
            }
            Ok(sync)
        }
        // Two repositories git carries nothing between: the folder's was
        // made again — in the other object format, or with a history that
        // has nothing of Personal's in it — and is Personal's now
        // (`crate::replaced`). Asked only of a pass that failed.
        Err(e) => {
            let apart = match crate::replaced::apart(peer, files, path) {
                Ok(Some(apart)) => apart,
                Ok(None) => return Err(e),
                Err(asking) => {
                    tracing::debug!("asking the two repositories' formats: {asking:#}");
                    return Err(e);
                }
            };
            if apart.which == crate::replaced::Which::Personal {
                return Err(e.context(crate::replaced::PersonalReplaced::from(&apart)));
            }
            tracing::info!("the sync met a replaced repository: {e:#}");
            let done = crate::replaced::take_the_folders(peer, vm, keys, files, path, &apart, say)?;
            let mut sync = sync_primary_peer_pass(
                peer, vm, keys, files, path, resolve, on_send, say, transfers,
            )?;
            sync.repaired = Some(done);
            // Commits went to Personal: its agent is told its history
            // moved, and another pass finds the two in step.
            sync.pushed = true;
            Ok(sync)
        }
        other => other,
    }
}

/// Objects neither copy could read, said in a sentence: the context a pass
/// that failed after a repair carries, so the failure names them.
#[derive(Debug)]
pub struct Lost(pub String);

impl std::fmt::Display for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Lost {}

/// One pass of [`sync_primary_peer_tracked`].
#[allow(clippy::too_many_arguments)]
fn sync_primary_peer_pass(
    peer: &Path,
    vm: &Vm,
    keys: &Keys,
    files: &Files,
    path: &Path,
    resolve: Option<&Resolve>,
    on_send: OnSend,
    say: Say,
    transfers: Option<&crate::transfers::Transfers>,
) -> Result<PeerSync> {
    use taste_git::mirror::Head;
    // Neither side partway through a rebase, a merge, or the like: such an
    // operation moves HEAD through states it does not end on — a rebase
    // detaches it at its base while it replays — and a pass that followed
    // one recorded the two as agreeing there. When the rebase finished,
    // the folder stayed detached, its branch at the old commit and the
    // rebased files over it as uncommitted work (2026-10-27). The pass
    // stands down; the next, once it is over, finds where it ended.
    let git = taste_git::GitWorkspace::discover(peer)
        .with_context(|| format!("{} is not a git working tree", peer.display()))?;
    let folder_busy = operation_in_progress(|name| git.git_dir().join(name).exists());
    // The checkout observed by this pass, now — not by whatever last took
    // a snapshot of it, seconds or minutes ago: a pass that decided on an
    // older picture took an agent's edit since for no change at all, and
    // sent the folder's over it (docs/SYNC.md → "The design as built").
    // With everything else the pass needs to know of the checkout before
    // it fetches, in one round trip ([`LOOK_SCRIPT`]).
    if folder_busy.is_none() {
        say("looking at Personal's working copy");
    }
    // The two sides' own excludes made one, before either is looked at,
    // so both judge what is ignored alike in this pass.
    let mut aside: Option<String> = None;
    if let Err(e) = share_excludes(git.git_dir(), files, path) {
        tracing::info!("the folder's and Personal's .git/info/exclude not shared: {e:#}");
        aside = Some(format!(
            "this folder's and Personal's .git/info/exclude could not be made one: {e:#}"
        ));
    }
    // A `.gitmodules` that cannot be read — git refuses one partway
    // through a merge — says nothing of which submodules there are, so all
    // that is done about them waits, and the rest of the pass goes on.
    let submodules: Option<Vec<PathBuf>> = match git.read_submodules() {
        Ok(submodules) => Some(submodules.into_iter().map(|(_, sub)| sub).collect()),
        Err(e) => {
            tracing::warn!("this folder's submodules: {e:#}");
            aside = Some(format!("the submodules wait: {e:#}"));
            None
        }
    };
    let submodules_known = submodules.is_some();
    let submodules = submodules.unwrap_or_default();
    let look = look_in_checkout(
        files,
        path,
        git.snapshot_written_over()?,
        folder_busy.is_none(),
        &submodules,
    )?;
    // The folder's win, stopped partway: Personal is neither what it was
    // nor the folder yet, so nothing is read off it until it is finished.
    if look.half_won && folder_busy.is_none() {
        say("finishing the folder's win over Personal");
        let done = give_checkout_the_folder(
            peer,
            vm,
            keys,
            files,
            path,
            &crate::disposable::Seen::default(),
            say,
        )
        .context("finishing making Personal this folder's")?;
        return Ok(PeerSync {
            branch: git.standing()?.shown,
            pushed: true,
            repaired: done,
            ..PeerSync::default()
        });
    }
    // The folder's repository is a new one, with none of the history the
    // two agreed on: it is Personal's now, whole (`crate::replaced`).
    // Failing here is what asks for that. A quiet mark is in the folder's
    // git directory, so one it has says the repository is the same one.
    if look.agreed
        && folder_busy.is_none()
        && quiet_mark(&git).is_none()
        && crate::replaced::made_again(&git, files, path)?
    {
        bail!("{MADE_AGAIN}");
    }
    // Personal on a branch with no commit, having never been at one, and
    // the folder on another: it has nothing to be on a branch of its own
    // with, so it is on the folder's, where the folder's first commit then
    // goes, or the files of two that have none are mirrored. A copy of the
    // folder's branch it was given while it stood elsewhere makes way for
    // that commit to arrive whole: with one there, neither side could move,
    // nor the user without moving every file aside (seed 2000473).
    if let (Some(Head::Branch(there)), true) = (
        &look.head,
        folder_busy.is_none() && look.busy.is_none() && look.head_unborn(),
    ) {
        let standing = git.standing()?;
        let here = match (standing.head, standing.unborn) {
            (Some(Head::Branch(branch)), _) | (None, Some(branch)) => Some(branch),
            _ => None,
        };
        let here = here.filter(|here| here != there);
        let given = here.as_ref().map(|here| look.branch(here)).transpose()?;
        let mine = match &here {
            Some(here) => git.read_ref(&format!("refs/heads/{here}"))?,
            None => None,
        };
        // Whether the folder's branch holds every commit of that copy.
        let ours = match (given.flatten(), mine) {
            (None, _) => true,
            (Some(given), Some(mine)) if given != mine && git.has_object(given.as_str()) => git
                .git()
                .ask(&["merge-base", "--is-ancestor", given.as_str(), mine.as_str()])?
                .is_some(),
            (Some(given), Some(mine)) => given == mine,
            (Some(_), None) => false,
        };
        let moved = match &here {
            Some(here) if ours => put_unborn_on(files, path, here, given.flatten())?,
            _ => false,
        };
        if let (Some(here), true) = (here, moved) {
            say(&format!("putting Personal on {here}, with no commit yet"));
            return Ok(PeerSync {
                branch: git.standing()?.shown,
                pushed: true,
                ..PeerSync::default()
            });
        }
    }
    let busy = look
        .busy
        .map(|op| format!("Personal is partway through {op}"))
        .or_else(|| folder_busy.map(|op| format!("this folder is partway through {op}")));
    if let Some(busy) = busy {
        say(&format!("waiting: {busy}"));
        return Ok(PeerSync {
            branch: git.standing()?.shown,
            note: Some(format!("{busy}; the two are compared once it is over")),
            ..PeerSync::default()
        });
    }
    // What the folder fetched, given to Personal's copy: its remote-tracking
    // refs, the parent's and each submodule's in its own pass, whenever
    // they have moved since they were last given, whatever moved them. A
    // fetch or a push the user made in a terminal moves them too, and
    // Personal's `origin/main` stayed where the checkout was seeded: an
    // agent read `git status -sb` there and told the user main had 40
    // unpushed commits, which had all been pushed (2026-12-14). A pass in
    // which they did not move opens no connection for them.
    if let Err(e) = share_fetched_refs(peer, vm, keys, path, false) {
        tracing::warn!("giving Personal {}'s fetched refs: {e:#}", peer.display());
    }
    // What Personal's HEAD names, from its own file. A detached one was
    // pinned to a ref by the look, so the fetch brings its commit: a commit
    // no branch holds is otherwise one the folder never receives.
    let checkout_head = look.head.clone();
    let detached = matches!(checkout_head, Some(Head::Commit(_)));
    // A fetch that would bring nothing is not made: every ref it would
    // fetch is already where the folder keeps it, which the look's list
    // says without a connection.
    let refspecs = Look::refspecs(detached);
    let refspecs: Vec<&str> = refspecs.iter().map(String::as_str).collect();
    let fetch = look.fetch_needed(&git, detached)?;
    // Both sides as a pass that changed nothing has twice found them: the
    // pass is skipped, but for each submodule's own ([`quiet_print`]).
    // A whole pass ([`full_passes`]) still keeps the marks, so the passes
    // after it skip as they would have.
    let answering = resolve.is_some_and(|r| !r.paths.is_empty());
    let print = if fetch || answering || aside.is_some() {
        None
    } else {
        Some(quiet_print(&git, &look, &submodules)?)
    };
    if let (Some(print), false) = (&print, full_passes_only()) {
        if quiet_mark(&git) == Some((true, print.clone())) {
            say("unchanged on both sides since the last pass");
            let mut sync = PeerSync {
                branch: git.standing()?.shown,
                mirrored: true,
                ..PeerSync::default()
            };
            if let Some(transfers) = transfers {
                transfers.settle_except(&submodules);
            }
            sync_submodules(
                &git, peer, vm, keys, files, path, resolve, on_send, say, transfers, &look.subs,
                &mut sync,
            );
            return Ok(sync);
        }
    }
    if fetch {
        say("fetching Personal's branches and working copy");
        match transfers {
            // Its progress, for the files coming down: git says how far
            // through the pack, and how much has crossed.
            Some(transfers) => {
                // What is coming down, sized in the checkout first: git
                // says how far through its pack it is, never how big the
                // files are.
                transfers.size_down(|rel| files.stat(&path.join(rel)).ok().map(|stat| stat.size));
                let transfers = transfers.clone();
                let progress: FetchProgress = std::sync::Arc::new(move |p: &GitProgress| {
                    if !p.remote && p.phase == "Receiving objects" {
                        transfers.fetching(
                            p.percent,
                            p.bytes.as_deref().and_then(crate::transfers::git_bytes),
                        );
                    }
                });
                fetch_from_guest_reporting(peer, vm, keys, path, &refspecs, progress)?
            }
            None => fetch_from_guest(peer, vm, keys, path, &refspecs)?,
        }
    } else {
        say("comparing the two, with nothing to fetch");
    }
    // A folder whose branch has no commit yet is still on that branch: the
    // name HEAD gives it is the one to follow, or its first commit is taken
    // for a branch checked out elsewhere and only the ref moves.
    let standing = git.standing()?;
    let unborn = standing.unborn;
    let mut sync = PeerSync {
        branch: standing.shown,
        note: aside,
        ..PeerSync::default()
    };
    // The branch the checkout is on, when it is on one.
    let checkout_branch = match &checkout_head {
        Some(Head::Branch(branch)) => Some(branch.clone()),
        _ => None,
    };
    // Whether commits moved between the two this pass, or could not: the
    // mirror waits for a pass where the branches agree.
    let mut commits_unsettled = false;
    // Whether the folder has no uncommitted work, asked only where a
    // branch is to be fast-forwarded without the mirror: a whole status of
    // the folder, which every pass paid for and almost none read
    // (docs/spikes/sync-cost.md).
    let clean = || git.status().map(|s| s.is_empty());
    for (name, oid) in git.refs_under(VM_BRANCH_NAMESPACE)? {
        let branch = &name[VM_BRANCH_NAMESPACE.len()..];
        let local = format!("refs/heads/{branch}");
        let mine = git.read_ref(&local)?;
        // The folder's branch, with no commit yet: its first arrives whole —
        // files, index, and branch together — rather than as a moved ref
        // over a folder that then reads as having deleted every file in it.
        if mine.is_none() && unborn.as_deref() == Some(branch) {
            git.adopt_first_commit(branch, oid)
                .with_context(|| format!("bringing {branch}'s first commit into the folder"))?;
            sync.fast_forwarded = true;
            continue;
        }
        if Some(branch) != sync.branch.as_deref() {
            // Not checked out here: the checkout moves it, but only
            // FORWARD. Forced, as it was, the checkout could reset a branch
            // of the user's holding commits it never had — unpushed work on
            // main, gone to the reflog — and a later push from this folder
            // would publish what the agent wrote under the user's keys
            // (review, 2026-09-23). The environments' published branches
            // are the IDE's own, rewritten on purpose by a forced publish,
            // and keep following the checkout.
            match mine {
                None => git.set_ref(&local, oid)?,
                Some(mine) if mine == oid => {}
                Some(_) => {
                    let (ahead, behind) = git.ahead_behind(&local, &name)?;
                    // Personal's own branch, moved here while the folder
                    // was on another — committed to, or rebased by a tool
                    // that restacks several branches — goes to Personal:
                    // forward always, a rewrite only while Personal's copy
                    // is where the two last agreed.
                    let personal = checkout_branch.as_deref() == Some(branch);
                    let agreed = git.mirror_recorded_tip(branch)?;
                    let rewrite = personal && ahead > 0 && behind > 0 && agreed == Some(oid);
                    if personal && ahead > 0 && (behind == 0 || rewrite) {
                        commits_unsettled = true;
                        say(&format!("sending this folder's {branch} to Personal"));
                        let expected = rewrite.then(|| oid.to_string());
                        match push_ahead_into_checkout(
                            peer,
                            vm,
                            keys,
                            files,
                            path,
                            &Head::Branch(branch.to_string()),
                            Arrival {
                                folder_tree: None,
                                rewrite_from: expected.as_deref(),
                                off: None,
                            },
                        ) {
                            Ok(_) => sync.pushed = true,
                            Err(e) => {
                                sync.note = Some(format!(
                                    "this folder's {branch} would not go to the checkout in the \
                                     VM: {e:#}"
                                ))
                            }
                        }
                    } else if (ahead == 0 && behind > 0) || branch.starts_with("agents/") {
                        git.set_ref(&local, oid)?;
                    } else if git.moved_only_by_ide(&local)? {
                        // Rewritten in Personal — an agent's rebase — and
                        // the folder's copy is the one the IDE last put
                        // there, holding nothing of the user's: it follows,
                        // as a branch checked out here would (2026-10-05).
                        git.set_ref(&local, oid)?;
                    } else if ahead > 0 {
                        // Under anything said of the branch the two are on:
                        // this one stands on every pass, and hid why
                        // Personal would not take the folder's commits.
                        sync.note.get_or_insert_with(|| {
                            format!(
                                "this folder's {branch} has {ahead} commit(s) the checkout in the \
                                 VM does not; it was left as it is"
                            )
                        });
                    }
                }
            }
            continue;
        }
        if mine == Some(oid) {
            continue;
        }
        let (ahead, behind) = git.ahead_behind(&local, &name)?;
        match (ahead, behind) {
            // Behind: the mirror below moves the branch, the index, and the
            // working tree together, when the checkout is on it.
            (0, behind) if behind > 0 && checkout_branch.is_some() => {}
            (0, behind) if behind > 0 => {
                if clean()? {
                    git.fast_forward_branch(&name)
                        .with_context(|| format!("fast-forwarding {branch}"))?;
                    sync.fast_forwarded = true;
                } else {
                    sync.host_behind = behind;
                    sync.note = Some(format!(
                        "this folder has uncommitted changes, so it was not fast-forwarded to \
                         the {behind} commit(s) the checkout in the VM has"
                    ));
                }
            }
            // Ahead, with the folder where the mirror last left it: the
            // checkout moved its branch BACK — an agent's `git reset` —
            // and what the folder holds past it is the checkout's own,
            // which it dropped. The mirror below follows, as it follows a
            // rewrite (the arm after the next). Sent back as the folder's
            // own, the commits undid the reset, or, refused by the
            // checkout, held the mirror off, and the folder kept them for
            // the next push (2026-12-06: a reset that took a document out
            // of an unpushed commit, and the folder still had it).
            (ahead, 0)
                if ahead > 0
                    && checkout_branch.as_deref() == Some(branch)
                    && (git.unmoved_since_mirror(branch)? || git.moved_only_by_ide(&local)?) => {}
            (ahead, 0) if ahead > 0 => {
                commits_unsettled = true;
                say(&format!(
                    "sending this folder's {ahead} new commit(s) on {branch} to Personal"
                ));
                let folder_tree = working_tree_id(peer)?;
                match push_ahead_into_checkout(
                    peer,
                    vm,
                    keys,
                    files,
                    path,
                    &Head::Branch(branch.to_string()),
                    Arrival {
                        folder_tree: folder_tree.as_deref(),
                        rewrite_from: None,
                        off: None,
                    },
                ) {
                    Ok(None) => sync.pushed = true,
                    // Taken, but its uncommitted work did not come along:
                    // said as what happened, not as a refusal.
                    Ok(Some(kept)) => {
                        sync.pushed = true;
                        sync.note = Some(format!(
                            "the checkout in the VM took this folder's {ahead} commit(s); {kept}"
                        ));
                    }
                    Err(e) => {
                        sync.host_ahead = ahead;
                        sync.note = Some(format!(
                            "this folder is {ahead} commit(s) ahead of the checkout in the VM, \
                             which would not take them: {e:#}"
                        ));
                    }
                }
            }
            // Diverged, with the folder where the mirror last left it: the
            // branch was rewritten in the checkout — an agent's rebase —
            // and the folder has made nothing of its own since, so the
            // mirror below moves it to the rewrite as it would to a
            // fast-forward (David, 2026-10-02: a finished rebase in the VM
            // sat as "diverged: 9 commit(s) here, 8282 there" while the
            // folder had not moved). The old tip stays in the reflog.
            _ if checkout_branch.is_some()
                && (git.unmoved_since_mirror(branch)? || git.moved_only_by_ide(&local)?) => {}
            // Diverged the other way: the folder rewrote the branch and the
            // checkout has not moved since the two last agreed, so the
            // rewrite goes there — the same rule, from this side.
            (ahead, _)
                if checkout_branch.as_deref() == Some(branch)
                    && git.mirror_recorded_tip(branch)? == Some(oid) =>
            {
                commits_unsettled = true;
                say(&format!(
                    "sending this folder's rewritten {branch} to Personal"
                ));
                let folder_tree = working_tree_id(peer)?;
                match push_ahead_into_checkout(
                    peer,
                    vm,
                    keys,
                    files,
                    path,
                    &Head::Branch(branch.to_string()),
                    Arrival {
                        folder_tree: folder_tree.as_deref(),
                        rewrite_from: Some(&oid.to_string()),
                        off: None,
                    },
                ) {
                    Ok(None) => sync.pushed = true,
                    Ok(Some(kept)) => {
                        sync.pushed = true;
                        sync.note = Some(format!(
                            "the checkout in the VM took this folder's rewritten {branch}; {kept}"
                        ));
                    }
                    Err(e) => {
                        sync.host_ahead = ahead;
                        sync.note = Some(format!(
                            "this folder rewrote {branch}, and the checkout in the VM would not \
                             take it: {e:#}"
                        ));
                    }
                }
            }
            // No history in common: git merges no two such, so there is
            // nothing for the user to settle, and the folder's is kept
            // (`crate::replaced`, which failing here asks for).
            _ if git.git().ask(&["merge-base", &local, &name])?.is_none()
                && crate::replaced::made_again(&git, files, path)? =>
            {
                bail!("{MADE_AGAIN}")
            }
            (ahead, behind) => {
                commits_unsettled = true;
                sync.host_ahead = ahead;
                sync.host_behind = behind;
                sync.note = Some(format!(
                    "this folder and the checkout in the VM have diverged on {branch}: {ahead} \
                     commit(s) here, {behind} there"
                ));
            }
        }
    }
    // Personal's branch with no commit yet, and the folder's with some:
    // the folder's first commits go there, as any commits the folder is
    // ahead by do. The loop above walks only the branches Personal has,
    // so it never saw this one, and the folder's commits sat here.
    if let Some(branch) = checkout_branch.as_deref() {
        let local = format!("refs/heads/{branch}");
        let fetched = git.read_ref(&format!("{VM_BRANCH_NAMESPACE}{branch}"))?;
        if fetched.is_none() && git.read_ref(&local)?.is_some() {
            commits_unsettled = true;
            say(&format!(
                "sending this folder's {branch} to Personal, where it has no commit yet"
            ));
            let folder_tree = working_tree_id(peer)?;
            match push_ahead_into_checkout(
                peer,
                vm,
                keys,
                files,
                path,
                &Head::Branch(branch.to_string()),
                Arrival {
                    folder_tree: folder_tree.as_deref(),
                    rewrite_from: None,
                    off: None,
                },
            ) {
                Ok(_) => sync.pushed = true,
                Err(e) => {
                    sync.note = Some(format!(
                        "this folder's {branch} would not go to Personal, where it has no commit \
                         yet: {e:#}"
                    ))
                }
            }
        }
    }
    // The branch each side is on, by the same rule as everything else:
    // compared with the branch the two last agreed on, the side that moved
    // is followed by the other. Personal switching is followed by the
    // mirror below; the folder switching — `git switch`, or a tool that
    // rebases a stack and leaves HEAD on its top — is followed here, by
    // Personal (David, 2026-10-02: "If I do something on one side, do it
    // on the other. The only exception is a conflict"). Both having moved
    // is that conflict, and is said rather than settled.
    //
    // Personal detached at a commit the folder's own HEAD holds is behind it,
    // as a branch would be: the user merged it, as they were told to, and
    // the two were still "both moved", for good (the sync's simulation, seed
    // 2000007). On a branch, it is where an agent chose to be.
    let holds = |one: &Head, other: &Head| {
        let Head::Commit(other) = other else {
            return Ok(false);
        };
        git.git()
            .ask(&[
                "merge-base",
                "--is-ancestor",
                other.as_str(),
                &one.commitish(),
            ])
            .map(|yes| yes.is_some())
    };
    let follow = match (git.standing()?.head, checkout_head) {
        (Some(here), Some(there)) if here != there => {
            let agreed = git.mirror_recorded_head()?;
            if agreed.as_ref() == Some(&here) {
                Some(there)
            } else if agreed.as_ref() == Some(&there) || holds(&here, &there)? {
                say(&format!("moving Personal to {}", here.describe()));
                let from = match &there {
                    Head::Commit(oid) => Some(*oid),
                    Head::Branch(branch) => {
                        git.read_ref(&format!("{VM_BRANCH_NAMESPACE}{branch}"))?
                    }
                };
                let folder_tree = working_tree_id(peer)?;
                let moved = push_ahead_into_checkout(
                    peer,
                    vm,
                    keys,
                    files,
                    path,
                    &here,
                    Arrival {
                        folder_tree: folder_tree.as_deref(),
                        rewrite_from: None,
                        off: Some(&there),
                    },
                )
                .and_then(|kept| git.record_followed(&here, from).map(|()| kept));
                match moved {
                    Ok(kept) => {
                        commits_unsettled = true;
                        sync.pushed = true;
                        if let Some(kept) = kept {
                            sync.note = Some(format!(
                                "Personal followed this folder to {}; {kept}",
                                here.describe()
                            ));
                        }
                        Some(here)
                    }
                    Err(e) => {
                        sync.note = Some(format!(
                            "this folder moved to {}, and Personal could not follow from {}: \
                             {e:#}",
                            here.describe(),
                            there.describe()
                        ));
                        None
                    }
                }
            } else if let Some(agreed) = agreed {
                sync.note = Some(format!(
                    "this folder moved to {} and Personal to {} since they last agreed on {}; \
                     move either to where the other is",
                    here.describe(),
                    there.describe(),
                    agreed.describe()
                ));
                None
            } else {
                Some(there)
            }
        }
        (_, there) => there,
    };
    adopt_tags(&git)?;
    adopt_snapshot(&git)?;
    // Submodules the user checked out in the folder reach Personal's
    // checkout as repositories; a failure is said, and the sync goes on.
    // Not one Personal took out, or one taken out on one side and changed
    // on the other: the folder's clone would put it back
    // (`taste_git::submodule_presence`).
    // Not knowing which, none is given: read as "none is held", a failure
    // here would put back what Personal took out.
    let shared = match submodule_presence(&git) {
        _ if !submodules_known => Ok(()),
        Ok(presence) => {
            let held = presence
                .map(|p| p.decision.held_from_share())
                .unwrap_or_default();
            share_submodules(&git, peer, vm, keys, files, path, say, &held, &look.subs)
        }
        Err(e) => Err(e.context("reading which submodules each side holds")),
    };
    if let Err(e) = shared {
        tracing::warn!("submodules not given to Personal: {e:#}");
        sync.note
            .get_or_insert_with(|| format!("submodules not given to Personal: {e:#}"));
    }
    if let (Some(head), false) = (follow, commits_unsettled) {
        // The folder the user opened, and nothing wider: a folder inside
        // another repository (a dotfiles repository in the home directory)
        // discovers THAT one, and the mirror would write the checkout's
        // tree over its whole working tree (review, 2026-09-23).
        let same = git.workdir().canonicalize().ok() == peer.canonicalize().ok();
        if !same {
            sync.note = Some(format!(
                "{} is inside the repository at {}; the folder is not mirrored",
                peer.display(),
                git.workdir().display()
            ));
        } else {
            say("bringing Personal's working copy into this folder");
            mirror_into_folder(
                &git, &head, files, path, resolve, on_send, transfers, &mut sync,
            )?;
            // A submodule taken out on one side, out of the other: only
            // after a pass that mirrored, so both sides stand on one
            // commit and Personal's snapshot is the current one.
            if sync.mirrored && submodules_known {
                settle_presence(&git, files, path, say, &mut sync);
            }
        }
    }
    // What this pass came to, for the next one's skip: settled — nothing
    // moved, written, or said, and the mirror done — on a folder that did
    // not change while it ran.
    let settled = !commits_unsettled
        && sync
            == PeerSync {
                branch: sync.branch.clone(),
                mirrored: true,
                ..PeerSync::default()
            };
    let still = match (&print, settled) {
        (Some(print), true) => (quiet_print(&git, &look, &submodules)? == *print).then_some(print),
        _ => None,
    };
    set_quiet_mark(&git, still.map(String::as_str));
    // The two have agreed, and the folder's side of that is in its archive:
    // said in Personal's git directory too, so a folder whose repository is
    // made again, archive and all, is known for one.
    if sync.mirrored && !look.agreed {
        if let Err(e) = mark_agreed(files, path) {
            tracing::info!("marking that Personal has synced: {e:#}");
        }
    }
    // Then each submodule, as a pair of its own, after the parent — in
    // every pass, whatever the parent's commits did in it. Waiting for a
    // pass where the parent had settled left a parent commit that records
    // a new submodule commit in Personal with the submodule not yet given
    // it, warned about as missing until something else set off another
    // pass (2026-10-06: "I shouldn't see this error while the env
    // builds"). This repository's own files are done with first, so the
    // tree stops marking them while its submodules' passes run.
    if let Some(transfers) = transfers {
        transfers.settle_except(&submodules);
    }
    sync_submodules(
        &git, peer, vm, keys, files, path, resolve, on_send, say, transfers, &look.subs, &mut sync,
    );
    Ok(sync)
}

/// Each submodule checked out on both sides, synced as the parent is —
/// snapshotted in the checkout, fetched, and mirrored both ways, its own
/// submodules within it — so a change inside one reaches the folder as
/// surely as a change in the parent does, and the other way (David,
/// 2026-10-05: "A submodule should sync its contents to my local machine
/// just as much as any change in the base git project"). What each one
/// came to is folded into `sync`, its paths under the submodule's; a
/// failure is said and the next submodule goes on.
#[allow(clippy::too_many_arguments)]
fn sync_submodules(
    git: &taste_git::GitWorkspace,
    peer: &Path,
    vm: &Vm,
    keys: &Keys,
    files: &Files,
    path: &Path,
    resolve: Option<&Resolve>,
    on_send: OnSend,
    say: Say,
    transfers: Option<&crate::transfers::Transfers>,
    present: &std::collections::HashMap<PathBuf, bool>,
    sync: &mut PeerSync,
) {
    // Which one of how many, said with each: the startup page draws the
    // pass's progress and its time left from it (`crate::catch_up`).
    let submodules = match git.read_submodules() {
        Ok(submodules) => submodules,
        Err(e) => {
            sync.note
                .get_or_insert_with(|| format!("the submodules wait: {e:#}"));
            return;
        }
    };
    let total = submodules.len();
    for (index, (_, sub)) in submodules.into_iter().enumerate() {
        let clone = peer.join(&sub);
        let there = path.join(&sub);
        // A focused pass (`focusing`) goes only where it was asked to.
        if out_of_focus(&clone) {
            continue;
        }
        // In Personal by the pass's look, or — one it did not see, which
        // this pass may have placed — by asking.
        if !clone.join(".git").exists() {
            continue;
        }
        if !present.contains_key(&sub) {
            match files.there(&there.join(".git")) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    sync.note.get_or_insert_with(|| {
                        format!("the submodule {} did not sync: {e}", sub.display())
                    });
                    continue;
                }
            }
        }
        let prefixed = |done: usize, of: usize, p: &Path| on_send(done, of, &sub.join(p));
        let within = |line: &str| say(&format!("{}: {line}", sub.display()));
        say(&format!(
            "syncing the submodule {} ({} of {total})",
            sub.display(),
            index + 1
        ));
        // The answer's paths inside this submodule, as its own pair names
        // them.
        let inner_resolve = resolve.map(|r| Resolve {
            keep: r.keep,
            paths: r
                .paths
                .iter()
                .filter_map(|p| p.strip_prefix(&sub).ok().map(Path::to_path_buf))
                .collect(),
        });
        // Its files' rings, under the submodule's path as the tree names
        // them, and its own fetch's progress on its own files.
        let scoped = transfers.map(|transfers| transfers.within(&sub));
        let inner = sync_primary_peer_tracked(
            &clone,
            vm,
            keys,
            files,
            &there,
            inner_resolve.as_ref(),
            &prefixed,
            &within,
            scoped.as_ref(),
        );
        // Its files, its own submodules' among them, are done with as its
        // pass ends, whatever it came to.
        if let Some(scoped) = &scoped {
            scoped.settle();
        }
        match inner {
            Ok(inner) => {
                sync.sent += inner.sent;
                sync.received += inner.received;
                sync.missed += inner.missed;
                sync.missed_paths
                    .extend(inner.missed_paths.into_iter().map(|p| sub.join(p)));
                // A push skips that pass's mirror, so it asks for another
                // pass, which the parent's account carries: left out, a
                // submodule's working copy waited for something else to set
                // one off (the sync's simulation, 2026-10-12).
                sync.pushed |= inner.pushed;
                sync.rules_moved |= inner.rules_moved;
                sync.conflicts
                    .extend(inner.conflicts.into_iter().map(|p| sub.join(p)));
                if let Some(note) = inner.note {
                    sync.note.get_or_insert_with(|| {
                        format!("in the submodule {}: {note}", sub.display())
                    });
                }
            }
            Err(e) => {
                tracing::warn!("syncing the submodule {}: {e:#}", sub.display());
                sync.note.get_or_insert_with(|| {
                    format!("the submodule {} did not sync: {e:#}", sub.display())
                });
            }
        }
    }
}

/// The git directory of the checkout at `path`: its `.git`, or where a
/// `.git` file sends it — which is how a submodule's is kept, inside the
/// parent's `.git/modules/`.
/// What git leaves in a repository's git directory while an operation
/// that moves HEAD through states it does not end on is under way, with
/// the operation's name.
const IN_PROGRESS: [(&str, &str); 7] = [
    ("rebase-merge", "a rebase"),
    ("rebase-apply", "a rebase"),
    ("MERGE_HEAD", "a merge"),
    ("CHERRY_PICK_HEAD", "a cherry-pick"),
    ("REVERT_HEAD", "a revert"),
    ("sequencer", "a cherry-pick or a revert"),
    ("BISECT_LOG", "a bisect"),
];

/// The operation a repository is partway through, by what `exists` says of
/// the names in its git directory, or `None`.
fn operation_in_progress(exists: impl Fn(&str) -> bool) -> Option<&'static str> {
    IN_PROGRESS
        .iter()
        .find(|(name, _)| exists(name))
        .map(|(_, op)| *op)
}

pub(crate) fn checkout_git_dir(files: &Files, path: &Path) -> Result<PathBuf> {
    use std::io::ErrorKind;
    let dot_git = path.join(".git");
    match files.read_to_string(&dot_git) {
        Ok(text) => Ok(match text.trim().strip_prefix("gitdir: ") {
            Some(dir) => without_dots(&path.join(dir)),
            None => dot_git,
        }),
        // The repository itself. None there is an error like any other: an
        // agent takes a submodule out in the middle of a pass, and what was
        // then written under a `.git` taken to be a directory made one, a
        // repository of nothing that failed every snapshot after (the
        // sync's simulation, seed 1287).
        Err(e) if e.kind() == ErrorKind::IsADirectory => Ok(dot_git),
        Err(e) => Err(e).with_context(|| format!("reading {}", dot_git.display())),
    }
}

/// `path` with each `..` taken out along with the name before it. A
/// submodule's git directory is named from its working copy
/// (`tpl/../.git/modules/tpl`), and a write there makes the directories on
/// its way: `tpl` again, which an agent had just taken out, and the
/// submodule's files then landed in it as the project's own (seed 2001536).
fn without_dots(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

/// The directory `rel` in a git directory in the VM, made from within it,
/// so that one an agent has just removed is never made again by it.
fn make_in_git_dir(files: &Files, git_dir: &Path, rel: &str) -> Result<()> {
    let made = files.exec(git_dir, &["mkdir".into(), "-p".into(), rel.into()])?;
    if !made.success() {
        bail!(
            "making {}: {}",
            git_dir.join(rel).display(),
            made.stderr_utf8().trim()
        );
    }
    Ok(())
}

/// A file of the folder's own, none when there is none: any other failure
/// to read one is a failure, not an empty file.
fn read_or_absent(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Where the folder's repository keeps the last `.git/info/exclude` the
/// two sides agreed on ([`share_excludes`]).
const EXCLUDES_AGREED: &str = "taste-exclude-agreed";

/// `.git/info/exclude`, carried both ways. Each side's git directory has
/// its own, which nothing else carries, and what one side ignores and the
/// other does not is a file the second sends every pass and the first
/// refuses every pass: an agent put `/*.apk` in Personal's, and a 587 MB
/// APK the folder had went over and was refused for hours, the startup
/// page saying the two were in step (David, 2026-12-19: carry it both
/// ways). Merged by line against the copy they last agreed on, kept in the
/// folder's git directory: a line either side added is in both, a line
/// either side took out is in neither; before any agreed copy, the union.
fn share_excludes(folder_git_dir: &Path, files: &Files, path: &Path) -> Result<()> {
    let folder_file = folder_git_dir.join("info/exclude");
    let agreed_file = folder_git_dir.join(EXCLUDES_AGREED);
    let checkout_git = checkout_git_dir(files, path)?;
    let checkout_file = checkout_git.join("info/exclude");
    let folder = read_or_absent(&folder_file)?.unwrap_or_default();
    let checkout = match files.read(&checkout_file) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).context("reading Personal's .git/info/exclude"),
    };
    let agreed = read_or_absent(&agreed_file)?;
    let merged = merge_excludes(agreed.as_deref(), &folder, &checkout);
    if merged != folder {
        // Never the git directory with it: a submodule the user takes out
        // in the middle of a pass takes that along, and one made again to
        // hold this file is a repository of nothing.
        match std::fs::create_dir(folder_git_dir.join("info")) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(e).context("making the folder's .git/info")
            }
            _ => {}
        }
        let staged = folder_git_dir.join("info/exclude.taste-new");
        std::fs::write(&staged, &merged)?;
        std::fs::rename(&staged, &folder_file).context("writing the folder's .git/info/exclude")?;
    }
    if merged != checkout {
        make_in_git_dir(files, &checkout_git, "info")?;
        files
            .write(&checkout_file, merged.as_bytes())
            .context("writing Personal's .git/info/exclude")?;
    }
    if agreed.as_deref() != Some(merged.as_str()) {
        std::fs::write(&agreed_file, &merged)?;
    }
    Ok(())
}

/// Two excludes made one against what they last agreed on
/// ([`share_excludes`]): the folder's lines in their order, less any
/// either side took out since, then the checkout's that are new.
fn merge_excludes(agreed: Option<&str>, folder: &str, checkout: &str) -> String {
    if folder == checkout {
        return folder.to_string();
    }
    let has = |text: &str, line: &str| text.lines().any(|l| l == line);
    let removed: std::collections::HashSet<&str> = agreed
        .map(|agreed| {
            agreed
                .lines()
                .filter(|line| !line.trim().is_empty())
                .filter(|line| !has(folder, line) || !has(checkout, line))
                .collect()
        })
        .unwrap_or_default();
    let mut out: Vec<&str> = folder.lines().filter(|l| !removed.contains(l)).collect();
    for line in checkout.lines() {
        if !removed.contains(line) && !line.trim().is_empty() && !out.contains(&line) {
            out.push(line);
        }
    }
    let mut merged = out.join("\n");
    if !merged.is_empty() {
        merged.push('\n');
    }
    merged
}

/// Where [`share_fetched_refs`] remembers what it last pushed from the
/// folder's repository at `clone`, and whether that went: in its own git
/// directory.
fn remotes_mark(clone: &Path) -> Result<PathBuf> {
    let git = taste_git::cli::Git::exactly(clone, None);
    Ok(PathBuf::from(git.text(&["rev-parse", "--absolute-git-dir"])?).join("taste/remotes-shared"))
}

/// The remote-tracking refs of one of the folder's repositories, the
/// parent or a submodule's clone at `clone` — what a fetch there brought —
/// pushed into Personal's copy at `there` ([`REMOTES_REFSPEC`]); nothing
/// in the VM can fetch, holding none of the user's keys (David,
/// 2026-10-05: "I did a git fetch for the submodule, but the refs aren't
/// available to the container"). Pushed only when they have changed since
/// the last push, which a mark in the repository's own git directory
/// remembers, so a sync that moves no ref opens no connection for it;
/// `always` pushes them whatever the mark says, for a caller about to read
/// them over there (the IDE's own Fetch and Pull), and keeps the mark.
///
/// A push that failed is remembered by the same mark, against the same
/// refs, and not tried again until they change: into a copy of Personal's
/// that is a partial clone, git sends no object the copy says it can
/// reach, the copy finds it lacks them and cannot fetch them from inside
/// the push's quarantine, and four nested submodules' pushes were packed,
/// sent, and refused on every pass, minutes of each (2026-12-13,
/// docs/spikes/sync-cost.md). Said once, with git's reason, when it fails.
pub(crate) fn share_fetched_refs(
    clone: &Path,
    vm: &Vm,
    keys: &Keys,
    there: &Path,
    always: bool,
) -> Result<()> {
    use std::hash::{Hash, Hasher};
    let git = taste_git::cli::Git::exactly(clone, None);
    let refs = git.text(&[
        "for-each-ref",
        "--format=%(objectname) %(refname)",
        "refs/remotes",
    ])?;
    if refs.is_empty() {
        return Ok(());
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (refs.as_str(), there).hash(&mut hasher);
    let print = format!("{:016x}", hasher.finish());
    let failed = format!("failed {print}");
    let mark = remotes_mark(clone)?;
    match std::fs::read_to_string(&mark).ok() {
        _ if always => {}
        Some(last) if last == print => return Ok(()),
        Some(last) if last == failed => {
            tracing::debug!(
                "{}'s fetched refs went nowhere last time and have not moved since",
                clone.display()
            );
            return Ok(());
        }
        _ => {}
    }
    let pushed = push_to_guest(clone, vm, keys, there, &[REMOTES_REFSPEC]);
    if let Some(dir) = mark.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Only a refusal is remembered as one: a connection that dropped was
    // too, and Personal's fetched refs then stayed where they were until
    // the next fetch moved them.
    let refused = |e: &anyhow::Error| {
        let said = format!("{e:#}");
        ["promisor", "quarantine", "missing necessary objects"]
            .iter()
            .any(|word| said.contains(word))
    };
    match &pushed {
        Ok(()) => drop(std::fs::write(&mark, &print)),
        Err(e) if refused(e) || format!("{e:#}").contains("rejected") => {
            drop(std::fs::write(&mark, &failed))
        }
        Err(_) => {}
    }
    pushed.map_err(|e| {
        if refused(&e) {
            e.context(
                "Personal's copy looks like a partial clone, which takes no ref whose history \
                 it says it has without the objects it lacks; tried again when these refs move",
            )
        } else {
            e.context("tried again when these refs move")
        }
    })
}

/// [`share_fetched_refs`] for every submodule checked out on both
/// sides — what the IDE's own Fetch does after fetching the parent.
pub fn share_submodules_remotes(peer: &Path, vm: &Vm, keys: &Keys, files: &Files, path: &Path) {
    let Some(git) = taste_git::GitWorkspace::discover(peer) else {
        return;
    };
    for (_, sub) in git.submodules() {
        let clone = peer.join(&sub);
        let there = path.join(&sub);
        let placed = clone.join(".git").exists()
            && files.there(&there.join(".git")).unwrap_or_else(|e| {
                tracing::warn!("looking for Personal's {}: {e}", sub.display());
                false
            });
        if !placed {
            continue;
        }
        if let Err(e) = share_fetched_refs(&clone, vm, keys, &there, false) {
            tracing::warn!(
                "giving Personal the submodule {}'s fetched refs: {e:#}",
                sub.display()
            );
        }
    }
}

/// Personal's snapshot of the working copy at `path`, taken there.
#[cfg(test)]
fn snapshot_in_checkout(files: &Files, path: &Path) -> Result<()> {
    snapshot_in_checkout_avoiding(files, path, None)
}

/// [`snapshot_in_checkout`], never `avoid`
/// ([`taste_git::snapshot::script_avoiding`]).
#[cfg(test)]
fn snapshot_in_checkout_avoiding(
    files: &Files,
    path: &Path,
    avoid: Option<taste_git::Oid>,
) -> Result<()> {
    let script = taste_git::snapshot::script_avoiding(&taste_git::snapshot_ref("primary"), avoid)?;
    let out = files.exec(path, &["sh".into(), "-c".into(), script])?;
    if !out.success() {
        bail!(
            "snapshotting {}: {}",
            path.display(),
            out.stderr_utf8().trim()
        );
    }
    Ok(())
}

/// `drop_stale_locks GITDIR`: the locks a git stopped with the machine left.
macro_rules! stale_locks_fn {
    () => {
        r#"# A lock older than this machine's last start has no git behind it, and
# every git after would refuse for it, for good.
drop_stale_locks() {
  while read -r word booted; do [ "$word" != btime ] || break; done </proc/stat
  find "$1" -maxdepth 1 -name '*.lock' ! -newermt "@$booted" -exec rm -f {} +
  find "$1/refs" -name '*.lock' ! -newermt "@$booted" -exec rm -f {} +
}
"#
    };
}

/// What the sync's scripts in the checkout share: how Personal's own
/// uncommitted changes are set aside and put back.
macro_rules! set_aside_fns {
    () => {
        r#"# The object a name names, or `none`. Git's "there is none" is exit 1; any
# other failure is one, and never "none" (docs/SYNC.md, "A question that
# fails is not an answer").
named() { git rev-parse -q --verify "$1" || { [ "$?" = 1 ] && echo none; }; }
# Written before Personal's changes are stashed and removed once they are
# back in the files: what refs/stash was, and who is at it. A script
# stopped between the two left them in the stash, reverted in the files,
# and the folder's then reverted to match; the next look finds this, and
# puts them back first ([`LOOK_SCRIPT`]).
aside="$(git rev-parse --git-dir)/taste-set-aside"
# Whether the script that wrote the mark $1, its pid the last word there,
# is running yet: $2 is the name it is run by.
still_at() {
  by=$(sed 's/.* //' "$1") || return 1
  [ -n "$by" ] && [ -r "/proc/$by/cmdline" ] && tr '\0' ' ' <"/proc/$by/cmdline" | grep -q "$2"
}
# The submodules staged here and in no commit, against the tree $1: noted
# before the index is set to another commit's, and put back over it. A
# file's bytes stay in the files whatever the index says; a pointer is
# nowhere else, and dropped, the clone stood as a repository nothing
# recorded, which neither side then gave the other (seed 1001350).
keep_staged() {
  git diff-index --cached --raw -z --no-abbrev --no-renames --diff-filter=A "$1" >"$aside.added"
  : >"$aside.adding"
  while IFS= read -r -d '' meta && IFS= read -r -d '' p; do
    case "$meta" in ":000000 160000 "*) ;; *) continue ;; esac
    oid=${meta#:* * * }
    printf '%s\0%s\0' "${oid%% *}" "$p" >>"$aside.adding"
  done <"$aside.added"
  rm -f "$aside.added"
  [ -s "$aside.adding" ] || { rm -f "$aside.adding"; return 0; }
  echo "by $$" >"$aside.linking"
  mv "$aside.adding" "$aside.links"
}
restage() {
  [ -e "$aside.links" ] || return 0
  while IFS= read -r -d '' oid && IFS= read -r -d '' p; do
    [ -e "$p/.git" ] || continue
    have=$(git --literal-pathspecs ls-files -- "$p") || return 1
    [ -n "$have" ] || git update-index --add --cacheinfo "160000,$oid,$p" || return 1
  done <"$aside.links"
  rm -f "$aside.links" "$aside.linking"
}
# A file removed, and the directories that removing it emptied: git sees
# no empty directory, so a snapshot does not either, and one left behind
# stood where the folder's file of that name was to go (the sync's
# simulation, 2026-10-12).
remove() {
  # A directory is a submodule's, or holds files git was not asked about:
  # its files are not this script's to delete.
  if [ -d "$1" ] && [ ! -L "$1" ]; then rmdir -- "$1" 2>/dev/null || true
  else rm -f -- "$1"; fi
  d=$(dirname -- "$1")
  [ "$d" = . ] || rmdir -p --ignore-fail-on-non-empty -- "$d" 2>/dev/null || true
}
# The object a file or a link is, as it stands; `none` for a directory, and
# for nothing.
bytes_at() {
  if [ -L "$1" ]; then readlink -n -- "$1" | git hash-object --stdin
  elif [ -f "$1" ]; then git hash-object --no-filters -- "$1"
  else echo none; fi
}
# A path a stash could not settle, back to its commit. Asked of the tree,
# never of the object: the commit a submodule's entry names is not in this
# repository, so "does HEAD have it" read as no, the submodule's directory
# was removed, and that failing ended the script with the branch moved and
# the rest of the stash's conflicts left in the files (2026-12-24). One
# path git will not put back, said on stderr, does not keep the next; and
# a git that could not say is not one that said "HEAD has none". With
# `gone`, only a path HEAD has none of, and with `there`, only one it has.
put_back() {
  entry=$(git --literal-pathspecs ls-tree HEAD -- "$1") || return 1
  case "$2/$entry" in
    gone/) remove "$1" ;;
    gone/*|there/|there/160000*) ;;
    there/*)
      # A directory with someone's files in it stands where HEAD's file
      # was: theirs, and not this script's to write over.
      if [ -d "$1" ] && [ ! -L "$1" ] && ! rmdir -- "$1" 2>/dev/null; then return 0; fi
      git --literal-pathspecs checkout -q HEAD -- "$1" || return 1 ;;
  esac
}
# The conflicted paths, into $1: those that stand as git left them, which is
# gone, as one of the sides, or as the two merged with its markers in. Any
# other is an edit made since the pop, by an agent that worked on while the
# script was stopped, and it stays: put back with the rest, it was held
# nowhere (seed 8181). Labels are left out of the comparison, since a pop's
# name the paths, and so are the ends of lines, which a checkout may change.
unmarked() { sed -E 's/\r$//; s/^(<{7,}|\|{7,}|>{7,}) .*/\1/' | git hash-object --stdin; }
conflicts() {
  git diff -z --name-only --diff-filter=U >"$aside.unmerged" || return 1
  : >"$1"
  while IFS= read -r -d '' p; do
    as_left=0 base= ours= theirs=
    here=$(bytes_at "$p") || return 1
    [ "$here" != none ] || as_left=1
    git --literal-pathspecs ls-files -u -- "$p" >"$aside.stages" || return 1
    while read -r mode oid stage rest; do
      [ "$oid" != "$here" ] || as_left=1
      case "$stage" in 1) base=$oid ;; 2) ours=$oid ;; 3) theirs=$oid ;; esac
    done <"$aside.stages"
    if [ "$as_left" = 0 ] && [ -n "$ours" ] && [ -n "$theirs" ] && [ ! -L "$p" ]; then
      [ -n "$base" ] || base=$(git hash-object -w -t blob --stdin </dev/null) || return 1
      size=$(git check-attr conflict-marker-size -- "$p") || return 1
      size=${size##*: }
      case "$size" in ''|*[!0-9]*) size=7 ;; esac
      # Its exit is how many conflicts there are, up to 127, and 255 for
      # what it will not merge, which the pop left as one of the sides.
      git merge-file -p --object-id --marker-size="$size" -L a -L b -L c \
        "$ours" "$base" "$theirs" >"$aside.merged" && merges=0 || merges=$?
      [ "$merges" -lt 128 ] || [ "$merges" = 255 ] || return 1
      merged=$(unmarked <"$aside.merged") || return 1
      now=$(unmarked <"$p") || return 1
      [ "$merges" = 255 ] || [ "$merged" != "$now" ] || as_left=1
    fi
    [ "$as_left" = 0 ] || printf '%s\0' "$p" >>"$1"
  done <"$aside.unmerged"
  rm -f "$aside.unmerged" "$aside.stages" "$aside.merged"
}
# Every taste-ide-sync stash whose every file, as stashed, is the file as
# some commit since the stash's base has it: work that reached history, so
# the stash only holds a copy of it. Dropped, newest index last so the
# indices below stay put.
prune_superseded() {
  n=$(git stash list | wc -l)
  i=$((n - 1))
  while [ "$i" -ge 0 ]; do
    s="stash@{$i}"
    if git log -1 --format=%gs -g "$s" 2>/dev/null | grep -q 'taste-ide-sync$'; then
      base=$(git rev-parse "$s^1") || return 0
      if superseded "$s" "$base"; then git stash drop -q "$s"; fi
    fi
    i=$((i - 1))
  done
  rm -f "$aside.held"
}
superseded() {
  s="$1"; base="$2"
  # Each list and each answer asked for on its own: read off a pipe, a git
  # that failed was a stash with nothing in it, which was then dropped.
  git diff -z --name-only --no-renames "$s^1" "$s" >"$aside.held" || return 1
  new=$(named "$s^3") || return 1
  if [ "$new" != none ]; then
    git ls-tree -r -z --name-only "$s^3" >>"$aside.held" || return 1
  fi
  while IFS= read -r -d '' p; do
    want=none
    [ "$new" = none ] || want=$(named "$s^3:$p") || return 1
    [ "$want" != none ] || want=$(named "$s:$p") || return 1
    commits=$(git --literal-pathspecs rev-list "$base..HEAD" -- "$p") || return 1
    found=0
    for c in $commits; do
      got=$(named "$c:$p") || return 1
      if [ "$got" = "$want" ]; then found=1; break; fi
    done
    [ "$found" = 1 ] || return 1
  done <"$aside.held"
}
# The changes `$aside` says were set aside, back in the files; `kept=1`
# when they do not apply over what is there now, the files clean of them
# and the stash holding them. Failing, `$aside` is still there, and the
# next look tries again.
take_back() {
  kept=0
  # Conflicted already: a pop stopped before what follows it here.
  halfway=$(git ls-files -u)
  [ -z "$halfway" ] || kept=1
  # An untracked file of the stash's that is there: its own copy, from a
  # pop stopped partway, makes way for it, and any other is someone's,
  # which git will not restore over.
  new=$(named 'stash@{0}^3')
  if [ "$kept" = 0 ] && [ "$new" != none ]; then
    git ls-tree -r -z --name-only 'stash@{0}^3' >"$aside.new" || exit 1
    while IFS= read -r -d '' p; do
      if [ -e "$p" ] || [ -L "$p" ]; then
        want=$(named "stash@{0}^3:$p") || exit 1
        here=$(bytes_at "$p") || exit 1
        if [ "$here" = "$want" ]; then remove "$p"; else kept=1; fi
      fi
    done <"$aside.new"
    rm -f "$aside.new"
  fi
  if [ "$kept" = 0 ] && ! git stash pop -q 2>/dev/null; then
    halfway=$(git ls-files -u)
    # Not conflicted: tried once more, since a git that failed for a reason
    # of its own says it no other way. One that will not go twice is kept.
    if [ -n "$halfway" ] || ! git stash pop -q 2>/dev/null; then kept=1; fi
  fi
  if [ "$kept" = 1 ]; then
    # The stash is kept; what the failed pop put in the working tree goes,
    # and nothing else does. Only the paths the stash touched, and of those
    # only one holding the stash's own version or git's conflict markers:
    # a `reset --hard` here reverted every tracked file, among them one the
    # agent had just edited — after the stash, before the pop — which no
    # stash or commit held (TLC, docs/models/SyncGit.tla, 2026-10-12).
    # A conflicted path may be one neither the stash nor any commit has:
    # where a file met a directory git writes the file beside it, as
    # `a~Stashed changes`, which stood in the files and went to the folder
    # (seed 1000100). NUL-ended throughout, since git quotes a name with a
    # quote or a letter past ASCII in it, and a name quoted is no path: such
    # a file kept its conflict markers, and they went to the folder.
    conflicts "$aside.back" || exit 1
    git diff -z --name-only --no-renames 'stash@{0}^1' 'stash@{0}' >"$aside.touched" || exit 1
    left=0
    while IFS= read -r -d '' p; do
      want=$(named "stash@{0}:$p") || { left=1; continue; }
      here=$(bytes_at "$p") || { left=1; continue; }
      [ "$here" != "$want" ] || printf '%s\0' "$p" >>"$aside.back"
    done <"$aside.touched"
    # What HEAD has none of goes first: a file of HEAD's may be a directory
    # until then.
    while IFS= read -r -d '' p; do
      put_back "$p" gone || left=1
    done <"$aside.back"
    while IFS= read -r -d '' p; do
      put_back "$p" there || left=1
    done <"$aside.back"
    # The index last, and only once every path is back: until then it says
    # which are conflicted, which the next pass takes from here.
    [ "$left" = 0 ] || exit 1
    rm -f "$aside.back" "$aside.touched"
    git reset -q
    # Untracked files likewise: only what the failed pop itself put back,
    # each exactly as the stash holds it. A `git clean` here removed every
    # untracked file, among them one the stash never held: ignored when the
    # stash was made, and no longer once the commits it moved to changed the
    # rules (the sync's simulation, 2026-10-12).
    if [ "$new" != none ]; then
      git ls-tree -r -z --name-only 'stash@{0}^3' >"$aside.new" || exit 1
      while IFS= read -r -d '' p; do
        here=$(bytes_at "$p") || exit 1
        want=$(named "stash@{0}^3:$p") || exit 1
        [ "$here" != "$want" ] || remove "$p"
        # Or the commit moved to has a file of that name, which it was
        # taken out for: back, or it reads as one the checkout deleted, and
        # the next pass deletes the folder's.
        [ -e "$p" ] || [ -L "$p" ] || put_back "$p" there || exit 1
      done <"$aside.new"
      rm -f "$aside.new"
    fi
  fi
  rm -f "$aside"
}
"#
    };
}

/// What a pass learns of Personal's checkout in one round trip, before it
/// does anything else: whether git is partway through an operation there,
/// the checkout's snapshot, taken, its HEAD (a detached one pinned to
/// [`CHECKOUT_HEAD_PIN`] first), the refs a fetch would bring, and which of
/// the submodules the folder names are there. Each was a round trip of its
/// own — a read of `.git`, seven `exists`, the snapshot, a read of HEAD,
/// the pin, and an `exists` and a check script per submodule — a dozen and
/// more a repository, every pass, each into the VM and back (2026-12-13,
/// docs/spikes/sync-cost.md).
///
/// Arguments: the snapshot script, then `look`, or `busy` to ask only
/// whether git is partway through something (the folder is, so nothing is
/// taken), then the operations' names in the order they are asked about
/// ([`IN_PROGRESS`]) up to a `--`, then the submodules' paths. Each line it
/// prints is a word and the rest: `busy <name>`, `snapshot <what the
/// snapshot script said>`, `head <HEAD's first line>`, `ref <oid> <name>`,
/// and `sub <ok|there|none> <path>` — `ok` what [`SUBMODULE_SCRIPT`]'s
/// check calls there and whole (the index's pointer, a `.git`, a HEAD, and
/// neither a shallow nor a partial clone, which the check completes),
/// `there` the `.git` alone — and before the rest, `win unfinished`, alone,
/// for a folder's win stopped partway ([`FOLDER_WINS_SCRIPT`]), and `agreed
/// before` where the two have ([`AGREED_MARK`]). A failure says itself on stderr and exits non-zero:
/// 3 the snapshot, 4 the pin.
const LOOK_SCRIPT: &str = concat!(
    "set -u\n",
    stale_locks_fn!(),
    set_aside_fns!(),
    r#"snap="$1"; mode="$2"; shift 2
gd=$(git rev-parse --absolute-git-dir) || exit 1
if [ -e "$gd/taste-folder-wins" ]; then
  if still_at "$gd/taste-folder-wins" taste-folder-wins; then
    echo "the folder is still being given to it" >&2; exit 1
  fi
  echo "win unfinished"; exit 0
fi
drop_stale_locks "$gd"
[ ! -e "$gd/taste-agreed" ] || echo "agreed before"
while [ "$#" -gt 0 ] && [ "$1" != -- ]; do
  if [ -e "$gd/$1" ]; then echo "busy $1"; exit 0; fi
  shift
done
[ "$#" -gt 0 ] && shift
[ "$mode" = look ] || exit 0
# What a script stopped partway set aside goes back before anything here is
# taken for how Personal stands. One still at it — its connection lost, not
# it — is left to finish.
if [ -e "$aside" ]; then
  read -r before by <"$aside" || { before=none; by=; }
  if still_at "$aside" taste-sync; then
    echo "the last sync into it is still finishing" >&2; exit 1
  fi
  (
    set -e
    now=$(named refs/stash)
    subject=$(git log -1 --format=%gs -g refs/stash 2>/dev/null || true)
    case "$now $subject" in
      "none "* | "$before "*) rm -f "$aside" ;;
      *taste-ide-sync) take_back ;;
      *) rm -f "$aside" ;;
    esac
  )
  [ "$?" = 0 ] || { echo "its own changes, set aside by a sync that was stopped, could not be put back" >&2; exit 1; }
fi
if [ -e "$aside.links" ]; then
  if still_at "$aside.linking" taste-sync; then
    echo "the last sync into it is still finishing" >&2; exit 1
  fi
  restage || { echo "a submodule staged there could not be staged again" >&2; exit 1; }
fi
out=$(sh -c "$snap") || exit 3
echo "snapshot $out"
IFS= read -r head < "$gd/HEAD" || exit 1
echo "head $head"
case "$head" in
  "ref: "*) ;;
  *) git update-ref refs/taste/head HEAD || exit 4 ;;
esac
git for-each-ref --format='ref %(objectname) %(refname)' refs/heads refs/tags refs/taste/snapshot refs/taste/head || exit 1
promised='^(extensions\.partialclone|remote\..*\.(promisor|partialclonefilter))$'
for p in "$@"; do
  if [ -e "$p/.git" ]; then
    if git ls-files --stage -- "$p" | grep -q '^160000 ' && git -C "$p" rev-parse -q --verify HEAD >/dev/null 2>&1 \
       && [ "$(git -C "$p" rev-parse --is-shallow-repository)" = false ] \
       && { git -C "$p" config --local --name-only --get-regexp "$promised" >/dev/null 2>&1; [ "$?" = 1 ]; }; then
      echo "sub ok $p"
    else
      echo "sub there $p"
    fi
  else
    echo "sub none $p"
  fi
done
"#
);

/// Why a pass stops for `crate::replaced` to take over.
const MADE_AGAIN: &str =
    "this folder's repository was made again, with none of Personal's history in it";

/// Personal's HEAD, on a branch with no commit, put on `branch`, whose copy
/// there, `given`, goes first. `false`, with nothing done, where it has been
/// at a commit: a branch an agent began with no history of its own on
/// purpose (`git switch --orphan`), which git's record of where HEAD has
/// been tells from a repository nothing was ever committed in.
fn put_unborn_on(
    files: &Files,
    path: &Path,
    branch: &str,
    given: Option<taste_git::Oid>,
) -> Result<bool> {
    const SCRIPT: &str = r#"set -eu
at=$(git rev-parse -q --verify HEAD) || [ "$?" = 1 ]
[ -z "$at" ] || { echo stays; exit 0; }
if git reflog exists HEAD; then echo stays; exit 0; else [ "$?" = 1 ]; fi
[ -z "$2" ] || git update-ref -d "refs/heads/$1" "$2"
git symbolic-ref HEAD "refs/heads/$1"
"#;
    let given = given.map(|oid| oid.to_string()).unwrap_or_default();
    let argv = ["sh", "-c", SCRIPT, "taste-unborn", branch, &given].map(String::from);
    let out = files.exec(path, &argv)?;
    if !out.success() {
        bail!("putting Personal on {branch}: {}", out.stderr_utf8().trim());
    }
    Ok(out.stdout_utf8().trim() != "stays")
}

/// In Personal's git directory once the two have agreed: a folder with no
/// archive of that agreement is a repository made since
/// (`replaced::made_again`).
pub(crate) const AGREED_MARK: &str = "taste-agreed";

/// [`AGREED_MARK`] made in the checkout at `path`, from within it, so one
/// taken out meanwhile is not made again by it.
fn mark_agreed(files: &Files, path: &Path) -> Result<()> {
    let script = format!("[ -e .git ] && : >\"$(git rev-parse --absolute-git-dir)/{AGREED_MARK}\"");
    let out = files.exec(path, &["sh".into(), "-c".into(), script])?;
    if !out.success() {
        bail!("{}", out.stderr_utf8().trim());
    }
    Ok(())
}

thread_local! {
    /// Set while [`focusing`] runs: the paths in the folder its pass is for.
    static FOCUS: std::cell::RefCell<Option<Vec<PathBuf>>> = const { std::cell::RefCell::new(None) };
}

/// `f`, its passes going into only the submodules that hold one of `paths`
/// (in the folder, absolute) or lie under one: the pass an agent's
/// `ide_sync_wait` asks for, which reaches the files it names without
/// waiting on every other repository of the project. The parent's own pair
/// is passed as ever. Put back however `f` ends.
pub(crate) fn focusing<T>(paths: Vec<PathBuf>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Vec<PathBuf>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let was = self.0.take();
            FOCUS.with(|focus| *focus.borrow_mut() = was);
        }
    }
    let _restore = Restore(FOCUS.with(|focus| focus.borrow_mut().replace(paths)));
    f()
}

/// Whether this thread's pass is a focused one ([`focusing`]).
pub(crate) fn focused() -> bool {
    FOCUS.with(|focus| focus.borrow().is_some())
}

/// Whether a focused pass ([`focusing`]) leaves the submodule cloned at
/// `clone` alone: no path it is for is in it, and it is under none of them.
fn out_of_focus(clone: &Path) -> bool {
    FOCUS.with(|focus| {
        focus.borrow().as_ref().is_some_and(|paths| {
            !paths
                .iter()
                .any(|p| p.starts_with(clone) || clone.starts_with(p))
        })
    })
}

/// The folder repository a path (from the folder's root) is in — the
/// innermost submodule cloned there that holds it — and the path within it.
/// A submodule's own path is its whole working tree, the empty path.
pub(crate) fn holder_of(peer: &Path, rel: &Path) -> (PathBuf, PathBuf) {
    let mut repo = peer.to_path_buf();
    let mut inner = rel.to_path_buf();
    while let Some(git) = taste_git::GitWorkspace::discover(&repo) {
        let next = git
            .submodules()
            .into_iter()
            .map(|(_, sub)| sub)
            .find(|sub| inner.starts_with(sub) && repo.join(sub).join(".git").exists());
        let Some(sub) = next else {
            break;
        };
        repo = repo.join(&sub);
        inner = inner
            .strip_prefix(&sub)
            .map(Path::to_path_buf)
            .unwrap_or_default();
    }
    (repo, inner)
}

/// What each side of the pair at `repo` holds at `inner`, as `ls-tree -r`
/// lists it: the folder's working tree, made a tree as its snapshot makes
/// it ([`taste_git::GitWorkspace::worktree_tree`]), and Personal's, as the
/// snapshot the last pass brought here. Both hold what syncs and nothing
/// else, ignored files that sync included, so two equal lists are a path
/// the sync has nothing left to do for — and two empty ones, a path it
/// does not carry. Personal's is as of that pass's look: asked after a
/// pass, never before one.
pub(crate) fn sides_at(repo: &Path, inner: &Path) -> Result<(String, String)> {
    let git = taste_git::GitWorkspace::discover(repo)
        .with_context(|| format!("{} is not a git working tree", repo.display()))?;
    let here = git.worktree_tree()?;
    let there = git.read_ref(&format!("{VM_SNAPSHOT_NAMESPACE}primary"))?;
    let at = inner.to_string_lossy().to_string();
    let list = |tree: &str| -> Result<String> {
        let mut args = vec!["ls-tree", "-r", "--full-tree", tree];
        if !at.is_empty() {
            args.extend(["--", at.as_str()]);
        }
        git.git().text(&args)
    };
    let here = list(here.as_str())?;
    let there = match there {
        Some(there) => list(there.as_str())?,
        None => String::new(),
    };
    Ok((here, there))
}

/// The rule that ignores `inner` in the folder repository at `repo`, as
/// git names it (`source:line:pattern`), if one does.
pub(crate) fn ignoring_rule(repo: &Path, inner: &Path) -> Option<String> {
    let git = taste_git::GitWorkspace::discover(repo)?;
    let at = inner.to_string_lossy().to_string();
    let out = git
        .git()
        .output(
            &["check-ignore", "-v", "--no-index", "--", at.as_str()],
            None,
        )
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let rule = text.lines().next()?.split('\t').next()?.trim().to_string();
    (!rule.is_empty()).then_some(rule)
}

/// Where a repository's quiet mark is kept, in its git directory: `seen
/// <print>` after one pass that changed nothing over a folder and a
/// checkout whose state is the print, `confirmed <print>` after a second.
const QUIET_MARK: &str = "taste/quiet";

/// Both sides of a pair, as one string: everything a pass reads that the
/// user or an agent can change, and nothing the pass itself writes. The
/// folder's HEAD, its branches and tags, the checkout's refs as last
/// fetched, its working tree as a tree ([`taste_git::GitWorkspace::
/// worktree_tree`]), its own ignore and attribute files, where its index
/// points each submodule, and which submodules it has cloned; and of the
/// checkout what the look saw ([`LOOK_SCRIPT`]): its HEAD, its refs, its
/// snapshot, and which submodules it holds. The mirror's own record is
/// left out, since every pass writes it.
///
/// A pass is a function of these, so a pair whose print a pass that
/// changed nothing has seen twice — the second pass starting from where
/// the first left the record — would be passed over by a third with
/// nothing done, and is skipped instead: no fetch, no mirror, no share,
/// and a few gits in place of a hundred (2026-12-13,
/// docs/spikes/sync-cost.md). Twice, not once, so that what the first
/// pass's record changed is a state a pass has been run from. Its
/// submodules are each their own pair, and are passed or skipped on their
/// own prints. Nothing here leans on a watcher: the folder's side is read
/// afresh each pass, so a change made while no IDE was open is seen like
/// any other.
fn quiet_print(
    git: &taste_git::GitWorkspace,
    look: &Look,
    submodules: &[PathBuf],
) -> Result<String> {
    use std::hash::{Hash, Hasher};
    let refs = git.git().text(&[
        "for-each-ref",
        "--format=%(objectname) %(refname)",
        "refs/heads",
        "refs/tags",
        VM_BRANCH_NAMESPACE.trim_end_matches('/'),
        VM_TAG_NAMESPACE.trim_end_matches('/'),
        VM_SNAPSHOT_NAMESPACE.trim_end_matches('/'),
        VM_HEAD,
        "refs/taste/snapshot",
    ])?;
    let tree = git.worktree_tree()?;
    let links = if submodules.is_empty() {
        String::new()
    } else {
        let mut args: Vec<String> = ["ls-files", "--stage", "-z", "--"]
            .iter()
            .map(|a| a.to_string())
            .collect();
        args.extend(
            submodules
                .iter()
                .map(|sub| format!(":(literal){}", sub.display())),
        );
        git.git().text(&args)?
    };
    let read = |name: &str| -> Result<Vec<u8>> {
        match std::fs::read(git.git_dir().join(name)) {
            Ok(bytes) => Ok(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e).with_context(|| format!("reading {name}")),
        }
    };
    let (head, excludes, attributes) = (
        read("HEAD")?,
        read("info/exclude")?,
        read("info/attributes")?,
    );
    let clones: Vec<bool> = submodules
        .iter()
        .map(|sub| git.workdir().join(sub).join(".git").exists())
        .collect();
    let mut theirs: Vec<(&PathBuf, &bool)> = look.subs.iter().collect();
    theirs.sort();
    let mut print = String::new();
    for seed in ["folder and checkout", "checkout and folder"] {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        seed.hash(&mut hasher);
        head.hash(&mut hasher);
        refs.hash(&mut hasher);
        tree.as_str().hash(&mut hasher);
        excludes.hash(&mut hasher);
        attributes.hash(&mut hasher);
        links.hash(&mut hasher);
        submodules.hash(&mut hasher);
        clones.hash(&mut hasher);
        look.head_line.hash(&mut hasher);
        look.refs.hash(&mut hasher);
        look.snapshot.hash(&mut hasher);
        theirs.hash(&mut hasher);
        print.push_str(&format!("{:016x}", hasher.finish()));
    }
    Ok(print)
}

/// The quiet mark ([`QUIET_MARK`]): whether it is confirmed, and its print.
fn quiet_mark(git: &taste_git::GitWorkspace) -> Option<(bool, String)> {
    let text = std::fs::read_to_string(git.git_dir().join(QUIET_MARK)).ok()?;
    let (word, print) = text.trim().split_once(' ')?;
    Some((word == "confirmed", print.to_string()))
}

/// The quiet mark after a pass: `print` when it changed nothing on a pair
/// that did not change under it, confirmed when the last pass said the
/// same, and none at all otherwise.
fn set_quiet_mark(git: &taste_git::GitWorkspace, print: Option<&str>) {
    let mark = git.git_dir().join(QUIET_MARK);
    let Some(print) = print else {
        let _ = std::fs::remove_file(&mark);
        return;
    };
    let word = match quiet_mark(git) {
        Some((_, last)) if last == print => "confirmed",
        _ => "seen",
    };
    if let Some(dir) = mark.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&mark, format!("{word} {print}\n"));
}

thread_local! {
    /// Set while [`full_passes`] runs: no pair is skipped.
    static FULL_PASSES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether every pass on this thread is a whole one ([`full_passes`]).
fn full_passes_only() -> bool {
    FULL_PASSES.with(|full| full.get())
}

/// `f`, with no pair skipped however quiet ([`quiet_print`]): what the
/// sync's simulation judges its specification by, so a skip that hid work
/// is caught by the whole pass after it. Put back as it was however `f`
/// ends: the simulation stops a pass by unwinding out of it, and a switch
/// left on made every pass after it, the next seeds' too, a whole one.
#[cfg(test)]
pub(crate) fn full_passes<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            FULL_PASSES.with(|full| full.set(self.0));
        }
    }
    let _restore = Restore(FULL_PASSES.with(|full| full.replace(true)));
    f()
}

/// What [`LOOK_SCRIPT`] saw of a checkout.
#[derive(Debug, Default, Clone)]
struct Look {
    /// The folder's win was stopped partway there ([`FOLDER_WINS_SCRIPT`]);
    /// nothing else was looked at.
    half_won: bool,
    /// The two have agreed before ([`AGREED_MARK`]).
    agreed: bool,
    /// The operation git is partway through there.
    busy: Option<&'static str>,
    head: Option<taste_git::mirror::Head>,
    /// HEAD's line as it was read, and what the snapshot said, for the
    /// quiet print ([`quiet_print`]).
    head_line: String,
    snapshot: String,
    /// Its refs a fetch would bring — branches, tags, snapshots, and the
    /// pin — by name, with what each names.
    refs: Vec<(String, String)>,
    /// Each submodule asked about that has a `.git` there: `true` when it
    /// is everything [`SUBMODULE_SCRIPT`]'s check asks for.
    subs: std::collections::HashMap<PathBuf, bool>,
}

impl Look {
    /// Where Personal's `name` is, when it has a branch of that name.
    fn branch(&self, name: &str) -> Result<Option<taste_git::Oid>> {
        let full = format!("refs/heads/{name}");
        self.refs
            .iter()
            .find(|(name, _)| *name == full)
            .map(|(_, oid)| taste_git::Oid::parse(oid))
            .transpose()
    }

    /// Whether Personal is on a branch with no commit.
    fn head_unborn(&self) -> bool {
        match &self.head {
            Some(taste_git::mirror::Head::Branch(branch)) => {
                let full = format!("refs/heads/{branch}");
                !self.refs.iter().any(|(name, _)| *name == full)
            }
            _ => false,
        }
    }

    /// The refspecs a pass fetches, the pin's among them when Personal's
    /// HEAD is detached: one fetch, where the pin once had one of its own.
    fn refspecs(detached: bool) -> Vec<String> {
        let mut specs: Vec<String> = PRIMARY_SYNC_REFSPECS
            .iter()
            .map(|s| s.to_string())
            .collect();
        if detached {
            specs.push(format!("+{CHECKOUT_HEAD_PIN}:{VM_HEAD}"));
        }
        specs
    }

    /// Where the fetch puts a ref of the checkout's in the folder, or
    /// `None` for one it does not bring.
    fn fetched_as(name: &str, detached: bool) -> Option<String> {
        if let Some(rest) = name.strip_prefix("refs/heads/") {
            return Some(format!("{VM_BRANCH_NAMESPACE}{rest}"));
        }
        if let Some(rest) = name.strip_prefix("refs/tags/") {
            return Some(format!("{VM_TAG_NAMESPACE}{rest}"));
        }
        if let Some(rest) = name.strip_prefix("refs/taste/snapshot/") {
            return Some(format!("{VM_SNAPSHOT_NAMESPACE}{rest}"));
        }
        (name == CHECKOUT_HEAD_PIN && detached).then(|| VM_HEAD.to_string())
    }

    /// Whether the fetch would bring anything: a ref of the checkout's the
    /// folder does not hold where the fetch would put it, at the same
    /// commit. One the checkout has deleted is not counted, since the
    /// fetch does not prune; nor is anything when the look listed nothing,
    /// which a checkout with no commit and no snapshot lists, and which a
    /// fetch is then left to say.
    fn fetch_needed(&self, git: &taste_git::GitWorkspace, detached: bool) -> Result<bool> {
        if self.refs.is_empty() {
            return Ok(true);
        }
        let held = git.git().text(&[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            VM_BRANCH_NAMESPACE.trim_end_matches('/'),
            VM_TAG_NAMESPACE.trim_end_matches('/'),
            VM_SNAPSHOT_NAMESPACE.trim_end_matches('/'),
            VM_HEAD,
        ])?;
        let held: std::collections::HashMap<&str, &str> = held
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(oid, name)| (name, oid))
            .collect();
        Ok(self.refs.iter().any(|(name, oid)| {
            Self::fetched_as(name, detached)
                .is_some_and(|there| held.get(there.as_str()) != Some(&oid.as_str()))
        }))
    }
}

/// [`LOOK_SCRIPT`] run in the checkout at `path`: with `snapshot`, the
/// snapshot taken (never `avoid`, [`taste_git::snapshot::script_avoiding`])
/// and the rest seen; without, only whether git is partway through
/// something there.
fn look_in_checkout(
    files: &Files,
    path: &Path,
    avoid: Option<taste_git::Oid>,
    snapshot: bool,
    submodules: &[PathBuf],
) -> Result<Look> {
    let script = taste_git::snapshot::script_avoiding(&taste_git::snapshot_ref("primary"), avoid)?;
    let mut argv: Vec<String> = vec![
        "sh".into(),
        "-c".into(),
        LOOK_SCRIPT.into(),
        "taste-look".into(),
        script,
        if snapshot { "look" } else { "busy" }.into(),
    ];
    argv.extend(IN_PROGRESS.iter().map(|(name, _)| name.to_string()));
    argv.push("--".into());
    argv.extend(submodules.iter().map(|sub| sub.display().to_string()));
    let out = files.exec(path, &argv)?;
    match out.status {
        0 => {}
        3 => bail!(
            "snapshotting {}: {}",
            path.display(),
            out.stderr_utf8().trim()
        ),
        4 => bail!(
            "pinning Personal's detached HEAD: {}",
            out.stderr_utf8().trim()
        ),
        _ => bail!(
            "looking at Personal's checkout at {}: {}",
            path.display(),
            out.stderr_utf8().trim()
        ),
    }
    let mut look = Look::default();
    for line in out.stdout_utf8().lines() {
        let Some((word, rest)) = line.split_once(' ') else {
            continue;
        };
        match word {
            "busy" => {
                look.busy = IN_PROGRESS
                    .iter()
                    .find(|(name, _)| *name == rest)
                    .map(|(_, op)| *op)
            }
            "head" => {
                look.head = taste_git::mirror::Head::parse(rest);
                look.head_line = rest.to_string();
            }
            "snapshot" => look.snapshot = rest.to_string(),
            "win" => look.half_won = true,
            "agreed" => look.agreed = true,
            "ref" => {
                if let Some((oid, name)) = rest.split_once(' ') {
                    look.refs.push((name.to_string(), oid.to_string()));
                }
            }
            "sub" => match rest.split_once(' ') {
                Some(("ok", sub)) => {
                    look.subs.insert(PathBuf::from(sub), true);
                }
                Some(("there", sub)) => {
                    look.subs.insert(PathBuf::from(sub), false);
                }
                _ => {}
            },
            _ => {}
        }
    }
    Ok(look)
}

/// Personal's snapshot, from where the fetch put it to where the mirror
/// reads it; every other snapshot the checkout holds stays where it landed.
pub(crate) fn adopt_snapshot(git: &taste_git::GitWorkspace) -> Result<()> {
    let name = taste_git::snapshot_ref("primary");
    let fetched = format!("{VM_SNAPSHOT_NAMESPACE}primary");
    if let Some(oid) = git.read_ref(&fetched)? {
        if git.read_ref(&name)? != Some(oid) {
            git.set_ref(&name, oid)?;
        }
    }
    Ok(())
}

/// The checkout's tags the folder does not have, made in the folder; one
/// it has already is left as the folder has it, whatever the checkout says.
///
/// The folder's tags are listed once, not read one by one: a git a tag was
/// 831 of every quiet pass's 2,765 over busybar's 27 repositories, whose
/// mbedtls and FreeRTOS carry hundreds (2026-12-13,
/// docs/spikes/sync-cost.md). One the list does not show — a symbolic
/// one, which it leaves out — is read as before.
fn adopt_tags(git: &taste_git::GitWorkspace) -> Result<()> {
    let fetched = git.refs_under(VM_TAG_NAMESPACE)?;
    if fetched.is_empty() {
        return Ok(());
    }
    let held: std::collections::HashSet<String> = git
        .refs_under("refs/tags/")?
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    for (name, oid) in fetched {
        let tag = format!("refs/tags/{}", &name[VM_TAG_NAMESPACE.len()..]);
        if !held.contains(&tag) && git.read_ref(&tag)?.is_none() {
            git.set_ref(&tag, oid)?;
        }
    }
    Ok(())
}

/// The commit the folder is detached at, where following Personal to `to`
/// would leave it with nothing but the reflog to find it by: the user's own,
/// made since the two last agreed, and on no branch, tag, or remote's branch,
/// nor in what the folder would follow to.
fn commit_on_no_branch(
    git: &taste_git::GitWorkspace,
    to: &taste_git::mirror::Head,
) -> Result<Option<taste_git::Oid>> {
    use taste_git::mirror::Head;
    let Some(at @ Head::Commit(here)) = git.standing()?.head else {
        return Ok(None);
    };
    if at == *to || git.mirror_recorded_head()?.as_ref() == Some(&at) {
        return Ok(None);
    }
    let to = match to {
        Head::Commit(oid) => Some(*oid),
        Head::Branch(branch) => git.read_ref(&format!("{VM_BRANCH_NAMESPACE}{branch}"))?,
    };
    let (here_hex, to) = (here.to_string(), to.map(|oid| oid.to_string()));
    let mut args = vec!["rev-list", "-n1", &here_hex, "--not"];
    args.extend(["--branches", "--tags", "--remotes"]);
    args.extend(to.as_deref());
    Ok((!git.git().text(&args)?.is_empty()).then_some(here))
}

/// The mirror step of [`sync_primary_peer_with`]: one pass both ways
/// (`taste_git::mirror`, docs/SYNC.md), the folder onto the checkout's
/// `branch` and the checkout's changes, the folder's own into the checkout
/// over the files service.
#[allow(clippy::too_many_arguments)]
fn mirror_into_folder(
    git: &taste_git::GitWorkspace,
    head: &taste_git::mirror::Head,
    files: &Files,
    path: &Path,
    resolve: Option<&Resolve>,
    on_send: OnSend,
    transfers: Option<&crate::transfers::Transfers>,
    sync: &mut PeerSync,
) -> Result<()> {
    use taste_git::mirror::Head;
    let checkout = FilesCheckout {
        files,
        path,
        on_send,
        transfers,
    };
    if let Some(commit) = commit_on_no_branch(git, head)? {
        sync.note.get_or_insert_with(|| {
            format!(
                "this folder is at {}, which no branch has, and Personal on {}; git switch -c \
                 <name> keeps it on one, and the folder follows",
                Head::Commit(commit).describe(),
                head.describe()
            )
        });
        return Ok(());
    }
    let folder = git.workdir().to_path_buf();
    let room = move |bytes: u64| room_for(&folder, bytes, "bringing the checkout's changes in");
    let branch = match head {
        Head::Branch(branch) => branch.as_str(),
        // Detached: the folder goes to the commit, which the fetch brought
        // pinned (`CHECKOUT_HEAD_PIN`), with no branch to move.
        Head::Commit(tip) => {
            if git.read_ref(VM_HEAD)? != Some(*tip) {
                return Ok(());
            }
            let Some(snapshot) = git.read_ref(&taste_git::snapshot_ref("primary"))? else {
                return Ok(());
            };
            let outcome = git
                .mirror_detached_within(*tip, snapshot, resolve, &checkout, &room)
                .context("mirroring the checkout into this folder")?;
            settle_mirror(outcome, None, sync);
            return Ok(());
        }
    };
    let vm_ref = format!("{VM_BRANCH_NAMESPACE}{branch}");
    let Some(tip) = git.read_ref(&vm_ref)? else {
        // Personal's branch has no commit yet. With the folder on it with
        // none either, the two working copies are mirrored as they are;
        // otherwise the folder's first commit is on its way there
        // (`sync_primary_peer_with`), and until it lands this says why
        // nothing moves, where it once said nothing at all.
        let standing = git.standing()?;
        let here = standing.unborn;
        if here.as_deref() != Some(branch) {
            let here = here
                .map(|other| format!("{other}, with no commit yet either"))
                .or_else(|| standing.head.map(|head| head.describe()))
                .unwrap_or_else(|| "something else".into());
            sync.note = Some(format!(
                "Personal is on {branch}, with no commit yet, and this folder on {here}; the \
                 two are mirrored once they are on one branch"
            ));
            return Ok(());
        }
        let Some(snapshot) = git.read_ref(&taste_git::snapshot_ref("primary"))? else {
            return Ok(());
        };
        let outcome = git
            .mirror_unborn_within(branch, snapshot, resolve, &checkout, &room)
            .context("mirroring the checkout into this folder")?;
        settle_mirror(outcome, Some(branch), sync);
        return Ok(());
    };
    // The mirror moves the folder's copy of the branch to the checkout's
    // tip; a copy holding commits the checkout lacks is not the mirror's to
    // move, whichever branch the folder has checked out.
    let local = format!("refs/heads/{branch}");
    if let Some(mine) = git.read_ref(&local)? {
        // ...unless the folder made none of them: a branch rewritten in the
        // checkout leaves the folder's old commits "ahead" of it, and they
        // are the checkout's own, from before the rebase.
        if mine != tip && !git.unmoved_since_mirror(branch)? && !git.moved_only_by_ide(&local)? {
            let (ahead, _) = git.ahead_behind(&local, &vm_ref)?;
            if ahead > 0 {
                sync.note = Some(format!(
                    "this folder's {branch} has {ahead} commit(s) the checkout in the VM does \
                     not; the folder follows again once they agree"
                ));
                return Ok(());
            }
        }
    }
    let Some(snapshot) = git.read_ref(&taste_git::snapshot_ref("primary"))? else {
        return Ok(());
    };
    let outcome = git
        .mirror_from_within(branch, tip, snapshot, resolve, &checkout, &room)
        .context("mirroring the checkout into this folder")?;
    settle_mirror(outcome, Some(branch), sync);
    Ok(())
}

/// What a mirror pass came to, said in `sync`. `branch` is the branch the
/// folder is now on, `None` for a detached HEAD.
fn settle_mirror(outcome: taste_git::mirror::Mirror, branch: Option<&str>, sync: &mut PeerSync) {
    use taste_git::mirror::Mirror;
    match outcome {
        Mirror::Done(pass) => {
            sync.received += pass.received;
            sync.sent += pass.sent;
            sync.missed += pass.missed;
            sync.missed_paths.extend(pass.missed_paths);
            sync.switched = pass.switched;
            sync.rules_moved |= pass.rules_moved;
            sync.mirrored = true;
            sync.branch = branch.map(str::to_string).or(sync.branch.take());
            // A note made earlier in the pass — a submodule that could not
            // be given to Personal, a switch Personal could not follow —
            // stands: a mirror that went well says nothing over it. A
            // failed share once vanished this way, said to nobody.
            if !pass.conflicts.is_empty() {
                sync.note = Some(format!(
                    "{} path(s) changed both here and in the checkout in the VM since they last \
                     agreed; neither side's was written",
                    pass.conflicts.len()
                ));
            }
            sync.conflicts = pass.conflicts;
        }
        Mirror::Stale => {}
        Mirror::Paused { reason } => sync.note = Some(reason),
    }
}

/// The checkout's side of a pass, over the files service: each of the
/// folder's writes staged in the checkout's git directory, then landed by
/// [`APPLY_SCRIPT`] only where the checkout still holds what the pass
/// observed — checked at the write, which is the last moment there is
/// (docs/SYNC.md, P1): an agent's edit since the pass observed the
/// checkout is kept, and decided by the next pass.
struct FilesCheckout<'a> {
    files: &'a Files,
    path: &'a Path,
    on_send: OnSend<'a>,
    transfers: Option<&'a crate::transfers::Transfers>,
}

impl taste_git::mirror::CheckoutWriter for FilesCheckout<'_> {
    fn apply(&self, sends: &[taste_git::mirror::Send]) -> Result<Vec<bool>> {
        let git_dir = checkout_git_dir(self.files, self.path)?;
        let stamp = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        );
        let incoming = git_dir.join(format!("taste-apply-{stamp}"));
        let ops_file = git_dir.join(format!("taste-apply-{stamp}.ops"));
        // Removals first, deepest first, then writes, shallowest first, so
        // a file and a directory never meet at one path (P12).
        let mut order: Vec<usize> = (0..sends.len()).collect();
        order.sort_by(|a, b| {
            let (a, b) = (&sends[*a].change, &sends[*b].change);
            match (a.content.is_none(), b.content.is_none()) {
                (true, true) => b.path.cmp(&a.path),
                (false, false) => a.path.cmp(&b.path),
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
            }
        });
        make_in_git_dir(self.files, &git_dir, &format!("taste-apply-{stamp}"))?;
        let mut ops: Vec<u8> = Vec::new();
        let mut field = |bytes: &[u8]| {
            ops.extend_from_slice(bytes);
            ops.push(0);
        };
        for (done, i) in order.iter().enumerate() {
            let send = &sends[*i];
            let change = &send.change;
            // Only plain names: a tree's paths are, and a path that is not
            // is not this script's to resolve.
            if !change
                .path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
            {
                continue;
            }
            (self.on_send)(done, sends.len(), &change.path);
            let kind = match &change.content {
                None => "rm",
                Some(bytes) => {
                    let total = bytes.len() as u64;
                    self.files.write_reporting(
                        &incoming.join(i.to_string()),
                        bytes,
                        &mut |sent| {
                            if let Some(transfers) = self.transfers {
                                transfers.sending(&change.path, sent, total);
                            }
                        },
                    )?;
                    if change.link {
                        "link"
                    } else if change.executable {
                        "exe"
                    } else {
                        "file"
                    }
                }
            };
            let expect = match send.expect {
                Some((id, mode)) => format!("{id} {mode:o}"),
                None => "none".to_string(),
            };
            field(i.to_string().as_bytes());
            field(kind.as_bytes());
            field(expect.as_bytes());
            field(change.path.as_os_str().as_encoded_bytes());
        }
        self.files.write(&ops_file, &ops)?;
        let out = self.files.exec(
            self.path,
            &[
                "bash".into(),
                "-c".into(),
                APPLY_SCRIPT.into(),
                "taste-apply".into(),
                ops_file.display().to_string(),
                incoming.display().to_string(),
            ],
        )?;
        let mut landed = vec![false; sends.len()];
        for line in out.stdout_utf8().lines() {
            if let Some(i) = line
                .strip_prefix("ok ")
                .and_then(|i| i.trim().parse::<usize>().ok())
            {
                if let Some(slot) = landed.get_mut(i) {
                    *slot = true;
                    if let (Some(transfers), Some(send)) = (self.transfers, sends.get(i)) {
                        transfers.landed(&send.change.path, true);
                    }
                }
            }
        }
        if !out.success() {
            tracing::warn!(
                "landing the folder's changes in the checkout: {}",
                out.stderr_utf8().trim()
            );
        }
        Ok(landed)
    }
}

/// [`FilesCheckout`]'s script, run in the checkout with `$1` the file of
/// writes — index, kind (`rm`, `file`, `exe`, `link`), the entry the
/// checkout must hold (`none`, or "<blob> <mode>"), and the path, each
/// NUL-terminated — and `$2` the directory the new contents were staged in,
/// by index. Prints "ok <index>" for each write that landed and "no
/// <index>" for each that did not. Each is checked twice against what the
/// checkout holds — before anything is done, and again just before the
/// rename — and a path a link on the way would carry out of the checkout
/// is refused. A removal takes the directories it empties with it (P11),
/// and a file is never renamed onto a directory (`mv -T`); a directory
/// holding nothing but directories reads as nothing, as it does to git and
/// so to the plan, and gives way to the write. Both inputs are removed
/// after.
const APPLY_SCRIPT: &str = r#"set -u
ops="$1"; incoming="$2"
now_of() {
  if [ -L "$1" ]; then
    printf '%s 120000' "$(printf %s "$(readlink -- "$1")" | git hash-object --stdin)"
  elif [ -f "$1" ]; then
    if [ -x "$1" ]; then m=100755; else m=100644; fi
    printf '%s %s' "$(git hash-object --no-filters -- "$1")" "$m"
  elif [ -d "$1" ] && [ -z "$(find "$1" ! -type d -print -quit 2>/dev/null)" ]; then
    printf none
  elif [ -e "$1" ]; then printf other
  else printf none; fi
}
inside() {
  case "$(realpath -m --relative-base=. -- "$(dirname -- "$1")")" in /*) return 1;; esac
}
while IFS= read -r -d '' i && IFS= read -r -d '' kind && IFS= read -r -d '' expect && IFS= read -r -d '' p; do
  if ! inside "$p" || [ "$(now_of "$p")" != "$expect" ]; then echo "no $i"; continue; fi
  if [ "$kind" = rm ]; then
    if rm -f -- "$p"; then
      d=$(dirname -- "$p")
      [ "$d" = . ] || rmdir -p --ignore-fail-on-non-empty -- "$d" 2>/dev/null
      echo "ok $i"
    else
      echo "no $i"
    fi
    continue
  fi
  src="$incoming/$i"
  d=$(dirname -- "$p")
  if [ "$d" != . ] && ! mkdir -p -- "$d" 2>/dev/null; then echo "no $i"; continue; fi
  if [ "$kind" = link ]; then
    t=$(cat -- "$src"; printf x); t=${t%x}
    if ! { rm -f -- "$src" && ln -s -- "$t" "$src"; }; then echo "no $i"; continue; fi
  else
    if [ -f "$p" ] && [ ! -L "$p" ]; then chmod --reference="$p" -- "$src" 2>/dev/null; fi
    if [ "$kind" = exe ]; then chmod a+x -- "$src"; else chmod a-x -- "$src"; fi
  fi
  if [ -d "$p" ] && [ ! -L "$p" ]; then find "$p" -depth -type d -empty -delete 2>/dev/null; fi
  if [ "$(now_of "$p")" = "$expect" ] && mv -T -f -- "$src" "$p" 2>/dev/null; then
    echo "ok $i"
  else
    echo "no $i"
  fi
done < "$ops"
rm -rf -- "$incoming" "$ops"
"#;

/// The checkout's side of [`push_ahead_into_checkout`], run in the
/// checkout with `$1` the staging ref, `$2` the branch, empty for a detached
/// HEAD, `$3` the folder's
/// working-tree id (empty when it could not be read), and `$4` — for a
/// branch the folder REWROTE, a rebase or an amend — the tip both sides
/// last agreed on, which the checkout's branch must still be at. `$5` is
/// what Personal is taken off, where the folder moved to another branch or
/// commit and Personal follows: its uncommitted work comes along, as commits
/// arriving bring it along, since the folder's own came along when it moved.
/// Refused over it, the two stood apart for as long as anything was
/// uncommitted. Exits 0
/// moved, 4 moved with the checkout's own changes kept in a stash,
/// anything else refused with the reason on stderr.
const SYNC_SCRIPT: &str = concat!(
    "set -e\n",
    set_aside_fns!(),
    r#"staging="$1"
branch="$2"
# Empty for a detached HEAD, which moves as a branch does.
ref="refs/heads/$branch"
[ -n "$branch" ] || { ref=HEAD; branch="detached HEAD"; }
folder_tree="$3"
expected="$4"
# What Personal is to be taken off, for a folder that moved to another branch
# or commit: a branch's name, or the commit its HEAD is detached at.
off="$5"
cleanup() { git update-ref -d "$staging" 2>/dev/null || true; }
# The checkout's branch with no commit yet: the folder's first arrives
# whole, as the folder takes Personal's (`adopt_first_commit`) — the index
# set to it and each of its files the checkout lacks written, and none it
# has overwritten, so a version of the checkout's own shows as a change.
# Moving the branch alone would read every file the commit has and the
# checkout lacks as one the checkout deleted, so it is moved last.
at=$(git symbolic-ref --short -q HEAD) || [ "$?" = 1 ]
[ -n "$at" ] || at="detached HEAD"
tip=$(named "$ref")
if [ -n "$off" ]; then
  expected=$(git rev-parse --verify HEAD)
  if [ "$off" != "$at" ] && { [ "$at" != "detached HEAD" ] || [ "$off" != "$expected" ]; }; then
    cleanup; echo "Personal has moved off $off since it last agreed with the folder" >&2; exit 2
  fi
  if [ "$ref" != HEAD ] && [ "$tip" != none ] && ! git merge-base --is-ancestor "$ref" "$staging"; then
    cleanup; echo "Personal's $branch has commits the folder's does not" >&2; exit 2
  fi
elif [ "$tip" = none ]; then
  if [ "$at" = "$branch" ]; then
    empty=$(git hash-object -t tree --stdin </dev/null)
    keep_staged "$empty"
    trap 'rc=$?; restage || rc=1; exit "$rc"' EXIT
    git read-tree "$staging"
    gone="$aside.gone"
    git ls-files -z --deleted >"$gone.all"
    # Nor one whose directory is a file of the checkout's own: git would
    # stop there, and with it every sync after.
    while IFS= read -r -d '' p; do
      d=$p
      while case "$d" in */*) ;; *) false ;; esac; do
        d=${d%/*}
        if [ -L "$d" ] || { [ -e "$d" ] && [ ! -d "$d" ]; }; then continue 2; fi
      done
      printf '%s\0' "$p"
    done <"$gone.all" >"$gone"
    git checkout-index -q -z --stdin <"$gone"
    rm -f "$gone" "$gone.all"
  fi
  git update-ref "$ref" "$staging" ""
  cleanup; exit 0
elif [ -n "$expected" ]; then
  # A rewrite is taken only from where the two last agreed: a checkout that
  # has moved since holds work of its own, and this would drop it.
  if [ "$tip" != "$expected" ]; then
    cleanup; echo "the checkout's $branch has moved since it last agreed with the folder" >&2; exit 2
  fi
elif ! git merge-base --is-ancestor "$ref" "$staging"; then
  cleanup; echo "the checkout's $branch is not behind the folder's" >&2; exit 2
fi
# HEAD, and the branch it is on, to where the folder is, the files as they are.
land() {
  if [ -z "$off" ]; then git update-ref "$ref" "$staging"
  elif [ "$ref" = HEAD ]; then git update-ref --no-deref HEAD "$staging"
  else git update-ref "$ref" "$staging"; git symbolic-ref HEAD "$ref"; fi
}
if [ -z "$off" ] && [ "$at" != "$branch" ]; then
  if [ -n "$expected" ]; then git update-ref "$ref" "$staging" "$expected"
  else git update-ref "$ref" "$staging"; fi
  cleanup; exit 0
fi
keep_staged HEAD
trap 'rc=$?; restage || rc=1; exit "$rc"' EXIT
unmerged=$(git ls-files -u)
if [ -n "$unmerged" ]; then
  merging=$(named MERGE_HEAD)
  if [ "$merging" = none ] && git stash list | grep -q taste-ide-sync; then
    # The leftovers of a taste-ide-sync stash that did not apply, from
    # before the sync learned to leave the tree clean: the stash holds the
    # changes, so the conflicted paths go back to their commit — those
    # alone, since their markers are git's and every other path may hold
    # someone's edit (a reset --hard here took those too; see the cleanup
    # below).
    conflicts "$aside.back"
    while IFS= read -r -d '' p; do put_back "$p" gone || exit 1; done <"$aside.back"
    while IFS= read -r -d '' p; do put_back "$p" there || exit 1; done <"$aside.back"
    rm -f "$aside.back"
    git reset -q
  else
    cleanup
    echo "the checkout has unresolved conflicts in $(git ls-files -u | awk '{print $4}' | sort -u | tr '\n' ' ')- resolve or discard them in the file tree, and the folder's commits follow" >&2
    exit 5
  fi
fi
# The checkout's files are the folder's: move the branch, keep the files.
# The scratch index lives in the checkout's own git directory: the keeper
# this runs in cannot write /tmp, and a bare mktemp there failed every
# folder-ahead sync with "Permission denied" (2026-10-09).
if [ -n "$folder_tree" ]; then
  index=$(mktemp "$(git rev-parse --git-dir)/taste-sync-index.XXXXXX")
  GIT_INDEX_FILE="$index" git read-tree HEAD
  (export GIT_INDEX_FILE="$index"; add_all git)
  mine=$(GIT_INDEX_FILE="$index" git write-tree)
  rm -f "$index"
  if [ "$mine" = "$folder_tree" ] && { [ -n "$expected" ] || git merge-base --is-ancestor HEAD "$staging"; }; then
    [ -z "$off" ] || land
    git reset -q "$staging"
    cleanup
    prune_superseded
    exit 0
  fi
fi
# Whether a stash was made is asked of the stash, not of the push's exit:
# with only a submodule's own files changed, git says "No local changes to
# save", exits 0, and makes none, and the pop below then took the agent's
# own latest stash out and put it in the files (2026-12-24).
stashed=0
dirty=$(git status --porcelain)
if [ -n "$dirty" ]; then
  before=$(named refs/stash)
  echo "$before $$" >"$aside"
  if ! git stash push --include-untracked -q -m taste-ide-sync; then
    cleanup; echo "the checkout's uncommitted changes could not be set aside" >&2; exit 3
  fi
  after=$(named refs/stash)
  if [ "$after" = "$before" ]; then rm -f "$aside"; else stashed=1; fi
fi
# Neither move overwrites a file of the checkout's own that git is not
# tracking. A stash leaves an ignored file where it is, and git's own
# defaults count one expendable: a fast-forward overwrote, and a hard reset
# deleted, an ignored file wherever the folder's commit had a tracked one,
# and that version existed nowhere else (the sync's simulation, 2026-10-12).
# So both are told not to; a refusal names the file, and the user moves it.
# The rewrite went through read-tree, which was said here to refuse and does
# not (seed 2000014). `-C` moves the branch only once the files have.
if [ -n "$expected" ]; then
  if [ "$ref" = HEAD ]; then set -- --detach "$staging"; else set -- --no-track -C "$branch" "$staging"; fi
  if ! git switch -q --no-overwrite-ignore "$@"; then
    cleanup; [ "$stashed" = 0 ] || take_back
    echo "the checkout would not move to the folder's $branch" >&2; exit 3
  fi
elif ! git merge --ff-only --no-overwrite-ignore -q "$staging"; then
  cleanup; [ "$stashed" = 0 ] || take_back
  echo "the checkout would not fast-forward to the folder's $branch" >&2; exit 3
fi
# Moved: whatever fails from here on, the folder's commits are in, and the
# reason is said as that (4), never as a checkout that would not take them.
trap 'rc=$?; restage || rc=1; [ "$rc" = 0 ] || exit 4' EXIT
cleanup
[ "$stashed" = 0 ] || take_back
if [ "$stashed" = 1 ] && [ "$kept" = 1 ]; then
  prune_superseded
  stashes=$(git stash list)
  if printf '%s\n' "$stashes" | grep -q 'taste-ide-sync$'; then
    echo "its uncommitted changes do not apply over them and are kept in its stash (taste-ide-sync), for the file tree's Unstash" >&2
    exit 4
  fi
  exit 0
fi
prune_superseded
"#
);

/// What Personal is given to stand where the folder does: the ref it arrives
/// as, the commit it is, and its branch, empty for a detached HEAD.
fn staged_as(to: &taste_git::mirror::Head) -> (String, String, String) {
    use taste_git::mirror::Head;
    match to {
        Head::Branch(branch) => (
            format!("{PEER_STAGING}/{branch}"),
            format!("refs/heads/{branch}"),
            branch.clone(),
        ),
        Head::Commit(oid) => (
            format!("{PEER_STAGING}/HEAD"),
            oid.to_string(),
            String::new(),
        ),
    }
}

/// The tree the folder's working files come to — tracked and untracked,
/// less what is ignored — as git names it, built in a throwaway index so
/// the folder's own is not touched. Content-addressed, so the checkout in
/// the VM computing the same id over the same files means the two trees
/// hold the same work. `None` for a folder git cannot read that way, which
/// costs only the shortcut it feeds.
/// Where the folder's branches land in the checkout while
/// [`give_checkout_the_folder`] makes them Personal's; deleted after.
const FOLDER_WINS_STAGING: &str = "refs/taste/folder-wins";

/// Whether Personal already is the folder: on the same branch (or the same
/// detached commit), at the same tip, with the same working tree. Exit 0
/// when it is, 1 when it is not, 2 when it could not be read. Arguments: the branch (empty for a
/// detached folder), the tip, and the folder's working-tree id. Run with
/// [`taste_git::snapshot::ADD_ALL_FN`] before it.
const SAME_AS_FOLDER_SCRIPT: &str = r#"set -u
branch="$1"; tip="$2"; tree="$3"
# A win stopped partway may leave the files alike and the rest not done.
gd=$(git rev-parse --git-dir) || exit 2
[ ! -e "$gd/taste-folder-wins" ] || exit 1
here=$(git symbolic-ref -q HEAD) || [ "$?" = 1 ] || exit 2
[ "$here" = "${branch:+refs/heads/$branch}" ] || exit 1
at=$(git rev-parse -q --verify HEAD) || [ "$?" = 1 ] || exit 2
[ "$at" = "$tip" ] || exit 1
index=$(mktemp "$gd/taste-same-index.XXXXXX") || exit 2
mine=$(export GIT_INDEX_FILE="$index"; git read-tree HEAD && add_all git >&2 && git write-tree) || { rm -f "$index"; exit 2; }
rm -f "$index"
[ "$mine" = "$tree" ]
"#;

/// Make Personal the folder's, whatever it was: the folder's branches at
/// `$FOLDER_WINS_STAGING/heads/*` become its branches — every one but the
/// IDE's own `agents/*`, which the environments publish, and a branch the
/// folder does not have is deleted — and HEAD, the index, and the files
/// go to the folder's branch (`$1`, or the detached commit `$2` when that
/// is empty), with untracked files the folder's ignore rules do not keep
/// removed, and then the folder's uncommitted work, the snapshot `$6`
/// names, put back over them by the script `$7` (both empty for a folder
/// with none). A merge, rebase, or pick under way is the folder's to
/// replace too. Nothing at all unless Personal's HEAD is still `$4` and its
/// working tree's tree `$5`, what its window's close saw: then it exits 3.
///
/// What Personal was is kept under `$3` first: its HEAD, its working tree,
/// each branch that goes or is moved, and each file it ignored that goes
/// with the rest: where the folder has one, which git would write over
/// without a word, or where the folder does not ignore it.
///
/// **Stopped anywhere, it is begun again.** It marks what it is about to do
/// (`taste-folder-wins`, with its pid) before it touches anything and takes
/// the mark away last; until then a pass reads nothing off Personal, and
/// makes the win again, held to nothing, since Personal is no longer what
/// any close saw. Read as Personal's own, a tree the win had checked out
/// and not yet put the folder's uncommitted work over said the agent had
/// undone that work, and the folder's was undone to match.
///
/// Run with `disposable::worktree_tree_fn` before it.
const FOLDER_WINS_SCRIPT: &str = concat!(
    "set -eu\n",
    stale_locks_fn!(),
    r#"named() { git rev-parse -q --verify "$1" || { [ "$?" = 1 ] && echo none; }; }
branch="$1"; tip="$2"; kept="$3"; head="$4"; tree="$5"; snapshot="$6"; restore="$7"
staged="refs/taste/folder-wins/heads"
gitdir=$(git rev-parse --absolute-git-dir)
drop_stale_locks "$gitdir"
mark="$gitdir/taste-folder-wins"
# Only over Personal as its window's close saw it, checked as the win is
# made: what ran on after the close — an agent in its turn — and changed
# it keeps it, and the staged branches go (`disposable::Seen`).
# A look that fails says nothing of whether it changed: the win fails with
# it, and is tried again.
here=$(worktree_tree .) || { echo "Personal's files could not be read" >&2; exit 1; }
old=$(named HEAD)
if [ ! -e "$mark" ] && { [ "$old" != "$head" ] || [ "$here" != "$tree" ]; }; then
  git for-each-ref --format='%(refname)' refs/taste/folder-wins >"$mark.refs"
  while IFS= read -r ref; do git update-ref -d "$ref"; done <"$mark.refs"
  rm -f "$mark.refs"
  exit 3
fi
[ "$old" = none ] || git update-ref "$kept/HEAD" "$old"
git update-ref "$kept/files" "$here"
# The files it ignores that the folder's are about to go over: in the
# folder's tree, not in Personal's, and there.
: >"$mark.over"
for of in "$tip" $snapshot; do
  git diff-tree -r -z --name-only --no-renames --diff-filter=A "$here" "$of^{tree}" >"$mark.new"
  xargs -0 -r sh -c 'for f; do if [ -f "$f" ] || [ -L "$f" ]; then printf "%s\0" "$f"; fi; done' sh \
    <"$mark.new" >>"$mark.over"
done
if [ -s "$mark.over" ]; then
  rm -f "$mark.index"
  GIT_INDEX_FILE="$mark.index" git update-index --add -z --stdin <"$mark.over"
  over=$(GIT_INDEX_FILE="$mark.index" git write-tree)
  git update-ref "$kept/ignored" "$over"
fi
rm -f "$mark.over" "$mark.new" "$mark.index"
git for-each-ref --format='%(refname:strip=2)' refs/heads >"$mark.heads"
while IFS= read -r b; do
  case "$b" in agents/*) continue ;; esac
  was=$(named "refs/heads/$b")
  given=$(named "$staged/$b")
  [ "$was" = "$given" ] || git update-ref "$kept/heads/$b" "$was"
done <"$mark.heads"

echo "$kept $$" >"$mark"
rm -rf "$gitdir/rebase-merge" "$gitdir/rebase-apply" "$gitdir/sequencer"
rm -f "$gitdir/MERGE_HEAD" "$gitdir/MERGE_MSG" "$gitdir/CHERRY_PICK_HEAD" "$gitdir/REVERT_HEAD"
if [ -n "$branch" ]; then
  git checkout -q -f -B "$branch" "$staged/$branch"
else
  git checkout -q -f --detach "$tip"
fi
# What is untracked here goes, less what the folder ignores: by the rules
# the folder has now, uncommitted ones and all, or a rule not yet committed
# would have what it covers deleted. A file goes that Personal's own rules
# ignored and the folder's do not, which no look at Personal has seen: kept.
if [ -n "$snapshot" ]; then
  git diff-tree -r -z --name-only --no-renames "$tip" "$snapshot" >"$mark.new"
  while IFS= read -r -d '' p; do
    case "$p" in .gitignore|*/.gitignore) ;; *) continue ;; esac
    if git cat-file -e "$snapshot:$p" 2>/dev/null; then
      mkdir -p -- "$(dirname -- "$p")" 2>/dev/null && git show "$snapshot:$p" >"$p" || :
    else rm -f -- "$p"; fi
  done <"$mark.new"
fi
: >"$mark.over"
# Personal's own rules files first, and again for each one that uncovers
# another: left until the rest had been listed, one hid what it covers from
# that list, and went itself in the clean, and what it had covered went to
# the folder as a new file.
while :; do
  git ls-files -o -z --exclude-standard -- ':(glob)**/.gitignore' >"$mark.new"
  more=
  while IFS= read -r -d '' p; do
    if [ -n "$snapshot" ] && git cat-file -e "$snapshot:$p" 2>/dev/null; then continue; fi
    GIT_INDEX_FILE="$mark.pinned" git update-index --add -- "$p"
    rm -f -- "$p"
    more=1
  done <"$mark.new"
  [ -n "$more" ] || break
done
git ls-files -o -z --exclude-standard >"$mark.new"
xargs -0 -r sh -c 'for f; do if [ -f "$f" ] || [ -L "$f" ]; then printf "%s\0" "$f"; fi; done' sh \
  <"$mark.new" >"$mark.over"
if [ -s "$mark.over" ] || [ -e "$mark.pinned" ]; then
  rm -f "$mark.index"
  [ ! -e "$mark.pinned" ] || cp -p "$mark.pinned" "$mark.index"
  GIT_INDEX_FILE="$mark.index" git update-index --add -z --stdin <"$mark.over"
  over=$(GIT_INDEX_FILE="$mark.index" git write-tree)
  git update-ref "$kept/untracked" "$over"
fi
rm -f "$mark.over" "$mark.new" "$mark.index" "$mark.pinned"
git clean -q -fd
while IFS= read -r b; do
  case "$b" in agents/*) continue ;; esac
  [ "$b" != "$branch" ] || continue
  given=$(named "$staged/$b")
  if [ "$given" != none ]; then
    git update-ref "refs/heads/$b" "$given"
  else
    git update-ref -d "refs/heads/$b"
  fi
done <"$mark.heads"
[ -z "$restore" ] || sh -c "$restore" >/dev/null
git for-each-ref --format='%(refname)' "$staged" >"$mark.refs"
while IFS= read -r ref; do
  b=${ref#"$staged/"}
  have=$(named "refs/heads/$b")
  [ "$have" != none ] || git update-ref "refs/heads/$b" "$ref"
done <"$mark.refs"
while IFS= read -r ref; do git update-ref -d "$ref"; done <"$mark.refs"
# Last, so a win stopped anywhere before it is made again whole, and what
# the two agree on recorded with it.
rm -f "$mark.refs" "$mark.heads" "$mark"
"#
);

/// The folder's win a clean return is owed (`disposable::returned_clean`),
/// made; `None` when none is owed, or Personal already was the folder. One
/// that fails is owed still, and every pass asks for it first.
pub fn make_the_win_owed(
    peer: &Path,
    vm: &Vm,
    keys: &Keys,
    files: &Files,
    path: &Path,
    say: Say,
) -> Result<Option<String>> {
    // A submodule's pass is not Personal's.
    if peer != vm.workspace_root {
        return Ok(None);
    }
    let Some(seen) = crate::disposable::returned_clean(&vm.domain) else {
        return Ok(None);
    };
    let done = give_checkout_the_folder(peer, vm, keys, files, path, &seen, say)
        .context("making Personal this folder's")?;
    crate::disposable::settle_clean_return(&vm.domain);
    Ok(done)
}

/// The folder, as it is now, made Personal's: what a VM still marked
/// finds on its return (`disposable::returned_clean`), shut down since
/// or met still running. Its window's close found nothing on it this
/// machine lacked, so everything that differs now was done on this side,
/// after: a history rewritten, a fresh clone, a branch switched, files
/// edited. That wins outright, rather than standing as a divergence for the
/// person to settle (David, 2026-10-22: "give strict preference to the
/// local git and working copy if reconnecting to a VM that had a clean
/// shutdown … any changes since the VM's clean shutdown should clearly
/// win"; 2026-10-27: "The local copy is supposed to win when the VM
/// diverges (including no shared history) and the VM was already marked as
/// safe to delete").
///
/// The branches, the checked-out one and its commit, and the working copy
/// — less what is ignored, which is the checkout's own build output and
/// stays. What Personal was is kept under `refs/taste/kept/before-folder-*`.
/// `None` when Personal already is the folder, or the folder has no commit
/// to give; otherwise what was done, in words.
pub fn give_checkout_the_folder(
    peer: &Path,
    vm: &Vm,
    keys: &Keys,
    files: &Files,
    path: &Path,
    seen: &crate::disposable::Seen,
    say: Say,
) -> Result<Option<String>> {
    use taste_git::mirror::Head;
    let git = taste_git::GitWorkspace::discover(peer)
        .with_context(|| format!("{} is not a git working tree", peer.display()))?;
    // Made again in the other object format, the folder's repository can
    // push nothing into Personal's: it takes its place, whichever side a
    // later look would say was replaced, since this one's close found
    // Personal holding nothing the folder lacked.
    if let Some(apart) = crate::replaced::formats_apart(peer, files, path)? {
        return crate::replaced::take_the_folders(peer, vm, keys, files, path, &apart, say)
            .map(Some);
    }
    let Some(head) = git.standing()?.head else {
        return Ok(None);
    };
    let (branch, tip) = match &head {
        Head::Branch(branch) => {
            let Some(tip) = git.read_ref(&format!("refs/heads/{branch}"))? else {
                return Ok(None);
            };
            (branch.clone(), tip)
        }
        Head::Commit(oid) => (String::new(), *oid),
    };
    // A private repository's working tree is not compared (`working_tree_id`):
    // the ordinary sync takes it.
    let Some(tree) = working_tree_id(peer)? else {
        return Ok(None);
    };
    let run = |script: &str, args: &[&str]| {
        let mut argv = vec![
            "sh".to_string(),
            "-c".into(),
            script.to_string(),
            "taste-folder-wins".into(),
        ];
        argv.extend(args.iter().map(|a| a.to_string()));
        files.exec(path, &argv)
    };
    let tip_hex = tip.to_string();
    let same = format!("{}{SAME_AS_FOLDER_SCRIPT}", taste_git::snapshot::ADD_ALL_FN);
    let same = run(&same, &[&branch, &tip_hex, &tree])?;
    match same.status {
        0 => return Ok(None),
        1 => {}
        _ => bail!("comparing Personal: {}", same.stderr_utf8().trim()),
    }
    say("this VM was marked as holding nothing this folder lacks; making Personal this folder's");
    // The folder's uncommitted work travels as a snapshot, as a fresh
    // placement's does; the snapshot it replaces is pinned first.
    let snapshot_ref =
        taste_git::snapshot_ref(taste_core::environment::EnvironmentId::primary().as_str());
    let dirty = !git.status()?.is_empty();
    // Pinned whether or not the folder has one to put in its place: the
    // next pass's fetch replaces it, and it may hold a version of a file
    // the two had not settled between them, which is nowhere else here.
    keep_last_snapshot(&git)?;
    if dirty {
        git.snapshot_worktree(&snapshot_ref)?;
    }
    let heads = format!("+refs/heads/*:{FOLDER_WINS_STAGING}/heads/*");
    let detached = format!("+{tip_hex}:{FOLDER_WINS_STAGING}/head");
    let snapshot = format!("+{snapshot_ref}:{snapshot_ref}");
    let mut refspecs: Vec<&str> = vec![&heads];
    if branch.is_empty() {
        refspecs.push(&detached);
    }
    if dirty {
        refspecs.push(&snapshot);
    }
    push_to_guest(peer, vm, keys, path, &refspecs)?;
    let kept = format!("refs/taste/kept/before-folder-{}", kept_stamp());
    let script = format!(
        "{}{FOLDER_WINS_SCRIPT}",
        crate::disposable::worktree_tree_fn()
    );
    let (snapshot, restore) = if dirty {
        (
            snapshot_ref.as_str(),
            // Over whatever the win leaves showing: a submodule with edits
            // of its own is a change to git, and not one the folder's files
            // go over.
            taste_git::snapshot::restore_script(&snapshot_ref, false)?,
        )
    } else {
        ("", String::new())
    };
    let applied = run(
        &script,
        &[
            &branch, &tip_hex, &kept, &seen.head, &seen.tree, snapshot, &restore,
        ],
    )?;
    let _ = files.exec(
        path,
        &[
            "git".into(),
            "update-ref".into(),
            "-d".into(),
            format!("{FOLDER_WINS_STAGING}/head"),
        ],
    );
    if applied.status == 3 {
        return Ok(Some(
            "Personal changed after its window's close — what ran on wrote to it — so it stays \
             as it is, and the sync takes it with the folder, overwriting nothing unasked"
                .to_string(),
        ));
    }
    if !applied.success() {
        bail!(
            "making Personal this folder's: {}",
            applied.stderr_utf8().trim()
        );
    }
    // The folder's record of a branch Personal no longer has goes too: the
    // fetch that follows does not prune, and the sync makes a branch for
    // every one it finds, so the branch just deleted would come back here.
    for (name, _) in git.refs_under(VM_BRANCH_NAMESPACE)? {
        let branch = &name[VM_BRANCH_NAMESPACE.len()..];
        if !branch.starts_with("agents/")
            && git.read_ref(&format!("refs/heads/{branch}"))?.is_none()
        {
            git.delete_ref(&name)?;
        }
    }
    // And the snapshot last fetched, of a Personal that is no more: kept
    // above, and not the last word on Personal's files from here on.
    let fetched = format!("{VM_SNAPSHOT_NAMESPACE}primary");
    if git.read_ref(&fetched)?.is_some() {
        git.delete_ref(&fetched)?;
    }
    // What was given is what the two agree on, so an edit made here since
    // it was taken goes to Personal as any edit does; judged by what they
    // had agreed on before, a file the win gave and the user then changed
    // had changed on both sides, and was asked about.
    let given = if dirty {
        git.read_ref(&snapshot_ref)?.unwrap_or(tip)
    } else {
        tip
    };
    git.record_given(given, &head)
        .context("recording what Personal was given")?;
    Ok(Some(format!(
        "Personal was made this folder's — {} at {}{} — since the VM was marked as holding \
         nothing this folder lacks; what it was is kept under {kept}",
        head.describe(),
        &tip_hex[..tip_hex.len().min(8)],
        if dirty {
            ", with the folder's uncommitted work"
        } else {
            ""
        }
    )))
}

/// What the folder's repository remembers of a checkout that is gone — its
/// repository exchanged for the folder's own (`crate::replaced`), or its VM
/// made anew — let go: the refs a fetch of the old one left, what was last
/// pushed to it, which a push it refused had marked as not to be tried
/// again, and the mark that says nothing has changed. A commit of the old
/// one's that no branch here has is kept first, under `refs/taste/kept`:
/// the two had diverged, and the ref about to go is all that holds it.
pub(crate) fn forget_checkout(peer: &Path, git: &taste_git::GitWorkspace) -> Result<()> {
    let mut held = git.refs_under(VM_BRANCH_NAMESPACE)?;
    held.retain(|(name, _)| !name[VM_BRANCH_NAMESPACE.len()..].starts_with("agents/"));
    if let Some(at) = git.read_ref(VM_HEAD)? {
        held.push((format!("{VM_BRANCH_NAMESPACE}HEAD"), at));
    }
    let mut kept = None;
    for (name, oid) in held {
        let only_there = git.git().text(&[
            "rev-list",
            "-n1",
            oid.as_str(),
            "--not",
            "--branches",
            "--glob=refs/taste/kept/*",
        ])?;
        if !only_there.is_empty() {
            let kept =
                kept.get_or_insert_with(|| format!("refs/taste/kept/placed-{}", kept_stamp()));
            git.set_ref(
                &format!("{kept}/{}", &name[VM_BRANCH_NAMESPACE.len()..]),
                oid,
            )?;
        }
    }
    if git.read_ref(VM_HEAD)?.is_some() {
        git.delete_ref(VM_HEAD)?;
    }
    set_quiet_mark(git, None);
    for namespace in [VM_BRANCH_NAMESPACE, VM_TAG_NAMESPACE, VM_SNAPSHOT_NAMESPACE] {
        for (name, _) in git.refs_under(namespace)? {
            git.delete_ref(&name)?;
        }
    }
    if let Ok(mark) = remotes_mark(peer) {
        let _ = std::fs::remove_file(mark);
    }
    Ok(())
}

/// Personal's last snapshot in the folder's repository `git`, kept under
/// `refs/taste/kept/snapshot` before something else takes its place, unless
/// it is there already, or the folder's own files are what it holds. The
/// last is the one last fetched: a pass that failed between its fetch and
/// its mirror had not taken it up, and the VM, whose work was all here, was
/// cleared (the sync's simulation, seed 1001530).
pub(crate) fn keep_last_snapshot(git: &taste_git::GitWorkspace) -> Result<()> {
    adopt_snapshot(git)?;
    const KEPT: &str = "refs/taste/kept/snapshot/";
    let Some(last) = git.read_ref(&taste_git::snapshot_ref("primary"))? else {
        return Ok(());
    };
    if git.refs_under(KEPT)?.iter().any(|(_, oid)| *oid == last) || git.files_are(last)? {
        return Ok(());
    }
    git.set_ref(&format!("{KEPT}primary-{}", kept_stamp()), last)
}

/// The time, for the name of something kept: a second of its own for each,
/// so two kept in one second are two.
pub(crate) fn kept_stamp() -> u64 {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    use std::sync::atomic::Ordering::SeqCst;
    let now = now_secs();
    LAST.try_update(SeqCst, SeqCst, |last| Some(now.max(last + 1)))
        .map_or(now, |last| now.max(last + 1))
}

pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn working_tree_id(peer: &Path) -> Result<Option<String>> {
    if taste_git::private::find_private(peer).is_some() {
        return Ok(None);
    }
    let index = std::env::temp_dir().join(format!(
        "taste-worktree-{}-{:x}.index",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    ));
    // The checkout's own way of it, so the same files are the same tree.
    let script = format!(
        "{}git read-tree HEAD && add_all git >&2 && git write-tree",
        taste_git::snapshot::ADD_ALL_FN
    );
    let out = std::process::Command::new("sh")
        .args(["-c", &script])
        .current_dir(peer)
        .env("GIT_INDEX_FILE", &index)
        .stdin(std::process::Stdio::null())
        .output();
    let _ = std::fs::remove_file(&index);
    let out = out.with_context(|| format!("reading {}'s files", peer.display()))?;
    if !out.status.success() {
        bail!(
            "reading {}'s files: {}",
            peer.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(Some(
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
    ))
}

/// Bring the checkout in the VM up to the folder's `branch`, which is
/// ahead of it: the user committed here with another tool.
///
/// **Most of the time nothing needs stashing.** The folder mirrors the
/// checkout, so at launch the checkout's working files are usually the
/// folder's exactly, and the commits the folder is ahead by are commits
/// of that very work — made here, on the host, while the checkout carried
/// it uncommitted. Stashing it around the fast-forward then left a stash
/// that could not apply over its own commits, one per relaunch: a pile of
/// "stashed" files that were all cruft (David, 2026-09-28). So when the
/// checkout's working tree is the folder's (`folder_tree`, the same id
/// computed on both sides), the branch simply moves to the folder's tip
/// with the files left as they are — which leaves exactly the folder's
/// own uncommitted changes showing, the state the mirror means. Only a
/// checkout whose files differ from the folder's takes the stash below.
///
/// A plain push into the checked-out branch is what
/// `receive.denyCurrentBranch=updateInstead` allows only when the
/// checkout's working tree is clean, and a checkout in use is seldom
/// clean — so the first launch after nine host-side commits refused with
/// "would not take them" (2026-09-21). Instead the branch is pushed to a
/// staging ref and the checkout fast-forwards to it ITSELF, its
/// uncommitted work stashed around the move and put back after, the way
/// `git pull --autostash` does. A stash that does not apply over the new
/// commits is kept — and the half-applied tree it would have left is put
/// back to the new commits, clean, so the checkout is not found strewn
/// with conflict markers nobody asked for (2026-09-21: a Conflicts row
/// and a stash both, from one sync); `Ok(Some(..))` says so, for the
/// note. A tree already carrying such leftovers from an earlier sync is
/// cleaned the same way first; a conflict of the user's own — unmerged
/// paths with no such stash, or a merge in progress — is refused by name,
/// with what to do. A branch that is not a fast-forward is left alone, an
/// error.
/// [`SYNC_SCRIPT`] with what it is run with.
fn sync_script() -> String {
    format!("{}{SYNC_SCRIPT}", taste_git::snapshot::ADD_ALL_FN)
}

/// What a branch arriving in the checkout brings with it: the folder's
/// working-tree id, for the move that keeps the checkout's files, and —
/// for a branch the folder rewrote — the tip the two last agreed on; or,
/// where the folder moved to another branch or commit, what Personal is on.
#[derive(Clone, Copy, Default)]
struct Arrival<'a> {
    folder_tree: Option<&'a str>,
    rewrite_from: Option<&'a str>,
    off: Option<&'a taste_git::mirror::Head>,
}

fn push_ahead_into_checkout(
    peer: &Path,
    vm: &Vm,
    keys: &Keys,
    files: &Files,
    path: &Path,
    to: &taste_git::mirror::Head,
    arrival: Arrival,
) -> Result<Option<String>> {
    use taste_git::mirror::Head;
    let Arrival {
        folder_tree,
        rewrite_from,
        off,
    } = arrival;
    let (staging, source, branch) = staged_as(to);
    push_to_guest(peer, vm, keys, path, &[&format!("+{source}:{staging}")])?;
    let script = sync_script();
    let out = files
        .exec(
            path,
            // The names ride as arguments, never spliced into the script: a
            // branch name may hold a quote, and this runs a shell.
            &[
                "sh".into(),
                "-c".into(),
                script,
                "taste-sync".into(),
                staging.clone(),
                branch,
                folder_tree.unwrap_or_default().to_string(),
                rewrite_from.unwrap_or_default().to_string(),
                off.map(Head::commitish).unwrap_or_default(),
            ],
        )
        .with_context(|| format!("moving Personal to {} in VM {}", to.describe(), vm.domain))?;
    match out.status {
        0 => Ok(None),
        4 => Ok(Some(out.stderr_utf8().trim().to_string())),
        _ => bail!("{}", out.stderr_utf8().trim()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The files service over a VM's directory at `mounted`, held to what
    /// its container may do ([`crate::keeper::in_the_vm_for_tests`]).
    fn in_the_vm(mounted: &Path) -> Files {
        Files::Remote(crate::keeper::Keeper::in_a_vm_for_tests(mounted))
    }

    /// A shell in the checkout at `checkout`, as the files service runs a
    /// script there.
    fn vm_sh(checkout: &Path) -> std::process::Command {
        let mut sh = crate::keeper::in_the_vm_for_tests("sh", checkout.parent().unwrap());
        sh.current_dir(checkout);
        sh
    }

    /// The two sides' excludes made one: the first time, everything either
    /// has; after, a line either added is in both and a line either took
    /// out is in neither.
    #[test]
    fn excludes_merge_by_line_against_what_was_agreed() {
        let template = "# git ls-files --others\n# *~\n";
        let agent = "# git ls-files --others\n# *~\n/*.apk\n/re/\n";
        // Never agreed: the union, the folder's order first.
        assert_eq!(merge_excludes(None, template, agent), agent);
        assert_eq!(
            merge_excludes(None, "", agent),
            "# git ls-files --others\n# *~\n/*.apk\n/re/\n"
        );
        assert_eq!(
            merge_excludes(None, "build/\n", "/*.apk\n"),
            "build/\n/*.apk\n"
        );
        // The same: nothing to do.
        assert_eq!(merge_excludes(Some(template), agent, agent), agent);
        // The folder took a line out since: it goes from both.
        assert_eq!(
            merge_excludes(Some(agent), "# git ls-files --others\n# *~\n/re/\n", agent),
            "# git ls-files --others\n# *~\n/re/\n"
        );
        // The checkout added one and the folder another: both kept.
        assert_eq!(
            merge_excludes(
                Some(template),
                "# git ls-files --others\n# *~\nout/\n",
                agent
            ),
            "# git ls-files --others\n# *~\nout/\n/*.apk\n/re/\n"
        );
        // A removal on one side and an addition on the other.
        assert_eq!(merge_excludes(Some("a\nb\n"), "a\n", "a\nb\nc\n"), "a\nc\n");
    }

    /// A rebase stopped on a conflict, and a merge stopped on one, are each
    /// seen as under way from what git leaves in the git directory, and
    /// nothing is once each is over.
    #[test]
    fn a_stopped_rebase_or_merge_is_an_operation_in_progress() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap()
        };
        let in_progress = || operation_in_progress(|name| root.join(".git").join(name).exists());
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "base\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-qm", "base"]);
        git(&["switch", "-qc", "topic"]);
        std::fs::write(root.join("a.txt"), "topic\n").unwrap();
        git(&["commit", "-qam", "topic"]);
        git(&["switch", "-q", "main"]);
        std::fs::write(root.join("a.txt"), "main\n").unwrap();
        git(&["commit", "-qam", "main"]);
        assert_eq!(in_progress(), None);

        git(&["switch", "-q", "topic"]);
        assert!(!git(&["rebase", "main"]).status.success(), "it stops");
        assert_eq!(in_progress(), Some("a rebase"));
        assert!(git(&["rebase", "--abort"]).status.success());
        assert_eq!(in_progress(), None);

        assert!(!git(&["merge", "main"]).status.success(), "it stops");
        assert_eq!(in_progress(), Some("a merge"));
        assert!(git(&["merge", "--abort"]).status.success());
        assert_eq!(in_progress(), None);
    }

    /// After a clean shutdown the folder wins whole: a Personal on the old
    /// history, with a branch the folder dropped, an edit, and an untracked
    /// file, is made the folder's rewritten history — the IDE's `agents/*`
    /// branch and the ignored build output left — and its old tip kept.
    #[test]
    fn the_folder_wins_whole_after_a_clean_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let sh = |cwd: &Path, script: &str, args: &[&str]| {
            vm_sh(cwd)
                .arg("-c")
                .arg(script)
                .arg("taste-folder-wins")
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap()
        };
        let personal = dir.path().join("personal");
        let folder = dir.path().join("folder");
        std::fs::create_dir_all(&personal).unwrap();
        git(&personal, &["init", "-q", "-b", "main"]);
        std::fs::write(personal.join(".gitignore"), "build/\n").unwrap();
        std::fs::write(personal.join("app.php"), "v1\npii\n").unwrap();
        git(&personal, &["add", "-A"]);
        git(&personal, &["commit", "-q", "-m", "import"]);
        git(&personal, &["branch", "old-only"]);
        git(&personal, &["branch", "agents/i-1"]);
        let old = git(&personal, &["rev-parse", "HEAD"]);

        // The folder: the same project rewritten, and a branch of its own.
        std::fs::create_dir_all(&folder).unwrap();
        git(&folder, &["init", "-q", "-b", "main"]);
        std::fs::write(folder.join(".gitignore"), "build/\n").unwrap();
        std::fs::write(folder.join("app.php"), "v1\n").unwrap();
        git(&folder, &["add", "-A"]);
        git(&folder, &["commit", "-q", "-m", "import, cleaned"]);
        git(&folder, &["branch", "feature"]);
        let tip = git(&folder, &["rev-parse", "HEAD"]);

        // Personal as a session left it: an edit, an untracked file, and
        // build output the ignore rules keep.
        std::fs::write(personal.join("app.php"), "edited\n").unwrap();
        std::fs::write(personal.join("scratch.txt"), "untracked\n").unwrap();
        std::fs::create_dir_all(personal.join("build")).unwrap();
        std::fs::write(personal.join("build/out"), "built\n").unwrap();

        let tree = git(&folder, &["rev-parse", "HEAD^{tree}"]);
        let same = format!("{}{SAME_AS_FOLDER_SCRIPT}", taste_git::snapshot::ADD_ALL_FN);
        assert!(!sh(&personal, &same, &["main", &tip, &tree])
            .status
            .success());

        // What the close's look saw of Personal, as it records it.
        let wins = format!(
            "{}{FOLDER_WINS_SCRIPT}",
            crate::disposable::worktree_tree_fn()
        );
        let seen_tree = |personal: &Path| {
            let out = sh(
                personal,
                &format!("{}worktree_tree .", crate::disposable::worktree_tree_fn()),
                &[],
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let seen = seen_tree(&personal);
        assert!(!seen.is_empty());
        // The push, as `give_checkout_the_folder` makes it.
        let push = || {
            git(
                &personal,
                &[
                    "fetch",
                    "-q",
                    folder.to_str().unwrap(),
                    &format!("+refs/heads/*:{FOLDER_WINS_STAGING}/heads/*"),
                ],
            )
        };

        // An agent that ran on after the close committed: the win is
        // refused, Personal left as it was, and the staging cleared.
        push();
        git(&personal, &["stash", "-q", "-u"]);
        std::fs::write(personal.join("shot.png"), "pixels\n").unwrap();
        git(&personal, &["add", "shot.png"]);
        git(&personal, &["commit", "-q", "-m", "the agent's commit"]);
        let committed = git(&personal, &["rev-parse", "HEAD"]);
        let refused = sh(
            &personal,
            &wins,
            &[
                "main",
                &tip,
                "refs/taste/kept/before-folder-0",
                &old,
                &seen,
                "",
                "",
            ],
        );
        assert_eq!(refused.status.code(), Some(3));
        assert_eq!(git(&personal, &["rev-parse", "main"]), committed);
        assert_eq!(git(&personal, &["for-each-ref", FOLDER_WINS_STAGING]), "");
        assert_eq!(
            git(&personal, &["for-each-ref", "refs/taste/kept"]),
            "",
            "nothing was kept, since nothing was moved"
        );
        // Back to as the close saw it, for the win.
        git(&personal, &["reset", "-q", "--hard", &old]);
        git(&personal, &["stash", "pop", "-q"]);
        let again = seen_tree(&personal);
        assert_eq!(again, seen, "{}", git(&personal, &["diff", &seen, &again]));

        push();
        let applied = sh(
            &personal,
            &wins,
            &[
                "main",
                &tip,
                "refs/taste/kept/before-folder-1",
                &old,
                &seen,
                "",
                "",
            ],
        );
        assert!(
            applied.status.success(),
            "{}",
            String::from_utf8_lossy(&applied.stderr)
        );

        assert_eq!(git(&personal, &["symbolic-ref", "--short", "HEAD"]), "main");
        assert_eq!(git(&personal, &["rev-parse", "main"]), tip);
        assert_eq!(git(&personal, &["rev-parse", "feature"]), tip);
        assert_eq!(
            git(
                &personal,
                &["rev-parse", "refs/taste/kept/before-folder-1/HEAD"]
            ),
            old
        );
        assert_eq!(
            git(
                &personal,
                &["show", "refs/taste/kept/before-folder-1/files:scratch.txt"]
            ),
            "untracked"
        );
        assert_eq!(
            git(
                &personal,
                &[
                    "rev-parse",
                    "refs/taste/kept/before-folder-1/heads/old-only"
                ]
            ),
            old
        );
        let branches = git(&personal, &["branch", "--format=%(refname:short)"]);
        assert!(!branches.contains("old-only"), "{branches}");
        assert!(branches.contains("agents/i-1"), "{branches}");
        assert_eq!(
            git(&personal, &["for-each-ref", FOLDER_WINS_STAGING]),
            "",
            "the staging is cleared"
        );
        assert_eq!(
            std::fs::read_to_string(personal.join("app.php")).unwrap(),
            "v1\n"
        );
        assert!(!personal.join("scratch.txt").exists());
        assert!(personal.join("build/out").exists(), "ignored output stays");
        assert_eq!(git(&personal, &["status", "--porcelain"]), "");
        assert!(sh(&personal, &same, &["main", &tip, &tree])
            .status
            .success());
    }

    /// A repository fresh from `git init` has nothing for the seed's
    /// patterns to match, and git refuses such a push outright; it is
    /// skipped instead, as is the remotes' pattern with no remote.
    #[test]
    fn a_push_of_patterns_that_match_nothing_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        assert!(!sends_anything(dir.path(), &PRIMARY_SEED_REFSPECS));
        assert!(!sends_anything(dir.path(), &[REMOTES_REFSPEC]));
        // A ref named outright is git's to judge.
        assert!(sends_anything(dir.path(), &["+refs/heads/main:refs/x"]));
        // What only an exclusion matches is still nothing.
        git(&["commit", "-q", "--allow-empty", "-m", "x"]);
        git(&["update-ref", "refs/taste/vm/main", "HEAD"]);
        assert!(!sends_anything(
            dir.path(),
            &["+refs/taste/*:refs/taste/*", "^refs/taste/vm/*"]
        ));
        assert!(sends_anything(dir.path(), &PRIMARY_SEED_REFSPECS));
        assert!(!sends_anything(dir.path(), &[REMOTES_REFSPEC]));
    }

    /// A submodule's name becomes one file name: plain names as they were
    /// (so a staging repository already made keeps its place), git's
    /// default path-shaped names with their slashes written out, and no
    /// name able to step out of the staging directory.
    #[test]
    fn a_submodule_name_stages_under_one_file_name() {
        assert_eq!(staging_name("amutablectl"), "amutablectl");
        assert_eq!(staging_name("Amutable-OS_v2.x"), "Amutable-OS_v2.x");
        assert_eq!(staging_name("ext/amutablectl"), "ext%2Famutablectl");
        assert_eq!(staging_name("../../etc"), "..%2F..%2Fetc");
        assert_eq!(
            staging_name("a%2Fb"),
            "a%252Fb",
            "an escape cannot be forged"
        );
        assert_eq!(staging_name("naïve"), "na%C3%AFve");
        for name in ["ext/a", "../x", "a/../../b"] {
            assert!(!staging_name(name).contains('/'), "{name}");
        }
    }

    /// A folder and its checkout, as `git` sees them, for the sync script.
    struct Pair {
        dir: PathBuf,
    }

    impl Pair {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("taste-sync-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("folder")).unwrap();
            let pair = Self { dir };
            pair.git("folder", &["init", "-q", "-b", "main"]);
            pair.write("folder", "a.txt", "one\n");
            pair.git("folder", &["add", "-A"]);
            pair.commit("folder", "first");
            let folder = pair.dir.join("folder").display().to_string();
            let checkout = pair.dir.join("checkout").display().to_string();
            pair.git(".", &["clone", "-q", &folder, &checkout]);
            pair
        }

        fn git(&self, side: &str, args: &[&str]) -> String {
            let out = std::process::Command::new("git")
                .current_dir(self.dir.join(side))
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }

        /// [`Pair::git`] where failing is an answer.
        fn try_git(&self, side: &str, args: &[&str]) -> Option<String> {
            let out = std::process::Command::new("git")
                .current_dir(self.dir.join(side))
                .args(args)
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
            out.status.success().then_some(said)
        }

        /// The folder's branch where the sync's push puts it.
        fn fetch_staging(&self) {
            let folder = self.dir.join("folder").display().to_string();
            self.git(
                "checkout",
                &["fetch", "-q", &folder, "+main:refs/taste/staging/main"],
            );
        }

        fn commit(&self, side: &str, message: &str) {
            self.git(side, &["commit", "-q", "-m", message]);
        }

        /// The folder's `branch` fetched into the checkout's staging ref,
        /// and Personal taken there off `from`; the script's exit status.
        fn switch(&self, branch: &str, from: &str) -> i32 {
            let folder = self.dir.join("folder").display().to_string();
            let staging = format!("refs/taste/staging/{branch}");
            self.git(
                "checkout",
                &["fetch", "-q", &folder, &format!("+{branch}:{staging}")],
            );
            vm_sh(&self.dir.join("checkout"))
                .args(["-c", &sync_script(), "taste-sync", &staging, branch])
                .args(["", "", from])
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap()
                .status
                .code()
                .unwrap_or(-1)
        }

        fn write(&self, side: &str, file: &str, text: &str) {
            std::fs::write(self.dir.join(side).join(file), text).unwrap();
        }

        /// The folder's tip fetched into the checkout's staging ref, and the
        /// script run there; its exit status.
        fn sync(&self) -> i32 {
            self.sync_rewrite("")
        }

        /// [`Self::sync`] for a branch the folder rewrote, from `agreed`.
        fn sync_rewrite(&self, agreed: &str) -> i32 {
            self.sync_with(agreed, "")
        }

        /// The sync, told what the folder has sent since the two last
        /// agreed (`sent_lines`'s format).
        fn sync_with(&self, agreed: &str, sent: &str) -> i32 {
            self.fetch_staging();
            let tree = working_tree_id(&self.dir.join("folder"))
                .unwrap()
                .unwrap_or_default();
            let out = vm_sh(&self.dir.join("checkout"))
                .args([
                    "-c",
                    &sync_script(),
                    "taste-sync",
                    "refs/taste/staging/main",
                    "main",
                    &tree,
                    agreed,
                    sent,
                ])
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                // As in the keeper the script runs in, where the system's
                // temporary directory cannot be written: nothing it does
                // may lean on one.
                .env("TMPDIR", "/nonexistent/taste-keeper-has-no-tmp")
                .output()
                .unwrap();
            out.status.code().unwrap_or(-1)
        }

        fn stashes(&self) -> usize {
            self.git("checkout", &["stash", "list"]).lines().count()
        }
    }

    impl Drop for Pair {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// The folder's first commit, into a checkout whose branch has none:
    /// the branch made there at it, each of its files the checkout lacks
    /// written, a version of the checkout's own kept as a change, and an
    /// untracked file of its own left alone — nothing read as deleted.
    #[test]
    fn a_first_commit_arrives_whole_where_the_branch_has_none() {
        let dir = std::env::temp_dir().join(format!("taste-sync-unborn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("folder")).unwrap();
        std::fs::create_dir_all(dir.join("checkout")).unwrap();
        let pair = Pair { dir };
        pair.git("folder", &["init", "-q", "-b", "main"]);
        pair.git("checkout", &["init", "-q", "-b", "main"]);
        pair.write("folder", "a.txt", "one\n");
        pair.write("folder", "b.txt", "the folder's\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "first");
        pair.write("checkout", "b.txt", "the checkout's\n");
        pair.write("checkout", "mine.txt", "untracked\n");
        assert_eq!(pair.sync(), 0);
        assert_eq!(
            pair.git("checkout", &["rev-parse", "main"]),
            pair.git("folder", &["rev-parse", "main"])
        );
        assert_eq!(
            std::fs::read_to_string(pair.dir.join("checkout/a.txt")).unwrap(),
            "one\n"
        );
        assert_eq!(
            std::fs::read_to_string(pair.dir.join("checkout/b.txt")).unwrap(),
            "the checkout's\n"
        );
        assert_eq!(
            // Trimmed, as `Pair::git` gives it: " M b.txt" first.
            pair.git("checkout", &["status", "--porcelain"]),
            "M b.txt\n?? mine.txt"
        );
    }

    #[test]
    fn work_committed_in_the_folder_moves_the_checkout_without_a_stash() {
        let pair = Pair::new("same");
        // The checkout carries the work, mirrored, uncommitted …
        pair.write("checkout", "a.txt", "two\n");
        pair.write("checkout", "new.txt", "fresh\n");
        // … and the folder commits it, with more of the same work on top,
        // also mirrored.
        pair.write("folder", "a.txt", "two\n");
        pair.write("folder", "new.txt", "fresh\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "the work");
        pair.write("folder", "a.txt", "three\n");
        pair.write("checkout", "a.txt", "three\n");
        assert_eq!(pair.sync(), 0);
        assert_eq!(
            pair.stashes(),
            0,
            "the sync stashed work the folder committed"
        );
        assert_eq!(
            pair.git("checkout", &["rev-parse", "HEAD"]),
            pair.git("folder", &["rev-parse", "HEAD"])
        );
        // What shows as uncommitted is the folder's own uncommitted change.
        assert_eq!(pair.git("checkout", &["status", "--porcelain"]), "M a.txt");
    }

    /// The whole sync, both ways, against a stand-in ssh that runs git's far
    /// end on this machine: what a test of the sync as the IDE runs it
    /// needs — the pair, its stand-in VM, and a pass.
    struct Whole {
        pair: Pair,
        vm: Vm,
        keys: Keys,
        /// How the checkout is reached: on this disk, or by the files
        /// service.
        files: Files,
    }

    impl Whole {
        fn new(name: &str) -> Self {
            let pair = Pair::new(name);
            pair.git(
                "checkout",
                &["config", "receive.denyCurrentBranch", "updateInstead"],
            );
            let ssh = pair.dir.join("ssh");
            std::fs::write(
                &ssh,
                "#!/bin/sh\nfor last; do :; done\nexec sh -c \"$last\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            let keys = Keys::at(pair.dir.join("keys")).with_ssh_for_tests(&ssh);
            let vm = Vm {
                domain: "test".into(),
                ssh: crate::provision::SshAddr::Loopback(22),
                workspace_root: pair.dir.join("folder"),
                state: crate::provision::VmState::Running,
                cloud: None,
            };
            let files = in_the_vm(&pair.dir);
            Whole {
                pair,
                vm,
                keys,
                files,
            }
        }

        fn pass(&self, step: &str) -> PeerSync {
            sync_primary_peer_with(
                &self.pair.dir.join("folder"),
                &self.vm,
                &self.keys,
                &self.files,
                &self.pair.dir.join("checkout"),
                None,
                &|_, _, _| {},
                &|_| {},
            )
            .unwrap_or_else(|e| panic!("{step}: {e:#}"))
        }

        /// Passes until one writes nothing, as the watchers would run them;
        /// the last one's account.
        fn settle(&self, step: &str) -> PeerSync {
            for n in 0..6 {
                let pass = self.pass(&format!("{step}, pass {n}"));
                if pass.sent == 0 && pass.received == 0 && pass.missed == 0 && !pass.pushed {
                    return pass;
                }
            }
            panic!("{step}: still writing after six passes");
        }

        /// The passes one change sets off, as the supervisor runs them: a
        /// pass, and the passes it goes again for straight away
        /// (`Supervisor::sync_primary_blocking`), up to two more.
        fn round(&self, step: &str) {
            for n in 0..3 {
                let pass = self.pass(&format!("{step}, pass {n}"));
                if pass.missed == 0 && !pass.pushed && !pass.rules_moved {
                    return;
                }
            }
        }

        fn read(&self, p: &str) -> Option<String> {
            std::fs::read_to_string(self.pair.dir.join(p)).ok()
        }
    }

    /// The folder's git made again in `format`, its files as they are and
    /// committed whole when `commit`.
    fn remake(pair: &Pair, side: &str, format: &str, commit: bool) {
        std::fs::remove_dir_all(pair.dir.join(side).join(".git")).unwrap();
        pair.git(
            side,
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={format}"),
            ],
        );
        if commit {
            pair.git(side, &["add", "-A"]);
            pair.commit(side, "Initial implementation");
        }
    }

    /// The one repository of Personal's kept on this machine for `whole`.
    fn kept_repository(whole: &Whole) -> PathBuf {
        let dir = taste_core::environment::env_dir(
            &whole.vm.workspace_root,
            &taste_core::environment::EnvironmentId::primary(),
        )
        .join("replaced");
        let kept: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        kept[0].clone()
    }

    /// The folder's `.git` made again in git's other object format — hetchy,
    /// 2026-12-24 — which git can push nothing from into Personal's, nor
    /// fetch: the next pass gives Personal the folder's repository and
    /// files, keeps Personal's old repository with everything only it had,
    /// leaves what Personal ignores, and the two sync both ways after.
    /// Through the files service as it runs in the VM, whose git is given an
    /// attribute source named in the repository's own format.
    #[test]
    fn a_folder_whose_repository_was_replaced_gives_personal_the_new_one() {
        for (from, to) in [("sha1", "sha256"), ("sha256", "sha1")] {
            let whole = Whole::new(&format!("replaced-{to}"));
            let _ = std::fs::remove_dir_all(taste_core::environment::env_dir(
                &whole.vm.workspace_root,
                &taste_core::environment::EnvironmentId::primary(),
            ));
            let pair = &whole.pair;
            if from == "sha256" {
                remake(pair, "folder", from, true);
                std::fs::remove_dir_all(pair.dir.join("checkout")).unwrap();
                pair.git(".", &["clone", "-q", "folder", "checkout"]);
                pair.git(
                    "checkout",
                    &["config", "receive.denyCurrentBranch", "updateInstead"],
                );
            }
            pair.write("folder", ".gitignore", "build/\nlocal.env\n");
            pair.write("folder", "same.txt", "same\n");
            pair.write("folder", "gone.txt", "gone\n");
            std::fs::create_dir_all(pair.dir.join("folder/old dir")).unwrap();
            pair.write("folder", "old dir/deep.txt", "deep\n");
            pair.git("folder", &["add", "-A"]);
            pair.commit("folder", "more");
            whole.settle("agreed");
            assert_eq!(whole.read("checkout/gone.txt").as_deref(), Some("gone\n"));

            // Only Personal's: a stash, a commit, an edit, an untracked
            // file, build output, and a file it ignores.
            pair.git("checkout", &["config", "user.name", "Someone"]);
            pair.write("checkout", "a.txt", "stashed\n");
            pair.git("checkout", &["stash", "-q"]);
            let stash = pair.git("checkout", &["rev-parse", "stash@{0}"]);
            pair.write("checkout", "agent.txt", "the agent's\n");
            pair.git("checkout", &["add", "agent.txt"]);
            pair.commit("checkout", "the agent's commit");
            let agents = pair.git("checkout", &["rev-parse", "HEAD"]);
            pair.write("checkout", "a.txt", "edited in Personal\n");
            pair.write("checkout", "scratch.txt", "untracked\n");
            pair.write("checkout", "local.env", "Personal's own\n");
            std::fs::create_dir_all(pair.dir.join("checkout/build")).unwrap();
            pair.write("checkout", "build/out", "built\n");
            let written = |p: &str| {
                std::fs::metadata(pair.dir.join(p))
                    .unwrap()
                    .modified()
                    .unwrap()
            };
            let same = written("checkout/same.txt");

            // The folder: a new repository, a file it no longer has, one
            // Personal ignored, and work not committed.
            std::fs::remove_file(pair.dir.join("folder/gone.txt")).unwrap();
            std::fs::remove_dir_all(pair.dir.join("folder/old dir")).unwrap();
            pair.write("folder", ".gitignore", "build/\n");
            pair.write("folder", "local.env", "the folder's\n");
            remake(pair, "folder", to, true);
            pair.git("folder", &["branch", "feature"]);
            let tip = pair.git("folder", &["rev-parse", "HEAD"]);
            pair.git("folder", &["update-ref", "refs/remotes/origin/main", &tip]);
            pair.write("folder", "a.txt", "edited in the folder\n");
            pair.write("folder", "fresh.txt", "not committed\n");

            let pass = whole.pass("the folder's repository replaced");
            let said = pass.repaired.expect("it says what it did");
            assert!(said.contains("Personal took yours"), "{said}");
            assert!(pass.conflicts.is_empty(), "{:?}", pass.conflicts);
            let last = whole.settle("after");
            assert!(last.conflicts.is_empty() && last.repaired.is_none());

            let there = |args: &[&str]| pair.git("checkout", args);
            assert_eq!(there(&["rev-parse", "--show-object-format"]), to);
            assert_eq!(there(&["symbolic-ref", "HEAD"]), "refs/heads/main");
            assert_eq!(
                there(&["rev-parse", "main", "feature"]),
                format!("{tip}\n{tip}")
            );
            assert_eq!(there(&["rev-parse", "refs/remotes/origin/main"]), tip);
            assert_eq!(there(&["config", "user.name"]), "Someone");
            assert_eq!(
                there(&["config", "receive.denyCurrentBranch"]),
                "updateInstead"
            );
            assert_eq!(there(&["status", "--porcelain"]), "M a.txt\n?? fresh.txt");
            there(&["fsck", "--strict"]);
            for (file, text) in [
                ("a.txt", Some("edited in the folder\n")),
                ("fresh.txt", Some("not committed\n")),
                ("local.env", Some("the folder's\n")),
                ("same.txt", Some("same\n")),
                ("build/out", Some("built\n")),
                ("gone.txt", None),
                ("agent.txt", None),
                ("scratch.txt", None),
            ] {
                assert_eq!(
                    whole.read(&format!("checkout/{file}")).as_deref(),
                    text,
                    "{file}"
                );
            }
            assert!(!pair.dir.join("checkout/old dir").exists());
            assert!(!pair.dir.join("checkout.git.placing").exists());
            assert_eq!(written("checkout/same.txt"), same, "written again");
            assert_eq!(
                pair.git("folder", &["status", "--porcelain"]),
                "M a.txt\n?? fresh.txt",
                "the folder is as it was"
            );
            assert_eq!(pair.git("folder", &["rev-parse", "HEAD"]), tip);

            // Everything only Personal had is on this machine.
            let kept = kept_repository(&whole);
            let kept = kept.to_str().unwrap();
            let in_kept = |args: &[&str]| {
                let mut argv = vec!["-C", kept];
                argv.extend(args);
                pair.git(".", &argv)
            };
            in_kept(&["fsck", "--strict"]);
            assert_eq!(in_kept(&["rev-parse", "--show-object-format"]), from);
            assert_eq!(in_kept(&["rev-parse", "main"]), agents);
            assert_eq!(in_kept(&["rev-parse", "refs/taste/stashes/0000"]), stash);
            let snapshot = "refs/taste/snapshot/primary";
            for (at, text) in [
                (format!("{snapshot}:a.txt"), "edited in Personal"),
                (format!("{snapshot}:scratch.txt"), "untracked"),
                (format!("{snapshot}:gone.txt"), "gone"),
                ("refs/taste/kept/ignored:local.env".into(), "Personal's own"),
            ] {
                assert_eq!(in_kept(&["cat-file", "-p", &at]), text, "{at}");
            }

            // And they sync, both ways, as any two do.
            pair.write("checkout", "same.txt", "from Personal\n");
            pair.write("folder", "fresh.txt", "from the folder\n");
            whole.settle("both changed");
            assert_eq!(
                whole.read("folder/same.txt").as_deref(),
                Some("from Personal\n")
            );
            assert_eq!(
                whole.read("checkout/fresh.txt").as_deref(),
                Some("from the folder\n")
            );
        }
    }

    /// A folder made again with nothing committed yet gives Personal that:
    /// the files, on a branch with no commit.
    #[test]
    fn a_folder_replaced_before_its_first_commit_is_personals_too() {
        let whole = Whole::new("replaced-unborn");
        let pair = &whole.pair;
        whole.settle("agreed");
        remake(pair, "folder", "sha256", false);
        pair.write("folder", "a.txt", "started over\n");
        whole.pass("replaced");
        whole.settle("after");
        assert_eq!(
            pair.git("checkout", &["rev-parse", "--show-object-format"]),
            "sha256"
        );
        assert_eq!(
            whole.read("checkout/a.txt").as_deref(),
            Some("started over\n")
        );
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "first");
        whole.settle("the first commit");
        assert_eq!(
            pair.git("checkout", &["rev-parse", "main"]),
            pair.git("folder", &["rev-parse", "main"])
        );
        assert_eq!(pair.git("checkout", &["status", "--porcelain"]), "");
    }

    /// Personal never at a commit, and on another branch than the folder's,
    /// is put on the folder's though it was given a copy of it already: the
    /// commit arrives whole around the files there. A branch begun with no
    /// history on purpose is left as it is, and that is said.
    #[test]
    fn a_personal_never_at_a_commit_takes_the_folders_branch() {
        let whole = Whole::new("unborn-elsewhere");
        let pair = &whole.pair;
        whole.settle("agreed");
        remake(pair, "folder", "sha1", false);
        pair.write("folder", "a.txt", "started over\n");
        let checkout = pair.dir.join("checkout");
        std::fs::remove_dir_all(checkout.join(".git")).unwrap();
        pair.git("checkout", &["init", "-q", "-b", "topic"]);
        pair.write("checkout", "a.txt", "started over\n");
        pair.write("checkout", "mine.txt", "the agent's\n");
        let git = taste_git::GitWorkspace::discover(&pair.dir.join("folder")).unwrap();
        git.forget_agreement().unwrap();
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "first");
        let folder = pair.dir.join("folder").display().to_string();
        pair.git(
            "checkout",
            &["fetch", "-q", &folder, "main:refs/heads/main"],
        );
        whole.settle("on one branch");
        for side in ["folder", "checkout"] {
            assert_eq!(pair.git(side, &["symbolic-ref", "--short", "HEAD"]), "main");
            assert_eq!(
                whole.read(&format!("{side}/mine.txt")).as_deref(),
                Some("the agent's\n"),
                "{side}"
            );
        }
        assert_eq!(
            pair.git("checkout", &["rev-parse", "HEAD"]),
            pair.git("folder", &["rev-parse", "HEAD"])
        );

        pair.git("checkout", &["switch", "-q", "--orphan", "pages"]);
        let last = whole.pass("begun on purpose");
        assert!(last.note.unwrap().contains("Personal is on pages"));
        assert_eq!(
            pair.git("checkout", &["symbolic-ref", "--short", "HEAD"]),
            "pages"
        );
    }

    /// A submodule taken out of the folder before anything was recorded of
    /// what the two hold is taken out of Personal too, and one changed there
    /// is said.
    #[test]
    fn a_submodule_taken_out_before_the_first_record_is_taken_out_there_too() {
        for changed in [false, true] {
            let whole = Whole::new(&format!("taken-out-first-{changed}"));
            let pair = &whole.pair;
            whole.with_a_submodule();
            let git = taste_git::GitWorkspace::discover(&pair.dir.join("folder")).unwrap();
            git.forget_agreement().unwrap();
            if changed {
                pair.write("checkout/tpl", "lib.txt", "the agent's\n");
                pair.git("checkout/tpl", &["add", "-A"]);
                pair.commit("checkout/tpl", "there");
            }
            pair.git("folder", &["rm", "-q", "-f", "tpl"]);
            let last = whole.settle("taken out");
            let there = pair.dir.join("checkout/tpl/.git").exists();
            assert_eq!(there, changed);
            assert_eq!(
                last.note
                    .is_some_and(|n| n.contains("the submodule tpl was taken out here")),
                changed
            );
        }
    }

    /// The folder's win as it is made in the VM, through the files
    /// service: a folder whose history was rewritten since a clean close
    /// takes Personal whole, held to what the close's look saw of it.
    #[test]
    fn the_folders_win_lands_through_the_files_service() {
        let whole = Whole::new("win-served");
        let pair = &whole.pair;
        whole.settle("agreed");
        // The close's look runs over ssh, in the VM itself.
        let look = vm_sh(&pair.dir.join("checkout"))
            .args([
                "-c",
                &format!("{}worktree_tree .", crate::disposable::worktree_tree_fn()),
            ])
            .output()
            .unwrap();
        let seen = crate::disposable::Seen {
            head: pair.git("checkout", &["rev-parse", "HEAD"]),
            tree: String::from_utf8_lossy(&look.stdout).trim().to_string(),
        };
        assert_eq!(seen.tree.len(), 40, "{look:?}");
        remake(pair, "folder", "sha1", false);
        pair.write("folder", "a.txt", "rewritten\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "started over");
        pair.write("folder", "b.txt", "not committed\n");
        let done = give_checkout_the_folder(
            &pair.dir.join("folder"),
            &whole.vm,
            &whole.keys,
            &whole.files,
            &pair.dir.join("checkout"),
            &seen,
            &|_| {},
        )
        .unwrap()
        .expect("it did something");
        assert!(
            done.starts_with("Personal was made this folder's"),
            "{done}"
        );
        assert_eq!(
            pair.git("checkout", &["rev-parse", "HEAD"]),
            pair.git("folder", &["rev-parse", "HEAD"])
        );
        assert_eq!(whole.read("checkout/a.txt").as_deref(), Some("rewritten\n"));
        assert_eq!(pair.git("checkout", &["status", "--porcelain"]), "?? b.txt");
        // What it gave is what the two agree on: an edit since is the
        // folder's alone, and no conflict.
        pair.write("folder", "a.txt", "edited since\n");
        pair.write("folder", "b.txt", "this too\n");
        let after = whole.settle("after");
        assert!(after.conflicts.is_empty(), "{after:?}");
        assert_eq!(
            whole.read("checkout/a.txt").as_deref(),
            Some("edited since\n")
        );
        assert_eq!(whole.read("checkout/b.txt").as_deref(), Some("this too\n"));
    }

    /// After a clean close, the folder's win over a Personal of the other
    /// format is the same exchange, made at the bring-up.
    #[test]
    fn the_folders_win_replaces_a_repository_it_cannot_push_to() {
        let whole = Whole::new("replaced-win");
        let pair = &whole.pair;
        whole.settle("agreed");
        let seen = crate::disposable::Seen {
            head: pair.git("checkout", &["rev-parse", "HEAD"]),
            tree: String::new(),
        };
        remake(pair, "folder", "sha256", true);
        let done = give_checkout_the_folder(
            &pair.dir.join("folder"),
            &whole.vm,
            &whole.keys,
            &whole.files,
            &pair.dir.join("checkout"),
            &seen,
            &|_| {},
        )
        .unwrap()
        .expect("it did something");
        assert!(
            done.contains("SHA-256, where Personal's was SHA-1"),
            "{done}"
        );
        assert_eq!(
            pair.git("checkout", &["rev-parse", "HEAD"]),
            pair.git("folder", &["rev-parse", "HEAD"])
        );
        whole.settle("after");
    }

    /// What a close's look at Personal records of it, in the VM itself.
    fn seen_of(pair: &Pair) -> crate::disposable::Seen {
        let look = vm_sh(&pair.dir.join("checkout"))
            .arg("-c")
            .arg(format!(
                "{}worktree_tree .",
                crate::disposable::worktree_tree_fn()
            ))
            .output()
            .unwrap();
        assert!(look.status.success(), "{look:?}");
        crate::disposable::Seen {
            head: pair.git("checkout", &["rev-parse", "HEAD"]),
            tree: String::from_utf8_lossy(&look.stdout).trim().to_string(),
        }
    }

    impl Whole {
        /// The folder's win, over Personal as `seen`.
        fn win(&self, seen: &crate::disposable::Seen) -> Result<Option<String>> {
            give_checkout_the_folder(
                &self.pair.dir.join("folder"),
                &self.vm,
                &self.keys,
                &self.files,
                &self.pair.dir.join("checkout"),
                seen,
                &|_| {},
            )
        }

        /// Personal's VM cleared for room, and its checkout placed anew from
        /// the folder, as the next launch places it.
        fn place_anew(&self) {
            std::fs::remove_dir_all(self.pair.dir.join("checkout")).unwrap();
            crate::registry::seed_primary(
                &self.pair.dir.join("folder"),
                &self.vm,
                &self.keys,
                &self.files,
                &self.pair.dir.join("checkout"),
                &self.pair.dir,
                &|_| {},
                &mut |_| {},
            )
            .unwrap_or_else(|e| panic!("placing Personal: {e:#}"));
        }

        /// A submodule `tpl` added in the folder, and on both sides once
        /// this returns.
        fn with_a_submodule(&self) {
            let pair = &self.pair;
            pair.git(".", &["init", "-q", "-b", "main", "sub"]);
            pair.write("sub", "lib.txt", "template\n");
            pair.git("sub", &["add", "-A"]);
            pair.commit("sub", "the template");
            let sub = pair.dir.join("sub").display().to_string();
            pair.git(
                "folder",
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "add",
                    "-q",
                    &sub,
                    "tpl",
                ],
            );
            pair.commit("folder", "add the template");
            self.settle("the submodule");
            assert_eq!(
                self.read("checkout/tpl/lib.txt").as_deref(),
                Some("template\n")
            );
        }
    }

    /// The folder's win stopped at each of its gits in turn, that git
    /// failing and that git killed with the whole script: made again, it
    /// ends where one nothing stopped does, and everything only Personal
    /// had is still in its files or kept under a ref. One stopped between
    /// the files and the folder's uncommitted work read as the agent having
    /// undone that work, and undid the folder's to match (2026-12-24).
    #[test]
    fn the_folders_win_stopped_at_any_of_its_gits_is_finished_later() {
        let mounted = std::env::temp_dir().join("taste-sync-win-stops");
        std::fs::create_dir_all(&mounted).unwrap();
        let files = Files::Remote(crate::keeper::Keeper::in_a_vm_for_tests(&mounted));
        // What Personal alone had: its edits, a branch, and files its own
        // rules ignored, one where the folder has a file and one the folder
        // does not ignore.
        const HELD: [&str; 5] = [
            "agent: edited",
            "agent: untracked",
            "agent: on a branch",
            "agent: ignored, and the folder's too",
            "agent: ignored here alone",
        ];
        let run = |stop: Option<(usize, Stop)>| {
            let mut whole = Whole::new(&format!(
                "win-stops/{}",
                stop.map_or("none".into(), |(n, how)| format!("{n}-{how:?}"))
            ));
            whole.files = files.clone();
            let pair = &whole.pair;
            whole.settle("agreed");
            pair.git("checkout", &["switch", "-q", "-c", "only-there"]);
            pair.write("checkout", "there.txt", "agent: on a branch\n");
            pair.git("checkout", &["add", "-A"]);
            pair.commit("checkout", "there");
            pair.git("checkout", &["switch", "-q", "main"]);
            pair.write("checkout", ".gitignore", "alone.log\nboth.log\n");
            pair.write("checkout", "a.txt", "agent: edited\n");
            pair.write("checkout", "b.txt", "agent: untracked\n");
            pair.write(
                "checkout",
                "both.log",
                "agent: ignored, and the folder's too\n",
            );
            pair.write("checkout", "alone.log", "agent: ignored here alone\n");
            let seen = seen_of(pair);
            remake(pair, "folder", "sha1", false);
            pair.write("folder", "a.txt", "started over\n");
            pair.write("folder", "both.log", "the folder's\n");
            pair.git("folder", &["add", "-A"]);
            pair.commit("folder", "started over");
            pair.git("folder", &["branch", "feature"]);
            pair.write("folder", "a.txt", "not committed\n");
            pair.write("folder", "c.txt", "nor this\n");
            let mut left = 0;
            // The script, as the win runs it but for the git that stops.
            if stop.is_some() || !whole.pair.dir.join("bin").exists() {
                let git = taste_git::GitWorkspace::discover(&pair.dir.join("folder")).unwrap();
                let snapshot = taste_git::snapshot_ref("primary");
                git.snapshot_worktree(&snapshot).unwrap();
                push_to_guest(
                    &pair.dir.join("folder"),
                    &whole.vm,
                    &whole.keys,
                    &pair.dir.join("checkout"),
                    &[
                        &format!("+refs/heads/*:{FOLDER_WINS_STAGING}/heads/*"),
                        &format!("+{snapshot}:{snapshot}"),
                    ],
                )
                .unwrap();
                let bin = pair.dir.join("bin");
                let count = pair.dir.join("count");
                std::fs::create_dir_all(&bin).unwrap();
                crate::sync_sim::a_git_that_stops(&bin.join("git"));
                let at = stop.map_or(-1, |(n, _)| n as i64);
                std::fs::write(&count, format!("{at}\n")).unwrap();
                let wins = format!(
                    "{}{FOLDER_WINS_SCRIPT}",
                    crate::disposable::worktree_tree_fn()
                );
                let mut sh = crate::keeper::in_the_vm_for_tests("setsid", &pair.dir);
                sh.current_dir(pair.dir.join("checkout"))
                    .args(["-w", "sh", "-c", &wins, "taste-folder-wins", "main"])
                    .arg(pair.git("folder", &["rev-parse", "HEAD"]))
                    .arg("refs/taste/kept/before-folder-1")
                    .args([&seen.head, &seen.tree, &snapshot])
                    .arg(taste_git::snapshot::restore_script(&snapshot, false).unwrap())
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@t")
                    .env(
                        "PATH",
                        format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
                    )
                    .env("TASTE_KILL_COUNT", &count);
                if stop.is_some_and(|(_, how)| how == Stop::Failed) {
                    sh.env("TASTE_GIT_FAILS", "1");
                }
                let out = sh.output().unwrap();
                assert!(stop.is_some() || out.status.success(), "{out:?}");
                left = std::fs::read_to_string(&count)
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
            }
            let worked_on = stop.is_some_and(|(_, how)| how == Stop::KilledAndWorkedOn);
            if worked_on {
                pair.write("checkout", "a.txt", "agent: after the stop\n");
                pair.write("checkout", "new.txt", "agent: after it, too\n");
            }
            // Made again, as the next pass makes one that is still owed.
            let again = whole.win(&seen);
            if !worked_on {
                if let Err(e) = &again {
                    panic!("stopped at {stop:?}, made again: {e:#}");
                }
            }
            let mut all = String::new();
            for file in std::fs::read_dir(pair.dir.join("checkout")).unwrap() {
                let file = file.unwrap().path();
                if worked_on && file.is_file() {
                    all += &std::fs::read_to_string(file).unwrap();
                }
            }
            for name in pair
                .git(
                    "checkout",
                    // Its branches as well, where the win gave way to an
                    // agent that worked on.
                    &[
                        "for-each-ref",
                        "--format=%(refname)",
                        "refs/taste/kept",
                        if worked_on {
                            "refs/heads"
                        } else {
                            "refs/taste/kept"
                        },
                    ],
                )
                .lines()
            {
                for path in pair
                    .git("checkout", &["ls-tree", "-r", "--name-only", name])
                    .lines()
                {
                    all += &pair.git("checkout", &["cat-file", "-p", &format!("{name}:{path}")]);
                    all.push('\n');
                }
            }
            // Its own edit of a.txt, the agent wrote over.
            let held = HELD.iter().skip(usize::from(worked_on));
            let after = ["agent: after the stop", "agent: after it, too"];
            for held in held.chain(after.iter().filter(|_| worked_on)) {
                assert!(
                    all.contains(held),
                    "stopped at {stop:?}, {:?}: {held:?} is gone\n{all}",
                    again.as_ref().err()
                );
            }
            let checkout = pair.dir.join("checkout");
            let mut stray: Vec<String> = std::fs::read_dir(checkout.join(".git"))
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("taste-folder-wins"))
                .collect();
            stray.sort();
            let state = (
                pair.git("checkout", &["status", "--porcelain"]),
                pair.git(
                    "checkout",
                    &[
                        "for-each-ref",
                        "--format=%(refname) %(tree)",
                        "refs/heads",
                        FOLDER_WINS_STAGING,
                    ],
                ),
                [
                    "a.txt",
                    "b.txt",
                    "c.txt",
                    "both.log",
                    "alone.log",
                    ".gitignore",
                ]
                .map(|f| std::fs::read_to_string(checkout.join(f)).ok()),
                stray,
            );
            if worked_on {
                return (state, left);
            }
            whole.settle(&format!("after one stopped at {stop:?}"));
            assert_eq!(
                whole.read("folder/a.txt").as_deref(),
                Some("not committed\n"),
                "stopped at {stop:?}"
            );
            assert_eq!(whole.read("folder/c.txt").as_deref(), Some("nor this\n"));
            (state, left)
        };
        let (undisturbed, left) = run(None);
        assert_eq!(undisturbed.2[0].as_deref(), Some("not committed\n"));
        assert_eq!(undisturbed.2[1], None);
        assert_eq!(undisturbed.2[3].as_deref(), Some("the folder's\n"));
        assert_eq!(undisturbed.2[4], None);
        let gits = (-1 - left) as usize;
        assert!(gits > 20, "{gits} gits");
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| loop {
                    let at = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let hows = [Stop::Failed, Stop::Killed, Stop::KilledAndWorkedOn];
                    if at >= gits * hows.len() {
                        break;
                    }
                    let stop = (at / hows.len(), hows[at % hows.len()]);
                    let after = run(Some(stop)).0;
                    if stop.1 != Stop::KilledAndWorkedOn {
                        assert_eq!(after, undisturbed, "stopped at {stop:?}");
                    }
                });
            }
        });
        let _ = std::fs::remove_dir_all(&mounted);
    }

    /// A win that fails is owed still, and made by whoever asks next; the
    /// lock that failed it is a running git's, and one no git can hold, older
    /// than this machine's start, stops neither the win nor a pass.
    #[test]
    fn a_win_that_fails_is_owed_still_and_a_dead_gits_lock_stops_nothing() {
        let mut whole = Whole::new("win-owed");
        whole.vm.domain = "test-win-owed".into();
        let pair = &whole.pair;
        whole.settle("agreed");
        crate::disposable::came_back_clean(&whole.vm.domain, seen_of(pair));
        remake(pair, "folder", "sha1", false);
        pair.write("folder", "a.txt", "rewritten\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "started over");
        let owed = || {
            make_the_win_owed(
                &pair.dir.join("folder"),
                &whole.vm,
                &whole.keys,
                &whole.files,
                &pair.dir.join("checkout"),
                &|_| {},
            )
        };
        let lock = pair.dir.join("checkout/.git/index.lock");
        std::fs::write(&lock, "").unwrap();
        let said = format!("{:#}", owed().unwrap_err());
        assert!(said.contains("index.lock"), "{said}");
        assert!(lock.exists(), "a lock a git may hold is left");
        assert!(crate::disposable::returned_clean(&whole.vm.domain).is_some());

        let long_ago = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        let abandoned = |at: &Path| {
            let file = std::fs::File::create(at).unwrap();
            file.set_modified(long_ago).unwrap();
        };
        abandoned(&lock);
        assert!(owed().unwrap().is_some());
        assert!(!lock.exists());
        assert!(crate::disposable::returned_clean(&whole.vm.domain).is_none());
        assert!(owed().unwrap().is_none(), "made once");
        assert_eq!(whole.read("checkout/a.txt").as_deref(), Some("rewritten\n"));

        abandoned(&lock);
        abandoned(&pair.dir.join("checkout/.git/refs/heads/main.lock"));
        pair.write("folder", "a.txt", "and on\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "on");
        whole.settle("past the locks");
        assert_eq!(whole.read("checkout/a.txt").as_deref(), Some("and on\n"));
    }

    /// `.git` deleted and `git init` run again in the same format: no merge
    /// joins the two histories, so the folder's is the one kept, and
    /// Personal's is copied to this machine first. A folder cloned again
    /// shares its history, and is synced as any is.
    #[test]
    fn a_folder_made_again_in_the_same_format_gives_personal_the_new_one() {
        let whole = Whole::new("replaced-same");
        let pair = &whole.pair;
        let _ = std::fs::remove_dir_all(taste_core::environment::env_dir(
            &whole.vm.workspace_root,
            &taste_core::environment::EnvironmentId::primary(),
        ));
        whole.settle("agreed");
        let old = pair.git("checkout", &["rev-parse", "HEAD"]);
        pair.write("checkout", "b.txt", "agent: not committed\n");
        remake(pair, "folder", "sha1", true);
        let mut said = Vec::new();
        for n in 0..6 {
            let pass = whole.pass(&format!("replaced, pass {n}"));
            said.extend(pass.repaired);
        }
        assert!(
            said.iter()
                .any(|note| note.starts_with("Your folder's repository was replaced")),
            "{said:?}"
        );
        assert_eq!(
            pair.git("checkout", &["rev-parse", "HEAD"]),
            pair.git("folder", &["rev-parse", "HEAD"])
        );
        let kept = kept_repository(&whole);
        let git = taste_git::cli::Git::exactly(&kept, None);
        git.text(&["cat-file", "-e", &old]).unwrap();
        let files = git.text(&["for-each-ref", "--format=%(refname)"]).unwrap();
        assert!(
            files.lines().any(|name| git
                .text(&["show", &format!("{name}:b.txt")])
                .is_ok_and(|text| text.trim() == "agent: not committed")),
            "{files}"
        );

        // Cloned again, with a commit of its own: no replacement.
        let from = pair.dir.join("checkout").display().to_string();
        std::fs::remove_dir_all(pair.dir.join("folder")).unwrap();
        pair.git(".", &["clone", "-q", &from, "folder"]);
        pair.write("folder", "c.txt", "the clone's\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "on");
        whole.settle("cloned again");
        assert_eq!(
            whole.read("checkout/c.txt").as_deref(),
            Some("the clone's\n")
        );
        kept_repository(&whole);
    }

    /// What is kept of a Personal whose history was shallow is all of it:
    /// a fetch from a shallow repository leaves out, with a warning and an
    /// exit of 0, every branch it would have to move its own boundary for,
    /// and the copy was empty while the original went (2026-12-24).
    #[test]
    fn a_shallow_personal_is_kept_whole_before_it_is_replaced() {
        let whole = Whole::new("replaced-shallow");
        let pair = &whole.pair;
        let _ = std::fs::remove_dir_all(taste_core::environment::env_dir(
            &whole.vm.workspace_root,
            &taste_core::environment::EnvironmentId::primary(),
        ));
        for n in 0..3 {
            pair.write("folder", "a.txt", &format!("{n}\n"));
            pair.git("folder", &["add", "-A"]);
            pair.commit("folder", "on");
        }
        whole.settle("agreed");
        std::fs::remove_dir_all(pair.dir.join("checkout")).unwrap();
        let from = format!("file://{}", pair.dir.join("folder").display());
        pair.git(".", &["clone", "-q", "--depth=2", &from, "checkout"]);
        pair.git("checkout", &["switch", "-q", "-c", "work"]);
        pair.write("checkout", "w.txt", "agent: on a branch\n");
        pair.git("checkout", &["add", "-A"]);
        pair.commit("checkout", "work");
        pair.git("checkout", &["switch", "-q", "main"]);
        remake(pair, "folder", "sha256", true);
        whole.settle("replaced");
        let kept = kept_repository(&whole);
        let git = taste_git::cli::Git::exactly(&kept, None);
        assert_eq!(
            git.text(&["show", "work:w.txt"]).unwrap().trim(),
            "agent: on a branch"
        );
        assert_eq!(git.text(&["show", "main:a.txt"]).unwrap().trim(), "2");
    }

    /// Personal's `.git` made again by its agent, in the same format, over
    /// a folder that has made nothing of its own: a rewrite, and followed.
    #[test]
    fn a_folder_with_nothing_of_its_own_follows_a_personal_made_again() {
        let whole = Whole::new("personal-again");
        let pair = &whole.pair;
        whole.settle("agreed");
        pair.write("checkout", "a.txt", "agent: started over\n");
        remake(pair, "checkout", "sha1", true);
        whole.settle("made again");
        assert_eq!(
            pair.git("folder", &["rev-parse", "HEAD"]),
            pair.git("checkout", &["rev-parse", "HEAD"])
        );
        assert_eq!(
            whole.read("folder/a.txt").as_deref(),
            Some("agent: started over\n")
        );
    }

    /// A Personal whose history was cut short is one the folder cannot take
    /// a commit from, and what mends it is said: git leaves the branch out
    /// of the fetch, and calls that done.
    #[test]
    fn a_personal_cut_short_is_said_with_what_mends_it() {
        let whole = Whole::new("personal-shallow");
        let pair = &whole.pair;
        whole.settle("agreed");
        std::fs::remove_dir_all(pair.dir.join("checkout")).unwrap();
        pair.git(".", &["init", "-q", "-b", "main", "origin"]);
        for n in 0..3 {
            pair.write("origin", "a.txt", &format!("{n}\n"));
            pair.git("origin", &["add", "-A"]);
            pair.commit("origin", "on");
        }
        let origin = format!("file://{}", pair.dir.join("origin").display());
        pair.git(".", &["clone", "-q", "--depth=1", &origin, "checkout"]);
        let error = sync_primary_peer_with(
            &pair.dir.join("folder"),
            &whole.vm,
            &whole.keys,
            &whole.files,
            &pair.dir.join("checkout"),
            None,
            &|_, _, _| {},
            &|_| {},
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("--unshallow"), "{error:#}");
        assert_eq!(whole.read("folder/a.txt").as_deref(), Some("one\n"));
    }

    /// A folder cloned with `--depth` gives Personal its commits, at a
    /// placement and after: git takes one new shallow boundary a push, and
    /// refuses the rest.
    #[test]
    fn a_shallow_folder_places_and_pushes() {
        let whole = Whole::new("shallow-folder");
        let pair = &whole.pair;
        for n in 0..4 {
            pair.write("folder", "a.txt", &format!("{n}\n"));
            pair.git("folder", &["add", "-A"]);
            pair.commit("folder", "on");
            if n == 1 {
                pair.git("folder", &["branch", "other"]);
            }
        }
        pair.git(".", &["clone", "-q", "--bare", "folder", "origin"]);
        std::fs::remove_dir_all(pair.dir.join("folder")).unwrap();
        let origin = format!("file://{}", pair.dir.join("origin").display());
        pair.git(
            ".",
            &[
                "clone",
                "-q",
                "--depth=1",
                "--no-single-branch",
                &origin,
                "folder",
            ],
        );
        pair.git("folder", &["branch", "-q", "other", "origin/other"]);
        whole.place_anew();
        whole.settle("placed");
        for branch in ["main", "other"] {
            assert_eq!(
                pair.git("checkout", &["rev-parse", branch]),
                pair.git("folder", &["rev-parse", branch])
            );
        }
        pair.write("folder", "a.txt", "on from there\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "on from there");
        whole.settle("pushed");
        assert_eq!(
            whole.read("checkout/a.txt").as_deref(),
            Some("on from there\n")
        );
        pair.write("checkout", "a.txt", "and back\n");
        pair.git("checkout", &["add", "-A"]);
        pair.commit("checkout", "and back");
        whole.settle("fetched");
        assert_eq!(whole.read("folder/a.txt").as_deref(), Some("and back\n"));
    }

    /// A Personal made anew, its VM cleared for room, starts a record of its
    /// own. Under the old one's, everything the new one was not given read
    /// as deleted there, and the first pass deleted it from the user's
    /// folder: an uncommitted file in a submodule, and an ignored file that
    /// syncs anyway (the sync's simulation, 2026-12-24).
    #[test]
    fn nothing_here_is_deleted_for_a_personal_made_anew() {
        let whole = Whole::new("placed-anew");
        let pair = &whole.pair;
        whole.with_a_submodule();
        pair.write("folder", ".gitignore", "notes/\n");
        pair.write("folder", ".gitattributes", "notes/** taste-sync\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "the rules");
        std::fs::create_dir_all(pair.dir.join("folder/notes")).unwrap();
        pair.write("folder", "notes/n.txt", "ignored, and synced\n");
        pair.write("folder", "tpl/mine.txt", "in the submodule\n");
        pair.write("folder", "tpl/lib.txt", "edited in the submodule\n");
        pair.write("folder", "b.txt", "not committed\n");
        whole.settle("agreed");
        let all = [
            ("notes/n.txt", "ignored, and synced\n"),
            ("tpl/mine.txt", "in the submodule\n"),
            ("tpl/lib.txt", "edited in the submodule\n"),
            ("b.txt", "not committed\n"),
        ];
        let both = |when: &str| {
            for (path, text) in all {
                for side in ["folder", "checkout"] {
                    assert_eq!(
                        whole.read(&format!("{side}/{path}")).as_deref(),
                        Some(text),
                        "{side}/{path}, {when}"
                    );
                }
            }
        };
        both("agreed");
        whole.place_anew();
        whole.settle("placed anew");
        both("placed anew");
        // Personal as it was left at a clean close, with the folder's own
        // uncommitted work gone since: what the user took out stays out.
        std::fs::remove_file(pair.dir.join("folder/b.txt")).unwrap();
        whole.settle("taken out");
        whole.place_anew();
        whole.settle("placed again");
        assert_eq!(whole.read("folder/b.txt"), None);
        assert_eq!(whole.read("checkout/b.txt"), None);
        assert_eq!(
            whole.read("folder/tpl/mine.txt").as_deref(),
            Some("in the submodule\n")
        );
    }

    /// A submodule the agent added and committed arrives as git leaves one
    /// it has not cloned, an empty directory: with none there, the user's
    /// next `git add -A` took it out of the project.
    #[test]
    fn a_submodule_committed_in_personal_is_not_taken_out_by_the_next_commit_here() {
        let whole = Whole::new("sub-from-there");
        let pair = &whole.pair;
        whole.settle("agreed");
        pair.git(".", &["init", "-q", "-b", "main", "sub"]);
        pair.write("sub", "lib.txt", "template\n");
        pair.git("sub", &["add", "-A"]);
        pair.commit("sub", "the template");
        let sub = pair.dir.join("sub").display().to_string();
        let allow = ["-c", "protocol.file.allow=always"];
        let add = [&allow[..], &["submodule", "add", "-q", &sub, "libs/tpl"]].concat();
        pair.git("checkout", &add);
        pair.commit("checkout", "add the template");
        whole.settle("followed");
        assert!(pair.dir.join("folder/libs/tpl").is_dir());
        pair.git("folder", &["add", "-A"]);
        assert_eq!(pair.git("folder", &["status", "--porcelain"]), "");
    }

    /// A submodule taken out in the folder and not yet committed stays out
    /// of a Personal placed then, and of one the win makes the folder's.
    #[test]
    fn a_submodule_taken_out_here_stays_out_of_what_personal_is_given() {
        let whole = Whole::new("placed-without");
        let pair = &whole.pair;
        whole.with_a_submodule();
        let seen = seen_of(pair);
        pair.write("checkout", "tpl/lib.txt", "edited there\n");
        pair.git("folder", &["rm", "-q", "tpl"]);
        whole.win(&seen).unwrap();
        whole.settle("after the win");
        whole.place_anew();
        whole.settle("placed");
        for side in ["folder", "checkout"] {
            assert_eq!(whole.read(&format!("{side}/tpl/lib.txt")), None, "{side}");
        }
        assert!(pair
            .git("checkout", &["status", "--porcelain"])
            .contains("D"));
    }

    /// A folder on no branch is placed at its commit. Its HEAD was taken for
    /// a branch of that name.
    #[test]
    fn a_detached_folder_is_placed_at_its_commit() {
        let whole = Whole::new("placed-detached");
        let pair = &whole.pair;
        pair.git("folder", &["switch", "-q", "--detach"]);
        pair.write("folder", "a.txt", "on no branch\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "on no branch");
        whole.place_anew();
        assert_eq!(
            pair.git("checkout", &["rev-parse", "HEAD"]),
            pair.git("folder", &["rev-parse", "HEAD"])
        );
        assert!(pair
            .try_git("checkout", &["symbolic-ref", "-q", "HEAD"])
            .is_none());
        assert!(pair
            .try_git(
                "checkout",
                &["rev-parse", "-q", "--verify", "refs/heads/HEAD"]
            )
            .is_none());
        whole.settle("placed");
        assert_eq!(
            whole.read("folder/a.txt").as_deref(),
            Some("on no branch\n")
        );
    }

    /// A folder with a commit no branch has is not taken off it to follow
    /// Personal: said, and followed once a branch keeps it.
    #[test]
    fn a_commit_on_no_branch_is_not_left_behind() {
        let whole = Whole::new("on-no-branch");
        let pair = &whole.pair;
        whole.settle("agreed");
        pair.git("folder", &["switch", "-q", "--detach"]);
        pair.write("folder", "own.txt", "the user's\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "on no branch");
        let own = pair.git("folder", &["rev-parse", "HEAD"]);
        pair.git("checkout", &["switch", "-q", "-c", "agents-own"]);
        // With what they agreed on, and without, as a repository made again
        // leaves it.
        for agreed in [true, false] {
            if !agreed {
                taste_git::GitWorkspace::discover(&pair.dir.join("folder"))
                    .unwrap()
                    .forget_agreement()
                    .unwrap();
            }
            let note = whole.pass("apart").note.unwrap_or_default();
            assert!(note.contains(&own[..7]), "{agreed}: {note}");
            assert_eq!(pair.git("folder", &["rev-parse", "HEAD"]), own);
            assert_eq!(
                whole.read("folder/own.txt").as_deref(),
                Some("the user's\n")
            );
        }
        pair.git("folder", &["switch", "-q", "-c", "kept"]);
        whole.settle("kept on a branch");
        assert_eq!(pair.git("folder", &["rev-parse", "kept"]), own);
    }

    /// Two detached HEADs are ahead and behind as branches are: Personal
    /// follows the folder's commits, its uncommitted work with it, and a
    /// folder that merges what Personal made meanwhile is ahead, not apart.
    #[test]
    fn detached_heads_follow_as_branches_do() {
        let whole = Whole::new("detached-ahead");
        let pair = &whole.pair;
        whole.settle("agreed");
        pair.git("folder", &["switch", "-q", "--detach"]);
        whole.settle("both detached");
        let commit = |side: &str, name: &str| {
            pair.write(side, name, name);
            pair.git(side, &["add", name]);
            pair.commit(side, name);
        };
        let heads = |step: &str| {
            assert_eq!(
                pair.git("folder", &["rev-parse", "HEAD"]),
                pair.git("checkout", &["rev-parse", "HEAD"]),
                "{step}"
            );
            for side in ["folder", "checkout"] {
                assert!(
                    pair.try_git(side, &["symbolic-ref", "-q", "HEAD"])
                        .is_none(),
                    "{step}: {side}"
                );
            }
        };

        // Uncommitted work in Personal does not hold it where it is.
        pair.write("checkout", "a.txt", "agent: under way\n");
        commit("folder", "ahead");
        whole.settle("the folder ahead");
        heads("the folder ahead");
        for side in ["folder", "checkout"] {
            assert_eq!(
                whole.read(&format!("{side}/a.txt")).as_deref(),
                Some("agent: under way\n"),
                "{side}"
            );
        }

        // A commit on each side is said, and neither moves.
        commit("folder", "mine");
        commit("checkout", "theirs");
        let mine = pair.git("folder", &["rev-parse", "HEAD"]);
        let note = whole.pass("apart").note.unwrap_or_default();
        assert!(note.contains("move either to where the other is"), "{note}");
        assert_eq!(pair.git("folder", &["rev-parse", "HEAD"]), mine);

        // Merged here, as it says.
        pair.git("folder", &["stash", "-q"]);
        pair.git(
            "folder",
            &["merge", "-q", "--no-edit", "refs/taste/vm-head"],
        );
        pair.git("folder", &["stash", "pop", "-q"]);
        whole.settle("merged");
        heads("merged");
        assert_eq!(whole.read("checkout/mine").as_deref(), Some("mine"));
        assert_eq!(whole.read("folder/theirs").as_deref(), Some("theirs"));
    }

    /// And its last snapshot, fetched by a pass that then failed before it
    /// took it up: the VM was cleared since all it held was here, and the
    /// placement let go of the one ref that held it.
    #[test]
    fn a_snapshot_fetched_and_not_taken_up_outlives_its_vm() {
        let whole = Whole::new("placed-snapshot");
        let pair = &whole.pair;
        whole.settle("agreed");
        pair.write("folder", "a.txt", "here\n");
        pair.write("checkout", "a.txt", "agent: there\n");
        whole.pass("a conflict");
        pair.write("checkout", "a.txt", "agent: there, and on\n");
        snapshot_in_checkout(&whole.files, &pair.dir.join("checkout")).unwrap();
        let checkout = pair.dir.join("checkout").display().to_string();
        pair.git(
            "folder",
            &[
                "fetch",
                "-q",
                &checkout,
                &format!("+refs/taste/snapshot/*:{VM_SNAPSHOT_NAMESPACE}*"),
            ],
        );
        whole.place_anew();
        whole.settle("placed");
        assert_eq!(whole.read("folder/a.txt").as_deref(), Some("here\n"));
        let kept = pair.git(
            "folder",
            &["for-each-ref", "--format=%(refname)", "refs/taste/kept"],
        );
        assert!(
            kept.lines().any(|name| pair
                .git("folder", &["show", &format!("{name}:a.txt")])
                .contains("agent: there, and on")),
            "{kept}"
        );
    }

    /// Personal's commits the folder never took, held here only by the ref
    /// its last fetch left, outlive the Personal that made them.
    #[test]
    fn what_only_the_last_personal_had_is_kept_when_one_is_made_anew() {
        let whole = Whole::new("placed-diverged");
        let pair = &whole.pair;
        whole.settle("agreed");
        pair.write("folder", "a.txt", "here\n");
        pair.git("folder", &["commit", "-q", "-a", "-m", "here"]);
        pair.write("checkout", "a.txt", "there\n");
        pair.git("checkout", &["commit", "-q", "-a", "-m", "there"]);
        let there = pair.git("checkout", &["rev-parse", "HEAD"]);
        whole.pass("diverged");
        whole.place_anew();
        whole.settle("placed");
        let kept = pair.git(
            "folder",
            &["for-each-ref", "--format=%(objectname)", "refs/taste/kept"],
        );
        assert!(kept.lines().any(|oid| oid == there), "{kept}");
        assert_eq!(whole.read("folder/a.txt").as_deref(), Some("here\n"));
    }

    /// A first commit with a directory where the other side has a file of
    /// that name comes in around it, from either side, and the clash is
    /// asked about as any is (the sync's simulation, seed 1001724).
    #[test]
    fn a_first_commit_comes_in_around_a_file_in_its_way() {
        for (from, to) in [("checkout", "folder"), ("folder", "checkout")] {
            let whole = Whole::new(&format!("first-around-{from}"));
            let pair = &whole.pair;
            for side in ["folder", "checkout"] {
                std::fs::remove_dir_all(pair.dir.join(side)).unwrap();
                pair.git(".", &["init", "-q", "-b", "main", side]);
            }
            whole.pass("nothing yet");
            std::fs::create_dir_all(pair.dir.join(from).join("a")).unwrap();
            pair.write(from, "a/q", "in a directory\n");
            pair.write(from, "b.txt", "beside it\n");
            pair.git(from, &["add", "-A"]);
            pair.commit(from, "first");
            pair.write(to, "a", "a file\n");
            let last = whole.settle(from);
            assert_eq!(
                whole.read(&format!("{to}/b.txt")).as_deref(),
                Some("beside it\n")
            );
            assert_eq!(
                whole.read(&format!("{to}/a")).as_deref(),
                Some("a file\n"),
                "{from}"
            );
            assert!(!last.conflicts.is_empty(), "{from}: {last:?}");
        }
    }

    /// A clone an agent made inside Personal, before its first commit or in
    /// the other object format, has nothing git can record, and fails no
    /// snapshot of the checkout around it.
    #[test]
    fn a_nested_repository_git_cannot_record_stops_no_pass() {
        let whole = Whole::new("nested-odd");
        let pair = &whole.pair;
        whole.settle("agreed");
        for (name, format) in [("empty", "sha1"), ("other", "sha256")] {
            let dir = pair.dir.join("checkout").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let side = format!("checkout/{name}");
            pair.git(&side, &["init", "-q", &format!("--object-format={format}")]);
            pair.write(&side, "x.txt", "its own\n");
        }
        pair.git("checkout/other", &["add", "-A"]);
        pair.commit("checkout/other", "its own");
        pair.write("checkout", "b.txt", "beside them\n");
        whole.settle("beside them");
        assert_eq!(whole.read("folder/b.txt").as_deref(), Some("beside them\n"));
        assert_eq!(
            whole.read("checkout/other/x.txt").as_deref(),
            Some("its own\n")
        );
        assert_eq!(
            whole.read("checkout/empty/x.txt").as_deref(),
            Some("its own\n")
        );
        // And a win leaves them, or keeps what is in them.
        let seen = seen_of(pair);
        pair.write("folder", "a.txt", "the folder's\n");
        whole.win(&seen).unwrap();
        whole.settle("after the win");
        assert_eq!(
            whole.read("checkout/a.txt").as_deref(),
            Some("the folder's\n")
        );
    }

    /// A stash that will not apply leaves the files as the folder's commit
    /// has them, whatever their names: git writes a file in the way of a
    /// directory beside it as `a~Stashed changes`, which synced to the
    /// folder, and says a name with a quote or an accent in quotes, so such
    /// a file kept its conflict markers.
    #[test]
    fn a_stash_that_will_not_apply_leaves_nothing_of_itself_in_the_files() {
        let pair = Pair::new("stash-names");
        let odd = "é \"q\".txt";
        pair.write("folder", odd, "one\n");
        pair.write("folder", "d", "a file\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "names");
        assert_eq!(pair.sync(), 0);
        pair.write("checkout", odd, "agent: one line\n");
        pair.write("checkout", "d", "agent: still a file\n");
        pair.write("folder", odd, "the folder's\n");
        std::fs::remove_file(pair.dir.join("folder/d")).unwrap();
        std::fs::create_dir_all(pair.dir.join("folder/d")).unwrap();
        pair.write("folder", "d/x", "in a directory\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "ahead");
        assert_eq!(pair.sync(), 4);
        assert_eq!(pair.git("checkout", &["status", "--porcelain"]), "");
        let read = |f: &str| std::fs::read_to_string(pair.dir.join("checkout").join(f)).unwrap();
        assert_eq!(read(odd), "the folder's\n");
        assert_eq!(read("d/x"), "in a directory\n");
        assert_eq!(pair.stashes(), 1);
        let held = pair.git("checkout", &["show", &format!("stash@{{0}}:{odd}")]);
        assert_eq!(held, "agent: one line");
    }

    /// Personal's repository made again, by an agent, is not the folder's
    /// to undo, nor the folder made to follow it: neither is touched, and
    /// the failure says which is which.
    #[test]
    fn a_repository_replaced_in_personal_is_said_and_left() {
        let whole = Whole::new("replaced-there");
        let pair = &whole.pair;
        whole.settle("agreed");
        remake(pair, "checkout", "sha256", true);
        let there = pair.git("checkout", &["rev-parse", "HEAD"]);
        let here = pair.git("folder", &["rev-parse", "HEAD"]);
        let error = sync_primary_peer_with(
            &pair.dir.join("folder"),
            &whole.vm,
            &whole.keys,
            &whole.files,
            &pair.dir.join("checkout"),
            None,
            &|_, _, _| {},
            &|_| {},
        )
        .unwrap_err();
        let said = crate::supervisor::plain_failure(None, &error);
        assert!(
            said.starts_with(
                "Personal's repository was made again as SHA-256, and your folder's is SHA-1"
            ),
            "{said}"
        );
        assert_eq!(pair.git("checkout", &["rev-parse", "HEAD"]), there);
        assert_eq!(pair.git("folder", &["rev-parse", "HEAD"]), here);
    }

    /// An ignored file that exists on one side only — made in the folder
    /// by a command the user ran, owner-only as podman leaves it, or in
    /// Personal by the agent — crosses once a `taste-sync` attribute names
    /// it, untouched since, in the passes the attribute's own change sets
    /// off: whichever side the attribute is added on, and whether the file
    /// came before the attribute or after it. An attribute added on the
    /// other side from the file reaches the file's side in one pass, and
    /// that side's tree holds the file only from its next look, which once
    /// waited for whatever set off the next pass — a minute and a half on
    /// a large project, where the agent that added the line in Personal
    /// took it for never (2026-12-13).
    /// The folder's remote-tracking refs reach Personal's copy in the next
    /// pass, however they moved — here as a push the user made in a
    /// terminal leaves them, with a commit only they reach — and a pass in
    /// which they did not move gives nothing (2026-12-14: Personal's
    /// `origin/main` stood forty commits back, and its agent said main had
    /// forty unpushed commits).
    #[test]
    fn the_folders_fetched_refs_follow_into_personal() {
        let whole = Whole::new("fetched-refs");
        let pair = &whole.pair;
        whole.settle("agreed");
        let tree = pair.git("folder", &["rev-parse", "HEAD^{tree}"]);
        let pushed = pair.git(
            "folder",
            &[
                "commit-tree",
                &tree,
                "-p",
                "HEAD",
                "-m",
                "pushed from elsewhere",
            ],
        );
        pair.git(
            "folder",
            &["update-ref", "refs/remotes/origin/main", &pushed],
        );
        whole.pass("the ref moved");
        assert_eq!(
            pair.git("checkout", &["rev-parse", "refs/remotes/origin/main"]),
            pushed
        );
        // Personal's copy moved behind the IDE's back; a pass in which the
        // folder's did not move leaves it so, having pushed nothing.
        let head = pair.git("checkout", &["rev-parse", "HEAD"]);
        pair.git(
            "checkout",
            &["update-ref", "refs/remotes/origin/main", &head],
        );
        whole.pass("nothing moved");
        assert_eq!(
            pair.git("checkout", &["rev-parse", "refs/remotes/origin/main"]),
            head
        );
        // The IDE's own Fetch gives them whatever the mark says.
        share_fetched_refs(
            &pair.dir.join("folder"),
            &whole.vm,
            &whole.keys,
            &pair.dir.join("checkout"),
            true,
        )
        .unwrap();
        assert_eq!(
            pair.git("checkout", &["rev-parse", "refs/remotes/origin/main"]),
            pushed
        );
    }

    #[test]
    fn an_ignored_file_crosses_once_an_attribute_syncs_it() {
        let mut n = 0;
        for made_in in ["folder", "checkout"] {
            for attributed_in in ["checkout", "folder"] {
                for file_first in [true, false] {
                    n += 1;
                    let case = format!(
                        "made in the {made_in}, the attribute added in the {attributed_in}, \
                         the file first: {file_first}"
                    );
                    let other = if made_in == "folder" {
                        "checkout"
                    } else {
                        "folder"
                    };
                    let whole = Whole::new(&format!("attr-sync-{n}"));
                    let pair = &whole.pair;
                    std::fs::create_dir_all(pair.dir.join("folder/lib/lutron")).unwrap();
                    pair.write("folder", ".gitignore", "/lib/lutron/assets.inc\n");
                    pair.write("folder", "lib/lutron/leap.c", "leap\n");
                    pair.git("folder", &["add", "-A"]);
                    pair.commit("folder", "lutron");
                    whole.settle(&format!("{case}: agreed"));
                    let made = || {
                        let at = pair.dir.join(made_in).join("lib/lutron/assets.inc");
                        std::fs::write(&at, "credentials\n").unwrap();
                        std::fs::set_permissions(
                            &at,
                            std::os::unix::fs::PermissionsExt::from_mode(0o600),
                        )
                        .unwrap();
                    };
                    let there = format!("{other}/lib/lutron/assets.inc");
                    if file_first {
                        made();
                        whole.round(&format!("{case}: made"));
                        assert_eq!(whole.read(&there), None, "{case}: crossed while ignored");
                    }
                    pair.write(
                        attributed_in,
                        ".gitattributes",
                        "/lib/lutron/assets.inc taste-sync\n",
                    );
                    whole.round(&format!("{case}: attributed"));
                    if !file_first {
                        made();
                        whole.round(&format!("{case}: made"));
                    }
                    assert_eq!(
                        whole.read(&there).as_deref(),
                        Some("credentials\n"),
                        "{case}"
                    );
                }
            }
        }
    }

    /// TLC's trace (docs/models/SyncGit.tla, Cleanup = "hardreset"): the
    /// folder's commit carried into Personal over Personal's own change to
    /// the same file, whose stash will not pop back; meanwhile — after the
    /// stash, before the pop — the agent edits another file. Its edit is
    /// in no stash and no commit, and the failed pop's cleanup must leave
    /// it: a `reset --hard` there reverted it. The window is reached with a
    /// post-merge hook, which git runs between the fast-forward and the pop.
    #[test]
    fn an_edit_during_a_failed_pop_is_kept() {
        let mut whole = Whole::new("pop-race");
        // The race is reached by a hook, which the files service's git runs
        // none of: this one runs the script as this machine does.
        whole.files = Files::Local;
        let pair = &whole.pair;
        pair.write("folder", "b.txt", "b\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "b");
        whole.settle("agreed");
        // Personal's own change to a.txt, unsynced: the folder's commit to
        // the same file will conflict with it when the stash pops back.
        pair.write("checkout", "a.txt", "Personal's\n");
        pair.write("folder", "a.txt", "the folder's\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "the folder's a");
        let hook = pair.dir.join("checkout/.git/hooks/post-merge");
        std::fs::write(
            &hook,
            "#!/bin/sh\nprintf 'the agent, meanwhile\\n' > b.txt\n",
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let pass = whole.pass("the commit, over Personal's change");
        std::fs::remove_file(&hook).unwrap();
        assert!(
            pass.note.as_deref().is_some_and(|n| n.contains("stash")),
            "{pass:?}"
        );
        assert_eq!(
            whole.read("checkout/b.txt").as_deref(),
            Some("the agent, meanwhile\n"),
            "the agent's edit is kept"
        );
        assert_eq!(
            whole.read("checkout/a.txt").as_deref(),
            Some("the folder's\n"),
            "the pop's own conflict is cleared"
        );
        assert!(
            pair.git("checkout", &["stash", "list"])
                .contains("taste-ide-sync"),
            "Personal's own change is kept in the stash"
        );
    }

    /// Personal took a submodule out and edited a file, neither committed,
    /// and the folder's commits move the submodule and change the same
    /// file: the stash conflicts at both, and both are put back to the
    /// commit, with Personal's changes kept in the stash.
    #[test]
    fn a_failed_pop_over_a_submodule_clears_the_rest_too() {
        let pair = Pair::new("pop-submodule");
        for side in ["folder", "checkout"] {
            pair.git(
                side,
                &["update-index", "--add", "--cacheinfo", &gitlink('1')],
            );
            pair.write(
                side,
                ".gitmodules",
                "[submodule \"tpl\"]\n\tpath = tpl\n\turl = ../tpl\n",
            );
            std::fs::create_dir_all(pair.dir.join(side).join("tpl")).unwrap();
        }
        pair.git("folder", &["add", ".gitmodules"]);
        pair.commit("folder", "tpl");
        pair.git("checkout", &["reset", "-q"]);
        std::fs::remove_file(pair.dir.join("checkout/.gitmodules")).unwrap();
        assert_eq!(pair.sync(), 0);
        // Personal's own: tpl out, and a.txt edited.
        pair.git("checkout", &["rm", "-q", "tpl"]);
        pair.write("checkout", "a.txt", "Personal's\n");
        // The folder's: tpl moved, and a.txt changed.
        pair.git("folder", &["update-index", "--cacheinfo", &gitlink('2')]);
        pair.write("folder", "a.txt", "the folder's\n");
        pair.git("folder", &["add", "a.txt"]);
        pair.commit("folder", "both");
        assert_eq!(pair.sync(), 4, "moved, its own changes in the stash");
        assert_eq!(
            pair.git("checkout", &["rev-parse", "HEAD"]),
            pair.git("folder", &["rev-parse", "HEAD"])
        );
        assert_eq!(
            std::fs::read_to_string(pair.dir.join("checkout/a.txt")).unwrap(),
            "the folder's\n",
            "no conflict markers are left to sync"
        );
        assert_eq!(pair.git("checkout", &["ls-files", "-u"]), "");
        assert_eq!(pair.stashes(), 1);
    }

    /// [`SYNC_SCRIPT`] stopped at each of its gits in turn: that git
    /// failing, having done nothing, and that git killed with the whole
    /// script. After every one, all Personal held is still in a file or a
    /// stash, and the next pass — the look, then the script again — ends
    /// where one nothing stopped does. A git's failure read as an answer
    /// dropped a stash that was the only copy of an edit, and removed a
    /// file `ls-tree` could not be asked about (2026-12-24). Killed once
    /// more, the agent works on in what it left, and that too is held: an
    /// edit made over a pop's conflict was put back with it (seed 8181).
    #[test]
    fn the_sync_script_stopped_at_any_of_its_gits_loses_nothing() {
        // Each sets the pair up, and says the tip a rewrite is taken from.
        type Setup = fn(&Pair) -> String;
        let each: [(&str, Setup); 9] = [
            ("apply", |pair| {
                pair.write("checkout", "b.txt", "agent: kept beside\n");
                pair.write("folder", "a.txt", "the folder's\n");
                pair.git("folder", &["add", "-A"]);
                pair.commit("folder", "ahead");
                String::new()
            }),
            ("conflict", |pair| {
                pair.write("checkout", "a.txt", "agent: another line\n");
                pair.write("checkout", "new.txt", "agent: untracked\n");
                pair.write("folder", "a.txt", "the folder's\n");
                pair.git("folder", &["add", "-A"]);
                pair.commit("folder", "ahead");
                String::new()
            }),
            ("stashes", |pair| {
                // One of an earlier sync's, holding what no commit does, and
                // one of the agent's own.
                pair.write("checkout", "a.txt", "agent: set aside before\n");
                pair.git("checkout", &["stash", "push", "-q", "-m", "taste-ide-sync"]);
                pair.write("checkout", "a.txt", "agent: stashed by hand\n");
                pair.git("checkout", &["stash", "push", "-q", "-m", "mine"]);
                pair.write("checkout", "a.txt", "agent: now\n");
                pair.write("folder", "a.txt", "the folder's\n");
                pair.git("folder", &["add", "-A"]);
                pair.commit("folder", "ahead");
                String::new()
            }),
            ("rewritten", |pair| {
                let agreed = pair.git("checkout", &["rev-parse", "HEAD"]);
                pair.write("checkout", "b.txt", "agent: beside a rewrite\n");
                pair.write("folder", "a.txt", "the folder's\n");
                pair.git("folder", &["add", "-A"]);
                pair.git("folder", &["commit", "-q", "--amend", "-m", "amended"]);
                agreed
            }),
            ("left conflicted", |pair| {
                pair.write("checkout", "a.txt", "agent: in the stash\n");
                pair.git("checkout", &["stash", "push", "-q", "-m", "taste-ide-sync"]);
                pair.write("folder", "a.txt", "the folder's\n");
                pair.git("folder", &["add", "-A"]);
                pair.commit("folder", "ahead");
                assert_eq!(pair.sync(), 0);
                let _ = pair.try_git("checkout", &["stash", "pop", "-q"]);
                assert_ne!(pair.git("checkout", &["ls-files", "-u"]), "");
                pair.write("folder", "a.txt", "the folder's again\n");
                pair.git("folder", &["add", "-A"]);
                pair.commit("folder", "ahead again");
                String::new()
            }),
            ("staged submodule", |pair| {
                pair.git("checkout", &["init", "-q", "-b", "main", "sub"]);
                pair.write("checkout/sub", "x.txt", "x\n");
                pair.git("checkout/sub", &["add", "-A"]);
                let mut commit = vec!["-c", "user.name=t", "-c", "user.email=t@t"];
                commit.extend(["commit", "-q", "-m", "x"]);
                pair.git("checkout/sub", &commit);
                pair.git("checkout", &["add", "sub"]);
                pair.write("checkout", "b.txt", "agent: kept beside\n");
                pair.write("folder", "a.txt", "the folder's\n");
                pair.git("folder", &["add", "-A"]);
                pair.commit("folder", "ahead");
                String::new()
            }),
            ("first commit", |pair| {
                pair.git("checkout", &["update-ref", "-d", "refs/heads/main"]);
                pair.git("checkout", &["rm", "-rq", "--cached", "."]);
                std::fs::remove_file(pair.dir.join("checkout/a.txt")).unwrap();
                pair.write("checkout", "c.txt", "agent: before any commit\n");
                String::new()
            }),
            ("switched", |pair| {
                pair.git("folder", &["switch", "-q", "-c", "topic"]);
                pair.write("folder", "a.txt", "the folder's\n");
                pair.git("folder", &["add", "-A"]);
                pair.commit("folder", "on topic");
                pair.write("checkout", "b.txt", "agent: brought along\n");
                String::new()
            }),
            ("detached", |pair| {
                pair.git("folder", &["switch", "-q", "--detach"]);
                pair.write("folder", "a.txt", "the folder's\n");
                pair.git("folder", &["add", "-A"]);
                pair.commit("folder", "on no branch");
                pair.write("checkout", "b.txt", "agent: brought along\n");
                String::new()
            }),
        ];
        std::thread::scope(|scope| {
            for (name, set) in each {
                scope.spawn(move || stop_at_each(name, set));
            }
        });
    }

    /// How a script is stopped at one of its gits.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Stop {
        /// The git fails, and the script goes on or says so.
        Failed,
        /// The script goes with it.
        Killed,
        /// The same, and the agent edits files before anything looks.
        KilledAndWorkedOn,
    }

    /// One case of [`the_sync_script_stopped_at_any_of_its_gits_loses_nothing`]:
    /// `set` makes it, and says the tip a rewrite is taken from.
    fn stop_at_each(name: &str, set: fn(&Pair) -> String) {
        // What the checkout stands at: each file, and each stash's.
        fn stands(pair: &Pair) -> (String, Vec<String>, Vec<String>) {
            let mut files: Vec<String> = std::fs::read_dir(pair.dir.join("checkout"))
                .unwrap()
                .flatten()
                .filter(|e| e.path().is_file())
                .map(|e| {
                    let text = std::fs::read_to_string(e.path()).unwrap();
                    format!("{}: {text}", e.file_name().to_string_lossy())
                })
                .collect();
            files.sort();
            // And each submodule its index has.
            let index = pair.git("checkout", &["ls-files", "--stage"]);
            files.extend(
                index
                    .lines()
                    .filter(|line| line.starts_with("160000 "))
                    .filter_map(|line| line.split_once('\t'))
                    .map(|(_, path)| format!("{path}: staged")),
            );
            let stashes = pair
                .git("checkout", &["stash", "list", "--format=%gd"])
                .lines()
                .map(|s| pair.git("checkout", &["stash", "show", "-p", "-u", s]))
                .collect();
            // A run's commits are its own, so where it stands is said
            // against its own folder.
            let head = pair.try_git("checkout", &["rev-parse", "-q", "--verify", "HEAD"]);
            let folders = head == pair.try_git("folder", &["rev-parse", "HEAD"]);
            let head = if folders { "the folder's" } else { "its own" };
            let on = pair.try_git("checkout", &["symbolic-ref", "--short", "-q", "HEAD"]);
            (format!("{head}, {on:?}"), files, stashes)
        }
        // One keeper for the case, its mount the directory every run is in.
        let case = format!("stop-{}", name.replace(' ', "-"));
        let mounted = std::env::temp_dir().join(format!("taste-sync-{case}"));
        std::fs::create_dir_all(&mounted).unwrap();
        let files = Files::Remote(crate::keeper::Keeper::in_a_vm_for_tests(&mounted));
        let run = |stop: Option<(usize, Stop)>| {
            let pair = Pair::new(&format!(
                "{case}/{}",
                stop.map_or("none".into(), |(n, how)| format!("{n}-{how:?}"))
            ));
            let agreed = set(&pair);
            let holds = || {
                let (_, files, stashes) = stands(&pair);
                let all = files.join("\n") + &stashes.join("\n");
                let mut held: Vec<String> = all
                    .lines()
                    .filter_map(|l| l.find("agent: ").map(|at| l[at..].to_string()))
                    .collect();
                held.sort();
                held.dedup();
                held
            };
            let mut held = holds();
            assert!(!held.is_empty(), "{name} poses something to lose");
            let count = pair.dir.join("count");
            let bin = pair.dir.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            crate::sync_sim::a_git_that_stops(&bin.join("git"));
            let at = stop.map_or(-1, |(n, _)| n as i64);
            std::fs::write(&count, format!("{at}\n")).unwrap();
            let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
            // On another branch than the two agreed on, or on none.
            let branch = pair
                .try_git("folder", &["symbolic-ref", "--short", "-q", "HEAD"])
                .unwrap_or_default();
            let off = if branch == "main" { "" } else { "main" };
            let script = |stopping: bool| {
                let folder = pair.dir.join("folder").display().to_string();
                let staged = "+HEAD:refs/taste/staging/main";
                pair.git("checkout", &["fetch", "-q", &folder, staged]);
                let tree = working_tree_id(&pair.dir.join("folder")).unwrap().unwrap();
                let sync = sync_script();
                let mut sh = crate::keeper::in_the_vm_for_tests("setsid", &pair.dir);
                sh.current_dir(pair.dir.join("checkout"))
                    .args(["-w", "sh", "-c", &sync, "taste-sync"])
                    .args(["refs/taste/staging/main", &branch, &tree, &agreed, off])
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@t");
                if stopping {
                    sh.env("PATH", &path).env("TASTE_KILL_COUNT", &count);
                    if stop.is_some_and(|(_, how)| how == Stop::Failed) {
                        sh.env("TASTE_GIT_FAILS", "1");
                    }
                }
                sh.output().unwrap()
            };
            let out = script(true);
            let left: i64 = std::fs::read_to_string(&count)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let kept = |held: &[String], when: &str| {
                let (_, files, stashes) = stands(&pair);
                let all = files.join("\n") + &stashes.join("\n");
                for line in held {
                    assert!(
                        all.contains(line.as_str()),
                        "{name}, stopped at {stop:?}: {line:?} is gone {when}\n{}\n{all}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                }
            };
            kept(&held, "at once");
            if stop.is_some_and(|(_, how)| how == Stop::KilledAndWorkedOn) {
                pair.write("checkout", "a.txt", "agent: after the stop\n");
                pair.write("checkout", "new.txt", "agent: after it, too\n");
                held = holds();
            }
            if stop.is_some() {
                look_in_checkout(&files, &pair.dir.join("checkout"), None, true, &[])
                    .unwrap_or_else(|e| panic!("{name}, stopped at {stop:?}: the look: {e:#}"));
                kept(&held, "after the next look");
                let _ = script(false);
                kept(&held, "after the next sync");
            }
            assert!(
                !pair.dir.join("checkout/.git/taste-set-aside").exists(),
                "{name}, stopped at {stop:?}: nothing is left set aside"
            );
            (stands(&pair), left)
        };
        let (whole, left) = run(None);
        // The count starts at -1 and goes down one a git.
        let gits = (-1 - left) as usize;
        assert!(gits > 3, "{name}: {gits} gits");
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| loop {
                    let at = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let hows = [Stop::Failed, Stop::Killed, Stop::KilledAndWorkedOn];
                    if at >= gits * hows.len() {
                        break;
                    }
                    let (n, how) = (at / hows.len(), hows[at % hows.len()]);
                    let (after, _) = run(Some((n, how)));
                    if how == Stop::KilledAndWorkedOn {
                        continue;
                    }
                    assert_eq!(after.0, whole.0, "{name}, stopped at {n}, {how:?}");
                    assert_eq!(after.1, whole.1, "{name}, stopped at {n}, {how:?}");
                });
            }
        });
        let _ = std::fs::remove_dir_all(&mounted);
    }

    /// A repository an agent takes out of Personal in the middle of a pass
    /// is not made again by what the pass writes in its git directory: an
    /// excludes file written there left a `.git` of nothing else, which
    /// git took for a broken repository, and every snapshot of Personal
    /// failed on it from then on (the sync's simulation, seed 1287).
    #[test]
    fn nothing_is_written_into_a_repository_that_has_gone() {
        let pair = Pair::new("gone-mid-pass");
        pair.write("folder", ".git/info/exclude", "/out/\n");
        let checkout = pair.dir.join("checkout");
        std::fs::remove_dir_all(checkout.join(".git")).unwrap();
        let files = in_the_vm(&pair.dir);
        let folder_git = pair.dir.join("folder/.git");
        assert!(share_excludes(&folder_git, &files, &checkout).is_err());
        assert!(make_in_git_dir(&files, &checkout.join(".git"), "taste-apply").is_err());
        assert!(!checkout.join(".git").exists());
        assert_eq!(
            std::fs::read_to_string(folder_git.join("info/exclude")).unwrap(),
            "/out/\n",
            "and the folder's rules are not taken for ones Personal dropped"
        );
    }

    /// A submodule taken out of Personal while the folder's change in it is
    /// on its way is not made again by the write.
    #[test]
    fn a_write_does_not_make_a_submodule_taken_out_again() {
        let whole = Whole::new("sub-gone-mid-write");
        let pair = &whole.pair;
        whole.with_a_submodule();
        let checkout = pair.dir.join("checkout");
        let files = in_the_vm(&pair.dir);
        let gone = checkout.join("tpl");
        let on_send = |_: usize, _: usize, _: &Path| {
            let _ = std::fs::remove_dir_all(&gone);
        };
        let writer = FilesCheckout {
            files: &files,
            path: &gone,
            on_send: &on_send,
            transfers: None,
        };
        let send = taste_git::mirror::Send {
            change: taste_git::mirror::Change {
                path: "n.txt".into(),
                content: Some(b"the folder's\n".to_vec()),
                executable: false,
                link: false,
            },
            expect: None,
        };
        use taste_git::mirror::CheckoutWriter;
        let landed = writer.apply(&[send]).unwrap_or_default();
        assert!(!landed.contains(&true));
        assert!(!gone.exists());
    }

    /// A submodule made plain files of the project on either side, and
    /// committed, is that on the other; Personal's own clone, standing where
    /// the folder's files are to go, is said first and never removed.
    #[test]
    fn a_submodule_made_plain_files_is_plain_files_on_both_sides() {
        for (side, other) in [("checkout", "folder"), ("folder", "checkout")] {
            let whole = Whole::new(&format!("vendored-{side}"));
            let pair = &whole.pair;
            whole.with_a_submodule();
            pair.git(side, &["rm", "-q", "--cached", "tpl"]);
            pair.git(side, &["rm", "-q", "-f", "--cached", ".gitmodules"]);
            std::fs::remove_file(pair.dir.join(side).join(".gitmodules")).unwrap();
            let _ = std::fs::remove_file(pair.dir.join(side).join("tpl/.git"));
            let _ = std::fs::remove_dir_all(pair.dir.join(side).join("tpl/.git"));
            pair.git(side, &["add", "-A"]);
            pair.commit(side, "vendored");
            let mut last = whole.settle("vendored");
            if side == "folder" {
                let note = last.note.unwrap_or_default();
                assert!(note.contains("tpl/lib.txt"), "{note}");
                assert!(pair.dir.join("checkout/tpl/.git").exists());
                std::fs::remove_dir_all(pair.dir.join("checkout/tpl")).unwrap();
                last = whole.settle("taken out of the way");
            }
            for at in [side, other] {
                assert_eq!(
                    whole.read(&format!("{at}/tpl/lib.txt")).as_deref(),
                    Some("template\n"),
                    "{at}, from {side}: {last:?}"
                );
                assert!(
                    !pair.dir.join(at).join("tpl/.git").exists(),
                    "{at}: {last:?}"
                );
                assert_eq!(
                    pair.git(at, &["status", "--porcelain"]),
                    "",
                    "{at}: {last:?}"
                );
            }
            assert_eq!(
                pair.git("folder", &["rev-parse", "HEAD"]),
                pair.git("checkout", &["rev-parse", "HEAD"])
            );
        }
    }

    /// A stash of the agent's own is never the sync's to take out: with
    /// only a submodule's own files changed git makes no stash and exits 0,
    /// and the pop then put the agent's work back in the files and dropped
    /// its stash.
    #[test]
    fn a_stash_the_sync_did_not_make_is_left_alone() {
        let pair = Pair::new("stash-not-ours");
        pair.git("checkout", &["init", "-q", "-b", "main", "tpl"]);
        pair.write("checkout", "tpl/f", "x\n");
        pair.git("checkout/tpl", &["add", "f"]);
        pair.commit("checkout/tpl", "f");
        let at = pair.git("checkout/tpl", &["rev-parse", "HEAD"]);
        let entry = format!("160000,{},tpl", at.trim());
        // Both have the submodule at that commit; the folder's is not cloned.
        std::fs::create_dir_all(pair.dir.join("folder/tpl")).unwrap();
        pair.git("folder", &["update-index", "--add", "--cacheinfo", &entry]);
        pair.commit("folder", "tpl");
        assert_eq!(pair.sync(), 0);
        pair.write("checkout", "a.txt", "the agent's\n");
        pair.git("checkout", &["stash", "push", "-q", "-m", "mine"]);
        pair.write("checkout", "tpl/f", "edited there\n");
        assert_ne!(pair.git("checkout", &["status", "--porcelain"]), "");
        pair.write("folder", "b.txt", "the folder's\n");
        pair.git("folder", &["add", "b.txt"]);
        pair.commit("folder", "b");
        assert_eq!(pair.sync(), 0);
        assert_eq!(pair.stashes(), 1, "the agent's stash stays");
        assert_ne!(
            std::fs::read_to_string(pair.dir.join("checkout/a.txt")).unwrap(),
            "the agent's\n",
            "and its work is not put in the files"
        );
    }

    /// An index entry for a submodule at `tpl`, at a commit of one digit.
    fn gitlink(digit: char) -> String {
        format!("160000,{},tpl", String::from(digit).repeat(40))
    }

    /// An edit the folder sent, then committed and reverted in the folder
    /// before the checkout took either commit, does not come back over the
    /// revert: the checkout holds the sent copy, which the archive records
    /// as agreed, so the folder's revert is the only change and wins
    /// (2026-10-04: bootstrap.sh showed as modified in Personal while the
    /// folder was clean).
    #[test]
    fn a_reverted_edit_the_folder_sent_does_not_come_back() {
        let whole = Whole::new("revert");
        let pair = &whole.pair;
        whole.settle("agreed");
        pair.write("folder", "a.txt", "two\n");
        whole.settle("the edit, sent");
        assert_eq!(whole.read("checkout/a.txt").as_deref(), Some("two\n"));
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "the edit");
        pair.write("folder", "a.txt", "one\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "revert the edit");
        let last = whole.settle("the commits");
        assert!(last.conflicts.is_empty(), "{last:?}");
        assert_eq!(
            pair.git("checkout", &["rev-parse", "HEAD"]),
            pair.git("folder", &["rev-parse", "HEAD"])
        );
        assert_eq!(whole.read("checkout/a.txt").as_deref(), Some("one\n"));
        assert_eq!(pair.git("checkout", &["status", "--porcelain"]), "");
    }

    /// An agent's edit the pass did not observe — made after the checkout
    /// was looked at, before the folder's change to the same file landed —
    /// is never written over: the write checks the checkout at the last
    /// moment, does not land, and the next pass asks (docs/SYNC.md, P1).
    #[test]
    fn an_edit_in_the_checkout_after_it_was_observed_is_kept() {
        let whole = Whole::new("late-edit");
        let pair = &whole.pair;
        whole.settle("agreed");
        pair.write("folder", "a.txt", "the folder's\n");
        // The agent writes between the pass's look and its write: the
        // stand-in for the checkout's side lands nothing it did not check,
        // which a write in this window is how a test reaches.
        let checkout = pair.dir.join("checkout");
        let files = in_the_vm(&pair.dir);
        let late = std::cell::Cell::new(false);
        let on_send = |_: usize, _: usize, path: &Path| {
            if path == Path::new("a.txt") && !late.replace(true) {
                std::fs::write(checkout.join("a.txt"), "the agent's\n").unwrap();
            }
        };
        let pass = sync_primary_peer_with(
            &pair.dir.join("folder"),
            &whole.vm,
            &whole.keys,
            &files,
            &checkout,
            None,
            &on_send,
            &|_| {},
        )
        .unwrap();
        assert!(late.get(), "the write was attempted");
        assert_eq!((pass.sent, pass.missed), (0, 1), "{pass:?}");
        assert_eq!(
            whole.read("checkout/a.txt").as_deref(),
            Some("the agent's\n")
        );
        let next = whole.pass("after");
        assert_eq!(next.conflicts, vec![PathBuf::from("a.txt")], "{next:?}");
        assert_eq!(
            whole.read("checkout/a.txt").as_deref(),
            Some("the agent's\n")
        );
        assert_eq!(
            whole.read("folder/a.txt").as_deref(),
            Some("the folder's\n")
        );
    }

    /// The checkout put back exactly as it was before a pass wrote into it
    /// — the file sent there moved away again before anything else looked —
    /// is a snapshot with the stale one's very tree; it is a new commit all
    /// the same, so the pass reads it rather than refusing it, as it once
    /// did on every pass after.
    #[test]
    fn a_checkout_put_back_as_it_was_is_still_read() {
        let whole = Whole::new("put-back");
        let pair = &whole.pair;
        whole.settle("agreed");
        pair.write("folder", "n.txt", "the folder's\n");
        let sent = whole.pass("sent");
        assert_eq!(sent.sent, 1, "{sent:?}");
        std::fs::remove_file(pair.dir.join("checkout/n.txt")).unwrap();
        let next = whole.settle("removed there");
        assert!(next.conflicts.is_empty(), "{next:?}");
        assert_eq!(whole.read("folder/n.txt"), None);
    }

    /// An empty directory in the checkout — left by a removal, git's or
    /// anyone's — is nothing to git, so the plan sends the folder's file of
    /// that name as onto an empty path, and the directory gives way rather
    /// than missing that write on every pass.
    #[test]
    fn an_empty_directory_in_the_checkout_gives_way_to_the_folders_file() {
        let whole = Whole::new("empty-dir");
        let pair = &whole.pair;
        whole.settle("agreed");
        std::fs::create_dir_all(pair.dir.join("checkout/e/inner")).unwrap();
        pair.write("folder", "e", "a file here\n");
        let pass = whole.pass("sent");
        assert_eq!((pass.sent, pass.missed), (1, 0), "{pass:?}");
        assert_eq!(whole.read("checkout/e").as_deref(), Some("a file here\n"));
    }

    /// Personal's own work — a file the folder never sent — still rides
    /// the stash through the move.
    #[test]
    fn personals_own_change_survives_the_move() {
        let pair = Pair::new("own");
        pair.write("checkout", "mine.txt", "agent's\n");
        pair.write("folder", "a.txt", "two\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "folder work");
        assert_eq!(pair.sync_with("", ""), 0);
        assert_eq!(
            std::fs::read_to_string(pair.dir.join("checkout/mine.txt")).unwrap(),
            "agent's\n"
        );
    }

    /// A rebase or an amend in the folder reaches the checkout while the
    /// checkout is where the two last agreed — and not once it has moved,
    /// which is a conflict the script refuses rather than settles.
    #[test]
    fn a_rewrite_in_the_folder_reaches_a_checkout_that_has_not_moved() {
        let pair = Pair::new("rewrite");
        let agreed = pair.git("checkout", &["rev-parse", "HEAD"]);
        pair.git(
            "folder",
            &["commit", "-q", "--amend", "-m", "first, reworded"],
        );
        assert_eq!(pair.sync(), 2, "a rewrite is not a fast-forward");
        assert_eq!(pair.sync_rewrite(&agreed), 0);
        assert_eq!(
            pair.git("checkout", &["rev-parse", "HEAD"]),
            pair.git("folder", &["rev-parse", "HEAD"])
        );
        assert_eq!(
            pair.git("checkout", &["log", "-1", "--format=%s"]),
            "first, reworded"
        );

        // The checkout commits on its own, and a second rewrite from the
        // old agreement is refused: both sides moved.
        let agreed = pair.git("checkout", &["rev-parse", "HEAD"]);
        pair.write("checkout", "b.txt", "mine\n");
        pair.git("checkout", &["add", "-A"]);
        pair.commit("checkout", "the checkout's own");
        pair.git("folder", &["commit", "-q", "--amend", "-m", "first, again"]);
        assert_eq!(pair.sync_rewrite(&agreed), 2);
        assert_eq!(
            pair.git("checkout", &["log", "-1", "--format=%s"]),
            "the checkout's own"
        );
    }

    /// A branch the folder switched to is the branch Personal switches to,
    /// with the folder's commits on it, and Personal's own uncommitted work
    /// comes along.
    #[test]
    fn a_switch_in_the_folder_switches_the_checkout() {
        let pair = Pair::new("switch");
        pair.git("folder", &["switch", "-q", "-c", "topic"]);
        pair.write("folder", "t.txt", "topic\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "on topic");
        let switch = |from: &str| pair.switch("topic", from);
        pair.write("checkout", "a.txt", "personal's edit\n");
        assert_eq!(
            switch("elsewhere"),
            2,
            "Personal moved off the agreed branch"
        );
        assert_eq!(switch("main"), 0);
        assert_eq!(
            pair.git("checkout", &["symbolic-ref", "--short", "HEAD"]),
            "topic"
        );
        assert_eq!(
            pair.git("checkout", &["rev-parse", "HEAD"]),
            pair.git("folder", &["rev-parse", "HEAD"])
        );
        assert_eq!(
            std::fs::read_to_string(pair.dir.join("checkout/a.txt")).unwrap(),
            "personal's edit\n"
        );
        assert_eq!(
            pair.git("checkout", &["diff", "--name-only", "HEAD"]),
            "a.txt"
        );
        assert_eq!(
            pair.git("checkout", &["rev-parse", "main"]),
            pair.git("folder", &["rev-parse", "main"]),
            "the branch it left stays where it was"
        );
    }

    /// An edit inside a submodule is not Personal's uncommitted work: the
    /// switch goes ahead, onto a branch whose name has a slash in it, and
    /// carries the edit with it, as git switch did in the folder.
    #[test]
    fn a_submodule_with_an_edit_in_it_does_not_hold_the_switch() {
        let pair = Pair::new("switch-submodule");
        pair.git(".", &["init", "-q", "-b", "main", "sub"]);
        pair.write("sub", "s.txt", "sub\n");
        pair.git("sub", &["add", "-A"]);
        pair.commit("sub", "sub's first");
        let sub = pair.dir.join("sub").display().to_string();
        pair.git(
            "checkout",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &sub,
                "sub",
            ],
        );
        pair.commit("checkout", "add sub");
        let checkout = pair.dir.join("checkout").display().to_string();
        pair.git("folder", &["pull", "-q", "--ff-only", &checkout, "main"]);
        pair.git("folder", &["switch", "-q", "-c", "someone/topic"]);
        pair.write("folder", "t.txt", "topic\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "on topic");
        pair.write("checkout", "sub/s.txt", "an edit in the submodule\n");
        assert_eq!(pair.switch("someone/topic", "main"), 0);
        assert_eq!(
            pair.git("checkout", &["symbolic-ref", "--short", "HEAD"]),
            "someone/topic"
        );
        assert_eq!(
            std::fs::read_to_string(pair.dir.join("checkout/sub/s.txt")).unwrap(),
            "an edit in the submodule\n"
        );
    }

    /// The checkout is given the folder's remotes and upstreams exactly:
    /// one the agent set there is replaced, one the folder lacks goes, and
    /// a second run with nothing new writes nothing.
    #[test]
    fn the_checkout_tracks_what_the_folder_tracks() {
        let pair = Pair::new("tracking");
        pair.git(".", &["init", "-q", "-b", "main", "checkout2"]);
        let checkout = pair.dir.join("checkout2");
        let run = |args: &[&str]| {
            let out = vm_sh(&checkout)
                .arg("-c")
                .arg(TRACKING_SCRIPT)
                .arg("share-tracking")
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let config = |key: &str| {
            let out = std::process::Command::new("git")
                .current_dir(&checkout)
                .args(["config", "--local", "--get-all", key])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        // What an agent set by hand.
        pair.git("checkout2", &["config", "branch.main.remote", "elsewhere"]);
        pair.git(
            "checkout2",
            &["config", "branch.side.merge", "refs/heads/side"],
        );
        let want = [
            "remote.origin.url",
            "git@github.com:o/r.git",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
            "branch.main.remote",
            "origin",
            "branch.main.merge",
            "refs/heads/main",
        ];
        assert_eq!(run(&want), "changed");
        assert_eq!(config("branch.main.remote"), "origin");
        assert_eq!(config("branch.main.merge"), "refs/heads/main");
        assert_eq!(config("remote.origin.url"), "git@github.com:o/r.git");
        assert_eq!(
            config("branch.side.merge"),
            "",
            "the folder has no such upstream"
        );
        assert_eq!(run(&want), "", "nothing new: nothing written");
    }

    /// An environment's checkout, given Personal's branches the way the IDE
    /// gives them, pulls Personal's new commit with a plain `git pull`; a
    /// branch Personal no longer has goes from the remote; and an upstream
    /// set in the environment is kept.
    #[test]
    fn a_plain_pull_in_an_environment_takes_personals_commit() {
        let pair = Pair::new("personal");
        // The environment's checkout, made as `place_in_vm` makes it.
        pair.git(".", &["init", "-q", "-b", "main", "env"]);
        pair.git(
            "env",
            &["config", "receive.denyCurrentBranch", "updateInstead"],
        );
        let env = pair.dir.join("env").display().to_string();
        pair.git(
            "folder",
            &["push", "-q", &env, "+refs/heads/*:refs/heads/*"],
        );
        let share = || {
            // The folder's copy of Personal's branches, as the sync keeps it.
            let tip = pair.git("folder", &["rev-parse", "main"]);
            pair.git("folder", &["update-ref", "refs/taste/vm/main", &tip]);
            let mut args = vec!["push", "-q", "--prune", &env];
            args.extend(PERSONAL_SHARE_REFSPECS);
            let folder = taste_git::GitWorkspace::discover(&pair.dir.join("folder")).unwrap();
            let upstream = upstream_share_refspec(&folder);
            args.extend(upstream.as_deref());
            pair.git("folder", &args);
            let out = vm_sh(&pair.dir.join("env"))
                .args(["-c", PERSONAL_REMOTE_SCRIPT])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        pair.git("folder", &["update-ref", "refs/taste/vm/gone", "HEAD"]);
        // What the user last fetched from their remote, as the folder
        // keeps it.
        pair.git(
            "folder",
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
        share();
        assert_eq!(
            pair.git("env", &["rev-parse", "--abbrev-ref", "main@{upstream}"]),
            "personal/main"
        );
        assert_eq!(
            pair.git("env", &["rev-parse", "upstream/main"]),
            pair.git("folder", &["rev-parse", "refs/remotes/origin/main"]),
            "the folder's fetched branches are the environment's upstream/*"
        );
        assert_eq!(pair.git("env", &["config", "remote.upstream.url"]), ".");

        // Personal commits; the IDE shares; the environment pulls.
        pair.write("folder", "b.txt", "personal's\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "committed in Personal");
        pair.git("folder", &["update-ref", "-d", "refs/taste/vm/gone"]);
        share();
        assert!(pair.git("env", &["status", "-sb"]).contains("[behind 1]"));
        pair.git("env", &["pull", "-q", "--ff-only"]);
        assert_eq!(
            pair.git("env", &["log", "-1", "--format=%s"]),
            "committed in Personal"
        );
        assert_eq!(
            pair.git(
                "env",
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/remotes/personal/"
                ]
            ),
            "refs/remotes/personal/main",
            "a branch Personal no longer has is pruned"
        );

        // An upstream the environment chose stays its own.
        pair.git("env", &["config", "branch.main.remote", "elsewhere"]);
        share();
        assert_eq!(
            pair.git("env", &["config", "branch.main.remote"]),
            "elsewhere"
        );
    }

    /// A submodule the user cloned into the folder reaches Personal's
    /// checkout as a repository, on the branch the folder's clone is on,
    /// with nothing fetched over a network: the folder's clone pushed to a
    /// staging repository and cloned from there into place, absorbed as
    /// `git submodule update` would leave it, with git's own relative
    /// paths.
    /// A checkout whose own commit does not record the submodule yet — the
    /// parent's commit that adds it has not arrived — gets nothing made in
    /// it: the script says "not yet", and the path stays as it was.
    #[test]
    fn a_submodule_waits_for_the_commit_that_adds_it() {
        let pair = Pair::new("submodule-not-yet");
        pair.git(".", &["init", "-q", "-b", "main", "sub"]);
        pair.write("sub", "lib.txt", "template\n");
        pair.git("sub", &["add", "-A"]);
        pair.commit("sub", "the template");
        let sub = pair.dir.join("sub").display().to_string();
        pair.git(
            "folder",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &sub,
                "tpl",
            ],
        );
        pair.commit("folder", "add the template");
        // Personal has NOT pulled the commit that adds it.
        let staging = pair.dir.join("checkout/.git/taste/submodules/tpl.git");
        pair.git(".", &["init", "-q", "--bare", staging.to_str().unwrap()]);
        pair.git(
            "folder/tpl",
            &[
                "push",
                "-q",
                "--force",
                staging.to_str().unwrap(),
                "+refs/heads/*:refs/heads/*",
            ],
        );
        for mode in ["check", "update"] {
            let out = vm_sh(&pair.dir.join("checkout"))
                .args([
                    "-c",
                    SUBMODULE_SCRIPT,
                    "taste-submodule",
                    "tpl",
                    "tpl",
                    staging.to_str().unwrap(),
                    mode,
                    "branch:main",
                ])
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(6), "{mode}");
        }
        assert!(
            !pair.dir.join("checkout/tpl/.git").exists(),
            "nothing was cloned"
        );
    }

    /// A submodule added in the folder and not committed has no commit on
    /// its way to Personal: its pointer is in the folder's index alone. It
    /// goes across anyway — the same pointer into Personal's index, then
    /// the clone — rather than waiting for a commit nobody has made; and
    /// once the folder commits it, the share waits for that commit as ever.
    #[test]
    fn a_submodule_staged_in_the_folder_goes_across_before_its_commit() {
        let pair = Pair::new("submodule-staged");
        pair.git(".", &["init", "-q", "-b", "main", "sub"]);
        pair.write("sub", "lib.txt", "template\n");
        pair.git("sub", &["add", "-A"]);
        pair.commit("sub", "the template");
        let sub = pair.dir.join("sub").display().to_string();
        pair.git(
            "folder",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &sub,
                "ext/tpl",
            ],
        );
        let folder = pair.dir.join("folder");
        let commit = pair.git("folder/ext/tpl", &["rev-parse", "HEAD"]);
        assert_eq!(
            index_pointer(&folder, Path::new("ext/tpl")).unwrap(),
            Some((commit.clone(), false)),
            "staged, not committed"
        );
        assert_eq!(
            index_pointer(&folder, Path::new("ext")).unwrap(),
            None,
            "no pointer there"
        );
        let staging = pair
            .dir
            .join("checkout/.git/taste/submodules")
            .join(format!("{}.git", staging_name("ext/tpl")));
        pair.git(".", &["init", "-q", "--bare", staging.to_str().unwrap()]);
        pair.git(
            "folder/ext/tpl",
            &[
                "push",
                "-q",
                "--force",
                staging.to_str().unwrap(),
                "+refs/heads/*:refs/heads/*",
            ],
        );
        let run = |mode: &str, staged: &str| {
            vm_sh(&pair.dir.join("checkout"))
                .args([
                    "-c",
                    SUBMODULE_SCRIPT,
                    "taste-submodule",
                    "ext/tpl",
                    "ext/tpl",
                    staging.to_str().unwrap(),
                    mode,
                    "branch:main",
                    staged,
                ])
                .output()
                .unwrap()
        };
        assert_eq!(
            run("check", "").status.code(),
            Some(6),
            "no pointer, no staged one"
        );
        assert_eq!(
            run("check", &commit).status.code(),
            Some(7),
            "staged, and Personal has no .gitmodules entry for it yet"
        );
        // What the mirror carries: the folder's .gitmodules.
        std::fs::copy(
            pair.dir.join("folder/.gitmodules"),
            pair.dir.join("checkout/.gitmodules"),
        )
        .unwrap();
        assert_eq!(
            run("check", &commit).status.code(),
            Some(1),
            "staged: to be placed"
        );
        let out = run("update", &commit);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(pair.dir.join("checkout/ext/tpl/lib.txt")).unwrap(),
            "template\n"
        );
        assert!(
            pair.git("checkout", &["ls-files", "--stage", "--", "ext/tpl"])
                .starts_with(&format!("160000 {commit} ")),
            "Personal's index points where the folder's does"
        );
        assert_eq!(
            run("check", &commit).status.code(),
            Some(0),
            "now nothing to do"
        );
        pair.commit("folder", "add the template");
        assert_eq!(
            index_pointer(&folder, Path::new("ext/tpl")).unwrap(),
            Some((commit.clone(), true)),
            "committed: the commit carries it"
        );
    }

    /// git names a submodule by its path unless told otherwise, so a
    /// name with a slash in it is the ordinary case, and it goes across
    /// like any other: staged under its encoded name, its URL set under
    /// its real one, its repository absorbed where git expects.
    #[test]
    fn a_submodule_named_by_its_path_goes_across_too() {
        let pair = Pair::new("submodule-path-name");
        pair.git(".", &["init", "-q", "-b", "main", "sub"]);
        pair.write("sub", "lib.txt", "template\n");
        pair.git("sub", &["add", "-A"]);
        pair.commit("sub", "the template");
        let sub = pair.dir.join("sub").display().to_string();
        pair.git(
            "folder",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &sub,
                "ext/tpl",
            ],
        );
        pair.commit("folder", "add the template");
        assert!(pair
            .git(
                "folder",
                &["config", "-f", ".gitmodules", "--get-regexp", "path"]
            )
            .contains("submodule.ext/tpl.path"));
        pair.git("checkout", &["pull", "-q"]);
        let staging = pair
            .dir
            .join("checkout/.git/taste/submodules")
            .join(format!("{}.git", staging_name("ext/tpl")));
        pair.git(".", &["init", "-q", "--bare", staging.to_str().unwrap()]);
        pair.git(
            "folder/ext/tpl",
            &[
                "push",
                "-q",
                "--force",
                staging.to_str().unwrap(),
                "+refs/heads/*:refs/heads/*",
            ],
        );
        let out = vm_sh(&pair.dir.join("checkout"))
            .args([
                "-c",
                SUBMODULE_SCRIPT,
                "taste-submodule",
                "ext/tpl",
                "ext/tpl",
                staging.to_str().unwrap(),
                "update",
                "branch:main",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(pair.dir.join("checkout/ext/tpl/lib.txt")).unwrap(),
            "template\n"
        );
        let gitfile = std::fs::read_to_string(pair.dir.join("checkout/ext/tpl/.git")).unwrap();
        assert!(gitfile.trim().starts_with("gitdir: ../"), "{gitfile}");
    }

    #[test]
    fn a_submodule_cloned_in_the_folder_is_checked_out_in_personal() {
        let pair = Pair::new("submodule");
        // The submodule's own repository, and the parent recording it.
        pair.git(".", &["init", "-q", "-b", "main", "sub"]);
        pair.write("sub", "lib.txt", "template\n");
        pair.git("sub", &["add", "-A"]);
        pair.commit("sub", "the template");
        let sub = pair.dir.join("sub").display().to_string();
        pair.git(
            "folder",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &sub,
                "tpl",
            ],
        );
        pair.commit("folder", "add the template");
        // Personal's checkout has the commit and not the submodule.
        pair.git("checkout", &["pull", "-q"]);
        assert!(!pair.dir.join("checkout/tpl/lib.txt").exists());
        // The handoff: the folder's clone into staging, then the script.
        let staging = pair.dir.join("checkout/.git/taste/submodules/tpl.git");
        pair.git(".", &["init", "-q", "--bare", staging.to_str().unwrap()]);
        pair.git(
            "folder/tpl",
            &[
                "push",
                "-q",
                "--force",
                staging.to_str().unwrap(),
                "+refs/heads/*:refs/heads/*",
            ],
        );
        let run = |mode: &str| {
            vm_sh(&pair.dir.join("checkout"))
                .args([
                    "-c",
                    SUBMODULE_SCRIPT,
                    "taste-submodule",
                    "tpl",
                    "tpl",
                    staging.to_str().unwrap(),
                    mode,
                    "branch:main",
                ])
                .output()
                .unwrap()
        };
        assert_eq!(run("check").status.code(), Some(1));
        let out = run("update");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(pair.dir.join("checkout/tpl/lib.txt")).unwrap(),
            "template\n"
        );
        let gitfile = std::fs::read_to_string(pair.dir.join("checkout/tpl/.git")).unwrap();
        assert!(gitfile.trim().starts_with("gitdir: ../"), "{gitfile}");
        assert_eq!(
            pair.git("checkout/tpl", &["branch", "--show-current"]),
            "main"
        );
        assert_eq!(run("check").status.code(), Some(0), "now nothing to do");
        // One placed detached, as the old placement left it, meets the
        // folder's clone on its branch — unless it holds work of its own.
        pair.git("checkout/tpl", &["checkout", "-q", "--detach"]);
        pair.write("checkout/tpl", "lib.txt", "Personal's own\n");
        assert_eq!(run("meet").status.code(), Some(4));
        pair.git("checkout/tpl", &["checkout", "-q", "--", "lib.txt"]);
        let out = run("meet");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            pair.git("checkout/tpl", &["branch", "--show-current"]),
            "main"
        );
        // The project's .gitmodules is untouched; the URL is the checkout's.
        assert!(!pair
            .git("checkout", &["diff", "--name-only"])
            .contains(".gitmodules"));
    }

    /// A submodule the folder has detached — as `git submodule update`
    /// leaves one — is shared detached, never as a branch named "HEAD"; and
    /// one a share left cloned and never checked out is placed, not taken
    /// for there.
    #[test]
    fn a_detached_submodule_is_placed_and_a_half_made_one_finished() {
        let pair = Pair::new("subdetached");
        pair.git(".", &["init", "-q", "-b", "main", "sub"]);
        pair.write("sub", "lib.txt", "template\n");
        pair.git("sub", &["add", "-A"]);
        pair.commit("sub", "the template");
        let sub = pair.dir.join("sub").display().to_string();
        pair.git(
            "folder",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &sub,
                "tpl",
            ],
        );
        pair.commit("folder", "add the template");
        pair.git("folder/tpl", &["checkout", "-q", "--detach"]);
        let head = |rel: &str| {
            taste_git::GitWorkspace::discover(&pair.dir.join(rel))
                .unwrap()
                .checked_out()
        };
        assert_eq!(submodule_head_arg(head("folder/tpl").as_ref()), "detached");
        assert_eq!(submodule_head_arg(head("folder").as_ref()), "branch:main");

        pair.git("checkout", &["pull", "-q"]);
        let staging = pair.dir.join("checkout/.git/taste/submodules/tpl.git");
        pair.git(".", &["init", "-q", "--bare", staging.to_str().unwrap()]);
        pair.git(
            "folder/tpl",
            &[
                "push",
                "-q",
                "--force",
                staging.to_str().unwrap(),
                "+refs/heads/*:refs/heads/*",
                "+HEAD:refs/heads/taste-folder-head",
            ],
        );
        // What the failed share left: the clone, absorbed, HEAD unborn.
        pair.git(
            "checkout",
            &[
                "clone",
                "-q",
                "--no-checkout",
                staging.to_str().unwrap(),
                "tpl",
            ],
        );
        pair.git(
            "checkout",
            &["config", "submodule.tpl.url", staging.to_str().unwrap()],
        );
        pair.git(
            "checkout",
            &["submodule", "--quiet", "absorbgitdirs", "--", "tpl"],
        );
        pair.git(
            "checkout/tpl",
            &["symbolic-ref", "HEAD", "refs/heads/master"],
        );
        let run = |mode: &str| {
            vm_sh(&pair.dir.join("checkout"))
                .args([
                    "-c",
                    SUBMODULE_SCRIPT,
                    "taste-submodule",
                    "tpl",
                    "tpl",
                    staging.to_str().unwrap(),
                    mode,
                    "detached",
                ])
                .output()
                .unwrap()
        };
        assert_eq!(run("check").status.code(), Some(1), "not there yet");
        let out = run("update");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(pair.dir.join("checkout/tpl/lib.txt")).unwrap(),
            "template\n"
        );
        assert_eq!(
            pair.git("checkout/tpl", &["rev-parse", "HEAD"]),
            pair.git("folder/tpl", &["rev-parse", "HEAD"])
        );
        assert_eq!(run("check").status.code(), Some(0), "now nothing to do");
    }

    fn long_text() -> String {
        (1..=3000).map(|n| format!("line {n}\n")).collect()
    }

    /// A stand-in for the VM, for a pass run whole on this machine: an ssh
    /// that runs git's far end here, and the keys that name it.
    fn loopback_vm(pair: &Pair) -> (Vm, Keys) {
        let ssh = pair.dir.join("ssh");
        std::fs::write(
            &ssh,
            "#!/bin/sh\nfor last; do :; done\nexec sh -c \"$last\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let keys = Keys::at(pair.dir.join("keys")).with_ssh_for_tests(&ssh);
        let vm = Vm {
            domain: "test".into(),
            ssh: crate::provision::SshAddr::Loopback(22),
            workspace_root: pair.dir.join("folder"),
            state: crate::provision::VmState::Running,
            cloud: None,
        };
        (vm, keys)
    }

    /// A submodule within a submodule — `tpl`, recording `deep` — cloned
    /// whole in the folder, as `git submodule update --init --recursive`
    /// leaves it, with the parent's commit that records `tpl` in Personal.
    /// `deep`'s URL is `deep_url`, given the path of its repository.
    fn nested_pair(name: &str, deep_url: impl Fn(&Path) -> String) -> Pair {
        let pair = Pair::new(name);
        pair.git(".", &["init", "-q", "-b", "main", "inner"]);
        // Two commits, the first's file long enough that git sends a later
        // version of it as a delta against it.
        pair.write("inner", "deep.txt", &long_text());
        pair.git("inner", &["add", "-A"]);
        pair.commit("inner", "the deep one, long");
        pair.write("inner", "deep.txt", "deep\n");
        pair.git("inner", &["commit", "-q", "-am", "the deep one"]);
        pair.git(".", &["init", "-q", "-b", "main", "sub"]);
        pair.write("sub", "lib.txt", "template\n");
        let url = deep_url(&pair.dir.join("inner"));
        pair.git(
            "sub",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &url,
                "deep",
            ],
        );
        pair.git("sub", &["add", "-A"]);
        pair.commit("sub", "the template, and the deep one in it");
        let sub = pair.dir.join("sub").display().to_string();
        pair.git(
            "folder",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &sub,
                "tpl",
            ],
        );
        pair.git(
            "folder",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "-q",
                "--init",
                "--recursive",
            ],
        );
        pair.commit("folder", "add the template");
        pair.git("checkout", &["pull", "-q"]);
        pair
    }

    /// A submodule within a submodule, cloned in the folder, reaches
    /// Personal as the parent's own submodules do: the inner one's
    /// `.git` is a file in Personal's copy of the outer one, so the
    /// staging repository is made in the git directory it points to,
    /// never beside it, which git refused ("cannot mkdir … File exists",
    /// 2026-12-13), and the nested submodule was never given at all.
    #[test]
    fn a_nested_submodule_cloned_in_the_folder_is_checked_out_in_personal() {
        let pair = nested_pair("subnested", |inner| inner.display().to_string());
        let (vm, keys) = loopback_vm(&pair);
        let files = in_the_vm(&pair.dir);
        let folder = pair.dir.join("folder");
        let checkout = pair.dir.join("checkout");
        let said = std::cell::RefCell::new(Vec::<String>::new());
        for n in 0..3 {
            if pair.dir.join("checkout/tpl/deep/deep.txt").exists() {
                break;
            }
            sync_primary_peer_with(
                &folder,
                &vm,
                &keys,
                &files,
                &checkout,
                None,
                &|_, _, _| {},
                &|line| said.borrow_mut().push(line.to_string()),
            )
            .unwrap_or_else(|e| panic!("pass {n}: {e:#}"));
        }
        let said = said.into_inner();
        assert_eq!(
            std::fs::read_to_string(pair.dir.join("checkout/tpl/deep/deep.txt"))
                .unwrap_or_default(),
            "deep\n",
            "{said:#?}"
        );
        assert!(
            said.iter()
                .any(|l| l == "tpl: giving Personal the submodule deep (1 of 1)"),
            "{said:#?}"
        );
        assert_eq!(
            pair.git("checkout/tpl/deep", &["rev-parse", "HEAD"]),
            pair.git("folder/tpl/deep", &["rev-parse", "HEAD"])
        );
        // Absorbed where git keeps a nested submodule's history, with
        // git's own relative path, and staged inside the outer one's git
        // directory.
        let gitfile = std::fs::read_to_string(pair.dir.join("checkout/tpl/deep/.git")).unwrap();
        assert!(gitfile.trim().starts_with("gitdir: ../"), "{gitfile}");
        assert!(pair
            .dir
            .join("checkout/.git/modules/tpl/modules/deep/HEAD")
            .exists());
        assert!(pair
            .dir
            .join("checkout/.git/modules/tpl/taste/submodules/deep.git/HEAD")
            .exists());
    }

    /// A pair two passes found unchanged is skipped by the third, each
    /// submodule on its own print ([`quiet_print`]); an edit on either
    /// side, in the parent or in a submodule, ends the skip, and the edit
    /// crosses as it would have without one.
    #[test]
    fn a_quiet_pair_is_skipped_until_either_side_changes() {
        let pair = nested_pair("subquiet", |inner| inner.display().to_string());
        let (vm, keys) = loopback_vm(&pair);
        let files = in_the_vm(&pair.dir);
        let folder = pair.dir.join("folder");
        let checkout = pair.dir.join("checkout");
        let pass = || {
            let said = std::cell::RefCell::new(Vec::<String>::new());
            sync_primary_peer_with(
                &folder,
                &vm,
                &keys,
                &files,
                &checkout,
                None,
                &|_, _, _| {},
                &|line| said.borrow_mut().push(line.to_string()),
            )
            .unwrap();
            said.into_inner()
        };
        let skipped = |said: &[String], prefix: &str| {
            said.iter()
                .any(|l| l == &format!("{prefix}unchanged on both sides since the last pass"))
        };
        let mut said = Vec::new();
        for _ in 0..8 {
            said = pass();
            if skipped(&said, "") && skipped(&said, "tpl: ") {
                break;
            }
        }
        assert!(skipped(&said, ""), "{said:#?}");
        assert!(skipped(&said, "tpl: "), "{said:#?}");
        // Personal's edit in the parent: the parent is passed whole and
        // brings it, and the submodule, untouched, is still skipped.
        pair.write("checkout", "agent.txt", "the agent's\n");
        let said = pass();
        assert!(!skipped(&said, ""), "{said:#?}");
        assert!(skipped(&said, "tpl: "), "{said:#?}");
        assert_eq!(
            std::fs::read_to_string(folder.join("agent.txt")).unwrap(),
            "the agent's\n"
        );
        // The folder's edit in the submodule, the same the other way.
        pair.write("folder/tpl", "lib.txt", "the user's\n");
        let said = pass();
        assert!(!skipped(&said, "tpl: "), "{said:#?}");
        assert_eq!(
            std::fs::read_to_string(checkout.join("tpl/lib.txt")).unwrap(),
            "the user's\n"
        );
    }

    /// What `ide_sync_wait` reads of a pair (`Supervisor::sync_paths_blocking`):
    /// a focused pass leaves a submodule no path is in alone and passes
    /// the one a path is in; a path in a submodule is that submodule's;
    /// both sides list a file the same once it has crossed, and an ignored
    /// file on neither, with the rule that ignores it named.
    #[test]
    fn a_focused_pass_and_what_each_side_holds_at_a_path() {
        let pair = nested_pair("focus", |inner| inner.display().to_string());
        let (vm, keys) = loopback_vm(&pair);
        let files = in_the_vm(&pair.dir);
        let folder = pair.dir.join("folder");
        let checkout = pair.dir.join("checkout");
        let pass = || {
            let said = std::cell::RefCell::new(Vec::<String>::new());
            sync_primary_peer_with(
                &folder,
                &vm,
                &keys,
                &files,
                &checkout,
                None,
                &|_, _, _| {},
                &|line| said.borrow_mut().push(line.to_string()),
            )
            .unwrap();
            said.into_inner()
        };
        for _ in 0..3 {
            pass();
        }
        let into_tpl = |said: &[String]| {
            said.iter()
                .any(|l| l.starts_with("syncing the submodule tpl"))
        };
        let said = focusing(vec![folder.join("a.txt")], pass);
        assert!(!into_tpl(&said), "{said:#?}");
        assert!(into_tpl(&focusing(vec![folder.join("tpl/lib.txt")], pass)));
        assert!(
            into_tpl(&focusing(vec![folder.clone()], pass)),
            "a path over it"
        );

        let (repo, inner) = holder_of(&folder, Path::new("tpl/lib.txt"));
        assert_eq!(
            (repo.as_path(), inner.as_path()),
            (folder.join("tpl").as_path(), Path::new("lib.txt"))
        );
        let (here, there) = sides_at(&repo, &inner).unwrap();
        assert!(
            here.contains("lib.txt") && here == there,
            "{here:?} {there:?}"
        );

        pair.write("folder", "tpl/new.txt", "new\n");
        let (here, there) = sides_at(&repo, Path::new("new.txt")).unwrap();
        assert_ne!(here, there, "not crossed yet");
        focusing(vec![folder.join("tpl/new.txt")], pass);
        focusing(vec![folder.join("tpl/new.txt")], pass);
        let (here, there) = sides_at(&repo, Path::new("new.txt")).unwrap();
        assert!(!here.is_empty() && here == there, "{here:?} {there:?}");

        pair.write("folder", ".gitignore", "/secret.txt\n");
        pair.write("folder", "secret.txt", "s\n");
        pass();
        pass();
        assert_eq!(
            sides_at(&folder, Path::new("secret.txt")).unwrap(),
            (String::new(), String::new())
        );
        assert_eq!(
            ignoring_rule(&folder, Path::new("secret.txt")).as_deref(),
            Some(".gitignore:1:/secret.txt")
        );
        assert_eq!(ignoring_rule(&folder, Path::new("a.txt")), None);
    }

    /// A nested submodule the project's own tooling cloned in Personal
    /// before the IDE could give it — `git submodule update --init
    /// --recursive` with a filter, as busybar's `fbt` does — is a partial
    /// clone whose promisor is out of reach, and takes no push of the
    /// folder's fetched refs: git sends it a pack thin against objects its
    /// history names and it never fetched, and it cannot fetch them inside
    /// the push (2026-12-13: "could not fetch … from promisor remote").
    /// The share completes it from the folder, whose objects are whole,
    /// and the push goes through; nothing reaches for the network.
    #[test]
    fn a_partial_clone_in_personal_is_completed_from_the_folder() {
        let pair = nested_pair("subpartial", |inner| format!("file://{}", inner.display()));
        pair.git("inner", &["config", "uploadpack.allowFilter", "true"]);
        // Personal's copies, as the project's tooling made them: the outer
        // one whole, the inner one without its history's file contents,
        // and its promisor gone, as GitHub is from a push's quarantine.
        pair.git(
            "checkout",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "-q",
                "--init",
                "tpl",
            ],
        );
        pair.git(
            "checkout/tpl",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "-q",
                "--init",
                "--filter=blob:none",
                "deep",
            ],
        );
        pair.git(
            "checkout/tpl/deep",
            &["config", "remote.origin.url", "/nonexistent/remote"],
        );
        let missing = |side: &str| {
            pair.git(side, &["rev-list", "--objects", "--all", "--missing=print"])
                .lines()
                .filter(|l| l.starts_with('?'))
                .count()
        };
        let promised = || {
            std::process::Command::new("git")
                .current_dir(pair.dir.join("checkout/tpl/deep"))
                .args(["config", "--local", "--get-regexp", "promisor"])
                .output()
                .unwrap()
                .status
                .success()
        };
        assert!(missing("checkout/tpl/deep") > 0, "a partial clone");
        assert!(promised());
        // The folder fetched a branch that starts in the history Personal's
        // copy holds no file contents of.
        let recorded = pair.git("folder/tpl/deep", &["rev-parse", "HEAD"]);
        pair.git("folder/tpl/deep", &["checkout", "-q", "--detach", "HEAD~1"]);
        pair.write(
            "folder/tpl/deep",
            "deep.txt",
            &format!("{}more\n", long_text()),
        );
        pair.git("folder/tpl/deep", &["commit", "-q", "-am", "more"]);
        let feature = pair.git("folder/tpl/deep", &["rev-parse", "HEAD"]);
        pair.git(
            "folder/tpl/deep",
            &["checkout", "-q", "--detach", &recorded],
        );
        pair.git(
            "folder/tpl/deep",
            &["update-ref", "refs/remotes/origin/feature", &feature],
        );
        let (vm, keys) = loopback_vm(&pair);
        let files = in_the_vm(&pair.dir);
        let clone = pair.dir.join("folder/tpl/deep");
        let there = pair.dir.join("checkout/tpl/deep");
        // As it went before the share completed anything, remembered as a
        // failure against these refs.
        let refused = share_fetched_refs(&clone, &vm, &keys, &there, false);
        assert!(refused.is_err(), "the push into the partial clone");

        let folder = pair.dir.join("folder");
        let checkout = pair.dir.join("checkout");
        for n in 0..2 {
            sync_primary_peer_with(
                &folder,
                &vm,
                &keys,
                &files,
                &checkout,
                None,
                &|_, _, _| {},
                &|_| {},
            )
            .unwrap_or_else(|e| panic!("pass {n}: {e:#}"));
        }
        assert_eq!(missing("checkout/tpl/deep"), 0, "whole now");
        assert!(!promised(), "and no longer promised anything");
        assert_eq!(
            pair.git(
                "checkout/tpl/deep",
                &["rev-parse", "refs/remotes/origin/feature"]
            ),
            feature,
            "the folder's fetched refs went across"
        );
        assert_eq!(
            pair.git("checkout/tpl/deep", &["rev-parse", "HEAD"]),
            recorded
        );
        assert_eq!(
            std::fs::read_to_string(there.join("deep.txt")).unwrap(),
            "deep\n"
        );
    }

    /// Changes inside a submodule travel as the parent's do: one made in
    /// Personal's copy reaches the folder's clone, one made in the folder's
    /// clone reaches Personal's, and so does a commit — the whole sync, run
    /// against a stand-in ssh that runs git's far end on this machine.
    /// A submodule taken out on one side is taken out of the other where
    /// the other left it as the two agreed, its history kept where git
    /// keeps a removed submodule's; one taken out on one side and changed
    /// on the other stays, and is said; and one with edits of its own on
    /// the side it would be taken out of stays too
    /// (`taste_git::submodule_presence`).
    #[test]
    fn a_submodule_taken_out_on_one_side_is_taken_out_of_the_other() {
        let pair = Pair::new("subremove");
        for name in ["tpl", "ext", "lib"] {
            pair.git(".", &["init", "-q", "-b", "main", name]);
            pair.write(name, "lib.txt", &format!("{name}\n"));
            pair.git(name, &["add", "-A"]);
            pair.commit(name, "its first");
            let upstream = pair.dir.join(name).display().to_string();
            pair.git(
                "folder",
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "add",
                    "-q",
                    &upstream,
                    name,
                ],
            );
        }
        pair.commit("folder", "add three submodules");
        pair.git("checkout", &["pull", "-q"]);
        pair.git(
            "checkout",
            &["config", "receive.denyCurrentBranch", "updateInstead"],
        );
        let ssh = pair.dir.join("ssh");
        std::fs::write(
            &ssh,
            "#!/bin/sh\nfor last; do :; done\nexec sh -c \"$last\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let keys = Keys::at(pair.dir.join("keys")).with_ssh_for_tests(&ssh);
        let vm = Vm {
            domain: "test".into(),
            ssh: crate::provision::SshAddr::Loopback(22),
            workspace_root: pair.dir.join("folder"),
            state: crate::provision::VmState::Running,
            cloud: None,
        };
        let files = in_the_vm(&pair.dir);
        let folder = pair.dir.join("folder");
        let checkout = pair.dir.join("checkout");
        let said = std::cell::RefCell::new(Vec::<String>::new());
        let sync = |step: &str| {
            said.borrow_mut().clear();
            snapshot_in_checkout(&files, &checkout).unwrap();
            sync_primary_peer_with(
                &folder,
                &vm,
                &keys,
                &files,
                &checkout,
                None,
                &|_, _, _| {},
                &|line| said.borrow_mut().push(line.to_string()),
            )
            .unwrap_or_else(|e| panic!("{step}: {e:#}"))
        };
        let there = |p: &str| pair.dir.join(p).exists();
        for step in ["pass 1", "pass 2"] {
            sync(step);
        }
        for name in ["tpl", "ext", "lib"] {
            assert!(there(&format!("checkout/{name}/lib.txt")), "{name} shared");
        }
        let folder_git = taste_git::GitWorkspace::discover(&folder).unwrap();
        let agreed = folder_git.submodule_archive().unwrap().expect("recorded");
        assert_eq!(agreed.len(), 3, "{agreed:?}");

        // The folder takes tpl out, and has not committed: Personal's goes,
        // its history kept, and its pointer stays in Personal's index as a
        // deletion, since Personal's commit records it.
        pair.git("folder", &["rm", "-q", "tpl"]);
        let pass = sync("pass 3");
        assert!(!there("checkout/tpl/lib.txt"), "{pass:?}");
        assert!(there("checkout/.git/modules/tpl/HEAD"), "its history kept");
        assert!(there("checkout/ext/lib.txt") && there("checkout/lib/lib.txt"));
        sync("pass 4");
        let agreed = folder_git.submodule_archive().unwrap().unwrap();
        assert!(!agreed.contains_key(Path::new("tpl")), "{agreed:?}");
        pair.commit("folder", "take tpl out");
        let pass = sync("pass 5");
        assert_eq!(
            pair.git("checkout", &["rev-parse", "HEAD"]),
            pair.git("folder", &["rev-parse", "HEAD"]),
            "{pass:?}"
        );
        assert!(!there("checkout/tpl/lib.txt"));

        // Personal takes ext out and commits: the folder's goes too, its
        // history kept.
        pair.git("checkout", &["rm", "-q", "ext"]);
        pair.commit("checkout", "take ext out");
        sync("pass 6");
        let pass = sync("pass 7");
        assert!(!there("folder/ext/lib.txt"), "{pass:?}");
        assert!(there("folder/.git/modules/ext/HEAD"), "its history kept");
        assert!(there("folder/lib/lib.txt"));

        // Personal takes lib out while the folder's has an edit: it stays,
        // and the pass says why.
        pair.write("folder/lib", "lib.txt", "an edit of the folder's own\n");
        pair.git("checkout", &["rm", "-q", "-f", "lib"]);
        let pass = sync("pass 8");
        assert_eq!(
            std::fs::read_to_string(pair.dir.join("folder/lib/lib.txt")).unwrap(),
            "an edit of the folder's own\n",
            "{pass:?}"
        );
        assert!(
            pass.note
                .as_deref()
                .is_some_and(|n| n.contains("lib") && n.contains("edits of its own")),
            "{pass:?}"
        );
        assert!(
            folder_git
                .submodule_archive()
                .unwrap()
                .unwrap()
                .contains_key(Path::new("lib")),
            "still agreed, to be decided again"
        );

        // The folder puts tpl back, on the history git kept: Personal's
        // comes back on the history it kept too.
        let upstream = pair.dir.join("tpl").display().to_string();
        pair.git(
            "folder",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                "--force",
                &upstream,
                "tpl",
            ],
        );
        sync("pass 9");
        let pass = sync("pass 10");
        assert_eq!(
            std::fs::read_to_string(pair.dir.join("checkout/tpl/lib.txt")).unwrap_or_default(),
            "tpl\n",
            "{pass:?} {:#?}",
            said.borrow()
        );
        assert_eq!(
            pair.git("checkout/tpl", &["rev-parse", "HEAD"]),
            pair.git("folder/tpl", &["rev-parse", "HEAD"])
        );
    }

    /// The folder takes a submodule out while Personal has committed in it:
    /// neither side's is removed, and the pass says so.
    #[test]
    fn a_submodule_taken_out_here_and_changed_there_stays() {
        let pair = Pair::new("subremove-conflict");
        pair.git(".", &["init", "-q", "-b", "main", "tpl"]);
        pair.write("tpl", "lib.txt", "template\n");
        pair.git("tpl", &["add", "-A"]);
        pair.commit("tpl", "the template");
        let upstream = pair.dir.join("tpl").display().to_string();
        pair.git(
            "folder",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &upstream,
                "tpl",
            ],
        );
        pair.commit("folder", "add the template");
        pair.git("checkout", &["pull", "-q"]);
        pair.git(
            "checkout",
            &["config", "receive.denyCurrentBranch", "updateInstead"],
        );
        let ssh = pair.dir.join("ssh");
        std::fs::write(
            &ssh,
            "#!/bin/sh\nfor last; do :; done\nexec sh -c \"$last\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let keys = Keys::at(pair.dir.join("keys")).with_ssh_for_tests(&ssh);
        let vm = Vm {
            domain: "test".into(),
            ssh: crate::provision::SshAddr::Loopback(22),
            workspace_root: pair.dir.join("folder"),
            state: crate::provision::VmState::Running,
            cloud: None,
        };
        let files = in_the_vm(&pair.dir);
        let folder = pair.dir.join("folder");
        let checkout = pair.dir.join("checkout");
        let sync = |step: &str| {
            snapshot_in_checkout(&files, &checkout).unwrap();
            sync_primary_peer_with(
                &folder,
                &vm,
                &keys,
                &files,
                &checkout,
                None,
                &|_, _, _| {},
                &|_| {},
            )
            .unwrap_or_else(|e| panic!("{step}: {e:#}"))
        };
        sync("pass 1");
        sync("pass 2");
        assert!(pair.dir.join("checkout/tpl/lib.txt").exists());
        pair.write("checkout/tpl", "lib.txt", "Personal's\n");
        pair.git("checkout/tpl", &["commit", "-q", "-am", "Personal's"]);
        pair.git("folder", &["rm", "-q", "tpl"]);
        let pass = sync("pass 3");
        assert_eq!(
            std::fs::read_to_string(pair.dir.join("checkout/tpl/lib.txt")).unwrap(),
            "Personal's\n",
            "{pass:?}"
        );
        assert!(
            pass.note
                .as_deref()
                .is_some_and(|n| n.contains("taken out here and changed in Personal")),
            "{pass:?}"
        );
        let pass = sync("pass 4");
        assert!(pair.dir.join("checkout/tpl/lib.txt").exists(), "{pass:?}");
    }

    #[test]
    fn a_submodule_syncs_both_ways_as_the_parent_does() {
        let pair = Pair::new("subsync");
        pair.git(".", &["init", "-q", "-b", "main", "sub"]);
        pair.write("sub", "lib.txt", "template\n");
        pair.git("sub", &["add", "-A"]);
        pair.commit("sub", "the template");
        let sub = pair.dir.join("sub").display().to_string();
        pair.git(
            "folder",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &sub,
                "tpl",
            ],
        );
        pair.commit("folder", "add the template");
        pair.git("checkout", &["pull", "-q"]);
        pair.git(
            "checkout",
            &["config", "receive.denyCurrentBranch", "updateInstead"],
        );
        let ssh = pair.dir.join("ssh");
        std::fs::write(
            &ssh,
            "#!/bin/sh\nfor last; do :; done\nexec sh -c \"$last\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let keys = Keys::at(pair.dir.join("keys")).with_ssh_for_tests(&ssh);
        let vm = Vm {
            domain: "test".into(),
            ssh: crate::provision::SshAddr::Loopback(22),
            workspace_root: pair.dir.join("folder"),
            state: crate::provision::VmState::Running,
            cloud: None,
        };
        let files = in_the_vm(&pair.dir);
        let folder = pair.dir.join("folder");
        let checkout = pair.dir.join("checkout");
        let said = std::cell::RefCell::new(Vec::<String>::new());
        let sync = |step: &str| {
            snapshot_in_checkout(&files, &checkout).unwrap();
            sync_primary_peer_with(
                &folder,
                &vm,
                &keys,
                &files,
                &checkout,
                None,
                &|_, _, _| {},
                &|line| said.borrow_mut().push(line.to_string()),
            )
            .unwrap_or_else(|e| panic!("{step}: {e:#}"))
        };
        let read = |p: &str| std::fs::read_to_string(pair.dir.join(p)).unwrap_or_default();

        let first = sync("pass 1");
        // The pass said what it was doing as it went, the submodule's own
        // phases under its path.
        let said_now = said.borrow().clone();
        for phase in [
            "fetching Personal's branches and working copy",
            "giving Personal the submodule tpl (1 of 1)",
            "syncing the submodule tpl (1 of 1)",
            "tpl: fetching Personal's branches and working copy",
        ] {
            assert!(
                said_now.iter().any(|l| l == phase),
                "{phase} not in {said_now:#?}"
            );
        }
        assert_eq!(read("checkout/tpl/lib.txt"), "template\n", "{first:?}");
        assert_eq!(
            pair.git("checkout/tpl", &["branch", "--show-current"]),
            "main"
        );

        // Personal edits inside the submodule; the folder's clone follows.
        pair.write("checkout/tpl", "lib.txt", "changed in Personal\n");
        let pass = sync("pass 2");
        assert_eq!(
            read("folder/tpl/lib.txt"),
            "changed in Personal\n",
            "{pass:?}"
        );

        // The folder's clone gains a file; Personal's copy does too.
        pair.write("folder/tpl", "new.txt", "from the folder\n");
        let pass = sync("pass 3");
        assert_eq!(
            read("checkout/tpl/new.txt"),
            "from the folder\n",
            "{pass:?}"
        );
        let pass = sync("pass 4");
        assert!(pass.conflicts.is_empty(), "{pass:?}");

        // A commit in Personal's submodule reaches the folder's clone.
        pair.git("checkout/tpl", &["add", "-A"]);
        pair.commit("checkout/tpl", "made in Personal");
        sync("pass 5");
        let pass = sync("pass 6");
        assert_eq!(
            pair.git("folder/tpl", &["rev-parse", "HEAD"]),
            pair.git("checkout/tpl", &["rev-parse", "HEAD"]),
            "{pass:?}"
        );
        assert_eq!(read("folder/tpl/new.txt"), "from the folder\n");

        // A fetch in the folder's clone: its remote-tracking refs reach
        // Personal's copy, which cannot fetch for itself.
        let head = pair.git("folder/tpl", &["rev-parse", "HEAD"]);
        pair.git(
            "folder/tpl",
            &["update-ref", "refs/remotes/origin/feature", &head],
        );
        sync("pass 7");
        assert_eq!(
            pair.git(
                "checkout/tpl",
                &["rev-parse", "refs/remotes/origin/feature"]
            ),
            head
        );

        // A commit in the folder's clone, and the parent committed to
        // record it: one pass gives Personal both, the submodule's commit
        // with the parent's that records it, never the one without the
        // other for a pass.
        pair.write("folder/tpl", "lib.txt", "moved on\n");
        pair.git("folder/tpl", &["commit", "-q", "-am", "moved on"]);
        pair.git("folder", &["add", "tpl"]);
        pair.commit("folder", "record the template's new commit");
        sync("pass 8");
        assert_eq!(
            pair.git("checkout", &["rev-parse", "HEAD"]),
            pair.git("folder", &["rev-parse", "HEAD"]),
            "the parent's commit arrived"
        );
        assert_eq!(
            pair.git("checkout/tpl", &["rev-parse", "HEAD"]),
            pair.git("folder/tpl", &["rev-parse", "HEAD"]),
            "and the submodule's with it, in the same pass"
        );
        // A commit in the submodule alone: the pass that pushes it says so,
        // since its mirror waited and another pass is due.
        pair.write("folder/tpl", "lib.txt", "once more\n");
        pair.git("folder/tpl", &["commit", "-q", "-am", "once more"]);
        let pass = sync("pass 9");
        assert!(pass.pushed, "{pass:?}");
    }

    /// A directory renamed on either side arrives renamed on the other:
    /// its files under the new name, and nothing — not an empty directory —
    /// under the old one.
    #[test]
    fn a_directory_renamed_on_either_side_moves_on_the_other() {
        let pair = Pair::new("dirmove");
        pair.git(
            "checkout",
            &["config", "receive.denyCurrentBranch", "updateInstead"],
        );
        let ssh = pair.dir.join("ssh");
        std::fs::write(
            &ssh,
            "#!/bin/sh\nfor last; do :; done\nexec sh -c \"$last\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let keys = Keys::at(pair.dir.join("keys")).with_ssh_for_tests(&ssh);
        let vm = Vm {
            domain: "test".into(),
            ssh: crate::provision::SshAddr::Loopback(22),
            workspace_root: pair.dir.join("folder"),
            state: crate::provision::VmState::Running,
            cloud: None,
        };
        let files = in_the_vm(&pair.dir);
        let folder = pair.dir.join("folder");
        let checkout = pair.dir.join("checkout");
        let sync = |step: &str| {
            snapshot_in_checkout(&files, &checkout).unwrap();
            sync_primary_peer_with(
                &folder,
                &vm,
                &keys,
                &files,
                &checkout,
                None,
                &|_, _, _| {},
                &|_| {},
            )
            .unwrap_or_else(|e| panic!("{step}: {e:#}"))
        };
        let settle = |step: &str| {
            for pass in 0..4 {
                let done = sync(&format!("{step}, pass {pass}"));
                assert!(done.conflicts.is_empty(), "{step}: {done:?}");
            }
        };
        let read = |p: &str| std::fs::read_to_string(pair.dir.join(p)).ok();
        let gone = |p: &str| !pair.dir.join(p).exists();

        std::fs::create_dir_all(folder.join("docs/deep")).unwrap();
        pair.write("folder", "docs/a.md", "a\n");
        pair.write("folder", "docs/deep/b.md", "b\n");
        settle("the folder adds docs/");
        assert_eq!(read("checkout/docs/deep/b.md").as_deref(), Some("b\n"));

        std::fs::rename(folder.join("docs"), folder.join("notes")).unwrap();
        settle("the folder renames docs/ to notes/");
        assert_eq!(read("checkout/notes/a.md").as_deref(), Some("a\n"));
        assert_eq!(read("checkout/notes/deep/b.md").as_deref(), Some("b\n"));
        assert!(gone("checkout/docs"), "no docs/ left in the checkout");
        assert!(gone("folder/docs"), "nor written back to the folder");

        std::fs::rename(checkout.join("notes"), checkout.join("papers")).unwrap();
        settle("the checkout renames notes/ to papers/");
        assert_eq!(read("folder/papers/a.md").as_deref(), Some("a\n"));
        assert_eq!(read("folder/papers/deep/b.md").as_deref(), Some("b\n"));
        assert!(gone("folder/notes"), "no notes/ left in the folder");
        assert!(gone("checkout/notes"), "nor written back to the checkout");
    }

    /// A branch rewritten in Personal — an agent's rebase — follows into
    /// the folder when the folder's copy is the one the IDE last put
    /// there; one the user has committed to since stays as it is.
    #[test]
    fn a_branch_rebased_in_personal_follows_where_the_folder_holds_nothing_of_its_own() {
        let pair = Pair::new("rebased");
        pair.git(
            "checkout",
            &["config", "receive.denyCurrentBranch", "updateInstead"],
        );
        let ssh = pair.dir.join("ssh");
        std::fs::write(
            &ssh,
            "#!/bin/sh\nfor last; do :; done\nexec sh -c \"$last\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let keys = Keys::at(pair.dir.join("keys")).with_ssh_for_tests(&ssh);
        let vm = Vm {
            domain: "test".into(),
            ssh: crate::provision::SshAddr::Loopback(22),
            workspace_root: pair.dir.join("folder"),
            state: crate::provision::VmState::Running,
            cloud: None,
        };
        let files = in_the_vm(&pair.dir);
        let folder = pair.dir.join("folder");
        let checkout = pair.dir.join("checkout");
        let sync = || {
            snapshot_in_checkout(&files, &checkout).unwrap();
            sync_primary_peer_with(
                &folder,
                &vm,
                &keys,
                &files,
                &checkout,
                None,
                &|_, _, _| {},
                &|_| {},
            )
            .unwrap()
        };
        // Personal makes a branch; the folder is given its copy.
        pair.git("checkout", &["branch", "side"]);
        pair.git("checkout", &["switch", "-q", "side"]);
        pair.write("checkout", "b.txt", "on the side\n");
        pair.git("checkout", &["add", "-A"]);
        pair.commit("checkout", "side work");
        pair.git("checkout", &["switch", "-q", "main"]);
        sync();
        let before = pair.git("checkout", &["rev-parse", "side"]);
        assert_eq!(pair.git("folder", &["rev-parse", "side"]), before);
        // The agent rewrites it there.
        pair.git("checkout", &["switch", "-q", "side"]);
        pair.git(
            "checkout",
            &["commit", "-q", "--amend", "-m", "side work, rebased"],
        );
        pair.git("checkout", &["switch", "-q", "main"]);
        let pass = sync();
        let after = pair.git("checkout", &["rev-parse", "side"]);
        assert_ne!(before, after);
        assert_eq!(
            pair.git("folder", &["rev-parse", "side"]),
            after,
            "the IDE's copy follows the rewrite: {pass:?}"
        );
        // The user commits to the folder's copy; the next rewrite leaves it.
        pair.git("folder", &["switch", "-q", "side"]);
        pair.write("folder", "c.txt", "mine\n");
        pair.git("folder", &["add", "c.txt"]);
        pair.commit("folder", "my own");
        let mine = pair.git("folder", &["rev-parse", "side"]);
        pair.git("folder", &["switch", "-q", "main"]);
        pair.git("checkout", &["switch", "-q", "side"]);
        pair.git(
            "checkout",
            &["commit", "-q", "--amend", "-m", "rewritten again"],
        );
        pair.git("checkout", &["switch", "-q", "main"]);
        sync();
        assert_eq!(
            pair.git("folder", &["rev-parse", "side"]),
            mine,
            "the user's commit stays"
        );
    }

    /// A branch moved back in Personal — an agent's `git reset` — follows
    /// into the folder when the folder's copy is the one the IDE last put
    /// there, rather than going back to Personal as the folder's own
    /// commits; one the user has committed to since still goes. The reset
    /// that found this kept the dropped commit's file in the checkout,
    /// untracked and excluded there, which is the case posed.
    #[test]
    fn a_branch_reset_in_personal_follows_where_the_folder_holds_nothing_of_its_own() {
        let pair = Pair::new("reset");
        pair.git(
            "checkout",
            &["config", "receive.denyCurrentBranch", "updateInstead"],
        );
        let ssh = pair.dir.join("ssh");
        std::fs::write(
            &ssh,
            "#!/bin/sh\nfor last; do :; done\nexec sh -c \"$last\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let keys = Keys::at(pair.dir.join("keys")).with_ssh_for_tests(&ssh);
        let vm = Vm {
            domain: "test".into(),
            ssh: crate::provision::SshAddr::Loopback(22),
            workspace_root: pair.dir.join("folder"),
            state: crate::provision::VmState::Running,
            cloud: None,
        };
        let files = in_the_vm(&pair.dir);
        let folder = pair.dir.join("folder");
        let checkout = pair.dir.join("checkout");
        let sync = || {
            snapshot_in_checkout(&files, &checkout).unwrap();
            sync_primary_peer_with(
                &folder,
                &vm,
                &keys,
                &files,
                &checkout,
                None,
                &|_, _, _| {},
                &|_| {},
            )
            .unwrap()
        };
        sync();
        let kept = pair.git("checkout", &["rev-parse", "main"]);
        // The agent commits a document, and the folder is given it.
        pair.write("checkout", "feedback.md", "for the other team\n");
        pair.git("checkout", &["add", "-A"]);
        pair.commit("checkout", "add the feedback");
        sync();
        let dropped = pair.git("checkout", &["rev-parse", "main"]);
        assert_eq!(pair.git("folder", &["rev-parse", "main"]), dropped);
        // Then takes the commit back out, keeping the file, ignored there.
        pair.git("checkout", &["reset", "-q", &kept]);
        let exclude = checkout.join(".git/info/exclude");
        let mut rules = std::fs::read_to_string(&exclude).unwrap_or_default();
        rules.push_str("feedback.md\n");
        std::fs::write(&exclude, rules).unwrap();
        let pass = sync();
        assert_eq!(
            pair.git("checkout", &["rev-parse", "main"]),
            kept,
            "the reset stands in Personal: {pass:?}"
        );
        assert_eq!(
            pair.git("folder", &["rev-parse", "main"]),
            kept,
            "the folder follows it, so a push does not send the dropped commit: {pass:?}"
        );
        // A commit the user makes in the folder still goes to Personal.
        pair.write("folder", "mine.txt", "mine\n");
        pair.git("folder", &["add", "mine.txt"]);
        pair.commit("folder", "my own");
        let mine = pair.git("folder", &["rev-parse", "main"]);
        sync();
        assert_eq!(pair.git("checkout", &["rev-parse", "main"]), mine);
    }

    /// A folder detached at a commit — `git checkout <commit-ish>` — puts
    /// Personal there too, detached; and a switch back onto a branch starts
    /// from that commit, which is where the two then agree.
    #[test]
    fn a_detached_folder_detaches_the_checkout_and_back() {
        let pair = Pair::new("detach");
        let first = pair.git("folder", &["rev-parse", "HEAD"]);
        pair.write("folder", "a.txt", "two\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "second");
        pair.git("checkout", &["pull", "-q"]);
        pair.git("folder", &["checkout", "-q", "--detach", &first]);
        let folder = pair.dir.join("folder").display().to_string();
        let switch = |source: &str, branch: &str, from: &str| {
            pair.git(
                "checkout",
                &[
                    "fetch",
                    "-q",
                    &folder,
                    &format!("+{source}:refs/taste/staging/switch"),
                ],
            );
            vm_sh(&pair.dir.join("checkout"))
                .args([
                    "-c",
                    &sync_script(),
                    "taste-sync",
                    "refs/taste/staging/switch",
                    branch,
                    "",
                    "",
                    from,
                ])
                .output()
                .unwrap()
                .status
                .code()
                .unwrap_or(-1)
        };
        assert_eq!(switch(&first, "", "main"), 0);
        assert_eq!(pair.git("checkout", &["rev-parse", "HEAD"]), first);
        assert!(
            std::process::Command::new("git")
                .current_dir(pair.dir.join("checkout"))
                .args(["symbolic-ref", "-q", "HEAD"])
                .status()
                .unwrap()
                .code()
                == Some(1),
            "Personal is detached, not on a branch"
        );
        assert_eq!(
            pair.git("checkout", &["rev-parse", "refs/heads/main"]),
            pair.git("folder", &["rev-parse", "refs/heads/main"]),
            "detaching leaves Personal's main where it was"
        );

        // Back onto main, from the commit the two agreed on.
        pair.git("folder", &["switch", "-q", "main"]);
        assert_eq!(switch("main", "main", "main"), 2, "Personal is not on main");
        assert_eq!(switch("main", "main", &first), 0);
        assert_eq!(
            pair.git("checkout", &["symbolic-ref", "--short", "HEAD"]),
            "main"
        );
        assert_eq!(
            pair.git("checkout", &["rev-parse", "HEAD"]),
            pair.git("folder", &["rev-parse", "HEAD"])
        );
    }

    /// An ignored file of Personal's own, where the commit it is to move to
    /// has a tracked one, is nowhere else: named, and neither a rewrite nor
    /// a switch goes over it.
    #[test]
    fn an_ignored_file_is_not_written_over_by_a_rewrite_or_a_switch() {
        for switched in [false, true] {
            let pair = Pair::new(&format!("ignored-in-the-way-{switched}"));
            pair.write("folder", ".gitignore", "local.env\n");
            pair.git("folder", &["add", "-A"]);
            pair.commit("folder", "rules");
            assert_eq!(pair.sync(), 0);
            let agreed = pair.git("folder", &["rev-parse", "HEAD"]);
            pair.write("checkout", "local.env", "Personal's own\n");
            if switched {
                pair.git("folder", &["switch", "-q", "-c", "topic"]);
            } else {
                pair.git("folder", &["commit", "-q", "--amend", "-m", "again"]);
            }
            pair.write("folder", "local.env", "the folder's\n");
            pair.git("folder", &["add", "-f", "local.env"]);
            pair.commit("folder", "tracked now");
            let status = if switched {
                pair.switch("topic", "main")
            } else {
                pair.sync_rewrite(&agreed)
            };
            assert_eq!(status, 3, "switched {switched}");
            assert_eq!(
                std::fs::read_to_string(pair.dir.join("checkout/local.env")).unwrap(),
                "Personal's own\n",
                "switched {switched}"
            );
            assert_eq!(
                pair.git("checkout", &["rev-parse", "main"]),
                agreed,
                "switched {switched}"
            );
        }
    }

    /// A file the folder's commit brings, which Personal had as a new one of
    /// its own with the same words, is there after a stash that would not
    /// apply: taken out for the stash to go back over it, and left out, it
    /// read as one Personal had deleted, and went from the user's folder.
    #[test]
    fn a_commits_file_the_checkout_had_untracked_outlives_a_failed_pop() {
        let pair = Pair::new("same-untracked");
        pair.write("folder", "new.txt", "new\n");
        pair.write("folder", "a.txt", "folder's\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "new, and a change");
        pair.write("checkout", "new.txt", "new\n");
        pair.write("checkout", "a.txt", "checkout's own\n");
        assert_eq!(pair.sync(), 4);
        assert_eq!(pair.git("checkout", &["status", "--porcelain"]), "");
        assert_eq!(
            std::fs::read_to_string(pair.dir.join("checkout/new.txt")).unwrap(),
            "new\n"
        );
    }

    #[test]
    fn a_checkout_whose_work_differs_keeps_it_and_old_copies_are_pruned() {
        let pair = Pair::new("differs");
        // An earlier launch's stash, of work later committed as stashed.
        pair.write("checkout", "a.txt", "two\n");
        pair.git("checkout", &["stash", "push", "-q", "-m", "taste-ide-sync"]);
        pair.write("folder", "a.txt", "two\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "the work");
        // The checkout's own change, which the folder does not have and
        // which does not apply over the folder's next commit.
        pair.write("folder", "a.txt", "folder's\n");
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "more");
        pair.write("checkout", "a.txt", "checkout's own\n");
        assert_eq!(pair.sync(), 4);
        // The superseded copy is gone; the checkout's own work is kept.
        assert_eq!(pair.stashes(), 1);
        assert_eq!(
            pair.git("checkout", &["show", "stash@{0}:a.txt"]),
            "checkout's own"
        );
    }

    /// A VM here is core at its vsock CID, in the scp-like form git and
    /// systemd's proxy both take; a cloud host is core through its tunnel's
    /// port. Either with the absolute path.
    #[test]
    fn the_guest_url_names_core_the_address_and_the_absolute_path() {
        let vm = Vm {
            domain: "taste-a".into(),
            ssh: crate::provision::SshAddr::Vsock(40022),
            workspace_root: "/work/proj".into(),
            state: crate::provision::VmState::Running,
            cloud: None,
        };
        assert_eq!(
            guest_url(&vm, Path::new("/var/home/core/taste/799f/i-0001")),
            "core@vsock%40022:/var/home/core/taste/799f/i-0001"
        );
        let tunnelled = Vm {
            ssh: crate::provision::SshAddr::Loopback(40022),
            ..vm
        };
        assert_eq!(
            guest_url(&tunnelled, Path::new("/var/home/core/taste/799f/i-0001")),
            "ssh://core@127.0.0.1:40022/var/home/core/taste/799f/i-0001"
        );
    }

    /// The primary's refspecs keep the comparison namespace on the peer's
    /// side only: it is neither seeded into the checkout nor fetched back
    /// as an IDE ref, or a branch and its mirror would land on one name.
    #[test]
    fn the_comparison_namespace_never_crosses() {
        assert!(PRIMARY_SEED_REFSPECS.contains(&"^refs/taste/vm/*"));
        assert!(PRIMARY_SYNC_REFSPECS.contains(&"+refs/heads/*:refs/taste/vm/*"));
        // The folder's own: the mirror's baseline is never seeded into the
        // VM, and nothing of the IDE's but Personal's snapshot comes back —
        // not the backlog, not the checkout's tags over the folder's.
        assert!(PRIMARY_SEED_REFSPECS.contains(&"^refs/taste/mirror/*"));
        for spec in PRIMARY_SYNC_REFSPECS {
            let destination = spec.split(':').nth(1).unwrap();
            assert!(destination.starts_with("refs/taste/vm"), "{spec}");
        }
    }

    #[test]
    fn progress_prints_are_read_and_other_lines_are_not() {
        let p = GitProgress::parse("Writing objects:  45% (1364/3031), 40.20 MiB | 12.00 MiB/s")
            .unwrap();
        assert_eq!(p.phase, "Writing objects");
        assert!(!p.remote && !p.done);
        assert_eq!(p.percent, Some(45));
        assert_eq!(p.count, Some((1364, 3031)));
        assert_eq!(p.bytes.as_deref(), Some("40.20 MiB"));

        let p =
            GitProgress::parse("Writing objects: 100% (3031/3031), 90.01 MiB | 30.00 MiB/s, done.")
                .unwrap();
        assert!(p.done);
        assert_eq!(p.bytes.as_deref(), Some("90.01 MiB"));

        let p =
            GitProgress::parse("remote: Resolving deltas: 100% (800/800), done.\x1b[K").unwrap();
        assert!(p.remote && p.done);
        assert_eq!(p.phase, "Resolving deltas");
        assert_eq!(p.bytes, None);

        let p = GitProgress::parse("Enumerating objects: 3031, done.").unwrap();
        assert!(p.done && p.percent.is_none());

        assert_eq!(
            GitProgress::parse("Delta compression using up to 8 threads"),
            None
        );
        assert_eq!(
            GitProgress::parse("Total 3031 (delta 800), reused 0 (delta 0), pack-reused 0"),
            None
        );
        assert_eq!(
            GitProgress::parse("fatal: the remote end hung up unexpectedly"),
            None
        );
        assert_eq!(GitProgress::parse("To ssh://core@127.0.0.1:1/x"), None);
    }

    #[test]
    fn progress_is_worded_for_a_person() {
        let p = GitProgress::parse("Writing objects:  45% (1364/3031), 40.20 MiB | 12.00 MiB/s")
            .unwrap();
        assert_eq!(p.words(), "sending objects, 45% (1364 of 3031), 40.20 MiB");
        let p = GitProgress::parse("remote: Resolving deltas:  30% (240/800)").unwrap();
        assert_eq!(p.words(), "indexing them in the VM, 30% (240 of 800)");
    }

    /// A phase's first print and its last are due at once; the ones
    /// between wait their second.
    #[test]
    fn the_pace_lets_phases_through_and_holds_the_prints_between() {
        let mut pace = ProgressPace::default();
        let at = |pct: u8| {
            GitProgress::parse(&format!("Writing objects: {pct:>3}% ({pct}/100)")).unwrap()
        };
        assert!(pace.due(&at(1)));
        assert!(!pace.due(&at(2)));
        assert!(pace.due(&GitProgress::parse("Writing objects: 100% (100/100), done.").unwrap()));
        assert!(pace.due(&GitProgress::parse("remote: Resolving deltas:   0% (0/9)").unwrap()));
    }

    /// The refspecs are forced and cover branches, tags, and the IDE's own
    /// refs — which is where the snapshots are.
    #[test]
    fn the_peer_tracks_branches_tags_and_the_ides_refs() {
        assert!(PEER_REFSPECS.iter().all(|r| r.starts_with('+')));
        assert!(PEER_REFSPECS.iter().any(|r| r.contains("refs/taste/*")));
        assert!(PEER_REFSPECS.iter().any(|r| r.contains("refs/heads/*")));
    }

    /// The files service as a test sees it: this machine's files, each
    /// call counted as the round trip to the keeper it would be, and every
    /// program it runs marked as the VM's (`TASTE_PERF_SIDE=vm`), so a
    /// `git` on the PATH that logs itself can tell the two sides apart.
    #[derive(Debug, Default)]
    struct CountingFiles {
        calls: tracing_mutex::stdsync::Mutex<std::collections::BTreeMap<&'static str, usize>>,
    }

    impl CountingFiles {
        fn count(&self, op: &'static str) {
            *self.calls.lock().unwrap().entry(op).or_default() += 1;
        }

        fn taken(&self) -> std::collections::BTreeMap<&'static str, usize> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }

    impl taste_core::files::RemoteFiles for CountingFiles {
        fn describe(&self) -> String {
            "this machine, counted".into()
        }
        fn stat(&self, path: &Path) -> std::io::Result<taste_core::files::Stat> {
            self.count("stat");
            Files::Local.stat(path)
        }
        fn list(&self, path: &Path) -> std::io::Result<Vec<taste_core::files::Entry>> {
            self.count("list");
            Files::Local.list(path)
        }
        fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
            self.count("read");
            Files::Local.read(path)
        }
        fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
            self.count("write");
            Files::Local.write(path, bytes)
        }
        fn mkdir_all(&self, path: &Path) -> std::io::Result<()> {
            self.count("mkdir");
            Files::Local.mkdir_all(path)
        }
        fn remove(&self, path: &Path, recursive: bool) -> std::io::Result<()> {
            self.count("remove");
            Files::Local.remove(path, recursive)
        }
        fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.count("rename");
            Files::Local.rename(from, to)
        }
        fn exec(
            &self,
            cwd: &Path,
            argv: &[String],
        ) -> std::io::Result<taste_core::files::ExecOutput> {
            self.count("exec");
            let (program, args) = argv.split_first().expect("a program");
            let output = std::process::Command::new(program)
                .args(args)
                .current_dir(cwd)
                .env("TASTE_PERF_SIDE", "vm")
                .stdin(std::process::Stdio::null())
                .output()?;
            Ok(taste_core::files::ExecOutput {
                status: output.status.code().unwrap_or(-1),
                stdout: output.stdout,
                stderr: output.stderr,
            })
        }
    }

    /// What one pass of a quiet pair costs, counted: the host's git
    /// processes by subcommand, the VM's, the ssh connections (a fetch or a
    /// push each), and the files service's round trips by kind. A folder
    /// with three submodules, one of them nested in another, and Personal
    /// holding all three, settled first, so the pass measured is one with
    /// nothing to do — the steady state every watcher event pays for
    /// (docs/spikes/sync-cost.md).
    ///
    /// `cargo test -p taste-devcontainer perf_ -- --ignored --nocapture
    /// --test-threads=1`: it puts a logging `git` first on this process's
    /// PATH, which no other test may share.
    #[test]
    #[ignore]
    fn perf_a_quiet_pass_with_nested_submodules() {
        let pair = Pair::new("perfpass");
        let log = pair.dir.join("spawns.log");
        // A `git` that says which side ran it and what it ran, then runs
        // the real one; and an ssh that says what it carried.
        let bin = pair.dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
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
        exe(
            &bin.join("git"),
            format!(
                "#!/bin/sh\nprintf '%s git %s\\n' \"${{TASTE_PERF_SIDE:-host}}\" \"$*\" >> '{}'\n\
                 exec '{real}' \"$@\"\n",
                log.display()
            ),
        );
        let ssh = pair.dir.join("ssh");
        exe(
            &ssh,
            format!(
                "#!/bin/sh\nfor last; do :; done\nprintf 'ssh %s\\n' \"$last\" >> '{}'\n\
                 TASTE_PERF_SIDE=vm exec sh -c \"$last\"\n",
                log.display()
            ),
        );
        // The three submodules' own repositories; `deep` inside `tpl`.
        for name in ["ext", "tpl", "deep"] {
            pair.git(".", &["init", "-q", "-b", "main", name]);
            for n in 0..20 {
                pair.write(name, &format!("f{n}.txt"), &format!("{name} {n}\n"));
            }
            pair.git(name, &["add", "-A"]);
            pair.commit(name, name);
        }
        let deep = pair.dir.join("deep").display().to_string();
        pair.git(
            "tpl",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &deep,
                "deep",
            ],
        );
        pair.commit("tpl", "add deep");
        for name in ["ext", "tpl"] {
            let url = pair.dir.join(name).display().to_string();
            pair.git(
                "folder",
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "add",
                    "-q",
                    &url,
                    name,
                ],
            );
        }
        for n in 0..50 {
            pair.write("folder", &format!("p{n}.txt"), &format!("parent {n}\n"));
        }
        pair.git("folder", &["add", "-A"]);
        pair.commit("folder", "add the submodules");
        let recursive = [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "-q",
            "--init",
            "--recursive",
        ];
        pair.git("folder", &recursive);
        pair.git("checkout", &["pull", "-q"]);
        pair.git("checkout", &recursive);
        for side in [
            "checkout",
            "checkout/ext",
            "checkout/tpl",
            "checkout/tpl/deep",
        ] {
            pair.git(
                side,
                &["config", "receive.denyCurrentBranch", "updateInstead"],
            );
        }
        let keys = Keys::at(pair.dir.join("keys")).with_ssh_for_tests(&ssh);
        let vm = Vm {
            domain: "test".into(),
            ssh: crate::provision::SshAddr::Loopback(22),
            workspace_root: pair.dir.join("folder"),
            state: crate::provision::VmState::Running,
            cloud: None,
        };
        let counting = std::sync::Arc::new(CountingFiles::default());
        let files = Files::Remote(counting.clone());
        let folder = pair.dir.join("folder");
        let checkout = pair.dir.join("checkout");
        let path = std::env::var_os("PATH").unwrap_or_default();
        std::env::set_var(
            "PATH",
            format!("{}:{}", bin.display(), path.to_string_lossy()),
        );
        let pass = |step: &str| {
            sync_primary_peer_with(
                &folder,
                &vm,
                &keys,
                &files,
                &checkout,
                None,
                &|_, _, _| {},
                &|_| {},
            )
            .unwrap_or_else(|e| panic!("{step}: {e:#}"))
        };
        let mut settled_after = None;
        for n in 1..=8 {
            let sync = pass(&format!("settling, pass {n}"));
            if sync.sent == 0 && sync.received == 0 && sync.missed == 0 && !sync.pushed {
                settled_after = Some(n);
                break;
            }
        }
        // Two quiet passes more, so whatever a first meeting records is
        // recorded, then the one measured.
        pass("quiet 1");
        pass("quiet 2");
        let _ = std::fs::remove_file(&log);
        counting.taken();
        let began = std::time::Instant::now();
        let measured = pass("measured");
        let took = began.elapsed();
        std::env::set_var("PATH", path);
        let calls = counting.taken();
        let lines = std::fs::read_to_string(&log).unwrap_or_default();
        // The subcommand: the first word after git's own options.
        let mut by_side: std::collections::BTreeMap<
            String,
            std::collections::BTreeMap<String, usize>,
        > = Default::default();
        let mut ssh_carried: std::collections::BTreeMap<String, usize> = Default::default();
        for line in lines.lines() {
            if let Some(rest) = line.strip_prefix("ssh ") {
                let verb = rest.split_whitespace().next().unwrap_or("?").to_string();
                *ssh_carried.entry(verb).or_default() += 1;
                continue;
            }
            let mut words = line.split_whitespace();
            let side = words.next().unwrap_or("?").to_string();
            words.next();
            let mut verb = "?".to_string();
            while let Some(word) = words.next() {
                match word {
                    "-c" | "-C" | "--git-dir" | "--work-tree" => {
                        words.next();
                    }
                    w if w.starts_with('-') => {}
                    w => {
                        verb = w.to_string();
                        break;
                    }
                }
            }
            *by_side.entry(side).or_default().entry(verb).or_default() += 1;
        }
        eprintln!("settled after {settled_after:?} pass(es); the measured pass: {measured:?}");
        eprintln!("took {:.0} ms", took.as_secs_f64() * 1000.0);
        for (side, verbs) in &by_side {
            let total: usize = verbs.values().sum();
            eprintln!("{side} git processes: {total} {verbs:?}");
        }
        eprintln!(
            "ssh connections: {} {ssh_carried:?}",
            ssh_carried.values().sum::<usize>()
        );
        eprintln!(
            "files service round trips: {} {calls:?}",
            calls.values().sum::<usize>()
        );
    }
}
