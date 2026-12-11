//! Relocation: running the agent inside its environment's devcontainer.
//!
//! This is the topology ENVIRONMENTS.md calls "beside the files", and it is
//! *only* a topology. The address — working directory, MCP socket, bridge
//! spelling, mode — is [`crate::AgentAim`] and does not change when an
//! agent relocates; what changes is which of [`crate::sandbox`]'s
//! confinements the spawn picks. That split is deliberate: the agent's
//! conversation has to survive moving between the two, and it survives by
//! everything addressable staying identical across the move.
//!
//! Three things had to be true for the history to survive, and each is a
//! property of a *value*, not of a code path (ROADMAP → "What C requires"):
//!
//! 1. **The working directory is the same string on both sides.** The
//!    adapter keys history by cwd (`~/.claude/projects/<flattened-cwd>/`).
//!    The supervisor binds each environment's checkout into its container a
//!    second time at its REAL host path, so `/home/u/.local/state/…/repo`
//!    resolves in both topologies and the key does not move.
//! 2. **`HOME` is the environment's home volume.** The relocated exec uses
//!    `environment::env_home_volume`, which the supervisor mounts at
//!    `policy::AGENT_HOME_IN_DEVCONTAINER`, and so does the agent's sign-in
//!    ([`relocated_login_command`]). The volume outlives container
//!    rebuilds, which is what makes a rebuild a respawn rather than an
//!    amnesia event.
//! 3. **No path translation anywhere.** Falling out of (1): the IDE and the
//!    agent speak the same absolute paths, so `fs/read_text_file`,
//!    `ide_exec` and the transcript all mean one thing.
//!
//! What relocation does change is reachability. The agent is now inside a
//! network namespace of the repo's choosing, where the auth proxy's
//! loopback port does not exist — and inside an SELinux domain that may not
//! dial anything the unconfined IDE bound, which rules out the host sockets
//! too. Both are answered the same way: the IDE's endpoints are served on
//! sockets the container's own helper binds, and the bytes ride that
//! helper's `podman exec` stdio (`taste_devcontainer::channel`). The two
//! in-container addresses that falls out of are [`Relocation::mcp_socket`]
//! and [`AuthForward::socket`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::AgentSpec;

/// What a relocated agent announces in `TASTE_IDE_CONFINEMENT`.
///
/// Distinct from `bwrap` and `direct`, the other two confinements, so
/// anything in the container — an MCP tool, a bare `env` in a shell — can
/// tell which world it is in without reverse-engineering it from `/proc`.
pub const CONFINEMENT: &str = "container-exec";

/// How a relocated agent reaches the IDE's auth proxy.
///
/// Inside the environment's container the proxy's `127.0.0.1:<port>` is a
/// different loopback than the IDE's, so `ANTHROPIC_BASE_URL` pointing at
/// it would dial nothing. What is reachable in there is the auth endpoint
/// of that environment's **channel** — a socket the container's own helper
/// bound, whose bytes ride `podman exec` stdio back to the IDE
/// (`taste_devcontainer::channel`). A tiny node forwarder turns it back
/// into an HTTP endpoint the adapter's documented `ANTHROPIC_BASE_URL`
/// mechanism can use.
///
/// `node` and not `socat`, for the same reason the MCP bridge is node: the
/// image belongs to the repo, and the one interpreter an ACP agent's
/// presence guarantees is the one its adapter is written in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthForward {
    /// The channel's auth endpoint, at its path **inside** the container.
    pub socket: PathBuf,
}

/// Everything relocation needs that the aim does not carry.
///
/// Note what changed when the socket direction inverted: the aim's
/// `mcp_socket` is a HOST path and stays correct for every outside-confined
/// topology, but a relocated agent cannot use it — a confined container may
/// not dial a socket the unconfined IDE bound. So the in-container
/// addresses live here, in the topology, which is exactly where a value
/// that differs between topologies belongs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relocation {
    /// The environment's running container, by name.
    pub container: String,
    /// Who the agent runs as there: the user the container's commands run
    /// as (`Supervisor::container_user`, the config's `remoteUser`), so
    /// what the agent writes is the user's and the channel's sockets, that
    /// user's alone, are its to dial. `None` is the image's own user.
    pub user: Option<String>,
    /// Which podman service that container is on — the local host, a
    /// machine, or a remote one.
    ///
    /// It rides on the relocation rather than being detected at the spawn
    /// because it is a fact about *this container*, and the spawn site has
    /// no way to know it. The container name alone is not an address: the
    /// same name means a different thing (or nothing) on a different
    /// service, and a relocation that named a container on the host while
    /// the environment lives in a VM would fail with podman's "no such
    /// container" at the one moment the user is waiting for an answer.
    pub podman: taste_core::PodmanTarget,
    /// The channel's MCP endpoint, at its path **inside** the container.
    /// The agent's stdio bridge dials this instead of the host socket.
    pub mcp_socket: PathBuf,
    /// Present when this spawn's credentials go through the proxy — which
    /// is to say, when `spec.env` carries an `ANTHROPIC_BASE_URL` that has
    /// to be re-pointed at something reachable from in there.
    pub auth: Option<AuthForward>,
    /// The `bin` directory of the IDE's own node inside the container,
    /// when the environment found it running there
    /// (`taste_devcontainer::agentnode`): put first on the agent's `PATH`,
    /// so the adapter, the bridge, and the forwarder all run on it and the
    /// image need carry no node. `None` uses the image's own.
    pub node_bin: Option<PathBuf>,
    /// The directory of the IDE's own Task in the container, when it runs
    /// there (`taste_devcontainer::agentnode::task_probe`): put LAST on the
    /// agent's `PATH`, so `task` works in its shell whatever the image
    /// carries and an image's own Task still wins (David, 2026-10-08:
    /// "Agents should probably understand that the IDE can inject its own
    /// Taskfile runner now"). `None` adds nothing.
    pub task_dir: Option<PathBuf>,
    /// The directory the environment channel wrote the IDE's `task`
    /// wrapper into (`taste_devcontainer::channel`): put FIRST on the
    /// agent's `PATH`, so a run of `task` in its shell is shown in the
    /// IDE's Tasks section as the user's are. The wrapper finds the real
    /// Task as before, so the image's own still wins. `None` adds nothing.
    pub task_wrapper: Option<PathBuf>,
    /// The container's agent host, when the agent is to run under it
    /// (docs/spikes/agent-continuity.md): started and owned by the host,
    /// which outlives the IDE, rather than `podman exec -i`'d by the IDE
    /// and ended with it. `None` keeps the exec.
    pub host: Option<HostAgent>,
}

/// An agent run by its container's agent host: how to reach the host, and
/// the agent's name there.
#[derive(Clone)]
pub struct HostAgent {
    pub link: Arc<dyn taste_core::agent_host::HostLink>,
    /// One agent per name per container: a start under a name in use stops
    /// what ran under it first.
    pub name: String,
}

impl std::fmt::Debug for HostAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostAgent")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl PartialEq for HostAgent {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && Arc::ptr_eq(&self.link, &other.link)
    }
}

impl Eq for HostAgent {}

/// The agent's start as its container's agent host runs it: the same
/// command, environment, and directory the `podman exec` carried, less the
/// exec itself — the host is already in the container, as the container's
/// user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedStart {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: String,
}

impl HostedStart {
    /// The whole start, hashed: an agent running under the host is the one
    /// this start would make only if its fingerprint is this.
    pub fn fingerprint(&self) -> String {
        self.hash(|_| true)
    }

    /// The same without what changes at every spawn while the agent does
    /// not: the credential's placeholder and the address of the proxy that
    /// honours it (the forwarder sets its own).
    pub fn stable(&self) -> String {
        self.hash(|key| key != "ANTHROPIC_AUTH_TOKEN" && key != "ANTHROPIC_BASE_URL")
    }

    /// The placeholder this start spends with, if any.
    pub fn token(&self) -> Option<&str> {
        self.env
            .iter()
            .rev()
            .find(|(key, _)| key == "ANTHROPIC_AUTH_TOKEN")
            .map(|(_, value)| value.as_str())
    }

    fn hash(&self, keep: impl Fn(&str) -> bool) -> String {
        use sha2::Digest;
        let mut env: Vec<&(String, String)> =
            self.env.iter().filter(|(key, _)| keep(key)).collect();
        env.sort();
        let text = serde_json::to_string(&(&self.argv, env, &self.cwd)).unwrap_or_default();
        sha2::Sha256::digest(text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

/// Compose the agent's start for its container's agent host: what
/// [`relocated_agent_command`] runs after `podman exec … <container>`, its
/// `--env`s as an environment, and its `--workdir` as the directory.
/// `extra` goes on the end of the command line (the MCP flag of an agent
/// that takes its server that way).
pub fn hosted_agent_start(
    spec: &AgentSpec,
    cwd: &Path,
    relocation: &Relocation,
    extra: &[String],
) -> HostedStart {
    let mut argv = in_container_argv(spec, relocation);
    argv.extend(extra.iter().cloned());
    let mut env = agent_env(spec);
    // ACP v2, which the container's agent host speaks to the adapter and
    // turns into the v1 everything after it reads (`acp2.js` in
    // `taste-devcontainer`). Off until a live check turns it on: only
    // `TASTE_ACP_V2=1` in the IDE's own environment asks for it, and only
    // the hosted start, since the host is where the translation lives.
    if is_claude_code(spec) && acp_v2_asked() {
        env.push((ACP_PROTOCOL.into(), "v2".into()));
    }
    HostedStart {
        argv,
        env,
        cwd: cwd.display().to_string(),
    }
}

/// The adapter's own switch between ACP versions (its README:
/// `CLAUDE_AGENT_ACP_PROTOCOL=v1|v2|auto`).
pub const ACP_PROTOCOL: &str = "CLAUDE_AGENT_ACP_PROTOCOL";

/// Whether the IDE was started with `TASTE_ACP_V2=1`.
fn acp_v2_asked() -> bool {
    std::env::var("TASTE_ACP_V2").is_ok_and(|v| v == "1")
}

/// The in-container auth forwarder, as a node program.
///
/// It listens on an **ephemeral** loopback port and hands the port to the
/// agent it starts, rather than agreeing a fixed one with the IDE. Two
/// failure modes disappear with that choice: a port already taken by
/// something the repo's own container runs, and the race between a
/// backgrounded forwarder and an agent that dials before it is listening.
/// The agent is spawned from inside `listen`'s callback, so by construction
/// there is nothing to race.
///
/// Being the agent's parent also gives it the right lifetime: the exec
/// session owns one process tree, the agent's stdio is inherited untouched
/// (ACP speaks over it), and the agent's exit code is the forwarder's.
const FORWARDER: &str = "\
const net=require('net'),cp=require('child_process');\
const sock=process.argv[1],argv=process.argv.slice(2);\
const srv=net.createServer(c=>{\
const u=net.connect(sock);\
c.pipe(u);u.pipe(c);\
const end=()=>{c.destroy();u.destroy()};\
c.on('error',end);u.on('error',end);c.on('close',end);u.on('close',end);\
});\
srv.on('error',e=>{console.error('taste-ide auth forwarder: '+e.message);process.exit(1)});\
srv.listen(0,'127.0.0.1',()=>{\
const env=Object.assign({},process.env,\
{ANTHROPIC_BASE_URL:'http://127.0.0.1:'+srv.address().port});\
const child=cp.spawn(argv[0],argv.slice(1),{stdio:'inherit',env});\
child.on('error',e=>{console.error('taste-ide: agent failed to start: '+e.message);\
process.exit(1)});\
child.on('exit',code=>process.exit(code==null?1:code));\
});";

/// Run a pinned `npx -y <package> …` from the copy the VM installed for
/// every container on it (`taste_core::agent_runtime::preinstalled_run`)
/// when it is there: `$1` is its `run`, and the `npx` command after it is
/// what runs when it is not — a VM made before the copy, or a package it
/// does not carry. `exec` either way, so nothing stays behind it: under
/// `npx`, an `npm exec` sat beside the adapter for the whole session.
const PREINSTALLED: &str =
    r#"run="$1"; shift; if [ -x "$run" ]; then shift 3; exec "$run" "$@"; fi; exec "$@""#;

/// The command the agent runs under, inside the container: itself, or the
/// forwarder wrapping itself — protected from the out-of-memory killer
/// first, so the agent, its forwarder, and the MCP bridge it starts are
/// never what a build that filled the container costs
/// (`taste_core::oom`).
fn inner_command(spec: &AgentSpec, auth: Option<&AuthForward>) -> Vec<String> {
    taste_core::oom::protected(unprotected_command(spec, auth))
}

fn unprotected_command(spec: &AgentSpec, auth: Option<&AuthForward>) -> Vec<String> {
    let mut argv: Vec<String> = Vec::new();
    if let Some(auth) = auth {
        argv.push("node".into());
        argv.push("-e".into());
        argv.push(FORWARDER.into());
        argv.push(auth.socket.display().to_string());
    }
    if let Some(run) = preinstalled(spec) {
        argv.extend([
            "sh".into(),
            "-c".into(),
            PREINSTALLED.into(),
            "taste-agent".into(),
            run,
        ]);
    }
    argv.push(spec.command.clone());
    argv.extend(spec.args.iter().cloned());
    argv
}

/// Where the VM's own copy of the package a `npx -y <package> …` spec
/// runs would be, in the container: only for that exact shape, since the
/// three arguments [`PREINSTALLED`] drops are `npx`, `-y`, and the package.
fn preinstalled(spec: &AgentSpec) -> Option<String> {
    match (spec.command.as_str(), spec.args.as_slice()) {
        ("npx", [yes, package, ..]) if yes == "-y" => {
            taste_core::agent_runtime::preinstalled_run(package)
        }
        _ => None,
    }
}

/// Compose the relocated spawn: `podman exec` into the environment's
/// container, in the environment's checkout, at its host path.
///
/// The [`Relocation`]'s own [`taste_core::PodmanTarget`] decides which
/// podman this reaches — the host's, the machine's, or a remote one's — and
/// whether it goes through `flatpak-spawn --host` because podman lives
/// outside the IDE's sandbox. Both were separate booleans once; they are
/// one value now because getting either wrong produces the same failure and
/// neither is knowable at this call site.
pub fn relocated_agent_command(
    spec: &AgentSpec,
    cwd: &Path,
    relocation: &Relocation,
) -> (String, Vec<String>) {
    // No `-t`: ACP is a stdio protocol and a pty would corrupt it. `-i`
    // because the agent reads requests from stdin for its whole life.
    exec_in_environment(spec, cwd, relocation, false)
}

/// The agent's sign-in, in the same container, home, and environment as
/// the agent itself, with a terminal: a login TUI runs in a console tab and
/// needs raw mode. Where the credentials land is the agent's home volume in
/// the environment's VM, which is the only home the agent reads.
pub fn relocated_login_command(
    spec: &AgentSpec,
    cwd: &Path,
    relocation: &Relocation,
) -> (String, Vec<String>) {
    exec_in_environment(spec, cwd, relocation, true)
}

fn exec_in_environment(
    spec: &AgentSpec,
    cwd: &Path,
    relocation: &Relocation,
    tty: bool,
) -> (String, Vec<String>) {
    let mut args: Vec<String> = Vec::new();
    args.extend(["exec".into(), if tty { "-it" } else { "-i" }.into()]);
    if let Some(user) = &relocation.user {
        args.extend(["--user".into(), user.clone()]);
    }
    args.push("--workdir".into());
    args.push(cwd.display().to_string());
    for (key, value) in agent_env(spec) {
        args.push("--env".into());
        args.push(format!("{key}={value}"));
    }
    args.push(relocation.container.clone());
    args.extend(in_container_argv(spec, relocation));
    relocation.podman.argv(args)
}

/// The agent's environment in its container, wherever it is started from.
fn agent_env(spec: &AgentSpec) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    // The agent's own home: the per-environment volume the supervisor
    // already mounts, so a rebuilt container finds the same conversations
    // — see the module docs.
    env.push((
        "HOME".into(),
        taste_core::policy::AGENT_HOME_IN_DEVCONTAINER.into(),
    ));
    // The agent's own git, inside the container, still gets the policy:
    // push blocked, hooks masked. Additive `GIT_CONFIG_*` rather than
    // `GIT_CONFIG_GLOBAL`, so the identity the supervisor inherited into
    // this container at start survives to sign the agent's commits.
    env.extend(taste_core::policy::agent_git_config_env());
    // The environment announces itself, as it does in every confinement.
    env.push((
        "TASTE_IDE_VERSION".into(),
        env!("CARGO_PKG_VERSION").to_string(),
    ));
    env.push(("TASTE_IDE_CONFINEMENT".into(), CONFINEMENT.into()));
    if is_claude_code(spec) {
        env.push((
            "CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH".into(),
            CLAUDE_MCP_TEXT_LIMIT.into(),
        ));
        env.push((CLAUDE_BACKGROUND_TASKS.into(), "1".into()));
    }
    // The spec's own environment last, so the auth proxy's placeholder
    // rides in. `ANTHROPIC_BASE_URL` is deliberately NOT filtered out here
    // — the forwarder overwrites it with the port it actually listened on,
    // and a value that never reaches the agent cannot go stale.
    env.extend(spec.env.iter().cloned());
    env
}

/// The agent's command line in its container, behind the preludes that set
/// its `PATH` and Claude Code's settings.
fn in_container_argv(spec: &AgentSpec, relocation: &Relocation) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let inner = inner_command(spec, relocation.auth.as_ref());
    // Claude Code reads and changes files through the IDE's tools, so a
    // file open in the editor is read from, and changed in, its buffer;
    // its own file tools are turned off in its settings first.
    if is_claude_code(spec) {
        args.extend([
            "sh".into(),
            "-c".into(),
            CLAUDE_PRELUDE.into(),
            "taste-agent".into(),
            front_arg(relocation),
            path_arg(&relocation.task_dir),
            claude_settings_script(&relocation.mcp_socket),
        ]);
        args.extend(inner);
        return args;
    }
    // Set in the container's own shell rather than with `--env`, which
    // would replace the image's `PATH` wholesale, and it is the image's
    // tools the agent's shell is there to reach. The directories ride as
    // arguments, never in the script.
    if relocation.node_bin.is_some()
        || relocation.task_dir.is_some()
        || relocation.task_wrapper.is_some()
    {
        args.extend([
            "sh".into(),
            "-c".into(),
            PATH_PRELUDE.into(),
            "taste-agent".into(),
            front_arg(relocation),
            path_arg(&relocation.task_dir),
        ]);
    }
    args.extend(inner);
    args
}

/// Claude Code's own file tools, turned off for an agent the IDE runs: it
/// reads and changes the workspace's files through `ide_read_file`,
/// `ide_edit_file`, and `ide_write_file` instead, which read from, and
/// change, the buffer the user has open (David, 2026-10-05: "The file
/// watcher isn't sufficient to ensure the agent is reading and writing
/// from/to my buffer when a file is open for editing"). The adapter writes
/// with these natively and never asks the client (ACP `fs/*`), so this is
/// the one place the choice can be made, through Claude Code's documented
/// `permissions.deny` setting. Search (Glob, Grep) and the shell stay.
pub const CLAUDE_DENIED_TOOLS: [&str; 4] = ["Read", "Edit", "Write", "MultiEdit"];

/// And the IDE's read, allowed without asking, as Read was — the project's
/// memory, the agent's own notes, which it kept without asking — and the
/// IDE's own guidance, which is its instructions read again.
pub const CLAUDE_ALLOWED_TOOLS: [&str; 6] = [
    "mcp__taste-ide__ide_read_file",
    "mcp__taste-ide__ide_guide",
    "mcp__taste-ide__memory_list",
    "mcp__taste-ide__memory_read",
    "mcp__taste-ide__memory_save",
    "mcp__taste-ide__memory_delete",
];

/// How long an MCP server's instructions and tool descriptions may be
/// before Claude Code cuts them, through its documented
/// `CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH`. Its default, 2,048 characters,
/// took the IDE's instructions off after their first paragraph — the
/// backlog, the replies, the coordinator's brief, and the project's memory
/// all past it (2026-10-05).
const CLAUDE_MCP_TEXT_LIMIT: &str = "32768";

/// Claude Code's documented switch for backgrounding long work in a
/// session that is not a terminal's, which the adapter's Agent SDK session
/// is: with it, a call to the IDE's tools that answers as an MCP task
/// (`taste_mcp`'s tasks) is followed in the background while the agent
/// works on, and a subagent running past about two minutes moves to the
/// background too, reporting back as the chat's task cards draw it. Without
/// it, Claude Code makes no MCP task of any call (Claude Code docs, MCP →
/// "What a call needs to become an MCP task").
const CLAUDE_BACKGROUND_TASKS: &str = "CLAUDE_AUTO_BACKGROUND_TASKS";

/// A directory for the agent's `PATH`, as a prelude's argument: empty for
/// none.
fn path_arg(dir: &Option<PathBuf>) -> String {
    dir.as_ref()
        .map(|dir| dir.display().to_string())
        .unwrap_or_default()
}

/// Run before an agent: `$1` a directory for the front of `PATH` (the
/// IDE's node), `$2` one for the end (the IDE's Task), either empty for
/// none, and the agent's command after.
/// What goes first on the agent's `PATH`, as one `PATH` fragment: the
/// `task` wrapper's directory, then the IDE's node's `bin`, each when there
/// is one.
fn front_arg(relocation: &Relocation) -> String {
    [&relocation.task_wrapper, &relocation.node_bin]
        .into_iter()
        .filter_map(|dir| dir.as_ref().map(|d| d.display().to_string()))
        .collect::<Vec<_>>()
        .join(":")
}

const PATH_PRELUDE: &str = r#"[ -n "$1" ] && PATH="$1:$PATH"; [ -n "$2" ] && PATH="$PATH:$2"; export PATH; shift 2; exec "$@""#;

/// [`PATH_PRELUDE`] for Claude Code, with `$3` the settings script. A
/// settings file that cannot be merged leaves the agent with its own
/// tools, which still work, so a failure there does not stop the start.
const CLAUDE_PRELUDE: &str = r#"[ -n "$1" ] && PATH="$1:$PATH"; [ -n "$2" ] && PATH="$PATH:$2"; export PATH; node -e "$3" || true; shift 3; exec "$@""#;

/// Whether agent `agent_id` reads the user's queued messages within its
/// turn, at its next tool call, rather than only once the turn ends:
/// Claude Code, through the `PostToolUse` hook its settings are given here
/// (`taste_core::nudge::TAKE_TOOL`). A message with an attachment still
/// waits for the turn's end; other agents are asked to end the turn.
pub fn reads_queued_within_turn(agent_id: &str) -> bool {
    agent_id == crate::registry::CLAUDE_CODE || agent_id == crate::registry::CLAUDE_CODE_CUSTOM
}

fn is_claude_code(spec: &AgentSpec) -> bool {
    spec.id == crate::registry::CLAUDE_CODE || spec.id == crate::registry::CLAUDE_CODE_CUSTOM
}

/// The node program that merges [`CLAUDE_DENIED_TOOLS`] and
/// [`CLAUDE_ALLOWED_TOOLS`] into `~/.claude/settings.json` — the agent's
/// own home, its environment's volume — keeping whatever else is there,
/// and turns Claude Code's own auto memory off (`autoMemoryEnabled`): the
/// project's memory is the IDE's, on the user's machine, shared by every
/// environment (`taste_core::memory`), where Claude Code's was a
/// directory in this one environment's home, in the VM. It also empties
/// Claude Code's commit and pull request attribution (`attribution`), so
/// no Co-Authored-By trailer or "Generated with" line goes into the
/// user's history: the commits are theirs. And it takes out the
/// `idleCompaction: false` an earlier IDE wrote there to keep the adapter's
/// idle compaction off while the IDE ran its own: the adapter's is the one
/// now, and on, as Claude Code ships it. That deletion is a migration with
/// a date: by 2027-05-14 every environment has started on a build that
/// makes it, and it comes out then (the test
/// `the_idle_compaction_migration_is_removed_on_time` fails from that day). A file that does not parse is left
/// alone rather than replaced.
///
/// And it installs the IDE's message hook ([`CLAUDE_MESSAGE_HOOK`]) beside
/// the settings, run after every tool call: the user's messages waiting
/// behind the turn reach the agent at its next step, as they do in Claude
/// Code's own editor integrations, where ACP alone can only send them
/// after the turn ends or cancel the turn to make room (David,
/// 2026-10-26). An entry of the IDE's from an earlier start is replaced,
/// never repeated, and the hooks of anyone else's are kept.
fn claude_settings_script(socket: &Path) -> String {
    let list = |tools: &[&str]| serde_json::to_string(tools).unwrap_or_else(|_| "[]".into());
    let quoted = |text: &str| serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
    let hook = CLAUDE_MESSAGE_HOOK.replace("TAKE_TOOL", taste_core::nudge::TAKE_TOOL);
    let command = format!(
        "node \"$HOME/.claude/{CLAUDE_MESSAGE_HOOK_FILE}\" {}",
        quoted(&socket.display().to_string())
    );
    format!(
        "const fs=require('fs'),path=require('path');\
         const f=path.join(process.env.HOME,'.claude','settings.json');\
         let s={{}};\
         if(fs.existsSync(f)){{try{{s=JSON.parse(fs.readFileSync(f,'utf8'))}}catch(e){{process.exit(0)}}}}\
         const p=s.permissions=s.permissions||{{}};\
         const add=(k,v)=>{{p[k]=[...new Set([...(p[k]||[]),...v])]}};\
         add('deny',{deny});add('allow',{allow});s.autoMemoryEnabled=false;delete s.idleCompaction;\
         s.attribution={{...s.attribution,commit:'',pr:''}};\
         const hooks=s.hooks=s.hooks||{{}};\
         const ours=g=>(g.hooks||[]).some(h=>String(h.command||'').includes({file}));\
         hooks.PostToolUse=[...(hooks.PostToolUse||[]).filter(g=>!ours(g)),\
         {{matcher:'*',hooks:[{{type:'command',command:{command},timeout:5}}]}}];\
         fs.mkdirSync(path.dirname(f),{{recursive:true}});\
         fs.writeFileSync(path.join(path.dirname(f),{file}),{hook});\
         fs.writeFileSync(f+'.taste-part',JSON.stringify(s,null,2)+'\\n');\
         fs.renameSync(f+'.taste-part',f);",
        deny = list(&CLAUDE_DENIED_TOOLS),
        allow = list(&CLAUDE_ALLOWED_TOOLS),
        file = quoted(CLAUDE_MESSAGE_HOOK_FILE),
        command = quoted(&command),
        hook = quoted(&hook),
    )
}

/// Where [`CLAUDE_MESSAGE_HOOK`] is written, in the agent's `~/.claude`.
const CLAUDE_MESSAGE_HOOK_FILE: &str = "taste-ide-messages.cjs";

/// Claude Code's `PostToolUse` hook, as the IDE installs it: it asks the
/// IDE, on the environment's MCP socket (its argument), for the user's
/// messages waiting behind the turn ([`taste_core::nudge::TAKE_TOOL`],
/// standing in for `TAKE_TOOL` here), and gives them back to Claude Code as
/// `additionalContext`, which Claude reads at its next request, beside the
/// tool result. Written as facts, as Claude Code's hooks documentation
/// asks of injected context. Fails open, and quickly: an IDE that does not
/// answer within four seconds, or answers with nothing, adds nothing, and
/// the message is sent after the turn as before.
///
/// Only the main agent's own tool calls take a message. The hook fires for
/// a subagent's tool calls too, and one that took the message put it in
/// the subagent's context and nowhere else: the user's "Pls cancel it" went
/// to the subagent it was about, which stopped, and the agent the user was
/// talking to said the message never came through this chat (David,
/// 2026-12-10: "The agent keeps thinking it got messages from me through
/// some sort of operational channel instead of in a normal way"). Claude
/// Code's hook input carries `agent_id` only when the hook fires within a
/// subagent (`BaseHookInput`, "Use this field (not agent_type) to
/// distinguish subagent calls from main-thread calls"), so a call that has
/// one asks the IDE for nothing, and the message waits for the main
/// agent's next tool call, or the turn's end.
const CLAUDE_MESSAGE_HOOK: &str = r#"'use strict';
// The IDE's message hook (taste-ide): after each tool call, the user's
// messages waiting behind the turn, for the next step. Rewritten by the IDE
// at each start; edits here do not last.
const net = require('net');
let done = false;
const finish = (text) => {
  if (done) return;
  done = true;
  if (text) {
    process.stdout.write(JSON.stringify({
      hookSpecificOutput: { hookEventName: 'PostToolUse', additionalContext: text },
    }));
  }
  process.exit(0);
};
setTimeout(() => finish(''), 4000);
// What Claude Code says about the call, on stdin: `agent_id` is there only
// for a subagent's, which leaves the messages for the main agent.
let input = '';
process.stdin.on('data', (data) => { input += data; });
process.stdin.on('error', () => ask());
process.stdin.on('end', () => {
  let call = {};
  try { call = JSON.parse(input); } catch (e) {}
  if (call && call.agent_id) finish(''); else ask();
});
const words = (messages) => {
  const head = messages.length === 1
    ? 'The user sent this message while you were working on this turn. It reached you here, at your next step, rather than after the turn:'
    : `The user sent these ${messages.length} messages while you were working on this turn, in this order. They reached you here, at your next step, rather than after the turn:`;
  return head + '\n\n' + messages.join('\n\n---\n\n');
};
let asked = false;
const ask = () => {
  if (asked || done) return;
  asked = true;
  const socket = net.connect(process.argv[2]);
  socket.on('error', () => finish(''));
  socket.on('connect', () => {
    socket.write(JSON.stringify({
      jsonrpc: '2.0', id: 1, method: 'tools/call',
      params: { name: 'TAKE_TOOL', arguments: {} },
    }) + '\n');
  });
  let buffered = '';
  socket.on('data', (data) => {
    buffered += data;
    let end;
    while ((end = buffered.indexOf('\n')) >= 0) {
      const line = buffered.slice(0, end);
      buffered = buffered.slice(end + 1);
      try {
        const reply = JSON.parse(line);
        if (reply.id !== 1) continue;
        const text = reply.result && reply.result.content && reply.result.content[0]
          && reply.result.content[0].text;
        const messages = text ? JSON.parse(text).messages : [];
        finish(messages && messages.length ? words(messages) : '');
      } catch (e) {
        finish('');
      }
    }
  });
};
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> AgentSpec {
        let mut spec = AgentSpec::new("claude-code", "Claude", "npx", &["acp"], &[]);
        spec.env
            .push(("ANTHROPIC_BASE_URL".into(), "http://127.0.0.1:41234".into()));
        spec.env
            .push(("ANTHROPIC_AUTH_TOKEN".into(), "sk-ant-taste-abc".into()));
        spec
    }

    fn relocation_on(podman: taste_core::PodmanTarget) -> Relocation {
        let env = taste_core::environment::EnvironmentId::parse("review").unwrap();
        Relocation {
            container: "taste-abc123-review".into(),
            user: None,
            podman,
            mcp_socket: taste_core::environment::container_mcp_socket(&env),
            auth: Some(AuthForward {
                socket: taste_core::environment::container_auth_socket(&env),
            }),
            node_bin: None,
            task_dir: None,
            task_wrapper: None,
            host: None,
        }
    }

    fn relocation() -> Relocation {
        relocation_on(taste_core::PodmanTarget::local(false))
    }

    /// The agent runs as the container's user, named on the exec itself
    /// and before the container, where podman reads it; with none named,
    /// as the image's own.
    #[test]
    fn the_agent_runs_as_the_containers_user() {
        let mut relocation = relocation();
        relocation.user = Some("dev".into());
        let (_, args) = relocated_agent_command(&spec(), Path::new("/work/p"), &relocation);
        let user = args.iter().position(|a| a == "--user").expect("a --user");
        let container = args
            .iter()
            .position(|a| a == "taste-abc123-review")
            .unwrap();
        assert_eq!(args[user + 1], "dev");
        assert!(user < container, "{args:?}");
        let (_, args) = relocated_agent_command(&spec(), Path::new("/work/p"), &self::relocation());
        assert!(!args.contains(&"--user".to_string()), "{args:?}");
    }

    /// With the IDE's own Task found in the container, the agent's shell
    /// has `task` after the image's own tools, and with nothing else the
    /// IDE adds, the prelude still runs to put it there.
    #[test]
    fn the_injected_task_goes_last_on_the_images_path() {
        let mut relocation = relocation();
        relocation.task_dir = Some("/opt/taste-agent/task-v3.54.0-linux-amd64".into());
        let mut spec = spec();
        spec.id = "another-agent".into();
        let (_, args) = relocated_agent_command(&spec, Path::new("/w"), &relocation);
        let container = args
            .iter()
            .position(|a| a == "taste-abc123-review")
            .unwrap();
        assert_eq!(args[container + 3], PATH_PRELUDE);
        assert!(PATH_PRELUDE.contains(r#"PATH="$PATH:$2""#));
        assert_eq!(args[container + 5], "", "no node of the IDE's");
        assert_eq!(
            args[container + 6],
            "/opt/taste-agent/task-v3.54.0-linux-amd64"
        );
    }

    /// With the IDE's own node found in the container, the agent runs with
    /// it first on the image's `PATH`, the directory an argument rather
    /// than part of the script, and the command itself unchanged after.
    #[test]
    fn the_injected_node_goes_first_on_the_images_path() {
        let mut relocation = relocation();
        relocation.node_bin = Some("/opt/taste-agent/node-v24.21.0-linux-x64/bin".into());
        let mut spec = spec();
        spec.id = "another-agent".into();
        let spec = &spec;
        let (_, args) = relocated_agent_command(spec, Path::new("/w"), &relocation);
        let container = args
            .iter()
            .position(|a| a == "taste-abc123-review")
            .unwrap();
        assert_eq!(args[container + 1], "sh");
        assert_eq!(args[container + 2], "-c");
        assert!(
            !args[container + 3].contains("/opt/taste-agent"),
            "{args:?}"
        );
        assert_eq!(
            args[container + 5],
            "/opt/taste-agent/node-v24.21.0-linux-x64/bin"
        );
        let (_, plain) = relocated_agent_command(spec, Path::new("/w"), &self::relocation());
        let tail = &plain[plain
            .iter()
            .position(|a| a == "taste-abc123-review")
            .unwrap()
            + 1..];
        assert_eq!(
            &args[container + 7..],
            tail,
            "the same command, after the prefix"
        );
    }

    fn args_for(sandboxed: bool) -> (String, Vec<String>) {
        relocated_agent_command(
            &spec(),
            Path::new("/home/u/.local/state/taste-ide/environments/abc123/review/repo"),
            &relocation_on(taste_core::PodmanTarget::local(sandboxed)),
        )
    }

    /// The agent follows its environment onto the substrate. A relocation
    /// that named the container but not the service would exec into
    /// whatever happened to answer locally — usually nothing, at the exact
    /// moment the user is waiting for a reply.
    #[test]
    fn a_relocated_agent_execs_into_the_substrate_its_container_is_on() {
        let (program, args) = relocated_agent_command(
            &spec(),
            Path::new("/work/p"),
            &relocation_on(taste_core::PodmanTarget::connection("taste-ide", false)),
        );
        assert_eq!(program, "podman");
        assert_eq!(&args[..4], ["-c", "taste-ide", "exec", "-i"]);
        assert!(args.contains(&"taste-abc123-review".to_string()));

        // ...and under Flatpak, both facts at once: the host's binary and
        // the machine's service.
        let (program, args) = relocated_agent_command(
            &spec(),
            Path::new("/work/p"),
            &relocation_on(taste_core::PodmanTarget::connection("taste-ide", true)),
        );
        assert_eq!(program, "flatpak-spawn");
        assert_eq!(
            &args[..6],
            ["--host", "podman", "-c", "taste-ide", "exec", "-i"]
        );
    }

    /// The whole of relocation, as one argv: exec into THIS environment's
    /// container, in THIS environment's checkout at its host path.
    #[test]
    fn the_relocated_spawn_execs_into_the_environments_container() {
        let (program, args) = args_for(false);
        assert_eq!(program, "podman");
        assert_eq!(args[0], "exec");
        assert!(args.contains(&"-i".to_string()));
        assert!(!args.contains(&"-t".to_string()), "a pty would corrupt ACP");

        let workdir = args.iter().position(|a| a == "--workdir").unwrap();
        assert_eq!(
            args[workdir + 1],
            "/home/u/.local/state/taste-ide/environments/abc123/review/repo",
            "the cwd must be the HOST path, or the adapter loses its history"
        );

        // The container name comes last before the command.
        let container = args
            .iter()
            .position(|a| a == "taste-abc123-review")
            .unwrap();
        // Claude Code's settings prelude first, then the out-of-memory
        // killer's protection, then the forwarder wrapping the agent.
        assert_eq!(args[container + 3], CLAUDE_PRELUDE);
        let protected = container + 8;
        assert_eq!(
            args[protected..protected + taste_core::oom::PROTECTED_PREFIX],
            taste_core::oom::protected([])[..]
        );
        assert_eq!(
            args[protected + taste_core::oom::PROTECTED_PREFIX],
            "node",
            "the forwarder wraps the agent"
        );
        assert!(args[container..].contains(&"npx".to_string()));
    }

    /// Flags stay paired and every `--env` carries a value, the failure
    /// that once made podman parse a value as the image.
    #[test]
    fn flags_keep_their_values() {
        for sandboxed in [false, true] {
            let (program, args) = args_for(sandboxed);
            assert_eq!(program, if sandboxed { "flatpak-spawn" } else { "podman" });
            if sandboxed {
                assert_eq!(&args[..2], ["--host", "podman"]);
            }
            let end = args
                .iter()
                .position(|a| a == "taste-abc123-review")
                .unwrap();
            for (index, arg) in args[..end].iter().enumerate() {
                if arg == "--env" || arg == "--workdir" {
                    let value = args
                        .get(index + 1)
                        .unwrap_or_else(|| panic!("{arg} at end of args: {args:?}"));
                    assert!(
                        !value.starts_with("--"),
                        "{arg} followed by flag {value}: {args:?}"
                    );
                }
            }
        }
    }

    /// Pitfall 2: history lives under HOME. Both topologies must name the
    /// same mount point, or relocating an agent loses its conversation.
    #[test]
    fn home_is_the_agent_home_the_supervisor_mounts() {
        let (_, args) = args_for(false);
        assert!(args.contains(&format!(
            "HOME={}",
            taste_core::policy::AGENT_HOME_IN_DEVCONTAINER
        )));
    }

    /// The agent's own git inside the container is still push-blocked, and
    /// still cannot be steered by a repo-supplied hook.
    #[test]
    fn the_git_policy_rides_into_the_container() {
        let (_, args) = args_for(false);
        let joined = args.join(" ");
        for (key, value) in taste_core::policy::agent_git_config_env() {
            assert!(joined.contains(&format!("--env {key}={value}")), "{joined}");
        }
        assert!(joined.contains("pushInsteadOf"), "{joined}");
        assert!(joined.contains("core.hooksPath"), "{joined}");
        // GIT_CONFIG_GLOBAL would REPLACE the container's config and take
        // the inherited identity with it.
        assert!(!joined.contains("GIT_CONFIG_GLOBAL"), "{joined}");
    }

    /// The placeholder is the agent's only credential, in this topology as
    /// in every other, and it has to survive into the container.
    #[test]
    fn the_placeholder_reaches_the_relocated_agent() {
        let (_, args) = args_for(false);
        let joined = args.join(" ");
        assert!(joined.contains("--env ANTHROPIC_AUTH_TOKEN=sk-ant-taste-abc"));
        assert!(joined.contains(&format!("--env TASTE_IDE_CONFINEMENT={CONFINEMENT}")));
        assert!(joined.contains("--env TASTE_IDE_VERSION="));
        // Environment before the container name, or podman reads it as the
        // command.
        let container = args
            .iter()
            .position(|a| a == "taste-abc123-review")
            .unwrap();
        let token = args
            .iter()
            .position(|a| a == "ANTHROPIC_AUTH_TOKEN=sk-ant-taste-abc")
            .unwrap();
        assert!(token < container);
    }

    /// The forwarder is what makes the proxy reachable from a container
    /// with its own netns: a unix socket in, loopback HTTP out, and the
    /// agent started only once it is listening.
    #[test]
    fn the_forwarder_bridges_the_socket_and_starts_the_agent_after_listening() {
        let argv = inner_command(
            &spec(),
            Some(&AuthForward {
                socket: PathBuf::from("/tmp/taste-ide-review/auth.sock"),
            }),
        );
        let argv = &argv[taste_core::oom::PROTECTED_PREFIX..];
        assert_eq!(argv[0], "node");
        assert_eq!(argv[1], "-e");
        assert_eq!(argv[3], "/tmp/taste-ide-review/auth.sock");
        assert_eq!(&argv[4..], ["npx", "acp"]);

        let js = &argv[2];
        // Both directions, or the agent talks and never hears back.
        assert!(js.contains("c.pipe(u)") && js.contains("u.pipe(c)"), "{js}");
        // Ephemeral port, handed to the child — no fixed port to collide
        // with whatever the repo's own container runs.
        assert!(js.contains("srv.listen(0,'127.0.0.1'"), "{js}");
        assert!(js.contains("ANTHROPIC_BASE_URL"), "{js}");
        assert!(js.contains("srv.address().port"), "{js}");
        // The agent is spawned INSIDE the listen callback: no race, by
        // construction rather than by a sleep.
        let listening = js.find("srv.listen(0").unwrap();
        let spawning = js.find("cp.spawn(").unwrap();
        assert!(spawning > listening, "{js}");
        // stdio untouched: ACP speaks over it.
        assert!(js.contains("stdio:'inherit'"), "{js}");
        // A forwarder that cannot bind must SAY so rather than hang.
        assert!(js.contains("console.error"), "{js}");
        assert!(!js.contains("socat"), "{js}");
    }

    /// Both addresses a relocated agent dials are INSIDE the container.
    ///
    /// This is the whole of the socket-direction inversion, as a property of
    /// the values: a host path here would be a socket the unconfined IDE
    /// bound, which a `container_t` process is refused `connectto` on — the
    /// EACCES that made relocation impossible on every SELinux-enforcing
    /// host. Both endpoints are bound by the container's own agent host
    /// instead (`taste_devcontainer::channel`).
    #[test]
    fn everything_a_relocated_agent_dials_is_inside_the_container() {
        let env = taste_core::environment::EnvironmentId::parse("review").unwrap();
        let relocation = relocation();
        for socket in [
            &relocation.mcp_socket,
            &relocation.auth.as_ref().unwrap().socket,
        ] {
            assert!(
                socket.starts_with(taste_core::environment::container_channel_dir(&env)),
                "{socket:?} is not an endpoint the container binds for itself"
            );
        }
        // ...and they are not the aim's host socket, which stays correct for
        // every outside-confined topology and wrong for this one.
        let aim = crate::AgentAim::new(Path::new("/work/p"), env, "/usr/bin/taste-ide", true);
        assert_ne!(relocation.mcp_socket, aim.mcp_socket);
    }

    /// No proxy for this spawn (a non-Anthropic agent, or the opt-out):
    /// nothing is wrapped, and the agent is exec'd directly.
    #[test]
    fn without_the_proxy_the_agent_is_exec_d_directly() {
        let mut spec = spec();
        spec.env.clear();
        spec.id = "another-agent".into();
        let (_, args) = relocated_agent_command(
            &spec,
            Path::new("/work/p"),
            &Relocation {
                container: "c".into(),
                user: None,
                podman: taste_core::PodmanTarget::local(false),
                mcp_socket: PathBuf::from("/tmp/taste-ide-p/mcp.sock"),
                auth: None,
                node_bin: None,
                task_dir: None,
                task_wrapper: None,
                host: None,
            },
        );
        let container = args.iter().position(|a| a == "c").unwrap();
        assert_eq!(
            args[container + 1..],
            taste_core::oom::protected(["npx".into(), "acp".into()])[..]
        );
        assert!(!args.iter().any(|a| a.contains("createServer")));
    }

    /// Claude Code starts behind the prelude: the IDE's node first on the
    /// path when there is one, its settings merged, then the same command.
    #[test]
    fn claude_code_starts_with_its_file_tools_turned_off() {
        let mut relocation = relocation();
        relocation.node_bin = Some("/opt/taste-agent/bin".into());
        let (_, args) = relocated_agent_command(&spec(), Path::new("/w"), &relocation);
        let container = args
            .iter()
            .position(|a| a == "taste-abc123-review")
            .unwrap();
        assert_eq!(args[container + 3], CLAUDE_PRELUDE);
        assert_eq!(args[container + 5], "/opt/taste-agent/bin");
        assert!(args[container + 7].contains("\"Edit\""), "{args:?}");
        let (_, plain) = relocated_agent_command(&spec(), Path::new("/w"), &self::relocation());
        assert_eq!(
            plain[container + 5],
            "",
            "no node of the IDE's: nothing prepended"
        );
        assert_eq!(&args[container + 7..], &plain[container + 7..]);
    }

    /// The message hook, run by node against a stand-in for the IDE's
    /// socket: a waiting message comes back as the context Claude Code
    /// reads, nothing waiting adds nothing, and no IDE at all adds nothing
    /// rather than failing the tool call.
    #[test]
    fn the_message_hook_hands_claude_what_waits_and_nothing_else() {
        use std::io::{BufRead, Write};
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("SKIP: no node on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let hook = dir.path().join(CLAUDE_MESSAGE_HOOK_FILE);
        std::fs::write(
            &hook,
            CLAUDE_MESSAGE_HOOK.replace("TAKE_TOOL", taste_core::nudge::TAKE_TOOL),
        )
        .unwrap();
        let answering = |messages: serde_json::Value| -> String {
            let socket = dir
                .path()
                .join(format!("ide-{}.sock", messages.to_string().len()));
            let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            let server = std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                std::io::BufReader::new(&stream)
                    .read_line(&mut line)
                    .unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["params"]["name"], taste_core::nudge::TAKE_TOOL);
                let text = serde_json::json!({ "messages": messages }).to_string();
                let reply = serde_json::json!({
                    "jsonrpc": "2.0", "id": request["id"],
                    "result": { "content": [{ "type": "text", "text": text }] },
                });
                (&stream)
                    .write_all(format!("{reply}\n").as_bytes())
                    .unwrap();
            });
            let out = std::process::Command::new("node")
                .arg(&hook)
                .arg(&socket)
                .output()
                .unwrap();
            // A hook that never asked leaves the stand-in waiting: one
            // connection of the test's own ends that wait, as a failure,
            // never a hang.
            let _ = std::os::unix::net::UnixStream::connect(&socket);
            assert!(
                server.join().is_ok(),
                "the hook never asked: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap()
        };
        let said = answering(serde_json::json!(["use the other parser"]));
        let said: serde_json::Value = serde_json::from_str(&said).unwrap();
        assert_eq!(said["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        let context = said["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(context.ends_with("use the other parser"), "{context}");
        assert_eq!(answering(serde_json::json!([])), "");
        // No IDE behind the socket: nothing, and no failure.
        let out = std::process::Command::new("node")
            .arg(&hook)
            .arg(dir.path().join("nobody.sock"))
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(out.stdout.is_empty());
        // A subagent's tool call, as Claude Code describes it on stdin: the
        // IDE is not asked, so a waiting message stays for the main agent.
        let socket = dir.path().join("subagent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let call = |input: &serde_json::Value| {
            let mut child = std::process::Command::new("node")
                .arg(&hook)
                .arg(&socket)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.to_string().as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        };
        let out = call(&serde_json::json!({
            "hook_event_name": "PostToolUse", "tool_name": "Bash",
            "agent_id": "a7f3", "agent_type": "general-purpose",
        }));
        assert!(out.status.success());
        assert!(out.stdout.is_empty());
        listener.set_nonblocking(true).unwrap();
        assert!(
            listener.accept().is_err(),
            "a subagent's tool call asked the IDE for the user's messages"
        );
        // The main agent's own, with the same input otherwise, does ask.
        let asker = std::thread::spawn(move || call_main(&hook, &socket));
        listener.set_nonblocking(false).unwrap();
        let (stream, _) = listener.accept().unwrap();
        drop(stream);
        assert!(asker.join().unwrap().status.success());
    }

    fn call_main(hook: &std::path::Path, socket: &std::path::Path) -> std::process::Output {
        use std::io::Write;
        let mut child = std::process::Command::new("node")
            .arg(hook)
            .arg(socket)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let input = serde_json::json!({ "hook_event_name": "PostToolUse", "tool_name": "Bash" });
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// The merge, run by node against a home of its own: the rules join
    /// whatever the file holds, twice is once, and a file that does not
    /// parse is left as it was.
    /// When the settings merge stops deleting `idleCompaction` (2027-05-14,
    /// UTC, as Unix seconds): six months after the IDE's own idle
    /// compaction was removed (David, 2026-11-14: "Remove it in 6 months").
    const IDLE_COMPACTION_MIGRATION_ENDS: u64 = 1_810_252_800;

    /// The `delete s.idleCompaction` in [`claude_settings_script`] has
    /// done its work by [`IDLE_COMPACTION_MIGRATION_ENDS`]: from that day
    /// this fails until it, its assertion in the test below, the sentence
    /// about it in the script's doc, the constant, and this test are
    /// removed.
    #[test]
    fn the_idle_compaction_migration_is_removed_on_time() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(
            now < IDLE_COMPACTION_MIGRATION_ENDS,
            "2027-05-14 has passed: remove `delete s.idleCompaction` from the Claude settings \
             merge, with its doc sentence, its assertion, IDLE_COMPACTION_MIGRATION_ENDS, \
             and this test"
        );
        assert!(claude_settings_script(Path::new("/run/taste/mcp.sock"))
            .contains("delete s.idleCompaction;"));
    }

    #[test]
    fn the_settings_merge_keeps_what_is_there() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("SKIP: no node on this machine");
            return;
        }
        let home = std::env::temp_dir().join(format!("taste-claude-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let file = home.join(".claude/settings.json");
        std::fs::write(
            &file,
            r#"{"model":"opus","idleCompaction":false,"permissions":{"deny":["Bash(rm:*)"],"allow":["Bash(ls:*)"]},"hooks":{"PostToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"./lint.sh"}]}]}}"#,
        )
        .unwrap();
        let run = || {
            let out = std::process::Command::new("node")
                .arg("-e")
                .arg(claude_settings_script(Path::new("/run/taste/mcp.sock")))
                .env("HOME", &home)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run();
        run();
        let merged: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(merged["model"], "opus");
        assert_eq!(
            merged["permissions"]["deny"],
            serde_json::json!(["Bash(rm:*)", "Read", "Edit", "Write", "MultiEdit"])
        );
        assert_eq!(merged["permissions"]["allow"][0], "Bash(ls:*)");
        assert_eq!(
            merged["permissions"]["allow"][1],
            "mcp__taste-ide__ide_read_file"
        );
        assert_eq!(merged["autoMemoryEnabled"], false);
        // What an earlier IDE wrote to keep the adapter's off is gone.
        assert!(merged.get("idleCompaction").is_none());
        assert_eq!(
            merged["attribution"],
            serde_json::json!({"commit": "", "pr": ""})
        );
        // The IDE's message hook joins the hooks there, once however often
        // the merge runs, with the socket it asks, and its script beside
        // the settings.
        let post = merged["hooks"]["PostToolUse"].as_array().unwrap();
        assert_eq!(post.len(), 2, "{post:?}");
        assert_eq!(post[0]["hooks"][0]["command"], "./lint.sh");
        let ours = post[1]["hooks"][0]["command"].as_str().unwrap();
        assert!(ours.contains(CLAUDE_MESSAGE_HOOK_FILE), "{ours}");
        assert!(ours.contains("/run/taste/mcp.sock"), "{ours}");
        assert_eq!(post[1]["matcher"], "*");
        let script =
            std::fs::read_to_string(home.join(".claude").join(CLAUDE_MESSAGE_HOOK_FILE)).unwrap();
        assert!(script.contains(taste_core::nudge::TAKE_TOOL));
        assert!(
            !script.contains("TAKE_TOOL"),
            "the placeholder was replaced"
        );
        std::fs::write(&file, "{ not json").unwrap();
        run();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{ not json");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A pinned `npx -y` runs the VM's own copy of the package when the
    /// container has it, with the agent's own arguments, and `npx` when it
    /// does not; any other command is left as it is.
    #[test]
    fn a_pinned_adapter_runs_from_the_vms_copy_when_there_is_one() {
        let spec = AgentSpec::new(
            "claude-code",
            "Claude",
            "npx",
            &["-y", "@scope/adapter@1.2.3", "--flag"],
            &[],
        );
        let argv = inner_command(&spec, None);
        // Out of the out-of-memory killer's way first, whatever runs.
        assert_eq!(
            argv[..taste_core::oom::PROTECTED_PREFIX],
            taste_core::oom::protected([])[..]
        );
        let argv = &argv[taste_core::oom::PROTECTED_PREFIX..];
        assert_eq!(&argv[..3], ["sh", "-c", PREINSTALLED]);
        assert_eq!(
            argv[4],
            format!(
                "{}/agents/scope-adapter-1.2.3/run",
                taste_core::agent_runtime::IN_CONTAINER
            )
        );
        assert_eq!(&argv[5..], ["npx", "-y", "@scope/adapter@1.2.3", "--flag"]);
        // Unpinned, or not `npx -y`: nothing is put in front.
        for (command, args) in [
            ("npx", vec!["-y", "@scope/adapter", "--flag"]),
            ("npx", vec!["acp"]),
            ("adapter", vec!["-y", "x@1"]),
        ] {
            let spec = AgentSpec::new("a", "A", command, &args, &[]);
            assert_eq!(
                inner_command(&spec, None)[taste_core::oom::PROTECTED_PREFIX],
                command
            );
        }
    }

    /// The selector itself, run: the copy with the agent's arguments when it
    /// is executable, the `npx` command whole when it is not.
    #[test]
    fn the_selector_runs_the_copy_or_falls_back_to_npx() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("run");
        let npx = dir.path().join("npx");
        for (path, said) in [(&run, "copy"), (&npx, "npx")] {
            std::fs::write(path, format!("#!/bin/sh\necho {said} \"$@\"\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let select = |run: &std::path::Path| {
            let out = std::process::Command::new("sh")
                .args(["-c", PREINSTALLED, "taste-agent"])
                .arg(run)
                .arg(&npx)
                .args(["-y", "@scope/adapter@1.2.3", "--flag", "two words"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert_eq!(select(&run), "copy --flag two words");
        assert_eq!(
            select(&dir.path().join("missing")),
            "npx -y @scope/adapter@1.2.3 --flag two words"
        );
    }
}
