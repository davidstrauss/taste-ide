//! The keeper as a process: `taste-keep <folder>`, the IDE's own binary
//! under another name, run as a transient systemd user unit per workspace
//! (docs/spikes/agent-continuity.md, phase 5).
//!
//! It holds the project's credential — the same auth proxy an IDE runs —
//! and serves model access only down the environment channels' streams,
//! with no port of its own (David, 2026-12-02: credentials stay in the IDE
//! or another client, never in a VM). It assembles the same window-free
//! core an IDE does ([`crate::Core`]), attaches to the environments that
//! already run ([`taste_devcontainer::EnvironmentRegistry::attach_running`]),
//! and serves their agents ([`crate::keep::Keep`]). It starts nothing.
//!
//! **One supervisor per folder still holds.** The keeper takes the
//! folder's instance lock (`taste_core::instance`), waiting on it while an
//! IDE has it — which is how a keeper started beside a running IDE stands
//! by for its crash. A SIGTERM — `systemctl --user stop`, which is how a
//! returning IDE asks — lets the lock go at once and drains: the returning
//! IDE takes the lock, attaches, and the keeper exits once what it serves
//! is done, within ten minutes.
//!
//! **Its hello** is a small file beside the lock, `<key>.keeper`: its pid,
//! and whether it is waiting for the lock or serving. A closing IDE that
//! has handed the lock over waits for "serving" before it goes.
//!
//! **Units** are named `taste-keep-<workspace key>-<scope>-<n>`, where the
//! scope is a hash of the state directory, so a test's scratch state never
//! meets the user's own keepers. They are started and stopped through
//! `systemd-run --user` and `systemctl --user`, the documented doors, via
//! `flatpak-spawn --host` inside the Flatpak. Whether a keeper outlives a
//! logout is the user's lingering setting, which nothing here reads or
//! changes.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use taste_core::environment::workspace_key;

use crate::keep::{Ending, Keep, Target, Timing};

/// The phases a hello names.
pub const WAITING: &str = "waiting";
pub const SERVING: &str = "serving";
pub const DRAINING: &str = "draining";

/// What a keeper says of itself, beside the folder's lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub pid: u32,
    pub phase: String,
    /// Agents attached, once serving.
    #[serde(default)]
    pub attached: usize,
}

fn hello_path(root: &Path) -> PathBuf {
    taste_core::instance::supervision_dir().join(format!("{}.keeper", workspace_key(root)))
}

/// The hello of the keeper of `root`, while its process lives.
pub fn hello(root: &Path) -> Option<Hello> {
    let text = std::fs::read_to_string(hello_path(root)).ok()?;
    let hello: Hello = serde_json::from_str(&text).ok()?;
    Path::new(&format!("/proc/{}", hello.pid))
        .exists()
        .then_some(hello)
}

fn say_hello(root: &Path, phase: &str, attached: usize) {
    let path = hello_path(root);
    let hello = Hello {
        pid: std::process::id(),
        phase: phase.into(),
        attached,
    };
    let part = path.with_extension("keeper.part");
    let written = std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")))
        .and_then(|()| std::fs::write(&part, serde_json::to_vec(&hello).unwrap_or_default()))
        .and_then(|()| std::fs::rename(&part, &path));
    if let Err(e) = written {
        tracing::warn!("keeper: writing its hello: {e}");
    }
}

fn say_goodbye(root: &Path) {
    if hello(root).is_some_and(|h| h.pid == std::process::id()) {
        let _ = std::fs::remove_file(hello_path(root));
    }
}

/// The keeper's process: wait for the folder's lock, serve, and end.
/// What it ended with, as an exit code.
pub fn main(root: PathBuf) -> i32 {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("taste-keep: no runtime: {e}");
            return 1;
        }
    };
    let ending = runtime.block_on(run(root, Timing::default()));
    tracing::info!("keeper: ended ({ending:?})");
    // What it served is done or past its bound; nothing left on the
    // runtime is worth waiting for.
    runtime.shutdown_timeout(Duration::from_secs(1));
    0
}

/// How the process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// Stopped while it waited for the lock: it never served.
    StoodDown,
    Served(Ending),
}

/// Wait for the folder's lock, or for a stop: `None` when stopped first.
async fn wait_for_lock(
    root: &Path,
    term: &mut tokio::signal::unix::Signal,
) -> Option<taste_core::instance::SupervisionLock> {
    say_hello(root, WAITING, 0);
    loop {
        match taste_core::instance::claim(root) {
            taste_core::instance::Supervision::Granted(lock) => return Some(lock),
            taste_core::instance::Supervision::HeldElsewhere { .. } => {
                tokio::select! {
                    _ = term.recv() => {
                        say_goodbye(root);
                        return None;
                    }
                    () = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }
        }
    }
}

fn terminate() -> Option<tokio::signal::unix::Signal> {
    use tokio::signal::unix::{signal, SignalKind};
    match signal(SignalKind::terminate()) {
        Ok(term) => Some(term),
        Err(e) => {
            tracing::warn!("keeper: SIGTERM cannot be watched: {e}");
            None
        }
    }
}

/// [`main`]'s work, on the current runtime.
pub async fn run(root: PathBuf, timing: Timing) -> Exit {
    let Some(mut term) = terminate() else {
        return Exit::StoodDown;
    };
    let Some(lock) = wait_for_lock(&root, &mut term).await else {
        return Exit::StoodDown;
    };
    tracing::info!("keeper: serving {}", root.display());
    let runtime = tokio::runtime::Handle::current();
    // No port: model access only down the channels' streams.
    taste_acp::authproxy::start_streams_only(&runtime, &root);
    let workspace = taste_core::Workspace::open(root.clone());
    let state = {
        let root = root.clone();
        tokio::task::spawn_blocking(move || taste_core::state::load(&root))
            .await
            .unwrap_or_default()
    };
    workspace.standing.hydrate_from(&state);
    let core = crate::Core::assemble_headless(root.clone(), workspace.clone(), &runtime);
    core.serve_channels();
    let mut targets = Vec::new();
    for env in core.environments.attach_running().await {
        let Some(entry) = state.chat_for(&env) else {
            continue;
        };
        match target_for(&core, entry).await {
            Ok(target) => targets.push(target),
            Err(why) => tracing::info!("keeper: {env}: {why}"),
        }
    }
    serve(
        root,
        timing,
        workspace.standing.clone(),
        core.server.clone(),
        targets,
        lock,
        term,
    )
    .await
}

/// A keeper serving what `prepare` gives it rather than what it finds
/// running, for the tests: the same [`Keep`], with the server it is given
/// and this process's proxy, and the lock waited for and let go on a stop
/// as [`run`] does. `prepare` runs once the lock is held — a standby opens
/// nothing before then — and gives the server and the targets.
pub async fn run_with_targets(
    root: PathBuf,
    timing: Timing,
    prepare: impl std::future::Future<Output = (Arc<taste_mcp::McpServer>, Vec<Target>)>,
) -> Exit {
    let Some(mut term) = terminate() else {
        return Exit::StoodDown;
    };
    let Some(lock) = wait_for_lock(&root, &mut term).await else {
        return Exit::StoodDown;
    };
    let standing = taste_core::StandingAnswers::new(&root);
    standing.hydrate_from(&taste_core::state::load(&root));
    let (server, targets) = prepare.await;
    serve(root, timing, standing, server, targets, lock, term).await
}

/// Serve `targets` with the lock held: a stop lets it go at once and
/// drains.
async fn serve(
    root: PathBuf,
    timing: Timing,
    standing: taste_core::StandingAnswers,
    server: Arc<taste_mcp::McpServer>,
    targets: Vec<Target>,
    lock: taste_core::instance::SupervisionLock,
    mut term: tokio::signal::unix::Signal,
) -> Exit {
    let keep = Keep::new(
        crate::queue::Queue::for_workspace(&root),
        standing,
        &server,
        timing,
    );
    let envs: Vec<String> = targets.iter().map(|t| t.env.to_string()).collect();
    for target in targets {
        keep.attach(target);
    }
    say_hello(&root, SERVING, keep.attached());
    let draining = keep.clone();
    let root_for_term = root.clone();
    tokio::spawn(async move {
        if term.recv().await.is_some() {
            drop(lock);
            tracing::info!("keeper: asked to stop; the lock is free, draining");
            say_hello(&root_for_term, DRAINING, draining.attached());
            draining.drain();
        }
    });
    let ending = keep.run(move || in_flight(&server, &envs)).await;
    say_goodbye(&root);
    Exit::Served(ending)
}

/// What the drain waits on: model requests through this process's proxy
/// for the environments it attached to, and tool calls through its server.
fn in_flight(server: &taste_mcp::McpServer, envs: &[String]) -> usize {
    let requests = taste_acp::authproxy::handle().map_or(0, |proxy| {
        envs.iter()
            .map(|env| proxy.traffic(env).in_flight as usize)
            .sum::<usize>()
    });
    requests + server.calls_in_flight()
}

/// The target for an environment's chat: its conversation, and where its
/// agent runs, as the chat itself aims a spawn there.
async fn target_for(
    core: &crate::Core,
    entry: &taste_core::state::ChatEntry,
) -> Result<Target, String> {
    let env = entry.environment.clone();
    let session = entry
        .session_id
        .clone()
        .ok_or("its chat has no conversation")?;
    let agent = entry
        .agent_id
        .clone()
        .unwrap_or_else(|| taste_acp::CLAUDE_CODE.to_string());
    let spec = taste_acp::builtin_agents()
        .into_iter()
        .find(|spec| spec.id == agent)
        .ok_or_else(|| format!("no agent {agent} in this build"))?;
    let supervisor = core
        .environments
        .get(&env)
        .ok_or("no such environment here")?;
    let channel = supervisor
        .ensure_channel()
        .await
        .map_err(|e| format!("its channel: {e:#}"))?;
    let paths = channel.paths().clone();
    let auth = taste_acp::authproxy::proxies(&spec).then(|| taste_acp::AuthForward {
        socket: paths.auth.clone(),
    });
    let relocation = taste_acp::Relocation {
        container: supervisor.container_name(),
        user: supervisor.container_user(),
        podman: supervisor.substrate().target().clone(),
        mcp_socket: paths.mcp.clone(),
        auth,
        node_bin: supervisor.agent_node_bin().map(PathBuf::from),
        task_dir: supervisor.agent_task_dir().map(PathBuf::from),
        task_wrapper: Some(paths.task_wrapper.clone()),
        host: Some(taste_acp::HostAgent {
            link: supervisor.host_link(),
            name: taste_core::agent_host::CHAT_AGENT.into(),
        }),
    };
    let bridge = std::env::current_exe()
        .map(|exe| exe.display().to_string())
        .unwrap_or_default();
    let aim = taste_acp::AgentAim::for_checkout(
        core.workspace.root(),
        env.clone(),
        supervisor.checkout().path().to_path_buf(),
        supervisor.files(),
        &bridge,
        supervisor.exec().is_container(),
    );
    Ok(Target {
        env,
        session,
        spec,
        cwd: aim.cwd,
        files: aim.files,
        workspace_root: core.workspace.root().to_path_buf(),
        home_volume: aim.home_volume,
        relocation,
        safe_mode: aim.safe_mode,
        auto_approve: entry.auto_approve,
    })
}

// --- units -----------------------------------------------------------------

/// The prefix every keeper unit of `root` is named with, scoped to this
/// state directory.
pub fn unit_prefix(root: &Path) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    taste_core::instance::supervision_dir().hash(&mut hasher);
    format!(
        "taste-keep-{}-{:08x}",
        workspace_key(root),
        hasher.finish() as u32
    )
}

fn in_flatpak() -> bool {
    Path::new("/.flatpak-info").exists()
}

/// A command run on the host: `flatpak-spawn --host` inside the Flatpak.
fn host_command(program: &str) -> Command {
    if in_flatpak() {
        let mut command = Command::new("flatpak-spawn");
        command.args(["--host", program]);
        command
    } else {
        Command::new(program)
    }
}

/// `root`'s keeper units that are active or on their way.
pub fn units(root: &Path) -> Vec<String> {
    listed(&[format!("{}-*", unit_prefix(root))])
}

/// The keeper units matching `patterns` that are active or on their way
/// in or out — a unit stopping is `deactivating` until its drain ends,
/// which `systemctl is-active` already calls not active.
fn listed(patterns: &[String]) -> Vec<String> {
    let output = host_command("systemctl")
        .args([
            "--user",
            "list-units",
            "--plain",
            "--no-legend",
            "--no-pager",
            "--state=active,activating,deactivating,reloading",
        ])
        .args(patterns)
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|unit| unit.starts_with("taste-keep-"))
        .map(|unit| unit.trim_end_matches(".service").to_string())
        .collect()
}

/// What the IDE's environment the keeper is given: where its state,
/// data, and cache are, how it finds its tools, and how the proxy was
/// configured — and no credential, which the keeper reads from the
/// project's own file as an IDE does.
const PASSED: &[&str] = &[
    "XDG_STATE_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "PATH",
    "RUST_LOG",
    "TASTE_AUTH_PROXY",
    "TASTE_AUTH_PROXY_UPSTREAM",
    "TASTE_ANTHROPIC_CREDENTIALS",
];

/// Start a keeper for `root` as a transient user unit: its name.
pub fn start_unit(root: &Path) -> Result<String, String> {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let unit = format!(
        "{}-{}-{}",
        unit_prefix(root),
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let mut command = host_command("systemd-run");
    command.args([
        "--user",
        "--quiet",
        "--collect",
        &format!("--unit={unit}"),
        "--description=Taste keeper: serves a workspace's agents while no IDE is open",
        // SIGTERM to the keeper alone, which drains; anything left after
        // the drain's bound is killed with it.
        "-p",
        "KillMode=mixed",
        "-p",
        "TimeoutStopSec=660",
    ]);
    for name in PASSED {
        if let Ok(value) = std::env::var(name) {
            command.arg(format!("--setenv={name}={value}"));
        }
    }
    match std::env::var("FLATPAK_ID") {
        Ok(app) if in_flatpak() => {
            command.args(["flatpak", "run", "--command=taste-keep", &app]);
        }
        _ => {
            let exe = std::env::current_exe().map_err(|e| format!("this binary: {e}"))?;
            command.arg(exe).arg("--keep");
        }
    }
    command.arg(root);
    let output = command.output().map_err(|e| format!("systemd-run: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "systemd-run: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(unit)
}

/// Ask `root`'s keepers to stop — each lets the folder's lock go at once
/// and drains — and wait, at most `bound`, for the lock to be free. The
/// units asked; blocking.
pub fn stand_down(root: &Path, bound: Duration) -> Vec<String> {
    let units = units(root);
    if units.is_empty() {
        return units;
    }
    let _ = host_command("systemctl")
        .args(["--user", "stop", "--no-block"])
        .args(&units)
        .status();
    let began = Instant::now();
    while taste_core::instance::held_elsewhere(root) && began.elapsed() < bound {
        std::thread::sleep(Duration::from_millis(100));
    }
    units
}

/// Wait, at most `bound`, until none of `units` is running or stopping. Whether
/// they all went; blocking.
pub fn wait_gone(units: &[String], bound: Duration) -> bool {
    let began = Instant::now();
    let patterns: Vec<String> = units.iter().map(|unit| format!("{unit}.service")).collect();
    loop {
        if units.is_empty() || listed(&patterns).is_empty() {
            return true;
        }
        if began.elapsed() >= bound {
            return false;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// A keeper of `root` standing by, started if none is. Blocking.
pub fn stand_by(root: &Path) -> Result<(), String> {
    if units(root).is_empty() {
        start_unit(root)?;
    }
    Ok(())
}

/// Hand `root` to its keeper: one is started if none stands by, and its
/// hello waited for until it says it is serving, at most `bound`. Called
/// once the lock is let go. What it said; blocking.
pub fn hand_over(root: &Path, bound: Duration) -> Result<Hello, String> {
    stand_by(root)?;
    let began = Instant::now();
    loop {
        if let Some(hello) = hello(root).filter(|h| h.phase == SERVING) {
            return Ok(hello);
        }
        if began.elapsed() >= bound {
            return Err(format!(
                "the keeper did not say it was serving within {} s",
                bound.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unit's name is the workspace's and this state directory's, so a
    /// test's scratch state never names the user's own keepers.
    #[test]
    fn a_unit_is_named_for_its_workspace_and_its_state() {
        let root = Path::new("/work/project");
        let prefix = unit_prefix(root);
        assert!(prefix.starts_with(&format!("taste-keep-{}-", workspace_key(root))));
        assert_eq!(prefix, unit_prefix(root), "stable");
        assert_ne!(prefix, unit_prefix(Path::new("/work/other")));
    }
}
