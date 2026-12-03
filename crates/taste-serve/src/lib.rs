//! What a workspace serves its environments, with no window: the auth
//! proxy's start, the environment registry, the MCP server every
//! environment's agent reaches, the index it answers meaning from, and what
//! rides down the environment channels ([`channel`]).
//!
//! Until phase 4 of docs/spikes/agent-continuity.md this was assembled in
//! `taste-app`'s window and `open_workspace`, beside the panes. None of it
//! needs GTK, and the headless keeper that serves a workspace's agents
//! while no IDE is open (phase 5) must run the same code rather than a
//! second assembly that drifts, so it lives here and the window calls it.
//! What is the window's own — the git fetcher that uses the user's keys
//! and may ask them for a touch, every pane — stays in `taste-app` and is
//! handed to the server afterwards.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use taste_core::Workspace;
use taste_devcontainer::EnvironmentRegistry;
use taste_flatpak::Packager;
use taste_mcp::McpServer;

pub mod aim;
pub mod channel;
pub mod keep;
pub mod keeper;
pub mod permission;
pub mod queue;

/// Start the workspace's auth proxy, once per process, on `runtime`, for
/// the project at `root`: before anything can ask about it, since almost
/// every reader of it is a pure read (`taste_acp::authproxy::start`). Its
/// placeholders are kept in the project's state, so one issued by an IDE
/// is honoured by the next and by the keeper
/// (`taste_authproxy::placeholders`). Whether a proxy is serving.
pub fn start_auth_proxy(runtime: &tokio::runtime::Handle, root: &Path) -> bool {
    taste_acp::authproxy::start(runtime, root).is_some()
}

/// A workspace's services, assembled.
pub struct Core {
    pub workspace: Workspace,
    /// The workspace's environments; the primary is the one a window's
    /// panes are aimed at, which is a fact about the window.
    pub environments: Arc<EnvironmentRegistry>,
    /// Flatpak packaging, which agents read the status of.
    pub packager: Arc<Packager>,
    /// One MCP socket per environment, all served by this one server.
    pub server: Arc<McpServer>,
    /// Search by meaning, which the server answers `ide_semantic_search`
    /// from.
    pub semantic: Arc<taste_semantic::Semantic>,
}

impl Core {
    /// Assemble the services of the workspace at `root`, on `runtime`.
    /// `keep_logs` keeps the environments' logs on disk, where questions
    /// asked after the process has gone can be answered — for the process
    /// that supervises the workspace, and never a probe, which leaves no
    /// footprint.
    ///
    /// The registry starts on the local host and learns its real substrate
    /// in `reconcile`, on the runtime: environments are lazy, so nothing
    /// is resolved here, and nothing here blocks the caller's thread.
    pub fn assemble(
        root: PathBuf,
        workspace: Workspace,
        runtime: &tokio::runtime::Handle,
        keep_logs: bool,
    ) -> Self {
        Self::assemble_as(root, workspace, runtime, keep_logs, true)
    }

    /// [`Self::assemble`] for the keeper (`keeper`): its logs kept, and
    /// nothing a window's absence does not need. No MCP socket is bound on
    /// this host — an agent outside a container has an IDE's or none, and
    /// a keeper's socket left live would be taken by the returning window
    /// for its own (`McpServer::serve`) and go with the keeper — and no
    /// index is built: the keeper's agents reach it through their
    /// channels, and a search by meaning waits for a window.
    pub fn assemble_headless(
        root: PathBuf,
        workspace: Workspace,
        runtime: &tokio::runtime::Handle,
    ) -> Self {
        Self::assemble_as(root, workspace, runtime, true, false)
    }

    fn assemble_as(
        root: PathBuf,
        workspace: Workspace,
        runtime: &tokio::runtime::Handle,
        keep_logs: bool,
        windowed: bool,
    ) -> Self {
        let environments = EnvironmentRegistry::new(
            root.clone(),
            workspace.events.clone(),
            workspace.exec.clone(),
        );
        // Private repositories nothing needs any more — their folder gone,
        // or given a .git of its own (taste_git::private) — are swept once
        // per launch, off the caller's thread.
        runtime.spawn_blocking(|| {
            for dir in taste_git::private::sweep() {
                tracing::info!("removed the unused private repository {}", dir.display());
            }
        });
        if keep_logs {
            environments.keep_logs_on_disk();
        }
        // Flatpak packaging: build/install/launch is a first-class, USER-
        // triggered task (agents get read-only status/logs over MCP).
        let packager = Packager::new(root.clone(), workspace.events.clone());
        // One MCP socket per environment, all served by this one server:
        // the socket an agent connects on is the environment it is in.
        // Binding follows the registry, so environments restored from
        // their clones get sockets as they are picked back up, and
        // destroyed ones lose theirs.
        let server = McpServer::new(environments.clone(), packager.clone(), workspace.clone());
        if windowed {
            runtime.spawn(server.clone().serve_all());
        }
        // Search by meaning (`taste-semantic`), for the agents' one
        // question grep cannot answer: the index of the primary checkout,
        // built in the background and kept current, fetching the pinned
        // model first if this machine has never had it.
        let semantic = taste_semantic::Semantic::new(&root);
        if windowed {
            server.set_semantic(semantic.clone());
        }
        Self {
            workspace,
            environments,
            packager,
            server,
            semantic,
        }
    }

    /// Serve the environment channels: the same server, plus the auth
    /// proxy and the task board, on the other route in. An agent relocated
    /// into a devcontainer cannot dial a socket this process bound — a
    /// confined container is refused `connectto` on an unconfined
    /// listener's socket, on every SELinux-enforcing host — so the
    /// endpoints live inside the container and their traffic comes out
    /// over `podman exec` stdio. The supervisor opens those channels; this
    /// is what it serves down them. Told to the registry rather than to
    /// each supervisor, so an environment made later inherits it.
    pub fn serve_channels(&self) {
        self.environments
            .set_channel_services(channel::IdeChannelServices::new(
                self.server.clone(),
                self.workspace.tasks.clone(),
            ));
    }
}
