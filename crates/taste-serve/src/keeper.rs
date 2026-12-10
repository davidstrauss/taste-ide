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
//! by for its crash.
//!
//! **A returning IDE asks it to stand down** by writing a request beside
//! its hello, `<key>.keeper.stop`, saying when it asked. A keeper that
//! started before then lets the lock go at once and drains: the returning
//! IDE takes the lock, attaches, and the keeper exits on its own once what
//! it serves is done, within ten minutes. A file is the door rather than a
//! signal because a signal may not arrive: under the Flatpak the unit's
//! main process is `flatpak run`, and nothing says bwrap passes a SIGTERM
//! into the sandbox. A SIGTERM still drains the same way when it does
//! arrive, and `systemctl --user stop` is only the fallback, for a keeper
//! that did not let the lock go when asked, or did not go after its drain.
//!
//! **Its hello** is a small file beside the lock, `<key>.keeper`: its pid,
//! and whether it is waiting for the lock or serving. A closing IDE that
//! has handed the lock over waits for "serving" before it goes.
//!
//! **It tells the guests it is not the IDE.** Its attachments are clients
//! of each VM's podman socket, which is what a guest's idle power-off
//! takes for the IDE being there, so a VM it served never began counting
//! towards its power-off. Once it holds the lock and has attached, it
//! writes a marker in each running VM of the workspace on this machine
//! (`taste_devcontainer::provision::GUEST_KEEPER_MARKER`), and the guest
//! runs its rules as if no client were there — the agents' busy markers
//! hold it up, and the eight hours count. It removes its own marker as it
//! exits, and a returning window removes any at its reconcile. The write
//! is done before the stop is watched, so the lock is let go only once the
//! marker is written, and a window, which reconciles only once it holds
//! the lock, always removes it after.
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

use taste_devcontainer::provision::KeeperMark;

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

/// The keepers as the registry asks after them
/// ([`taste_devcontainer::KeeperDoor`]): whether one serves a folder, by
/// its hello, and its stand-down, for a VM another project needs the room
/// of.
pub struct Door;

impl taste_devcontainer::KeeperDoor for Door {
    /// From its hello's time: written "serving" once, as the keeper takes
    /// the folder from the window that closed.
    fn serving_for(&self, root: &Path) -> Option<Duration> {
        hello(root).filter(|hello| hello.phase != WAITING)?;
        let written = std::fs::metadata(hello_path(root)).ok()?.modified().ok()?;
        Some(written.elapsed().unwrap_or_default())
    }

    fn stand_down(&self, root: &Path) {
        stand_down(root, Duration::from_secs(20));
    }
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

/// Where a returning IDE asks `root`'s keepers to stand down.
fn request_path(root: &Path) -> PathBuf {
    taste_core::instance::supervision_dir().join(format!("{}.keeper.stop", workspace_key(root)))
}

/// A request to stand down: every keeper that started before `at_ms` (Unix
/// milliseconds) is asked. A keeper started after it — the returning IDE's
/// own standby — is not, so the file needs no removing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct StopRequest {
    at_ms: u64,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Ask `root`'s keepers to stand down: each that started before now lets
/// the folder's lock go and drains, by itself, within a quarter second.
pub fn ask_to_stand_down(root: &Path) -> std::io::Result<()> {
    let path = request_path(root);
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")))?;
    let part = path.with_extension("stop.part");
    let request = StopRequest { at_ms: now_ms() };
    std::fs::write(&part, serde_json::to_vec(&request).unwrap_or_default())?;
    std::fs::rename(&part, &path)
}

/// Whether a keeper of `root` that started at `started_ms` has been asked
/// to stand down.
fn asked_to_stand_down(root: &Path, started_ms: u64) -> bool {
    std::fs::read(request_path(root))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<StopRequest>(&bytes).ok())
        .is_some_and(|request| request.at_ms >= started_ms)
}

/// What stops a keeper: a returning IDE's request, or a SIGTERM. Polled
/// every quarter second; which one it was.
async fn stop_asked(
    root: &Path,
    started_ms: u64,
    term: &mut Option<tokio::signal::unix::Signal>,
) -> &'static str {
    loop {
        if asked_to_stand_down(root, started_ms) {
            return "a returning IDE asked";
        }
        tokio::select! {
            Some(()) = async {
                match term.as_mut() {
                    Some(term) => term.recv().await,
                    None => std::future::pending().await,
                }
            } => return "SIGTERM",
            () = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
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
    started_ms: u64,
    term: &mut Option<tokio::signal::unix::Signal>,
) -> Option<taste_core::instance::SupervisionLock> {
    say_hello(root, WAITING, 0);
    loop {
        match taste_core::instance::claim(root) {
            taste_core::instance::Supervision::Granted(lock) => return Some(lock),
            taste_core::instance::Supervision::HeldElsewhere { .. } => {
                tokio::select! {
                    why = stop_asked(root, started_ms, term) => {
                        tracing::info!("keeper: stood down before serving ({why})");
                        say_goodbye(root);
                        return None;
                    }
                    () = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }
        }
    }
}

/// SIGTERM, watched when it can be: a keeper that cannot watch it still
/// stands down when asked through its request file.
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

/// A future the marks give back.
pub type MarkFuture<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;

/// What tells the guests a keeper serves that it, not a window, is
/// attached (the module's "It tells the guests it is not the IDE").
pub trait GuestMarks: Send + Sync {
    /// The keeper holds the lock and has attached: its marker written,
    /// holding `token`.
    fn mark<'a>(&'a self, token: &'a str) -> MarkFuture<'a>;
    /// The keeper is going: its marker removed, if it is still its own.
    fn unmark<'a>(&'a self, token: &'a str) -> MarkFuture<'a>;
}

/// The guests of the workspace's running VMs on this machine, told over
/// their ssh ([`taste_devcontainer::EnvironmentRegistry::keeper_mark`]).
struct VmMarks(Arc<taste_devcontainer::EnvironmentRegistry>);

impl GuestMarks for VmMarks {
    fn mark<'a>(&'a self, token: &'a str) -> MarkFuture<'a> {
        Box::pin(async move {
            let told = self
                .0
                .keeper_mark(&KeeperMark::Set(token.to_string()))
                .await;
            tracing::info!("keeper: told {told:?} that a keeper, not the IDE, is attached");
        })
    }

    fn unmark<'a>(&'a self, token: &'a str) -> MarkFuture<'a> {
        Box::pin(async move {
            let told = self
                .0
                .keeper_mark(&KeeperMark::Clear(token.to_string()))
                .await;
            tracing::info!("keeper: its marker removed from {told:?}");
        })
    }
}

/// Marks that tell nobody: a keeper serving what it is given, as the
/// live keeper test's does, attached to no VM.
pub struct NoMarks;

impl GuestMarks for NoMarks {
    fn mark<'a>(&'a self, _: &'a str) -> MarkFuture<'a> {
        Box::pin(async {})
    }

    fn unmark<'a>(&'a self, _: &'a str) -> MarkFuture<'a> {
        Box::pin(async {})
    }
}

/// [`main`]'s work, on the current runtime.
pub async fn run(root: PathBuf, timing: Timing) -> Exit {
    let started_ms = now_ms();
    let mut term = terminate();
    let Some(lock) = wait_for_lock(&root, started_ms, &mut term).await else {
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
    let core = Arc::new(crate::Core::assemble_headless(
        root.clone(),
        workspace.clone(),
        &runtime,
    ));
    core.serve_channels();
    let state = Arc::new(state);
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
    // An attachment lost with its host unreachable is made again from the
    // same chat entry, its channel opened anew.
    let retarget: crate::keep::Retarget = {
        let core = core.clone();
        Arc::new(move |env| {
            let (core, state) = (core.clone(), state.clone());
            Box::pin(async move {
                let entry = state
                    .chat_for(&env)
                    .ok_or("its chat is no longer in the workspace's state")?;
                target_for(&core, entry).await
            })
        })
    };
    serve(
        root,
        timing,
        workspace.standing.clone(),
        core.server.clone(),
        targets,
        lock,
        (started_ms, term),
        Arc::new(VmMarks(core.environments.clone())),
        Some(retarget),
        Some(Box::new({
            let environments = core.environments.clone();
            move || environments.release_ports()
        })),
    )
    .await
}

/// A keeper serving what `prepare` gives it rather than what it finds
/// running, for the tests: the same [`Keep`], with the server it is given
/// and this process's proxy, and the lock waited for and let go on a stop
/// as [`run`] does. `prepare` runs once the lock is held — a standby opens
/// nothing before then — and gives the server and the targets. It tells
/// no guest anything ([`NoMarks`]).
pub async fn run_with_targets(
    root: PathBuf,
    timing: Timing,
    prepare: impl std::future::Future<Output = (Arc<taste_mcp::McpServer>, Vec<Target>)>,
) -> Exit {
    run_marked(root, timing, Arc::new(NoMarks), prepare).await
}

/// [`run_with_targets`], telling `marks` what [`run`] tells the guests.
pub async fn run_marked(
    root: PathBuf,
    timing: Timing,
    marks: Arc<dyn GuestMarks>,
    prepare: impl std::future::Future<Output = (Arc<taste_mcp::McpServer>, Vec<Target>)>,
) -> Exit {
    let started_ms = now_ms();
    let mut term = terminate();
    let Some(lock) = wait_for_lock(&root, started_ms, &mut term).await else {
        return Exit::StoodDown;
    };
    let standing = taste_core::StandingAnswers::new(&root);
    standing.hydrate_from(&taste_core::state::load(&root));
    let (server, targets) = prepare.await;
    serve(
        root,
        timing,
        standing,
        server,
        targets,
        lock,
        (started_ms, term),
        marks,
        None,
        None,
    )
    .await
}

/// Serve `targets` with the lock held: a stop — a returning IDE's
/// request, or a SIGTERM — lets it go at once and drains. `stop` is when
/// this keeper started and its SIGTERM, if it watches one; `marks` is told
/// once it has attached, before the stop is watched — so the lock outlives
/// the write — and again as it exits. `release` lets go of what the
/// returning window takes over at once, the ports on this host, before
/// the drain: the drain waits on model requests and tool calls, and a
/// keeper that held the ports through it left a window that came back
/// with them refused (2026-12-10).
#[allow(clippy::too_many_arguments)]
async fn serve(
    root: PathBuf,
    timing: Timing,
    standing: taste_core::StandingAnswers,
    server: Arc<taste_mcp::McpServer>,
    targets: Vec<Target>,
    lock: taste_core::instance::SupervisionLock,
    stop: (u64, Option<tokio::signal::unix::Signal>),
    marks: Arc<dyn GuestMarks>,
    retarget: Option<crate::keep::Retarget>,
    release: Option<Box<dyn FnOnce() + Send>>,
) -> Exit {
    let keep = Keep::new(
        crate::queue::Queue::for_workspace(&root),
        standing,
        &server,
        timing,
    );
    if let Some(retarget) = retarget {
        keep.set_retarget(retarget);
    }
    let envs: Vec<String> = targets.iter().map(|t| t.env.to_string()).collect();
    for target in targets {
        keep.attach(target);
    }
    // Attached, and the lock held: the guests told it is a keeper, before
    // anything below can let the lock go — a returning window removes the
    // marker only once it holds the lock, so always after this write.
    let token = format!("{}-{}", std::process::id(), stop.0);
    marks.mark(&token).await;
    say_hello(&root, SERVING, keep.attached());
    let draining = keep.clone();
    let root_for_term = root.clone();
    tokio::spawn(async move {
        let (started_ms, mut term) = stop;
        let why = stop_asked(&root_for_term, started_ms, &mut term).await;
        drop(lock);
        if let Some(release) = release {
            release();
        }
        tracing::info!("keeper: asked to stop ({why}); the lock and the ports are free, draining");
        say_hello(&root_for_term, DRAINING, draining.attached());
        draining.drain();
    });
    let ending = keep.run(move || in_flight(&server, &envs)).await;
    marks.unmark(&token).await;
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
    // Attached to as it runs: the channel to its host is opened again if
    // this process has none, which starts no agent.
    supervisor
        .ensure_channel()
        .await
        .map_err(|e| format!("its channel: {e:#}"))?;
    // Where the chat put its agent, by the chat's own reckoning
    // (`crate::aim`), so this attaches to the agent the chat started.
    let relocation = crate::aim::relocation(&supervisor, &spec, crate::aim::Hosting::Running)
        .map_err(|why| format!("its agent is not in its container: {why:?}"))?;
    let bridge = std::env::current_exe()
        .map(|exe| exe.display().to_string())
        .unwrap_or_default();
    let aim = crate::aim::aim(
        core.workspace.root(),
        env.clone(),
        Some(&supervisor),
        &bridge,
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
        // A stop is the fallback (a returning IDE asks through the
        // request file): SIGTERM to the keeper alone, which drains when it
        // arrives, and anything left after the drain's bound killed.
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
            let exe = taste_core::program::own_program().map_err(|e| e.to_string())?;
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

/// What [`stand_down`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StandDown {
    /// The keeper units there were, all asked.
    pub units: Vec<String>,
    /// Whether the lock stayed held past [`ASK_GRACE`], so the units were
    /// also stopped through systemd.
    pub stopped: bool,
}

/// How long a keeper asked through its request file has to let the lock
/// go before it is stopped through systemd as well: it polls four times a
/// second, so only a keeper that does not read the file — wedged, or from
/// a build before it — takes this long.
pub const ASK_GRACE: Duration = Duration::from_secs(5);

/// Ask `root`'s keepers to stand down — each lets the folder's lock go at
/// once and drains, by itself — and wait, at most `bound`, for the lock to
/// be free. A keeper that has not let it go after [`ASK_GRACE`] is stopped
/// through systemd, the fallback. Blocking.
pub fn stand_down(root: &Path, bound: Duration) -> StandDown {
    let units = units(root);
    if units.is_empty() {
        return StandDown::default();
    }
    if let Err(e) = ask_to_stand_down(root) {
        tracing::warn!("keeper: asking it to stand down: {e}");
    }
    let began = Instant::now();
    let mut stopped = false;
    while taste_core::instance::held_elsewhere(root) && began.elapsed() < bound {
        if !stopped && began.elapsed() >= ASK_GRACE {
            tracing::warn!(
                "keeper: still holding the folder {} s after it was asked; stopping {}",
                ASK_GRACE.as_secs(),
                units.join(", ")
            );
            stop_units(&units);
            stopped = true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    StandDown { units, stopped }
}

/// Wait, at most `bound`, for `root`'s lock to be let go. Whether it was;
/// blocking.
pub fn wait_free(root: &Path, bound: Duration) -> bool {
    let began = Instant::now();
    while taste_core::instance::held_elsewhere(root) {
        if began.elapsed() >= bound {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Stop `units` through systemd, not waiting: the fallback for a keeper
/// that did not stand down when asked, or did not go after its drain.
pub fn stop_units(units: &[String]) {
    if units.is_empty() {
        return;
    }
    let _ = host_command("systemctl")
        .args(["--user", "stop", "--no-block"])
        .args(units)
        .status();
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
