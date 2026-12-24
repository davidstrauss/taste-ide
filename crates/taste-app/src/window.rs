//! The one window arrangement: files left, editor center, console bottom,
//! AI chat right. Resizable and collapsible; never rearrangeable.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use taste_core::event::FlatpakStateEvent;
use taste_core::{Event, Workspace};
use taste_devcontainer::EnvironmentRegistry;

use crate::chats::Chats;
use crate::console::Console;
use crate::devcontainer_ui::DevcontainerBanner;
use crate::editor::{Editor, GraftedTab};
use crate::filetree::FileTree;
use crate::portview::PortFacts;
use crate::runtime::runtime;
use crate::tabfamily::Family;

/// A 64x44 PNG for the composer's image chip in the posed frames: sky, two
/// hills, a sun. Small enough to sit in the source, and shaped enough that
/// the 18px stamp reads as a picture rather than as a coloured square.
const PROBE_IMAGE: &str = concat!(
    "iVBORw0KGgoAAAANSUhEUgAAAEAAAAAsCAIAAABaPSmoAAABNklEQVR42u2XOw7CMAyG",
    "6S+OwcDAAZkYEEx04jQcgQMwM3VgyMDAIRgqRVXbOI/WTiwlE6hO9X1+hNCcH++N5oWN",
    "8lUFcq9tgUzX/X349fY5EcFNUUM8Qg/RgAp64ilU0BMx9RSSSr8rslagClSBAhb9W0tH",
    "1goIFmE2pqAK0A6upytc5kzX7g4XrbdR07X9h3UdhGbA0qsc4hF9Lpk1hziLA/Q2T7oA",
    "Qb9E7PU8Sgh4EdMcevoEB3B0TqzDkDvWAdn7fkoc5cB1lQi0dbGGO4Av/d4taVObIsDR",
    "PF76QD2w0rv2BsKFhIE799M3RHWONxildU7sFgjQ21clTy2xUegfmenahWeOaztkmudr",
    "fkztBy30Lgcoop91gC56qoUU0Q+LwHUKcefeOoAj/QKdYx2glN46/AHNP77f5C9sXwAA",
    "AABJRU5ErkJggg==",
);

/// The file-tree flank's width when a window opens, in pixels. Above the
/// flank's minimum, so it is what the user gets rather than a clamp. It was
/// 335, the width the frames in docs/screenshots were taken at, until the
/// header's sync counts became four (⇊ ↓ ↑ ⇈, 2026-10-19) and a branch name
/// like `datum-call` no longer fitted beside them at it.
const FLANK_OPENING_WIDTH: i32 = 350;

/// The chat's opening width. The paned between the center and the chat
/// keeps the chat at this width as the window grows (resize goes to the
/// center), and it is set from the paned's REAL width once there is one —
/// a fixed start-child position would hand a wide display's surplus to the
/// chat, and the chat is the one pane that must never force or take width:
/// its prose reflows, and we cope with it narrow. The number is the chat
/// column's own natural width, so the pane asks for what it opens at.
const CHAT_OPENING_WIDTH: i32 = crate::chat_column::NATURAL_WIDTH;

/// The window's own title, which the header bar does not show (its middle is
/// the search) but the desktop does: the overview, Alt+Tab, the dock's list
/// of windows. The project's folder by its name alone, so two windows of the
/// IDE say which project each is (David, 2026-10-13: "should show up as
/// taste-ide: amutable-presentations").
fn window_title(root: &Path) -> String {
    match root.file_name() {
        Some(name) => format!("taste-ide: {}", name.to_string_lossy()),
        None => "taste-ide".to_string(),
    }
}

/// How long a close goes before its page takes over the window: one with
/// nothing to do is done sooner, and never shows it.
const CLOSE_PAGE_AFTER: std::time::Duration = std::time::Duration::from_millis(400);

/// What the closing page says of the VMs a close leaves running: their
/// work goes on, and they stop by themselves
/// (`taste_devcontainer::provision::GUEST_IDLE_OFF_SCRIPT`).
fn vms_left_words() -> String {
    use taste_devcontainer::provision::{DETACHED_CEILING, DETACHED_QUIET_OFF};
    format!(
        "What is running in them carries on; they stop once it has been quiet for {} minutes, \
         or {} hours from now",
        DETACHED_QUIET_OFF.as_secs() / 60,
        DETACHED_CEILING.as_secs() / 3600
    )
}

/// The longest a close waits for one environment to bring its work here
/// (`EnvironmentRegistry::bring_home_for_close`); they go at once, so this
/// is the most the step holds the close.
const ENVIRONMENTS_CLOSE_BOUND: std::time::Duration = std::time::Duration::from_secs(20);

/// The longest a close waits for a move under way to finish.
const MOVE_WAIT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

pub fn build_window(app: &adw::Application, root: PathBuf) -> adw::ApplicationWindow {
    // A TASTE_PROBE_CHECK instance is scaffolding, not a session: it must
    // observe (render, measure, quit) without leaving a footprint. One of
    // these once saved its empty state over a real window's on the same
    // workspace — and worse, session/load'ed the user's LIVE conversation
    // from a throwaway process.
    let probe_mode = std::env::var("TASTE_PROBE_CHECK").is_ok();
    let workspace = Workspace::open(root.clone());
    // The folder is what the panes read until Personal's checkout is in
    // its VM, and every git the panes run on it until then runs confined
    // (`worktree::hold_folder`), released when the checkout moves. A probe
    // opens a folder on this host on purpose and keeps its git, but for
    // `TASTE_PROBE_AWAITING`, which poses the wait.
    if !probe_mode || std::env::var_os("TASTE_PROBE_AWAITING").is_some() {
        taste_devcontainer::worktree::hold_folder(workspace.root());
    }

    // --- one folder, one supervisor --------------------------------------
    // N windows on N folders is the design (main.rs, NON_UNIQUE) and every
    // derived name is keyed by the folder, so they never meet. N windows on
    // ONE folder is the case keying cannot answer: the key IS the folder, so
    // both windows compute the same container names, the same volumes, the
    // same fleet socket, the same build staging directory. Two supervisors
    // then fight — one window's reload force-removes the container the other
    // is streaming, one window's staging wipe lands mid-build in the other.
    //
    // No arbitration makes two supervisors correct, so the first window to
    // open a folder supervises it and a second one edits. Everything with no
    // shared mutable state behind it — files, git, search, the editor — works
    // exactly as it always does, which is most of the IDE.
    //
    // A probe instance is scaffolding and claims nothing: taking the lock
    // would make a screenshot run demote the user's real window.
    let supervision = if probe_mode {
        None
    } else {
        Some(taste_core::instance::claim(&root))
    };
    let supervising = supervision.as_ref().is_none_or(|s| s.is_granted());

    // --- background services -------------------------------------------
    // This workspace's environments. The registry owns them all; the
    // primary — the main checkout — is the one the window's panes are aimed
    // at, which is a fact about the UI, not a privilege of that
    // environment. Aiming them elsewhere is phase 5's watching.
    //
    // The registry starts on the local host and learns its real substrate
    // in `reconcile`, on the runtime. Resolving here would mean booting a
    // VM on the GTK thread — up to twenty seconds of frozen window — and
    // there is nothing to resolve it *for* yet: environments are lazy, so
    // no container exists to be in the wrong place.
    // The window-free core (`taste_serve::Core`): the registry, the
    // private repositories' sweep, the logs on disk for the window that
    // supervises (never a probe's, which leaves no footprint), packaging,
    // the one MCP server every environment's socket is served by, and the
    // index it answers meaning from — the same code the headless keeper
    // runs.
    let core = taste_serve::Core::assemble(
        root.clone(),
        workspace.clone(),
        runtime().handle(),
        supervising && !probe_mode,
    );
    let environments = core.environments.clone();
    environments.set_keeper_door(std::sync::Arc::new(taste_serve::keeper::Door));
    let supervisor = environments.primary();
    let primary_env = supervisor.id().clone();
    let server = core.server.clone();
    let semantic = core.semantic.clone();

    // ...and the same server, plus the auth proxy, on the other route in:
    // the environment channels. An agent relocated into a devcontainer
    // cannot dial either socket the IDE bound — a confined container is
    // refused `connectto` on an unconfined listener's socket, on every
    // SELinux-enforcing host — so the endpoints live inside the container
    // and their traffic comes out over `podman exec` stdio. The supervisor
    // opens those channels; this is what it serves down them.
    //
    // Told to the registry rather than to each supervisor, so an
    // environment a chat creates for itself later inherits it.
    // Kept before the server is handed to the channel services: the chat
    // strip tells it which environment's socket serves the orchestration
    // tools, and the server is the only thing that can act on that.
    // What a fetch brought, given to every checkout: Personal's as its
    // remote-tracking refs, each other environment's as `upstream/*` with
    // Personal's branches (`EnvironmentRegistry::share_personal`). The file
    // tree's Fetch and Pull, its background fetch when it moved something,
    // its Push, and an agent's `git_fetch` all end here.
    let share_fetched: std::sync::Arc<dyn Fn() -> Result<(), String> + Send + Sync> = {
        let (primary, registry) = (supervisor.clone(), environments.clone());
        std::sync::Arc::new(move || {
            // Only Personal's own refs are what the caller waits on: a
            // Pull's move reads them. The other environments are given
            // theirs after, off this thread, and one whose VM is down or
            // slow to answer fails or holds up nothing but its own share
            // (review, 2026-10-20: a stopped environment failed every Pull
            // of Personal).
            let shared = primary
                .share_remotes_blocking()
                .map_err(|e| format!("{e:#}"));
            let registry = registry.clone();
            std::thread::spawn(move || {
                if let Err(e) = registry.share_personal(None) {
                    tracing::warn!("sharing the fetched refs with the environments: {e:#}");
                }
            });
            shared
        })
    };
    server.set_git_fetcher(crate::agent_fetch::fetcher(
        workspace.root().to_path_buf(),
        share_fetched.clone(),
        workspace.events.clone(),
    ));
    core.serve_channels();

    // Agents reach the MCP server through our own binary's bridge mode.
    // The socket half is per environment, so the command is composed at
    // spawn time from the chat's binding (`taste_acp::AgentAim`).
    let bridge_command = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "taste-ide".into());

    // --- panes -----------------------------------------------------------
    let editor = Editor::new(workspace.clone());
    let filetree = FileTree::new(workspace.clone());
    // What the primary's checkout in the VM does after a ref moves, and
    // how it is given the peer's remote-tracking refs before a rebase:
    // the supervisor's peer sync and remotes share, both blocking, both
    // run on the worktree's blocking thread.
    {
        let sync = supervisor.clone();
        let noter = supervisor.clone();
        let share = share_fetched.clone();
        filetree.set_peer_hooks(
            std::sync::Arc::new(move || {
                // The snapshot, so the ref that restores the working copy
                // is of the copy as it stands after the commit, and the
                // sync, whether or not the snapshot wrote, since a commit
                // that left the tree clean still moves the branch: one
                // pass for both.
                if let Err(e) = sync.snapshot_and_sync_blocking() {
                    tracing::warn!("syncing the folder with the checkout in the VM: {e:#}");
                }
            }),
            share,
            std::sync::Arc::new(move |note| noter.note_for_agent(note)),
        );
    }
    {
        let editor = editor.clone();
        filetree.set_on_open(move |path, line| editor.open_at(&path, line));
    }
    {
        // A file or folder moved in the tree takes its tabs with it, and
        // a move waits for the unsaved edits to what it moves.
        let editor_moved = editor.clone();
        filetree.set_on_moved(move |from, to| editor_moved.follow_move(&from, &to));
        let editor = editor.clone();
        filetree.set_unsaved_under(move |path| editor.unsaved_under(path));
    }
    {
        // A checkout out of reach while its environment is being brought
        // up says so, rather than that its VM stopped answering.
        let environments = environments.clone();
        filetree.set_coming_up(move |env| {
            use taste_devcontainer::SupervisorState as S;
            match environments.get(env)?.state() {
                S::Preparing { what } if what.starts_with("moving") => {
                    Some("Moving to a new VM — files return once it is placed".to_string())
                }
                S::Preparing { .. } | S::Building | S::Starting => {
                    Some("Its VM is starting — files return once it answers".to_string())
                }
                _ => None,
            }
        });
    }
    {
        // Changed-list rows open as diffs: the tab lands on its Changes face.
        let editor = editor.clone();
        filetree.set_on_open_diff(move |path| editor.open_changes(&path));
    }
    {
        // ...and a REVIEW row opens the branch's two sides instead. Not the
        // same call with a different base: there is no file on disk behind
        // a branch's version of a file, and the working tree has no part in
        // it.
        let editor = editor.clone();
        filetree.set_on_open_review_diff(move |rel, branch, target| {
            editor.open_review_diff(&rel, &branch, &target)
        });
    }
    {
        // The review's tabs are the review's: leaving it takes them.
        let editor = editor.clone();
        filetree.set_on_review_ended(move || editor.close_review_tabs());
    }
    {
        // An author the user just gave the project reaches the running
        // environments' checkouts now, not at their next start.
        let environments = environments.clone();
        filetree.set_on_author_set(move || {
            for supervisor in environments.list() {
                crate::runtime::runtime().spawn(async move {
                    supervisor.carry_project_author().await;
                });
            }
        });
    }
    // What the window knows about each forwarded port (the tick's connect
    // probe, a tab's deeper look), keyed by environment and port. The tree's
    // rows and the port tabs both read it; only the probes write it.
    let port_facts: Rc<RefCell<HashMap<(taste_core::environment::EnvironmentId, u16), PortFacts>>> =
        Rc::new(RefCell::new(HashMap::new()));
    // Where the IDE-log follower has read to (`app_log::since`). Shared by
    // the open (which seeds from it) and the tick (which appends from it),
    // so a line is never shown twice.
    let ide_log_cursor: Rc<std::cell::Cell<u64>> = Rc::new(std::cell::Cell::new(0));
    // Where the Git-log follower has read to (`git_log::since`), kept as
    // the IDE log's is.
    let git_log_cursor: Rc<std::cell::Cell<u64>> = Rc::new(std::cell::Cell::new(0));
    // How much each log has been saying: the Logs rows' sparklines.
    let log_activity: Rc<crate::logview::LogActivity> =
        Rc::new(crate::logview::LogActivity::default());
    // Opening a log as a tab, seeded with what the log holds. Shared,
    // because two things ask for it: a Logs row in the tree, and
    // `Event::ShowDevcontainerLog` — the safe-mode banner's "View Log" and
    // anything else that wants a build watched while it runs. There is one
    // place a log is shown, and this is the way to it.
    let open_log: Rc<dyn Fn(taste_core::environment::EnvironmentId, crate::logview::LogKind)> = {
        let editor = editor.clone();
        let environments = environments.clone();
        let ide_log_cursor = ide_log_cursor.clone();
        let git_log_cursor = git_log_cursor.clone();
        Rc::new(move |env, kind| {
            // The log already on screen: a click steps through its hits.
            if editor.focused() == crate::editor::Focused::Log(env.clone(), kind)
                && editor.step_results()
            {
                return;
            }
            let seed = match kind {
                crate::logview::LogKind::Environment => environments
                    .get(&env)
                    .map(|supervisor| supervisor.logs_tail(5000))
                    .unwrap_or_default(),
                crate::logview::LogKind::Container => environments
                    .get(&env)
                    .map(|supervisor| supervisor.container_logs_tail(5000))
                    .unwrap_or_default(),
                crate::logview::LogKind::Vm => match environments.vm_log_domain_for(&env) {
                    Some(domain) => environments.vm_log_tail(&domain, 5000),
                    None => vec![format!(
                        "{env} is not in a VM yet; the story starts when it is placed in one."
                    )],
                },
                crate::logview::LogKind::Git => {
                    let (cursor, lines) = taste_core::git_log::since(0);
                    git_log_cursor.set(cursor);
                    lines
                }
                crate::logview::LogKind::Ide => {
                    let (cursor, lines) = taste_core::app_log::since(0);
                    ide_log_cursor.set(cursor);
                    lines
                }
            };
            editor.open_log(&env, kind, seed);
        })
    };
    {
        let open_log = open_log.clone();
        filetree.set_on_open_log(move |env, kind| open_log(env, kind));
    }
    {
        // A Ports row opens the port as a tab, and takes the deeper look.
        let editor = editor.clone();
        let environments = environments.clone();
        let port_facts = port_facts.clone();
        filetree.set_on_open_port(move |env, port| {
            let specs = environments
                .get(&env)
                .map(|supervisor| supervisor.ports())
                .unwrap_or_default();
            let forwarded = specs.iter().map(|p| p.host).collect();
            let spec = specs.into_iter().find(|p| p.port == port).unwrap_or(
                taste_devcontainer::config::PortSpec {
                    port,
                    host: port,
                    service: None,
                    label: None,
                    protocol: None,
                },
            );
            let facts = port_facts
                .borrow()
                .get(&(env.clone(), port))
                .cloned()
                .unwrap_or_default();
            editor.open_port(&env, spec.clone(), forwarded, facts);
            probe_port(&editor, &environments, &port_facts, env, spec);
        });
    }
    // Tasks (taskfile.dev, tasks.rs): listed for the environment the panes
    // are aimed at, opened as a log tab, run in that environment's
    // container.
    let task_runs = workspace.tasks.clone();
    // The notebooks' kernel is each environment's `jupyter:kernel` task: how
    // to list an environment's tasks for it, and the board that runs them.
    {
        let environments = environments.clone();
        crate::kernels::kernels().set_hooks(crate::kernels::Hooks {
            lister: Rc::new(move |env| {
                let supervisor = environments.get(env)?;
                Some((
                    supervisor.exec().clone(),
                    supervisor.files(),
                    supervisor.checkout().path().to_path_buf(),
                ))
            }),
            board: task_runs.clone(),
        });
    }
    // One listing at a time: a call while one is out is folded into a
    // single listing after it. Every tree change asks, and each listing is
    // a `podman exec` into the environment, so a Composer install that
    // changed the tree four times a second had 235 of them waiting on a
    // VM short of memory (2026-10-24).
    let refresh_tasks: Rc<dyn Fn()> = {
        let filetree = filetree.clone();
        let environments = environments.clone();
        let task_runs = task_runs.clone();
        let listing_out = Rc::new(Cell::new(false));
        let asked_again = Rc::new(Cell::new(false));
        Rc::new(move || {
            if listing_out.get() {
                asked_again.set(true);
                return;
            }
            listing_out.set(true);
            let filetree = filetree.clone();
            let environments = environments.clone();
            let task_runs = task_runs.clone();
            let listing_out = listing_out.clone();
            let asked_again = asked_again.clone();
            glib::spawn_future_local(async move {
                loop {
                    asked_again.set(false);
                    list_tasks_once(&filetree, &environments, &task_runs).await;
                    if !asked_again.get() {
                        break;
                    }
                }
                listing_out.set(false);
            });
        })
    };
    {
        // A row opens the task's output — what its last run said, and
        // what it goes on saying.
        let editor = editor.clone();
        let task_runs = task_runs.clone();
        filetree.set_on_open_task(move |env, name| {
            // The output already on screen: a click steps through its hits,
            // as a log's does.
            if editor.focused() == crate::editor::Focused::Task(env.clone(), name.clone())
                && editor.step_results()
            {
                return;
            }
            let label = task_runs.adhoc_description(&env, &name);
            editor.open_task(&env, &name, label.as_deref(), task_runs.lines(&env, &name));
            editor.set_task_failed(
                &env,
                &name,
                task_runs.state(&env, &name) == crate::tasks::RunState::Failed,
            );
        });
    }
    {
        // A row's button runs the task in the environment, its output in
        // front; while it runs, the same button stops it.
        let editor = editor.clone();
        let environments = environments.clone();
        let task_runs = task_runs.clone();
        let events = workspace.events.clone();
        filetree.set_on_run_task(move |env, name, vars| {
            if task_runs.state(&env, &name) == crate::tasks::RunState::Running {
                task_runs.stop(&env, &name);
                return;
            }
            let Some(supervisor) = environments.get(&env) else {
                return;
            };
            // Its output in front; the lines and the row's light come back
            // on the bus (`Event::TaskOutput`, `Event::TaskState`), the
            // same way an agent's run of it does.
            editor.open_task(&env, &name, None, Vec::new());
            let _in = runtime().enter();
            // Through the environment's `task` wrapper while its channel is
            // up, so the run outlives this window (`TaskBoard::start`).
            let wrapper = supervisor
                .channel_paths()
                .map(|paths| paths.task_wrapper.join("task"));
            let workdir = supervisor.exec().container_workdir();
            let vars: Vec<(String, String)> = vars
                .into_iter()
                .map(|(var, value)| {
                    let value = match &workdir {
                        Some(workdir) if taste_core::tasks::is_path_var(&var) => {
                            container_path(workdir, &value)
                        }
                        _ => value,
                    };
                    (var, value)
                })
                .collect();
            if let Err(why) = task_runs.start_with(
                &env,
                &name,
                &vars,
                supervisor.exec(),
                false,
                wrapper.as_deref(),
            ) {
                events.publish(Event::Toast(format!("{name} was not run: {why}")));
            }
        });
    }
    {
        // An ad hoc row's Remove: off the board, its tab closed, and its
        // journal in the container removed, so the next window is not
        // told of it again (the wrapper's `--taste-forget`).
        let editor = editor.clone();
        let environments = environments.clone();
        let task_runs = task_runs.clone();
        filetree.set_on_forget_task(move |env, name| {
            if !task_runs.forget(&env, &name) {
                return;
            }
            editor.close_task(&env, &name);
            let Some(supervisor) = environments.get(&env) else {
                return;
            };
            let Some(paths) = supervisor.channel_paths() else {
                return;
            };
            let wrapper = paths.task_wrapper.join("task").display().to_string();
            let spec = supervisor
                .exec()
                .resolve(&wrapper, &["--taste-forget", &name], false);
            runtime().spawn_blocking(move || {
                let _ = std::process::Command::new(&spec.program)
                    .args(&spec.args)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            });
        });
    }
    // A connection to a forwarded port starts the service the project's
    // config links to it, when nothing serves the port yet
    // (`taste_devcontainer::activation`, `activate_service`).
    {
        let environments = environments.clone();
        let task_runs = task_runs.clone();
        let events = workspace.events.clone();
        taste_devcontainer::activation::set(std::sync::Arc::new(move |env, port| {
            Box::pin(activate_service(
                environments.clone(),
                task_runs.clone(),
                events.clone(),
                env,
                port,
            ))
        }));
    }
    // Listed again when the panes are aimed elsewhere: a two-second look
    // at where they point, since nothing announces it to this pane.
    {
        let filetree = filetree.clone();
        let refresh_tasks = refresh_tasks.clone();
        let aimed = std::cell::RefCell::new(None::<taste_core::environment::EnvironmentId>);
        glib::timeout_add_local(std::time::Duration::from_secs(2), move || {
            let now = filetree.aimed_environment();
            if aimed.borrow().as_ref() != Some(&now) {
                *aimed.borrow_mut() = Some(now);
                if !probe_mode {
                    refresh_tasks();
                }
            }
            glib::ControlFlow::Continue
        });
    }
    let console = Console::new(workspace.clone(), environments.clone());
    // One chat per environment, and the pane shows the selected
    // environment's (see chats.rs). There is no tab strip: choosing a
    // conversation IS choosing an environment, and that choice belongs to
    // the panel under the file tree.
    // Where the proxy says what it is doing about a sleeping custom
    // server (`taste_authproxy::wake`): into the chat whose turn it is,
    // or a toast when it is nobody's turn — the settings form's test says
    // its own piece in its verdict.
    if let Some(handle) = taste_acp::authproxy::handle() {
        let events = workspace.events.clone();
        handle.set_notice(std::sync::Arc::new(
            move |env: Option<&str>, key: Option<&str>, text: String| match env
                .and_then(|env| taste_core::environment::EnvironmentId::parse(env).ok())
            {
                Some(env) => events.publish(Event::ChatNotice {
                    env,
                    key: key.map(str::to_string),
                    text,
                }),
                None => events.publish(Event::Toast(text)),
            },
        ));
        // ...and where it says the account's top tier changed, which is
        // every Claude Code pane's business: the picker row is composed
        // at spawn, so a pane spawned before the listing could be read
        // respawns to take it (chats.rs).
        let events = workspace.events.clone();
        taste_acp::authproxy::set_models_listener(move |top_tier| {
            events.publish(Event::ModelsRefreshed { top_tier });
        });
    }
    let chats = Chats::new(workspace.clone(), environments.clone(), bridge_command);
    {
        // The flank follows the strip: the tab in front is the row
        // selected, when one corresponds.
        let filetree = Rc::downgrade(&filetree);
        let chats = Rc::downgrade(&chats);
        editor.set_on_focus_changed(move |focused| {
            // ...and so does the transcript, for a step's document.
            if let Some(chats) = chats.upgrade() {
                chats.highlight_document(&focused);
            }
            if let Some(filetree) = filetree.upgrade() {
                filetree.select_for_editor(focused);
            }
        });
    }
    {
        // The ✨ button by the commit entry: staged diff → chat agent →
        // suggested message (the exchange stays visible in the transcript).
        let chats = chats.clone();
        filetree.set_commit_suggester(move |prompt, on_done| {
            // No agent in this environment yet: the ✨ button is asking a
            // conversation that does not exist. Saying so beats a button
            // that silently does nothing.
            match chats.selected() {
                Some(pane) => pane.request_text(prompt, on_done),
                None => on_done(String::new()),
            }
        });
    }
    {
        // The fleet's "bound chat" column: the strip is the authority on
        // which chat works where, and the console asks it at render time
        // rather than keeping a copy that could disagree.
        let chats = chats.clone();
        console.set_chat_lookup(move |env| chats.binding_for(env));
    }
    // The editor tells whose file a tab holds by asking the registry, which
    // is what makes a file from another environment open read-only and
    // badged — and what bounds an agent's mediated write by ITS checkout
    // rather than by the window's.
    editor.set_environments(environments.clone());

    // --- watching: one place decides where the panes are aimed ------------
    // ENVIRONMENTS.md → "Watching an environment". Three surfaces can ask
    // (a fleet row, a chat's environment row, the tree's way back), and all
    // three come through here, because the transition is four things at
    // once: the tree's target, the editor's notion of whose files these
    // are, the watcher that makes the agent's edits show up, and the fleet
    // row that must not claim to be showing something else. Watching is UI
    // state and is deliberately never persisted — a fresh IDE opens on the
    // user's own checkout.
    let watch_slot = std::rc::Rc::new(std::cell::RefCell::new(
        taste_core::watcher::WatchSlot::new(workspace.events.clone()),
    ));
    // What aiming the panes does to the startup page, set once the pages
    // exist (below): the environment aimed at shows its own start.
    #[allow(clippy::type_complexity)]
    let startup_follow: Rc<
        RefCell<Option<Rc<dyn Fn(&taste_core::environment::EnvironmentId)>>>,
    > = Rc::new(RefCell::new(None));
    // An environment the user chose while it was still being made: the
    // panes go there the moment it exists (`Event::EnvironmentCreated`),
    // unless the user has chosen somewhere else since. Until 2026-10-24 a
    // click on its row while it was being made did nothing at all.
    let aim_pending: Rc<RefCell<Option<taste_core::environment::EnvironmentId>>> =
        Rc::new(RefCell::new(None));
    // The editor's empty page, as the aimed environment stands: its play
    // while it is not running, "No Files Open" while it is.
    let dress_call: Rc<dyn Fn(&taste_core::environment::EnvironmentId)> = {
        let editor = editor.clone();
        let environments = environments.clone();
        let events = workspace.events.clone();
        Rc::new(move |env: &taste_core::environment::EnvironmentId| {
            let call = call_to_action(env, &environments, &events);
            editor.set_call_to_action(call);
        })
    };
    let aim_panes: std::rc::Rc<dyn Fn(Option<taste_core::environment::EnvironmentId>)> = {
        let dress_call = dress_call.clone();
        let startup_follow = startup_follow.clone();
        let aim_pending = aim_pending.clone();
        let filetree = filetree.clone();
        let editor = editor.clone();
        let console = console.clone();
        let chats = chats.clone();
        let environments = environments.clone();
        let watch_slot = watch_slot.clone();
        std::rc::Rc::new(move |env: Option<taste_core::environment::EnvironmentId>| {
            let env = env.unwrap_or_else(taste_core::environment::EnvironmentId::primary);
            let target = if env.is_primary() {
                None
            } else {
                match environments.get(&env) {
                    // Watching aims the file tree and the editor at the
                    // checkout wherever it is — a VM's, through that
                    // environment's own files service — and the refs views
                    // at its peer on this host. A checkout on this host
                    // also gets a watcher; one in a VM, its keeper's watch.
                    Some(supervisor) => Some(crate::filetree::Aim {
                        env: env.clone(),
                        checkout: supervisor.checkout(),
                        files: supervisor.files(),
                        peer: supervisor.peer().to_path_buf(),
                        exec: supervisor.exec().clone(),
                    }),
                    // An environment with no supervisor is one that does not
                    // exist. Refuse rather than quietly aiming at the
                    // primary: there is no fallback environment anywhere in
                    // this design, and a switch that silently landed
                    // somewhere else would move every pane — including which
                    // conversation is on screen — without saying so. Coming
                    // home when the environment being watched is DESTROYED is
                    // a different act, and `EnvironmentRemoved` asks for it
                    // by name.
                    //
                    // One still being made is not refused but deferred: its
                    // start comes forward now, as Start brings it forward,
                    // and the panes follow once it exists.
                    None => {
                        // Being made — or just asked for by Start, before
                        // the registry has a word for it.
                        let being_made = aim_pending.borrow().as_ref() == Some(&env)
                            || environments.creating().iter().any(|(made, _)| *made == env);
                        if being_made {
                            // There at once, as far as anything can be: its
                            // own tabs with its start in front, its chat's
                            // page, its row lit, and the files area saying
                            // what is coming. The rest follows when it
                            // exists (`Event::EnvironmentCreated`).
                            tracing::info!("panes: aimed at {env}, still being made");
                            *aim_pending.borrow_mut() = Some(env.clone());
                            watch_slot.borrow_mut().aim(None);
                            for supervisor in environments.list() {
                                supervisor.set_panes_watching(false);
                            }
                            filetree.aim_pending(env.clone());
                            editor.aim_at(&env);
                            console.note_watching(&env);
                            chats.show_being_made(&env);
                            dress_call(&env);
                            let follow = startup_follow.borrow().clone();
                            if let Some(follow) = follow {
                                follow(&env);
                            }
                        }
                        return;
                    }
                }
            };
            // Any aim that lands settles what was waiting: the user has
            // chosen where to be.
            aim_pending.borrow_mut().take();
            // Said, because a report of the panes moving on their own is
            // otherwise unanswerable from the log.
            tracing::info!("panes: aimed at {env}");
            // The clone gets a watcher WHILE it is watched and not a moment
            // longer: agent edits reload clean buffers, restyle the tree and
            // refresh git state, exactly as the user's own do — and going
            // back drops the watcher rather than accumulating one per
            // environment ever opened.
            watch_slot.borrow_mut().aim(
                target
                    .as_ref()
                    .and_then(|aim| aim.checkout.local_path().map(std::path::Path::to_path_buf)),
            );
            // One in a VM has the keeper's watch, which reaches the panes
            // while they are aimed at it, by the same rule.
            for supervisor in environments.list() {
                supervisor.set_panes_watching(*supervisor.id() == env);
            }
            filetree.aim_at(target);
            // Each environment owns its editor tabs: switching stows the
            // ones on screen and brings back the ones this environment had,
            // scroll positions and unsaved buffers exactly as they were.
            editor.aim_at(&env);
            editor.sync_git_state();
            console.note_watching(&env);
            // ...and its conversation. The chat pane is a pane like the
            // rest: it renders the selected environment's chat, or offers
            // to start one.
            chats.show(&env);
            // ...and its start, while it has one under way.
            let follow = startup_follow.borrow().clone();
            if let Some(follow) = follow {
                follow(&env);
            }
            // ...and, while it is not running, how to start it.
            dress_call(&env);
        })
    };
    {
        // A chat that changed something a panel row renders (a turn
        // starting, a permission request arriving in an environment nobody
        // is looking at) asks for the rows to be re-assembled.
        //
        // ...and, while the window is narrow enough that the chat is a
        // tab rather than a column, lights that tab when the
        // conversation is stopped on the user. Same fact, said the way a
        // tab strip says it; a no-op at full width, where the chat is on
        // screen and the question is already visible.
        let console = console.clone();
        let editor_for_tab = editor.clone();
        let chats_for_tab = chats.clone();
        chats.set_on_activity(move || {
            console.refresh_fleet();
            editor_for_tab.set_chat_attention(
                chats_for_tab
                    .selected()
                    .is_some_and(|pane| pane.awaits_user()),
            );
        });
    }
    {
        // A grafted tab the user tried to close belongs to the pane that
        // handed it over, and that pane answers for it: the console's
        // sections refuse, and a terminal's tab closing is
        // how that shell ends — the same answers it gives in its own strip
        // at full width, because it is the same function.
        let console = console.clone();
        editor.set_on_close_grafted(move |view, page| {
            if console.owns_page(page) {
                return console.close_request(view, page);
            }
            // The chat's three faces are panes, not documents: they arrived
            // with the rung and they leave with it.
            view.close_page_finish(page, false);
            glib::Propagation::Stop
        });
    }
    {
        // How full this conversation is, said in the grafted tab's
        // indicator while the toggle that wears the same dot is not on
        // screen. One fact, one traffic dot, two slots.
        let editor_for_usage = editor.clone();
        chats.set_on_usage_severity(move |badge, tooltip| {
            // Third of the chat family: [chat] [subagents] [usage]
            // [settings].
            editor_for_usage.set_grafted_badge(Family::Chat, 2, badge, tooltip);
        });
    }
    {
        // ...and the agent link's dot on the fourth, the Settings tab, from
        // the same conversation.
        let editor_for_link = editor.clone();
        chats.set_on_link_state(move |badge, tooltip| {
            editor_for_link.set_grafted_badge(Family::Chat, 3, badge, tooltip);
        });
    }
    {
        // ...and the busy mark of its subagents on the second.
        let editor_for_agents = editor.clone();
        chats.set_on_agents_badge(move |badge, tooltip| {
            editor_for_agents.set_grafted_badge(Family::Chat, 1, badge, tooltip);
        });
    }
    {
        // A subagent's "Show in Transcript" at the consolidated rung: the
        // conversation is a tab of the strip, brought to the front.
        let editor_for_transcript = editor.clone();
        chats.set_on_show_transcript(move || {
            editor_for_transcript.select_chat_tab();
        });
        // A subagent's line in the transcript, there: the Subagents tab,
        // the family's second, brought to the front.
        let editor_for_agents = editor.clone();
        chats.set_on_show_agents(move || {
            editor_for_agents.select_chat_tab_at(1);
        });
    }
    {
        // A step the transcript showed in brief, opened whole — a prompt,
        // a response, a command with its output, an edit — lands in the
        // editor's strip beside the files, in the chat's own environment's
        // tab set (chatdoc.rs).
        let editor_for_docs = editor.clone();
        chats.set_on_open_document(move |env, key, doc| {
            editor_for_docs.open_document(env, key, doc);
        });
    }
    {
        // Each environment has its own tab view, and a switch brings
        // another on screen. At the consolidated rung the console's pages
        // ride in it, and its terminals are added to whichever view is
        // holding them, so it is told before `note_watching` moves them.
        let console = console.clone();
        let editor_weak = std::rc::Rc::downgrade(&editor);
        editor.set_on_view_changed(move |view| {
            let Some(editor) = editor_weak.upgrade() else {
                return;
            };
            if editor.holds_family(Family::Console) {
                console.set_host(view);
            }
        });
    }
    {
        // The environment panel at the bottom of the file-tree pane: the
        // permanent context indicator, and the fourth surface that asks
        // for this transition. Returning home is the primary's own row —
        // `aim_panes` already reads the primary as "no environment".
        let aim_panes = aim_panes.clone();
        filetree.set_on_open_environment(move |env| aim_panes(Some(env)));
    }
    {
        // The editor asking to move the selection: it was told to open a
        // file that belongs to another environment (back/forward across a
        // stowed tab, or an agent pointing the user at its own work), and a
        // tab the user cannot see is not an open file.
        let aim_panes = aim_panes.clone();
        editor.set_on_open_environment(move |env| aim_panes(Some(env)));
    }
    // The title bar carries the search box (search.rs, docs/SEARCH.md):
    // one query for every surface, where a title used to sit. The window
    // still has its title for the shell; the workspace's name is the root
    // row of the tree, which is on screen.
    let search = crate::search::Search::new();
    {
        let events = workspace.events.clone();
        search.set_on_notice(move |text| events.publish(Event::Toast(text)));
    }
    // The index's keeper, now that the box exists to show its progress in.
    let semantic_keeper =
        crate::semantic::Keeper::start(semantic.clone(), workspace.clone(), Rc::downgrade(&search));
    if !probe_mode {
        // A game controller, if one is plugged in (controller.rs).
        crate::controller::start(workspace.events.clone());
    }
    // Every surface answers the one query; the panes tell the box which of
    // them focus is in, so Down from the box steps where the user was.
    filetree.attach_search(&search);
    editor.attach_search(&search);
    {
        // Results by meaning for the person at the box (David, 2026-09-07:
        // "I'd like to be able to use this for results for myself, too …
        // amend the current, literal hits with the ML/AI ones"). One
        // question to the index per settled query — a quarter second after
        // the last keystroke, since each costs an embedding — off the main
        // thread; the answer, if the query is still the one asked, goes to
        // the tree (files found by meaning, with ≈ badges) and the editor
        // (the file on screen's chunks, under "By meaning"). The toggle
        // beside the ghost, or an index that does not exist yet, means an
        // empty answer.
        let semantic = semantic.clone();
        let workspace_for_meaning = workspace.clone();
        let filetree = filetree.clone();
        let editor = editor.clone();
        let search_weak = Rc::downgrade(&search);
        let pending: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        let ask_meaning: Rc<dyn Fn(&crate::search::Query, u64)> =
            Rc::new(move |query, generation| {
                if let Some(timer) = pending.borrow_mut().take() {
                    timer.remove();
                }
                // The index is keyed by the checkout's path in its own
                // world, which moves once the primary is placed in the VM.
                let root = workspace_for_meaning.checkout_path();
                if query.is_empty() || !query.meaning || semantic.status(&root).is_none() {
                    filetree.set_meaning_hits(Vec::new());
                    editor.set_meaning_hits(Vec::new());
                    return;
                }
                let text = query.text.clone();
                let (semantic, root, filetree, editor, search_weak) = (
                    semantic.clone(),
                    root.clone(),
                    filetree.clone(),
                    editor.clone(),
                    search_weak.clone(),
                );
                let pending_for_timer = pending.clone();
                let timer = glib::timeout_add_local_once(
                    std::time::Duration::from_millis(250),
                    move || {
                        pending_for_timer.borrow_mut().take();
                        let (ask, ask_root, ask_text) =
                            (semantic.clone(), root.clone(), text.clone());
                        let handle = crate::runtime::runtime()
                            .spawn_blocking(move || ask.search(&ask_root, &ask_text, 40));
                        glib::spawn_future_local(async move {
                            let Ok(Ok(hits)) = handle.await else { return };
                            let Some(search) = search_weak.upgrade() else {
                                return;
                            };
                            if !search.is_current(generation) {
                                return;
                            }
                            let hits: Vec<crate::search::MeaningHit> = hits
                                .into_iter()
                                .filter(|hit| hit.score >= crate::search::MEANING_FLOOR)
                                .map(|hit| crate::search::MeaningHit {
                                    path: root.join(&hit.path),
                                    start_line: hit.start_line,
                                    end_line: hit.end_line,
                                    score: hit.score,
                                    text: hit
                                        .text
                                        .lines()
                                        .find(|line| !line.trim().is_empty())
                                        .unwrap_or("")
                                        .trim()
                                        .to_string(),
                                })
                                .collect();
                            filetree.set_meaning_hits(hits.clone());
                            editor.set_meaning_hits(hits);
                        });
                    },
                );
                *pending.borrow_mut() = Some(timer);
            });
        {
            let ask_meaning = ask_meaning.clone();
            search.subscribe("meaning", move |query, generation| {
                ask_meaning(query, generation)
            });
        }
        // A query typed while the index was still building had nothing to
        // ask; when the build lands, ask for what is on screen.
        let search_for_indexed = Rc::downgrade(&search);
        semantic_keeper.set_on_indexed(move || {
            let Some(search) = search_for_indexed.upgrade() else {
                return;
            };
            let query = search.query();
            if !query.is_empty() {
                ask_meaning(&query, search.generation());
            }
        });
    }
    {
        // A click on a file with hits that is already on screen steps to
        // the next hit rather than reopening it at the first.
        let editor = editor.clone();
        filetree.set_on_step_file(move |path| editor.step_in(&path));
    }
    {
        // A click on the environment row the panes already aim at, while
        // it has hits inside: step the conversation's listing, or the
        // console's when the conversation has none.
        let chats = chats.clone();
        let console = console.clone();
        filetree.set_on_step_hits(move |_env| {
            if !chats.step_results() {
                console.step_results();
            }
        });
    }
    // The console and the chat answer with listings of their own, and both
    // count hits per environment; the backlog row wants the sum, so the two
    // maps are merged here and handed down together with the scrollback
    // scan's progress.
    {
        let inner: Rc<RefCell<(HashMap<String, usize>, HashMap<String, usize>)>> =
            Rc::new(RefCell::new((HashMap::new(), HashMap::new())));
        let publish = {
            let inner = inner.clone();
            let filetree = Rc::downgrade(&filetree);
            Rc::new(move |done: usize, total: usize| {
                let Some(filetree) = filetree.upgrade() else {
                    return;
                };
                let inner = inner.borrow();
                let mut merged = inner.0.clone();
                for (env, count) in &inner.1 {
                    *merged.entry(env.clone()).or_default() += count;
                }
                filetree.set_inner_hits(merged, done, total);
            })
        };
        {
            let inner = inner.clone();
            let publish = publish.clone();
            chats.attach_search(&search, move |counts| {
                inner.borrow_mut().0 = counts;
                publish(0, 0);
            });
        }
        {
            let inner = inner.clone();
            console.attach_search(&search, move |counts, done, total| {
                inner.borrow_mut().1 = counts;
                publish(done, total);
            });
        }
    }
    for (panel, widget) in [
        (
            crate::search::Panel::Files,
            filetree.widget.clone().upcast::<gtk::Widget>(),
        ),
        (crate::search::Panel::Editor, editor.widget.clone().upcast()),
        (
            crate::search::Panel::Terminal,
            console.widget.clone().upcast(),
        ),
        (crate::search::Panel::Chat, chats.widget.clone().upcast()),
    ] {
        let focus = gtk::EventControllerFocus::new();
        let search_for_focus = search.clone();
        focus.connect_enter(move |_| search_for_focus.note_panel(panel));
        widget.add_controller(focus);
    }
    {
        // The backlog's environment actions all run the console's own, so
        // there is one way to stop a container, one to rebuild it, one
        // intervention that destroys a clone. The panel is where they are
        // reached from — the header for the selected row, the row's `⋮`
        // menu for the ones that only make sense pointed at one — and the
        // console is where they are done.
        let console_for_stop = console.clone();
        filetree.set_on_stop_environment(move |env| console_for_stop.stop_environment(env));
        let console_for_rebuild = console.clone();
        filetree
            .set_on_rebuild_environment(move |env| console_for_rebuild.rebuild_environment(env));
        let console_for_destroy = console.clone();
        filetree
            .set_on_destroy_environment(move |env| console_for_destroy.destroy_environment(env));
        let console_for_rename = console.clone();
        filetree.set_on_rename_environment(move |env| console_for_rename.rename_environment(env));
        let console_for_nuke = console.clone();
        filetree.set_on_nuke_environment(move |env| console_for_nuke.nuke_environment(env));
        let console_for_review = console.clone();
        filetree.set_on_open_review(move |env| console_for_review.open_review_for(&env));
        // Refresh: the whole off-thread pass, deep — branches, published
        // work, podman, and the directory walks the footprint needs.
        let console_for_refresh = console.clone();
        let environments_for_refresh = environments.clone();
        filetree.set_on_refresh_environments(move || {
            // A files service that stopped answering comes back here too:
            // Refresh is the one gesture that means "ask everything again".
            let environments = environments_for_refresh.clone();
            // A ladder that never resolved — a VM caught mid-shutdown by a
            // relaunch, the user's systemd slow to answer — is the other thing Refresh brings
            // back: the whole reconcile again, which is idempotent.
            if !environments.substrate().is_resolved() && !environments.substrate().is_pending() {
                let environments = environments.clone();
                crate::runtime::runtime().spawn(async move {
                    let report = environments.reconcile().await;
                    tracing::info!(
                        "reconciled again on refresh; restored {}",
                        report.restored.len()
                    );
                });
            }
            crate::runtime::runtime().spawn_blocking(move || {
                if let Err(e) = environments.revive_keepers() {
                    tracing::warn!("reconnecting the files services: {e:#}");
                }
            });
            console_for_refresh.refresh_environment_data(true)
        });
        // The guest image's indicator freshens from the disk — the part
        // file's size — off the main thread, on its own timer while it is
        // up and on Refresh.
        let backlog_for_freshen = filetree.backlog().clone();
        filetree.backlog().set_on_freshen_guest_image(move || {
            let backlog = backlog_for_freshen.clone();
            glib::spawn_future_local(async move {
                let status = runtime()
                    .spawn_blocking(|| {
                        taste_devcontainer::guest::image().map(|image| image.status())
                    })
                    .await;
                if let Ok(Ok(status)) = status {
                    backlog.set_guest_image(&status);
                }
            });
        });
    }
    {
        // The window has ONE intervention slot — the bottom panel in the
        // file tree's column — and the console's flows use it: rename, and
        // the destroy confirmation that enumerates first.
        // Never a modal (ARCHITECTURE.md → the intervention convention).
        let tree_for_open = filetree.clone();
        let tree_for_close = filetree.clone();
        console.set_intervention_host(
            move |title| tree_for_open.open_named_intervention(title),
            move || tree_for_close.dismiss_named_intervention(),
        );
    }
    {
        // Merge lives on the review tab, beside the diff it is about: the
        // console computes the mergedness and does the merging, the editor
        // draws it and asks.
        let editor_for_review = editor.clone();
        console.set_on_review_facts(move |facts| editor_for_review.set_review_facts(facts));
        let console_for_judgment = console.clone();
        editor.set_on_review_judgment(move |branch, action| {
            console_for_judgment.rule_on_review(&branch, action)
        });
    }
    // The one box everything is written in (compose.rs).
    let compose = crate::compose::Compose::new(&workspace);
    {
        // New environment, on the Environments header: a fresh `e-` id and
        // the name the user gave it, made and started — and Start on a row
        // starts or moves that environment.
        let environments = environments.clone();
        let chats = chats.clone();
        let workspace = workspace.clone();
        let aim_panes = aim_panes.clone();
        let console = console.clone();
        let aim_pending = aim_pending.clone();
        let backlog = filetree.backlog();
        {
            let environments = environments.clone();
            let chats = chats.clone();
            let workspace = workspace.clone();
            let aim_panes = aim_panes.clone();
            let console = console.clone();
            let aim_pending = aim_pending.clone();
            backlog.set_on_new_environment(move |name| {
                new_environment(
                    &environments,
                    &chats,
                    &workspace,
                    &aim_panes,
                    &console,
                    &aim_pending,
                    name,
                    taste_core::environment::Host::Local,
                )
            });
        }
        backlog.set_on_start_environment(move |env, host| {
            start_environment(
                &environments,
                &chats,
                &workspace,
                &aim_panes,
                &console,
                &aim_pending,
                env,
                None,
                host,
                Box::new(|_, _| {}),
            )
        });
    }
    {
        // The review band's Open Review: the console knows which branch,
        // the tree knows how to show one. The same `changed_since_base`
        // machinery the deleted Inbox filter used, which is why that
        // filter could be removed rather than replaced.
        let filetree_for_review = filetree.clone();
        console.set_on_open_review(move |branch, target| {
            filetree_for_review.open_review(branch, target)
        });
        // ...and a judgment that settles the environment takes the review
        // back off the panes, tabs included.
        let filetree_for_close = filetree.clone();
        console.set_on_close_review(move || filetree_for_close.close_review());
        let events = workspace.events.clone();
        filetree.set_on_backlog_error(move |message| {
            events.publish(Event::Toast(message));
        });
    }
    // The panel's tick re-renders the fleet: the assembly is cheap by
    // construction (no IO, no podman) and equality-guarded, and it is what
    // makes a chat that started streaming since the last fleet change show
    // its spinner. A permanent list has no open-moment to refresh on, so it
    // takes one every second. Registered where the ladder is retuned, which
    // rides on the same tick — see "the ladder's numbers".
    let banner = DevcontainerBanner::new(supervisor.clone(), workspace.events.clone());

    // shrink_*_child(false) everywhere: panes stop at their children's
    // minimum sizes instead of clipping their content.
    let center = gtk::Paned::builder()
        .orientation(gtk::Orientation::Vertical)
        .start_child(&editor.widget)
        .end_child(&console.widget)
        .resize_start_child(true)
        .resize_end_child(false)
        .shrink_start_child(false)
        .shrink_end_child(false)
        .wide_handle(true)
        .position(560)
        .build();

    // The right column: the chat, and under it the one box everything is
    // written in (compose.rs) — a section of its own, folded like the
    // flank's, whose width is the chat's to give.
    // The controller's Start held: speech to search (see the event loop).
    let start_hold = Rc::new(crate::compose::Hold::new());
    // The three panes that are neither the terminal nor the editor take
    // the terminal's off-white rather than the theme's white
    // (`palette::PANEL_FG_DARK`, and the rule in `main.rs`), stated here
    // where the set is visible at once rather than a line in each module.
    // The console pane is the terminal's and keeps the theme's foreground;
    // the editor's source view has a scheme of its own.
    for pane in [
        filetree.widget.upcast_ref::<gtk::Widget>(),
        chats.widget.upcast_ref(),
        compose.widget.upcast_ref(),
    ] {
        pane.add_css_class("panel-text");
    }
    let right_column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    chats.widget.set_vexpand(true);
    right_column.append(&chats.widget);
    let compose_frame = crate::chat_column::ChatColumn::new(&compose.widget);
    right_column.append(&compose_frame);
    // The centre column: the editor-and-console paned, and — at the
    // consolidated rung, when the chat has become a tab in the editor's
    // strip — the composer under it, full width, so the one box keeps its
    // one position and every destination whatever the window's width.
    let center_column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    center.set_vexpand(true);
    center_column.append(&center);
    {
        // Chat: the selected conversation's agent. Commit: the index, with
        // the message.
        let chats_for_send = chats.clone();
        compose.set_on_chat(
            move |text, attachments| match chats_for_send.chat_for_send() {
                Some(pane) => pane.send_from(text, attachments),
                None => Err("the environment on screen no longer exists".into()),
            },
        );
        let filetree_for_commit = filetree.clone();
        compose.set_on_commit(move |message| filetree_for_commit.commit_staged(&message));
        let chats_for_probe = chats.clone();
        compose.set_chat_available(move || chats_for_probe.readiness());
        let compose_for_readiness = compose.clone();
        chats.set_on_readiness(move || compose_for_readiness.resync());
        let compose_for_staged = compose.clone();
        filetree.set_on_commit_state(move |staged, blocked| {
            compose_for_staged.set_staged(staged, blocked);
        });
        // A chat coming on screen puts the caret in the box and its slash
        // commands in the completion.
        let compose_for_focus = compose.clone();
        chats.set_on_focus_composer(move |pane| {
            compose_for_focus.set_command_provider(Some(pane.command_provider()));
            compose_for_focus.focus();
        });
        // The sparkle's drafted commit message: the box, filled.
        let compose_for_suggestion = compose.clone();
        filetree.set_on_suggestion(move |message| {
            compose_for_suggestion.set_text(&message);
            compose_for_suggestion.focus();
        });
    }

    // The key reveal (reveal.rs): hold F1, or the controller's logo, and
    // every keyable thing wears a bubble saying its key and its button —
    // the same bubble whatever the thing's size, so a small box is not a
    // small shortcut (David, 2026-09-07: "the size of the UI element
    // doesn't dictate its prominence in the shortcuts visible on screen").
    let reveal = crate::reveal::Reveal::new();
    let hover_cards = crate::sync_card::Layer::install();
    {
        reveal.add(
            search.entry(),
            &[
                ("[Ctrl+F]", "Find"),
                ("hold [Ctrl+F]", "say the query"),
                ("[Ctrl+F] twice", "clear it"),
                ("[Tab] [Shift+Tab]", "next, previous section"),
                ("[↑] [↓]", "step the results"),
                ("[Enter]", "open the result"),
            ],
            &[
                ("(Start)", "Find"),
                ("hold (Start)", "say the query"),
                ("(Start) twice", "clear it"),
                ("(LB) (RB)", "previous, next section"),
                ("(Up) (Down)", "step the results"),
                ("(A)", "open the result"),
            ],
            gtk::PositionType::Bottom,
        );
        let (field, _mic, row) = compose.reveal_targets();
        reveal.add(
            &field,
            &[
                ("[Ctrl+D]", "Dispatch"),
                ("hold [Ctrl+D]", "talk into it"),
                ("[Ctrl+D] twice", "clear it"),
                ("[Ctrl+Shift+M]", "start or stop talking"),
                ("[Enter]", "Send to Chat"),
            ],
            &[
                ("(X)", "Dispatch"),
                ("hold (X)", "talk into it"),
                ("(X) twice", "clear it"),
                ("(A)", "Send to Chat"),
            ],
            gtk::PositionType::Top,
        );
        reveal.add(
            &row,
            &[
                ("hold [F6]", "Commit: what is staged, with this message"),
                ("[Enter]", "Send to Chat"),
            ],
            &[
                ("hold (Y)", "Commit: what is staged, with this message"),
                ("(A)", "Send to Chat"),
            ],
            gtk::PositionType::Top,
        );
        reveal.add(
            &filetree.backlog().widget,
            &[
                ("[Ctrl+Shift+E]", "Environments"),
                ("[Ctrl+↑] [Ctrl+↓]", "previous, next item"),
            ],
            &[
                ("(Up) (Down)", "previous, next item"),
                ("(LT) (RT)", "previous, next item"),
            ],
            gtk::PositionType::Top,
        );
        // No bubble for Ctrl+W on the tab strip: it is the desktop's own
        // close-tab key, and its bubble crowded the ones around it (David,
        // 2026-10-19: "drop Ctrl-W from the F1 key").
    }

    let center_and_chat = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&center_column)
        .end_child(&right_column)
        .resize_start_child(true)
        .resize_end_child(false)
        .shrink_start_child(false)
        .shrink_end_child(false)
        .wide_handle(true)
        .build();
    // The divider is placed from the paned's own width at first
    // allocation, so the chat opens at CHAT_OPENING_WIDTH whatever the
    // display is. Once placed, GTK keeps the end child's size on resize.
    {
        let placed = std::rc::Rc::new(std::cell::Cell::new(false));
        let paned = center_and_chat.clone();
        center_and_chat.connect_map(move |_| {
            if placed.replace(true) {
                return;
            }
            let paned = paned.clone();
            glib::idle_add_local_once(move || {
                let width = paned.width();
                if width > CHAT_OPENING_WIDTH * 2 {
                    paned.set_position(width - CHAT_OPENING_WIDTH);
                }
            });
        });
    }

    // The flank scrolls as one, and only when the window is shorter than
    // its sections' minimum. Filled exactly as before when there is room —
    // a scrolled window gives its child at least the viewport — but a
    // banner, the search's row, and every section's results line under a
    // query asked for more than a 900px window had, and libadwaita said so
    // on every frame ("AdwToastOverlay exceeds AdwApplicationWindow
    // height", David, 2026-09-23); a 768px screen could never have fit it.
    // Horizontal never: the column's width is the ladder's to measure.
    let flank = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .child(&filetree.widget)
        .build();
    let outer = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&flank)
        .end_child(&center_and_chat)
        .resize_start_child(false)
        .resize_end_child(true)
        // shrink stays false here too: shrinkable panes get allocated
        // below their minimum and CLIP (measured: the tree lost its left
        // edge, the chat its Send button). Tiling is enabled by keeping
        // the real minimums small instead — TASTE_MEASURE_MIN=1 audits
        // them.
        .shrink_start_child(false)
        .shrink_end_child(false)
        .wide_handle(true)
        // The flank's opening width, stated. It used to say 260, which was
        // under the flank's minimum, so the flank opened at whatever that
        // minimum happened to be — 335 for as long as the branch label
        // held a 14-character floor, and 280 the day it stopped. A width
        // that every frame in docs/screenshots has and nothing in the code
        // chose is a width to write down.
        .position(FLANK_OPENING_WIDTH)
        .build();

    let title = adw::WindowTitle::new(
        &root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "taste".into()),
        "Taste IDE",
    );
    // Opinionated chrome: no minimize button. An IDE session is something
    // you're in or you close; maximize and close remain.
    let header = adw::HeaderBar::builder()
        .title_widget(&search.widget)
        .decoration_layout(":maximize,close")
        .build();
    let app_icon = gtk::Image::from_icon_name(crate::APP_ID);
    app_icon.set_pixel_size(20);
    app_icon.set_margin_start(6);
    header.pack_start(&app_icon);
    // Another window, which asks for its folder (`open_new_window`), is
    // the folder menu's "Open Folder in New Window…", the main menu's, and
    // Ctrl+O — not a title-bar button (David, 2026-10-20: "drop the +
    // button in the header and offer 'Open folder in new window...' in the
    // folder menu").
    // File navigation lives with the window chrome, right of the carrot.
    header.pack_start(&editor.back_button);
    header.pack_start(&editor.forward_button);
    // Primary menu — the HIG staple every GNOME window carries.
    let menu = gtk::gio::Menu::new();
    menu.append(Some("New Window"), Some("win.open-folder"));
    menu.append(Some("Keyboard Shortcuts"), Some("win.shortcuts"));
    menu.append(Some("About Taste"), Some("win.about"));
    let menu_button = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu)
        .primary(true)
        .tooltip_text("Main menu")
        .build();
    header.pack_end(&menu_button);
    // The title bar's cloud: the folder's sync with Personal's checkout
    // and the project's Google Cloud connection, one badge for both and,
    // on a click, one popover (syncstatus.rs, cloud_form.rs). The sync
    // half speaks once the folder mirrors a checkout in a VM.
    let sync_status = crate::syncstatus::SyncStatus::new();
    header.pack_end(&sync_status.widget);
    // Presentation mode, beside the cloud (presentation.rs): the machine
    // kept awake, and what the IDE would do on its own held, for a while.
    let presentation = crate::presentation::Presentation::new(app);
    header.pack_end(&presentation.widget);
    if let Ok(pose) = std::env::var("TASTE_PROBE_PRESENTING") {
        if std::env::var("TASTE_PROBE_CHECK").is_ok() {
            presentation.pose_for_probe(pose == "on");
        }
    }
    if !supervisor.checkout().is_local() {
        sync_status.show();
    }
    let cloud_form = crate::cloud_form::CloudForm::new(
        taste_core::state::workspace_state_dir(workspace.root()),
        workspace.events.clone(),
    );
    sync_status.attach_cloud(&cloud_form);
    // Where the connection stands, read once at launch — off this thread,
    // and a test when there is a sign-in to test — so the badge is an
    // answer from the start. A probe poses it instead.
    match std::env::var("TASTE_PROBE_CLOUD") {
        Ok(variant) => {
            sync_status.show();
            cloud_form.pose_for_probe(&variant);
            let button = sync_status.widget.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(900), move || {
                // A closing pose has taken the popover's content.
                if std::env::var("TASTE_PROBE_CLOSING").is_err() {
                    button.popup();
                }
            });
        }
        Err(_) => cloud_form.sync(),
    }
    // `TASTE_PROBE_SYNC=running|conflict|failed|done`: the sync status in
    // that state with its transfers open, which otherwise needs a folder
    // mirroring a checkout in a VM with something moving.
    if let Ok(kind) = std::env::var("TASTE_PROBE_SYNC") {
        use taste_core::FolderSync;
        sync_status.apply(&FolderSync::Done {
            summary: Some("Brought 3 changes into your folder".into()),
        });
        sync_status.apply(&FolderSync::Done {
            summary: Some(
                "Sent 1 change to Personal · Switched your folder to devcontainer".into(),
            ),
        });
        match kind.as_str() {
            "running" => sync_status.apply(&FolderSync::Running {
                step: "Sending services/management/Taskfile.yml to Personal".into(),
                done: 2,
                total: 5,
            }),
            "conflict" => sync_status.set_conflicts(&[
                PathBuf::from(".devcontainer/Containerfile"),
                PathBuf::from("README.md"),
            ]),
            "failed" => sync_status.apply(&FolderSync::Failed {
                reason: "the VM did not answer".into(),
            }),
            _ => {}
        }
        let button = sync_status.widget.clone();
        glib::timeout_add_local_once(std::time::Duration::from_millis(900), move || {
            // A closing pose has taken the popover's content.
            if std::env::var("TASTE_PROBE_CLOSING").is_err() {
                button.popup();
            }
        });
    }

    // No deploy button. It was the only thing that started a Flatpak
    // build, and it went with the whole gesture (David, 2026-09-08: "drop
    // the whole Flatpak deploy button. We can revisit that entire thing
    // later") — it was also what the search's Tab strip was left colliding
    // with in the header. What stays is everything that only READS the
    // pipeline: the packager itself, the MCP server's `flatpak_status` and
    // `flatpak_logs`, and the console's Flatpak log tab, so whatever
    // replaces the gesture has its instrumentation already.

    // --- gadget mode: the window is the monitor ---------------------------
    // ENVIRONMENTS.md → "Gadget mode". The panes and the gadget's container
    // are two children of one stack, swapped by an AdwBreakpoint. A stack
    // rather than a rebuild because the panes must survive the trip: the
    // commitment is ONE window whose layout is never rearranged, and a
    // gadget that tore the editor down and put it back would be a
    // rearrangement with extra steps.
    //
    // The gadget draws nothing of its own any more: it is where the
    // environment panel and the backlog GO while the window is too small
    // for panes, moved rather than copied.
    let gadget = crate::gadget::Gadget::new();
    let surfaces = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .transition_duration(120)
        // NOT homogeneous, in either axis. A GtkStack defaults to
        // requesting enough room for every child at once, which would make
        // the window's minimum width the PANES' minimum even while the
        // card is showing — the window could then never be dragged small
        // enough to reach the breakpoint that shows the card, and the card
        // would be allocated below its own minimum and clipped. (Both
        // observed, in that order, under the Broadway probe.)
        .hhomogeneous(false)
        .vhomogeneous(false)
        .build();
    surfaces.add_named(&outer, Some("panes"));
    surfaces.add_named(&gadget.widget, Some("gadget"));

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    // The search's Tab strip, a row of its own under the header and above
    // every banner (search.rs has the why).
    toolbar_view.add_top_bar(search.bar());
    toolbar_view.add_top_bar(&banner.widget);
    // `TASTE_PROBE_BANNER=ready|passed|none`: the running-baseline faces,
    // which need a checkout in that state to appear otherwise.
    if let Ok(kind) = std::env::var("TASTE_PROBE_BANNER") {
        banner.pose_for_probe(&kind);
    }
    // The environment's startup page (startup.rs): the checklist and the
    // log that take the editor's strip over while a start runs.
    let startup = crate::startup::StartupPage::new();
    // The fleet, for its room list's Stop Now: every other page gets it in
    // `startup_for`, and this one, made here, did not, so its Stop Now did
    // nothing at all (2026-12-10).
    startup.set_registry(environments.clone());
    // A page per environment, Personal's among them: selecting another
    // environment that is coming up shows ITS start, to watch (David,
    // 2026-09-23: "When I select another env that's coming up, show the
    // construction panel so I can watch"). The editor shows the page of
    // the environment the panes are aimed at, and only while its start is
    // under way.
    let startups: Rc<
        RefCell<HashMap<taste_core::environment::EnvironmentId, Rc<crate::startup::StartupPage>>>,
    > = Rc::new(RefCell::new(HashMap::from([(
        taste_core::environment::EnvironmentId::primary(),
        startup.clone(),
    )])));
    let startup_for: Rc<
        dyn Fn(&taste_core::environment::EnvironmentId) -> Rc<crate::startup::StartupPage>,
    > = {
        let startups = startups.clone();
        let environments = environments.clone();
        Rc::new(move |env| {
            startups
                .borrow_mut()
                .entry(env.clone())
                .or_insert_with(|| {
                    let page = crate::startup::StartupPage::new();
                    page.set_subject(env.as_str());
                    page.set_registry(environments.clone());
                    page
                })
                .clone()
        })
    };
    // Which environment's page the editor is showing.
    let startup_shown: Rc<RefCell<taste_core::environment::EnvironmentId>> = Rc::new(RefCell::new(
        taste_core::environment::EnvironmentId::primary(),
    ));
    {
        let startups = startups.clone();
        let startup_shown = startup_shown.clone();
        let editor = editor.clone();
        *startup_follow.borrow_mut() = Some(Rc::new(move |env| {
            let page = startups.borrow().get(env).cloned();
            let live = page.as_ref().is_some_and(|p| p.underway() && !p.settled());
            let showing_other = *startup_shown.borrow() != *env;
            if showing_other {
                editor.hide_startup();
            }
            // Nothing blocked: offered, not put in front.
            if let Some(page) = page.as_ref().filter(|p| p.holds_tab() || p.offer_failed()) {
                editor.offer_startup(env, page.clone());
                return;
            }
            if let (true, Some(page)) = (live, page) {
                *startup_shown.borrow_mut() = env.clone();
                editor.show_startup(page);
            } else if !showing_other {
                // Aimed at the one whose page is up, and it is not
                // starting: nothing to watch.
            }
        }));
    }
    // `TASTE_PROBE_STARTUP=vm|image|novm|place|build|failed|noconfig|ready|move`: the page at
    // that stage, which otherwise needs a start under way, offered as a
    // real start offers it and then selected five seconds in, as a click would, to see
    // the page; `:aside` leaves the selection where the start left it, the
    // editor in front (with `TASTE_PROBE_PREVIEW` for a file open).
    // `premove` and `premove-failed` are a move getting ready while the
    // environment runs on, and that failing, and `beside`, `beside-built`,
    // `beside-swap`, and `beside-failed` a rebuild beside the running
    // container: offered as a tab, the selection left where it was, and
    // whether the tab is pinned printed; `:open` after any selects the tab.
    if let Ok(kind) = std::env::var("TASTE_PROBE_STARTUP") {
        let offered = kind.starts_with("premove") || kind.starts_with("beside");
        let (kind, open) = if let Some(kind) = kind.strip_suffix(":open") {
            (kind.to_string(), true)
        } else if let Some(kind) = kind.strip_suffix(":aside") {
            (kind.to_string(), false)
        } else {
            (kind, !offered)
        };
        startup.pose_for_probe(&kind);
        let primary = taste_core::environment::EnvironmentId::primary();
        if offered {
            editor.offer_startup(&primary, startup.clone());
            println!(
                "probe startup {kind}: offered tab {}",
                match editor.offered_startup_pinned(&primary) {
                    Some(true) => "pinned, no close button",
                    Some(false) => "unpinned, closable",
                    None => "not offered",
                }
            );
        } else {
            editor.show_startup(startup.clone());
        }
        // After the view's own tabs and a `TASTE_PROBE_PREVIEW`'s file
        // (opened 2.6s in, and read off the main thread), which take the
        // selection as they open.
        if open {
            let editor = editor.clone();
            glib::timeout_add_local_once(std::time::Duration::from_secs(5), move || {
                editor.select_startup(&primary);
            });
        }
    }
    // `TASTE_PROBE_PENDING=e-p3n9wd`: the panes gone to an environment still
    // being made, as Start sends them — its own tab set, its chat's page,
    // its row lit, the files area saying what is coming.
    // `TASTE_PROBE_AIM=i-0002`: the panes aimed at that environment as a
    // click on its row aims them — for a stopped one, the play in the
    // middle of the window.
    if let Ok(env) = std::env::var("TASTE_PROBE_AIM") {
        if let Ok(env) = taste_core::environment::EnvironmentId::parse(&env) {
            let aim_panes = aim_panes.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(3000), move || {
                aim_panes(Some(env));
            });
        }
    }
    // After the view's own seeding, whose files would otherwise open over
    // it and take the panes home as a click on one would.
    if let Ok(env) = std::env::var("TASTE_PROBE_PENDING") {
        if let Ok(env) = taste_core::environment::EnvironmentId::parse(&env) {
            let aim_pending = aim_pending.clone();
            let aim_panes = aim_panes.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(3000), move || {
                *aim_pending.borrow_mut() = Some(env.clone());
                aim_panes(Some(env));
            });
        }
    }
    // Where git's and ssh's askpass reaches this window, for a Pull or
    // Push the user pressed: the question lands on the banner's strip.
    crate::askpass::serve(workspace.root(), workspace.events.clone());
    // Prompt Agent: the repair goes the way a typed message goes —
    // Dispatch, aimed at the primary's chat, the log riding as an
    // attachment — so it lands in the transcript, the history, and the
    // held queue exactly as the user's own words would.
    // One closure for both callers: the banner (the primary's) and the
    // lifecycle-failure toast (any environment's), so the two can never
    // send a repair two different ways.
    // The attachment is named by the caller: a build log and a task's
    // output are different evidence, and the name is what the prompt
    // points the agent at.
    #[allow(clippy::type_complexity)]
    let prompt_agent: Rc<
        dyn Fn(&taste_core::environment::EnvironmentId, String, Option<(String, String)>),
    > = {
        let chats = chats.clone();
        let compose = compose.clone();
        Rc::new(move |env, prompt, attachment| {
            use agent_client_protocol::v1::schema::{ContentBlock, TextContent};
            chats.show(env);
            if let Some((name, text)) = attachment {
                compose.add_attachment(name, ContentBlock::Text(TextContent::new(text)));
            }
            compose.set_text(&prompt);
            compose.dispatch(crate::compose::Destination::Chat);
        })
    };
    {
        let prompt_agent = prompt_agent.clone();
        banner.set_on_prompt_agent(move |prompt, log| {
            prompt_agent(
                &taste_core::environment::EnvironmentId::primary(),
                prompt,
                log.map(|log| ("environment-build.log".to_string(), log)),
            )
        });
    }
    {
        let editor = editor.clone();
        banner.set_on_show_build(move || {
            editor.select_startup(&taste_core::environment::EnvironmentId::primary())
        });
    }
    {
        // A failed task's Prompt Agent: its output, the run's own record,
        // handed to the agent of the environment it ran in.
        let prompt_agent = prompt_agent.clone();
        let task_runs = workspace.tasks.clone();
        editor.set_on_prompt_task(move |env, name| {
            let (prompt, attachment) =
                crate::tasks::repair_prompt(&name, &task_runs.lines(&env, &name));
            prompt_agent(&env, prompt, Some(attachment));
        });
    }
    // A notebook whose kernel would not start: what it said, handed to
    // the agent of the environment the notebook is in.
    {
        let prompt_agent = prompt_agent.clone();
        editor.set_on_prompt_agent(Rc::new(move |env, prompt, attachment| {
            prompt_agent(&env, prompt, attachment)
        }));
    }
    toolbar_view.set_content(Some(&surfaces));

    // Toasts: transient action outcomes (commit/push/sync failures and the
    // like) surface here via Event::Toast, never only in logs.
    // The key reveal's layer lies over everything the toolbar view holds
    // (reveal.rs), under the toasts.
    let root_overlay = gtk::Overlay::new();
    root_overlay.set_child(Some(&toolbar_view));
    // The hover cards' layer (sync_card.rs), under the key reveal's: drawn
    // in the window so a shared window shows them.
    root_overlay.add_overlay(&hover_cards.layer);
    root_overlay.add_overlay(&reveal.layer);
    let toast_overlay = adw::ToastOverlay::new();
    toast_overlay.set_child(Some(&root_overlay));

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title(window_title(&root))
        .default_width(1440)
        .default_height(900)
        .content(&toast_overlay)
        .build();

    {
        // Resolve… in the sync status asks again, with the conflicts as
        // the last sync found them.
        let window = window.downgrade();
        let primary = supervisor.clone();
        let bus = workspace.events.clone();
        sync_status.set_on_resolve(move || {
            let paths = primary.folder_conflicts();
            if let (Some(window), false) = (window.upgrade(), paths.is_empty()) {
                ask_folder_conflict(&window, primary.clone(), bus.clone(), &paths);
            }
        });
    }

    // --- the responsive ladder --------------------------------------------
    // ENVIRONMENTS.md → the responsive ladder. Two breakpoints, and the
    // ORDER of these two blocks is load-bearing: libadwaita applies the
    // LAST breakpoint whose condition matches, and at 400sp BOTH of these
    // match. Added the other way round, the middle rung shadowed gadget
    // mode entirely — a window dragged into a corner kept its panes and
    // merely squeezed them. (Observed, under the probe, as a "gadget"
    // screenshot with an editor in it.)
    //
    // So: widest first, narrowest last. Only one applies at a time, which
    // is also why gadget mode does not inherit the middle rung's setters —
    // it does not need them, having replaced the panes outright.

    // --- the middle rung: one window, half a screen ------------------------
    // Between the full layout and the gadget there is a width where four
    // panes are still wanted and no longer fit as four *columns*: a window
    // tiled beside a browser. Exactly one thing gives way, and it is a
    // consolidation rather than a removal.
    //
    // **The chat column and the console pane stop being panes, and their
    // views become tabs at the end of the editor's strip**, so the window
    // has exactly ONE tab strip in it:
    //
    //   [file 1] … [chat] [subagents] [usage] [settings] [environment] [resources]
    //   [terminal 1] [terminal 2]
    //
    // That is the whole rung, and the principle under it is **no nested tab
    // sets**: every leaf view is a first-class tab in its region's one
    // strip, and down here there is one region. The chat's own toggle strip
    // hides and its three views become three tabs; the console's tabs are
    // *transferred* pages, so a terminal's pty crosses the breakpoint
    // without noticing. Everything is reparented, never rebuilt — these
    // widgets hold a live transcript, a half-typed prompt and running
    // shells.
    //
    // Nothing is carried across BESIDE the pages. The console briefly had
    // a header above its strip — which environment this is, what it is
    // doing, the review band — which had to be reparented here by hand and
    // hidden again whenever a file was in front. It is deleted: the
    // Environments panel in the flank names the selected environment, and
    // the rest of those facts are the environment tab's own content, which
    // crosses with its page and is on screen exactly when that tab is.
    //
    // **The flank does not move.** It keeps its column, with the
    // Environments panel and the Backlog in it. An earlier version of this
    // rung collapsed it too, which turned the window into a stack of
    // full-width bands and took away the panel that says which environment
    // you are in, at exactly the width where there is least room to say it.
    //
    // Which families the strip carries at a rung is `tabfamily`'s to say,
    // and this applies it: one function for both directions, so growing
    // back is the same code path read the other way and cannot forget half
    // of what shrinking did.
    let set_rung: std::rc::Rc<dyn Fn(crate::tabfamily::Rung)> = {
        let editor = editor.clone();
        let chats = chats.clone();
        let console = console.clone();
        let paned = center_and_chat.clone();
        let center = center.clone();
        let center_column = center_column.clone();
        let compose_frame = compose_frame.clone();
        let right_column = right_column.clone();
        std::rc::Rc::new(move |rung| {
            let families = crate::tabfamily::strip_families(rung);
            let want_chat = families.contains(&Family::Chat);
            let want_console = families.contains(&Family::Console);
            // Guarded on what the strip already holds rather than on the
            // rung: AdwBreakpoint fires `apply` on the breakpoint being
            // added as well as on the window being resized.
            if want_chat && !editor.holds_family(Family::Chat) {
                // The pane is unparented HERE rather than in the editor,
                // because the editor does not know what it was a child of
                // and should not have to.
                let faces = chats.graft_faces();
                paned.set_end_child(gtk::Widget::NONE);
                // The chat face IS the column's chat widget, so it leaves
                // the column before the strip can take it; the composer
                // goes under the centre for the rung.
                right_column.remove(&chats.widget);
                right_column.remove(&compose_frame);
                center_column.append(&compose_frame);
                editor.graft(
                    Family::Chat,
                    &[
                        GraftedTab {
                            widget: faces.chat,
                            title: "Chat".into(),
                            icon: "taste-chat-symbolic".into(),
                            tooltip: "The selected environment's conversation".into(),
                        },
                        GraftedTab {
                            widget: faces.agents,
                            title: "Subagents".into(),
                            icon: "taste-subagents-symbolic".into(),
                            tooltip: "The subagents this conversation's agent started".into(),
                        },
                        GraftedTab {
                            widget: faces.usage,
                            title: "Usage".into(),
                            icon: "taste-utilization-symbolic".into(),
                            tooltip: "How much room is left in this conversation".into(),
                        },
                        GraftedTab {
                            widget: faces.settings,
                            title: "Agent".into(),
                            icon: "taste-agent-link-warn-symbolic".into(),
                            tooltip: "This conversation's agent and session settings".into(),
                        },
                    ],
                );
                // ...and now that the tab exists, the tint on it is the
                // conversation's own rather than the graft's placeholder.
                chats.republish_usage_severity();
            } else if !want_chat && editor.holds_family(Family::Chat) {
                editor.ungraft(Family::Chat);
                chats.ungraft_faces();
                center_column.remove(&compose_frame);
                right_column.append(&chats.widget);
                right_column.append(&compose_frame);
                paned.set_end_child(Some(&right_column));
            }
            if want_console && !editor.holds_family(Family::Console) {
                // The console's pages move as PAGES: they already exist,
                // and one of them holds a running pty.
                // `begin_migration` takes the pins off the console's three
                // fixtures for the crossing itself, so a transfer never has
                // to have an opinion about which section a page is in;
                // `set_host` pins them again on arrival, because a pane's
                // tab is icon-only and unclosable in whichever strip it is
                // in, and pinning is how AdwTabBar renders that.
                console.begin_migration();
                let pages = console.strip_pages();
                let from = console.own_view();
                center.set_end_child(gtk::Widget::NONE);
                editor.graft_pages(Family::Console, &from, &pages);
                console.set_host(&editor.tab_view());
                // The pages moved; the BAR FURNITURE did not, because it
                // cannot — an `AdwTabBar` action widget belongs to the bar,
                // and the console's bar stays behind with the pane. So New
                // Terminal is handed to the strip that is now drawing these
                // tabs, explicitly, here. Forget this half and the button
                // is simply gone below 960px, which is exactly how it ended
                // up buried in a page's content once before.
                editor.attach_end_action(&console.release_new_terminal_button());
            } else if !want_console && editor.holds_family(Family::Console) {
                console.begin_migration();
                editor.ungraft_pages(Family::Console, &console.own_view());
                console.set_host(&console.own_view());
                center.set_end_child(Some(&console.widget));
                editor.detach_end_action(&console.new_terminal_button());
                console.reclaim_new_terminal_button();
            }
        })
    };
    let consolidated_breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        crate::gadget::CONSOLIDATED_MAX_WIDTH_SP,
        adw::LengthUnit::Sp,
    ));
    {
        {
            let set_rung = set_rung.clone();
            consolidated_breakpoint
                .connect_apply(move |_| set_rung(crate::tabfamily::Rung::Consolidated));
        }
        {
            let set_rung = set_rung.clone();
            consolidated_breakpoint
                .connect_unapply(move |_| set_rung(crate::tabfamily::Rung::Full));
        }
        window.add_breakpoint(consolidated_breakpoint.clone());
    }

    // Below the breakpoint the panes give way to the card, the deploy
    // button and the safe-mode banner go with them (neither is a thing you
    // act on from a monitor), and the header says what is being watched.
    // Every setter is restored when the window grows back — that is
    // AdwBreakpoint's contract, and it is what makes "stretch back to the
    // IDE, nothing rearranged" true rather than aspirational.
    let gadget_breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        crate::gadget::GADGET_MAX_WIDTH_SP,
        adw::LengthUnit::Sp,
    ));
    {
        let breakpoint = gadget_breakpoint.clone();
        breakpoint.add_setter(&surfaces, "visible-child-name", Some(&"gadget".to_value()));
        breakpoint.add_setter(&banner.widget, "visible", Some(&false.to_value()));
        // File navigation belongs to the editor, and there is no editor
        // down here.
        breakpoint.add_setter(&editor.back_button, "visible", Some(&false.to_value()));
        breakpoint.add_setter(&editor.forward_button, "visible", Some(&false.to_value()));
        // Nor for the app icon, which is decoration: with the title bar's
        // cloud beside the search, the bar wanted 413px of this rung's 400
        // and cut off the close button and the panel's right edge.
        breakpoint.add_setter(&app_icon, "visible", Some(&false.to_value()));
        // Nor for the two toggles that shape what the panes list, with no
        // panes to list it: beside the presentation button they brought the
        // bar's minimum to 421, and the close button was off the window.
        for toggle in search.toggles() {
            breakpoint.add_setter(toggle, "visible", Some(&false.to_value()));
        }
        // Seven lozenges are wider than the 400px window this rung is for.
        breakpoint.add_setter(search.bar(), "visible", Some(&false.to_value()));
        breakpoint.add_setter(&title, "subtitle", Some(&"fleet monitor".to_value()));
        {
            // The two panels move house. Two `remove`/`append` pairs, no
            // rebuild, nothing touched on the filesystem — and the panels
            // keep their scroll, their filter text and their sparkline
            // history because the widgets are never taken apart.
            let gadget = gadget.clone();
            let filetree = filetree.clone();
            breakpoint.connect_apply(move |_| {
                if gadget.holding() {
                    return; // already here; AdwBreakpoint can fire twice
                }
                gadget.adopt(filetree.stow_panels());
            });
        }
        {
            let gadget = gadget.clone();
            let filetree = filetree.clone();
            breakpoint.connect_unapply(move |_| {
                filetree.restore_panels(gadget.release());
            });
        }
        window.add_breakpoint(breakpoint);
    }

    // --- the ladder's numbers are the layout's, not a taste ---------------
    // A breakpoint's width is a PROMISE: below this, the rung above is
    // gone. The promise is kept only if the rung above actually fits
    // everywhere it is still in force — and whether it fits is not a
    // constant. It is a sum of the panes' own minimums, and those move with
    // the workspace: the flank's floor carries a branch name and a git
    // status line, and both are as long as the project makes them.
    //
    // Measured, on this repo, with the walk below: the full layout needs
    // 863px against the screenshot fixture and 973px against a real
    // checkout (flank 335 + handle + centre 308 + handle + chat 320), while
    // the breakpoint handed over at 960sp. Between those two numbers is a
    // band the window can be sized into where neither rung fits — the
    // panes are allocated below their minimums and the last one in the row,
    // the chat, is cut off the right edge. That is the bug David reported,
    // and a hand-picked 960 could not have been right: nothing was checking
    // it against the arithmetic, so the two drifted apart silently.
    //
    // **The window's own minimum does not defend against this**, and that
    // is by design rather than a fault to find: a window with breakpoints
    // reports the minimum of its NARROWEST configuration (measured: 360px,
    // which is the gadget card's), because otherwise it could never be
    // dragged small enough to reach the rung that needs less room. So
    // "some rung fits at every width" cannot come from the minimum. It has
    // to come from each breakpoint handing over at or above the width its
    // own rung stops fitting at, which is what this does:
    //
    //   consolidate at max(960sp, the full layout's minimum)
    //   go gadget at   max(520sp, the consolidated layout's minimum)
    //
    // The constants stay as FLOORS — they are the taste in this, "half a
    // screen is where I stop wanting two columns" and "a corner of the
    // display is not an IDE" — and the arithmetic raises them when taste
    // and geometry disagree. It cannot lower them.
    //
    // Each rung's minimum is measured while that rung is in force, which is
    // the only time it is measurable: the chat's column is unparented when
    // it is a tab, so the paned's minimum IS the rung's. Both are learned
    // on the way down, in the order they are needed, and remembered.
    // What the two thresholds currently are, in px. Shared out so the
    // width walk can print the numbers it is checking against rather than
    // the constants they were derived from.
    let ladder_thresholds = std::rc::Rc::new(std::cell::Cell::new((0f64, 0f64)));
    {
        let ladder = std::rc::Rc::new(std::cell::Cell::new((0i32, 0i32)));
        let applied = ladder_thresholds.clone();
        let pending = std::rc::Rc::new(std::cell::Cell::new(false));
        let retune: std::rc::Rc<dyn Fn()> = {
            let outer = outer.clone();
            let surfaces = surfaces.clone();
            let editor = editor.clone();
            // The parts the rung below's minimum is predicted from, as
            // widgets: measuring them is all this needs them for.
            let filetree_measure: gtk::Widget = filetree.widget.clone().upcast();
            let center_and_chat_measure: gtk::Widget = center_and_chat.clone().upcast();
            let editor_measure: gtk::Widget = editor.widget.clone().upcast();
            let chat_measure: gtk::Widget = chats.widget.clone().upcast();
            let console_measure: gtk::Widget = console.widget.clone().upcast();
            let consolidated_breakpoint = consolidated_breakpoint.clone();
            let gadget_breakpoint = gadget_breakpoint.clone();
            let ladder = ladder.clone();
            let applied = applied.clone();
            let weak = window.downgrade();
            std::rc::Rc::new(move || {
                let Some(window) = weak.upgrade() else { return };
                // Which rung is in force is asked of the LAYOUT, not of the
                // width: the width is the input the thresholds are being
                // computed from, and reading the rung back out of it would
                // make this circular.
                let min = width_of(&outer);
                let (mut full, mut consolidated) = ladder.get();
                let at_gadget_rung = surfaces.visible_child_name().as_deref() == Some("gadget");
                if at_gadget_rung && (full, consolidated) != (0, 0) {
                    // Nothing to learn here that is not already known
                    // better. The panes are still parented and still
                    // measure — but the flank has lent its two panels to
                    // the gadget, so every number taken down here is short
                    // by whatever those panels' own floor contributed
                    // (measured: 6px). A window that has been wider knows
                    // the real figure and keeps it.
                } else if !at_gadget_rung && editor.holds_family(Family::Chat) {
                    consolidated = min;
                } else {
                    // The full layout, measured — either because it is in
                    // force, or because this is a window that opened
                    // straight into gadget mode and an estimate a few
                    // pixels short beats the constant it would otherwise
                    // use. Either way it is replaced by the real figure the
                    // moment the panes are whole.
                    full = min;
                    // ...and what the rung BELOW would need, before anyone
                    // has been there. Waiting to measure it until it is in
                    // force means the first step into it is taken blind,
                    // and a window arriving at that rung from underneath —
                    // growing out of gadget mode — lands one frame clipped
                    // before the number is known. (Seen in the walk.)
                    //
                    // It is predictable, and exactly: consolidating puts
                    // the chat's faces and the console's pages into the
                    // editor's tab view, and a tab view measures EVERY
                    // page, so its minimum is the widest of them. The flank
                    // does not move. The handle is the paned's own, taken
                    // from the arithmetic rather than from the theme.
                    let handle =
                        min - width_of(&filetree_measure) - width_of(&center_and_chat_measure);
                    consolidated = width_of(&filetree_measure)
                        + handle
                        + width_of(&editor_measure)
                            .max(width_of(&chat_measure))
                            .max(width_of(&console_measure));
                }
                ladder.set((full, consolidated));
                // `sp` is the unit the taste is expressed in — it means the
                // same thing on a HiDPI screen — and px is the unit a
                // measurement comes back in. The comparison has to happen
                // in one of them, so the constants are converted down.
                let settings = window.settings();
                let sp = |value: f64| adw::LengthUnit::Sp.to_px(value, Some(&settings));
                let at_consolidated = sp(crate::gadget::CONSOLIDATED_MAX_WIDTH_SP)
                    .max(f64::from(full))
                    .round();
                // Never above the rung it sits under: a middle rung with no
                // band left would be worse than one that is merely narrow.
                let at_gadget = sp(crate::gadget::GADGET_MAX_WIDTH_SP)
                    .max(f64::from(consolidated))
                    .round()
                    .min(at_consolidated);
                if applied.get() == (at_consolidated, at_gadget) {
                    return;
                }
                applied.set((at_consolidated, at_gadget));
                // Info, not debug: this is the one line that says WHY the
                // window changed rungs at the width it did, and it lands in
                // the app log (`ide_app_log`) where a report can quote it.
                // Guarded above, so a drag logs once per change, not per px.
                tracing::info!(
                    full_min = full,
                    consolidated_min = consolidated,
                    flank_min = width_of(&filetree_measure),
                    center_min = width_of(&center_and_chat_measure) - width_of(&chat_measure),
                    chat_min = width_of(&chat_measure),
                    at_consolidated,
                    at_gadget,
                    "responsive ladder retuned"
                );
                for (breakpoint, width) in [
                    (&consolidated_breakpoint, at_consolidated),
                    (&gadget_breakpoint, at_gadget),
                ] {
                    breakpoint.set_condition(Some(&adw::BreakpointCondition::new_length(
                        adw::BreakpointConditionLengthType::MaxWidth,
                        width,
                        // Px, because that is what the measurement is in.
                        adw::LengthUnit::Px,
                    )));
                }
                // Conditions are read on the next allocation, so ask for
                // one: without this a threshold that just moved past the
                // current width would not take effect until something else
                // happened to invalidate the layout.
                window.queue_resize();
            })
        };
        // Deferred, and by a short timer rather than an idle. The trigger
        // is `default-width`, which GTK sets when the size is ASKED for —
        // before the surface has been reconfigured, before the layout has
        // been allocated at the new size and therefore before the
        // breakpoint that the new size trips has applied. An idle wins that
        // race and measures the rung the window is leaving. (Measured: the
        // walk saw thresholds a step and a half stale, and the one width
        // that clipped was the one no retune had landed on.) A timer loses
        // it on purpose — and its cost is bounded by the guard below, which
        // is what keeps a drag from queueing one of these per pixel.
        let schedule: std::rc::Rc<dyn Fn()> = {
            let retune = retune.clone();
            let pending = pending.clone();
            std::rc::Rc::new(move || {
                if pending.replace(true) {
                    return; // one pass in flight is enough; a drag is many
                }
                let retune = retune.clone();
                let pending = pending.clone();
                glib::timeout_add_local_once(std::time::Duration::from_millis(60), move || {
                    pending.set(false);
                    retune();
                });
            })
        };
        {
            let schedule = schedule.clone();
            // GTK4 keeps default-width in step with the real size, so this
            // is "the window changed width" — which is both when a rung may
            // have changed and when the answer matters.
            window.connect_default_width_notify(move |_| schedule());
        }
        {
            let schedule = schedule.clone();
            window.connect_map(move |_| schedule());
        }
        // ...and once a second, because a pane's minimum can also grow
        // while the window sits still: a checkout out to a branch with a
        // longer name is a wider flank without a resize to notice it. The
        // measurement is a cached size request on a clean layout, so this
        // costs a comparison; the panel's own refresh already ticks at this
        // rate and this rides with it rather than adding a second clock.
        {
            let schedule = schedule.clone();
            let console = console.clone();
            let editor = editor.clone();
            let environments = environments.clone();
            let port_facts = port_facts.clone();
            let ide_log_cursor = ide_log_cursor.clone();
            let git_log_cursor = git_log_cursor.clone();
            let log_activity = log_activity.clone();
            let search_for_tick = search.clone();
            let task_runs_for_tick = task_runs.clone();
            let filetree_weak = Rc::downgrade(&filetree);
            let ticks = Rc::new(std::cell::Cell::new(0u32));
            filetree.set_on_panel_tick(move || {
                console.refresh_fleet();
                console.set_host_usage(&environments.host_usage());
                console.set_vm_usage(&environments.vm_usage());
                console.set_container_usage(&environments.container_usage());
                console.age_resources();
                schedule();
                // The IDE's own log, to its tab if one is open: the ring
                // has no event, so its follower rides this clock.
                let (cursor, lines) = taste_core::app_log::since(ide_log_cursor.get());
                ide_log_cursor.set(cursor);
                if !lines.is_empty() {
                    log_activity.record(
                        &taste_core::environment::EnvironmentId::primary(),
                        crate::logview::LogKind::Ide,
                        lines.len(),
                    );
                    editor.append_log(
                        &taste_core::environment::EnvironmentId::primary(),
                        crate::logview::LogKind::Ide,
                        &lines,
                    );
                }
                // The Git log's the same way: its lines come from tokio
                // tasks, which have no window to tell.
                let (cursor, lines) = taste_core::git_log::since(git_log_cursor.get());
                git_log_cursor.set(cursor);
                if !lines.is_empty() {
                    log_activity.record(
                        &taste_core::environment::EnvironmentId::primary(),
                        crate::logview::LogKind::Git,
                        lines.len(),
                    );
                    editor.append_log(
                        &taste_core::environment::EnvironmentId::primary(),
                        crate::logview::LogKind::Git,
                        &lines,
                    );
                }
                // The Ports section: the selected environment's forwarded
                // ports, with what the last probe said. Every third tick,
                // the probe itself — one connect per port, off the thread.
                if probe_mode {
                    return; // the frames are posed (`seed_*_for_probe`)
                }
                let Some(filetree) = filetree_weak.upgrade() else {
                    return;
                };
                let env = filetree
                    .watching()
                    .unwrap_or_else(taste_core::environment::EnvironmentId::primary);
                // The Logs rows' badges: the query's hits in each log.
                {
                    let standing = search_for_tick.query();
                    let counts: Vec<usize> = if standing.is_empty() {
                        vec![0; crate::logview::LogKind::ALL.len()]
                    } else {
                        let count = |lines: Vec<String>| {
                            lines.iter().filter(|line| standing.matches(line)).count()
                        };
                        crate::logview::LogKind::ALL
                            .iter()
                            .map(|kind| match kind {
                                crate::logview::LogKind::Environment => environments
                                    .get(&env)
                                    .map(|s| count(s.logs_tail(5000)))
                                    .unwrap_or(0),
                                crate::logview::LogKind::Container => environments
                                    .get(&env)
                                    .map(|s| count(s.container_logs_tail(5000)))
                                    .unwrap_or(0),
                                crate::logview::LogKind::Vm => environments
                                    .vm_log_domain_for(&env)
                                    .map(|domain| count(environments.vm_log_tail(&domain, 5000)))
                                    .unwrap_or(0),
                                crate::logview::LogKind::Git => {
                                    count(taste_core::git_log::tail(2000))
                                }
                                crate::logview::LogKind::Ide => {
                                    count(taste_core::app_log::tail(2000))
                                }
                            })
                            .collect()
                    };
                    filetree.set_log_hits(&counts);
                    // ...and the Tasks rows': the query's hits in what each
                    // task's run has said.
                    let task_hits = if standing.is_empty() {
                        std::collections::HashMap::new()
                    } else {
                        filetree
                            .task_names()
                            .into_iter()
                            .map(|name| {
                                let hits = task_runs_for_tick
                                    .lines(&env, &name)
                                    .iter()
                                    .filter(|line| standing.matches(line))
                                    .count();
                                (name, hits)
                            })
                            .collect()
                    };
                    filetree.set_task_hits(task_hits);
                }
                // The Logs rows' sparklines: the selected environment's
                // logs, and the IDE's own under the primary.
                let primary = taste_core::environment::EnvironmentId::primary();
                let samples: Vec<_> = crate::logview::LogKind::ALL
                    .iter()
                    .map(|kind| {
                        log_activity.samples(
                            if kind.per_environment() {
                                &env
                            } else {
                                &primary
                            },
                            *kind,
                        )
                    })
                    .collect();
                filetree.set_log_activity(&samples);
                // ...and the Tasks rows': what each task's runs have said.
                let task_samples = filetree
                    .task_names()
                    .into_iter()
                    .map(|name| {
                        let samples = log_activity.task_samples(&env, &name);
                        (name, samples)
                    })
                    .collect();
                filetree.set_task_activity(task_samples);
                let specs = environments
                    .get(&env)
                    .map(|supervisor| supervisor.ports())
                    .unwrap_or_default();
                filetree.set_ports(port_rows(&specs, &env, &port_facts.borrow()));
                filetree.set_port_traffic(&environments.port_traffic(&env));
                let tick = ticks.get().wrapping_add(1);
                ticks.set(tick);
                if !tick.is_multiple_of(3) || specs.is_empty() {
                    return;
                }
                // Asked of the container, not of the host: the published
                // port answers from podman's forwarder whether or not
                // anything is behind it (`portview::PortState`), so one
                // look inside covers every port this environment forwards.
                // That trades N cheap connects for one `podman exec` every
                // third tick, for the selected environment alone and only
                // when it forwards anything — the price of an answer that
                // is true, paid off the main thread.
                let ports: Vec<(u16, u16)> =
                    specs.iter().map(|spec| (spec.port, spec.host)).collect();
                let exec = environments
                    .get(&env)
                    .map(|supervisor| supervisor.exec().clone());
                let filetree_weak = filetree_weak.clone();
                let editor = editor.clone();
                let port_facts = port_facts.clone();
                glib::spawn_future_local(async move {
                    let handle =
                        crate::runtime::runtime().spawn(crate::portview::states(exec, ports));
                    let Ok(results) = handle.await else { return };
                    {
                        use crate::portview::PortState;
                        let mut cache = port_facts.borrow_mut();
                        for (port, state) in &results {
                            let facts = cache.entry((env.clone(), *port)).or_default();
                            facts.state = Some(*state);
                            match state {
                                PortState::Listening => {}
                                // A listener on the container's loopback
                                // is still a process worth naming; what it
                                // has not got is an answer, because the
                                // published port resets before it is
                                // asked.
                                PortState::Loopback => {
                                    facts.server = None;
                                    facts.content_type = None;
                                }
                                // Nothing behind a closed port, whatever
                                // the last deep look said.
                                PortState::Nothing => {
                                    facts.process = None;
                                    facts.server = None;
                                    facts.content_type = None;
                                }
                            }
                        }
                    }
                    for (port, _) in &results {
                        if let Some(facts) = port_facts.borrow().get(&(env.clone(), *port)) {
                            editor.set_port_facts(&env, *port, facts);
                        }
                    }
                    if let Some(filetree) = filetree_weak.upgrade() {
                        filetree.set_ports(port_rows(&specs, &env, &port_facts.borrow()));
                    }
                });
            });
        }
    }

    // --- landing on a surface --------------------------------------------
    // Two things point here: a notification's default action, and a click
    // on a gadget row. Both mean the same thing — "take me to the thing
    // that wanted me" — so both go through one function, and the window
    // grows back to a size with panes in it first, because a surface you
    // cannot see is not somewhere you have landed.
    let restore_panes: std::rc::Rc<dyn Fn()> = {
        // Weak: this closure ends up owned by an application action, and
        // the application outlives the window.
        let weak = window.downgrade();
        std::rc::Rc::new(move || {
            let Some(window) = weak.upgrade() else { return };
            // GTK4 keeps default-width/height in step with the real size,
            // so this reads as "how big am I now". A maximized or tiled
            // window is never below the breakpoint and is left alone —
            // the compositor owns its size, not us.
            if crate::tabfamily::Rung::of_width(f64::from(window.default_width()))
                == crate::tabfamily::Rung::Gadget
            {
                window.set_default_size(
                    crate::gadget::RESTORED_WIDTH,
                    window.default_height().max(crate::gadget::RESTORED_HEIGHT),
                );
            }
            window.present();
        })
    };
    let route: std::rc::Rc<dyn Fn(&crate::notify::Surface)> = {
        let restore_panes = restore_panes.clone();
        let chats = chats.clone();
        let aim_for_notice = aim_panes.clone();
        std::rc::Rc::new(move |surface: &crate::notify::Surface| {
            restore_panes();
            match surface {
                // A notification can outlive the chat it came from — the
                // desktop keeps them, and hands the click back whenever.
                // Nothing found is nothing done, not a panic.
                crate::notify::Surface::Chat(key) => {
                    // A chat is reached by going to its environment —
                    // there is one selection, and this is a request to
                    // move it. Nothing found is nothing done: a
                    // notification can outlive the chat it came from.
                    if let Some(env) = chats.environment_for_key(key) {
                        aim_for_notice(Some(env));
                    }
                }
                // Both of the fleet-shaped notices land the same way: on
                // the environment, panes and all. There is nowhere else
                // for them to go now — the backlog row is what carries an
                // environment's light and its actions, and it is the row
                // the panes are aimed from, so "show me this environment"
                // and "select it" are the same gesture.
                crate::notify::Surface::Environment(env) => aim_for_notice(Some(env.clone())),
            }
        })
    };
    {
        // The application action a notification's default action names.
        // Application-scoped because that is the only scope the desktop
        // can activate when the app is not running.
        let action =
            gtk::gio::SimpleAction::new(crate::notify::ACTION, Some(glib::VariantTy::STRING));
        let route = route.clone();
        action.connect_activate(move |_, target| {
            let Some(surface) = target
                .and_then(glib::Variant::str)
                .and_then(crate::notify::Surface::parse)
            else {
                return; // a target from a stale or foreign notification
            };
            route(&surface);
        });
        app.add_action(&action);
    }
    {
        // Choosing an environment from a window that has no panes in it is
        // a request for the panes back. The gadget shows the environment
        // panel itself now, so the row's own hook is the one that fires —
        // it is re-registered here, wrapped, because `restore_panes` needs
        // the window and the window did not exist when it was first set.
        //
        // Safe to call unconditionally: `restore_panes` grows a window
        // that is below the breakpoint and leaves every other one alone.
        let restore = restore_panes.clone();
        let aim_for_panel = aim_panes.clone();
        filetree.set_on_open_environment(move |env| {
            restore();
            aim_for_panel(Some(env));
        });
        // ...and nothing equivalent for the backlog: a queue row no longer
        // aims the panes anywhere. Choosing an environment is the panel's
        // job, and it is the surface that says what each one is doing.
    }

    // --- the fleet, published --------------------------------------------
    // The fleet's rows as JSON, refreshed on every publish: what
    // `environment_list` answers with (see `orchestration.rs`).
    let fleet_rows = std::rc::Rc::new(std::cell::RefCell::new(
        serde_json::Value::Array(Vec::new()),
    ));

    // One assembly, three renderers. The console assembles (it is the one
    // that has the six sources in hand); gadget mode and the varlink
    // service take what comes out. A probe instance publishes to the card
    // but binds no socket: it is scaffolding, and stealing the real
    // window's socket is exactly the footprint it must not leave.
    let fleet_service = taste_fleetlink::FleetService::new(
        root.to_string_lossy().to_string(),
        taste_fleetlink::Snapshot::default(),
    );
    // ...and a window that does not supervise this folder does not answer
    // for it either. The socket path is derived from the folder, so the
    // other window is already bound there; the bind would refuse anyway,
    // and not attempting it keeps the log honest about why.
    if !probe_mode && supervising {
        let socket = taste_core::environment::fleet_socket_path(&root);
        let service = fleet_service.clone();
        runtime().spawn(async move {
            if let Err(e) = service.serve(socket).await {
                tracing::warn!("fleet service stopped: {e:#}");
            }
        });
    }
    {
        let workspace_name = root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "workspace".into());
        // Which window a desktop notification came from. gio ids are per
        // APPLICATION and every taste-ide window is the same application,
        // so without this two windows' notifications replace each other in
        // the shell — see `notify::notification_id`.
        let notify_scope = taste_core::environment::workspace_key(&root);
        let service = fleet_service.clone();
        // What has already been said, so it is not said twice. The bus is
        // coarse on purpose and the fleet republishes freely; only changes
        // are news, and the first sighting of anything is a baseline.
        let digest = std::cell::RefCell::new(crate::notify::Digest::default());
        // Weak tree: the hook is owned by the console, which the tree's
        // column is not, but a strong handle to a pane inside this closure
        // is a cycle waiting to happen either way.
        let filetree_for_notice = std::rc::Rc::downgrade(&filetree);
        let window_for_notice = window.downgrade();
        let fleet_cache = fleet_rows.clone();
        let filetree_for_strip = filetree.clone();
        console.set_on_fleet_changed(move |rows| {
            // The environment panel is a fifth renderer of the same rows:
            // its lights and its names come from the assembly, never from
            // a second read of podman and git.
            filetree_for_strip.set_fleet(rows);
            let snapshot = crate::fleet::snapshot(rows, &workspace_name);
            service.publish(snapshot.clone());
            // ...and the same rows, for the agents' environment_list. One
            // assembly, four renderers now; the tools read what the user
            // reads rather than a fifth derivation of podman and git.
            *fleet_cache.borrow_mut() = serde_json::to_value(&snapshot.rows)
                .unwrap_or_else(|_| serde_json::Value::Array(Vec::new()));

            // The two fleet-shaped notifications, decided off the same
            // rows every other surface renders — not off a second read of
            // podman and git.
            let (Some(window), Some(filetree)) =
                (window_for_notice.upgrade(), filetree_for_notice.upgrade())
            else {
                return;
            };
            let Some(app) = window.application() else {
                return;
            };
            let attention = crate::notify::Attention {
                window_active: window.is_active(),
                fleet_on_screen: filetree.backlog_on_screen(),
                // No chat moments come through here.
                chat_on_screen: false,
            };
            let mut digest = digest.borrow_mut();
            let mut moments: Vec<crate::notify::Moment> = Vec::new();
            for row in &snapshot.rows {
                let Ok(env) = taste_core::environment::EnvironmentId::parse(&row.environment)
                else {
                    continue;
                };
                if digest.environment_moved(&env, &row.state) && row.state == "failed" {
                    moments.push(crate::notify::Moment::BuildFailed {
                        env,
                        name: row.name.clone(),
                        message: row.detail.clone(),
                    });
                }
            }
            drop(digest);
            for moment in moments {
                if let Some(notice) = crate::notify::decide(&moment, &attention, &notify_scope) {
                    crate::notify::send(&app, &notice);
                }
            }
        });
        // What the whole fleet is spending out of, to the one place that
        // draws it: the chat, whose header carries the gauge beside the
        // context one and whose Utilization tab has the breakdown. One read
        // of the proxy, in the console, as with spend.
        let chats_for_pool = chats.clone();
        console.set_on_pool_changed(move |pool| {
            // Every conversation, not just the visible one — the pool is
            // the workspace's, and a chat switched to must not be a second
            // behind about it.
            chats_for_pool.set_pool(pool);
        });
        // The console already has rows; the hook was not there to hear
        // about them. This first pass is what primes the digest.
        console.republish_fleet();
    }
    {
        // The orchestrator's questions about other chats. The fleet
        // getter re-renders from the console's cached facts (no IO, no
        // podman call) so `environment_list` answers with what is on screen
        // rather than with whatever was last broadcast.
        let console = console.clone();
        let rows = fleet_rows.clone();
        let console_for_find = console.clone();
        let console_for_name = console.clone();
        let chats_for_find = chats.clone();
        crate::orchestration::attach(
            &workspace,
            chats.clone(),
            environments.clone(),
            std::rc::Rc::new(move || {
                console.republish_fleet();
                rows.borrow().clone()
            }),
            // `ide_find`'s inside half: the panes that hold scrollback and
            // transcripts answer, composed here.
            std::rc::Rc::new(move |query, scope| taste_core::orchestration::FoundInside {
                terminals: console_for_find.find_in_scrollback(query, scope),
                chats: chats_for_find.find_in_transcripts(query, scope),
            }),
            // `environment_create`'s name, recorded as a rename records one.
            std::rc::Rc::new(move |env, name| console_for_name.name_environment(env, Some(name))),
        );
    }

    // Debug harness: TASTE_MEASURE_MIN=1 prints every pane's minimum width
    // after first map, then quits. Minimums decide whether GNOME will tile
    // the window to half a screen, so keep them measurable.
    if std::env::var("TASTE_MEASURE_MIN").is_ok() {
        let report: Vec<(&str, gtk::Widget)> = vec![
            ("window", window.clone().upcast()),
            ("filetree", filetree.widget.clone().upcast()),
            ("center(editor+console)", center.clone().upcast()),
            ("editor", editor.widget.clone().upcast()),
            ("console", console.widget.clone().upcast()),
            ("chat", chats.widget.clone().upcast()),
            ("compose", compose.widget.clone().upcast()),
            // The gadget is a surface of its own, and its minimum is what a
            // 400px window is held to below the last breakpoint.
            ("gadget", gadget.widget.clone().upcast()),
        ];
        // ...and the dividers' ranges, which are what those minimums do to
        // a drag: a divider moves only between its two children's
        // minimums, so a pane whose minimum grows to its own width pins the
        // divider beside it (2026-11-09: a preview's text view held the
        // editor at its width, and the chat's divider could not move).
        let dividers: Vec<(&str, gtk::Paned)> = vec![
            ("flank|rest", outer.clone()),
            ("center|chat", center_and_chat.clone()),
            ("editor|console", center.clone()),
        ];
        let app = app.clone();
        window.connect_map(move |_| {
            let report = report.clone();
            let dividers = dividers.clone();
            let app = app.clone();
            // `TASTE_MEASURE_DELAY_MS` moves the moment: a minimum that
            // grows only after a probe view has posed itself (the gadget
            // taking the backlog, a tab opened after the first frame) is
            // invisible at 400ms and plain at 3000.
            let delay = std::env::var("TASTE_MEASURE_DELAY_MS")
                .ok()
                .and_then(|d| d.parse().ok())
                .unwrap_or(400);
            // TASTE_MEASURE_AXIS=height measures the other axis: a window
            // whose content asks for more height than the screen has
            // ("AdwToastOverlay exceeds AdwApplicationWindow height") is
            // this same audit, turned ninety degrees.
            let axis = match std::env::var("TASTE_MEASURE_AXIS").as_deref() {
                Ok("height") => gtk::Orientation::Vertical,
                _ => gtk::Orientation::Horizontal,
            };
            let axis_word = if axis == gtk::Orientation::Vertical {
                "min-height"
            } else {
                "min-width"
            };
            glib::timeout_add_local_once(std::time::Duration::from_millis(delay), move || {
                for (name, widget) in &report {
                    let (min, natural, _, _) = widget.measure(axis, -1);
                    println!("{axis_word} {name}: min={min} nat={natural}");
                }
                for (name, paned) in &dividers {
                    println!(
                        "divider {name}: at {} of {}, movable {}..{}",
                        paned.position(),
                        paned.width(),
                        paned.min_position(),
                        paned.max_position()
                    );
                }
                // ...and where each pane's number comes FROM. A pane's
                // minimum is a sum of somebody's floor plus a label that
                // does not ellipsize, and the only way to tell which is
                // which is to walk down and watch the number survive.
                // Every pane, not just the console: the flank's minimum is
                // in the same arithmetic that decides the breakpoints, and
                // it was only ever visible here by accident.
                // `TASTE_MEASURE_FLOOR` moves the reporting threshold.
                let floor: i32 = std::env::var("TASTE_MEASURE_FLOOR")
                    .ok()
                    .and_then(|f| f.parse().ok())
                    .unwrap_or(300);
                // TASTE_MEASURE_NAT=1 attributes the NATURAL width instead:
                // a window with no size of its own opens at its natural
                // width, so a wrapping label that reports its unwrapped
                // text as natural is what makes a fresh window 2000px wide.
                let natural = std::env::var("TASTE_MEASURE_NAT").is_ok();
                fn walk(
                    widget: &gtk::Widget,
                    depth: usize,
                    floor: i32,
                    natural: bool,
                    axis: gtk::Orientation,
                ) {
                    let (min, nat, _, _) = widget.measure(axis, -1);
                    let reported = if natural { nat } else { min };
                    if reported >= floor {
                        let name = widget.widget_name();
                        let label = widget
                            .downcast_ref::<gtk::Label>()
                            .map(|l| {
                                format!(" \"{}\"", l.text().chars().take(60).collect::<String>())
                            })
                            .unwrap_or_default();
                        println!(
                            "{}{} [{name}] min={min} nat={nat}{label}",
                            "  ".repeat(depth),
                            widget.type_().name()
                        );
                    }
                    if depth < 14 {
                        let mut child = widget.first_child();
                        while let Some(current) = child {
                            walk(&current, depth + 1, floor, natural, axis);
                            child = current.next_sibling();
                        }
                    }
                }
                for (name, widget) in &report {
                    if *name == "window" {
                        continue;
                    }
                    println!("--- {name}");
                    walk(widget, 0, floor, natural, axis);
                }
                app.quit();
            });
        });
    }

    // Debug harness: TASTE_PROBE_CHECK=1 exercises the agents' UI probe
    // (ide_screenshot / ide_widget_geometry) through the REAL channel and
    // responder after first map, writes the PNGs under /tmp, prints the
    // geometry, then quits. Runs headless under gtk4-broadwayd — see
    // build-aux/headless/broadway-client.py for the full recipe.
    if probe_mode {
        // Colors only show against text: without this the composer
        // screenshot is an empty wash whatever the theme does.
        // The one view name the whole block agrees on, read once.
        let view = std::env::var("TASTE_PROBE_VIEW").unwrap_or_default();
        // Where the panes are aimed, for this view. `watching` is the
        // shot that is about the principle — every pane one environment's
        // — so all of them are aimed together, each through its own
        // stand-in: calm-1 has no clone on this disk, so what is
        // fabricated is the aim, while the locks, the badge, the tint and
        // the scoping are the real ones.
        let probe_env = match view.as_str() {
            "watching" => "i-0007",
            // The coordinator is the primary's chat, so its view is home.
            "orchestrator" => "primary",
            // The review shots are of a published environment's work, so
            // the panes have to be aimed at one.
            "review" => "i-0002",
            // A review is read in the user's OWN checkout — that is where
            // published branches land — so this one stays home. The frame
            // says whose branch it is where it matters: the review list's
            // header, the tab's badge and the diff's comparison line.
            "review-diff" => "primary",
            _ => "primary",
        };
        // `TASTE_PROBE_CHAT=none` seeds NO chat, so the shot is of the
        // other face this pane has: an environment nobody has started an
        // agent in, and the invitation that is now the only way to start
        // one by hand.
        //
        // Seeding the chat is what binds it to `probe_env`, and it happens
        // before the transcript for a reason the permission card depends
        // on: that card names where an approval would land, and a card
        // built against an unbound chat cannot.
        if std::env::var("TASTE_PROBE_CHAT").as_deref() != Ok("none") {
            chats.seed_for_probe(probe_env);
        }
        if let Some(pane) = chats.selected() {
            // A half-typed follow-up while a turn is still running — which
            // is also why the send button reads "Queue" rather than "Send".
            compose.seed_for_probe("Also keep the Dirty filter's place while you are in there");
            // `TASTE_PROBE_DICTATING=1`: the words the microphone has heard
            // so far, dimmed and slanted in the box, which is the only way
            // to see that styling without a microphone and a model.
            if std::env::var("TASTE_PROBE_DICTATING").is_ok() {
                compose.seed_dictating_for_probe("and while you are at it check the gauge");
            }
            // Chips on the box: they wrap, and each one is removable.
            for label in ["filetree.rs:4136–4152", "ENVIRONMENTS.md"] {
                compose.add_attachment(
                    label.into(),
                    agent_client_protocol::v1::schema::ContentBlock::Text(
                        agent_client_protocol::v1::schema::TextContent::new("…"),
                    ),
                );
            }
            // ...and a picture among them, because an image chip is the one
            // that is drawn differently — a stamp of itself before its
            // name — and a fixture with no picture in it cannot show that.
            compose.add_attachment(
                "hillside.png".into(),
                agent_client_protocol::v1::schema::ContentBlock::Image(
                    agent_client_protocol::v1::schema::ImageContent::new(
                        PROBE_IMAGE.to_string(),
                        "image/png".to_string(),
                    ),
                ),
            );
            // A transcript with something in it: the plan/prompt/plan
            // sequence whose card count the geometry dump below is there to
            // check.
            pane.seed_transcript_for_probe();
            // ...and what the orchestrator looks like. The options shade
            // opens only for the view that is about the designation itself,
            // because the shade covers the transcript.
            if view == "orchestrator" {
                pane.seed_orchestrator_for_probe(true);
            }
            // The Utilization tab, which is two questions at once: how
            // much room is left in this conversation, and how much of the
            // subscription every conversation has left between them. The
            // second half is only ever as of the last turn, so the shot
            // has to show that it says so.
            //
            // The consolidated shots take the same numbers with the face
            // left closed: down there the utilization toggle is gone and
            // the only thing that can say a conversation is filling up is
            // the traffic dot on its grafted tab, so a frame of that rung
            // with an empty context window would be a frame of the one
            // state where the badge has nothing to draw.
            if view == "utilization" || view.starts_with("consolidated") {
                pane.seed_utilization_for_probe(view == "utilization");
            }
            // `TASTE_PROBE_CUSTOM=1`: this chat is Claude Code (Custom).
            // Orthogonal to the view, because what it changes is the
            // header's identity and its Plan slot, and the header is in
            // every one of them — the name says "(Custom)", the gauge is
            // gone, and the settings shade carries the server's row. Last,
            // so it has the final word over the pool the utilization
            // fixture just seeded.
            // `TASTE_PROBE_CREDENTIAL=work`: this project is provisioned
            // with a credential the user named, so the Plan slot carries
            // whose plan it is and the Utilization tab names the account.
            // Orthogonal to the view for the same reason the custom
            // fixture is — it changes one slot of a header every view has
            // — and before the custom one, which takes the Plan slot away
            // entirely and must have the last word.
            if let Ok(label) = std::env::var("TASTE_PROBE_CREDENTIAL") {
                if !label.is_empty() {
                    pane.seed_credential_for_probe(&label);
                }
            }
            if let Ok(custom) = std::env::var("TASTE_PROBE_CUSTOM") {
                pane.seed_custom_upstream_for_probe();
                if custom == "models" {
                    let pane = pane.clone();
                    glib::timeout_add_local_once(
                        std::time::Duration::from_millis(900),
                        move || {
                            pane.pose_custom_models_for_probe();
                        },
                    );
                }
            }
        }
        // What the file tree looks like aimed somewhere. TASTE_PROBE_VIEW
        // picks which of its multi-environment faces to shoot, because one
        // pane gets one screenshot: `watching` (the default — another
        // environment's checkout, the user's to work in, its container
        // running),
        // `review` (one environment's branch against the merge base), or
        // the views that leave it at home.
        // `seed_watching_for_probe` aims the TREE directly, and in the
        // running app nothing does that: `aim_panes` moves the tree, the
        // editor and the console together. Seeding only half of it shot a
        // window whose panel said `calm-1` while the console's environment
        // tab still showed `Personal`'s state and log — two surfaces
        // disagreeing about where the panes are, which is the exact
        // failure that deleting the console's second listing (and, later,
        // its own header) was meant to make impossible. `probe_env` is the
        // one answer all of them are aimed with.
        match view.as_str() {
            // The review face of this pane — one environment's branch of
            // record against the merge target, which is where the console's
            // Open Review aims it — is seeded after the first frame instead
            // (see `connect_map` below): the pane's opening status pass
            // settles its filter toggles, and entering a filter is one of
            // the ways out of a review, so a review aimed here is one the
            // pane has already left by the time anything is photographed.
            "review" | "review-diff" => {}
            // The views that are about the primary checkout leave the tree
            // aimed where it starts: watching is a second thing the tree
            // does, not the state it is normally in. That includes
            // `backlog`, whose whole subject is the panel at home:
            // untinted, with "Personal" the selected row.
            "hero" | "backlog" | "dirty" | "stashed" | "search" | "port" => {}
            view if view.starts_with("consolidated") => {}
            // After the window's own aim has landed: the file the pose
            // opens is the watched environment's, and opening it aims the
            // panes there through `aim_panes`, which finds no environment
            // behind a probe's id and draws the "has no environment" page
            // over a tree seeded any earlier.
            _ => {
                let filetree = filetree.clone();
                let env = probe_env.to_string();
                glib::timeout_add_local_once(std::time::Duration::from_millis(1500), move || {
                    filetree.seed_watching_for_probe(&env);
                });
            }
        }
        // The Dirty filter, on the checkout's own dirty files: the rows
        // with checkboxes, photographed beside the Logs and backlog rows so
        // the column's leading glyphs and text can be measured on one line.
        if view == "dirty" {
            filetree.seed_dirty_view_for_probe();
        }
        // `TASTE_PROBE_GITLOG=1`: the Git log's tab open on a few lines of a
        // clone, its progress bar drawn over itself as a terminal does, the
        // way the banner's Show Log button opens it.
        if std::env::var_os("TASTE_PROBE_GITLOG").is_some() {
            taste_core::git_log::note(
                "$ git submodule update --progress --init --recursive -- ext/lib (ext/lib)",
            );
            taste_core::git_log::push(&[
                "Cloning into 'ext/lib'...".to_string(),
                "remote: Enumerating objects: 2938, done.".to_string(),
                "Receiving objects:  10% (294/2938)\r".to_string(),
                "\rReceiving objects:  30% (882/2938)\r".to_string(),
                "\rReceiving objects:  42% (1234/2938), 3.1 MiB | 2.2 MiB/s\r".to_string(),
            ]);
            let open_log = open_log.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(1200), move || {
                open_log(
                    taste_core::environment::EnvironmentId::primary(),
                    crate::logview::LogKind::Git,
                );
            });
        }
        // The Stashed filter with two rows checked: Unstash and the held
        // trash on the pane.
        if view == "stashed" {
            filetree.seed_stashed_view_for_probe();
        }
        // `TASTE_PROBE_CHECKED=i-0002,i-0004`: rows marked for the
        // intervention bar. Checking is a hover gesture and a shot has no
        // pointer, so the state it leaves behind is what gets posed.
        if let Ok(ids) = std::env::var("TASTE_PROBE_CHECKED") {
            let ids: Vec<&str> = ids.split(',').filter(|id| !id.is_empty()).collect();
            filetree.backlog().seed_checked_for_probe(&ids);
        }
        // `TASTE_PROBE_HOLD=0.65`: the bar's Remove held that far towards
        // confirming, its icon given way to the completion ring — a hold
        // is a gesture, and a shot has no finger.
        if let Some(progress) = std::env::var("TASTE_PROBE_HOLD")
            .ok()
            .and_then(|value| value.parse::<f64>().ok())
        {
            filetree.backlog().seed_hold_for_probe(progress);
        }
        // `TASTE_PROBE_GUEST_FETCH=612/976`: the header's guest image
        // indicator posed that far into a fetch, in MiB — a download is a
        // minute of a machine's life and a shot has none of it.
        if let Ok(spec) = std::env::var("TASTE_PROBE_GUEST_FETCH") {
            if let Some((done, total)) = spec.split_once('/') {
                if let (Ok(done), Ok(total)) = (done.trim().parse(), total.trim().parse()) {
                    filetree.backlog().seed_guest_fetch_for_probe(done, total);
                }
            }
        }
        // `TASTE_PROBE_BACKLOG_FILTER=done`: the status filter posed on one
        // of its buttons, for the filtered list — and for the panel's
        // height, which the filter must leave alone.
        if let Ok(label) = std::env::var("TASTE_PROBE_BACKLOG_FILTER") {
            if !label.is_empty() {
                filetree.backlog().seed_status_filter_for_probe(&label);
            }
        }
        // An editor with code in it. "No Files Open" is an honest empty
        // state and a dishonest screenshot: the pane is the middle of the
        // window and every shot is of a session already under way.
        // Watching is mostly a set of refusals, and the editor's half of it
        // is the badged, read-only tab — so the view that is about watching
        // opens its file as one.
        if view == "watching" {
            editor.seed_watched_owner_for_probe(probe_env);
        }
        let probe_open = {
            let path = workspace.root().join(match view.as_str() {
                // The file the transcript is editing, so the shot reads as
                // one session rather than three unrelated panes.
                "hero" => "crates/taste-app/src/fleet.rs",
                _ => "crates/taste-app/src/filetree.rs",
            });
            path.exists().then(|| {
                // Opening now creates the tab; the jump is re-issued after
                // the first frame, because scrolling a view that has not
                // been realized yet lands on line 1 and stays there.
                editor.open_at(&path, Some(113));
                path
            })
        };
        // And a fleet with something in it: one row per environment is
        // what the console's detail now is. The console gets more of
        // the window than it normally has, because a fleet of one row is
        // not what the screenshot is for.
        // The whole fabricated fleet — four environments, plus the
        // primary, which is one under the panel's six-row ceiling, so the
        // list photographs full and not yet scrolling.
        //
        // It is not truncated for any view any more. It used to be, for the
        // console's own list; that list is gone, and a claim whose
        // environment has been truncated out of the fleet renders as "this
        // workspace no longer has it" — an honest rendering of a dishonest
        // fixture.
        console.seed_fleet_for_probe(4);
        // `TASTE_PROBE_NEW_ENVIRONMENT=1`: after the fleet seed, which it
        // adds to — an environment made with New environment in the list,
        // and New environment's name question open in the slot under it;
        // `=row` leaves the question shut, and any other value is typed
        // into its field.
        if let Ok(text) = std::env::var("TASTE_PROBE_NEW_ENVIRONMENT") {
            console.seed_new_environment_for_probe();
            if text != "row" {
                let entry = filetree.backlog().ask_environment_name();
                if text != "1" {
                    entry.set_text(&text);
                }
            }
        }
        // The subscription pool behind that fleet. A probe has no account
        // and never makes a request, so without this every shot would
        // show the honest empty state — which is worth having a shot of,
        // but not in the shots that are about everything else.
        console.seed_quota_for_probe();
        // ...and the console follows the panes, exactly as `aim_panes`
        // makes it. After the fleet seed, because the header reads the row.
        if let Ok(env) = taste_core::environment::EnvironmentId::parse(probe_env) {
            console.note_watching(&env);
        }
        // ...with a terminal in front. Aiming the panes stows the previous
        // environment's shells, and a strip that loses its selected page
        // hands the selection to Resources — which for a fabricated
        // environment is one row about the IDE's own container, and not
        // what any caption about this pane is describing.
        console.select_terminal_for_probe();
        // The fabricated environments' names, as the state file would hold
        // them, so every shot that frames the Environments panel reads as a
        // fleet rather than as a list of ids.
        console.seed_names_for_probe();
        // ...and the shot that is ABOUT the panel has a row's context menu
        // open on it: Open Review, Rename, and Nuke, which are what a row
        // does beyond the bar's buttons.
        if view == "backlog" {
            filetree.seed_backlog_actions_for_probe("i-0002");
        }
        // `TASTE_PROBE_REVEAL=1` holds F1 for the shot, every key's bubble
        // up; `=controller` holds the logo button instead.
        if let Ok(probe_reveal_kind) = std::env::var("TASTE_PROBE_REVEAL") {
            let reveal = reveal.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(300), move || {
                reveal.show(if probe_reveal_kind == "controller" {
                    crate::reveal::Kind::Controller
                } else {
                    crate::reveal::Kind::Keyboard
                });
            });
        }
        // The one query, posed: a word that is in file names, file contents,
        // definitions, the backlog and a branch, so every surface has
        // something to answer.
        if view == "search" {
            // `TASTE_PROBE_QUERY` poses another word; `TASTE_PROBE_MEANING=live`
            // leaves the meaning fixtures out so an existing index (a store
            // and manifest put under XDG_STATE_HOME, the model under
            // XDG_DATA_HOME) answers through the real path instead.
            let posed = std::env::var("TASTE_PROBE_QUERY").unwrap_or_else(|_| "gauge".into());
            search.seed_for_probe(&posed);
            // `TASTE_PROBE_STOP=ports` (a section's name) puts the Tab stop
            // there once the panes have answered, so the lit lozenge and an
            // empty section's lit banner can be looked at.
            //
            // Several, comma-separated, WALKS them in order — which is the
            // only way to pose what pressing Tab a few times leaves behind
            // (David, 2026-09-08: "if I just press tab a bunch this
            // happens"): each section the stop passes through has to give
            // its mark up, and one frame showing one stop cannot say that.
            if let Ok(stop) = std::env::var("TASTE_PROBE_STOP") {
                let walk: Vec<crate::search::Panel> = stop
                    .split(',')
                    .filter_map(|name| {
                        crate::search::Panel::ORDER
                            .into_iter()
                            .find(|panel| panel.label() == name.trim())
                    })
                    .collect();
                let last = walk.len().saturating_sub(1);
                for (nth, panel) in walk.into_iter().enumerate() {
                    let search = search.clone();
                    glib::timeout_add_local_once(
                        std::time::Duration::from_millis(300 + 60 * nth as u64),
                        move || {
                            search.jump_to_panel(panel);
                            // ...and one step into the last of them, so a
                            // frame shows a listing with the row it is ON
                            // selected. Tab then Down is the gesture; a
                            // stop with nothing selected cannot show what
                            // a selected row looks like.
                            if nth == last {
                                search.step(crate::search::Step::Next);
                            }
                        },
                    );
                }
            }
            let live = std::env::var("TASTE_PROBE_MEANING").as_deref() == Ok("live");
            if !live {
                // ...and what the semantic index would add: the gauge mid-build
                // beside the box, and three places found by meaning — one in
                // the file on screen, two elsewhere — so the frame shows both
                // the ≈ badges and the "By meaning" group. Fixtures, because
                // the probe builds no index (`semantic::Keeper` stands down
                // under TASTE_PROBE_CHECK).
                search.seed_indexing_for_probe();
                let hit = |rel: &str, start: u32, end: u32, score: f32, text: &str| {
                    crate::search::MeaningHit {
                        path: root.join(rel),
                        start_line: start,
                        end_line: end,
                        score,
                        text: text.to_string(),
                    }
                };
                let hits = vec![
                    hit(
                        "crates/taste-app/src/filetree.rs",
                        1171,
                        1210,
                        0.74,
                        "/// The header's count, gauge, and actions",
                    ),
                    hit(
                        "crates/taste-app/src/coordinator.rs",
                        1,
                        40,
                        0.72,
                        "//! The coordinator's tools and what they cost the allowance",
                    ),
                    hit(
                        "docs/ENVIRONMENTS.md",
                        1141,
                        1180,
                        0.69,
                        "Model choice per level is ACP session config",
                    ),
                ];
                filetree.set_meaning_hits(hits.clone());
                editor.set_meaning_hits(hits);
            }
        }
        // The tree's Logs and Ports sections have rows in every frame; the
        // `port` view is the port tab itself, on its REST face, at work.
        // `TASTE_PROBE_PORTS=none` leaves the Ports section empty, for its
        // ghost row.
        if std::env::var("TASTE_PROBE_PORTS").ok().as_deref() != Some("none") {
            filetree.seed_ports_for_probe(port_state_for_probe());
        }
        filetree.seed_log_activity_for_probe();
        filetree.drop_for_probe();
        // `TASTE_PROBE_EXPAND=<folder>`: that folder of the tree expanded,
        // and the longest the main thread went without a turn printed.
        if let Ok(folder) = std::env::var("TASTE_PROBE_EXPAND") {
            filetree.expand_bench_for_probe(PathBuf::from(folder));
        }
        // `TASTE_PROBE_TASKS=none` leaves the Tasks section empty, for its
        // ghost row alone.
        if std::env::var("TASTE_PROBE_TASKS").ok().as_deref() != Some("none") {
            filetree.seed_tasks_for_probe();
        }
        // `TASTE_PROBE_TASKS=adhoc`: an agent's ad hoc runs above them —
        // a command running and a watch that ended — on the board itself,
        // so the rows are the ones a real run draws.
        if std::env::var("TASTE_PROBE_TASKS").as_deref() == Ok("adhoc") {
            use taste_core::tasks::Adhoc;
            let primary = taste_core::environment::EnvironmentId::primary();
            let board = &workspace.tasks;
            let deploy = Adhoc::Watch {
                output: "tail -n +1 -f /var/log/deploy.log".into(),
                wait: Some("tail --pid=4120 -f /dev/null".into()),
                description: "Watch the staging deploy".into(),
                until: None,
                failed_if: None,
            };
            board.begin_external(&primary, "b7c41e09", deploy.header(), Some(deploy));
            board.external_lines(&primary, "b7c41e09", &["deploy: rolled out 3/3".into()]);
            board.end_external(&primary, "b7c41e09", Some(0));
            std::thread::sleep(std::time::Duration::from_millis(2));
            // Several lines, as an agent writes a command that sets up
            // before it runs: the row draws them as one.
            let build = Adhoc::Command {
                command: "cd /workspaces/taste-ide\nexport CARGO_BUILD_JOBS=8\n\
                          cargo build --workspace --release"
                    .into(),
                description: "Build the release".into(),
            };
            board.begin_external(&primary, "b3f9a2c1", build.header(), Some(build));
            // Colour and a progress line, as cargo prints them: the row says
            // what the build last said, plain, and never wraps it.
            board.external_lines(
                &primary,
                "b3f9a2c1",
                &[
                    "   Compiling taste-core v0.1.0 (/workspaces/taste-ide/crates/taste-core)".into(),
                    "\u{1b}[1;32m   Compiling\u{1b}[0m taste-app v0.1.0 (/workspaces/taste-ide/crates/taste-app) \
                     with a path long enough to need an ellipsis at the row's width"
                        .into(),
                    "".into(),
                ],
            );
            // Ages a real afternoon has: the watch took three minutes and
            // ended a while ago, the build has been at it for twelve.
            let min = |m: u64| std::time::Duration::from_secs(m * 60);
            board.backdate_for_probe(&primary, "b7c41e09", min(25), Some(min(22)));
            board.backdate_for_probe(&primary, "b3f9a2c1", min(12), None);
            // Before the window listens to the bus, so said here.
            filetree.set_adhoc_tasks(board.adhoc_runs(&primary));
        }
        // `task`: a task's output in front, its row lit in the section.
        // After the probe's file has loaded — a file's tab is selected when
        // its read lands — so the task is the tab in front for the shot.
        if view == "task" {
            let editor = editor.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(1200), move || {
                let primary = taste_core::environment::EnvironmentId::primary();
                // `TASTE_PROBE_TASKS=failed`: the seeded task whose run
                // failed, its tab wearing the Prompt Agent that hands the
                // output to the agent.
                if std::env::var("TASTE_PROBE_TASKS").as_deref() == Ok("failed") {
                    editor.open_task(
                        &primary,
                        "dev:init",
                        None,
                        [
                            "$ task dev:init",
                            "\u{1b}[32mtask: [dev:init] go run ./cmd/seed --db $DATABASE_URL\u{1b}[0m",
                            "seed: connecting to postgres://localhost:5432/dev",
                            "seed: dial tcp 127.0.0.1:5432: connect: connection refused",
                            "exit status 1",
                            "\u{1b}[31mtask: Failed to run task \"dev:init\": exit status 1\u{1b}[0m",
                            "— failed (exit 201) —",
                        ]
                        .map(str::to_string)
                        .to_vec(),
                    );
                    editor.set_task_failed(&primary, "dev:init", true);
                    return;
                }
                editor.open_task(
                    &primary,
                    "build",
                    None,
                    // As a run in a terminal prints them: Task's own line
                    // and cargo's in their colours (`resolve_in_terminal`).
                    [
                        "$ task build",
                        "\u{1b}[32mtask: [build] cargo build --workspace\u{1b}[0m",
                        "\u{1b}[1m\u{1b}[92m   Compiling\u{1b}[0m taste-core v0.1.0",
                        "\u{1b}[1m\u{1b}[33mwarning\u{1b}[0m\u{1b}[1m: unused variable: `row`\u{1b}[0m",
                        "\u{1b}[1m\u{1b}[92m    Finished\u{1b}[0m `dev` profile [unoptimized + debuginfo] \
                         target(s) in 41.2s",
                        "— done —",
                    ]
                    .map(str::to_string)
                    .to_vec(),
                );
            });
        }
        if view == "port" {
            let primary = taste_core::environment::EnvironmentId::primary();
            editor.open_port(
                &primary,
                taste_devcontainer::config::PortSpec {
                    port: 3000,
                    host: 3000,
                    service: None,
                    label: Some("App".into()),
                    protocol: None,
                },
                // The two the Ports section is posed with
                // (`FileTree::seed_ports_for_probe`).
                vec![3000, 5432],
                PortFacts::default(),
            );
            editor.seed_port_for_probe(&primary, 3000, port_state_for_probe());
        }
        // Pane geometry, per view. A probe window is smaller than a real one
        // and the panes' natural sizes do not divide it the way a person
        // would, so each shot says what it is of: the hero balances all four,
        // the fleet view gives the console the room a fleet needs to be a
        // list rather than a row and a half.
        // Editor/console split. The console is the fleet view here, and a
        // fleet of one visible row is not what that shot is for, so the
        // fleet view gives it the height a list needs; the hero keeps the
        // editor dominant and still clears three rows.
        center.set_position(match view.as_str() {
            // The review DIFF shot is of the editor: the comparison bar,
            // the judgment row under it, the badged tab and the hunks. That
            // wants the height, and the console has nothing to say about a
            // review any more.
            "review-diff" => 560,
            // The review LIST is the flank's, and the editor beside it is
            // where the reading happens; the console keeps a strip, because
            // the reviewed environment is a stopped one with no terminals
            // to show and half a frame of that says nothing.
            "review" => 600,
            // The console used to be handed the height a LIST needs,
            // because it listed every environment. It does not any more —
            // the backlog enumerates them and the console is the machine
            // room — so the editor takes the room back rather than the
            // shot framing an empty half-pane.
            "hero" => 430,
            // The port tab is the editor's: a request, a schema and a
            // response want the height.
            "port" => 600,
            _ => 300,
        });
        // The horizontal dividers are deliberately NOT set: the tree's width
        // follows its own git columns and the chat pane has a minimum it
        // clips below, so a hand-picked position is a guess that goes wrong
        // the moment either changes. Letting the panes take their natural
        // widths is what a real window does anyway.
        // TASTE_PROBE_VIEW=gadget shrinks the window past the breakpoint
        // instead of forcing the stack's child, so what the screenshot
        // shows is the real transition and not a pose of it.
        let gadget_probe = view == "gadget";
        // The Environments shot and the Dirty one are of the same pane, and
        // want the same targets and the same geometry.
        let backlog_probe = view == "backlog" || view == "dirty";
        let review_probe = view == "review";
        let review_diff_probe = view == "review-diff";
        // The middle rung, shot at a real width rather than posed: the
        // window is made narrow enough to trip the breakpoint, and what
        // the frame shows is the transition the breakpoint actually
        // performs.
        // Two frames of the one strip, because it carries two families
        // and a tab shows one of them: `consolidated` is posed on the
        // chat, `consolidated-console` on the environment's sections,
        // where the environment tab's own content — state, actions, review
        // banner, log — is what the frame has to show.
        let consolidated_probe = view.starts_with("consolidated");
        // The utilization shot is of one pane, like the panel's own: a
        // window shot at this size cannot be read, and what has to be
        // legible here is a list of sentences.
        let utilization_probe = view == "utilization";
        if utilization_probe {
            center_and_chat.set_shrink_start_child(true);
            center_and_chat.set_position(180);
        }
        if gadget_probe {
            // Tall enough for the panels and no taller: the point of the
            // gadget is a window with nothing spare in it.
            window.set_default_size(400, 500);
        }
        if consolidated_probe {
            // Between the two breakpoints: below CONSOLIDATED_MAX_WIDTH_SP
            // so the chat and the console become tabs, and well clear of
            // GADGET_MAX_WIDTH_SP so every pane stays where it is.
            //
            // Inside the band rather than at the top of it: this used to be
            // shot at 955 because the centre ran off the right edge and a
            // wider frame lost less of it (`chat_column` has the
            // measurements). It fits now, so the shot can sit where the
            // rung is actually used — a window beside a browser — and 900
            // still clears the floor the three panes' own minimums put
            // under it (see the note on CONSOLIDATED_MAX_WIDTH_SP). 800
            // tall because the flank's own minimum — its three sections and
            // the backlog's rows — is 787 with the header bar, and a shorter
            // frame clips whatever sits at the centre's foot, which since
            // the composer moved there at this rung is the composer.
            window.set_default_size(900, 800);
        }
        // ...and any view can be posed at a width of the caller's choosing.
        // A breakpoint's rung is a BAND, not a width: what fits at 955 can
        // still run off the edge at 600, so checking one is walking it, and
        // a geometry dump at a single point in it proves nothing about the
        // rest. Probe-only, and unset in every recipe that takes a shot.
        if let Some(width) = std::env::var("TASTE_PROBE_WIDTH")
            .ok()
            .and_then(|w| w.parse::<i32>().ok())
        {
            let height = std::env::var("TASTE_PROBE_HEIGHT")
                .ok()
                .and_then(|h| h.parse::<i32>().ok())
                .unwrap_or_else(|| window.default_height());
            window.set_default_size(width, height);
        }
        // The orchestrator view is about the chat pane's own controls and
        // its tab strip, so it gets most of the width — by moving the
        // divider rather than by growing a window the display may not grant.
        if view == "orchestrator" {
            // Shrink first: the divider will not pass the editor+console
            // minimum otherwise, which is what pins the chat pane to its
            // own minimum in this harness.
            center_and_chat.set_shrink_start_child(true);
            center_and_chat.set_position(180);
        }
        let ui = workspace.ui.clone();
        let app = app.clone();
        let editor_for_probe = editor.clone();
        let console_for_probe = console.clone();
        let view_for_open = view.clone();
        let filetree_for_probe = filetree.clone();
        let chats_for_probe = chats.clone();
        let outer_for_probe = outer.clone();
        let compose_for_typing = compose.clone();
        // The panes whose right edges have to land inside the frame, in the
        // order they sit in: see the fit check after the geometry dump.
        //
        // The chat column is in this list because it is the pane that was
        // reported clipped and the one this check was blind to: it sits at
        // the END of the row, which is where an overflowing layout puts its
        // overflow, so leaving it out checked every pane except the only one
        // that could fail.
        let panes_for_fit: Vec<(&'static str, gtk::Widget)> = vec![
            ("filetree", filetree.widget.clone().upcast()),
            ("editor", editor.widget.clone().upcast()),
            ("console", console.widget.clone().upcast()),
            ("chat", chats.widget.clone().upcast()),
            ("compose", compose.widget.clone().upcast()),
        ];
        // `TASTE_PROBE_WALK=520-1500[:25]` walks the ladder instead of
        // shooting a view — see `width_walk`. It installs its own handler,
        // and the screenshot handler below stands down.
        let walking = std::env::var("TASTE_PROBE_WALK").ok();
        if let Some(spec) = &walking {
            width_walk(
                &window,
                panes_for_fit.clone(),
                outer.clone().upcast(),
                ladder_thresholds.clone(),
                spec,
                &app,
            );
        }
        let walking = walking.is_some();
        window.connect_map(move |window| {
            if walking {
                return; // the walk owns this window's size
            }
            let window = window.clone();
            let panes_for_fit = panes_for_fit.clone();
            let ui = ui.clone();
            let app = app.clone();
            let probe_open = probe_open.clone();
            let editor_for_probe = editor_for_probe.clone();
            let console_for_probe = console_for_probe.clone();
            let view_for_open = view_for_open.clone();
            let filetree_for_probe = filetree_for_probe.clone();
            let chats_for_probe = chats_for_probe.clone();
            let outer_for_probe = outer_for_probe.clone();
            let compose_for_typing = compose_for_typing.clone();
            // Nothing to open: the panel is permanent, which is the whole
            // point of the shot. It gets fabricated activity instead, so
            // the sparklines have five minutes of history a two-second-old
            // probe window could not have earned — in EVERY view that
            // frames the panel, not just the one that is about it. The
            // hero's panel drawn from a three-second-old process is three
            // rows and one tick, which photographs a feature in its
            // degenerate state; the fleet, the transcript and the agent
            // terminal beside it are fabricated for exactly this reason.
            {
                use crate::backlog::Shape;
                filetree_for_probe.seed_activity_for_probe(&[
                    // The user's own checkout: they have been editing, so
                    // it is alive but not the busiest thing on screen.
                    ("primary", Shape::Editing),
                    // An agent mid-task in a container that is up.
                    ("i-0007", Shape::Working),
                    // A container building: a burst per step, gaps between.
                    ("i-0005", Shape::Building),
                    // Stopped, and therefore silent. The row that proves a
                    // sparkline can be honestly empty.
                    ("i-0002", Shape::Silent),
                    // Up, and stopped on a question. It used to draw the
                    // same busy shape as calm-1, which made the panel two
                    // identical lines and left the hardest case — a row
                    // with almost nothing in it — out of every frame.
                    // Waiting is what the row's amber dot already says.
                    ("i-0004", Shape::Waiting),
                ]);
            }
            // `TASTE_PROBE_ROUNDTRIP=1`: pose the view at its width, let
            // the rung apply, then grow the window back and shoot THAT.
            //
            // "Stretch back to the IDE, nothing rearranged" is a
            // commitment, and the only way to check it is to make the trip:
            // the panes have to come back as panes, the chat's toggle strip
            // has to return, the console's tabs have to come home to their
            // own strip with the section the user was reading still
            // selected, and a half-typed prompt has to still be half-typed.
            // Early, so there are seconds of frames after the resize rather
            // than one — a window shot immediately after an X11 resize is a
            // paintable that has not been drawn into yet, which photographs
            // as a uniform slab.
            //
            // `=WxH` makes the trip to that size instead, which is how a
            // shrink across a rung gets posed — a window snapped to half a
            // 1920 screen lands on the consolidated rung's 960 exactly.
            if let Ok(trip) = std::env::var("TASTE_PROBE_ROUNDTRIP") {
                let (width, height) = trip
                    .split_once('x')
                    .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
                    .unwrap_or((1440, 900));
                let w = window.clone();
                glib::timeout_add_local_once(std::time::Duration::from_millis(200), move || {
                    w.set_default_size(width, height)
                });
            }
            // Long enough for the FIRST frame, not just for the jump. On a
            // workspace with real git state the tree's index build pushes
            // that frame past a second, and WidgetPaintable serves the last
            // frame DRAWN — so a shot taken too early is not an error the
            // retry loop can see, it is a uniform slab of window background.
            // Generous rather than tight on purpose: this budget is only
            // ever spent by a harness that is about to quit, and at 1800ms
            // the hero came back blank about one run in three.
            glib::timeout_add_local_once(std::time::Duration::from_millis(2600), move || {
                // Once frames have rendered, the jump lands where it was
                // asked to: re-issuing on an already-open page only scrolls
                // it, and a view that has never been laid out scrolls to
                // line 1 and stays there.
                // The port view keeps its port tab in front: the file is
                // there to show a port tab is a tab among files, not to be
                // what the frame is of.
                if let Some(path) =
                    probe_open.filter(|_| view_for_open != "port" && view_for_open != "task")
                {
                    editor_for_probe.open_at(&path, Some(113));
                }
                // `TASTE_PROBE_PREVIEW=<markdown file>`: that file, on its
                // preview face, in front — for the rendering a preview
                // does, pictures included, which no other fixture poses.
                // Relative to the directory the probe was started in.
                if let Some(preview) = std::env::var_os("TASTE_PROBE_PREVIEW") {
                    let path = std::env::current_dir().unwrap_or_default().join(preview);
                    editor_for_probe.open_preview_for_probe(path);
                }
                // `TASTE_PROBE_DROP`: the tabs open once the drops are done,
                // which say whether they followed what moved.
                if let Ok(spec) = std::env::var("TASTE_PROBE_DROP") {
                    let editor = editor_for_probe.clone();
                    let after = 4000 + 1500 * (spec.split(',').count() as u64 + 1);
                    glib::timeout_add_local_once(
                        std::time::Duration::from_millis(after),
                        move || println!("probe drop: open {:?}", editor.open_paths_for_probe()),
                    );
                }
                // `TASTE_PROBE_LINK=<path#fragment>`: a reference opened as
                // a clicked link opens it (`taste_core::anchor`), and for a
                // PDF the page in view printed once it is up, for a
                // Markdown document the line asked for and what its preview
                // shows. Several, comma-separated, open three seconds apart,
                // which is how a line asked of a tab already open is posed.
                if let Ok(spec) = std::env::var("TASTE_PROBE_LINK") {
                    for (index, link) in spec.split(',').enumerate() {
                        let editor = editor_for_probe.clone();
                        let link = link.to_string();
                        glib::timeout_add_local_once(
                            std::time::Duration::from_millis(3000 * index as u64),
                            move || {
                                let (path, at) = taste_core::anchor::split_reference(&link);
                                let path = std::env::current_dir().unwrap_or_default().join(path);
                                let line = at.and_then(taste_core::anchor::Anchor::line);
                                editor.open_anchored(&path, at);
                                editor.say_page_for_probe(line);
                            },
                        );
                    }
                }
                if view_for_open == "port" {
                    editor_for_probe.select_port_for_probe(
                        &taste_core::environment::EnvironmentId::primary(),
                        3000,
                    );
                }
                // The search frame shows a hit selected and highlighted in
                // the file: step once the re-open above has re-listed.
                if view_for_open == "search" {
                    let editor = editor_for_probe.clone();
                    glib::timeout_add_local_once(
                        std::time::Duration::from_millis(200),
                        move || {
                            editor.step_results();
                        },
                    );
                }
                // ...and, for the shot that is about consolidation, the
                // chat tab in front. Opening the file above selected its
                // own tab, and a frame of the editor with a small unopened
                // icon beside it does not show what the icon IS.
                if view_for_open.starts_with("consolidated") {
                    if view_for_open == "consolidated-console" {
                        // The console family is [resources] [user shell]
                        // [agent terminal] at this rung as at every other,
                        // and the LAST of them is what the frame is judged
                        // on: the agent's terminal, marked exited, with its
                        // output still on screen. That is the fact this
                        // rung has to get right — a grafted page keeps
                        // everything it had — and Resources on a
                        // fabricated environment is an honest empty state
                        // and a poor frame. `TASTE_PROBE_RESOURCES=vm`
                        // poses the Resources list instead, as a workspace
                        // on a VM has it, for the hierarchy it draws.
                        if std::env::var_os("TASTE_PROBE_RESOURCES").is_some() {
                            console_for_probe.seed_resources_for_probe();
                            editor_for_probe.select_console_tab(0);
                        } else {
                            for offset in [2, 1, 0] {
                                if editor_for_probe.select_console_tab(offset) {
                                    break;
                                }
                            }
                        }
                    } else {
                        editor_for_probe.select_chat_tab();
                    }
                    // ...and the flank at the width it has at full size.
                    // Set here rather than at build time: a GtkPaned
                    // position asked for before the children are realized
                    // is recomputed from their natural sizes on the first
                    // allocation, which in a 900px window hands the flank
                    // nearly half the frame and pushes the tabbed area off
                    // the right edge. The point of the shot is that the
                    // flank is UNCHANGED and the middle gained the chat
                    // column's room.
                    // (This said 280 and was clamped up to the flank's
                    // minimum, which is how it ever matched the hero.)
                    outer_for_probe.set_position(FLANK_OPENING_WIDTH);
                }
                // The review is aimed HERE, not with the other seeds: the
                // pane's first status pass settles its filter toggles, and
                // entering a filter is one of the ways out of a review — so
                // a review opened before that lands is a review the pane
                // has already left by the time anything is photographed.
                if view_for_open == "review" || view_for_open == "review-diff" {
                    filetree_for_probe.seed_review_for_probe("agents/i-0002", "main");
                }
                // The hero frame also proves a rebuild keeps an open
                // folder open: `crates` is expanded the way a click does
                // it, then the tree is rebuilt the way a file change does
                // it, and the shot 700ms on shows whether it is still open.
                // Every rebuild used to start from a collapsed model. (It
                // rode the `fleet` view until that view's subject — the
                // console's environment detail — was dissolved.)
                if view_for_open == "hero" {
                    filetree_for_probe.expand_for_probe("crates");
                    let filetree = filetree_for_probe.clone();
                    glib::timeout_add_local_once(
                        std::time::Duration::from_millis(300),
                        move || {
                            filetree.refresh_tree();
                        },
                    );
                }
                // ...and the diff one of its rows opens, in front, because
                // the file tab opened above took the selection.
                if view_for_open == "review-diff" {
                    editor_for_probe.open_review_diff(
                        std::path::Path::new("crates/taste-app/src/fleet.rs"),
                        "agents/i-0002",
                        "main",
                    );
                }
                // The page a chat step opens whole onto (`TASTE_PROBE_DOC`),
                // in front for the same reason.
                if std::env::var("TASTE_PROBE_DOC").as_deref() == Ok("source") {
                    editor_for_probe.open_documents_on_source();
                }
                if let Some(pane) = chats_for_probe.selected() {
                    pane.open_probe_document();
                }
                // `TASTE_PROBE_TYPE=<text>` types into Dispatch instead of
                // shooting anything. This is the reproduction for the
                // `gdk_popup_present: assertion 'width > 0' failed` CRITICAL
                // (i-0023): run it under `G_DEBUG=fatal-criticals` and the
                // assertion becomes an abort a script can fail on, rather
                // than a line in a log nobody reads.
                //
                // The chat's slash commands go on the box first, because the
                // completion is what the popup belongs to and a box with no
                // commands behind it never opens one.
                // `TASTE_PROBE_PASTE=<text>` pastes it instead, through the
                // clipboard, and is shot the same way.
                if let Ok(text) = std::env::var("TASTE_PROBE_TYPE")
                    .or_else(|_| std::env::var("TASTE_PROBE_PASTE"))
                {
                    if let Some(pane) = chats_for_probe.selected() {
                        let provider = pane.command_provider();
                        provider.set_commands(
                            ["compact", "context", "clear", "review", "resume"]
                                .into_iter()
                                .map(|name| crate::command_completion::Command {
                                    name: name.to_string(),
                                    description: format!("the {name} command"),
                                })
                                .collect(),
                        );
                        compose_for_typing.set_command_provider(Some(provider));
                    }
                    let per_char = std::env::var("TASTE_PROBE_TYPE_MS")
                        .ok()
                        .and_then(|ms| ms.parse().ok())
                        .unwrap_or(60);
                    let app = app.clone();
                    let ui = ui.clone();
                    compose_for_typing.type_for_probe(
                        &text,
                        std::time::Duration::from_millis(per_char),
                        move || {
                            let app = app.clone();
                            let ui = ui.clone();
                            // A last few frames after the final keystroke:
                            // the popup is presented on its own frame clock,
                            // so quitting on the keystroke itself would quit
                            // before the frame that fails.
                            glib::timeout_add_local_once(
                                std::time::Duration::from_millis(800),
                                move || {
                                    // ...then what typing LEFT: the composer's
                                    // frame and geometry after the last
                                    // keystroke, which a seeded box cannot
                                    // pose — a field that grew by less than a
                                    // line and scrolled its first line up did
                                    // so only on the way there (David,
                                    // 2026-09-16: "As soon as it wraps to a
                                    // second line, the box should increase in
                                    // height exactly one line of text").
                                    glib::spawn_future_local(async move {
                                        use taste_core::ui_probe::{UiReply, UiRequest};
                                        if let Ok(UiReply::Screenshot { png, .. }) = ui
                                            .request(UiRequest::Screenshot {
                                                target: "compose".into(),
                                            })
                                            .await
                                        {
                                            let _ = std::fs::write("/tmp/probe-compose.png", &png);
                                        }
                                        if let Ok(UiReply::Geometry(value)) = ui
                                            .request(UiRequest::Geometry {
                                                target: "compose".into(),
                                            })
                                            .await
                                        {
                                            println!(
                                                "geometry compose:\n{}",
                                                serde_json::to_string_pretty(&value)
                                                    .unwrap_or_default()
                                            );
                                        }
                                        println!("typed: no assertion failed");
                                        app.quit();
                                    });
                                },
                            );
                        },
                    );
                    return;
                }
                glib::spawn_future_local(async move {
                    use taste_core::ui_probe::{UiReply, UiRequest};
                    // Let the jump above land before anything is shot.
                    // `TASTE_PROBE_DELAY_MS` waits longer for a pose whose
                    // answer comes off another thread (a live index).
                    let delay = std::env::var("TASTE_PROBE_DELAY_MS")
                        .ok()
                        .and_then(|ms| ms.parse().ok())
                        .unwrap_or(700);
                    glib::timeout_future(std::time::Duration::from_millis(delay)).await;
                    let targets: &[&str] = if gadget_probe {
                        // One window, one layout: below the breakpoint
                        // there are no panes to shoot.
                        &["window", "gadget"]
                    } else if backlog_probe {
                        &[
                            "filetree",
                            "filetree.backlog",
                            "filetree.backlog-menu",
                            "compose",
                        ]
                    } else if consolidated_probe {
                        // The whole window: the point of this one is what
                        // the LAYOUT does, and a pane out of it says
                        // nothing about that.
                        &["window"]
                    } else if review_probe {
                        // The flank, where the review's file list is, and
                        // the window — because the backlog row's accent
                        // rail on the same environment is the other half of
                        // it. Nothing about a review is in the console.
                        &["window", "filetree"]
                    } else if review_diff_probe {
                        // The whole window: the review list in the flank
                        // and the diff it opened are one gesture, and the
                        // editor alone would not show where the tab came
                        // from.
                        &["window", "editor"]
                    } else if utilization_probe {
                        &["chat"]
                    } else if std::env::var("TASTE_PROBE_CUSTOM").as_deref() == Ok("models") {
                        // The chooser is a popover, its own surface.
                        &["window", "window.custom-models"]
                    } else if std::env::var("TASTE_PROBE_CARD").is_ok() {
                        // The card on its own, the commit detail beside it
                        // (`push:detail`), the pane it hangs from, and the
                        // window, where the two cards stand side by side.
                        &[
                            "window",
                            "filetree",
                            "window.sync-card",
                            "window.commit-card",
                            "window.loss-card",
                        ]
                    } else if std::env::var("TASTE_PROBE_TASKMENU").is_ok() {
                        // A file row's menu, its Run Task section among
                        // the rest: a popover, its own surface.
                        &["window", "filetree", "window.row-menu"]
                    } else if std::env::var("TASTE_PROBE_AUTHOR").as_deref() == Ok("menu") {
                        // The author banner's save menu: a popover, its own
                        // surface.
                        &["window", "window.author-menu"]
                    } else if std::env::var("TASTE_PROBE_BRANCHES").is_ok() {
                        // The branch switcher, opened by the file tree once
                        // its branches are read: a popover, its own surface.
                        &["window", "window.branch-menu"]
                    } else if std::env::var("TASTE_PROBE_PORT_PASSKEYS").is_ok() {
                        // The passkey menu: a popover, its own surface.
                        &["window", "window.passkey-menu"]
                    } else if std::env::var("TASTE_PROBE_PORT_PROBLEMS").is_ok() {
                        // The port browser's problem list: a popover, its
                        // own surface.
                        &["window", "window.port-problems"]
                    } else if std::env::var("TASTE_PROBE_PRESENTING").is_ok() {
                        // The popover is its own surface, shot beside the
                        // window.
                        &["window", "window.presentation-menu"]
                    } else if std::env::var("TASTE_PROBE_SYNC").is_ok() {
                        // The popover is its own surface, so it is shot as
                        // a target of its own beside the window.
                        &["window", "window.sync-transfers"]
                    } else {
                        &[
                            "window",
                            "chat",
                            "compose",
                            "filetree",
                            // The console on its own: the window shot is
                            // too small to read a tab or a resource row in.
                            "console",
                            "no-such-pane",
                        ]
                    };
                    for target in targets.iter().copied() {
                        // "Not drawn yet" is timing, not failure: retry the
                        // way an agent would, briefly.
                        for attempt in 0..10 {
                            let request = UiRequest::Screenshot {
                                target: target.into(),
                            };
                            match ui.request(request).await {
                                Ok(UiReply::Screenshot { png, width, height }) => {
                                    let path =
                                        format!("/tmp/probe-{}.png", target.replace('.', "-"));
                                    let _ = std::fs::write(&path, &png);
                                    println!(
                                        "screenshot {target}: {width}x{height}, {} bytes -> {path}",
                                        png.len()
                                    );
                                    break;
                                }
                                Ok(UiReply::Error(e)) if e.contains("not been drawn") => {
                                    if attempt == 9 {
                                        println!("screenshot {target}: ERROR {e}");
                                    } else {
                                        glib::timeout_future(std::time::Duration::from_millis(500))
                                            .await;
                                        continue;
                                    }
                                }
                                Ok(UiReply::Error(e)) => {
                                    println!("screenshot {target}: ERROR {e}");
                                    break;
                                }
                                Ok(_) => {
                                    println!("screenshot {target}: unexpected reply");
                                    break;
                                }
                                Err(e) => {
                                    println!("screenshot {target}: channel error {e}");
                                    break;
                                }
                            }
                        }
                    }
                    let geometry: &[&str] = if gadget_probe {
                        &["gadget"]
                    } else if backlog_probe {
                        &[
                            "filetree",
                            "filetree.backlog",
                            "filetree.backlog-menu",
                            "compose",
                        ]
                    } else if consolidated_probe {
                        // What the middle rung claims: the flank is still
                        // there and still a column, the console is still
                        // under the editor, and the editor — now holding
                        // the chat and the console as tabs — has the rest. The
                        // window too, because those three only add up to
                        // the claim if they add up to IT.
                        &["window", "filetree", "editor", "console"]
                    } else {
                        &["compose", "chat", "console"]
                    };
                    for target in geometry.iter().copied() {
                        let request = UiRequest::Geometry {
                            target: target.into(),
                        };
                        match ui.request(request).await {
                            Ok(UiReply::Geometry(value)) => {
                                println!(
                                    "geometry {target}:\n{}",
                                    serde_json::to_string_pretty(&value).unwrap_or_default()
                                );
                            }
                            Ok(UiReply::Error(e)) => println!("geometry {target}: ERROR {e}"),
                            Ok(_) => println!("geometry {target}: unexpected reply"),
                            Err(e) => println!("geometry {target}: channel error {e}"),
                        }
                    }
                    // Does it FIT? A pane whose right edge is past the
                    // window's is a pane the user cannot see the end of,
                    // and no screenshot of a rung is honest without the
                    // answer. Printed for every view, because the fault it
                    // catches — a pane demanding a width the window does
                    // not have — is a property of the panes, not of the
                    // rung, and the middle one is only where it showed
                    // first. `fit ... OFF-WINDOW` is a failure.
                    //
                    // The window's own bounds rather than its width: the
                    // two differ by the shadow, and the panes are measured
                    // in the coordinate space the bounds are in.
                    let frame = window
                        .compute_bounds(&window)
                        .map_or(f32::MAX, |bounds| bounds.x() + bounds.width());
                    for (name, pane) in &panes_for_fit {
                        // Below the gadget breakpoint the panes are not on
                        // screen at all, and a pane nobody can see keeps
                        // whatever allocation it had last.
                        if !pane.is_mapped() {
                            continue;
                        }
                        let Some(bounds) = pane.compute_bounds(&window) else {
                            continue;
                        };
                        let right = bounds.x() + bounds.width();
                        let verdict = if right <= frame + 0.5 {
                            "ok"
                        } else {
                            "OFF-WINDOW"
                        };
                        println!("fit {name}: right={right:.0} window={frame:.0} {verdict}");
                    }
                    app.quit();
                });
            });
        });
    }

    // Returning to the window clears informational notifications (turn
    // finished, disconnect); ones still awaiting a response (permission,
    // sign-in) stay until actually resolved.
    {
        let chats = chats.clone();
        window.connect_is_active_notify(move |window| {
            if window.is_active() {
                chats.withdraw_informational();
            }
        });
    }

    // Stock editor shortcuts: Ctrl+W closes the current tab, Ctrl+F
    // focuses find-in-project.
    {
        let shortcuts = gtk::ShortcutController::new();
        shortcuts.set_scope(gtk::ShortcutScope::Global);
        let editor_for_close = editor.clone();
        shortcuts.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>w"),
            Some(gtk::CallbackAction::new(move |_, _| {
                editor_for_close.close_current();
                glib::Propagation::Stop
            })),
        ));
        // Voice, from anywhere: Ctrl+Shift+M — Claude Code's chord —
        // dictates into Dispatch. Each press toggles — start, then stop
        // and transcribe — because a shortcut has no release to hold
        // (Ctrl+D and the controller's X do: held, they dictate until let
        // go).
        {
            let compose_for_voice = compose.clone();
            shortcuts.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string("<Control><Shift>m"),
                Some(gtk::CallbackAction::new(move |_, _| {
                    compose_for_voice.toggle_dictation();
                    glib::Propagation::Stop
                })),
            ));
        }
        // Ctrl+P is the search box too, for the hand that learned
        // quick-open: file names are the first thing the one query filters,
        // and Enter on the tree opens the selected row. (Ctrl+F is below,
        // with the key controller: it has a hold.)
        {
            let search_for_focus = search.clone();
            shortcuts.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string("<Control>p"),
                Some(gtk::CallbackAction::new(move |_, _| {
                    search_for_focus.focus();
                    glib::Propagation::Stop
                })),
            ));
        }
        // Ctrl+Shift+E: the keyboard's way into the environment panel.
        // Nothing opens any more — the list is permanent — so this focuses
        // the row the panes are aimed at and walks down on repeat presses;
        // Enter is what switches. Shifted because a bare Ctrl+E is
        // readline's end-of-line and this controller is global — a terminal
        // tab would lose it.
        let filetree_for_envs = filetree.clone();
        shortcuts.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control><Shift>e"),
            Some(gtk::CallbackAction::new(move |_, _| {
                filetree_for_envs.focus_environment_panel();
                glib::Propagation::Stop
            })),
        ));
        // Ctrl+O: another folder, in a new window.
        let window_for_open = window.downgrade();
        shortcuts.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>o"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(window) = window_for_open.upgrade() {
                    let _ = WidgetExt::activate_action(&window, "win.open-folder", None);
                }
                glib::Propagation::Stop
            })),
        ));
        // Ctrl+Q: quit through the graceful close path.
        let window_for_quit = window.downgrade();
        shortcuts.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>q"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(window) = window_for_quit.upgrade() {
                    window.close();
                }
                glib::Propagation::Stop
            })),
        ));
        window.add_controller(shortcuts);
    }
    // Two keys with a HOLD, which a shortcut cannot see (it has no
    // release): Ctrl+D held dictates into the composer for as long as it is
    // held — Claude Code's own microphone key, so one gesture serves every
    // long text (David, 2026-09-07) — and Ctrl+F held says the query: the
    // box takes focus on the press as it always did, and a hold past the
    // tap replaces whatever was there with what is said. The controller's
    // X and Start are these two keys' twins.
    {
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let d_hold = Rc::new(crate::compose::Hold::new());
        let f_hold = Rc::new(crate::compose::Hold::new());
        // F6 held commits (compose.rs); a tap only lights the button. On
        // this CAPTURE controller because GtkPaned binds F6 in the bubble
        // phase and the layout is paneds all the way down (David,
        // 2026-09-08: "F6 isn't working").
        let f6_hold = Rc::new(crate::compose::Hold::new());
        {
            let compose = compose.clone();
            let search = search.clone();
            let reveal = reveal.clone();
            let backlog = filetree.backlog().clone();
            let (d_hold, f_hold) = (d_hold.clone(), f_hold.clone());
            let f6_hold = f6_hold.clone();
            let window_for_focus = window.clone();
            keys.connect_key_pressed(move |_, key, _, modifier| {
                use gtk::gdk::Key;
                // F1 held: every keyable thing says its key (reveal.rs).
                if key == Key::F1 {
                    reveal.show(crate::reveal::Kind::Keyboard);
                    return glib::Propagation::Stop;
                }
                if key == Key::F6 {
                    if !f6_hold.is_down() {
                        let compose = compose.clone();
                        f6_hold.press(move || {
                            compose.dispatch(crate::compose::Destination::Commit);
                        });
                    }
                    return glib::Propagation::Stop;
                }
                let ctrl = modifier.contains(gtk::gdk::ModifierType::CONTROL_MASK);
                if !ctrl || modifier.intersects(gtk::gdk::ModifierType::ALT_MASK) {
                    return glib::Propagation::Proceed;
                }
                match key {
                    // Step the environments, in the order and the set the
                    // filter and the query leave on screen, from anywhere in
                    // the window (David, 2026-09-16: "Make Ctrl + Up/Down
                    // hotkeys to move between backlog items (for the
                    // current filtered set and in that order)").
                    Key::Up => {
                        backlog.step(-1);
                        glib::Propagation::Stop
                    }
                    Key::Down => {
                        backlog.step(1);
                        glib::Propagation::Stop
                    }
                    Key::d | Key::D => {
                        // A terminal's Ctrl+D is end-of-input; it keeps it.
                        if gtk::prelude::GtkWindowExt::focus(&window_for_focus)
                            .is_some_and(|w| w.is::<vte4::Terminal>())
                        {
                            return glib::Propagation::Proceed;
                        }
                        // Like Ctrl+F: the press focuses Dispatch, and a
                        // hold talks into it.
                        if !d_hold.is_down() {
                            compose.focus();
                            let compose_for_hold = compose.clone();
                            if d_hold.press(move || compose_for_hold.dictate(true)) {
                                compose.clear();
                            }
                        }
                        glib::Propagation::Stop
                    }
                    Key::f | Key::F => {
                        if !f_hold.is_down() {
                            search.focus();
                            let search_for_hold = search.clone();
                            if f_hold.press(move || search_for_hold.start_dictation()) {
                                search.clear();
                            }
                        }
                        glib::Propagation::Stop
                    }
                    _ => glib::Propagation::Proceed,
                }
            });
        }
        {
            let compose = compose.clone();
            let search = search.clone();
            let reveal = reveal.clone();
            keys.connect_key_released(move |_, key, _, _| {
                use gtk::gdk::Key;
                match key {
                    Key::d | Key::D => match d_hold.release() {
                        crate::compose::Release::Held => compose.dictate(false),
                        crate::compose::Release::Tap | crate::compose::Release::Idle => {}
                    },
                    Key::f | Key::F => {
                        let outcome = f_hold.release();
                        if outcome == crate::compose::Release::Held {
                            search.stop_dictation();
                        }
                    }
                    Key::F6 => {
                        if f6_hold.release() == crate::compose::Release::Tap {
                            compose.pulse(crate::compose::Destination::Commit);
                        }
                    }
                    Key::F1 => reveal.hide(),
                    _ => {}
                }
            });
        }
        window.add_controller(keys);
    }

    // Primary-menu actions.
    {
        let about = gtk::gio::SimpleAction::new("about", None);
        let window_ref = window.clone();
        about.connect_activate(move |_, _| {
            let dialog = adw::AboutDialog::builder()
                .application_name("Taste")
                .application_icon(crate::APP_ID)
                .version(env!("CARGO_PKG_VERSION"))
                .developer_name("David Strauss")
                .comments("In an era of AI software authoring, all that's left is taste.")
                .build();
            dialog.present(Some(&window_ref));
        });
        window.add_action(&about);

        let shortcuts_action = gtk::gio::SimpleAction::new("shortcuts", None);
        let window_ref = window.clone();
        shortcuts_action.connect_activate(move |_, _| {
            present_shortcuts_dialog(&window_ref);
        });
        window.add_action(&shortcuts_action);

        let open_folder = gtk::gio::SimpleAction::new("open-folder", None);
        let toasts = toast_overlay.clone();
        open_folder.connect_activate(move |_, _| {
            crate::open_new_window(&toasts);
        });
        window.add_action(&open_folder);
    }

    // Display facts for the environment tool: which backend, and whether the
    // theme is dark — tracked live, because an agent reasoning about a
    // screenshot needs to know which palette it is looking at.
    {
        let ide = workspace.ide.clone();
        let style = adw::StyleManager::default();
        let publish = move |style: &adw::StyleManager| {
            // "GdkWaylandDisplay" → "wayland"; unknown backends pass
            // through verbatim rather than pretending to be known.
            let backend = gtk::gdk::Display::default()
                .map(|display| {
                    let name = display.type_().name().to_string();
                    name.strip_prefix("Gdk")
                        .and_then(|n| n.strip_suffix("Display"))
                        .map(str::to_lowercase)
                        .unwrap_or(name)
                })
                .unwrap_or_else(|| "none".into());
            ide.set_display(taste_core::ide_state::DisplayFacts {
                backend,
                dark: style.is_dark(),
            });
        };
        publish(&style);
        style.connect_dark_notify(publish);
    }

    // Agents' eyes and hands on the UI: the probe responder behind
    // ide_screenshot and ide_widget_geometry (pane names here are the
    // tools' contract), plus the editor's live buffers behind ACP
    // fs/read_text_file and fs/write_text_file — an agent reads what the
    // user SEES, unsaved edits included, and its writes land in the
    // buffer they are looking at rather than behind their back.
    crate::ui_probe::attach(
        &workspace,
        vec![
            ("window", window.clone().upcast()),
            ("filetree", filetree.widget.clone().upcast()),
            ("editor", editor.widget.clone().upcast()),
            ("console", console.widget.clone().upcast()),
            // The whole chat column, tab strip included — what the user
            // sees on the right. "chat.composer" and friends resolve inside
            // the SELECTED tab, because ui_probe searches what is mapped
            // before what is not.
            ("chat", chats.widget.clone().upcast()),
            ("compose", compose.widget.clone().upcast()),
            // Gadget mode's card. Only mapped below the breakpoint, which
            // is exactly when a screenshot of it means anything.
            ("gadget", gadget.widget.clone().upcast()),
        ],
        {
            let editor = editor.clone();
            std::rc::Rc::new(move |path: &std::path::Path| editor.buffer_text(path))
        },
        {
            let editor = editor.clone();
            std::rc::Rc::new(move |path: &std::path::Path, text: &str, literal: bool| {
                editor.buffer_write(path, text, literal)
            })
        },
        {
            let editor = editor.clone();
            std::rc::Rc::new(
                move |path: &std::path::Path, old: &str, new: &str, all: bool, literal: bool| {
                    editor.buffer_edit(path, old, new, all, literal)
                },
            )
        },
        {
            // `ide_port_check`: the caller's own environment's port, as its
            // tab would load it.
            let environments = environments.clone();
            std::rc::Rc::new(move |env: String, port: u16, path: String| {
                let environments = environments.clone();
                Box::pin(async move {
                    let id = taste_core::environment::EnvironmentId::parse(&env)
                        .map_err(|e| format!("{e:#}"))?;
                    let supervisor = environments
                        .get(&id)
                        .ok_or_else(|| format!("environment {env} does not exist"))?;
                    let specs = supervisor.ports();
                    let forwarded: Vec<u16> = specs.iter().map(|p| p.host).collect();
                    let Some(spec) = specs.into_iter().find(|p| p.port == port) else {
                        let listed = forwarded_list(&supervisor.ports());
                        return Err(format!(
                            "port {port} is not forwarded from {env}; it forwards {listed}. \
                             Add it to forwardPorts in .devcontainer/devcontainer.json"
                        ));
                    };
                    crate::portview::PortPage::check(env.as_str(), spec, forwarded, &path).await
                })
                    as std::pin::Pin<
                        Box<dyn std::future::Future<Output = Result<serde_json::Value, String>>>,
                    >
            })
        },
    );

    // `TASTE_PROBE_PORT_CHECK=3000` (or `3000/login`): what `ide_port_check`
    // answers for that port and path, printed. The tool reads the ports an
    // environment's resolved config forwards, which a probe never has; this
    // runs the same check on a spec of its own, which is the half with a
    // browser in it. Serve something on the port first.
    if let Ok(target) = std::env::var("TASTE_PROBE_PORT_CHECK") {
        let (port, path) = match target.split_once('/') {
            Some((port, path)) => (port.to_string(), format!("/{path}")),
            None => (target.clone(), "/".to_string()),
        };
        if let Ok(port) = port.parse::<u16>() {
            glib::spawn_future_local(async move {
                let spec = taste_devcontainer::config::PortSpec {
                    port,
                    host: port,
                    service: None,
                    label: None,
                    protocol: None,
                };
                let started = std::time::Instant::now();
                let answer =
                    crate::portview::PortPage::check("primary", spec, vec![port], &path).await;
                println!(
                    "port check {port}{path} ({:.1}s): {}",
                    started.elapsed().as_secs_f64(),
                    match answer {
                        Ok(value) => serde_json::to_string_pretty(&value).unwrap_or_default(),
                        Err(e) => format!("refused: {e}"),
                    }
                );
            });
        }
    }

    // Agent URL bridge: sandboxed sign-in flows (e.g. Claude Code's OAuth)
    // can't open a browser themselves; their $BROWSER helper drops URLs
    // here, and we open them host-side after the user confirms.
    start_url_bridge(&window, &root);

    // --- workspace watcher: external edits become visible ----------------
    // Kept alive for the window's lifetime (leak is deliberate: one window,
    // one process).
    match taste_core::watcher::start(root.clone(), workspace.events.clone()) {
        Ok(watcher) => {
            Box::leak(Box::new(watcher));
        }
        Err(e) => tracing::warn!("workspace watcher failed to start: {e:#}"),
    }

    // Ctrl+C on the launching console (SIGINT) and container stop
    // (SIGTERM) close the window gracefully — the same path as the close
    // button, so state persists.
    {
        let events = workspace.events.clone();
        crate::runtime::runtime().spawn(async move {
            use tokio::signal::unix::{signal, SignalKind};
            let (Ok(mut int), Ok(mut term)) = (
                signal(SignalKind::interrupt()),
                signal(SignalKind::terminate()),
            ) else {
                return;
            };
            loop {
                tokio::select! {
                    _ = int.recv() => {}
                    _ = term.recv() => {}
                }
                events.publish(Event::QuitRequested);
            }
        });
    }

    // --- event pump: tokio-side services → GTK --------------------------
    let events = workspace.events.subscribe();
    {
        let filetree = filetree.clone();
        let console = console.clone();
        let banner = banner.clone();
        let startup = startup.clone();
        let startup_for = startup_for.clone();
        let aim_pending_for_events = aim_pending.clone();
        let dress_call_for_events = dress_call.clone();
        let startup_shown = startup_shown.clone();
        let startups_for_events = startups.clone();
        let editor = editor.clone();
        let chats = chats.clone();
        let aim_panes = aim_panes.clone();
        let workspace = workspace.clone();
        let open_log = open_log.clone();
        let environments_for_events = environments.clone();
        let bus_for_events = workspace.events.clone();
        let prompt_agent = prompt_agent.clone();
        let refresh_tasks_for_events = refresh_tasks.clone();
        let sync_status_for_events = sync_status.clone();
        let cloud_form_for_events = cloud_form.clone();
        let window_for_pad = window.downgrade();
        // Whether an ad hoc row's redraw for new output is already waiting.
        let adhoc_redraw = Rc::new(std::cell::Cell::new(false));
        glib::spawn_future_local(async move {
            let mut pacer = crate::stall::Pacer::new();
            while let Ok(event) = events.recv().await {
                pacer.breathe().await;
                let _doing = crate::stall::doing(|| match &event {
                    // A set of files on their way can be every file of the
                    // checkout, and even a capped Debug walks all of them.
                    Event::SyncFiles(files) => {
                        format!("the window's event SyncFiles({} files)", files.len())
                    }
                    Event::FilesChanged(paths) => {
                        format!("the window's event FilesChanged({} files)", paths.len())
                    }
                    event => format!(
                        "the window's event {}",
                        crate::stall::short_debug(event, 80)
                    ),
                });
                match event {
                    // The pad is read off evdev, which has no idea which
                    // window has the keyboard — or whether any of this
                    // app's does — so a press is this window's only while
                    // it is the active one (David, 2026-09-22: "Ignore
                    // gamepad input if not focused"). Releases always
                    // pass: a hold begun while focused — the reveal, a
                    // held send — has to be able to end.
                    Event::Controller { pressed: true, .. }
                        if !window_for_pad.upgrade().is_some_and(|w| w.is_active()) => {}
                    // An agent asked for a turn has been told: its chat's
                    // queued message says so.
                    Event::NudgeDelivered(env) => {
                        if let Some(pane) = chats.pane_for(&env) {
                            pane.nudge_delivered();
                        }
                    }
                    Event::Controller { button, pressed } => {
                        use taste_core::ControllerButton as B;
                        // The search's buttons first: the shoulders step the
                        // sections as Tab does, the D-pad steps results, A
                        // opens one while a query stands and the composer
                        // is not being typed in; Start is Ctrl+F — a tap
                        // focuses the box, a hold says the query. The rest
                        // is the composer's (compose.rs).
                        let searching = !search.query().is_empty() && !compose.has_focus();
                        match button {
                            B::LeftShoulder if pressed => search.switch_panel_and_step(-1),
                            B::RightShoulder if pressed => search.switch_panel_and_step(1),
                            B::LeftShoulder | B::RightShoulder => {}
                            // The D-pad steps the results while a query
                            // stands, and the backlog otherwise; the
                            // triggers step the backlog whatever stands
                            // (David, 2026-09-16: "Support up/down on the
                            // game pad to move through the backlog … allow
                            // left/right trigger to step through backlog
                            // items. I'll see what I end up liking more").
                            B::Up if pressed && searching => search.step(crate::search::Step::Prev),
                            B::Down if pressed && searching => {
                                search.step(crate::search::Step::Next)
                            }
                            B::Up | B::LeftTrigger if pressed => filetree.backlog().step(-1),
                            B::Down | B::RightTrigger if pressed => filetree.backlog().step(1),
                            B::Up | B::Down | B::LeftTrigger | B::RightTrigger => {}
                            B::A if pressed && searching => {
                                search.step(crate::search::Step::Activate)
                            }
                            B::Guide => {
                                if pressed {
                                    reveal.show(crate::reveal::Kind::Controller);
                                } else {
                                    reveal.hide();
                                }
                            }
                            B::Start => {
                                let search_for_hold = search.clone();
                                if pressed {
                                    search.focus();
                                    if start_hold.press(move || search_for_hold.start_dictation()) {
                                        search.clear();
                                    }
                                } else if start_hold.release() == crate::compose::Release::Held {
                                    search.stop_dictation();
                                }
                            }
                            _ => compose.controller(button, pressed),
                        }
                    }
                    Event::GitStatusChanged => {
                        filetree.on_git_status_changed();
                        editor.sync_git_state();
                        semantic_keeper.schedule_refresh();
                    }
                    Event::FilesChanged(paths) => {
                        // A burst at a time: what every path asks for —
                        // the tree's status, the index, the tasks — is
                        // asked once, and only an open tab's own path costs
                        // more than a lookup.
                        if paths.iter().any(|path| {
                            path.file_name()
                                .and_then(|name| name.to_str())
                                .is_some_and(|name| {
                                    taste_core::conventions::TASKFILE_NAMES.contains(&name)
                                })
                                || is_included_taskfile(path)
                        }) {
                            refresh_tasks_for_events();
                        }
                        editor.on_files_changed(&paths);
                        filetree.on_git_status_changed();
                        semantic_keeper.schedule_refresh();
                        // The dots are the USER's uncommitted files, read
                        // from the user's own checkout. While the panes are
                        // watching an environment there is a second watcher
                        // over that clone, and every file its agent writes
                        // used to run a full status over this repo — a
                        // question whose answer that file cannot change.
                        // Lexical on purpose: this is a "could this possibly
                        // matter" filter on the main thread, not a policy
                        // decision, and `sync_git_state` is what actually
                        // reads the repository.
                        let checkout = workspace.checkout_path();
                        if paths.iter().any(|path| path.starts_with(&checkout)) {
                            editor.sync_git_state();
                        }
                    }
                    Event::FileTreeChanged => {
                        // A Taskfile made or removed is a tree change.
                        refresh_tasks_for_events();
                        filetree.refresh_tree();
                        filetree.rebuild_index();
                        editor.sync_git_state();
                    }
                    Event::GuestImage(fetch) => {
                        filetree.backlog().set_guest_image(&fetch);
                        // The download is a start's first step; the page
                        // shows it, and comes forward for it.
                        if fetch.phase.active() && !probe_mode {
                            startup.on_guest_image(&fetch);
                            editor.show_startup(startup.clone());
                        } else {
                            startup.on_guest_image(&fetch);
                        }
                    }
                    Event::GuestImageAhead { env, fetch } => {
                        filetree.backlog().set_guest_image(&fetch);
                        // A move's own, on its page, which is offered —
                        // never put in front: the environment runs on.
                        if let Some(env) = env.filter(|_| !probe_mode) {
                            let page = startup_for(&env);
                            page.on_move_fetch(&fetch);
                            if filetree.aimed_environment() == env {
                                editor.offer_startup(&env, page);
                            }
                        }
                    }
                    Event::MoveFailed {
                        env,
                        reason,
                        retry_minutes,
                    } => {
                        let page = startup_for(&env);
                        page.on_move_failed(&reason, retry_minutes);
                        if filetree.aimed_environment() == env {
                            // Running where it was: nothing to hold the
                            // strip for, and the failure to come back to.
                            if *startup_shown.borrow() == env {
                                editor.hide_startup();
                            }
                            editor.offer_startup(&env, page);
                        }
                    }
                    Event::ShowVmLog => open_log(primary_env.clone(), crate::logview::LogKind::Vm),
                    // The primary's working copy is in the VM now: the
                    // workspace's view root moves, and every pane that
                    // reads files re-aims at it (C2-b wires the panes).
                    Event::CheckoutMoved {
                        env,
                        checkout,
                        files,
                    } => {
                        if env.is_primary() {
                            if !checkout.is_local() {
                                sync_status_for_events.show();
                                // The panes read the checkout now; the
                                // folder's git is the peer's again.
                                taste_devcontainer::worktree::release_folder(workspace.root());
                            }
                            let from = workspace.checkout_path();
                            workspace.set_checkout(checkout.clone(), files);
                            filetree.rehome();
                            editor.relocate_checkout(&from, checkout.path());
                            semantic_keeper.schedule_refresh();
                        }
                    }
                    Event::OpenFileRequested { path, at } => {
                        editor.open_anchored(&path, at);
                    }
                    // The devcontainer events name their environment. The
                    // banner, the Containers tab and the file tree's
                    // read-only locks all speak for the PRIMARY environment
                    // — the one the panes are aimed at — so anything from
                    // another environment is dropped here rather than
                    // painted over the primary's. Phase 5 aims these
                    // surfaces at a chosen environment; until then, routing
                    // means filtering.
                    // Git or ssh asking, on a Pull or Push the user pressed:
                    // a passphrase, a PIN, a host key, or a key to touch.
                    Event::AskRequested { id, prompt, kind } => banner.ask(id, &prompt, kind),
                    Event::AskDone { id } => banner.ask_done(id),
                    Event::DevcontainerPendingChanges { env, pending } => {
                        // Every environment's drift shows in its fleet row
                        // — the amber light and "needs rebuild" — and that
                        // is the whole announcement; the banner only makes
                        // sure it is not standing for the primary's drift.
                        console.refresh_fleet();
                        if env != primary_env {
                            continue;
                        }
                        banner.on_pending_changes(pending);
                    }
                    Event::DevcontainerState { env, state } => {
                        // Tasks are listed by `task` in the container: one
                        // that has just come up can say what the file alone
                        // could not.
                        // A build beside it moving on is not that.
                        if matches!(
                            state,
                            taste_core::event::DevcontainerStateEvent::Running { change: None, .. }
                        ) && filetree.aimed_environment() == env
                            && !probe_mode
                        {
                            refresh_tasks_for_events();
                        }
                        // Chats route on the environment they are BOUND to,
                        // not on the one the panes are aimed at: a chat in
                        // its own environment moves its agent into that
                        // environment's container when it comes up, and
                        // back out when it goes. This is the only
                        // subscriber here that is not primary-only.
                        chats.on_environment_state(&env, &state);
                        // The empty page's play comes and goes with it, and
                        // an unreachable checkout's line says what is under
                        // way.
                        if filetree.aimed_environment() == env {
                            dress_call_for_events(&env);
                            filetree.on_environment_state();
                        }
                        let running = matches!(
                            state,
                            taste_core::event::DevcontainerStateEvent::Running { .. }
                        );
                        // Every environment's row is live; only the primary
                        // drives the banner and the panes.
                        console.on_environment_state(&env, running);
                        // The startup page: every environment has one, forward
                        // for every stage of its start while the panes are
                        // aimed at it, told the outcome, and gone two seconds
                        // after it is ready (startup.rs). Not under a probe,
                        // which poses the page itself and whose primary
                        // reports states no start produced.
                        if !probe_mode {
                            use taste_core::event::DevcontainerStateEvent as S;
                            let page = startup_for(&env);
                            let supervisor = environments_for_events.get(&env);
                            let baseline = supervisor.as_ref().is_some_and(|s| {
                                s.config_authority() == taste_core::ConfigAuthority::Baseline
                            });
                            if let Some(s) = &supervisor {
                                page.set_containers(s.containers());
                            }
                            let rebuilding_before = page.rebuilding();
                            page.on_state(&state, baseline);
                            // The build's last time, read by the supervisor
                            // before it said `Building`, or before the build
                            // beside the running container began.
                            let began = matches!(state, S::Building)
                                || (!rebuilding_before && page.rebuilding());
                            if let (true, Some(last)) =
                                (began, supervisor.as_ref().and_then(|s| s.last_build()))
                            {
                                page.expect_build(last);
                            }
                            // Forward only for the environment the panes are
                            // aimed at — one still being made included,
                            // which Start aims them at from its first click
                            // (`FileTree::aim_pending`). Nothing else may put
                            // a start in front: Start once kept its
                            // environment "wanted" until it was made, and
                            // the panes gone back to Personal meanwhile had
                            // that start take the editor over at every stage
                            // (David, 2026-10-26: "These env views need to be
                            // firmly segmented").
                            let aimed = filetree.aimed_environment() == env;
                            let bring_forward = || {
                                if !aimed {
                                    return;
                                }
                                // A rebuild's swap stays on its offered tab,
                                // pinned until the new container is up.
                                if page.holds_tab() {
                                    editor.offer_startup(&env, page.clone());
                                    return;
                                }
                                if *startup_shown.borrow() != env {
                                    editor.hide_startup();
                                    *startup_shown.borrow_mut() = env.clone();
                                }
                                editor.show_startup(page.clone());
                            };
                            match &state {
                                // Shown with the reason on a failure; the
                                // fallback that follows keeps it up.
                                S::Preparing { .. }
                                | S::Building
                                | S::Starting
                                | S::Failed { .. } => {
                                    bring_forward();
                                }
                                // A build beside what runs, wherever it has
                                // got: offered, never put in front, at every
                                // state that carries it — so whatever else
                                // came and went, the tab is there while it
                                // builds, and its failure stays to be read
                                // (David, 2026-12-21: "If it's still
                                // building, then it's a fucking bug that
                                // there's no env build tab").
                                S::Running {
                                    change: Some(_), ..
                                } => {
                                    if aimed {
                                        if *startup_shown.borrow() == env {
                                            editor.hide_startup();
                                        }
                                        editor.offer_startup(&env, page.clone());
                                    }
                                }
                                S::Running { change: None, .. } => {
                                    // Running on while its move gets ready
                                    // is not the page's end.
                                    if page.underway() && !page.runs_on() {
                                        page.mark_settled();
                                        // Its spinner stops for the linger,
                                        // and a rebuild's tab is unpinned.
                                        if aimed && editor.startup_offered(&page) {
                                            editor.offer_startup(&env, page.clone());
                                        } else if aimed && *startup_shown.borrow() == env {
                                            editor.show_startup(page.clone());
                                        }
                                        let page = page.clone();
                                        let editor = editor.clone();
                                        let shown = startup_shown.clone();
                                        let env = env.clone();
                                        let supervisor = supervisor.clone();
                                        glib::timeout_add_local_once(
                                            crate::startup::READY_LINGER,
                                            move || {
                                                // Unless another start
                                                // began in the meantime, or
                                                // a step runs on beside it,
                                                // whose conclusion ends it
                                                // (`Event::StartupConcluded`),
                                                // or a build began beside
                                                // what is now up, whose
                                                // page this is now.
                                                if matches!(startup_state_now(&page), Some(true))
                                                    || page.beside_running()
                                                    || changing(supervisor.as_deref())
                                                {
                                                    return;
                                                }
                                                page.end();
                                                editor.withdraw_startup_offer(&page);
                                                if *shown.borrow() == env {
                                                    editor.hide_startup();
                                                }
                                            },
                                        );
                                    }
                                }
                                S::Stopped => {
                                    page.end();
                                    if *startup_shown.borrow() == env {
                                        editor.hide_startup();
                                    }
                                }
                                S::NoConfig | S::ConfigDetected => {}
                            }
                        }
                        if env != primary_env {
                            continue;
                        }
                        banner.on_state(&state);
                        // Mode may have flipped (safe ↔ container): restyle
                        // the tree's read-only locks.
                        filetree.on_git_status_changed();
                        // Safe mode is a container. The user's own checkout
                        // with nothing running — a config on disk not yet
                        // built, or none at all — gets the baseline on its
                        // own, so its agent has a shell and the real files
                        // rather than the rung below both. The project's
                        // own build stays the user's Rebuild. Not in a
                        // probe, which has no podman and is a screenshot.
                        if !probe_mode
                            && matches!(
                                state,
                                taste_core::event::DevcontainerStateEvent::ConfigDetected
                                    | taste_core::event::DevcontainerStateEvent::NoConfig
                            )
                        {
                            if let Some(supervisor) = environments_for_events.get(&env) {
                                let bus = bus_for_events.clone();
                                let env = env.clone();
                                crate::runtime::runtime().spawn(async move {
                                    if let Err(e) = supervisor.reload_baseline().await {
                                        bus.publish(Event::Toast(format!(
                                            "{env}: the baseline environment did not start: {e:#}"
                                        )));
                                    }
                                });
                            }
                        }
                    }
                    // Each environment's build output goes to its own log
                    // buffer and its own lifecycle roster row; the panel
                    // shows whichever environment is selected.
                    Event::DevcontainerLog { env, line } => {
                        // The primary's build log is the startup page's
                        // too, and its STEP lines the build step's count.
                        if let Some(page) = startups_for_events.borrow().get(&env) {
                            page.on_build_line(&line);
                        }
                        console.append_env_log(&env, &line);
                        // A redraw is the same line again, not another.
                        if !taste_core::redraw::read(&line).redraw {
                            log_activity.record(&env, crate::logview::LogKind::Environment, 1);
                        }
                        editor.append_log(
                            &env,
                            crate::logview::LogKind::Environment,
                            std::slice::from_ref(&line),
                        );
                    }
                    Event::ContainerOutput { env, line } => {
                        log_activity.record(&env, crate::logview::LogKind::Container, 1);
                        editor.append_log(
                            &env,
                            crate::logview::LogKind::Container,
                            std::slice::from_ref(&line),
                        );
                    }
                    // A VM's story is every environment's in it — and the
                    // primary's while it waits to be placed there.
                    Event::VmLog { domain, line } => {
                        // The primary's VM story is the startup page's log
                        // through the stages before a container exists.
                        for (env, page) in startups_for_events.borrow().iter() {
                            if environments_for_events.vm_log_domain_for(env).as_deref()
                                == Some(&domain)
                            {
                                page.on_vm_line(&line);
                            }
                        }
                        for supervisor in environments_for_events.list() {
                            let env = supervisor.id();
                            if environments_for_events.vm_log_domain_for(env).as_deref()
                                != Some(&domain)
                            {
                                continue;
                            }
                            log_activity.record(env, crate::logview::LogKind::Vm, 1);
                            editor.append_log(
                                env,
                                crate::logview::LogKind::Vm,
                                std::slice::from_ref(&line),
                            );
                        }
                    }
                    Event::StartupConcluded { stage, summary } => {
                        let was_beside = startup.beside_running();
                        startup.on_concluded(stage, &summary);
                        // The checkout's catch-up, the last thing a start
                        // that was ready waited on: the page goes as a
                        // ready one does, two seconds on.
                        if was_beside
                            && !startup.beside_running()
                            && startup.settled()
                            && !probe_mode
                        {
                            let page = startup.clone();
                            let editor = editor.clone();
                            let shown = startup_shown.clone();
                            let env = primary_env.clone();
                            let supervisor = environments_for_events.get(&env);
                            glib::timeout_add_local_once(crate::startup::READY_LINGER, move || {
                                if matches!(startup_state_now(&page), Some(true))
                                    || page.beside_running()
                                    || changing(supervisor.as_deref())
                                {
                                    return;
                                }
                                page.end();
                                if *shown.borrow() == env {
                                    editor.hide_startup();
                                }
                            });
                        }
                    }
                    Event::StartupProgress {
                        stage,
                        fraction,
                        detail,
                    } => {
                        startup.on_progress(stage, fraction, &detail);
                    }
                    Event::StartupLast { stage, took } => {
                        if stage == taste_core::StartupStage::Vm && !probe_mode {
                            startup.expect_boot(took);
                        }
                    }
                    // This workspace's VM waiting for room on the host: the
                    // primary's page draws what it waits on.
                    Event::RoomWait { vms } => {
                        if !probe_mode {
                            startup.on_room_wait(vms);
                        }
                    }
                    // A move to a VM on the current guest release: the
                    // environment's own agent told as a prompt — only when
                    // it is between turns, since the clock tells it again
                    // in ten minutes and a queue of the same words is noise
                    // — and the coordinator woken as for any errand.
                    // A task's run, whoever started it: its lines to its
                    // tab, its light to its row.
                    // The folder and Personal's checkout both changed the
                    // same paths, differently: nothing was written either
                    // way, and the user picks a side (David, 2026-09-23:
                    // "Stop and ask"). Published once as a conflict
                    // appears; its clearing says nothing.
                    // The files on their way between the folder and
                    // Personal: the file tree's rings.
                    Event::SyncFiles(files) => filetree.on_sync_files(files),
                    Event::FolderConflict { paths } => {
                        sync_status_for_events.set_conflicts(&paths);
                        if !paths.is_empty() {
                            if let Some(window) = window_for_pad.upgrade() {
                                ask_folder_conflict(
                                    &window,
                                    environments_for_events.primary(),
                                    bus_for_events.clone(),
                                    &paths,
                                );
                            }
                        }
                    }
                    Event::FolderSync(moment) => {
                        filetree.set_folder_syncing(matches!(
                            moment,
                            taste_core::FolderSync::Pending
                                | taste_core::FolderSync::Running { .. }
                        ));
                        sync_status_for_events.apply(&moment);
                    }

                    // An agent's suggested replies, to its own chat.
                    Event::SuggestedReplies {
                        env,
                        replies,
                        several,
                    } => {
                        if let Some(pane) = chats.pane_for(&env) {
                            pane.offer_replies(replies, several);
                        }
                    }
                    Event::TaskOutput { env, name, lines } => {
                        log_activity.record_task(&env, &name, lines.len());
                        editor.append_task(&env, &name, &lines);
                        // An ad hoc run's row shows its latest line, so new
                        // output redraws it, but never per batch: one
                        // redraw a second at most, scheduled by the first
                        // batch after the last, reading the board when it
                        // fires. What is done here per batch is one name
                        // lookup and a flag.
                        if !adhoc_redraw.get()
                            && filetree.aimed_environment() == env
                            && filetree.has_adhoc_task(&name)
                        {
                            adhoc_redraw.set(true);
                            let filetree = filetree.clone();
                            let board = workspace.tasks.clone();
                            let pending = adhoc_redraw.clone();
                            glib::timeout_add_local_once(
                                std::time::Duration::from_secs(1),
                                move || {
                                    pending.set(false);
                                    let env = filetree.aimed_environment();
                                    filetree.set_adhoc_tasks(board.adhoc_runs(&env));
                                },
                            );
                        }
                    }
                    Event::TaskState { env, name } => {
                        // The kernel's task: its environment's notebooks
                        // follow it (`crate::kernels`).
                        crate::kernels::kernels().task_changed(&env, &name);
                        editor.set_task_failed(
                            &env,
                            &name,
                            workspace.tasks.state(&env, &name) == crate::tasks::RunState::Failed,
                        );
                        if filetree.aimed_environment() == env {
                            let board = workspace.tasks.clone();
                            filetree.update_task_states(|task| {
                                (board.state(&env, task), board.times(&env, task))
                            });
                            // An ad hoc run's row is the board's to say,
                            // come, changed, or removed.
                            let was_adhoc = filetree.has_adhoc_task(&name);
                            filetree.set_adhoc_tasks(board.adhoc_runs(&env));
                            // A run of a task the list does not have — one
                            // an agent just added to an included Taskfile,
                            // say — is when its row is wanted: listed again.
                            if !was_adhoc
                                && !board.is_adhoc(&env, &name)
                                && !filetree.task_rows().iter().any(|row| row.info.name == name)
                            {
                                refresh_tasks_for_events();
                            }
                        }
                    }
                    Event::MigrationNotice {
                        env,
                        audience,
                        text,
                    } => match audience {
                        taste_core::MigrationAudience::Agent => {
                            if let Some(pane) = chats.pane_for(&env) {
                                if pane.is_busy() {
                                    tracing::info!("{env}'s agent is mid-turn; its migration notice waits for the next");
                                } else if pane.would_hold() {
                                    // Not queued for an agent that is not
                                    // there — stopped with its container for
                                    // the very rebuild this would ask for
                                    // (2026-10-06): the nudge comes again in
                                    // ten minutes, and the agent is told how
                                    // a rebuild ended when it ends.
                                    tracing::info!("{env}'s agent is not there; its migration notice waits for the next");
                                } else if let Err(e) = pane.submit_prompt(text) {
                                    tracing::info!(
                                        "{env}'s migration notice was not delivered: {e}"
                                    );
                                }
                            }
                        }
                        taste_core::MigrationAudience::Moved => {
                            if let Some(pane) = chats.pane_for(&env) {
                                if let Err(e) = pane.submit_prompt(text) {
                                    tracing::info!(
                                        "{env}'s move-done notice was not delivered: {e}"
                                    );
                                }
                            }
                        }
                        taste_core::MigrationAudience::Coordinator => {
                            crate::coordinator::wake_for_migration(
                                &chats,
                                &toast_overlay,
                                &env,
                                text,
                            );
                        }
                    },
                    Event::VmProgress { domain, line } => {
                        for (env, page) in startups_for_events.borrow().iter() {
                            if environments_for_events.vm_log_domain_for(env).as_deref()
                                == Some(&domain)
                            {
                                page.on_vm_progress(&line);
                            }
                        }
                    }
                    Event::FlatpakLog(line) => console.append_flatpak_log(&line),
                    Event::FlatpakState(state) => match state {
                        FlatpakStateEvent::Failed { message } => {
                            console.append_flatpak_log(&format!("FAILED: {message}"));
                            toast_overlay
                                .add_toast(adw::Toast::new(&format!("Flatpak: {message}")));
                        }
                        FlatpakStateEvent::Succeeded => {
                            toast_overlay
                                .add_toast(adw::Toast::new("Flatpak installed and launched"));
                        }
                        _ => {}
                    },
                    Event::RunInTerminal {
                        title,
                        program,
                        args,
                        env,
                        wrapped,
                    } => {
                        console.add_command_tab(&title, &program, &args, &env, wrapped);
                    }
                    // "View Log": the environment's build and lifecycle
                    // stream, opened as the document it is — the same tab
                    // the tree's Logs section opens, tailing while the
                    // build runs.
                    Event::ShowDevcontainerLog => {
                        open_log(primary_env.clone(), crate::logview::LogKind::Environment)
                    }
                    // Coarse by design: the roster says "look again", and
                    // the console opens tabs for shells it has not seen.
                    // Output reaches an open tab through its own watcher,
                    // never through this bus.
                    Event::ShellRosterChanged { env } => console.sync_shell_roster(&env),
                    Event::CreateDevcontainerConfig => {
                        filetree.create_ghost(
                            &workspace
                                .checkout_path()
                                .join(".devcontainer/devcontainer.json"),
                        );
                    }
                    Event::CreateFileRequested { path, content } => {
                        editor.open_unsaved(&path, content);
                    }
                    Event::CommandTabExited {
                        title,
                        status,
                        tail,
                    } => {
                        // The Google Cloud steps (cloud_form.rs) name their
                        // own tabs and hear about them by name.
                        cloud_form_for_events.step_finished(&title, status);
                        if title == "Sign In" {
                            // The sign-in terminal was opened from the chat
                            // the user is in; credentials are per agent, so
                            // the other tabs pick them up on their next
                            // connection anyway.
                            if let Some(pane) = chats.selected() {
                                pane.on_sign_in_finished(status == 0, &tail);
                            }
                        }
                    }
                    Event::QuitRequested => {
                        if let Some(window) = editor.widget.root().and_downcast::<gtk::Window>() {
                            window.close();
                        }
                    }
                    Event::OpenUrlRequested(url) => {
                        if !(url.starts_with("https://") || url.starts_with("http://")) {
                            continue; // terminals print all sorts of things
                        }
                        open_url(&url, &toast_overlay);
                    }
                    // The proxy telling one chat what it is doing about a
                    // sleeping custom endpoint — a note in that transcript,
                    // where the turn it concerns is.
                    Event::ChatNotice { env, key, text } => match chats.pane_for(&env) {
                        Some(pane) => match key {
                            Some(key) => pane.note_keyed(&key, &text),
                            None => pane.note(&text),
                        },
                        None => toast_overlay.add_toast(plain_toast(&text)),
                    },
                    // A rebuild the agent asked for has finished: its chat
                    // tells it how, as the next prompt. The user needs no
                    // word of their own: the environment the panes are
                    // aimed at shows its rebuild on the startup page, which
                    // ends on "Environment ready" or on the failure (with
                    // the banner's View Log and Prompt Agent), and any
                    // other environment's is its row's light. A toast said
                    // the page's last line a second time (David,
                    // 2026-09-23: "I don't need this sort of toast when we
                    // have the main area takeover").
                    Event::ReloadReport { env, ok, message } => {
                        if let Some(pane) = chats.pane_for(&env) {
                            pane.on_reload_report(ok, &message);
                        }
                    }
                    // The folder's changes landed for an agent told to wait
                    // for them: its chat says so if nothing else will.
                    Event::NewsWaiting { env } => {
                        if let Some(pane) = chats.pane_for(&env) {
                            pane.on_news_waiting();
                        }
                    }
                    // The account's model list changed under the running
                    // agents: each Claude Code pane decides whether its
                    // picker is now missing a row, and respawns if so.
                    Event::ModelsRefreshed { .. } => chats.on_models_refreshed(),
                    Event::Toast(message) => {
                        // A probe is a screenshot rig, and the things it
                        // has to complain about are true of the rig
                        // rather than of the app: no podman machine
                        // inside the build container, no session
                        // bus. A banner about the harness across
                        // the bottom of every shot documents the harness.
                        if probe_mode {
                            tracing::debug!("probe: suppressed toast: {message}");
                            continue;
                        }
                        toast_overlay.add_toast(plain_toast(&message));
                    }
                    Event::ToastAction {
                        message,
                        label,
                        action,
                        timeout_seconds,
                    } => {
                        let toast = plain_toast(&message);
                        toast.set_button_label(Some(&label));
                        toast.set_timeout(timeout_seconds);
                        if let Some(env) = action.strip_prefix("prompt-repair:") {
                            // A failure an agent can be handed: the repair
                            // prompt for THAT environment, sent the way the
                            // banner's Prompt Agent sends it, into that
                            // environment's chat.
                            let env = taste_core::environment::EnvironmentId::parse(env);
                            let environments = environments_for_events.clone();
                            let prompt_agent = prompt_agent.clone();
                            toast.connect_button_clicked(move |_| {
                                let Ok(env) = &env else { return };
                                let Some(supervisor) = environments.get(env) else {
                                    return;
                                };
                                let (prompt, log) =
                                    crate::devcontainer_ui::repair_prompt(&supervisor);
                                prompt_agent(
                                    env,
                                    prompt,
                                    log.map(|log| ("environment-build.log".to_string(), log)),
                                );
                            });
                        }
                        if action == "chat-destroy-session" {
                            // Raised only by the selected chat (chat.rs
                            // holds that line), and answered by the
                            // selected chat.
                            let chats = chats.clone();
                            toast.connect_button_clicked(move |_| {
                                if let Some(pane) = chats.selected() {
                                    pane.destroy_stale_session();
                                }
                            });
                        }
                        if let Some(domain) =
                            action.strip_prefix(taste_devcontainer::registry::STRAY_ACTION)
                        {
                            // A VM made for a folder that is gone: asked
                            // about by what it holds and frees, and removed
                            // only on the user's answer.
                            let domain = domain.to_string();
                            let environments = environments_for_events.clone();
                            let overlay = toast_overlay.clone();
                            toast.connect_button_clicked(move |_| {
                                remove_stray_vm(&environments, &overlay, domain.clone());
                            });
                        }
                        toast_overlay.add_toast(toast);
                    }
                    // The MCP server binds and unbinds that environment's
                    // socket on these; the fleet view gains and loses a row.
                    Event::EnvironmentCreated { env } => {
                        tracing::info!("environment {env} is available");
                        console.refresh_environment_data(false);
                        // Chosen while it was being made, and still chosen.
                        let wanted = aim_pending_for_events
                            .borrow_mut()
                            .take_if(|wanted| *wanted == env);
                        if wanted.is_some() {
                            aim_panes(Some(env));
                        } else if filetree.aimed_environment() == env {
                            dress_call_for_events(&env);
                        }
                    }
                    // The whole forget fan-out, and the only copy of it.
                    // The user's Destroy button and the coordinator's
                    // `environment_destroy` tool both reach the registry,
                    // which publishes this once the environment really is
                    // gone — so neither of them forgets anything itself,
                    // and neither can drift from the other (i-0022).
                    Event::EnvironmentRemoved { env } => {
                        tracing::info!("environment {env} is gone");
                        // Watching something that no longer exists is a
                        // tree pointed at a deleted directory: come home.
                        if filetree.watching().as_ref() == Some(&env) {
                            aim_panes(None);
                        }
                        // ...and its conversation goes with it. A chat is
                        // an environment's; there is nowhere else for it.
                        chats.forget_environment(&env);
                        // Including the copy stashed on this machine: it is
                        // a record of work in a checkout that no longer
                        // exists. The seven-day sweep would take it
                        // eventually; an environment the user destroyed
                        // should not wait that long.
                        {
                            let archive = taste_core::chatarchive::ChatArchive::for_workspace(
                                workspace.root(),
                            );
                            let env = env.clone();
                            crate::runtime::runtime().spawn_blocking(move || {
                                if let Err(e) = archive.forget(&env) {
                                    tracing::warn!("forgetting {env}'s stashed chat: {e:#}");
                                }
                            });
                        }
                        // As do the tabs it had stowed: they are views onto
                        // a checkout that is gone.
                        editor.forget_environment(&env);
                        // ...and the fleet's caches, its lifecycle stream,
                        // and the selection if it was pointed here.
                        console.forget_environment(&env);
                    }
                    Event::AgentSessionUpdate { .. } => {}
                }
            }
        });
    }

    // Reconciliation runs before anything can be started: it picks existing
    // environment clones back up, and removes the containers and images the
    // single-environment naming scheme left behind — which would otherwise
    // sit unmanaged holding this workspace's forwarded ports. It reports
    // itself once (toast + app log) rather than resetting silently.
    //
    // Only from the supervising window. Reconciliation force-removes
    // containers and picks clones back up; a second window on the same
    // folder doing it in parallel is two processes deciding the fate of one
    // set of containers, which is the collision this whole claim exists to
    // prevent.
    if supervising {
        let environments = environments.clone();
        runtime().spawn(async move {
            let report = environments.reconcile().await;
            if !report.restored.is_empty() {
                tracing::info!(
                    "restored environments: {}",
                    report
                        .restored
                        .iter()
                        .map(|id| id.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        });
    }

    // The supervising window's primary is checked by reconcile, after its
    // checkout has been placed in the workspace's VM — a container started
    // before that would bind the wrong tree. A window that is not
    // supervising has no reconcile, so it checks now, with the UI
    // subscribed so the safe-mode banner reflects reality from the first
    // frame; the config watch is on the fleet's one inotify instance, like
    // every other environment's (`taste_devcontainer::configwatch`).
    if !supervising {
        // No reconcile here, so no ladder: say so, rather than leaving the
        // registry's "not up yet", which a start would wait on for ever.
        environments.set_substrate(std::sync::Arc::new(
            taste_devcontainer::Substrate::not_supervising(),
        ));
        // Off the GTK thread: a recheck reads the config and asks podman.
        let supervisor = supervisor.clone();
        let environments = environments.clone();
        crate::runtime::runtime().spawn_blocking(move || {
            if let Err(e) = supervisor.recheck() {
                tracing::warn!("devcontainer recheck failed: {e:#}");
            }
            if let Err(e) = environments.watch_config(&supervisor) {
                tracing::warn!("devcontainer watcher failed: {e:#}");
            }
        });
    }

    // --- restore what was last open (XDG state + ACP session/load) -------
    // Never from a probe instance: session/load ATTACHES to the user's
    // real conversation, and two clients on one session is a fork bomb
    // for its history.
    let (persisted, state_was_reset) = if probe_mode {
        // `TASTE_PROBE_RESTORE=1`: the tabs a state file holds, reopened as
        // a launch reopens them, its chats left out — the run's
        // XDG_STATE_HOME is a scratch one, and a chat would attach to its
        // session. Each tab's mode is printed once they have opened.
        if std::env::var_os("TASTE_PROBE_RESTORE").is_some() {
            let (mut state, _) = taste_core::state::load_reporting(&root);
            state.set_chats(Vec::new());
            let ide = workspace.ide.clone();
            glib::timeout_add_local_once(std::time::Duration::from_secs(3), move || {
                for file in ide.open_files() {
                    println!(
                        "restored tab: {} {:?}{}",
                        file.path.display(),
                        file.mode,
                        if file.active { " (active)" } else { "" }
                    );
                }
            });
            (state, false)
        } else {
            (taste_core::state::WorkspaceState::default(), false)
        }
    } else {
        taste_core::state::load_reporting(&root)
    };
    // The project's standing permission answers come from the file that
    // was just read, rather than from one of its own: the book is asked on
    // every permission request and when the settings shade opens, and a
    // lazy read of its own would have been a file touched on the GTK
    // thread. A probe passes the default, so a screenshot run can never be
    // answering permission questions out of the developer's real state.
    workspace.standing.hydrate_from(&persisted);
    workspace.imageless.hydrate_from(&persisted);
    if state_was_reset {
        // The IDE is alpha and its state schema moves; a discarded file is
        // told to the user once rather than looking like data loss. Through
        // the bus, because the toast overlay now belongs to the event pump.
        workspace.events.publish(Event::Toast(
            "Workspace state was reset (alpha schema change)".into(),
        ));
    }
    // Credentials are the project's (i-0036), and a project without one is
    // unprovisioned: nothing here looks for a machine-wide file, and
    // nothing offers to copy one in. The offer that used to be made here
    // was removed on 2026-09-16 (David: "Never offer to import system
    // credentials into a project. Always require project-level creds") —
    // a credential reaching a project because it was on the machine is the
    // leak the scope closes, whether it gets there by default or by a
    // button. The first turn's refusal names the file to write.
    // Said once, on the same route, and only to the window it is about. A
    // person who opened the same project on a second monitor has done
    // nothing wrong, so this names what still works rather than what does
    // not.
    if let Some(notice) = supervision.as_ref().and_then(|s| s.notice()) {
        taste_core::app_log::push("INFO", "supervision", &notice);
        workspace.events.publish(Event::Toast(notice));
    }
    // The fleet renders the names the user gave their environments, and
    // this is where the state file has just been read.
    console.set_workspace_state(persisted.clone());
    // The left pane's sections as they were folded, and each fold after
    // written as it is made — by the window that supervises, whose state
    // file it is.
    {
        let root = root.clone();
        filetree.restore_folds(&persisted.folded_sections, move |folded| {
            if !supervising || probe_mode {
                return;
            }
            let root = root.clone();
            runtime().spawn_blocking(move || {
                if let Err(e) =
                    taste_core::state::update(&root, |state| state.folded_sections = folded)
                {
                    tracing::warn!("saving the folded sections: {e:#}");
                }
            });
        });
    }
    // Saved as paths in the folder the user opened (see the close handler),
    // opened where the checkout is now — the folder itself at this point;
    // `Event::CheckoutMoved` carries the tabs into the VM when the primary
    // is placed there.
    let rehome = |path: &std::path::Path| -> PathBuf {
        match path.strip_prefix(&root) {
            Ok(rel) => workspace.checkout_path().join(rel),
            Err(_) => path.to_path_buf(),
        }
    };
    // Which of them still exist is asked off the GTK thread — each is a
    // stat, and over the files service a round trip — and the tabs open in
    // their saved order once it has answered, the active one last so it
    // ends up in front.
    //
    // One the folder does not hold — an ignored file, which the mirror
    // never brings here, so it is only in Personal's checkout in the VM —
    // waits for that checkout, and opens there once it has arrived
    // (`Editor::await_checkout`).
    {
        let files = workspace.files();
        let base = workspace.checkout_path();
        let mut wanted: Vec<PathBuf> = persisted.open_files.iter().map(|p| rehome(p)).collect();
        let active = persisted.active_file.as_ref().map(|p| rehome(p));
        // Each in the mode it was left in, as its tab opens — a file that
        // opens in preview and was left on its text, back on its text. One
        // saved before modes were opens as it would by default.
        editor.restore_modes(
            persisted
                .open_modes
                .iter()
                .map(|(p, mode)| (rehome(p), *mode))
                .collect(),
        );
        // `TASTE_PROBE_RESTORE`: the restored active tab brought back in
        // front of the probe's own, so the shot shows the face it came
        // back on rather than only the mode it reports.
        if probe_mode && std::env::var_os("TASTE_PROBE_RESTORE").is_some() {
            if let Some(active) = active.clone() {
                let editor = editor.clone();
                glib::timeout_add_local_once(std::time::Duration::from_secs(4), move || {
                    editor.open_at(&active, None);
                });
            }
        }
        if let Some(active) = &active {
            wanted.push(active.clone());
        }
        let editor = editor.clone();
        let tree = filetree.clone();
        // A start asked for meanwhile waits for these, behind them
        // (`Editor::hold_startup`) — or for five seconds, should a look at
        // the files hang, since a start kept out for good is worse than a
        // flash.
        editor.hold_startup(true);
        {
            let editor = editor.clone();
            glib::timeout_add_local_once(std::time::Duration::from_secs(5), move || {
                editor.hold_startup(false);
            });
        }
        glib::spawn_future_local(async move {
            let (present, missing) = crate::runtime::runtime()
                .spawn_blocking(move || {
                    wanted
                        .into_iter()
                        .partition::<Vec<_>, _>(|path| files.is_file(path))
                })
                .await
                .unwrap_or_default();
            // Each tab comes to the front as it opens; only the last — the
            // one that was in front — opens the folders above its file. The
            // others lit their rows where they showed and opened nothing:
            // every restored tab's folders opened on a fresh launch (David,
            // 2026-10-21: "Directories seem to open … I didn't open these
            // myself").
            tree.hold_reveal(true);
            for (index, path) in present.iter().enumerate() {
                if index + 1 == present.len() {
                    tree.hold_reveal(false);
                }
                // Into Personal's own tabs, wherever the panes are by now:
                // the user may have gone to another environment while
                // these were looked for, and a restore is not a reason to
                // take them back (`Editor::open_in_background`).
                editor.open_in_background(path, None);
            }
            tree.hold_reveal(false);
            editor.hold_startup(false);
            editor.sync_git_state();
            let in_checkout = |path: &PathBuf| {
                path.strip_prefix(&base)
                    .ok()
                    .map(std::path::Path::to_path_buf)
            };
            let mut rels: Vec<PathBuf> = Vec::new();
            for rel in missing.iter().filter_map(in_checkout) {
                if !rels.contains(&rel) {
                    rels.push(rel);
                }
            }
            let active = active
                .filter(|a| missing.contains(a))
                .and_then(|a| in_checkout(&a));
            editor.await_checkout(&base, rels, active);
        });
    }
    // Seven days of stashed conversations is the policy; this is where it
    // gets enforced. Once per window launch, off the main thread, and
    // silent about the common answer of zero — a retention sweep that
    // announces itself is noise.
    {
        let archive = taste_core::chatarchive::ChatArchive::for_workspace(workspace.root());
        crate::runtime::runtime().spawn_blocking(move || {
            let removed = archive.sweep();
            if removed > 0 {
                tracing::info!("swept {removed} stashed conversation(s) past their retention");
            }
        });
    }
    if probe_mode {
        // No agent, no persistence: render, get probed, quit. The seeded
        // chat is there; it simply never connects.
    } else {
        // One armed chat per remembered environment; only the selected
        // environment's connects now, the rest when the user goes there.
        chats.start(persisted.chats());
    }

    // The keeper (docs/spikes/agent-continuity.md, phase 5): what it kept
    // while no window was open is applied here, once — shortly, as the
    // chats come up, and again once the keepers from before this window
    // have drained and gone — and, once a chat's agent runs under its
    // container's agent host, a keeper is started to stand by for this
    // window's crash, waiting on the folder's lock until then. Each entry
    // lands in its environment's transcript as a note, or the app log for
    // an environment with no chat here; phase 6 draws them as cards.
    if supervising && !probe_mode {
        let standing_by = root.clone();
        let hosting = chats.clone();
        let (root, chats) = (root.clone(), chats.clone());
        let marks = Rc::new(RefCell::new(taste_serve::queue::Marks::default()));
        glib::spawn_future_local(async move {
            glib::timeout_future(std::time::Duration::from_secs(5)).await;
            apply_kept(&root, &chats, &marks).await;
            let before = root.clone();
            let gone = crate::runtime::runtime()
                .spawn_blocking(move || {
                    let mine = format!("-{}-", std::process::id());
                    let old: Vec<String> = taste_serve::keeper::units(&before)
                        .into_iter()
                        .filter(|unit| !unit.contains(&mine))
                        .collect();
                    let gone = taste_serve::keeper::wait_gone(
                        &old,
                        std::time::Duration::from_secs(11 * 60),
                    );
                    // Past its drain's bound and still there: stopped
                    // through systemd, the fallback.
                    if !gone {
                        taste_serve::keeper::stop_units(&old);
                    }
                    gone
                })
                .await
                .unwrap_or(false);
            if !gone {
                tracing::warn!(
                    "a keeper from before this window did not go in eleven minutes, and was stopped"
                );
            }
            apply_kept(&root, &chats, &marks).await;
        });
        // Only once there is something to keep: a chat's agent started
        // under its container's agent host, which outlives this window. A
        // window whose agents all die with it has a keeper wait on its
        // lock for nothing. Once per window; `stand_by` starts none when
        // one is already there.
        let stood = Rc::new(Cell::new(false));
        hosting.set_on_hosted(move || {
            if stood.replace(true) {
                return;
            }
            let standing_by = standing_by.clone();
            crate::runtime::runtime().spawn_blocking(move || {
                if let Err(e) = taste_serve::keeper::stand_by(&standing_by) {
                    tracing::warn!("no keeper stands by for this window: {e}");
                }
            });
        });
    }

    // Persist on close: open files come from the shared IDE state, the
    // chats from the chat column. The conversations themselves live with
    // the agent (session/load); we keep only the handles.
    //
    // This closure is also where the supervision claim lives, and that is
    // deliberate rather than convenient: the claim must last exactly as long
    // as the window, and a handler owned by the window is the one thing in
    // this function that does. GTK drops it with the widget, the descriptor
    // closes, and the folder is free for the next window — including when
    // this process is killed, which is the whole reason the claim is an
    // flock and not a pid file.
    // `TASTE_PROBE_CLOSING=1`: the window as a close leaves it while the
    // folder is still being brought up to date — the closing page over the
    // whole window, the cloud popover's content under its steps. Pair it
    // with `TASTE_PROBE_SYNC=running` for a transfer in the frame. Nothing
    // is saved or stopped: the steps are posed.
    if std::env::var("TASTE_PROBE_CLOSING").is_ok() {
        let (window, sync_status, cloud_form) =
            (window.clone(), sync_status.clone(), cloud_form.clone());
        glib::timeout_add_local_once(std::time::Duration::from_millis(600), move || {
            use crate::closing::Step;
            cloud_form.freeze();
            // `=move`: a move under way, the close waiting on it.
            let moving = std::env::var("TASTE_PROBE_CLOSING").as_deref() == Ok("move");
            let page =
                crate::closing::ClosingPage::new(&sync_status.take_over(), true, moving, true);
            window.set_content(Some(&page.widget));
            if moving {
                page.begin(Step::Move, Some("primary: bringing up the VM it moves to"));
            }
            page.finish(Step::Save, "4 tabs and 2 chats saved");
            page.finish(Step::StopVms, &vms_left_words());
            page.finish(Step::Snapshot, "Kept as a snapshot of Personal");
            // `=done`: the close at its last line, the VMs recorded — the
            // longest thing the page says.
            if std::env::var("TASTE_PROBE_CLOSING").as_deref() == Ok("done") {
                page.finish(Step::Sync, "Your folder is up to date");
                let id = |slug: &str| taste_core::EnvironmentId::parse(slug).unwrap();
                let (line, _) = crate::closing::environments_summary(&[
                    (id("i-0002"), Ok(())),
                    (id("i-0004"), Ok(())),
                ]);
                page.finish(Step::Environments, &line);
                page.finish(
                    Step::Handover,
                    "The keeper has 2 agents, with 1 message to send after its turn",
                );
                page.finish(
                    Step::Mark,
                    "Synced at exit: everything on their 2 VMs is on this machine",
                );
            } else {
                page.begin(Step::Sync, None);
            }
            std::mem::forget(page);
        });
    }

    if !probe_mode {
        let workspace = workspace.clone();
        let chats = chats.clone();
        let root = root.clone();
        // Taken out at the handover, which lets the folder's lock go for
        // the keeper (`taste_serve::keeper`) before the window is gone.
        let supervision = Rc::new(RefCell::new(supervision));
        // The folder is the checkout's mirror (taste_git::mirror), so the
        // last edits reach it before the window goes: the first close
        // request waits for one snapshot and sync — bounded, so a VM that
        // does not answer cannot hold the window open — and the close it
        // then asks for does the rest (David, 2026-09-23: "I should be
        // able to just open up Taste, edit and save some files, and close
        // it").
        //
        // Nothing of it is done on the GTK thread: the first close request
        // gathers what is in memory, hands the state file's read and write,
        // the VMs' deferred shutdown, and the flush to a worker, and closes
        // the window again once they are done — the close it then asks for
        // proceeds.
        let done = Rc::new(Cell::new(false));
        // A close is under way: the flush can take its whole twenty
        // seconds, and a close asked for meanwhile is the same close, not
        // another. Each one used to start its own save — and its own VM
        // shutdown sleeper, of which a relaunch could cancel only the last;
        // the first fired two minutes later and stopped the VM under the
        // new window (2026-10-02).
        let closing = Rc::new(Cell::new(false));
        let primary_for_close = supervisor.clone();
        let environments_for_close = environments.clone();
        let sync_status_for_close = sync_status.clone();
        let cloud_form_for_close = cloud_form.clone();
        window.connect_close_request(move |window| {
            if done.get() {
                return glib::Propagation::Proceed;
            }
            if closing.replace(true) {
                return glib::Propagation::Stop;
            }
            // What the save needs from this thread, taken now.
            let granted = supervision.borrow().as_ref().is_none_or(|s| s.is_granted());
            let supervision_for_handover = supervision.clone();
            let chats_for_handover = chats.clone();
            let open = workspace.ide.open_files();
            let checkout = workspace.checkout_path();
            let chats_now = chats.snapshot();
            let (tabs, chat_count) = (open.len(), chats_now.len());
            let root = root.clone();
            let root_for_mark = root.clone();
            let root_for_handover = root.clone();
            let supervisor = primary_for_close.clone();
            let remote = !supervisor.checkout().is_local();
            let window = window.clone();
            let done = done.clone();

            // The rest of the close happens in front of the user: the
            // cloud popover's content, and the steps it is waiting on,
            // over the whole window (closing.rs).
            cloud_form_for_close.freeze();
            // A move under way is let finish, within a bound, before the
            // rest: cut off, it carries on at the next launch — nothing is
            // lost since 2026-10-22's audit — but its environment is down
            // until then.
            let moving = environments_for_close.moving();
            let environments = environments_for_close.clone();
            // The environments besides Personal that are up, whose work
            // the close brings here (`bring_home_for_close`).
            let envs_up = environments_for_close.up_for_close();
            let page = crate::closing::ClosingPage::new(
                &sync_status_for_close.take_over(),
                remote,
                !moving.is_empty(),
                !envs_up.is_empty(),
            );
            // The page only for a close that takes a while: one with
            // nothing to do is over before it would have been read, and
            // went by as a flash and a pause (David, 2026-10-22: "Exiting
            // the IDE should be basically instant if things are already
            // synced").
            let shown = Rc::new(Cell::new(false));
            {
                let (shown, done, window, widget) = (
                    shown.clone(),
                    done.clone(),
                    window.clone(),
                    page.widget.clone(),
                );
                glib::timeout_add_local_once(CLOSE_PAGE_AFTER, move || {
                    if !done.get() {
                        window.set_content(Some(&widget));
                        shown.set(true);
                    }
                });
            }
            // When each step took, said once at the end: a close that was
            // slow says which step it was.
            let started = std::time::Instant::now();
            let timings: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
            let lap = {
                let (timings, last) = (timings.clone(), Rc::new(Cell::new(started)));
                move |step: &str| {
                    let now = std::time::Instant::now();
                    let took = now.duration_since(last.replace(now)).as_millis();
                    timings.borrow_mut().push(format!("{step} {took} ms"));
                }
            };
            page.begin(crate::closing::Step::Save, None);
            page.begin(crate::closing::Step::StopVms, None);
            // "Close Now": what is still to do is skipped. The save is
            // short and the next window wants it, so a press during it
            // closes as soon as it is done; after it, at once.
            let skip = Rc::new(Cell::new(false));
            let saved = Rc::new(Cell::new(false));
            {
                let (skip, saved, done, window) =
                    (skip.clone(), saved.clone(), done.clone(), window.clone());
                page.set_on_close_now(move || {
                    skip.set(true);
                    if saved.get() {
                        done.set(true);
                        window.close();
                    }
                });
            }

            glib::spawn_future_local(async move {
                use crate::closing::Step;
                // Restore state has one owner too, for the same reason the
                // containers do: two windows on one folder writing one file
                // is whichever closed last deciding what the other had open.
                let save = crate::runtime::runtime().spawn_blocking(move || {
                    if !granted {
                        return None;
                    }
                    // The workspace's VMs do not stop with its window:
                    // what an agent or a build has going goes on, and each
                    // guest powers itself off once the IDE has been gone a
                    // while — half an hour quiet, eight hours at most
                    // (`provision::GUEST_IDLE_OFF_SCRIPT`). What is set
                    // here is the watcher that re-checks a VM marked
                    // disposable as its guest goes down
                    // (`shutdown_deferred`), which a relaunch stops. One
                    // timer of the user's for the workspace, which lists
                    // its VMs itself each time.
                    let vms = taste_devcontainer::VmSession::new()
                        .shutdown_deferred(&root)
                        .map_err(|e| {
                            tracing::warn!("setting the workspace's VMs' watcher: {e}");
                            format!("{e:#}")
                        });
                    // Update in place: fields owned elsewhere survive
                    // untouched.
                    // Tabs over the checkout are saved as paths in the
                    // folder the user opened, which is stable across
                    // launches; the checkout's own path is a VM's and the
                    // VM may be another next time.
                    let home = |path: &PathBuf| -> PathBuf {
                        match path.strip_prefix(&checkout) {
                            Ok(rel) => root.join(rel),
                            Err(_) => path.clone(),
                        }
                    };
                    let saved = taste_core::state::update(&root, |state| {
                        state.open_files = open.iter().map(|f| home(&f.path)).collect();
                        state.active_file = open.iter().find(|f| f.active).map(|f| home(&f.path));
                        // ...and how each was shown, every one of them: a
                        // file with no mode saved opens as such a file
                        // opens.
                        state.open_modes = open.iter().map(|f| (home(&f.path), f.mode)).collect();
                        state.set_chats(chats_now);
                    })
                    .map(drop)
                    .map_err(|e| {
                        tracing::warn!("saving workspace state failed: {e:#}");
                        format!("{e:#}")
                    });
                    Some((vms, saved))
                });
                match save.await.ok().flatten() {
                    None => {
                        let other = "Another window on this folder keeps it";
                        page.finish(Step::Save, other);
                        page.finish(Step::StopVms, other);
                    }
                    Some((vms, state)) => {
                        let plural = |n: usize, word: &str| {
                            format!("{n} {word}{}", if n == 1 { "" } else { "s" })
                        };
                        match state {
                            Ok(()) => page.finish(
                                Step::Save,
                                &format!(
                                    "{} and {} saved",
                                    plural(tabs, "tab"),
                                    plural(chat_count, "chat")
                                ),
                            ),
                            Err(why) => page.fail(Step::Save, &why),
                        }
                        match vms {
                            Ok(()) => page.finish(Step::StopVms, &vms_left_words()),
                            Err(why) => page.fail(Step::StopVms, &why),
                        }
                    }
                }
                saved.set(true);
                lap("save");
                if !moving.is_empty() && !skip.get() {
                    let names = moving
                        .iter()
                        .map(|env| env.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    page.begin(Step::Move, Some(&names));
                    let deadline = std::time::Instant::now() + MOVE_WAIT;
                    loop {
                        if skip.get() {
                            break;
                        }
                        if environments.moving().is_empty() {
                            page.finish(Step::Move, &format!("{names}: moved"));
                            break;
                        }
                        if std::time::Instant::now() >= deadline {
                            page.fail(
                                Step::Move,
                                "Not finished — it carries on when this project next opens",
                            );
                            break;
                        }
                        glib::timeout_future(std::time::Duration::from_secs(1)).await;
                    }
                    lap("move");
                }
                // In step already — no change on either side since a pass
                // that succeeded began — the close makes no pass at all. One
                // under way is waited out first, since it may be what puts
                // the folder in step; otherwise ONE pass, which takes
                // Personal's snapshot as it begins, so the close never pays
                // for a snapshot and then a pass that takes another (David,
                // 2026-10-26: "closing the IDE should only need to stay
                // around to close marginal gaps"). One budget for all of
                // it, so a VM that does not answer cannot hold the window
                // open.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                let left = move || deadline.saturating_duration_since(std::time::Instant::now());
                if remote && !skip.get() && !supervisor.folder_in_step() {
                    page.begin(Step::Sync, Some("Waiting for the sync under way"));
                    let waiting = supervisor.clone();
                    let _ = crate::runtime::runtime()
                        .spawn(async move {
                            let work =
                                tokio::task::spawn_blocking(move || waiting.wait_for_folder_pass());
                            tokio::time::timeout(left(), work).await
                        })
                        .await;
                    lap("wait");
                }
                let in_step = remote && supervisor.folder_in_step();
                if in_step && !skip.get() {
                    page.finish(Step::Snapshot, "Already kept");
                    page.finish(Step::Sync, "Already up to date");
                    timings
                        .borrow_mut()
                        .push("snapshot and sync skipped, in step".into());
                }
                if remote && !skip.get() && !in_step {
                    let why = supervisor.folder_out_of_step();
                    timings.borrow_mut().push(format!("out of step: {why}"));
                    page.begin(Step::Snapshot, None);
                    page.begin(Step::Sync, None);
                    let sync = crate::runtime::runtime().spawn(async move {
                        let work = tokio::task::spawn_blocking(move || {
                            supervisor.snapshot_and_sync_blocking()
                        });
                        tokio::time::timeout(left(), work).await
                    });
                    let sync = sync.await;
                    lap("sync");
                    match sync {
                        Ok(Ok(Ok(Ok(())))) => {
                            page.finish(Step::Snapshot, "Kept as a snapshot of Personal");
                            page.finish(Step::Sync, "Your folder is up to date");
                        }
                        Ok(Ok(Ok(Err(e)))) => {
                            tracing::warn!("bringing the folder up to date on close: {e:#}");
                            page.fail(Step::Snapshot, "Personal still has the work");
                            page.fail(Step::Sync, &format!("{e:#}"));
                        }
                        _ => {
                            tracing::warn!(
                                "bringing the folder up to date on close did not finish in 20s \
                                 ({why})"
                            );
                            page.fail(
                                Step::Snapshot,
                                "Did not finish in time — Personal still has the work",
                            );
                            page.fail(
                                Step::Sync,
                                "Did not finish in time — your folder catches up next launch",
                            );
                        }
                    }
                }
                // Then every other environment that is up brings its work
                // here — its commits into its peer, its uncommitted work as
                // a snapshot — all at once, each held to its own bound, so
                // a VM that does not answer holds the close no longer than
                // that (David, 2026-12-02: "at IDE exit, … all work the user
                // has seen up to that point is synced back, especially
                // committed work"). Nothing is stopped: the environments,
                // their containers, and their agents go on, under the
                // guest's idle power-off. Close Now skips it, and what it
                // skips stays in the environments' checkouts.
                if !envs_up.is_empty() && !skip.get() {
                    let count = envs_up.len();
                    page.begin(
                        Step::Environments,
                        Some(&format!(
                            "{count} environment{}",
                            if count == 1 { "" } else { "s" }
                        )),
                    );
                    let registry = environments.clone();
                    let came = crate::runtime::runtime()
                        .spawn(async move {
                            registry
                                .bring_home_for_close(envs_up, ENVIRONMENTS_CLOSE_BOUND)
                                .await
                        })
                        .await
                        .unwrap_or_default();
                    lap("environments");
                    for (id, result) in &came {
                        if let Err(why) = result {
                            tracing::warn!("bringing {id}'s work here on close: {why}");
                        }
                    }
                    let (line, failed) = crate::closing::environments_summary(&came);
                    if failed {
                        page.fail(Step::Environments, &line);
                    } else {
                        page.finish(Step::Environments, &line);
                    }
                }
                // Here, once everything the user has seen is here: the
                // environments' agents handed over to the IDE's absence
                // (docs/spikes/agent-continuity.md, phase 5) — after the
                // syncs above and before the record below. The messages
                // waiting behind each turn go to its host, which sends them
                // after it; the folder's lock is let go; and the keeper —
                // the one standing by, or one started now — takes it,
                // attaches, and says it is serving. Only a window that
                // supervises, over a checkout in a VM, has agents to hand
                // over; Close Now skips it, and the agents work on alone,
                // as they would after a crash with no keeper.
                if granted && remote && !skip.get() {
                    page.begin(Step::Handover, None);
                    let handing = chats_for_handover.hand_over_waiting();
                    let handed: usize = crate::runtime::runtime()
                        .spawn(async move {
                            let mut held = 0;
                            for one in handing {
                                held +=
                                    tokio::time::timeout(std::time::Duration::from_secs(5), one)
                                        .await
                                        .unwrap_or(0);
                            }
                            held
                        })
                        .await
                        .unwrap_or(0);
                    drop(supervision_for_handover.borrow_mut().take());
                    let root = root_for_handover.clone();
                    let keeper = crate::runtime::runtime()
                        .spawn_blocking(move || {
                            taste_serve::keeper::hand_over(
                                &root,
                                std::time::Duration::from_secs(20),
                            )
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                    lap("handover");
                    let waiting = match handed {
                        0 => String::new(),
                        1 => ", with 1 message to send after its turn".to_string(),
                        n => format!(", with {n} messages to send after their turns"),
                    };
                    match keeper {
                        Ok(hello) => page.finish(
                            Step::Handover,
                            &format!(
                                "The keeper has {} agent{}{waiting}",
                                hello.attached,
                                if hello.attached == 1 { "" } else { "s" }
                            ),
                        ),
                        Err(why) => {
                            tracing::warn!("handing the agents to the keeper: {why}");
                            page.fail(
                                Step::Handover,
                                "No keeper took over — the agents work on alone",
                            );
                        }
                    }
                }

                // Last, with the folder and the peers as up to date as they
                // get: each VM is looked at, and one whose work is all on
                // this machine is recorded as synced at IDE exit, which lets
                // any IDE short of disk clear it for as long as that stays
                // true (David, 2026-10-11; 2026-12-02: "mark them literally
                // 'successfully synced at IDE exit'"). Its own budget; a VM
                // not looked at in it is simply not recorded.
                if remote && !skip.get() {
                    {
                        page.begin(Step::Mark, None);
                        let root = root_for_mark.clone();
                        let marking = crate::runtime::runtime().spawn(async move {
                            tokio::time::timeout(
                                std::time::Duration::from_secs(30),
                                taste_devcontainer::disposable::record_exit_sync(&root),
                            )
                            .await
                        });
                        match marking.await {
                            Ok(Ok(verdicts)) => {
                                let (summary, failed) = mark_summary(&verdicts);
                                if failed {
                                    page.fail(Step::Mark, &summary);
                                } else {
                                    page.finish(Step::Mark, &summary);
                                }
                            }
                            _ => page.fail(
                                Step::Mark,
                                "Did not finish in time — the VMs are not recorded as synced",
                            ),
                        }
                        lap("mark");
                    }
                }
                taste_core::app_log::push(
                    "info",
                    "close",
                    &format!(
                        "closed in {} ms: {}",
                        started.elapsed().as_millis(),
                        timings.borrow().join(", ")
                    ),
                );
                if !done.get() {
                    // A moment on the finished list, so the close is seen
                    // to have finished rather than to have vanished — when
                    // it was seen at all.
                    if shown.get() {
                        glib::timeout_future(std::time::Duration::from_millis(600)).await;
                    }
                    done.set(true);
                    window.close();
                }
            });
            glib::Propagation::Stop
        });
    }

    window
}

/// Apply what the keeper kept while no window was open
/// (`taste_serve::queue`), each entry once: read off this thread, shown on
/// it, and marked applied off it again — each entry only once its chat has
/// written it to its own record, so a window that quits first leaves it
/// for the next (`taste_serve::queue::Marks`).
async fn apply_kept(
    root: &std::path::Path,
    chats: &Rc<crate::chats::Chats>,
    marks: &Rc<RefCell<taste_serve::queue::Marks>>,
) {
    let queue = taste_serve::queue::Queue::for_workspace(root);
    let reading = queue.clone();
    let pending = crate::runtime::runtime()
        .spawn_blocking(move || reading.pending())
        .await;
    let pending = match pending {
        Ok(Ok(pending)) => pending,
        Ok(Err(e)) => {
            tracing::warn!("reading what the keeper kept: {e}");
            return;
        }
        Err(_) => return,
    };
    let pending = marks.borrow_mut().offer(pending);
    if pending.is_empty() {
        return;
    }
    // Moves the mark off this thread whenever a confirmation advances it.
    let confirm: Rc<dyn Fn(u64)> = {
        let (marks, queue) = (marks.clone(), queue.clone());
        Rc::new(move |n| {
            let moved = marks.borrow_mut().confirm(n);
            if let Some(mark) = moved {
                let queue = queue.clone();
                crate::runtime::runtime().spawn_blocking(move || {
                    if let Err(e) = queue.mark_applied(mark) {
                        tracing::warn!("marking what the keeper kept as applied: {e}");
                    }
                });
            }
        })
    };
    // A batch per environment, which its chat shows under its
    // conversation once that is drawn and caught up (`ChatPane::take_kept`).
    let mut by_env: Vec<(String, Vec<taste_serve::queue::Queued>)> = Vec::new();
    for entry in pending {
        match by_env.iter_mut().find(|(env, _)| *env == entry.env) {
            Some((_, entries)) => entries.push(entry),
            None => by_env.push((entry.env.clone(), vec![entry])),
        }
    }
    for (env, entries) in by_env {
        let pane = taste_core::EnvironmentId::parse(&env)
            .ok()
            .and_then(|env| chats.pane_for(&env));
        match pane {
            Some(pane) => pane.take_kept(entries, confirm.clone()),
            None => {
                for entry in entries {
                    let line = entry.describe();
                    taste_core::app_log::push("info", "keeper", &format!("{env}: {line}"));
                    confirm(entry.n);
                }
            }
        }
    }
}

/// A widget's minimum width, which is the unit the responsive ladder's
/// arithmetic is done in.
fn width_of(widget: &impl IsA<gtk::Widget>) -> i32 {
    widget.as_ref().measure(gtk::Orientation::Horizontal, -1).0
}

/// `TASTE_PROBE_WALK=520-1500[:25]` — the responsive ladder checked as a
/// ladder, at every width in a range rather than at the one width a
/// screenshot happens to be posed at.
///
/// This exists because a rung is a BAND and every other tool here reports a
/// point. A geometry dump says the panes fit at 900; it says nothing about
/// 830, and the fault it has to catch lives at whichever width the rung in
/// force stops fitting — which is a different number from the one the
/// breakpoint hands over at, and the gap between those two numbers is a
/// window the user can size to where nothing fits.
///
/// So: pose the window at each width, let the breakpoints apply, and ask the
/// only question that matters — is every mapped pane's right edge inside the
/// frame? A `FAIL` here is a width a user can drag to and see a pane cut off
/// the edge of their window. It exits non-zero so a harness can gate on it.
///
/// The layout's own minimum is printed beside the verdict, because that is
/// the number a breakpoint has to be chosen from: `min(layout)` at a rung is
/// the narrowest window that rung fits in, and the breakpoint below it must
/// hand over at or above that.
fn width_walk(
    window: &adw::ApplicationWindow,
    panes: Vec<(&'static str, gtk::Widget)>,
    layout: gtk::Widget,
    thresholds: std::rc::Rc<std::cell::Cell<(f64, f64)>>,
    spec: &str,
    app: &adw::Application,
) {
    let (range, step) = match spec.split_once(':') {
        Some((range, step)) => (range, step.parse::<usize>().unwrap_or(25)),
        None => (spec, 25),
    };
    let (from, to) = match range.split_once('-') {
        Some((from, to)) => (
            from.trim().parse::<i32>().unwrap_or(520),
            to.trim().parse::<i32>().unwrap_or(1500),
        ),
        None => (520, 1500),
    };
    let app = app.clone();
    let window = window.clone();
    window.connect_map(move |mapped| {
        let window = mapped.clone();
        let panes = panes.clone();
        let layout = layout.clone();
        let thresholds = thresholds.clone();
        let app = app.clone();
        glib::spawn_future_local(async move {
            // The first frame has to land before anything is measured: a
            // window that has not been allocated reports the sizes it was
            // built with.
            glib::timeout_future(std::time::Duration::from_millis(900)).await;
            let mut failures: Vec<String> = Vec::new();
            let height = window.default_height();
            // Down as well as up: `1500-380` is the gesture the bug was
            // reported from — a window being dragged narrower — and the
            // rungs are learned in the opposite order going that way.
            let descending = from > to;
            let mut width = from;
            while if descending { width >= to } else { width <= to } {
                window.set_default_size(width, height);
                // Long enough for the resize to round-trip through the
                // display and for the breakpoint's apply to reparent
                // whatever it reparents — grafting the chat and the
                // console's pages is real widget work, not a setter.
                glib::timeout_future(std::time::Duration::from_millis(320)).await;
                let actual = window.width();
                let frame = window
                    .compute_bounds(&window)
                    .map_or(f32::MAX, |bounds| bounds.x() + bounds.width());
                let (layout_min, _, _, _) = layout.measure(gtk::Orientation::Horizontal, -1);
                let (window_min, _, _, _) = window.measure(gtk::Orientation::Horizontal, -1);
                // The rung named by the thresholds actually in force, which
                // is not the same as the one the CONSTANTS would name: the
                // whole point of deriving them is that they move.
                let (at_consolidated, at_gadget) = thresholds.get();
                let actual_f = f64::from(actual);
                let rung = if actual_f <= at_gadget {
                    "Gadget"
                } else if actual_f <= at_consolidated {
                    "Consolidated"
                } else {
                    "Full"
                };
                let mut verdicts = Vec::new();
                for (name, pane) in &panes {
                    if !pane.is_mapped() {
                        continue;
                    }
                    let Some(bounds) = pane.compute_bounds(&window) else {
                        continue;
                    };
                    let right = bounds.x() + bounds.width();
                    let (min, _, _, _) = pane.measure(gtk::Orientation::Horizontal, -1);
                    if right > frame + 0.5 {
                        let over = right - frame;
                        verdicts.push(format!("{name} OFF-WINDOW by {over:.0} (min={min})"));
                        failures.push(format!(
                            "w={actual} {rung}: {name} runs {over:.0}px past the frame"
                        ));
                    } else {
                        verdicts.push(format!("{name} ok (min={min})"));
                    }
                }
                println!(
                    "walk asked={width} actual={actual} rung={rung} \
                     min(layout)={layout_min} min(window)={window_min} \
                     at({at_consolidated:.0}/{at_gadget:.0}) :: {}",
                    verdicts.join(", ")
                );
                width += if descending {
                    -(step as i32)
                } else {
                    step as i32
                };
            }
            if failures.is_empty() {
                println!("WALK PASS: {from}-{to} step {step}, every rung fits");
                app.quit();
            } else {
                println!("WALK FAIL: {} width(s) do not fit", failures.len());
                for failure in &failures {
                    println!("  {failure}");
                }
                // Non-zero, and without going through the app's own quit:
                // this is a gate, and a gate that exits 0 is decoration.
                std::process::exit(1);
            }
        });
    });
}

/// Watch the sandbox URL drop directory; confirm and open each URL in the
/// user's browser. Untrusted input by definition (an agent wrote it), hence
/// the scheme check and the explicit confirmation.
/// The shortcuts reference, as a plain boxed list (AdwShortcutsDialog
/// needs a newer libadwaita than we target).
fn present_shortcuts_dialog(parent: &adw::ApplicationWindow) {
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .build();
    for (accel, title) in [
        ("F1 (hold)", "Every key, where it applies"),
        ("Ctrl+F", "Find — hold to say the query, twice to clear"),
        ("Ctrl+P", "Find, for the hand that learned quick-open"),
        ("Tab / Shift+Tab", "Next / previous section of results"),
        ("Ctrl+D", "Dispatch — hold to talk, twice to clear"),
        ("Enter / Shift+Enter", "Send to Chat / new line"),
        ("F6 (hold)", "Commit what is staged with the draft"),
        ("Ctrl+Shift+M", "Start or stop talking into Dispatch"),
        ("Ctrl+S", "Save the current file"),
        ("Ctrl+W", "Close the current tab"),
        ("Ctrl+O", "A new window, which asks for its folder"),
        ("Ctrl+Shift+E", "Environments"),
        ("Ctrl+Q", "Quit (state is saved)"),
        ("Ctrl+Shift+C / V", "Copy / paste in terminals"),
        ("Ctrl+Click", "Open a link from a terminal"),
        ("Tab / Esc", "Accept / dismiss an AI suggestion"),
    ] {
        let row = adw::ActionRow::builder().title(title).build();
        row.add_suffix(
            &gtk::Label::builder()
                .label(accel)
                .css_classes(["dim-label", "numeric"])
                .build(),
        );
        list.append(&row);
    }
    let scroller = gtk::ScrolledWindow::builder()
        .child(&list)
        .propagate_natural_height(true)
        .max_content_height(480)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&scroller));
    let dialog = adw::Dialog::builder()
        .title("Keyboard Shortcuts")
        .content_width(420)
        .build();
    dialog.set_child(Some(&toolbar));
    dialog.present(Some(parent));
}

/// Open a URL the user asked for: through the bootstrap's host-side
/// opener when present (the container has no browser), else the portal
/// (packaged runs), else the clipboard.
fn open_url(url: &str, overlay: &adw::ToastOverlay) {
    if let Some((dir, token)) = crate::host_open_channel() {
        let path = dir.join(format!("{token}.{}", glib::monotonic_time()));
        let contents = url.to_string();
        let overlay = overlay.clone();
        let handle =
            crate::runtime::runtime().spawn_blocking(move || std::fs::write(&path, contents));
        glib::spawn_future_local(async move {
            let message = match handle.await {
                Ok(Ok(())) => "Opening in your browser…",
                _ => "Couldn't reach the host URL opener",
            };
            overlay.add_toast(adw::Toast::new(message));
        });
        return;
    }
    let overlay = overlay.clone();
    let fallback = url.to_string();
    gtk::UriLauncher::new(url).launch(
        None::<&gtk::Window>,
        gtk::gio::Cancellable::NONE,
        move |result| {
            if result.is_err() {
                let copied = gtk::gdk::Display::default()
                    .ok_or_else(|| {
                        "No browser here, and no clipboard to copy the link to".to_string()
                    })
                    .and_then(|display| crate::copy::onto(&display.clipboard(), &fallback));
                overlay.add_toast(adw::Toast::new(match &copied {
                    Ok(()) => "No browser here — link copied, paste it on the host",
                    Err(why) => why,
                }));
            }
        },
    );
}

fn start_url_bridge(window: &adw::ApplicationWindow, root: &std::path::Path) {
    use notify::Watcher;

    // This window's drop directory, and only this window's. The purge below
    // is why that matters as much as the watch: a shared directory meant
    // every window deleted every other window's pending sign-in URLs on
    // startup, and whichever window's dialog appeared first consumed one
    // that may have belonged to a project the user was not looking at.
    let dir = taste_acp::sandbox::url_bridge_dir(root);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!("url bridge dir: {e}");
        return;
    }
    // Stale drops from previous runs must not pop dialogs at startup.
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }

    let (tx, rx) = async_channel::unbounded::<std::path::PathBuf>();
    let watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
        if let Ok(event) = result {
            // Create fires at open(O_CREAT), often BEFORE the helper's
            // printf writes the URL — Modify covers the completed write.
            if matches!(
                event.kind,
                notify::EventKind::Create(_) | notify::EventKind::Modify(_)
            ) {
                for path in event.paths {
                    let _ = tx.try_send(path);
                }
            }
        }
    });
    let mut watcher = match watcher {
        Ok(w) => w,
        Err(e) => {
            tracing::warn!("url bridge watcher: {e}");
            return;
        }
    };
    if let Err(e) = watcher.watch(&dir, notify::RecursiveMode::NonRecursive) {
        tracing::warn!("url bridge watch: {e}");
        return;
    }
    Box::leak(Box::new(watcher));

    let window = window.downgrade();
    glib::spawn_future_local(async move {
        while let Ok(path) = rx.recv().await {
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue; // already consumed by an earlier event
            };
            let url = raw.trim().to_string();
            if url.is_empty() {
                // Created but not yet written: leave the file; the Modify
                // event after the write will bring us back.
                continue;
            }
            let _ = std::fs::remove_file(&path);
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                tracing::warn!("url bridge: refusing non-http(s) url");
                continue;
            }
            let Some(window) = window.upgrade() else {
                break;
            };
            let dialog = adw::AlertDialog::new(
                Some("Open sign-in link?"),
                Some(&format!(
                    "An agent wants to open this in your browser:\n\n{url}"
                )),
            );
            // "Copy Link" matters in the self-hosting bootstrap: inside the
            // container there is no browser, so the user pastes it into the
            // host browser (OAuth callbacks work under --network=host).
            dialog.add_responses(&[
                ("deny", "Deny"),
                ("copy", "Copy Link"),
                ("open", "Open in Browser"),
            ]);
            dialog.set_response_appearance("open", adw::ResponseAppearance::Suggested);
            dialog.set_default_response(Some("open"));
            dialog.set_close_response("deny");
            let launch_url = url.clone();
            let launch_window = window.clone();
            dialog.connect_response(Some("open"), move |_, _| {
                // Same channel as user clicks: host opener → portal →
                // clipboard.
                if let Some(overlay) = launch_window.content().and_downcast::<adw::ToastOverlay>() {
                    open_url(&launch_url, &overlay);
                }
            });
            let copy_url = url.clone();
            let copy_window = window.clone();
            dialog.connect_response(Some("copy"), move |_, _| {
                let _ = crate::copy::whole(&copy_window, &copy_url);
            });
            dialog.present(Some(&window));
        }
    });
}

/// The user's New environment (the Environments header): a fresh `e-` id,
/// drawn off this thread since it looks at the disk, then the environment
/// made and started as a Start makes one, under the name the user gave
/// it, its chat's agent brought up idle.
#[allow(clippy::too_many_arguments)]
fn new_environment(
    environments: &std::sync::Arc<taste_devcontainer::EnvironmentRegistry>,
    chats: &std::rc::Rc<crate::chats::Chats>,
    workspace: &taste_core::Workspace,
    aim_panes: &std::rc::Rc<dyn Fn(Option<taste_core::environment::EnvironmentId>)>,
    console: &std::rc::Rc<crate::console::Console>,
    aim_pending: &std::rc::Rc<std::cell::RefCell<Option<taste_core::environment::EnvironmentId>>>,
    name: String,
    host: taste_core::environment::Host,
) {
    let environments = environments.clone();
    let chats = chats.clone();
    let workspace = workspace.clone();
    let aim_panes = aim_panes.clone();
    let console = console.clone();
    let aim_pending = aim_pending.clone();
    glib::spawn_future_local(async move {
        let registry = environments.clone();
        let minted = crate::runtime::runtime()
            .spawn_blocking(move || crate::environments::fresh_id(&registry))
            .await;
        let env = match minted {
            Ok(Ok(env)) => env,
            Ok(Err(e)) => {
                workspace
                    .events
                    .publish(taste_core::Event::Toast(format!("{e:#}")));
                return;
            }
            Err(e) => {
                workspace.events.publish(taste_core::Event::Toast(format!(
                    "drawing an environment id did not finish: {e}"
                )));
                return;
            }
        };
        let events = workspace.events.clone();
        let started = name.clone();
        start_environment(
            &environments,
            &chats,
            &workspace,
            &aim_panes,
            &console,
            &aim_pending,
            env,
            Some(name),
            host,
            Box::new(move |env, pane| {
                if let Some(pane) = pane {
                    pane.activate();
                }
                events.publish(taste_core::Event::Toast(format!(
                    "Started {started} ({env})"
                )));
            }),
        );
    });
}

/// What a start does once its environment exists and its chat is made: a
/// new environment's word to the user.
type Started =
    Box<dyn FnOnce(&taste_core::environment::EnvironmentId, Option<Rc<crate::chat::ChatPane>>)>;

/// Make and start an environment — or, when it is already made, go to it
/// and start it where it is or move it where `host` says. The panes are
/// aimed at it from the first stage. Once it exists it is named (when
/// `name` is given), its container brought up, its chat made, and
/// `started` told; a failed making toasts and brings the panes home.
/// Shared by the Environments panel's Start and its New environment.
#[allow(clippy::too_many_arguments)]
fn start_environment(
    environments: &std::sync::Arc<taste_devcontainer::EnvironmentRegistry>,
    chats: &std::rc::Rc<crate::chats::Chats>,
    workspace: &taste_core::Workspace,
    aim_panes: &std::rc::Rc<dyn Fn(Option<taste_core::environment::EnvironmentId>)>,
    console: &std::rc::Rc<crate::console::Console>,
    aim_pending: &std::rc::Rc<std::cell::RefCell<Option<taste_core::environment::EnvironmentId>>>,
    env: taste_core::environment::EnvironmentId,
    name: Option<String>,
    host: taste_core::environment::Host,
    started: Started,
) {
    if environments.get(&env).is_some() {
        // Already made: go there rather than make a second — started where
        // it is, or moved to where this Start asked for, conversation and
        // uncommitted work with it (`EnvironmentRegistry::move_to`).
        aim_panes(Some(env.clone()));
        let moving = environments.host_of(&env) != host;
        if moving {
            workspace.events.publish(taste_core::Event::Toast(format!(
                "Moving {env} to {} — its checkout, uncommitted work, and conversation go \
                 with it",
                match host {
                    taste_core::environment::Host::Cloud => "the cloud",
                    taste_core::environment::Host::Local => "this machine",
                }
            )));
        }
        let registry = environments.clone();
        let events = workspace.events.clone();
        crate::runtime::runtime().spawn(async move {
            if let Err(e) = registry.move_to(&env, host).await {
                events.publish(taste_core::Event::Toast(format!("{env}: {e:#}")));
            }
        });
        return;
    }
    let events = workspace.events.clone();
    let chats = chats.clone();
    let aim_panes = aim_panes.clone();
    let console = console.clone();
    let registry = environments.clone();
    // The panes go there now, its start in front from its first stage,
    // and take it over once it exists, unless the user has gone somewhere
    // else by then (`aim_pending`).
    *aim_pending.borrow_mut() = Some(env.clone());
    // There now: Start is the act of going to it (David, 2026-10-24: "I
    // should be able to immediately focus an env as soon as I click
    // start").
    aim_panes(Some(env.clone()));
    let pending = aim_pending.clone();
    let making = env.clone();
    if host == taste_core::environment::Host::Cloud {
        workspace.events.publish(taste_core::Event::Toast(format!(
            "Starting {env} in the cloud — a host is started or made there first, which can \
             take a few minutes"
        )));
    }
    crate::environments::create(
        environments.clone(),
        env,
        host,
        Box::new(move |outcome| {
            let env = match outcome {
                Ok(env) => env,
                Err(e) => {
                    events.publish(taste_core::Event::Toast(e));
                    // Its making failed: panes that went to it before it
                    // existed come home, rather than stay on a page saying
                    // it is being made.
                    let still_there = pending
                        .borrow_mut()
                        .take_if(|wanted| *wanted == making)
                        .is_some();
                    if still_there {
                        aim_panes(None);
                    }
                    return;
                }
            };
            if let Some(name) = name {
                console.name_environment(env.clone(), Some(name));
            }
            // Start means the environment RUNS. Build and bring up its
            // container now — `Supervisor::reload`, the one lifecycle run
            // the row's Rebuild and the chat's revival also call, so a
            // second start is never asked for. It used to be left to the
            // chat: the first prompt below, once the agent was ready,
            // queued for revival and that revival started the container.
            // An agent that never got ready — Copilot in a fresh
            // environment's home, waiting for a sign-in — meant a clone
            // with a chat asking to log in and no container, ever (David,
            // 2026-09-06: "I can't seem to start any issue/environment
            // other than my personal one").
            if let Some(supervisor) = registry.get(&env) {
                let events = events.clone();
                let started = env.clone();
                crate::runtime::runtime().spawn(async move {
                    if let Err(e) = supervisor.start().await {
                        events.publish(taste_core::Event::Toast(format!("{started}: {e:#}")));
                    }
                });
            }
            let pane = chats.start_agent_in(&env);
            started(&env, pane);
            // Unless the user went somewhere else while it was being made,
            // or the created event got there first.
            if pending
                .borrow_mut()
                .take_if(|wanted| *wanted == env)
                .is_some()
            {
                aim_panes(Some(env.clone()));
            }
            console.refresh_environment_data(false);
        }),
    );
}

/// The editor's call to action for `env` while it is stopped: stopped,
/// failed to start, or not yet built — what it is, and a play that starts
/// it as the Environments panel's Start would. `None` while it runs, while
/// it is on its way up, which its startup page shows, or when it does not
/// exist.
fn call_to_action(
    env: &taste_core::environment::EnvironmentId,
    environments: &std::sync::Arc<taste_devcontainer::EnvironmentRegistry>,
    events: &taste_core::EventBus,
) -> Option<crate::editor::CallToAction> {
    use taste_devcontainer::supervisor::SupervisorState as S;
    let name = if env.is_primary() {
        "Personal".to_string()
    } else {
        env.to_string()
    };
    let start: Rc<dyn Fn()> = {
        let env = env.clone();
        let environments = environments.clone();
        let events = events.clone();
        Rc::new(move || {
            if let Some(supervisor) = environments.get(&env) {
                let events = events.clone();
                let env = env.clone();
                crate::runtime::runtime().spawn(async move {
                    if let Err(e) = supervisor.start().await {
                        events.publish(taste_core::Event::Toast(format!("{env}: {e:#}")));
                    }
                });
            }
        })
    };
    let (title, description, label) = match environments.get(env).map(|s| s.state()) {
        Some(S::Running { .. } | S::Building | S::Starting | S::Preparing { .. }) => return None,
        Some(S::Stopped) => (
            format!("{name} Is Stopped"),
            "Its checkout and its conversation are kept. Start brings its container back up."
                .to_string(),
            "Start",
        ),
        Some(S::Failed { message }) => (
            format!("{name} Did Not Start"),
            format!(
                "{}\nStart tries again; the Environment Build log has the rest.",
                message.lines().next().unwrap_or_default()
            ),
            "Start Again",
        ),
        Some(S::NoConfig | S::ConfigDetected) => (
            format!("{name} Is Not Running"),
            "Start builds its container and brings it up.".to_string(),
            "Start",
        ),
        // Not here: being made, which its start shows, or gone.
        None => return None,
    };
    Some(crate::editor::CallToAction {
        title,
        description,
        label: label.to_string(),
        tooltip: format!("Start {name}"),
        act: start,
    })
}

/// The ports an environment forwards, said in a refusal: `3000, 5173`,
/// or `none`.
fn forwarded_list(specs: &[taste_devcontainer::config::PortSpec]) -> String {
    if specs.is_empty() {
        return "none".to_string();
    }
    specs
        .iter()
        .map(|spec| spec.port.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// For a connection to `port` (the container's) in `env`: start the
/// task that serves that port (its own `env`'s `PORT`, `TaskInfo::port`),
/// as the port row's play starts it, when the task is not running and
/// nothing in the container serves the port — and hold the connection
/// until something does, up to a minute, so the page that asked loads
/// rather than failing. Nothing when no task serves the port, or when the
/// port is served already, by the task or by a server started by hand. A
/// port found served, or found to have no task, is not asked about again
/// for ten seconds, since a browser opens connections by the dozen and
/// each look is an exec into the container — and the tasks are listed
/// only once the port is found unserved, since that is a listing and a
/// read of the Taskfiles. One connection at a time does the starting: the
/// others wait for it and then find the port served (David, 2026-10-24:
/// "auto-start the service if it's linked to the port").
async fn activate_service(
    environments: std::sync::Arc<EnvironmentRegistry>,
    task_runs: taste_core::tasks::TaskBoard,
    events: taste_core::EventBus,
    env: taste_core::environment::EnvironmentId,
    port: u16,
) {
    type Key = (taste_core::environment::EnvironmentId, u16);
    static SERVED: std::sync::OnceLock<
        tracing_mutex::stdsync::Mutex<HashMap<Key, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    static GATES: std::sync::OnceLock<
        tracing_mutex::stdsync::Mutex<HashMap<Key, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    let key = (env.clone(), port);
    let served = SERVED.get_or_init(Default::default);
    let recently = |key: &Key| {
        served
            .lock()
            .unwrap()
            .get(key)
            .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(10))
    };
    if recently(&key) {
        return;
    }
    let Some(supervisor) = environments.get(&env) else {
        return;
    };
    let gate = GATES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .entry(key.clone())
        .or_default()
        .clone();
    let _turn = gate.lock().await;
    if recently(&key) {
        return;
    }
    let exec = supervisor.exec();
    let listening = || async {
        crate::portview::container_listeners(exec)
            .await
            .map(|listeners| listeners.contains_key(&port))
    };
    match listening().await {
        Some(true) => {
            served
                .lock()
                .unwrap()
                .insert(key, std::time::Instant::now());
            return;
        }
        // The container cannot be asked: let the connection go as it is.
        None => return,
        Some(false) => {}
    }
    let listed = {
        let exec = exec.clone();
        let files = supervisor.files();
        let root = supervisor.checkout().path().to_path_buf();
        runtime()
            .spawn_blocking(move || {
                let mut listing = crate::tasks::list(&exec, &files, &root);
                crate::taskfile::annotate(
                    &mut listing,
                    &files,
                    &root,
                    exec.container_workdir().as_deref(),
                );
                listing
            })
            .await
    };
    let task = match listed {
        Ok(crate::tasks::Listing::Tasks { tasks, .. }) => tasks
            .into_iter()
            .find(|task| task.port == Some(port))
            .map(|task| task.name),
        _ => None,
    };
    let Some(task) = task else {
        served
            .lock()
            .unwrap()
            .insert(key, std::time::Instant::now());
        return;
    };
    if task_runs.state(&env, &task) != crate::tasks::RunState::Running {
        let wrapper = supervisor
            .channel_paths()
            .map(|paths| paths.task_wrapper.join("task"));
        if let Err(why) = task_runs.start(&env, &task, exec, false, wrapper.as_deref()) {
            events.publish(Event::Toast(format!(
                "{task} was not started for port {port}: {why}"
            )));
            return;
        }
        events.publish(Event::Toast(format!(
            "Starting {task} for a connection to port {port}"
        )));
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        if listening().await == Some(true) {
            served
                .lock()
                .unwrap()
                .insert(key, std::time::Instant::now());
            return;
        }
        // It ended without serving the port: the connection goes through
        // and fails as it would have, and the task's tab says why.
        if task_runs.state(&env, &task) != crate::tasks::RunState::Running {
            return;
        }
    }
}

/// TASTE_PROBE_PORT: which state the `port` view's tab is posed in.
/// Absent poses the REST face at work; `loopback` and `nothing` are the
/// two states a screenshot cannot otherwise reach, because they need a
/// container with a server bound the wrong way, or none at all; and
/// `listening` the browser face on whatever the probe's machine serves on
/// the port.
fn port_state_for_probe() -> Option<crate::portview::PortState> {
    match std::env::var("TASTE_PROBE_PORT").ok().as_deref() {
        Some("listening") => Some(crate::portview::PortState::Listening),
        Some("loopback") => Some(crate::portview::PortState::Loopback),
        Some("nothing") => Some(crate::portview::PortState::Nothing),
        _ => None,
    }
}

/// The Ports section's rows for one environment: its forwarded ports and
/// what the probe cache says about each.
fn port_rows(
    specs: &[taste_devcontainer::config::PortSpec],
    env: &taste_core::environment::EnvironmentId,
    facts: &HashMap<(taste_core::environment::EnvironmentId, u16), PortFacts>,
) -> Vec<crate::filetree::PortRow> {
    specs
        .iter()
        .map(|spec| crate::filetree::PortRow {
            spec: spec.clone(),
            state: facts
                .get(&(env.clone(), spec.port))
                .and_then(|facts| facts.state),
        })
        .collect()
}

/// The deeper look a port tab takes when it opens: server, content type,
/// the process in the container. Off the main thread; the answer lands on
/// the tab and in the cache.
fn probe_port(
    editor: &Rc<Editor>,
    environments: &std::sync::Arc<EnvironmentRegistry>,
    cache: &Rc<RefCell<HashMap<(taste_core::environment::EnvironmentId, u16), PortFacts>>>,
    env: taste_core::environment::EnvironmentId,
    spec: taste_devcontainer::config::PortSpec,
) {
    let exec = environments
        .get(&env)
        .map(|supervisor| supervisor.exec().clone());
    let weak = Rc::downgrade(editor);
    let cache = cache.clone();
    glib::spawn_future_local(async move {
        let handle = crate::runtime::runtime().spawn(crate::portview::probe(exec, spec.clone()));
        let Ok(facts) = handle.await else { return };
        cache
            .borrow_mut()
            .insert((env.clone(), spec.port), facts.clone());
        if let Some(editor) = weak.upgrade() {
            editor.set_port_facts(&env, spec.port, &facts);
        }
    });
}

/// A toast whose title is the text given, whatever is in it. An
/// `AdwToast` title is Pango markup, so a message carrying `&&` or `<` —
/// a failed lifecycle command, a podman error naming `<none>` — failed to
/// parse and drew as an empty pill with a close button (David,
/// 2026-09-16: "Got this on rebuild"). Every toast the window raises comes
/// through here, escaped.
/// What the close's look at the VMs came to, as the step's line, and
/// whether it is a failure: VMs synced at exit said as that fact, ones
/// not synced with the first thing this machine lacks, and a VM that could
/// not be looked at as the failure it is.
fn mark_summary(
    verdicts: &[(
        String,
        anyhow::Result<taste_devcontainer::disposable::Verdict>,
    )],
) -> (String, bool) {
    use taste_devcontainer::disposable::Verdict;
    if verdicts.is_empty() {
        return ("No VM was running to look at".to_string(), false);
    }
    let synced = verdicts
        .iter()
        .filter(|(_, v)| matches!(v, Ok(Verdict::Synced { .. })))
        .count();
    let unsynced: Vec<&String> = verdicts
        .iter()
        .filter_map(|(_, v)| match v {
            Ok(Verdict::NotSynced { reasons }) => reasons.first(),
            _ => None,
        })
        .collect();
    let failed: Vec<String> = verdicts
        .iter()
        .filter_map(|(_, v)| v.as_ref().err().map(|e| format!("{e:#}")))
        .collect();
    if let Some(why) = failed.first() {
        return (format!("Not recorded, unexamined: {why}"), true);
    }
    if let Some(why) = unsynced.first() {
        return (
            format!("Not synced: this machine lacks something on them — {why}"),
            false,
        );
    }
    (
        if synced == 1 {
            "Synced at exit: everything on its VM is on this machine".to_string()
        } else {
            format!("Synced at exit: everything on their {synced} VMs is on this machine")
        },
        false,
    )
}

/// Whether a changed file is likely one a Taskfile includes — a YAML file
/// named for Task, or in a directory of task files — so a task added there
/// is listed without waiting for a run of it.
fn is_included_taskfile(path: &std::path::Path) -> bool {
    let yaml = matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("yml") | Some("yaml")
    );
    if !yaml {
        return false;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let dir = path
        .parent()
        .and_then(|d| d.file_name())
        .and_then(|d| d.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    name.contains("taskfile") || matches!(dir.as_str(), "taskfiles" | "tasks" | ".taskfiles")
}

fn plain_toast(text: &str) -> adw::Toast {
    adw::Toast::new(&glib::markup_escape_text(text))
}

/// The Remove… of a stray VM's notice: the VM looked up again, since the
/// notice was put up at startup and its folder may have come back; asked
/// about, by its folder, what it frees, and what goes with it; and removed
/// only on Remove, with what happened said either way. Libvirt is asked
/// off the main thread.
fn remove_stray_vm(
    environments: &std::sync::Arc<taste_devcontainer::EnvironmentRegistry>,
    overlay: &adw::ToastOverlay,
    domain: String,
) {
    let (environments, overlay) = (environments.clone(), overlay.clone());
    glib::spawn_future_local(async move {
        let lookup = {
            let (environments, domain) = (environments.clone(), domain.clone());
            crate::runtime::runtime().spawn(async move { environments.stray_vm(&domain).await })
        };
        let Ok(Some(stray)) = lookup.await else {
            overlay.add_toast(plain_toast(
                "That VM's folder is back on this machine, or the VM is already gone; nothing \
                 was removed.",
            ));
            return;
        };
        let (heading, body) = stray.question();
        let dialog = adw::AlertDialog::new(Some(&heading), Some(&body));
        dialog.add_responses(&[("keep", "Keep"), ("remove", "Remove")]);
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("keep"));
        dialog.set_close_response("keep");
        if dialog.choose_future(Some(&overlay)).await != "remove" {
            return;
        }
        let removal = {
            let (environments, domain) = (environments.clone(), domain.clone());
            crate::runtime::runtime()
                .spawn(async move { environments.remove_stray_vm(&domain).await })
        };
        let said = match removal.await {
            Ok(Ok(())) => format!("Removed the VM for {}", stray.folder.display()),
            Ok(Err(e)) => format!(
                "The VM for {} was not removed: {e:#}",
                stray.folder.display()
            ),
            Err(e) => format!("The VM for {} was not removed: {e}", stray.folder.display()),
        };
        overlay.add_toast(plain_toast(&said));
    });
}

/// Ask which side keeps the paths the folder and Personal's checkout both
/// changed, differently (David, 2026-09-23: "Stop and ask"): nothing is
/// written either way until the answer, and Decide Later leaves the folder
/// not following Personal.
fn ask_folder_conflict(
    window: &adw::ApplicationWindow,
    primary: std::sync::Arc<taste_devcontainer::Supervisor>,
    bus: taste_core::EventBus,
    paths: &[PathBuf],
) {
    let shown: Vec<String> = paths
        .iter()
        .take(8)
        .map(|p| format!("• {}", p.display()))
        .collect();
    let more = paths.len().saturating_sub(shown.len());
    let body = format!(
        "These changed both in your folder and in Personal since they last agreed, so \
         neither was written over:\n\n{}{}\n\nUntil you choose, your folder stops \
         following Personal.",
        shown.join("\n"),
        if more > 0 {
            format!("\n…and {more} more")
        } else {
            String::new()
        }
    );
    let dialog = adw::AlertDialog::new(Some("Your folder and Personal disagree"), Some(&body));
    dialog.add_responses(&[
        ("later", "Decide Later"),
        ("personal", "Keep Personal's"),
        ("folder", "Keep My Folder's"),
    ]);
    dialog.set_response_appearance("folder", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("later"));
    dialog.set_close_response("later");
    dialog.connect_response(None, move |_, response| {
        let keep_folder = match response {
            "folder" => true,
            "personal" => false,
            _ => return,
        };
        let primary = primary.clone();
        let bus = bus.clone();
        crate::runtime::runtime().spawn_blocking(move || {
            if let Err(e) = primary.resolve_folder_conflict(keep_folder) {
                bus.publish(Event::Toast(format!(
                    "The folder and Personal were not reconciled: {e:#}"
                )));
            }
        });
    });
    dialog.present(Some(window));
}

/// Whether the startup page has begun a NEW start since it settled —
/// `Some(true)` when it has — so a Ready that lingered does not hide a
/// page that is drawing the next start.
fn startup_state_now(startup: &crate::startup::StartupPage) -> Option<bool> {
    Some(startup.underway() && !startup.settled())
}

/// Whether a change is on the environment's state — a build beside what
/// runs, going or failed — whose page the startup page is, so a start's
/// linger does not take it away.
fn changing(supervisor: Option<&taste_devcontainer::Supervisor>) -> bool {
    supervisor.is_some_and(|s| s.change().is_some())
}

/// A path as the task is given it: absolute in the container, so it names
/// the same file wherever the task's `dir` is. A path relative to the
/// checkout is joined to where the checkout is in the container; `.` is
/// the checkout itself, and an absolute one is left as typed.
fn container_path(workdir: &str, value: &str) -> String {
    let value = value.trim();
    if value.starts_with('/') {
        return value.to_string();
    }
    let rel = value.trim_start_matches("./").trim_end_matches('/');
    let workdir = workdir.trim_end_matches('/');
    if rel.is_empty() || rel == "." {
        workdir.to_string()
    } else {
        format!("{workdir}/{rel}")
    }
}

/// List the tasks of the environment the panes are aimed at and put them
/// in the file tree — once; `refresh_tasks` decides how often.
async fn list_tasks_once(
    filetree: &Rc<FileTree>,
    environments: &std::sync::Arc<EnvironmentRegistry>,
    task_runs: &taste_core::tasks::TaskBoard,
) {
    let env = filetree.aimed_environment();
    // The ad hoc runs are the board's, and need no listing.
    filetree.set_adhoc_tasks(task_runs.adhoc_runs(&env));
    let Some(supervisor) = environments.get(&env) else {
        return;
    };
    let exec = supervisor.exec().clone();
    let files = supervisor.files();
    let root = supervisor.checkout().path().to_path_buf();
    let listed = runtime()
        .spawn_blocking(move || {
            let mut listing = crate::tasks::list(&exec, &files, &root);
            // What each task asks to be given, for its play and the file
            // tree's menus.
            crate::taskfile::annotate(
                &mut listing,
                &files,
                &root,
                exec.container_workdir().as_deref(),
            );
            listing
        })
        .await;
    let Ok(listing) = listed else { return };
    // The panes may have been aimed elsewhere while it listed.
    if filetree.aimed_environment() != env {
        return;
    }
    // Whether it defines the notebooks' kernel task, for them.
    crate::kernels::kernels().set_defined(
        &env,
        matches!(&listing, crate::tasks::Listing::Tasks { tasks, .. }
            if tasks.iter().any(|task| task.name == taste_core::kernel_task::TASK)),
    );
    match listing {
        crate::tasks::Listing::NoTaskfile => filetree.set_tasks(Vec::new(), None, false),
        crate::tasks::Listing::Tasks { tasks, cannot_run } => {
            let rows = tasks
                .into_iter()
                .map(|info| crate::filetree::TaskRow {
                    state: task_runs.state(&env, &info.name),
                    times: task_runs.times(&env, &info.name),
                    info,
                })
                .collect();
            filetree.set_tasks(rows, cannot_run, true);
        }
    }
}

#[cfg(test)]
mod title_tests {
    use super::window_title;
    use std::path::Path;

    #[test]
    fn a_path_a_task_is_given_is_the_containers() {
        use super::container_path;
        assert_eq!(container_path("/w/p", "src/a.rs"), "/w/p/src/a.rs");
        assert_eq!(container_path("/w/p/", "./src/"), "/w/p/src");
        assert_eq!(container_path("/w/p", "."), "/w/p");
        assert_eq!(container_path("/w/p", ""), "/w/p");
        assert_eq!(container_path("/w/p", "/etc/hosts"), "/etc/hosts");
    }

    #[test]
    fn the_title_names_the_project_folder_without_its_path() {
        assert_eq!(
            window_title(Path::new(
                "/var/home/straussd/Projects/amutable/amutable-presentations"
            )),
            "taste-ide: amutable-presentations"
        );
        assert_eq!(window_title(Path::new("/")), "taste-ide");
    }
}
