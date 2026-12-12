//! Where commands run: the host, or inside the supervised devcontainer.
//!
//! This is the single indirection that makes "reload without interruption"
//! work. Terminals, build tasks, and agent-brokered commands hold an
//! [`ExecContext`]; when the devcontainer is rebuilt, the supervisor swaps
//! the container id here and *new* executions land in the new container,
//! while nothing holding the context is torn down.

use std::sync::Arc;
use tracing_mutex::stdsync::RwLock;

/// A concrete command to spawn, already resolved against the current
/// execution context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    /// How to stop it where it runs, for a command in a container
    /// ([`Stopper`]); `None` for one on this machine, or one a terminal
    /// closes, which killing the child stops.
    pub stopper: Option<Stopper>,
}

impl CommandSpec {
    /// A command as given, with nothing to stop it but its own child.
    pub fn plain(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
            stopper: None,
        }
    }
}

/// The environment variable a run in a container is marked with, which
/// everything it starts there inherits.
pub const RUN_MARK: &str = "TASTE_RUN";

/// Signal every process in the container whose environment carries the
/// run's mark: `$1` the mark, `$2` the signal. POSIX `sh`, `tr`, and `grep`,
/// which every image the IDE runs has.
const SIGNAL_MARKED: &str = r#"m="TASTE_RUN=$1"
for d in /proc/[0-9]*; do
  [ "$d" = "/proc/$$" ] && continue
  if { tr '\0' '\n' < "$d/environ"; } 2>/dev/null | grep -qxF "$m"; then
    kill -s "$2" "${d#/proc/}" 2>/dev/null
  fi
done
exit 0"#;

/// What stops a command that runs in a container. Killing the local
/// `podman exec` stops only podman: the command goes on in the container
/// — a stopped `cargo build` kept its lock on the build directory, and
/// the next build blocked on it (David, 2026-10-17: "have Taskfiles or
/// the IDE properly cancel things so locks get cleaned up"). So every
/// command resolved into a container carries a mark in its environment
/// ([`RUN_MARK`]) that its children inherit, and stopping it is Ctrl+C to
/// every process with that mark, then SIGKILL to what is left after
/// [`Stopper::GRACE`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stopper {
    program: String,
    /// Everything but the signal, which goes last.
    args: Vec<String>,
}

impl Stopper {
    /// How long a run has to stop on Ctrl+C before it is killed.
    pub const GRACE: std::time::Duration = std::time::Duration::from_secs(5);

    fn send(&self, signal: &str) {
        let spawned = tokio::process::Command::new(&self.program)
            .args(&self.args)
            .arg(signal)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        match spawned {
            Ok(mut child) => {
                tokio::spawn(async move {
                    let _ = child.wait().await;
                });
            }
            Err(e) => tracing::warn!("could not signal a run in its container: {e}"),
        }
    }

    /// Ctrl+C, to everything the run started in its container.
    pub fn interrupt(&self) {
        self.send("INT");
    }

    /// SIGKILL, to whatever of it is left.
    pub fn kill(&self) {
        self.send("KILL");
    }

    /// The argv it runs for `signal`.
    pub fn argv(&self, signal: &str) -> Vec<String> {
        let mut argv = vec![self.program.clone()];
        argv.extend(self.args.iter().cloned());
        argv.push(signal.to_string());
        argv
    }
}

/// Stop `child` as its spec says: Ctrl+C where it runs, its exit waited for
/// [`Stopper::GRACE`], then SIGKILL there and to the child. With no stopper
/// the child is all there is, and is killed — with its process group, when
/// it was started as one's leader (`process_group(0)`), so a shell's own
/// children go with it rather than being left to run.
pub async fn stop_child(
    stopper: Option<&Stopper>,
    child: &mut tokio::process::Child,
) -> std::io::Result<std::process::ExitStatus> {
    let Some(stopper) = stopper else {
        kill_group(child);
        let _ = child.start_kill();
        return child.wait().await;
    };
    stopper.interrupt();
    match tokio::time::timeout(Stopper::GRACE, child.wait()).await {
        Ok(status) => status,
        Err(_) => {
            stopper.kill();
            kill_group(child);
            let _ = child.start_kill();
            child.wait().await
        }
    }
}

/// SIGKILL to the process group `child` leads, if it leads one. A child
/// that does not names no group: no group can have the id of a live process
/// that is not its leader, so this then signals nothing.
fn kill_group(child: &tokio::process::Child) {
    if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
        // SAFETY: killpg takes plain integers and touches no memory.
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
}

/// A mark no other run has.
fn new_mark() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!(
        "{}-{:x}-{}",
        std::process::id(),
        nanos,
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Whose configuration a running container was built from.
///
/// Both modes are containers; this is the *only* thing that differs between
/// them. The project's `.devcontainer/` is the working mode; the IDE's own
/// in-tree baseline definition is the fallback that always works, and it is
/// what safe mode now runs in (see `taste_devcontainer::baseline`).
///
/// It is recorded on the exec target rather than beside it because the two
/// facts must never disagree: a container the IDE started from the baseline
/// and an [`ExecContext`] that thinks the project's config is in force would
/// unlock the whole workspace to writes the mount refuses anyway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigAuthority {
    /// Built from the repo's own `.devcontainer/`.
    Project,
    /// Built from the IDE's in-tree baseline definition, because the
    /// project's config is absent, unbuilt, or broken.
    Baseline,
}

impl ConfigAuthority {
    /// The spelling that rides on the container label and crosses the
    /// varlink boundary. Hand-written rather than `Debug`, because both are
    /// wire formats and a rename must be a deliberate act.
    pub fn label(self) -> &'static str {
        match self {
            ConfigAuthority::Project => "project",
            ConfigAuthority::Baseline => "baseline",
        }
    }

    /// Read a label back. Anything unrecognised — including the empty
    /// string podman reports for a container that predates the label — is
    /// `Project`, which is the pre-baseline meaning of every container that
    /// ever ran without one.
    pub fn from_label(value: &str) -> Self {
        match value {
            "baseline" => ConfigAuthority::Baseline,
            _ => ConfigAuthority::Project,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Host,
    Container {
        id: String,
        workdir: String,
        authority: ConfigAuthority,
        /// Who a command runs as when its caller names nobody: the
        /// config's `remoteUser` (or `containerUser`). `None` is the
        /// image's own user.
        user: Option<String>,
    },
}

/// Shared, swappable execution target.
#[derive(Clone)]
pub struct ExecContext {
    target: Arc<RwLock<Target>>,
    /// Which podman service the `podman exec` this resolves to should
    /// reach — the local one, or a connection (a machine's, or a remote
    /// host's). Swappable like the container itself, and for the same
    /// reason: the substrate can come up after the context exists, and a
    /// resolved command must never be built against a stale answer.
    ///
    /// It carries the sandbox fact too, so there is one source for the
    /// whole "how do I reach podman" question rather than a connection here
    /// and a boolean beside it that has to agree.
    podman: Arc<RwLock<crate::podman::PodmanTarget>>,
    /// True when running inside a Flatpak sandbox: host commands must be
    /// wrapped in `flatpak-spawn --host`.
    sandboxed: bool,
    /// True when the IDE process itself is inside a container (the
    /// self-hosting bootstrap). No container runtime is reachable from in
    /// there by design — forwarding one would hand the agent and the
    /// repo's own build the host — so the container the IDE runs in IS
    /// the environment.
    inside_container: bool,
}

impl ExecContext {
    pub fn host() -> Self {
        Self {
            target: Arc::new(RwLock::new(Target::Host)),
            podman: Arc::new(RwLock::new(crate::podman::PodmanTarget::detect_local())),
            sandboxed: std::path::Path::new("/.flatpak-info").exists(),
            inside_container: std::path::Path::new("/run/.containerenv").exists()
                || std::path::Path::new("/.dockerenv").exists(),
        }
    }

    /// The execution context for an environment whose checkout is a
    /// **clone** — every environment but the primary.
    ///
    /// [`Self::host`] except that it never inherits the self-hosting flag.
    /// That flag says "the container the IDE runs in IS the environment",
    /// and it is true of exactly one environment: the primary, whose
    /// checkout is what that container has mounted. A clone that inherited
    /// it would report container mode with no container of its own, and
    /// `ide_exec` would land an agent's commands in the IDE's container
    /// against a path that does not exist there — the host-adjacent
    /// fallback the exec rules exist to refuse. A cloned environment is in
    /// safe mode until its own supervisor starts its own container.
    pub fn for_cloned_environment() -> Self {
        Self {
            target: Arc::new(RwLock::new(Target::Host)),
            podman: Arc::new(RwLock::new(crate::podman::PodmanTarget::detect_local())),
            sandboxed: std::path::Path::new("/.flatpak-info").exists(),
            inside_container: false,
        }
    }

    #[doc(hidden)]
    pub fn host_unsandboxed_for_tests() -> Self {
        Self::for_tests(false)
    }

    #[doc(hidden)]
    pub fn for_tests(inside_container: bool) -> Self {
        Self {
            target: Arc::new(RwLock::new(Target::Host)),
            podman: Arc::new(RwLock::new(crate::podman::PodmanTarget::local(false))),
            sandboxed: false,
            inside_container,
        }
    }

    /// Point every podman command this context resolves at a given service.
    ///
    /// Called by the environment registry once the substrate is known, and
    /// again if it changes. Swappable rather than constructed-with for the
    /// same reason the container is: an `ExecContext` exists from the
    /// moment a workspace opens, and the machine it will eventually talk to
    /// may take twenty seconds to boot. A terminal already running keeps
    /// its process; only new resolutions see the new service.
    pub fn set_podman_target(&self, target: crate::podman::PodmanTarget) {
        *self.podman.write().unwrap() = target;
    }

    /// Which podman service this context resolves against.
    pub fn podman_target(&self) -> crate::podman::PodmanTarget {
        self.podman.read().unwrap().clone()
    }

    /// Point subsequent executions into a container. Existing spawned
    /// processes are unaffected — that is the point.
    ///
    /// The authority is not optional and has no default: a caller that
    /// starts a container must say whose config built it, because that is
    /// what separates container mode from safe mode now that both are
    /// containers.
    pub fn set_container(
        &self,
        id: impl Into<String>,
        workdir: impl Into<String>,
        authority: ConfigAuthority,
    ) {
        self.set_container_as(id, workdir, authority, None);
    }

    /// [`Self::set_container`], with the user every command resolved into
    /// it runs as unless its caller names one: the config's `remoteUser`
    /// or `containerUser`, which the devcontainer spec says terminals,
    /// tasks, and tools run as, and which VS Code runs them as. Left to
    /// the image's own user, an image whose Containerfile ends on `USER
    /// root` ran every `ide_exec`, task, and agent commit as container
    /// root — under `keep-id` a subordinate uid in the VM — and the
    /// objects it wrote into the checkout's `.git` refused the IDE's own
    /// push into it ("unable to write file ./objects/70/…: Permission
    /// denied", 2026-10-28).
    pub fn set_container_as(
        &self,
        id: impl Into<String>,
        workdir: impl Into<String>,
        authority: ConfigAuthority,
        user: Option<String>,
    ) {
        *self.target.write().unwrap() = Target::Container {
            id: id.into(),
            workdir: workdir.into(),
            authority,
            user,
        };
    }

    /// The target as it stands, read once. A resolve works from this copy
    /// and holds no lock while it does: the target is a std `RwLock`, which
    /// on Linux favours a waiting writer over a second read, so a resolve
    /// that read it again while still holding its first read waited forever
    /// on any retarget that came between the two (docs/LOCKS.md). One read
    /// also means one resolve can never mix two targets.
    fn target(&self) -> Target {
        self.target.read().unwrap().clone()
    }

    /// Point subsequent executions back at the host.
    pub fn set_host(&self) {
        *self.target.write().unwrap() = Target::Host;
    }

    /// Whether this environment is in **container mode**: work happens in a
    /// container built from the project's own config, and the workspace is
    /// writable. Safe mode is the negation of this — and that now includes a
    /// running *baseline* container, which is a real place to run commands
    /// but not the project's environment.
    ///
    /// This is the mode predicate: write checks, tree locks, the mode label
    /// and the agent's own aim all read it. Asking "is there a container at
    /// all" is a different question — see [`Self::has_exec_target`].
    pub fn is_container(&self) -> bool {
        self.inside_container
            || matches!(
                *self.target.read().unwrap(),
                Target::Container {
                    authority: ConfigAuthority::Project,
                    ..
                }
            )
    }

    /// Whether there is anywhere to run a command at all — the project's
    /// container, the baseline container, or the container the IDE itself
    /// runs in.
    ///
    /// The exec gates read this rather than [`Self::is_container`]. "No exec
    /// in safe mode" was derived from there being no container to exec in,
    /// and the baseline removes that premise without touching the principle
    /// underneath it: no agent-triggered process ever runs on the host. A
    /// `false` here still means the host, and every caller must still refuse
    /// it rather than fall through.
    pub fn has_exec_target(&self) -> bool {
        self.inside_container || matches!(*self.target.read().unwrap(), Target::Container { .. })
    }

    /// Whose config the current container was built from, if there is one.
    pub fn authority(&self) -> Option<ConfigAuthority> {
        match &*self.target.read().unwrap() {
            Target::Container { authority, .. } => Some(*authority),
            Target::Host => None,
        }
    }

    /// Whether the container in force is the IDE's baseline rather than the
    /// project's own — i.e. safe mode with somewhere to run.
    pub fn is_baseline(&self) -> bool {
        matches!(self.authority(), Some(ConfigAuthority::Baseline))
    }

    /// Whether the USER's writes through the IDE — a save, a new file, a
    /// rename — are held to the safe-mode scope: only while the baseline
    /// is the container in force, which is safe mode as the user meets it
    /// (the project's config absent or broken, and the console up to fix
    /// it). With no container at all — a cold start building, a rebuild
    /// between containers, an environment stopped — nothing has said the
    /// project's config is wrong, and the files are the user's to edit
    /// while it comes up (David, 2026-12-12, of saves refused during a
    /// cold start: "Yes", to allowing them). The agent's writes are still
    /// judged by [`Self::is_container`]: an agent with no container has
    /// nowhere to work from.
    pub fn holds_user_to_safe_scope(&self) -> bool {
        !self.inside_container && self.is_baseline()
    }

    /// The raw fact (labels, terminal context) — not the mode.
    pub fn is_inside_container(&self) -> bool {
        self.inside_container
    }

    pub fn container_id(&self) -> Option<String> {
        match &*self.target.read().unwrap() {
            Target::Container { id, .. } => Some(id.clone()),
            Target::Host => None,
        }
    }

    /// Where the workspace lives *inside* the container — the path
    /// container-side tools (language servers) speak in. `None` on the
    /// host, where workspace paths need no translation.
    pub fn container_workdir(&self) -> Option<String> {
        match &*self.target.read().unwrap() {
            Target::Container { workdir, .. } => Some(workdir.clone()),
            Target::Host => None,
        }
    }

    /// Resolve a command against the current target.
    ///
    /// Container targets become `podman exec`; inside Flatpak everything is
    /// additionally wrapped in `flatpak-spawn --host` because podman itself
    /// lives on the host.
    pub fn resolve(&self, program: &str, args: &[&str], interactive: bool) -> CommandSpec {
        self.resolve_as(None, program, args, interactive)
    }

    /// Resolve a command an AGENT asked for.
    ///
    /// Same target as [`Self::resolve`] — agent commands land in the
    /// project's devcontainer, the environment of record — plus the git
    /// policy from [`crate::policy::agent_git_config`]. The user's own
    /// terminals in that same container are deliberately unaffected: the
    /// policy rides on the agent's command, not on the container.
    ///
    /// The environment travels in the command line rather than in a
    /// `CommandSpec` field so that every spawner gets it for free and none
    /// can forget to apply it: `podman exec --env` for a container target,
    /// `env(1)` for the self-hosting case where the IDE's own container is
    /// the environment.
    pub fn resolve_for_agent(&self, program: &str, args: &[&str]) -> CommandSpec {
        self.resolve_for_agent_in(None, &[], program, args)
    }

    /// [`Self::resolve_for_agent`] with the two things a client-served ACP
    /// terminal carries that an `ide_exec` call does not: the working
    /// directory the agent named, and the environment variables it asked
    /// for.
    ///
    /// `cwd` is passed through as-is because relocation made host and
    /// container paths the same string (see `taste_acp::relocate`) — there
    /// is no translation to do, and inventing one would be the bug.
    ///
    /// **The git policy is applied last, after the agent's own variables.**
    /// podman lets the later `--env` win, and `env(1)` likewise, so an
    /// agent cannot un-set its own push block by naming `GIT_CONFIG_COUNT`
    /// in a terminal request. This is hygiene, not a wall: in container
    /// mode the agent has a shell in that container either way, and
    /// CLAUDE.md refuses to defend mediation on security grounds. It costs
    /// one ordering decision to not hand it away for free.
    pub fn resolve_for_agent_in(
        &self,
        cwd: Option<&str>,
        extra_env: &[(String, String)],
        program: &str,
        args: &[&str],
    ) -> CommandSpec {
        self.resolve_for_agent_with(false, cwd, extra_env, program, args)
    }

    /// [`Self::resolve`], with a terminal for the command: `podman exec -t`,
    /// no stdin. What a task runs under, so the tools in it see a terminal
    /// and colour what they print, as they would in the user's own (David,
    /// 2026-09-23: "Task log output should be color when possible"). The
    /// cost is the terminal's: stderr arrives in stdout, and lines end in
    /// `\r\n`. Measured with a podman client that has no terminal itself.
    pub fn resolve_in_terminal(&self, program: &str, args: &[&str]) -> CommandSpec {
        let target = self.target();
        match &target {
            Target::Container { .. } => {
                self.resolve_with_exec_flags(&target, &["-t".to_string()], None, program, args)
            }
            Target::Host => self.host_spec(program, args),
        }
    }

    /// [`Self::resolve`], detached: `podman exec -d`, which returns once
    /// the command has started and leaves it running in the container
    /// whatever becomes of this process — a task the IDE starts through its
    /// wrapper, which outlives the IDE (`tasks::TaskBoard::start`). As an
    /// agent's when `for_agent` (its git policy), with `extra_env` besides.
    /// A host target has no container to leave it in, and is refused by
    /// every caller before it gets here.
    pub fn resolve_detached(
        &self,
        program: &str,
        args: &[&str],
        for_agent: bool,
        extra_env: &[(String, String)],
    ) -> CommandSpec {
        let mut env: Vec<(String, String)> = extra_env.to_vec();
        if for_agent {
            env.extend(crate::policy::agent_git_config_env());
        }
        let target = self.target();
        match &target {
            Target::Container { .. } => {
                let mut flags: Vec<String> = vec!["-d".into()];
                for (key, value) in &env {
                    flags.push("--env".into());
                    flags.push(format!("{key}={value}"));
                }
                self.resolve_with_exec_flags(&target, &flags, None, program, args)
            }
            Target::Host => self.host_spec(program, args),
        }
    }

    /// [`Self::resolve_for_agent`], in a terminal ([`Self::resolve_in_terminal`]).
    pub fn resolve_for_agent_in_terminal(&self, program: &str, args: &[&str]) -> CommandSpec {
        self.resolve_for_agent_with(true, None, &[], program, args)
    }

    fn resolve_for_agent_with(
        &self,
        terminal: bool,
        cwd: Option<&str>,
        extra_env: &[(String, String)],
        program: &str,
        args: &[&str],
    ) -> CommandSpec {
        let mut env: Vec<(String, String)> = extra_env.to_vec();
        env.extend(crate::policy::agent_git_config_env());
        let target = self.target();
        match &target {
            Target::Container { .. } => {
                let mut prefix: Vec<String> = Vec::new();
                if terminal {
                    prefix.push("-t".into());
                }
                for (key, value) in &env {
                    prefix.push("--env".into());
                    prefix.push(format!("{key}={value}"));
                }
                self.resolve_with_exec_flags(&target, &prefix, cwd, program, args)
            }
            Target::Host => {
                // No podman to carry the environment: `env` does it — and
                // its own `--chdir` carries the working directory.
                let mut argv: Vec<String> = Vec::new();
                if let Some(cwd) = cwd {
                    argv.push(format!("--chdir={cwd}"));
                }
                argv.extend(env.iter().map(|(k, v)| format!("{k}={v}")));
                argv.push(program.to_string());
                argv.extend(args.iter().map(|s| s.to_string()));
                let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
                self.resolve_on(&target, None, &[], "env", &refs, false)
            }
        }
    }

    /// [`Self::resolve`] with extra flags for the `podman exec` itself
    /// (not for the command being run), and optionally a working directory
    /// other than the container's own. Host targets have nowhere to put
    /// them, and never call this.
    ///
    /// `workdir_override` is one flag and not two: `--workdir` given twice
    /// is a coin flip on which podman honours, and a command that runs in
    /// the wrong directory fails in ways nobody reads as a flag bug.
    fn resolve_with_exec_flags(
        &self,
        target: &Target,
        exec_flags: &[String],
        workdir_override: Option<&str>,
        program: &str,
        args: &[&str],
    ) -> CommandSpec {
        let (podman, stop) = match target {
            Target::Host => return self.host_spec(program, args),
            Target::Container {
                id, workdir, user, ..
            } => {
                let mut exec_flags = exec_flags.to_vec();
                if let Some(user) = user {
                    if !exec_flags.iter().any(|f| f == "--user" || f == "-u") {
                        exec_flags.extend(["--user".into(), user.clone()]);
                    }
                }
                let mark = new_mark();
                let mut v = vec!["exec".to_string()];
                v.extend(exec_flags.iter().cloned());
                v.push("--env".into());
                v.push(format!("{RUN_MARK}={mark}"));
                v.push("--workdir".into());
                v.push(workdir_override.unwrap_or(workdir).to_string());
                v.push(id.clone());
                v.push(program.to_string());
                v.extend(args.iter().map(|s| s.to_string()));
                // As the same user, who may read the run's environments and
                // signal its processes: a container has no CAP_SYS_PTRACE,
                // so even its root could not read another user's.
                let mut stop = vec!["exec".to_string()];
                if let Some(at) = exec_flags.iter().position(|f| f == "--user" || f == "-u") {
                    stop.extend(exec_flags[at..].iter().take(2).cloned());
                }
                stop.extend([
                    id.clone(),
                    "sh".into(),
                    "-c".into(),
                    SIGNAL_MARKED.into(),
                    "taste-stop".into(),
                    mark,
                ]);
                (v, stop)
            }
        };
        let stop = self.podman_spec(stop);
        let mut spec = self.podman_spec(podman);
        spec.stopper = Some(Stopper {
            program: stop.program,
            args: stop.args,
        });
        spec
    }

    /// A host command, wrapped for the sandbox if there is one. The podman
    /// target is irrelevant here — nothing is reaching podman.
    fn host_spec(&self, program: &str, args: &[&str]) -> CommandSpec {
        let (program, args) =
            crate::podman::host_argv(self.sandboxed, program, args.iter().copied());
        CommandSpec::plain(program, args)
    }

    /// A podman command, composed against the service this context points
    /// at. **The single place `ide_exec`, terminals, language servers and
    /// the file tree's git steps acquire a connection**: they all resolve
    /// through here, so retargeting the substrate retargets every one of
    /// them without any of them knowing a substrate exists.
    fn podman_spec(&self, args: Vec<String>) -> CommandSpec {
        let (program, args) = self.podman_target().argv(args);
        CommandSpec::plain(program, args)
    }

    /// An interactive command with environment of its own inside the
    /// container — the user's shell, whose prompt is set here so it names
    /// the same `user@host` its tab does. On the host rung the environment
    /// is the caller's to pass to the spawn, since nothing here crosses a
    /// process boundary; the spec is the same.
    pub fn resolve_interactive_with_env(
        &self,
        program: &str,
        args: &[&str],
        env: &[(String, String)],
    ) -> CommandSpec {
        self.resolve_full(None, env, program, args, true)
    }

    fn resolve_as(
        &self,
        user: Option<&str>,
        program: &str,
        args: &[&str],
        interactive: bool,
    ) -> CommandSpec {
        self.resolve_full(user, &[], program, args, interactive)
    }

    fn resolve_full(
        &self,
        user: Option<&str>,
        env: &[(String, String)],
        program: &str,
        args: &[&str],
        interactive: bool,
    ) -> CommandSpec {
        self.resolve_on(&self.target(), user, env, program, args, interactive)
    }

    /// [`Self::resolve_full`] against a target already read.
    fn resolve_on(
        &self,
        target: &Target,
        user: Option<&str>,
        env: &[(String, String)],
        program: &str,
        args: &[&str],
        interactive: bool,
    ) -> CommandSpec {
        let podman: Vec<String> = match target {
            Target::Host => return self.host_spec(program, args),
            Target::Container {
                id,
                workdir,
                user: default_user,
                ..
            } => {
                let mut v = vec!["exec".to_string()];
                if interactive {
                    v.push("-it".into());
                }
                for (key, value) in env {
                    v.push("--env".into());
                    v.push(format!("{key}={value}"));
                }
                if let Some(user) = user.or(default_user.as_deref()) {
                    v.push("--user".into());
                    v.push(user.to_string());
                }
                v.push("--workdir".into());
                v.push(workdir.clone());
                v.push(id.clone());
                v.push(program.to_string());
                v.extend(args.iter().map(|s| s.to_string()));
                v
            }
        };
        self.podman_spec(podman)
    }
}

#[cfg(test)]
mod stop_tests {
    use super::*;

    /// A command resolved into a container is marked, and its stopper
    /// signals that mark there, as the same user; a host command has
    /// nothing to stop but itself.
    #[test]
    fn a_command_in_a_container_is_marked_and_stopped_where_it_runs() {
        let ctx = ExecContext::host();
        ctx.set_container("abc123", "/workspaces/p", ConfigAuthority::Project);
        let spec = ctx.resolve_for_agent("cargo", &["build"]);
        let mark = spec
            .args
            .iter()
            .find_map(|a| a.strip_prefix("TASTE_RUN="))
            .expect("marked")
            .to_string();
        let stop = spec.stopper.expect("a stopper").argv("INT");
        assert_eq!(stop[stop.len() - 2..], [mark.clone(), "INT".to_string()]);
        assert!(stop.contains(&"abc123".to_string()));
        assert_ne!(
            ctx.resolve_for_agent("cargo", &["build"]).args,
            spec.args,
            "each run its own mark"
        );
        assert!(ExecContext::host()
            .resolve_for_agent("true", &[])
            .stopper
            .is_none());
    }

    /// The config's user rides on every resolution into its container —
    /// the user's, the agent's, a task's, a detached one — and on the
    /// stopper, which must signal as the user that started the run; a
    /// caller that names a user of its own keeps it.
    #[test]
    fn every_command_runs_as_the_configs_user() {
        let ctx = ExecContext::for_tests(false);
        ctx.set_container_as(
            "c",
            "/workspace",
            ConfigAuthority::Project,
            Some("dev".into()),
        );
        let as_dev = |args: &[String]| {
            let at = args.iter().position(|a| a == "--user").expect("a --user");
            assert_eq!(args[at + 1], "dev", "{args:?}");
            assert_eq!(
                args.iter().filter(|a| *a == "--user").count(),
                1,
                "{args:?}"
            );
        };
        as_dev(&ctx.resolve("cargo", &["build"], false).args);
        as_dev(&ctx.resolve_in_terminal("task", &["build"]).args);
        as_dev(&ctx.resolve_detached("task", &["serve"], false, &[]).args);
        let agent = ctx.resolve_for_agent("git", &["commit"]);
        as_dev(&agent.args);
        as_dev(&agent.stopper.expect("a stopper").argv("TERM"));
        let root = ctx.resolve_as(Some("root"), "systemctl", &["status"], false);
        assert_eq!(root.args[..3], ["exec", "--user", "root"]);
        assert_eq!(root.args.iter().filter(|a| *a == "--user").count(), 1);
        ctx.set_container("c", "/workspace", ConfigAuthority::Project);
        assert!(!ctx
            .resolve("cargo", &["build"], false)
            .args
            .contains(&"--user".to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shell's prompt rides into the container as `--env`, ahead of
    /// the container name, so it applies to the exec and not to the shell's
    /// arguments.
    #[test]
    fn an_interactive_command_carries_its_environment_into_the_container() {
        let ctx = ExecContext::for_tests(false);
        ctx.set_container("c1", "/workspace", ConfigAuthority::Project);
        let spec = ctx.resolve_interactive_with_env(
            "/bin/bash",
            &[],
            &[("PS1".to_string(), "\\u@\\h:\\w\\$ ".to_string())],
        );
        let joined = spec.args.join(" ");
        assert!(joined.contains("exec -it --env PS1="), "{joined}");
        assert!(
            joined.find("--env").unwrap() < joined.find(" c1 ").unwrap(),
            "{joined}"
        );
    }

    #[test]
    fn inside_a_container_is_container_mode() {
        // Self-hosting: the IDE's own container is the environment. No
        // runtime is reachable from in there, so there is nothing else it
        // could be.
        assert!(ExecContext::for_tests(true).is_container());
    }

    /// The mode ladder, as the two predicates that express it. Every rung
    /// answers this pair differently, and the pair is what the rest of the
    /// IDE reads — so this is the ladder's specification, not an
    /// illustration of it.
    #[test]
    fn the_three_rungs_answer_the_two_questions_differently() {
        // Rung 1 — the project's own container: container mode, and a
        // place to run. The workspace is writable.
        let project = ExecContext::for_tests(false);
        project.set_container("c", "/workspace", ConfigAuthority::Project);
        assert!(project.is_container(), "the project's config is the mode");
        assert!(project.has_exec_target());
        assert!(!project.is_baseline());

        // Rung 2 — the baseline: NOT container mode (so writes stay
        // confined and the tree stays locked), but a real place to run.
        // This pairing is the whole point of the baseline.
        let baseline = ExecContext::for_tests(false);
        baseline.set_container("c", "/workspace", ConfigAuthority::Baseline);
        assert!(
            !baseline.is_container(),
            "a baseline container is safe mode: the project's environment is not up"
        );
        assert!(
            baseline.has_exec_target(),
            "but it is somewhere to run — that is what it is for"
        );
        assert!(baseline.is_baseline());
        assert_eq!(baseline.container_id().as_deref(), Some("c"));

        // Rung 3 — nothing: no mode, and nowhere to run. The host is not a
        // fallback, and this is the state every exec gate must refuse.
        let nowhere = ExecContext::for_tests(false);
        assert!(!nowhere.is_container());
        assert!(!nowhere.has_exec_target());
        assert!(nowhere.authority().is_none());

        // Stopping a container drops back to rung 3 rather than to rung 1.
        baseline.set_host();
        assert!(!baseline.has_exec_target());
        assert!(!baseline.is_container());
    }

    /// The user's writes lock under the baseline and nowhere else: not
    /// while nothing runs yet — a cold start building, a rebuild between
    /// containers, a stop — which the agent's writes still are, an agent
    /// with no container having nowhere to work from.
    #[test]
    fn only_the_baseline_holds_the_user_to_the_safe_scope() {
        let ctx = ExecContext::for_tests(false);
        assert!(
            !ctx.holds_user_to_safe_scope(),
            "nothing running yet: the files are the user's"
        );
        assert!(!ctx.is_container(), "but not the agent's");
        ctx.set_container("c", "/w", ConfigAuthority::Baseline);
        assert!(ctx.holds_user_to_safe_scope(), "the baseline is safe mode");
        ctx.set_container("c", "/w", ConfigAuthority::Project);
        assert!(!ctx.holds_user_to_safe_scope());
        ctx.set_host();
        assert!(!ctx.holds_user_to_safe_scope(), "a stop locks nothing");
        assert!(!ExecContext::for_tests(true).holds_user_to_safe_scope());
    }

    /// Container mode always implies an exec target; the converse is what
    /// the baseline broke. Stated as an invariant because a future rung
    /// that got it backwards would unlock the workspace.
    #[test]
    fn container_mode_always_implies_somewhere_to_run() {
        for authority in [ConfigAuthority::Project, ConfigAuthority::Baseline] {
            let ctx = ExecContext::for_tests(false);
            ctx.set_container("c", "/w", authority);
            assert!(
                !ctx.is_container() || ctx.has_exec_target(),
                "{authority:?} claims container mode with nowhere to run"
            );
        }
    }

    /// The label is a wire format in two directions (the container label,
    /// and back out of it on adoption), so it has to round-trip — and an
    /// unlabelled container has to read as the meaning it had before the
    /// label existed.
    #[test]
    fn the_authority_label_round_trips_and_defaults_to_project() {
        for authority in [ConfigAuthority::Project, ConfigAuthority::Baseline] {
            assert_eq!(ConfigAuthority::from_label(authority.label()), authority);
        }
        // Podman reports a missing label as an empty string once
        // `reconcile::label` has normalised `<no value>`.
        assert_eq!(ConfigAuthority::from_label(""), ConfigAuthority::Project);
        assert_eq!(
            ConfigAuthority::from_label("something-else"),
            ConfigAuthority::Project
        );
    }

    #[test]
    fn host_resolution_is_passthrough() {
        let ctx = ExecContext::host_unsandboxed_for_tests();
        let spec = ctx.resolve("cargo", &["build"], false);
        assert_eq!(spec.program, "cargo");
        assert_eq!(spec.args, vec!["build"]);
    }

    #[test]
    fn container_resolution_wraps_in_podman_exec() {
        let ctx = ExecContext::host_unsandboxed_for_tests();
        ctx.set_container("abc123", "/workspace", ConfigAuthority::Project);
        let spec = ctx.resolve("cargo", &["build"], false);
        assert_eq!(spec.program, "podman");
        assert_eq!(
            spec.args,
            vec![
                "exec",
                "--workdir",
                "/workspace",
                "abc123",
                "cargo",
                "build"
            ]
        );
    }

    #[test]
    fn root_resolution_execs_as_container_root_but_not_on_host() {
        let ctx = ExecContext::host_unsandboxed_for_tests();
        let host = ctx.resolve_as(Some("root"), "systemctl", &["status"], false);
        assert_eq!(host.program, "systemctl");
        ctx.set_container("abc123", "/workspace", ConfigAuthority::Project);
        let spec = ctx.resolve_as(Some("root"), "systemctl", &["status"], false);
        assert_eq!(spec.program, "podman");
        assert_eq!(spec.args[..4], ["exec", "--user", "root", "--workdir"]);
    }

    /// Agent git carries its own policy, and it rides on the COMMAND —
    /// the user's terminals in the same container must be untouched.
    #[test]
    fn agent_commands_carry_the_git_policy_into_the_container() {
        let ctx = ExecContext::host_unsandboxed_for_tests();
        ctx.set_container("abc123", "/workspace", ConfigAuthority::Project);
        let spec = ctx.resolve_for_agent("git", &["push"]);
        assert_eq!(spec.program, "podman");
        let joined = spec.args.join(" ");
        assert!(joined.contains("--env GIT_CONFIG_COUNT=7"), "{joined}");
        assert!(joined.contains("pushInsteadOf"), "{joined}");
        assert!(joined.contains("core.hooksPath"), "{joined}");
        // The command still runs in the workspace, as the user's would.
        assert!(joined.contains("--workdir /workspace"), "{joined}");
        assert!(joined.ends_with("git push"), "{joined}");

        // A plain resolve — the user's terminal — carries none of it.
        let plain = ctx.resolve("git", &["push"], false);
        assert!(!plain.args.join(" ").contains("GIT_CONFIG"));
    }

    /// Self-hosting: the IDE's own container IS the environment, and there
    /// is no podman to carry `--env`. `env(1)` carries it instead.
    #[test]
    fn agent_commands_carry_the_git_policy_without_a_container_target() {
        let ctx = ExecContext::for_tests(true);
        let spec = ctx.resolve_for_agent("git", &["push"]);
        assert_eq!(spec.program, "env");
        let joined = spec.args.join(" ");
        assert!(joined.contains("GIT_CONFIG_COUNT=7"), "{joined}");
        assert!(joined.ends_with("git push"), "{joined}");
    }

    /// What a client-served ACP terminal resolves to: the agent's own
    /// working directory and variables, in this environment's container,
    /// with the git policy still on top of them.
    #[test]
    fn an_agent_terminal_carries_its_cwd_and_env_into_the_container() {
        let ctx = ExecContext::host_unsandboxed_for_tests();
        ctx.set_container("abc123", "/workspace", ConfigAuthority::Project);
        let spec = ctx.resolve_for_agent_in(
            Some("/workspace/crates/taste-core"),
            &[("RUST_LOG".into(), "debug".into())],
            "cargo",
            &["test"],
        );
        let joined = spec.args.join(" ");
        assert_eq!(spec.program, "podman");
        assert!(joined.contains("--env RUST_LOG=debug"), "{joined}");
        assert!(
            joined.contains("--workdir /workspace/crates/taste-core"),
            "{joined}"
        );
        assert!(
            !joined.contains("--workdir /workspace "),
            "one workdir only, or podman picks: {joined}"
        );
        assert!(joined.ends_with("cargo test"), "{joined}");
    }

    /// The agent's own variables must not be able to undo the git policy:
    /// the policy is applied last, and the last `--env` is the one podman
    /// hands the process.
    #[test]
    fn agent_supplied_env_cannot_shadow_the_git_policy() {
        let ctx = ExecContext::host_unsandboxed_for_tests();
        ctx.set_container("abc123", "/workspace", ConfigAuthority::Project);
        let spec = ctx.resolve_for_agent_in(
            None,
            &[("GIT_CONFIG_COUNT".into(), "0".into())],
            "git",
            &["push"],
        );
        let joined = spec.args.join(" ");
        let theirs = joined.find("--env GIT_CONFIG_COUNT=0").expect("theirs");
        let ours = joined.find("--env GIT_CONFIG_COUNT=7").expect("ours");
        assert!(ours > theirs, "the policy must come last: {joined}");
    }

    /// Self-hosting has no podman to carry either, so `env(1)` carries
    /// both — including the directory, via its own `--chdir`.
    #[test]
    fn without_a_container_target_env_carries_the_cwd_too() {
        let ctx = ExecContext::for_tests(true);
        let spec = ctx.resolve_for_agent_in(Some("/work/p"), &[], "ls", &[]);
        assert_eq!(spec.program, "env");
        assert_eq!(spec.args[0], "--chdir=/work/p");
        assert!(spec.args.join(" ").ends_with("ls"));
    }

    /// The substrate reaches every resolved command, and reaches it as a
    /// GLOBAL flag ahead of `exec`. This is what makes `ide_exec`, the
    /// user's terminals, the language server and the file tree's git steps
    /// land in the VM (or on the remote host) without any of them knowing
    /// there is a substrate — and it is why the connection lives on the
    /// exec context rather than being passed at each of those call sites.
    #[test]
    fn every_resolved_command_carries_the_podman_connection() {
        let ctx = ExecContext::host_unsandboxed_for_tests();
        ctx.set_container("abc123", "/workspace", ConfigAuthority::Project);
        ctx.set_podman_target(crate::podman::PodmanTarget::connection("taste-ide", false));

        for spec in [
            ctx.resolve("cargo", &["build"], false),
            ctx.resolve_as(Some("root"), "systemctl", &["status"], false),
            ctx.resolve_for_agent("git", &["status"]),
            ctx.resolve_for_agent_in(Some("/workspace/crates"), &[], "cargo", &["test"]),
        ] {
            assert_eq!(spec.program, "podman");
            assert_eq!(
                &spec.args[..3],
                ["-c", "taste-ide", "exec"],
                "the connection is a global flag, and `exec` still owns its own: {:?}",
                spec.args
            );
        }

        // A host target reaches no podman, so it gains nothing.
        ctx.set_host();
        assert_eq!(ctx.resolve("cargo", &["build"], false).program, "cargo");

        // And the local target is byte-identical to the pre-substrate code.
        ctx.set_container("abc123", "/workspace", ConfigAuthority::Project);
        ctx.set_podman_target(crate::podman::PodmanTarget::local(false));
        assert_eq!(
            ctx.resolve("cargo", &["build"], false).args[0],
            "exec",
            "no connection means no flag at all"
        );
    }

    #[test]
    fn swapping_context_does_not_affect_resolved_specs() {
        let ctx = ExecContext::host_unsandboxed_for_tests();
        ctx.set_container("old", "/workspace", ConfigAuthority::Project);
        let before = ctx.resolve("bash", &[], true);
        ctx.set_container("new", "/workspace", ConfigAuthority::Project);
        // The already-resolved spec still points at the old container: a
        // running terminal keeps its process; only new spawns see "new".
        assert!(before.args.contains(&"old".to_string()));
        assert!(ctx
            .resolve("bash", &[], true)
            .args
            .contains(&"new".to_string()));
    }
}
