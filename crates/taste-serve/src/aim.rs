//! Where an environment's chat agent works and runs, decided once for the
//! window's chat pane and the keeper alike.
//!
//! The chat pane spawns an agent there, and the keeper attaches to the one
//! running there while no window is open (docs/spikes/agent-continuity.md,
//! phase 5). Both must name the same container, sockets, user, node, and
//! host, or the keeper attaches to something the chat never started — so
//! there is one implementation here, and each calls it rather than building
//! the value itself.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use taste_acp::{AgentAim, AgentSpec, AuthForward, HostAgent, Relocation};
use taste_core::environment::EnvironmentId;
use taste_devcontainer::{AgentHosting, Supervisor};

/// Where an environment's agent works: its checkout, the way its files are
/// reached (this host's, or the files service of the VM the checkout is
/// in), its MCP socket, and its mode. An environment with no supervisor is
/// one that no longer exists, and safe mode is the only honest answer for
/// it, never the host.
pub fn aim(
    workspace_root: &Path,
    environment: EnvironmentId,
    supervisor: Option<&Supervisor>,
    bridge_command: &str,
) -> AgentAim {
    match supervisor {
        Some(supervisor) => AgentAim::for_checkout(
            workspace_root,
            environment,
            supervisor.checkout().path().to_path_buf(),
            supervisor.files(),
            bridge_command,
            supervisor.exec().is_container(),
        ),
        None => AgentAim::new(workspace_root, environment, bridge_command, false),
    }
}

/// Why an agent does not run in its environment's container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outside {
    /// This process is itself inside a container, where the agent already
    /// runs beside the files and there is no podman to reach.
    InsideContainer,
    /// The environment has no container up.
    NoExecTarget,
    /// The container has not yet answered whether it can host an agent.
    NotAnswered,
    /// The container answered that it cannot, and why.
    Refused(String),
    /// The environment's channel is not up, so the sockets an agent in the
    /// container would dial are served by nobody.
    NoChannel,
}

/// Whether the container must have answered that it can host an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hosting {
    /// A spawn: the container's answer is needed first.
    Asked,
    /// An attach to an agent its host already runs, which is the answer.
    Running,
}

/// Where an environment's agent process runs: inside its container, run
/// by the container's agent host, which outlives any IDE; or why not.
///
/// Read fresh at every call, since all of it moves under a caller: a
/// container coming up, its hosting probe coming back, its channel going.
pub fn relocation(
    supervisor: &Arc<Supervisor>,
    spec: &AgentSpec,
    hosting: Hosting,
) -> Result<Relocation, Outside> {
    if taste_acp::sandbox::inside_container() {
        return Err(Outside::InsideContainer);
    }
    if !supervisor.exec().has_exec_target() {
        return Err(Outside::NoExecTarget);
    }
    if hosting == Hosting::Asked {
        match supervisor.agent_hosting() {
            AgentHosting::Yes => {}
            AgentHosting::Unknown => return Err(Outside::NotAnswered),
            AgentHosting::No { reason } => return Err(Outside::Refused(reason)),
        }
    }
    // The addresses a relocated agent dials are the channel's, inside the
    // container, and they are only real while the channel is up.
    let paths = supervisor.channel_paths().ok_or(Outside::NoChannel)?;
    let auth = taste_acp::authproxy::proxies(spec).then(|| AuthForward {
        socket: paths.auth.clone(),
    });
    Ok(Relocation {
        container: supervisor.container_name(),
        // As whoever the container's commands run as, which is who the
        // channel's sockets belong to.
        user: supervisor.container_user(),
        // Which podman that container is on: the name alone is not an
        // address.
        podman: supervisor.substrate().target().clone(),
        mcp_socket: paths.mcp,
        auth,
        // The IDE's own node when the container runs it, the image's
        // otherwise (`taste_devcontainer::agentnode`).
        node_bin: supervisor.agent_node_bin().map(PathBuf::from),
        task_dir: supervisor.agent_task_dir().map(PathBuf::from),
        // The channel's `task` wrapper first: the agent's runs of a task
        // are shown in the Tasks section.
        task_wrapper: Some(paths.task_wrapper),
        // Run by the container's agent host, which outlives the IDE: the
        // agent works on through a dropped attachment, and a client that
        // comes back attaches to it.
        host: Some(HostAgent {
            link: supervisor.host_link(),
            name: taste_core::agent_host::CHAT_AGENT.into(),
        }),
    })
}
