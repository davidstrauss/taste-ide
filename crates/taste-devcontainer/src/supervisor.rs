//! One environment's devcontainer lifecycle state machine.
//!
//! ```text
//! NoConfig → ConfigDetected → Building → Starting → Running
//!                  ↑_____________________________↓
//!                      pending changes (config drift)
//! ```
//!
//! A `Supervisor` supervises exactly **one environment** — never "the"
//! devcontainer. Its identity (which environment, whose workspace, which
//! checkout) is injected by the [`crate::EnvironmentRegistry`] rather than
//! derived from a single root, and every state mutex, drift flag, log ring
//! and watcher in here is per-environment by construction. That is why
//! there is no environment id threaded through the methods: an instance
//! *is* the environment.
//!
//! The supervisor never restarts the IDE and never touches agent sessions:
//! a reload tears down and recreates only its container, then re-points
//! that environment's [`ExecContext`] so *new* terminals and commands land
//! inside it.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use tracing_mutex::stdsync::Mutex;

use anyhow::{bail, Context, Result};
use taste_core::environment::{
    self, Checkout, DiskBudgetScope, EnvironmentId, LABEL_AUTHORITY, LABEL_CONFIG_HASH, LABEL_ENV,
    LABEL_PORTS, LABEL_WORKSPACE,
};
use taste_core::event::DevcontainerStateEvent;
use taste_core::{ConfigAuthority, Event, EventBus, ExecContext};
use tokio::io::AsyncBufReadExt;

use crate::channel::{ChannelPaths, ChannelServices, EnvChannel};
use crate::hash::build_hash;
use crate::{config::lifecycle_commands, config_hash, DevcontainerConfig};

const LOG_RING_CAPACITY: usize = 2000;

/// `line` onto a log's ring, the oldest falling off past its capacity. The
/// ring is what a log opened later is seeded with, so a redraw takes the
/// open line's place there, as it does on screen (`taste_core::redraw`).
fn ring_push(ring: &mut VecDeque<String>, line: String) {
    let over_open = taste_core::redraw::read(&line).redraw
        && ring
            .back()
            .is_some_and(|last| taste_core::redraw::read(last).open);
    if over_open {
        ring.pop_back();
    } else if ring.len() >= LOG_RING_CAPACITY {
        ring.pop_front();
    }
    ring.push_back(line);
}

/// One podman resource associated with this workspace's devcontainer, for
/// the environment view (and the read-only MCP mirror).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceInfo {
    pub kind: ResourceKind,
    pub name: String,
    pub id: String,
    /// What the row says, as of when it was listed. For a running
    /// container, [`Self::status_at`] says it as of any moment instead.
    pub status: String,
    /// A running container's start, from which its uptime is worked out
    /// whenever it is shown. podman's own `Status` is a relative phrase
    /// ("Up Less than a second") frozen at the listing, and the Resources
    /// list is listed again only when something about the environments
    /// changes, so a container that had just started read as up less than
    /// a second for as long as it ran (2026-11-19).
    pub up_since: Option<UpSince>,
}

/// When a running container started, and what its row says after the
/// uptime (the VM's grant to it, or nothing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpSince {
    /// Unix seconds.
    pub started: i64,
    pub tail: String,
}

impl ResourceInfo {
    /// What the row says at `now` (Unix seconds): a running container's
    /// uptime as of then, and anything else as listed.
    pub fn status_at(&self, now: i64) -> String {
        match &self.up_since {
            Some(up) => {
                let up_for = format!("up {}", uptime(now - up.started));
                if up.tail.is_empty() {
                    up_for
                } else {
                    format!("{up_for} · {}", up.tail)
                }
            }
            None => self.status.clone(),
        }
    }
}

/// How long something has been up, in the words a row uses: "less than a
/// minute", "1 minute", "24 minutes", "1 hour", "6 hours", "3 days". A
/// start in the future, which a clock stepped back makes, reads as just
/// started rather than as a negative span.
pub fn uptime(seconds: i64) -> String {
    let plural = |n: i64, unit: &str| {
        if n == 1 {
            format!("1 {unit}")
        } else {
            format!("{n} {unit}s")
        }
    };
    match seconds.max(0) {
        s if s < 60 => "less than a minute".into(),
        s if s < 3600 => plural(s / 60, "minute"),
        s if s < 2 * 86400 => plural(s / 3600, "hour"),
        s => plural(s / 86400, "day"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceKind {
    Container,
    Image,
    Volume,
    /// The substrate itself — the machine or remote host the other three
    /// live on. Present only when that is not the user's own host, because
    /// a row saying "your computer" explains nothing; a row saying what a
    /// VM has taken explains a number nothing else accounts for.
    Substrate,
}

/// One environment's footprint on disk, as measured.
///
/// Two numbers and two counts, because "how big is this environment" has an
/// honest answer only for the parts that could actually be walked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskUsage {
    /// The environment's checkout — its clone, build artifacts included.
    pub checkout_bytes: u64,
    /// The volumes that could be measured, summed.
    pub volume_bytes: u64,
    pub volumes_measured: usize,
    /// Volumes that exist but whose contents this process cannot read.
    pub volumes_unmeasured: usize,
}

/// What an environment's own volumes came to, counted both ways: the
/// display wants the apparent size the rest of the footprint is in, and the
/// budget wants what the disk actually gave up.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct VolumeUsage {
    apparent_bytes: u64,
    on_disk_bytes: u64,
    measured: usize,
    unmeasured: usize,
}

impl DiskUsage {
    pub fn total_bytes(&self) -> u64 {
        self.checkout_bytes + self.volume_bytes
    }

    /// Whether some of the footprint is missing from the total.
    pub fn partial(&self) -> bool {
        self.volumes_unmeasured > 0
    }
}

/// One environment's footprint against the workspace's disk budget, as it
/// was last measured.
///
/// Cached on the supervisor and read — never computed — by the gates in
/// `taste-mcp`. A tool call that had to walk a checkout to answer would be
/// a `du` over `target/` on the request path, which is the same objection
/// that keeps the running cap off the fleet snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSample {
    /// Bytes actually consumed, summed over whatever
    /// [`taste_core::environment::DISK_BUDGET_SCOPE`] said to sum when this
    /// was taken. The number the budget weighs.
    pub budget_bytes: u64,
    /// What the environment costs the filesystem in total — clone, build
    /// artifacts, and volumes alike.
    ///
    /// `Some` only when something actually walked the artifacts: the whole
    /// scope's own measurement, or the user's explicit Refresh in the
    /// environments view. Under the clone scope the cadence deliberately
    /// prunes at `target/` and never learns this, and a guess in its place
    /// would be worse than the honest absence.
    pub whole_bytes: Option<u64>,
    /// Volumes that exist and could not be read. Non-zero means
    /// [`Self::whole_bytes`] is a floor rather than a total.
    pub unmeasured_volumes: usize,
    /// When the walk finished, so a report can say how old its number is.
    pub at: std::time::Instant,
}

/// What a walk of a checkout found: the same files counted two ways and
/// split two ways, because "how big is this" and "what does this cost the
/// disk" are different questions with different right answers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CheckoutWalk {
    /// Every file's *length*, summed — what `du --apparent-size` reports,
    /// and what a person means by "how big is this checkout".
    pub apparent_bytes: u64,
    /// Every file's *allocated blocks*, summed (`st_blocks` × 512) — what
    /// plain `du` reports, and the honest number for a budget, which is a
    /// claim about a disk filling up rather than about how long the files
    /// are. The two differ in both directions: a sparse file occupies less
    /// than its length, and a thousand one-byte files occupy a block each.
    /// This runs on fuse-overlayfs, which passes the underlying
    /// filesystem's `st_blocks` through, so what comes back is the lower
    /// filesystem's answer — the one worth having.
    pub on_disk_bytes: u64,
    /// Of those allocated bytes, the ones git does not ignore: the clone
    /// itself, without the build output. The project's own `.gitignore` is
    /// the only statement of which files are a cache that does not have to
    /// be maintained separately, and on this repository the two numbers
    /// differ by three hundred times.
    pub clone_on_disk_bytes: u64,
    /// Whether ignored directories were skipped rather than counted, which
    /// makes the two totals above partial by exactly that much.
    pub pruned_ignored: bool,
}

/// Walk a checkout, following no symlinks (a link out of a clone is not the
/// clone's disk) and giving up quietly on what cannot be read.
///
/// `prune_ignored` is what makes the clone scope cheap: an ignored
/// directory is not descended into at all, so a 111 GiB `target/` costs one
/// question to git's `check-ignore` ([`taste_git::GitWorkspace::ignores`])
/// rather than a walk of every object in it. It is also why git is asked
/// about directories on the way down and about files only inside
/// directories that survived — within the clone proper that is a few
/// thousand questions, and inside the build output it would be millions.
/// Copy a small directory tree out of a files service onto this host.
/// Symlinks are skipped — the build stages from a copy that refuses them
/// anyway — and the depth is capped, because a `.devcontainer/` that goes
/// four levels deep is not one this reads.
/// Whether two directories hold the same files with the same bytes, and
/// nothing else. A missing directory is the same only as another missing.
fn same_tree(a: &Path, b: &Path) -> bool {
    fn listing(dir: &Path) -> Option<Vec<(std::ffi::OsString, std::fs::FileType)>> {
        let mut entries = std::fs::read_dir(dir)
            .ok()?
            .map(|e| e.and_then(|e| Ok((e.file_name(), e.file_type()?))))
            .collect::<std::io::Result<Vec<_>>>()
            .ok()?;
        entries.sort_by(|x, y| x.0.cmp(&y.0));
        Some(entries)
    }
    let (Some(left), Some(right)) = (listing(a), listing(b)) else {
        return !a.exists() && !b.exists();
    };
    left.len() == right.len()
        && left
            .iter()
            .zip(&right)
            .all(|((name, kind), (other, other_kind))| {
                name == other
                    && kind.is_dir() == other_kind.is_dir()
                    && if kind.is_dir() {
                        same_tree(&a.join(name), &b.join(name))
                    } else {
                        kind.is_file()
                            && other_kind.is_file()
                            && std::fs::read(a.join(name)).ok() == std::fs::read(b.join(name)).ok()
                    }
            })
}

fn mirror_tree(
    files: &taste_core::files::Files,
    from: &Path,
    to: &Path,
    depth: usize,
) -> Result<()> {
    use taste_core::files::Kind;
    const MAX_DEPTH: usize = 4;
    if depth > MAX_DEPTH {
        return Ok(());
    }
    std::fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    for entry in files
        .list(from)
        .with_context(|| format!("listing {} from {}", from.display(), files.describe()))?
    {
        let source = from.join(&entry.name);
        let target = to.join(&entry.name);
        match entry.kind {
            Kind::Dir => mirror_tree(files, &source, &target, depth + 1)?,
            Kind::File => {
                let bytes = files
                    .read(&source)
                    .with_context(|| format!("reading {}", source.display()))?;
                std::fs::write(&target, bytes)
                    .with_context(|| format!("writing {}", target.display()))?;
            }
            Kind::Symlink | Kind::Other => {}
        }
    }
    Ok(())
}

pub(crate) fn walk_checkout(root: &Path, prune_ignored: bool) -> CheckoutWalk {
    use std::os::unix::fs::MetadataExt;

    // The clone's OWN repository, never an ancestor's: `discover` walks up,
    // and a stand-in workspace nested under some other checkout would
    // otherwise be measured against rules that are not its.
    let here = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let git = taste_git::GitWorkspace::discover(root).filter(|git| {
        std::fs::canonicalize(git.workdir()).unwrap_or_else(|_| git.workdir().to_path_buf()) == here
    });
    let ignored = |path: &Path| git.as_ref().is_some_and(|git| git.ignores(path));

    let mut walk = CheckoutWalk {
        pruned_ignored: prune_ignored,
        ..CheckoutWalk::default()
    };
    // Each directory carries whether anything above it was ignored: once a
    // parent is out, everything under it is out, and nothing below has to
    // be asked again.
    let mut stack = vec![(root.to_path_buf(), false)];
    while let Some((current, under_ignored)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            let path = entry.path();
            let out = under_ignored || ignored(&path);
            if kind.is_dir() {
                if out && prune_ignored {
                    continue;
                }
                stack.push((path, out));
            } else if let Ok(meta) = entry.metadata() {
                walk.apparent_bytes += meta.len();
                let on_disk = meta.blocks() * 512;
                walk.on_disk_bytes += on_disk;
                if !out {
                    walk.clone_on_disk_bytes += on_disk;
                }
            }
        }
    }
    walk
}

/// How a checkout is put where its containers can run — the registry's
/// placement, as a blocking call the supervisor can make.
pub type Placer = Arc<dyn Fn() -> Result<()> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorState {
    /// Getting the environment somewhere it can run: the workspace's VM
    /// coming up, its files service connecting, the checkout being placed
    /// in it. `what` is the step under way, in the row's words (David,
    /// 2026-09-21: "show what it's doing or waiting on in the mean time").
    /// Before any of it the state is `NoConfig`, which reads as "not
    /// configured" — a claim about the project that is not the fact.
    Preparing {
        what: String,
    },
    NoConfig,
    ConfigDetected,
    Building,
    Starting,
    /// Up, and `change` what is under way beside it, if anything: the
    /// only place a build beside a running container is said.
    Running {
        container_id: String,
        change: Option<taste_core::event::Change>,
    },
    Failed {
        message: String,
    },
    Stopped,
}

/// An agent's call waiting on its environment's reload, from
/// [`Supervisor::waiting_on_reload`]; dropped when the call answers.
pub struct ReloadWaiter(Arc<Supervisor>);

impl Drop for ReloadWaiter {
    fn drop(&mut self) {
        self.0
            .reload_waiters
            .send_modify(|n| *n = n.saturating_sub(1));
    }
}

/// One environment's situation, said for an agent: see
/// [`Supervisor::situation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Situation {
    /// `container` when the project's own config is running, `safe`
    /// otherwise.
    pub mode: &'static str,
    /// Whose config is in force: `project`, `baseline`, or `none` when
    /// nothing is running at all.
    pub authority: &'static str,
    /// What the agent may write, as a phrase.
    pub writable: String,
    /// The last thing that went wrong, if anything: a failed build, a
    /// passed-over config, or a failed lifecycle command.
    pub failure: Option<String>,
    /// What to do next, in one or two sentences naming the tool.
    pub next: String,
    /// Said when the project names no git author: a commit will fail, and
    /// the agent must not set one of its own.
    pub author: Option<&'static str>,
    /// Said while the user's folder has changes not yet in the checkout,
    /// at a launch whose agent started before they landed
    /// ([`Supervisor::begin_catch_up`]): which, and what not to do.
    pub folder_sync: Option<String>,
}

/// What an agent is told while none of the folder's changes have landed
/// yet ([`Situation::folder_sync`]).
const CATCH_UP_EVERYTHING: &str = "incomplete: changes the user made on their machine are \
    still being copied into this checkout, so any file here may be out of date. Read and \
    plan, but do not edit files until a message says the sync is done.";

/// The kind of news ([`Supervisor::post_news`]) the folder's catch-up
/// posts.
pub const NEWS_CATCH_UP: &str = "catch-up";

/// The word an agent told the catch-up was under way is owed once it is
/// done ([`Supervisor::post_news`]).
pub const CATCH_UP_DONE: &str = "The sync from the user's machine is done: this checkout \
    now has all their changes. Read a file again before editing it if you read it before \
    this note.";

/// The kind of news ([`Supervisor::post_news`]) a build beside a running
/// container posts: where the agent is while it builds, that it is built,
/// that it failed, and that the agent has moved.
pub const NEWS_ENVIRONMENT: &str = "environment";

/// The longest a built image waits for the agent's turn to end before the
/// swap goes ahead anyway (docs/spikes/async-bringup.md, part four, 1:
/// "a five-minute deadline").
pub const SWAP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(300);

/// What the agent is told while a build beside runs: where it is
/// meanwhile, and the build's step once one is seen.
fn beside_words(from_baseline: bool, step: Option<(u32, u32)>) -> String {
    let step = step
        .map(|(at, of)| format!(" (step {at} of {of})"))
        .unwrap_or_default();
    if from_baseline {
        format!(
            "You are in the IDE's baseline environment while the project's devcontainer \
             builds{step}. Work here meanwhile. When it is built, the IDE moves you into it \
             at the end of a turn, and this conversation continues there."
        )
    } else {
        format!(
            "Your container is being rebuilt{step}. You keep working in the current \
             container meanwhile. When it is built, the IDE moves you into the new one at \
             the end of a turn, and this conversation continues there."
        )
    }
}

/// Held while a build beside runs ([`Supervisor::begin_beside`]). Dropped
/// with the change still building or built, nothing said its end, and the
/// change is a failure: it is building, or it succeeded, or it failed,
/// and never a build with nothing behind it.
struct ChangeGuard<'a>(&'a Supervisor);

impl Drop for ChangeGuard<'_> {
    fn drop(&mut self) {
        use taste_core::event::ChangePhase;
        let Some(change) = self.0.change() else {
            return;
        };
        if !matches!(change.phase, ChangePhase::Building | ChangePhase::Built) {
            return;
        }
        let reason = if std::thread::panicking() {
            "the build stopped on an error in the IDE before it finished"
        } else {
            "the build stopped before it finished"
        };
        self.0.log(format!("{reason}; nothing running was touched"));
        self.0.set_change_phase(ChangePhase::Failed {
            reason: reason.to_string(),
        });
    }
}

/// "STEP 3/9: RUN …" read as (3, 9).
fn build_step(line: &str) -> Option<(u32, u32)> {
    let rest = line.trim_start().strip_prefix("STEP ")?;
    let (counts, _) = rest.split_once(':')?;
    let (at, of) = counts.split_once('/')?;
    Some((at.trim().parse().ok()?, of.trim().parse().ok()?))
}

/// A build's failure in a line an agent reads: its last line, cut short.
fn beside_reason(error: &str) -> String {
    let line = error
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if line.chars().count() > 300 {
        format!("{}…", line.chars().take(300).collect::<String>())
    } else {
        line.to_string()
    }
}

/// A few paths, and how many more: "lib/a, lib/b, and 3 more".
fn some_paths(paths: &[PathBuf]) -> String {
    const NAMED: usize = 5;
    let mut named: Vec<String> = paths
        .iter()
        .take(NAMED)
        .map(|p| p.display().to_string())
        .collect();
    let more = paths.len().saturating_sub(NAMED);
    if more > 0 {
        named.push(format!("{more} more"));
    }
    match named.len() {
        0 => "nothing".to_string(),
        1 => named.remove(0),
        2 => format!("{} and {}", named[0], named[1]),
        _ => {
            let last = named.pop().unwrap_or_default();
            format!("{}, and {last}", named.join(", "))
        }
    }
}

/// What an agent is told when the project names no git author: up front in
/// its situation, and again beside git's own refusal (`taste_mcp`'s
/// `ide_exec`), whose advice is to set one. An author the agent makes up is
/// the project's history signed by nobody who chose it, and it is pushed
/// under the user's keys later.
pub const NO_AUTHOR: &str = "this project names no git author, so git commit fails with     \"Author identity unknown\". Do not set user.name or user.email yourself, in any     config. Tell the user: the banner above the file tree sets the project's author, and     commits work from then on.";

impl SupervisorState {
    /// Whether this environment is spending the machine right now: a
    /// container up, or the build and the start that produce one.
    ///
    /// This is what the orchestration cap counts
    /// ([`taste_core::environment::MAX_ORCHESTRATED_ENVIRONMENTS`]), and each
    /// of the three variants is here for its own reason. `Running` is the
    /// obvious one. `Starting` is a container that already exists. `Building`
    /// is the most expensive state in the whole list — a cold image build is
    /// the heaviest thing this IDE ever asks of a laptop — and leaving
    /// either of the last two out would let six starts in a row pass a cap
    /// that none of them had come up to spend yet.
    ///
    /// Everything else costs a clone on disk and nothing more: `Stopped`,
    /// `Failed`, and the two states of an environment that was never built.
    pub fn holds_a_container(&self) -> bool {
        matches!(self, Self::Running { .. } | Self::Starting | Self::Building)
    }

    fn to_event(&self) -> DevcontainerStateEvent {
        match self {
            SupervisorState::Preparing { what } => {
                DevcontainerStateEvent::Preparing { what: what.clone() }
            }
            SupervisorState::NoConfig => DevcontainerStateEvent::NoConfig,
            SupervisorState::ConfigDetected => DevcontainerStateEvent::ConfigDetected,
            SupervisorState::Building => DevcontainerStateEvent::Building,
            SupervisorState::Starting => DevcontainerStateEvent::Starting,
            SupervisorState::Running {
                container_id,
                change,
            } => DevcontainerStateEvent::Running {
                container_id: container_id.clone(),
                change: change.clone(),
            },
            SupervisorState::Failed { message } => DevcontainerStateEvent::Failed {
                message: message.clone(),
            },
            SupervisorState::Stopped => DevcontainerStateEvent::Stopped,
        }
    }
}

/// Which environment a [`Supervisor`] is, injected at construction.
///
/// Three facts, deliberately separate: the environment's slug, the
/// workspace every podman name is keyed by, and *this* environment's
/// checkout. For the primary environment the last two are the same path;
/// for every other environment the checkout is a clone under
/// `$XDG_STATE_HOME`. Nothing in the supervisor may re-derive one from
/// another — that conflation is exactly what made the single-environment
/// scheme unable to grow a second one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentIdentity {
    pub id: EnvironmentId,
    pub workspace_root: PathBuf,
    /// Where the working copy is — the tree the container mounts and the
    /// agent edits. See [`Checkout`] for the two worlds it can be in.
    pub checkout: Checkout,
    /// The repository on this host that holds the environment's refs: the
    /// same directory as a local checkout, and the host-side half of a
    /// remote one. Review, publish, and every other read of history goes
    /// here, never to the checkout.
    pub peer: PathBuf,
}

impl EnvironmentIdentity {
    /// The primary environment: the main checkout itself.
    pub fn primary(workspace_root: impl Into<PathBuf>) -> Self {
        let workspace_root = workspace_root.into();
        Self {
            id: EnvironmentId::primary(),
            checkout: Checkout::Local(workspace_root.clone()),
            peer: workspace_root.clone(),
            workspace_root,
        }
    }

    /// A non-primary environment, rooted at its clone on this host.
    pub fn cloned(workspace_root: impl Into<PathBuf>, id: EnvironmentId) -> Self {
        let workspace_root = workspace_root.into();
        Self::local_at(
            workspace_root.clone(),
            id.clone(),
            environment::env_repo_root(&workspace_root, &id),
        )
    }

    /// An environment whose checkout and peer are one directory on this
    /// host.
    pub fn local_at(workspace_root: impl Into<PathBuf>, id: EnvironmentId, root: PathBuf) -> Self {
        Self {
            id,
            workspace_root: workspace_root.into(),
            checkout: Checkout::Local(root.clone()),
            peer: root,
        }
    }

    /// Whether this is the main checkout — by identity or by directory.
    fn is_main_checkout(&self) -> bool {
        self.id.is_primary() || self.checkout.path() == self.workspace_root
    }
}

/// How many times the hosting probe asks podman to run one of its
/// questions before taking podman's failure as final (`run_probe`).
/// The flag that puts an init in front of `sleep infinity`, wherever the
/// IDE keeps a container up with it (a single container here, a Compose
/// dev service's `init: true`, the keeper). `sleep` reaps nothing: every
/// process orphaned in the container — a git's helper, a test's server,
/// anything a command left behind — stayed a zombie under it, and a
/// zombie keeps its credentials, its session keyring with them. Every
/// `podman exec` makes a keyring, the guest allows its user 200, and
/// after fourteen hours of Kubernetes conformance runs zanjero's container
/// held 359 zombies and every exec into it failed with crun's "join
/// keyctl: Disk quota exceeded" (2026-12-07). VS Code keeps a container up
/// with a shell loop, which reaps; here podman's own init (catatonit, in
/// the guest) does — a copy of it labelled for containers
/// (`provision::GUEST_PODMAN_INIT`), since the original may not be run by
/// a nesting container's SELinux domain.
pub(crate) const KEEP_UP_INIT: &str = "--init";

const PROBE_TRIES: u32 = 4;

/// How long the hosting probe waits before asking again when it could not
/// get an answer — podman failing to run its questions, or the channel not
/// coming up — rather than a no from the container: a VM the disk guard
/// paused, or one still coming back, answers nothing for a while. A probe
/// that got no answer once these are spent says no, as one that got a no
/// does (`Supervisor::probe_container`).
const HOSTING_ASKED_AGAIN: [std::time::Duration; 5] = [
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(10),
    std::time::Duration::from_secs(20),
    std::time::Duration::from_secs(40),
    std::time::Duration::from_secs(60),
];

/// Podman failing to run a command at all, as opposed to the command
/// running and failing: what the hosting probe asks again about.
#[derive(Debug)]
struct PodmanFault(String);

impl std::fmt::Display for PodmanFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "podman could not run it: {}", self.0)
    }
}

impl std::error::Error for PodmanFault {}

/// Whether a failed `podman exec` failed in podman rather than in the
/// command: podman's own exit status (125), 255, none at all, or an exec
/// whose attach went away. A command's own failures — 1, 126 cannot run,
/// 127 not found, a signal's 128 and up — are its answers.
fn podman_side(code: Option<i32>, stderr: &str) -> bool {
    matches!(code, None | Some(125) | Some(255))
        || stderr.contains("connection reset by peer")
        || stderr.contains("read unixpacket")
}

/// What a failed `podman exec` said was wrong: the OCI runtime's line when
/// there is one, since podman's own last line after a refused exec is the
/// attach that the refusal cut ("read unixpacket … connection reset by
/// peer"), which names no cause; otherwise its last line.
fn podman_cause(stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines
        .iter()
        .find(|l| l.contains("OCI ") || l.contains("crun:") || l.contains("runc:"))
        .or(lines.last())
        .copied()
        .unwrap_or("no output")
        .to_string()
}

/// Whether this environment's container can host the chat's agent process
/// itself, rather than merely running the commands it brokers.
///
/// Relocation is not a promise the IDE can make on a repo's behalf: the
/// container is built from the repo's own config, and an agent needs two
/// things in there that a devcontainer is not obliged to have. So this is
/// answered by asking the container, once per container, and a `No` is
/// reported rather than worked around — the chat keeps the outside-confined
/// topology, which works everywhere and is where safe mode lives anyway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentHosting {
    /// Not asked yet: no container, or one adopted from a previous IDE run
    /// whose probe has not come back.
    Unknown,
    /// The container has `node` and a writable agent home.
    Yes,
    /// It does not, and here is what to tell the user.
    No { reason: String },
}

/// Which configuration the supervisor resolved, and why.
///
/// The ladder has three rungs and this names the first two. The third — no
/// podman at all — is not a config choice but the absence of one: the
/// baseline build fails, the environment lands in `Failed` with no exec
/// target, and the agent keeps the outside-confined topology that works
/// everywhere. That rung is reached by falling off this enum, not by a
/// variant of it.
#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub config: DevcontainerConfig,
    pub authority: ConfigAuthority,
    /// Why the project's config was passed over, when it was. Shown in the
    /// log so "why am I in safe mode" is answerable without guessing.
    pub reason: Option<String>,
}

/// How much of a failed build's log is kept for its repair: enough for a
/// failing step's own output and podman's error after it.
const FAILED_BUILD_LOG_LINES: usize = 120;

/// How long a build that could not reach the network waits before each
/// try again ([`Supervisor::reload`]): about two minutes in all.
const NETWORK_RETRY_WAITS: [std::time::Duration; 3] = [
    std::time::Duration::from_secs(10),
    std::time::Duration::from_secs(30),
    std::time::Duration::from_secs(60),
];

/// How often, and for how long, a project whose build could not reach the
/// network asks whether it is back ([`Supervisor::watch_for_network`]).
const NETWORK_WATCH_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
const NETWORK_WATCH_FOR: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// The line of a failed build's log that says it could not reach the
/// network, if one does: a name that would not resolve, a connection that
/// timed out or was refused a route, or a connection cut off partway — a
/// TLS handshake or a transfer the far end dropped — as dnf, curl, apt,
/// npm, pip, Go's resolver (podman's own pull), and the TLS layer each say
/// it. A typo in a registry's name reads the same, and costs only the waits.
/// dnf's `Curl error (35): SSL connect error … unexpected eof while reading`
/// was missing (2026-12-15): a mirror outage read as a broken build, and was
/// put to the coordinator to investigate.
pub(crate) fn network_failure(log: &[String]) -> Option<String> {
    const SIGNS: [&str; 27] = [
        "could not resolve host",
        "couldn't resolve host",
        "could not resolve hostname",
        "temporary failure in name resolution",
        "temporary failure resolving",
        "no such host",
        "name or service not known",
        "network is unreachable",
        "no route to host",
        "connection timed out",
        "operation timed out",
        "i/o timeout",
        "tls handshake timeout",
        "could not connect to server",
        "failed to connect to",
        "connection reset by peer",
        "eai_again",
        "etimedout",
        "enetunreach",
        "newconnectionerror",
        "ssl connect error",
        "tls connect error",
        "unexpected eof while reading",
        "failure when receiving data from the peer",
        "recv failure",
        "remote end closed connection",
        "curl error (28)",
    ];
    // This build's lines only: the tail can still hold an earlier try's,
    // and the IDE's own "waiting for the network" line quotes one.
    log.iter()
        .rev()
        .take_while(|line| !line.contains("$ podman build") && !line.contains("$ podman pull"))
        .find_map(|line| {
            let lower = line.to_lowercase();
            SIGNS.iter().any(|sign| lower.contains(sign)).then(|| {
                // dnf marks its curl errors `>>> `, which says nothing.
                let line = line.trim().trim_start_matches('>').trim_start();
                let cut: String = line.chars().take(200).collect();
                if cut.len() < line.len() {
                    format!("{cut}…")
                } else {
                    cut
                }
            })
        })
}

/// The host a network failure's line names — `Could not resolve host:
/// mirrors.fedoraproject.org`, `https://registry.npmjs.org/…`, `lookup
/// quay.io` — for asking whether it resolves again.
fn host_named(line: &str) -> Option<String> {
    let lower = line.to_lowercase();
    let candidate = if let Some(at) = lower.find("://") {
        &line[at + 3..]
    } else if let Some(at) = lower.find("resolve host:") {
        &line[at + "resolve host:".len()..]
    } else {
        &line[lower.find("lookup ")? + "lookup ".len()..]
    };
    let host: String = candidate
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .collect();
    (host.contains('.') && !host.ends_with('.')).then_some(host)
}

pub struct Supervisor {
    env: EnvironmentIdentity,
    events: EventBus,
    exec: ExecContext,
    state: Mutex<SupervisorState>,
    /// Whose config the container currently running (or last started) was
    /// built from. `Project` until something says otherwise, so an
    /// environment that has never run reports the working mode's authority
    /// rather than claiming a baseline it does not have.
    authority: Mutex<ConfigAuthority>,
    /// Whether the running container can host a relocated agent. Reset
    /// whenever the container changes, because it is a fact about *that*
    /// container and not about the environment.
    hosting: Mutex<AgentHosting>,
    /// A [`Supervisor::probe_agent_hosting`] is under way. Two askers —
    /// the registry after adoption, a chat that found the answer still
    /// unknown — get one probe between them, and the one in flight
    /// republishes `Running` for both.
    probing: AtomicBool,
    /// Hosting probes of this container that got no answer
    /// ([`HOSTING_ASKED_AGAIN`]); reset with the answer.
    hosting_unanswered: AtomicU32,
    /// Why this environment's VM is paused, while it is (the disk guard,
    /// `crate::provision::paused_reason`): set by the registry, which
    /// reads the pause. A frozen VM answers nothing, so what would ask it
    /// is refused at once with this, rather than left to hang.
    vm_paused: Mutex<Option<String>>,
    /// The environment's own agent asked for the reload in flight
    /// (`devcontainer_reload`, approved): when it finishes, the outcome is
    /// published as `Event::ReloadReport` for that agent's chat to hand it.
    agent_reload: AtomicBool,
    /// The next image build is from nothing — base image pulled, no layer
    /// cache — which is how an image's packages are refreshed
    /// (`crate::migration`, `Kind::Packages`). Consumed by that build.
    fresh_build: AtomicBool,
    /// How many containers the start under way, or the last one, brings
    /// up: one for a single container, a Compose project's services
    /// otherwise ([`Self::containers`]).
    containers: AtomicU64,
    /// The next start skips the image build when its tag is already there:
    /// how an environment restarts on the image another environment just
    /// rebuilt from nothing, rather than building it again. Consumed by
    /// that start.
    reuse_image: AtomicBool,
    /// This environment's live attachment to its container's agent host,
    /// if it has one. The host binds the sockets a relocated agent dials, so
    /// this is what makes relocation reachable at all — see
    /// [`crate::channel`]. Dropped whenever the container goes, because the
    /// host goes with it.
    channel: tokio::sync::Mutex<Option<Arc<EnvChannel>>>,
    /// What the IDE serves down that channel. Injected, because the MCP
    /// server and the auth proxy live in crates this one does not (and must
    /// not) depend on. `None` in the unit tests and before the window wires
    /// it up, which is honestly reported as "cannot host an agent" rather
    /// than guessed at.
    channel_services: Mutex<Option<Arc<dyn ChannelServices>>>,
    /// Hash of the config the running container was created from.
    running_hash: Mutex<Option<String>>,
    /// The running container and the user its commands run as
    /// ([`Self::container_user`]), for carrying the project's author in
    /// after the start ([`Self::carry_project_author`]).
    git_exec: Mutex<Option<(String, Option<String>)>>,
    /// The forwarded ports of the config this environment last resolved —
    /// what the file tree's Ports section lists. Recorded by
    /// `resolve_config`, so it is never a filesystem read at render time.
    declared_ports: Mutex<Vec<crate::config::PortSpec>>,
    /// Which localhost port each forwarded port is actually published on
    /// (container port → host port), filled at start and on adoption
    /// (`LABEL_PORTS`). Empty means each on its own number.
    published_ports: Mutex<std::collections::HashMap<u16, u16>>,
    /// Why the project's config was passed over at the last resolution,
    /// when a config exists and was: what the row and
    /// `devcontainer_status` say, because a checkout whose devcontainer.json
    /// is refused otherwise looks exactly like one with none — the
    /// baseline runs either way and nothing drifts — and the user who just
    /// wrote the file waits for a prompt that never comes (David,
    /// 2026-09-16: "the IDE didn't reload into it or even ask me").
    passed_over: Mutex<Option<String>>,
    /// Whether the project names no git author, as the last carry into
    /// the checkout found ([`Self::carry_repo_identity`]): `None` until one
    /// has looked. An agent's commit there fails with "Author identity
    /// unknown", and the situation says so before it tries ([`Situation`]).
    authorless: Mutex<Option<bool>>,
    /// The project config whose image would not build or pull, by the
    /// hash of the whole setup, with podman's word for why. While the
    /// files on disk are the ones that failed, resolution passes them over
    /// for the baseline — so the repair loop has a shell and a writable
    /// `.devcontainer/` instead of the rung below both, where the agent
    /// met a read-only stand-in and "File does not exist" for the config
    /// it had just written (David, 2026-09-16: "The agent is getting
    /// stymied again"). Any edit to the setup is a new attempt: the
    /// failure is forgotten and the strip offers the rebuild ("Replace
    /// this banner with the one suggesting rebuild as soon as new changes
    /// occur").
    build_failed: Mutex<Option<(String, String)>>,
    /// The line that says the last failed build could not reach the
    /// network, when that is why it failed ([`network_failure`]): such a
    /// failure is tried again rather than passed over ([`Self::reload`]).
    offline: Mutex<Option<String>>,
    /// The build under way is followed by another try should it fail for
    /// the network, so its failure is not said as the environment's.
    network_retry_follows: AtomicBool,
    /// A watch is waiting for the network to come back to build the
    /// project's environment again ([`Self::watch_for_network`]).
    network_watch: AtomicBool,
    /// This supervisor, for the watch it starts from `&self`.
    me: std::sync::Weak<Supervisor>,
    /// The failed build's own log, as it stood when it failed — before the
    /// baseline that stands in writes its build after it. What a repair is
    /// handed (David, 2026-09-23: "the prompt agent button will direct the
    /// agent to troubleshoot the *failed* build, right?"): the tail of the
    /// live log by then is the baseline's, and podman's error is lines
    /// above it.
    failed_build_log: Mutex<Option<Vec<String>>>,
    /// The lifecycle command that failed on the last start, when one did,
    /// with its exit. The container stays up and the environment runs —
    /// the command is the project's, the environment it ran in is real,
    /// and a failed `composer install` is fixed FROM that environment, not
    /// from outside it. Failing the environment instead left a usable
    /// container up with no exec target, and the agent that could have
    /// fixed the command outside any container, blind (David, 2026-09-16:
    /// "So friggin tired of these read/write errors").
    hook_failure: Mutex<Option<String>>,
    /// What the project needs that its environment turned out not to have,
    /// found by probing the container after its start
    /// (`Supervisor::probe_capabilities`): each a gap and its remedy.
    capability_gaps: Mutex<Vec<String>>,
    /// Paths the folder and the checkout both changed, differently
    /// (`sync_primary_blocking`); the primary's only.
    folder_conflicts: Mutex<Vec<std::path::PathBuf>>,
    /// The files on their way between the folder and the checkout, for the
    /// file tree's rings (`crate::transfers`). The primary's only.
    transfers: crate::transfers::Transfers,
    /// The watch on the user's folder (`watch_folder`), held for its life.
    folder_watch: Mutex<Option<Arc<Mutex<notify::RecommendedWatcher>>>>,
    /// Whether the folder's watch sends what it sees to the checkout: not
    /// before the keeper is set, while the checkout is being placed
    /// ([`Self::watch_folder_ahead`]).
    folder_live: Arc<AtomicBool>,
    /// A change the watch saw before it was live, which the first pass
    /// once it is carries ([`Self::set_keeper`]).
    folder_missed: Arc<AtomicBool>,
    /// Held for the whole of a primary sync, fetch to resnapshot: one at a
    /// time. A sync starts from half a dozen places (the folder watch, the
    /// keeper watch, the chat cadence, the file tree, a publish, a close),
    /// and two at once raced on the folder's ref locks and index, and could
    /// send an older version of a file after a newer one (review,
    /// 2026-09-23).
    folder_sync: Mutex<()>,
    /// Primary syncs finished, for a caller that waited one out to know it
    /// need not run another (`sync_peer_for_publish`).
    folder_passes: AtomicU64,
    /// What happened to this environment's git from outside its agent's
    /// conversation — the user's Push publishing its branch, the user's
    /// Pull moving it, the folder sending the user's own commits in —
    /// for the agent's next prompt to carry (`take_agent_notes`). An agent
    /// that rewrote a branch it did not know was pushed told the user to
    /// run a push that would be refused (2026-10-19).
    agent_notes: Mutex<Vec<String>>,
    /// The folder's changes on their way into Personal's checkout at a
    /// launch, while the container and the agent start beside them
    /// ([`Self::begin_catch_up`], `crate::catch_up`): what the startup page
    /// draws and what the agent is told is not here yet. `None` once a pass
    /// has landed them.
    catch_up: Mutex<Option<crate::catch_up::CatchUp>>,
    /// The agent was told the folder's changes were still on their way,
    /// and is owed word when they have landed.
    catch_up_told: AtomicBool,
    /// The environment's news for its agent, by kind, each kind its latest
    /// word: taken by whichever reaches the agent first, its next prompt or
    /// its next tool result ([`Self::post_news`], [`Self::take_news`]).
    news: Mutex<Vec<(&'static str, String)>>,
    /// A build beside's last step, for the agent's news only: what is
    /// under way is the state's (`SupervisorState::Running`'s `change`).
    beside_step: Mutex<Option<(u32, u32)>>,
    /// Whether the agent of this environment is in a turn, as its chat
    /// says ([`Self::set_turn_running`]): a built image waits for it to
    /// end before the container it lives in is replaced.
    turn: tokio::sync::watch::Sender<bool>,
    /// How many of the agent's calls are waiting, right now, for this
    /// environment's reload to settle (`devcontainer_reload`'s
    /// `wait_seconds`): a turn held only by that wait is a quiet point, or
    /// the swap waits on the turn and the turn on the swap
    /// ([`Self::wait_for_quiet`], [`Self::waiting_on_reload`]).
    reload_waiters: tokio::sync::watch::Sender<usize>,
    /// When the checkout's git was last tidied of what its replaced
    /// snapshots left (`taste_git::snapshot::TIDY_SCRIPT`).
    last_tidy: Mutex<Option<std::time::Instant>>,
    /// How long the image this start builds took the last time it was
    /// built (`crate::timings`), set before the state says `Building`, for
    /// the startup page's time left ([`Self::last_build`]).
    last_build: Mutex<Option<std::time::Duration>>,
    /// What the last hosting probe found of the IDE's own node
    /// (`Supervisor::agent_node_bin`).
    agent_node: Mutex<Option<String>>,
    /// The IDE's Task's directory in the container, when the last probe
    /// found it running there (`crate::agentnode::task_probe`).
    agent_task: Mutex<Option<String>>,
    /// The uid commands in the container run as (`podman exec` with no
    /// `--user`, as `ide_exec` runs them), asked at start; `None` until
    /// asked, or when the container would not say.
    exec_uid: Mutex<Option<u32>>,
    pending: AtomicBool,
    logs: Mutex<VecDeque<String>>,
    /// The same lines on disk, once the window that supervises this
    /// workspace has asked for it (`set_log_file`). The ring answers the
    /// console; the file answers what happened after the IDE has exited.
    log_file: Mutex<Option<Arc<taste_core::logfile::LogFile>>>,
    /// What the container itself wrote (`podman logs`), ring-buffered like
    /// the build log, and followed for as long as the container runs.
    container_logs: Arc<Mutex<VecDeque<String>>>,
    /// The `podman logs --follow` task, alive exactly while the state is
    /// `Running`. Aborting it drops the child, which is killed with it.
    /// The runtime log's followers while the container runs: `podman logs`
    /// and `podman events`, aborted together when it stops.
    log_follower: Mutex<Vec<tokio::task::AbortHandle>>,
    /// Where to ask for this environment's `.devcontainer/` watch to be
    /// re-armed: the FLEET's one watcher, not this environment's.
    ///
    /// A watcher per supervisor was one `inotify_init` per environment on a
    /// per-uid budget of 128 that the user's whole desktop session spends
    /// from too (`crate::configwatch`). Set by `ConfigWatch::add`, so the
    /// handle and the registration can never disagree; `None` in a
    /// supervisor nobody has asked to watch, which is the honest state for
    /// one built straight from a constructor in a test.
    config_watch: Mutex<Option<std::sync::Weak<crate::configwatch::ConfigWatch>>>,
    /// Serializes reload/stop/nuke: concurrent lifecycle operations (banner
    /// click + agent MCP reload) would interleave podman commands.
    lifecycle: tokio::sync::Mutex<()>,
    /// Which podman service this environment's container lives on: the
    /// host's, a machine's, or a remote one's. Every podman invocation in
    /// here goes through it, which is what makes "the environment moved
    /// into a VM" a change of one field rather than of forty call sites.
    ///
    /// Swappable for the same reason the exec target is: the registry
    /// resolves the real substrate on the runtime after the window is
    /// already up, and a supervisor that had captured the startup default
    /// would go on talking to the host forever.
    substrate: Mutex<Arc<crate::substrate::Substrate>>,
    /// Where the working copy is now. Starts as the identity's and moves
    /// once: the primary's, when the registry places it in the VM.
    checkout: Mutex<Checkout>,
    /// How this environment's checkout is put where its containers can
    /// run, when it is not there yet — the registry's placement, handed to
    /// the primary. A start that finds the checkout unhosted runs it first
    /// rather than refusing, so Rebuild pressed while the VM is still
    /// coming up does what the user meant once it is up.
    placer: Mutex<Option<Placer>>,
    /// What brings the VM this checkout is in back up, when a start finds
    /// it down (`EnvironmentRegistry::wake_vm_of`).
    waker: Mutex<Option<Placer>>,
    /// While the registry moves this environment to another VM: the step
    /// under way, in the row's words, and the state it was in before.
    /// See [`Supervisor::begin_move`].
    moving: Mutex<Option<(String, SupervisorState)>>,
    /// The VM a move is taking this environment to, once it has a name:
    /// whose story the startup page and the Logs follow from then on
    /// (`EnvironmentRegistry::vm_log_domain_for`), since the checkout
    /// still names the VM it is leaving until it is placed.
    move_target: Mutex<Option<String>>,
    /// What gives the other environments Personal's branches
    /// (`EnvironmentRegistry::share_personal`): run by the primary after
    /// each sync with the folder, and by any other environment after it
    /// syncs its peer, so one whose VM was down catches up when it is back.
    sharer: Mutex<Option<Placer>>,
    /// The grant the running container was started under, for the
    /// Resources row; `None` until one has been.
    applied_grant: Mutex<Option<crate::config::Grant>>,
    /// How this environment's files are reached when its checkout is in a
    /// VM: the keeper for that VM, once the registry has connected it.
    /// `None` until then, and always for a local checkout, whose files are
    /// simply this host's ([`Self::files`]).
    files: Mutex<Option<taste_core::files::Files>>,
    /// The keeper's watch on a remote checkout's tree, which is what drives
    /// config rechecks there in place of inotify. Dropped with the
    /// supervisor.
    remote_watch: Mutex<Option<crate::keeper::WatchHandle>>,
    /// Whether the panes are aimed at this environment, which is when its
    /// checkout's changes in a VM become the panes' events
    /// ([`Self::set_panes_watching`]). Always true for the primary.
    panes_watching: Arc<AtomicBool>,
    /// A recheck the watch has asked for and not yet run: several events
    /// in a burst make one recheck.
    recheck_pending: Arc<AtomicBool>,
    /// Held while the config mirror is refreshed (`refresh_config_mirror`)
    /// and while a build's staging copies out of it, so a build never
    /// stages a mirror half replaced.
    config_mirror: Mutex<()>,
    /// A ref moved in the checkout in the VM — a commit, by whoever made
    /// it — and a snapshot is due once the writes settle.
    snapshot_pending: Arc<AtomicBool>,
    /// The primary's changes on either side — its checkout's working tree
    /// or refs, the folder's working tree — counted as the watchers see
    /// them, and the count a snapshot and a sync that both succeeded had
    /// seen when they began ([`Supervisor::folder_in_step`]). `u64::MAX`
    /// until the first such pass: what came before it is not known.
    folder_changes: Arc<AtomicU64>,
    folder_settled: Arc<AtomicU64>,
    /// The ssh process forwarding a remote container's published ports to
    /// this host's loopback, while the container runs.
    tunnel: Mutex<Option<std::process::Child>>,
    /// What the tunnel forwards — the VM, its ssh address, and the host ports —
    /// so a state republished over an unchanged container leaves it alone.
    tunnel_shape: Mutex<Option<(String, crate::keys::SshAddr, Vec<u16>)>>,
    /// The listeners on this host's loopback relaying the forwarded ports
    /// ([`relay_port`]): aborted with the tunnel.
    relays: Mutex<Vec<tokio::task::AbortHandle>>,
    /// Personal's forwarded ports, served to this machine's other programs
    /// for as long as they are forwarded (`taste_core::discovery`).
    advertised: Mutex<Option<taste_core::discovery::Advertised>>,
    /// True when the IDE itself runs inside a container (self-hosting
    /// bootstrap): the environment is already up, and lifecycle operations
    /// on it must happen from the host IDE instead. No container runtime is
    /// forwarded in — that would put host container creation (arbitrary
    /// mounts, i.e. host root) within reach of the agent and of the repo's
    /// own build.
    inside: bool,
    /// What this environment last measured as, against the workspace's disk
    /// budget. Written by whatever walked the tree — the registry's
    /// background cadence, or the environments view's Refresh — and read by
    /// the gates, which must never walk anything themselves. `None` until
    /// the first walk lands, which is a state the readers have to handle
    /// rather than round down to zero.
    disk: Mutex<Option<DiskSample>>,
}

fn exists_containerenv() -> bool {
    std::path::Path::new("/run/.containerenv").exists()
        || std::path::Path::new("/.dockerenv").exists()
}

/// The generation of the IDE's user-namespace mapping a container was
/// started with, as a label — hashed with the mounts; see `ide_mounts`.
const LABEL_USERNS_GENERATION: &str = "taste.userns-generation";

/// The podman flags the environment's checkout is bound with: writable in
/// both modes. The baseline once bound it read-only, the physical half of
/// a safe-mode write wall that is gone (David, 2026-12-12: "this ends the
/// general restrictions during safe mode -- becoming basically a
/// non-devcontainer mode").
///
/// **`Z` on this host, `z` in a VM.** `Z` gives the bind a label private to
/// this one container, which on the host is what keeps one environment's
/// checkout out of another container's reach. In a VM it broke the design:
/// the keeper (`crate::keeper`) is a different container mounting the same
/// checkout, and once the environment's container had relabelled the files
/// for itself the keeper could neither read nor remove them (the first
/// live run's `destroy` left the checkout behind, 2026-09-21). A VM serves
/// one workspace, and every container in it is the same principal, so the
/// shared label is the honest one there.
/// A repo-supplied `--mount` spec with its private SELinux label made
/// shared: the bare `Z` option, or podman's long form `relabel=private`.
/// Everything else in the spec is left as written.
fn share_label_in_vm(mount: &str) -> String {
    mount
        .split(',')
        .map(|option| match option.trim() {
            "Z" => "z",
            "relabel=private" => "relabel=shared",
            _ => option,
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn workspace_bind_flags(shared_label: bool) -> &'static str {
    if shared_label {
        "z"
    } else {
        "Z"
    }
}

/// How a container stands in its VM's queue when the VM is contended
/// (David, 2026-09-21: "My primary env should also get first priority
/// for any resource access"). The primary weighs four times an agent
/// environment for CPU (`cpu.weight`, through `--cpu-shares`) and has its
/// whole grant as a soft floor for memory (`memory.low`, through
/// `--memory-reservation`), so under pressure the agents' pages are
/// reclaimed first; an agent environment is the first the guest's OOM
/// killer reaches for. Each is a cgroup v2 knob rootless podman may set
/// in the guest: raising a process's OOM score needs no privilege, and
/// the cpu and memory controllers are delegated to `core`.
fn priority_args(primary: bool, grant: crate::config::Grant) -> Vec<String> {
    if primary {
        vec![
            "--cpu-shares".into(),
            "1024".into(),
            "--memory-reservation".into(),
            format!("{}m", grant.memory_mib),
        ]
    } else {
        vec![
            "--cpu-shares".into(),
            "256".into(),
            "--oom-score-adj".into(),
            "500".into(),
        ]
    }
}

/// The keeper's raw watch events for the primary's tree, turned into the
/// bus events the panes already subscribe to, with a quarter second of
/// debounce so a build writing a hundred files is one refresh.
struct TreeEvents {
    tx: std::sync::mpsc::Sender<(String, String)>,
}

impl TreeEvents {
    /// Directories whose churn is machine noise (`taste_core::watcher`'s
    /// list, applied to the same paths over there).
    const NOISE: [&'static str; 4] = [
        "target",
        "node_modules",
        ".flatpak-builder",
        "build-aux/flatpak/.build",
    ];

    /// `watching` gates the publishing: a batch that ends while the panes
    /// are aimed elsewhere is dropped, and aiming them here reads the
    /// checkout afresh anyway.
    fn start(events: EventBus, root: PathBuf, watching: Arc<AtomicBool>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<(String, String)>();
        std::thread::Builder::new()
            .name("taste-keeper-tree-events".into())
            .spawn(move || {
                let debounce = std::time::Duration::from_millis(250);
                while let Ok(first) = rx.recv() {
                    let mut batch = vec![first];
                    let deadline = std::time::Instant::now() + debounce;
                    while let Ok(more) = rx
                        .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    {
                        batch.push(more);
                    }
                    if !watching.load(Ordering::SeqCst) {
                        continue;
                    }
                    let mut git = false;
                    let mut tree = false;
                    // In the order heard, each once; the set is what makes
                    // a burst of thirty thousand files a pass, not a
                    // quadratic search (2026-10-24).
                    let mut changed: Vec<PathBuf> = Vec::new();
                    let mut heard: std::collections::HashSet<PathBuf> =
                        std::collections::HashSet::new();
                    for (event, name) in batch {
                        if name == ".git" || name.starts_with(".git/") {
                            git = true;
                            continue;
                        }
                        if Self::NOISE.iter().any(|noise| name.starts_with(noise)) {
                            continue;
                        }
                        // The keeper's own write in progress: the rename
                        // that ends it is heard under the file's name.
                        if name.ends_with(".taste-part") {
                            continue;
                        }
                        // node says `rename` for a file made, removed, or
                        // renamed, and `change` for one written to.
                        if event == "rename" {
                            tree = true;
                        }
                        let path = root.join(&name);
                        if heard.insert(path.clone()) {
                            changed.push(path);
                        }
                    }
                    if git {
                        events.publish(Event::GitStatusChanged);
                    }
                    if !changed.is_empty() {
                        events.publish(Event::FilesChanged(changed));
                    }
                    if tree {
                        events.publish(Event::FileTreeChanged);
                    }
                }
            })
            .expect("spawning the tree events thread");
        Self { tx }
    }

    fn saw(&self, event: &str, name: &str) {
        let _ = self.tx.send((event.to_string(), name.to_string()));
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        // The ssh forwarding a remote container's ports has no other owner.
        if let Some(mut child) = self.tunnel.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Supervisor {
    pub fn new(
        env: EnvironmentIdentity,
        events: EventBus,
        exec: ExecContext,
        substrate: Arc<crate::substrate::Substrate>,
    ) -> Arc<Self> {
        Self::with_inside(env, events, exec, substrate, exists_containerenv())
    }

    /// Test seam: the test suite itself runs in a container, which must not
    /// flip every unit test into self-hosting semantics.
    #[doc(hidden)]
    pub fn new_outside_container_for_tests(
        env: EnvironmentIdentity,
        events: EventBus,
        exec: ExecContext,
        substrate: Arc<crate::substrate::Substrate>,
    ) -> Arc<Self> {
        Self::with_inside(env, events, exec, substrate, false)
    }

    fn with_inside(
        env: EnvironmentIdentity,
        events: EventBus,
        exec: ExecContext,
        substrate: Arc<crate::substrate::Substrate>,
        inside: bool,
    ) -> Arc<Self> {
        let checkout = env.checkout.clone();
        let env_is_primary = env.id.is_primary();
        let transfers = crate::transfers::Transfers::new(events.clone());
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            offline: Mutex::new(None),
            network_retry_follows: AtomicBool::new(false),
            network_watch: AtomicBool::new(false),
            env,
            events,
            exec,
            state: Mutex::new(SupervisorState::NoConfig),
            authority: Mutex::new(ConfigAuthority::Project),
            hosting: Mutex::new(AgentHosting::Unknown),
            probing: AtomicBool::new(false),
            hosting_unanswered: AtomicU32::new(0),
            vm_paused: Mutex::new(None),
            agent_reload: AtomicBool::new(false),
            fresh_build: AtomicBool::new(false),
            containers: AtomicU64::new(1),
            reuse_image: AtomicBool::new(false),
            channel: tokio::sync::Mutex::new(None),
            channel_services: Mutex::new(None),
            running_hash: Mutex::new(None),
            git_exec: Mutex::new(None),
            declared_ports: Mutex::new(Vec::new()),
            published_ports: Mutex::new(std::collections::HashMap::new()),
            passed_over: Mutex::new(None),
            authorless: Mutex::new(None),
            build_failed: Mutex::new(None),
            failed_build_log: Mutex::new(None),
            hook_failure: Mutex::new(None),
            capability_gaps: Mutex::new(Vec::new()),
            folder_conflicts: Mutex::new(Vec::new()),
            transfers,
            folder_watch: Mutex::new(None),
            folder_live: Arc::new(AtomicBool::new(false)),
            folder_missed: Arc::new(AtomicBool::new(false)),
            folder_sync: Mutex::new(()),
            folder_passes: AtomicU64::new(0),
            agent_notes: Mutex::new(Vec::new()),
            catch_up: Mutex::new(None),
            catch_up_told: AtomicBool::new(false),
            news: Mutex::new(Vec::new()),
            beside_step: Mutex::new(None),
            turn: tokio::sync::watch::channel(false).0,
            reload_waiters: tokio::sync::watch::channel(0).0,
            last_tidy: Mutex::new(None),
            last_build: Mutex::new(None),
            agent_node: Mutex::new(None),
            agent_task: Mutex::new(None),
            exec_uid: Mutex::new(None),
            pending: AtomicBool::new(false),
            logs: Mutex::new(VecDeque::new()),
            log_file: Mutex::new(None),
            container_logs: Arc::new(Mutex::new(VecDeque::new())),
            log_follower: Mutex::new(Vec::new()),
            config_watch: Mutex::new(None),
            lifecycle: tokio::sync::Mutex::new(()),
            checkout: Mutex::new(checkout),
            placer: Mutex::new(None),
            waker: Mutex::new(None),
            moving: Mutex::new(None),
            move_target: Mutex::new(None),
            sharer: Mutex::new(None),
            applied_grant: Mutex::new(None),
            substrate: Mutex::new(substrate),
            files: Mutex::new(None),
            remote_watch: Mutex::new(None),
            panes_watching: Arc::new(AtomicBool::new(env_is_primary)),
            recheck_pending: Arc::new(AtomicBool::new(false)),
            config_mirror: Mutex::new(()),
            snapshot_pending: Arc::new(AtomicBool::new(false)),
            folder_changes: Arc::new(AtomicU64::new(0)),
            folder_settled: Arc::new(AtomicU64::new(u64::MAX)),
            tunnel: Mutex::new(None),
            tunnel_shape: Mutex::new(None),
            relays: Mutex::new(Vec::new()),
            advertised: Mutex::new(None),
            inside,
            disk: Mutex::new(None),
        })
    }

    /// Which environment this supervisor is.
    pub fn id(&self) -> &EnvironmentId {
        &self.env.id
    }

    /// This environment's working copy — the main checkout for the primary,
    /// its clone otherwise, on this host or in a VM. Container arguments
    /// and the agent's cwd compose from its path; nothing on this host
    /// opens it without asking [`Checkout::local_path`] first.
    pub fn checkout(&self) -> Checkout {
        self.checkout.lock().unwrap().clone()
    }

    /// The registry's: the working copy is somewhere else now. The primary
    /// moves once, into the workspace's VM; the container it starts next
    /// binds the checkout where it is now.
    pub fn set_checkout(&self, checkout: Checkout) {
        *self.checkout.lock().unwrap() = checkout;
    }

    /// The registry's: say what is being done to get this environment
    /// somewhere it can run — the VM, the files service, the placement —
    /// while nothing else is known about it. Never over a state that
    /// knows more: a container that is running, or a start that failed,
    /// keeps its word.
    pub fn announce_preparing(&self, what: &str) {
        if matches!(
            self.state(),
            SupervisorState::NoConfig | SupervisorState::Preparing { .. }
        ) {
            self.set_state(SupervisorState::Preparing {
                what: what.to_string(),
            });
        }
    }

    /// The registry's: this environment is moving to another VM, now at
    /// `what`. From here until [`Supervisor::end_move`] its state is
    /// `Preparing` with the step under way, whatever else happens to it —
    /// the container's stop above all. Stopped, it read as an environment
    /// at rest: the safe-mode banner and its start button, the chat trying
    /// to start its agent anywhere it could, and nothing saying a move was
    /// minutes from done.
    pub fn begin_move(&self, what: &str) {
        let before = self.state();
        *self.moving.lock().unwrap() = Some((what.to_string(), before));
        self.set_state(SupervisorState::Preparing {
            what: what.to_string(),
        });
    }

    /// The move's next step, said as its state.
    pub fn move_step(&self, what: &str) {
        let moving = {
            let mut moving = self.moving.lock().unwrap();
            match moving.as_mut() {
                Some((step, _)) => {
                    *step = what.to_string();
                    true
                }
                None => false,
            }
        };
        if moving {
            self.set_state(SupervisorState::Preparing {
                what: what.to_string(),
            });
        }
    }

    /// The move is over. With a start to follow (`restarting`), the state
    /// is that start's to say, and stays at the move's last step until it
    /// does — set back to stopped first, it read as at rest for a moment
    /// again. Without one, the state it was in before.
    pub fn end_move(&self, restarting: bool) {
        self.move_target.lock().unwrap().take();
        let before = self.moving.lock().unwrap().take().map(|(_, before)| before);
        if let Some(before) = before.filter(|_| !restarting) {
            self.set_state(before);
        }
    }

    /// The VM the move is taking this environment to has a name: its
    /// story is this environment's from now on.
    pub fn set_move_target(&self, domain: &str) {
        if self.is_moving() {
            *self.move_target.lock().unwrap() = Some(domain.to_string());
        }
    }

    /// The VM a move under way is taking this environment to, once named.
    pub fn move_target(&self) -> Option<String> {
        self.move_target.lock().unwrap().clone()
    }

    /// Whether the registry is moving this environment.
    pub fn is_moving(&self) -> bool {
        self.moving.lock().unwrap().is_some()
    }

    /// Whether this environment's container exists, as podman says: `Err`
    /// when podman could not be asked, which is not "no".
    pub async fn container_exists(&self) -> Result<bool> {
        let status = self
            .podman(&["container".into(), "exists".into(), self.container_name()])
            .status()
            .await
            .context("asking podman for the container")?;
        match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => bail!("podman could not say whether the container exists ({status})"),
        }
    }

    /// The refusal a start gets while the environment is moving: its
    /// checkout is being carried out of the VM it would start in, and a
    /// container started there wrote into a copy the move then deleted
    /// (2026-10-22's audit). The move starts it where it lands.
    fn refuse_while_moving(&self) -> Result<()> {
        if self.is_moving() {
            bail!(
                "{} is moving to another VM; it starts there when the move ends",
                self.env.id
            );
        }
        Ok(())
    }

    /// See [`Supervisor::waker`]'s field: called by a start whose VM is not
    /// up, before anything else is tried.
    pub fn set_waker(&self, waker: Placer) {
        *self.waker.lock().unwrap() = Some(waker);
    }

    /// Say whether the panes are aimed at this environment, which is when
    /// its checkout's changes in a VM are published for them. The primary's
    /// always are; this is for the others.
    pub fn set_panes_watching(&self, watching: bool) {
        if !self.env.id.is_primary() {
            self.panes_watching.store(watching, Ordering::SeqCst);
        }
    }

    /// The ports spoken for where this environment's container publishes,
    /// for [`Self::publish_ports`]: what listens in its VM, and what this
    /// workspace's other running containers publish — a container whose
    /// pasta has not bound yet is not listening, and its label says what it
    /// will hold. A stopped one holds nothing, and is made again rather than
    /// restarted, so its label is not counted: an old one would push
    /// Personal off its own port. Whatever cannot be asked is left out,
    /// which leaves the other checks their word.
    async fn ports_taken_elsewhere(&self) -> std::collections::HashSet<u16> {
        let mut taken = std::collections::HashSet::new();
        if let Checkout::Remote { path, .. } = self.checkout() {
            let files = self.files();
            let asked = tokio::task::spawn_blocking(move || {
                files.exec(&path, &["ss".into(), "-ltnH".into()])
            })
            .await;
            if let Ok(Ok(out)) = asked {
                if out.success() {
                    taken.extend(listening_ports(&out.stdout_utf8()));
                }
            }
        }
        let key = environment::workspace_key(&self.env.workspace_root);
        let listed = self
            .podman(&[
                "ps".into(),
                "--filter".into(),
                format!("label={LABEL_WORKSPACE}={key}"),
                "--format".into(),
                format!("{{{{.Names}}}}\t{{{{.Label \"{LABEL_PORTS}\"}}}}"),
            ])
            .output()
            .await;
        if let Ok(out) = listed {
            if out.status.success() {
                let own = self.container_name();
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    let Some((name, label)) = line.split_once('\t') else {
                        continue;
                    };
                    if name != own {
                        taken.extend(parse_ports_label(label).into_iter().map(|(_, host)| host));
                    }
                }
            }
        }
        taken
    }

    /// See [`Supervisor::sharer`]'s field.
    pub fn set_sharer(&self, sharer: Placer) {
        *self.sharer.lock().unwrap() = Some(sharer);
    }

    /// Run the sharer, if there is one, logging rather than failing: a
    /// sync that worked is not undone by an environment that could not be
    /// given Personal's branches this time.
    fn share_personal(&self) {
        let sharer = self.sharer.lock().unwrap().clone();
        if let Some(sharer) = sharer {
            if let Err(e) = sharer() {
                tracing::info!("{}: Personal's branches not shared: {e:#}", self.env.id);
            }
        }
    }

    /// The registry's: how to place this checkout where it can run
    /// (`EnvironmentRegistry::place_primary_now`). Blocking; run off the
    /// reactor by the start that needs it.
    pub fn set_placer(&self, placer: Placer) {
        *self.placer.lock().unwrap() = Some(placer);
    }

    /// What this environment's container is granted under `config` with
    /// `authority`: the baseline's fixed grant, or the project config's
    /// `hostRequirements` with the default for what it leaves unsaid.
    fn grant_for(
        &self,
        config: &DevcontainerConfig,
        authority: ConfigAuthority,
    ) -> crate::config::Grant {
        match authority {
            ConfigAuthority::Baseline => crate::config::Grant::BASELINE,
            ConfigAuthority::Project => config.grant(),
        }
    }

    /// The grant its running container was started with, when one is.
    pub fn applied_grant(&self) -> Option<crate::config::Grant> {
        *self.applied_grant.lock().unwrap()
    }

    /// What placing this environment costs a VM: its project config's
    /// grant when it has one, the baseline's otherwise. Read off the
    /// config where it is (the mirror, for a checkout in a VM).
    pub fn grant(&self) -> crate::config::Grant {
        match DevcontainerConfig::discover(&self.config_root()) {
            Ok(Some(config)) => config.grant(),
            _ => crate::config::Grant::BASELINE,
        }
    }

    /// Refuse to start, with the reason in the state the row and the
    /// banner read, and as the error the caller gets.
    fn refuse_start(&self, message: String) -> anyhow::Error {
        self.log(format!("refusing to start: {message}"));
        self.set_state(SupervisorState::Failed {
            message: message.clone(),
        });
        self.set_pending(false);
        anyhow::anyhow!("{message}")
    }

    /// The repository on this host holding this environment's refs. What
    /// review, publish, and history read. The same directory as the
    /// checkout when that is local.
    pub fn peer(&self) -> &Path {
        &self.env.peer
    }

    /// Where `.devcontainer/` is read from on this host: the checkout
    /// itself when it is here, and a host-side mirror of the config
    /// directory when the checkout is in a VM. The supervisor's every
    /// config read goes through this one path, so discovery, hashing and
    /// staging never learn where the files really are.
    pub fn config_root(&self) -> PathBuf {
        match self.checkout() {
            Checkout::Local(path) => path,
            Checkout::Remote { .. } => {
                environment::env_dir(&self.env.workspace_root, &self.env.id).join("config")
            }
        }
    }

    /// How this environment's files are reached: this host's filesystem
    /// for a local checkout, the VM's keeper for a remote one — or, until
    /// the registry has connected that keeper, a service that refuses
    /// every call with the reason, so a read of a path that is not on this
    /// host says where the files are rather than "no such file".
    pub fn files(&self) -> taste_core::files::Files {
        match self.checkout() {
            Checkout::Local(_) => taste_core::files::Files::Local,
            Checkout::Remote { vm, .. } => {
                self.files.lock().unwrap().clone().unwrap_or_else(|| {
                    taste_core::files::Files::unavailable(format!(
                        "the files service for VM {vm} is not connected"
                    ))
                })
            }
        }
    }

    /// The registry's: connect this environment's files to its VM's
    /// keeper, and let the keeper's watch on the checkout drive config
    /// rechecks — the job inotify does for a checkout on this host.
    pub fn set_keeper(self: &Arc<Self>, keeper: Arc<crate::keeper::Keeper>) {
        *self.files.lock().unwrap() = Some(taste_core::files::Files::Remote(keeper.clone()));
        let Checkout::Remote { path, .. } = self.checkout() else {
            return;
        };
        let weak = Arc::downgrade(self);
        let pending = self.recheck_pending.clone();
        let snapshot_pending = self.snapshot_pending.clone();
        let folder_changes = self.folder_changes.clone();
        // When the working tree or a ref last changed: the snapshot waits
        // for the checkout to be quiet.
        let last_change = Arc::new(Mutex::new(std::time::Instant::now()));
        let primary = self.env.id.is_primary();
        let folder_events = self.events.clone();
        let transfers = self.transfers.clone();
        // Which of the working tree's changes the mirror carries, judged by
        // the folder's rules, which mirror the checkout's tracked ones.
        let carried = ChangeJudge::for_folder(primary.then_some(self.env.peer.as_path()));
        if primary {
            self.folder_live.store(true, Ordering::SeqCst);
            self.watch_folder(carried.clone());
            // What the folder changed while the checkout was being placed
            // — a file saved while the environment came up, after the
            // seed's snapshot — goes now, rather than with whatever
            // change comes next.
            if self.folder_missed.swap(false, Ordering::SeqCst) {
                let weak = Arc::downgrade(self);
                std::thread::spawn(move || {
                    if let Some(supervisor) = weak.upgrade() {
                        if let Err(e) = supervisor.sync_peer_blocking() {
                            tracing::warn!("sync after a change made during placement: {e:#}");
                        }
                    }
                });
            }
        }
        // The tree the panes show has its changes over there become the
        // events inotify would have raised here — the editor reloads, the
        // tree restyles, the dots move — debounced the way
        // `taste_core::watcher` debounces. The primary's always; another
        // environment's while the panes are aimed at it and not a moment
        // longer, since an agent's churn belongs to no pane until someone
        // is looking (David, 2026-10-04: "The file tree should update
        // whenever the files change" — a pull in an agent environment's
        // shell never reached its tree).
        let tree_events = TreeEvents::start(
            self.events.clone(),
            path.clone(),
            self.panes_watching.clone(),
        );
        let watch = keeper.watch(&path, move |event, name| {
            tree_events.saw(&event, &name);
            // A ref moved — HEAD, a branch, the packed refs: a commit, a
            // checkout, a reset, by the tree, the agent, or a shell. The
            // snapshot and the peer sync follow two seconds later, once
            // git has finished its several writes (David, 2026-09-21:
            // "Snapshot on commit, too"), so the folder has the commit and
            // the ref that restores the working copy as it stands after it.
            // A submodule's are under `.git/modules/<name>/`, and move its
            // own pair (`crate::peer::sync_primary_peer_with`).
            // The checkout's excludes, which the pass carries to the
            // folder (`crate::peer::share_excludes`), start one too.
            let ref_moved = match git_part(&name) {
                Some((false, "info/exclude")) if primary => {
                    carried.rules_moved();
                    true
                }
                Some((false, inside)) => {
                    inside == "HEAD" || inside == "packed-refs" || inside.starts_with("refs/heads/")
                }
                Some((true, inside)) => moves_a_ref(inside, false),
                None => false,
            };
            // And for the primary, any change to its working tree: the
            // folder mirrors it (`taste_git::mirror`), so a saved file or
            // an agent's edit reaches the folder two seconds after the
            // last write of a burst (David, 2026-09-23: "keep my local
            // checkout/working copy updated from the VM data"). Git's own
            // files are not the working tree, and a build's output churns
            // without being anything git would show.
            let worktree_changed =
                primary && git_part(&name).is_none() && !name.is_empty() && carried.counts(&name);
            if worktree_changed {
                transfers.changed(Path::new(&name), false);
            }
            if worktree_changed && !snapshot_pending.load(Ordering::SeqCst) {
                folder_events.publish(Event::FolderSync(taste_core::FolderSync::Pending));
            }
            if ref_moved || worktree_changed {
                *last_change.lock().unwrap() = std::time::Instant::now();
                if primary {
                    folder_changes.fetch_add(1, Ordering::SeqCst);
                }
            }
            if (ref_moved || worktree_changed) && !snapshot_pending.swap(true, Ordering::SeqCst) {
                let weak = weak.clone();
                let snapshot_pending = snapshot_pending.clone();
                let folder_events = folder_events.clone();
                let last_change = last_change.clone();
                std::thread::spawn(move || {
                    // Two seconds after the LAST change, not the first, and
                    // no more than five minutes after the first. A file
                    // written over minutes — a backup — was snapshotted
                    // every few seconds as it grew, each snapshot another
                    // copy of it in the checkout's git, and a 16 GiB VM
                    // filled (2026-10-12). The bound is for a tree that
                    // never goes quiet, which still reaches the folder.
                    let quiet = std::time::Duration::from_secs(2);
                    let bound = std::time::Duration::from_secs(300);
                    let first = std::time::Instant::now();
                    loop {
                        let since = last_change.lock().unwrap().elapsed();
                        if since >= quiet || first.elapsed() >= bound {
                            break;
                        }
                        std::thread::sleep(quiet - since);
                    }
                    snapshot_pending.store(false, Ordering::SeqCst);
                    if let Some(supervisor) = weak.upgrade() {
                        // The pass marks the folder in step itself
                        // (`sync_peer_blocking`).
                        let snapshot = supervisor.snapshot_and_sync_blocking();
                        if let Err(e) = &snapshot {
                            tracing::warn!("snapshot and sync after a change in the VM: {e:#}");
                        }
                        // Said where the user looks, not only in the log:
                        // a sync that stopped for two hours went unseen
                        // (2026-10-11). After the pass, so its "done" does
                        // not cover it.
                        if let (true, Err(e)) = (primary, snapshot) {
                            folder_events.publish(Event::FolderSync(
                                taste_core::FolderSync::Failed {
                                    reason: plain_failure(
                                        Some(
                                            "Personal's working copy could not be snapshotted \
                                             and brought here, so your folder is not following it",
                                        ),
                                        &e,
                                    ),
                                },
                            ));
                        }
                    }
                });
            }
            // The config: a burst of edits under .devcontainer/ is one
            // recheck, a quarter second after the first, on a thread of
            // its own — never on the watch's, which must keep draining.
            if !name.starts_with(".devcontainer") {
                return;
            }
            if pending.swap(true, Ordering::SeqCst) {
                return;
            }
            let weak = weak.clone();
            let pending = pending.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(250));
                pending.store(false, Ordering::SeqCst);
                if let Some(supervisor) = weak.upgrade() {
                    if let Err(e) = supervisor.recheck() {
                        tracing::warn!("recheck after a change in the VM failed: {e:#}");
                    }
                }
            });
        });
        match watch {
            Ok(handle) => *self.remote_watch.lock().unwrap() = Some(handle),
            Err(e) => self.log(format!(
                "the checkout in the VM cannot be watched ({e}); config changes there are \
                 noticed on the IDE's own cadence"
            )),
        }
    }

    /// Test seam: the files without a keeper to watch with.
    #[doc(hidden)]
    pub fn set_files(&self, files: taste_core::files::Files) {
        *self.files.lock().unwrap() = Some(files);
    }

    /// A remote container's published ports live on the VM's loopback;
    /// this brings them to this host's, where the port tab, the browser
    /// face, and the user's own tools expect them. One ssh per container,
    /// started when it runs and ended when it stops; nothing for a local
    /// checkout, whose ports were published here in the first place.
    fn sync_tunnel(&self, state: &SupervisorState) {
        if self.checkout().is_local() {
            return;
        }
        if !matches!(state, SupervisorState::Running { .. }) {
            self.stop_tunnel();
            self.advertised.lock().unwrap().take();
            return;
        }
        let forwards: Vec<u16> = {
            let mut hosts: Vec<u16> = self
                .published_ports
                .lock()
                .unwrap()
                .values()
                .copied()
                .collect();
            hosts.sort_unstable();
            hosts
        };
        let Some(vm) = self.substrate().vm_details().cloned() else {
            self.stop_tunnel();
            return;
        };
        // Forwarding exactly this already, through a tunnel still up: a
        // state republished (the hosting probe's) is no reason to drop
        // every open connection and forward again, which it was at every
        // start.
        let shape = (vm.domain.clone(), vm.ssh, forwards.clone());
        let alive = self
            .tunnel
            .lock()
            .unwrap()
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(None)));
        if alive && self.tunnel_shape.lock().unwrap().as_ref() == Some(&shape) {
            return;
        }
        self.stop_tunnel();
        let keys = crate::keys::Keys::for_workspace(&self.env.workspace_root);
        // The counters beside the forward: bytes through each published
        // port, both ways, counted in the guest (`crate::ports`). Off this
        // thread — it is an ssh — and removed with the ports.
        {
            let keys = keys.clone();
            let vm = vm.clone();
            let env = self.env.id.clone();
            let forwards = forwards.clone();
            std::thread::Builder::new()
                .name("taste-port-counters".into())
                .spawn(move || {
                    if let Err(e) = crate::ports::sync_counters(&keys, &vm, &env, &forwards) {
                        tracing::warn!("port counters for {env} in VM {}: {e:#}", vm.domain);
                    }
                })
                .ok();
        }
        if forwards.is_empty() {
            self.advertised.lock().unwrap().take();
            return;
        }
        // Relayed by the IDE where it has a runtime to do it on: the tunnel
        // forwards each port to a socket of the IDE's, and the IDE listens
        // on the port, so it sees each connection — and can start the
        // port's service before passing it on (`crate::activation`). The
        // port is then held by the IDE's process and goes with it, where a
        // tunnel left by a killed IDE held it until something reaped it.
        let relay = tokio::runtime::Handle::try_current().ok();
        let sockets: Vec<(u16, PathBuf)> = forwards
            .iter()
            .map(|host| (*host, self.forward_socket(*host)))
            .collect();
        let (program, args) = if relay.is_some() {
            keys.ssh_relay_argv(vm.ssh, &sockets)
        } else {
            keys.ssh_tunnel_argv(vm.ssh, &forwards)
        };
        let mut command = std::process::Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Ended with this process, however it ends. Drop kills the tunnel,
        // but a window that exits drops no supervisor, so each hand-over to
        // the keeper left its window's tunnel running under systemd, one
        // ssh per restart (2026-12-10). Spawned from the thread that lives
        // as long as the process, since Linux counts the spawning thread
        // as the parent whose death is signalled.
        // SAFETY: prctl is async-signal-safe, and the closure allocates
        // nothing between fork and exec.
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        match crate::cloud::spawn_for_life(command) {
            Ok(child) => {
                *self.tunnel.lock().unwrap() = Some(child);
                *self.tunnel_shape.lock().unwrap() = Some(shape);
                if let Some(runtime) = &relay {
                    self.start_relays(runtime, &sockets);
                }
                self.advertise_ports();
                self.log(format!(
                    "forwarding localhost:{} from VM {}{}",
                    forwards
                        .iter()
                        .map(u16::to_string)
                        .collect::<Vec<_>>()
                        .join(", localhost:"),
                    vm.domain,
                    if relay.is_some() {
                        ", relayed by the IDE"
                    } else {
                        ""
                    }
                ));
            }
            Err(e) => self.log(format!(
                "the ports published in VM {} could not be forwarded here: {e}",
                vm.domain
            )),
        }
    }

    /// Personal's ports, as they now answer on this host, written where this
    /// machine's other programs look (`taste_core::discovery`). Personal's
    /// only: the user's own environment is the one whose services a local
    /// tool means.
    fn advertise_ports(&self) {
        if !self.env.id.is_primary() {
            return;
        }
        let ports: Vec<taste_core::discovery::Port> = self
            .ports()
            .into_iter()
            .map(|spec| taste_core::discovery::Port {
                url: spec.url(),
                port: spec.port,
                host: "127.0.0.1".into(),
                host_port: spec.host,
                label: spec.label.clone().filter(|l| !l.trim().is_empty()),
                protocol: spec.protocol.clone(),
            })
            .collect();
        let mut advertised = self.advertised.lock().unwrap();
        // What a crashed IDE left, before this one's own goes beside it.
        if advertised.is_none() {
            taste_core::discovery::sweep();
        }
        if let Err(e) = taste_core::discovery::advertise(
            &mut advertised,
            &self.workspace_key(),
            &self.env.workspace_root,
            ports,
        ) {
            tracing::warn!("advertising Personal's ports to this machine: {e:#}");
        }
    }

    /// Let go of the ports this process listens on for the tunnel, and
    /// leave the tunnel: a keeper asked to stop does this before it
    /// drains, so the window that asked can take them at once, rather than
    /// when the drain ends (`taste_serve::keeper`). The tunnel's sockets
    /// are where the returning window's own tunnel binds, so they are not
    /// this process's to remove.
    pub fn release_ports(&self) {
        for relay in self.relays.lock().unwrap().drain(..) {
            relay.abort();
        }
    }

    fn stop_tunnel(&self) {
        self.release_ports();
        if let Some(mut child) = self.tunnel.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some((_, _, forwards)) = self.tunnel_shape.lock().unwrap().take() {
            for host in forwards {
                let _ = std::fs::remove_file(self.forward_socket(host));
            }
        }
    }

    /// Where the tunnel hands this environment's `host` port to the IDE.
    fn forward_socket(&self, host: u16) -> PathBuf {
        taste_core::mcp::runtime_socket(&format!(
            "taste-{}-{}-port-{host}.sock",
            self.workspace_key(),
            self.env.id
        ))
    }

    /// Listen on this host's loopbacks for each forwarded port, and relay
    /// what connects to the tunnel's socket for it ([`relay_port`]).
    fn start_relays(&self, runtime: &tokio::runtime::Handle, sockets: &[(u16, PathBuf)]) {
        let container_port: std::collections::HashMap<u16, u16> = self
            .published_ports
            .lock()
            .unwrap()
            .iter()
            .map(|(port, host)| (*host, *port))
            .collect();
        let loopbacks: Vec<std::net::IpAddr> =
            std::iter::once(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
                .chain(
                    taste_core::network::ipv6_loopback()
                        .then_some(std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)),
                )
                .collect();
        let mut relays = self.relays.lock().unwrap();
        for (host, socket) in sockets {
            let port = container_port.get(host).copied().unwrap_or(*host);
            for address in &loopbacks {
                let task = runtime.spawn(relay_port(
                    self.env.id.clone(),
                    *address,
                    *host,
                    port,
                    socket.clone(),
                ));
                relays.push(task.abort_handle());
            }
        }
    }

    /// Run a blocking files call from wherever this is. A local checkout's
    /// call is `std::fs` and runs in place, as it always did; a remote one
    /// is a round trip to the VM, which on a runtime worker is moved off
    /// the reactor first so the worker is not held for it.
    fn with_files<T>(&self, f: impl FnOnce(&taste_core::files::Files) -> T) -> T {
        let files = self.files();
        if files.is_local() {
            return f(&files);
        }
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| f(&files))
            }
            _ => f(&files),
        }
    }

    /// Make a directory inside the checkout, wherever the checkout is.
    fn make_dir_in_checkout(&self, dir: &Path) -> std::io::Result<()> {
        self.with_files(|files| files.mkdir_all(dir))
    }

    /// Whether a path exists inside the checkout, wherever the checkout is.
    fn exists_in_checkout(&self, path: &Path) -> bool {
        self.with_files(|files| files.exists(path))
    }

    /// Bring the host-side mirror of a remote checkout's `.devcontainer/`
    /// (and `.devcontainer.json`) up to date, so every config read the
    /// supervisor makes — discovery, hashing, staging the build context —
    /// reads the same bytes the checkout has without knowing where the
    /// checkout is. A local checkout has no mirror and this does nothing.
    ///
    /// Whole, not incremental: the config directory is a handful of small
    /// files, and a mirror that could hold a file the checkout no longer
    /// has would be a config that could not be removed.
    pub fn refresh_config_mirror(&self) -> Result<()> {
        if self.checkout().is_local() {
            return Ok(());
        }
        let mirror = self.config_root();
        // Fetched beside the mirror, never into it: the reads go over the
        // network, and a mirror deleted and refilled in place was, for
        // as long as they took, a config missing or half there to every
        // reader — a build's staging among them, which failed and left
        // the project's environment unbuilt (2026-12-21).
        let next = mirror.with_file_name("config.next");
        let root = self.checkout().path().to_path_buf();
        self.with_files(|files| -> Result<()> {
            // Not connected yet — the VM still coming up — reads as a
            // checkout with no config at all; the last copy stays instead.
            if !files.is_connected() {
                bail!("{}", files.describe());
            }
            // One refresh at a time, and no staging while one runs: a
            // build waits for the mirror to be whole, then copies it.
            let _mirror = self.config_mirror.lock().unwrap();
            let _ = std::fs::remove_dir_all(&next);
            std::fs::create_dir_all(&next)
                .with_context(|| format!("creating the config mirror {}", next.display()))?;
            let single = root.join(".devcontainer.json");
            if files.is_file(&single) {
                std::fs::write(next.join(".devcontainer.json"), files.read(&single)?)?;
            }
            let dir = root.join(".devcontainer");
            if files.is_dir(&dir) {
                mirror_tree(files, &dir, &next.join(".devcontainer"), 0)?;
            }
            // A Compose config's files, wherever in the checkout they are:
            // `../docker-compose.yml` at the repository's root is common,
            // and what is not copied here neither hashes nor validates.
            if let Ok(Some(config)) = DevcontainerConfig::discover(&next) {
                for file in config.compose_files() {
                    let Ok(relative) = file.strip_prefix(&next) else {
                        continue;
                    };
                    let copy = next.join(relative);
                    if copy.exists() {
                        continue;
                    }
                    if let Ok(bytes) = files.read(&root.join(relative)) {
                        if let Some(parent) = copy.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        std::fs::write(&copy, bytes)?;
                    }
                }
            }
            // The same files as before, which is nearly every recheck:
            // nothing changes under anyone.
            if same_tree(&next, &mirror) {
                let _ = std::fs::remove_dir_all(&next);
                return Ok(());
            }
            let old = mirror.with_file_name("config.old");
            let _ = std::fs::remove_dir_all(&old);
            if mirror.exists() {
                std::fs::rename(&mirror, &old).with_context(|| {
                    format!("setting the config mirror {} aside", mirror.display())
                })?;
            }
            std::fs::rename(&next, &mirror).with_context(|| {
                format!("putting the config mirror {} in place", mirror.display())
            })?;
            let _ = std::fs::remove_dir_all(&old);
            Ok(())
        })
    }

    /// Walk the checkout for its footprint — on this host. A checkout in a
    /// VM is not walked from here, and comes back as an empty walk, which
    /// the fleet reports as unmeasured rather than as zero.
    async fn walk(&self, prune_ignored: bool) -> CheckoutWalk {
        let Some(checkout) = self.checkout().local_path().map(Path::to_path_buf) else {
            return CheckoutWalk::default();
        };
        tokio::task::spawn_blocking(move || walk_checkout(&checkout, prune_ignored))
            .await
            .unwrap_or_default()
    }

    /// Snapshot the working copy onto this environment's snapshot ref
    /// (`taste_git::snapshot`), wherever the working copy is. `None` when
    /// the checkout is not a repository. Blocking — the object database is
    /// written — so it is called off the GTK thread.
    ///
    /// Here rather than in the chat pane because the pane knows when to
    /// snapshot and the supervisor knows where the files are; a checkout in
    /// a VM is snapshotted over there, and the pane must not have to know.
    pub fn snapshot_blocking(&self) -> Result<Option<taste_git::Snapshot>> {
        let name = taste_git::snapshot_ref(self.env.id.as_str());
        match self.checkout() {
            Checkout::Local(root) => {
                let Some(git) = taste_git::GitWorkspace::discover(&root) else {
                    return Ok(None);
                };
                git.snapshot_worktree(&name).map(Some)
            }
            // Over there, by the same definition spelled as git plumbing
            // (`taste_git::snapshot::script`), then the ref — and the
            // branches with it — fetched home to the peer, which is what
            // review and publish read.
            Checkout::Remote { vm, path } => {
                let files = self.files();
                let script = taste_git::snapshot::script(&name)?;
                let out = files
                    .exec(&path, &["sh".into(), "-c".into(), script])
                    .with_context(|| format!("snapshotting {} in VM {vm}", self.env.id))?;
                if !out.success() {
                    bail!(
                        "snapshotting {} in VM {vm}: {}",
                        self.env.id,
                        out.stderr_utf8().trim()
                    );
                }
                let snapshot = taste_git::snapshot::parse_script_output(&out.stdout_utf8())?;
                if snapshot.wrote {
                    self.sync_peer_blocking()?;
                    self.tidy_checkout(&files, &path);
                }
                Ok(Some(snapshot))
            }
        }
    }

    /// A snapshot of the checkout and the peer brought up to date with it,
    /// in ONE pass. Personal's pass in a VM takes the snapshot itself
    /// (`crate::peer::sync_primary_peer_with`), so a snapshot first was the
    /// same work twice; and a snapshot in a VM that wrote syncs the peer on
    /// its own ([`Self::snapshot_blocking`]), so the sync every caller made
    /// after it was a second whole pass — on php-src, eighteen seconds
    /// each, which kept the folder out of step through every burst of
    /// edits (2026-10-26). A snapshot that fails is tried again after the
    /// sync, which repairs a damaged object it meets (`crate::repair`).
    pub fn snapshot_and_sync_blocking(&self) -> Result<()> {
        if let Checkout::Remote { path, .. } = self.checkout() {
            if self.env.id.is_primary() {
                self.sync_peer_blocking()?;
                self.tidy_checkout(&self.files(), &path);
                return Ok(());
            }
        }
        match self.snapshot_blocking() {
            Ok(snapshot) => {
                let synced = !self.checkout().is_local() && snapshot.is_some_and(|s| s.wrote);
                if !synced {
                    self.sync_peer_blocking()?;
                }
                Ok(())
            }
            Err(e) => {
                tracing::warn!(
                    "snapshotting {}: {e:#}; trying again after a sync",
                    self.env.id
                );
                self.sync_peer_blocking()?;
                self.snapshot_blocking().map(|_| ())
            }
        }
    }

    /// Clear what the checkout's replaced snapshots left in its git
    /// (`taste_git::snapshot::TIDY_SCRIPT`), at most every ten minutes,
    /// the first time at once. Best effort: a tidy that fails costs disk,
    /// not work, and is said in the log.
    fn tidy_checkout(&self, files: &taste_core::files::Files, path: &Path) {
        {
            let mut last = self.last_tidy.lock().unwrap();
            if last.is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(600)) {
                return;
            }
            *last = Some(std::time::Instant::now());
        }
        let script = taste_git::snapshot::TIDY_SCRIPT.to_string();
        match files.exec(path, &["sh".into(), "-c".into(), script]) {
            Ok(out) if out.success() => {
                let freed = taste_git::snapshot::tidy_freed(&out.stdout_utf8());
                if freed >= 1024 * 1024 {
                    self.log(format!(
                        "cleared {:.1} MB its replaced snapshots left in the checkout's git",
                        freed as f64 / 1e6
                    ));
                }
            }
            Ok(out) => tracing::warn!("tidying the checkout's git: {}", out.stderr_utf8().trim()),
            Err(e) => tracing::warn!("tidying the checkout's git: {e:#}"),
        }
    }

    /// Bring this environment's peer up to date with its checkout in the
    /// VM: the refs, and for the primary the folder's working tree too
    /// (`crate::peer::sync_primary_peer`). Nothing for a local checkout,
    /// which is its own repository. Blocking; the file tree runs it after
    /// every commit, switch, or rebase it makes over there, and the
    /// snapshot cadence after every snapshot that wrote.
    /// Personal's branches brought home for a publish, within `wait`: a
    /// pass of its own when none is running; when one is, that pass, waited
    /// out, since it brings them home too; and when it is still going at
    /// `wait`, none — `false`, and the publish is measured against the
    /// folder's copy as the last pass left it. A publish used to take the
    /// lock and then run a whole pass of its own behind one already moving
    /// a large file, and ran out the tool watchdog (2026-10-17).
    pub fn sync_peer_for_publish(self: &Arc<Self>, wait: std::time::Duration) -> Result<bool> {
        if !self.env.id.is_primary() || self.checkout().is_local() {
            self.sync_peer_blocking()?;
            return Ok(true);
        }
        let before = self.folder_passes.load(Ordering::SeqCst);
        let deadline = std::time::Instant::now() + wait;
        let started = std::time::Instant::now();
        // A pass this publish starts itself is held to what is left of the
        // wait too: it runs on, in the background, and the publish goes
        // against the folder's copy of the branches. Run inline, a pass
        // that could not settle held a publish past the tool's watchdog,
        // twice (2026-10-26, php-src's `ident` files).
        let run_pass = |deadline: std::time::Instant| -> Result<bool> {
            let (done, finished) = std::sync::mpsc::channel();
            let supervisor = self.clone();
            std::thread::spawn(move || {
                let _ = done.send(supervisor.sync_peer_blocking());
            });
            match finished
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            {
                Ok(pass) => pass.map(|()| true),
                Err(_) => {
                    tracing::warn!(
                        "publish: Personal's sync was still running after {} s; publishing \
                         against the folder's copy of its branches",
                        started.elapsed().as_secs()
                    );
                    Ok(false)
                }
            }
        };
        loop {
            match self.folder_sync.try_lock() {
                Ok(guard) => {
                    drop(guard);
                    if self.folder_passes.load(Ordering::SeqCst) != before {
                        tracing::info!(
                            "publish: waited {} s for Personal's sync in progress, which \
                             brought the branches home",
                            started.elapsed().as_secs()
                        );
                        return Ok(true);
                    }
                    return run_pass(deadline);
                }
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    return run_pass(deadline);
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        tracing::warn!(
                            "publish: Personal's sync was still running after {} s; \
                             publishing against the folder's copy of its branches",
                            wait.as_secs()
                        );
                        return Ok(false);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
        }
    }

    /// Tell this environment's agent, with its next prompt, something that
    /// happened to its git from outside its conversation. The newest few
    /// are kept: a note is about the branch as it stands, and a pile of
    /// them is noise.
    pub fn note_for_agent(&self, note: impl Into<String>) {
        const KEPT: usize = 4;
        let note = note.into();
        let mut notes = self.agent_notes.lock().unwrap();
        notes.retain(|kept| *kept != note);
        notes.push(note);
        let excess = notes.len().saturating_sub(KEPT);
        notes.drain(..excess);
    }

    /// The notes for the agent's next prompt, taken: each is said once.
    pub fn take_agent_notes(&self) -> Vec<String> {
        std::mem::take(&mut *self.agent_notes.lock().unwrap())
    }

    pub fn sync_peer_blocking(&self) -> Result<()> {
        let Checkout::Remote { vm, path } = self.checkout() else {
            return Ok(());
        };
        let vm_info = self
            .substrate()
            .vm_details()
            .cloned()
            .with_context(|| format!("{}'s substrate is not its VM {vm}", self.env.id))?;
        let keys = crate::keys::Keys::for_workspace(&self.env.workspace_root);
        // The primary's peer is the user's own folder, with branches of
        // its own; an agent environment's is refs only, and takes the
        // checkout's word whole.
        if self.env.id.is_primary() {
            self.primary_pass(&vm_info, &keys, &path, None)?;
        } else {
            crate::peer::fetch_from_guest(
                &self.env.peer,
                &vm_info,
                &keys,
                &path,
                &crate::peer::PEER_REFSPECS,
            )?;
        }
        self.share_personal();
        Ok(())
    }

    /// `paths` (from the checkout's root) brought into agreement between the
    /// folder and Personal's checkout ahead of everything else, waiting at
    /// most `wait` for it: an agent's `ide_sync_wait`. Each round is a pass
    /// of its own, one at a time with the rest, that goes into only the
    /// submodules on the way to the paths ([`crate::peer::focusing`]); what
    /// each path came to is read from both sides' snapshots once the pass
    /// is over ([`crate::peer::sides_at`]). A pass under way is waited out
    /// first, within `wait`. Never on the main thread: minutes, at worst.
    pub fn sync_paths_blocking(
        self: &Arc<Self>,
        paths: &[PathBuf],
        wait: std::time::Duration,
    ) -> Result<Vec<(PathBuf, PathSync)>> {
        if !self.env.id.is_primary() {
            bail!(
                "only Personal's files are synced with the user's folder; this environment's \
                 checkout has no folder"
            );
        }
        let Checkout::Remote { path, .. } = self.checkout() else {
            bail!("Personal's checkout is the folder itself here, so there is nothing to sync");
        };
        for rel in paths {
            let plain = rel
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
            if !plain || rel.as_os_str().is_empty() {
                bail!(
                    "{}: give a path relative to the checkout's root, without `..`",
                    rel.display()
                );
            }
            if rel.starts_with(".git") {
                bail!("{}: git's own directory is not synced", rel.display());
            }
        }
        let deadline = std::time::Instant::now() + wait;
        let held: Vec<(PathBuf, PathBuf)> = paths
            .iter()
            .map(|rel| crate::peer::holder_of(&self.env.peer, rel))
            .collect();
        // A side that could not be read is no answer: two empty lists would
        // read as a path on neither side.
        let sides = |n: usize| {
            crate::peer::sides_at(&held[n].0, &held[n].1)
                .inspect_err(|e| {
                    tracing::warn!("{}: reading both sides: {e:#}", paths[n].display())
                })
                .ok()
        };
        let before: Vec<Option<(String, String)>> = (0..paths.len()).map(sides).collect();
        let focus: Vec<PathBuf> = paths.iter().map(|rel| self.env.peer.join(rel)).collect();
        let mut found: Vec<Option<PathSync>> = vec![None; paths.len()];
        let mut quiet = 0;
        let mut note = None;
        while found.iter().any(Option::is_none) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            // The pass on a thread of its own, so the wait holds however long
            // it runs; one that outlasts it finishes in the background.
            let (done, finished) = std::sync::mpsc::channel();
            let me = self.clone();
            let focus = focus.clone();
            std::thread::spawn(move || {
                let _ = done.send(me.focused_pass(focus));
            });
            let sync = match finished.recv_timeout(left) {
                Ok(sync) => sync?,
                Err(_) => break,
            };
            for (n, rel) in paths.iter().enumerate() {
                if found[n].is_some() {
                    continue;
                }
                let crossing = |c: &PathBuf| c.starts_with(rel) || rel.starts_with(c);
                if sync.conflicts.iter().any(crossing) {
                    found[n] = Some(PathSync::Conflict);
                    continue;
                }
                let Some((here, there)) = sides(n) else {
                    continue;
                };
                if here != there {
                    continue;
                }
                found[n] = Some(if !here.is_empty() {
                    // Agreed already: the same, and alike, before the first
                    // pass as after it.
                    let was = before[n].as_ref();
                    if was.is_some_and(|(h, t)| *h == here && *t == there) {
                        PathSync::Agreed
                    } else {
                        PathSync::Arrived
                    }
                } else {
                    let (repo, inner) = &held[n];
                    let in_folder = std::fs::symlink_metadata(repo.join(inner));
                    let in_checkout = self.files().stat(&path.join(rel)).is_ok();
                    match (&in_folder, in_checkout) {
                        (Err(_), false) => PathSync::Absent,
                        _ => {
                            let is_dir = in_folder.as_ref().is_ok_and(|m| m.is_dir());
                            let repo_rel = repo
                                .strip_prefix(&self.env.peer)
                                .map(Path::to_path_buf)
                                .unwrap_or_default();
                            PathSync::Ignored {
                                rule: crate::peer::ignoring_rule(repo, inner),
                                attribute: taste_git::sync_ignored::path_line(inner, is_dir),
                                attributes_file: repo_rel.join(".gitattributes"),
                            }
                        }
                    }
                });
            }
            let moved = sync.sent > 0 || sync.received > 0 || sync.pushed;
            note = sync.note.clone();
            quiet = if moved { 0 } else { quiet + 1 };
            // Two passes that moved nothing, and still apart: nothing a third
            // would do differently.
            if quiet >= 2 {
                break;
            }
        }
        Ok(paths
            .iter()
            .zip(found)
            .map(|(rel, found)| {
                let found = found.unwrap_or_else(|| {
                    let (files, moved, total) = self.transfers.progress(rel);
                    if quiet >= 2 {
                        PathSync::Held {
                            reason: note.clone().unwrap_or_else(|| {
                                "the two sides differ and a pass moved nothing; the sync's \
                                 state is on the title bar's cloud"
                                    .into()
                            }),
                        }
                    } else {
                        PathSync::InTransit {
                            files,
                            moved,
                            total,
                        }
                    }
                });
                (rel.clone(), found)
            })
            .collect())
    }

    /// A pass of Personal's for [`Self::sync_paths_blocking`], into only the
    /// submodules on the way to `focus`, one at a time with every other.
    /// It settles nothing for the whole folder (`folder_settled`), since it
    /// did not look at all of it.
    fn focused_pass(&self, focus: Vec<PathBuf>) -> Result<crate::peer::PeerSync> {
        let Checkout::Remote { vm, path } = self.checkout() else {
            bail!("the checkout is not in a VM");
        };
        let vm_info = self
            .substrate()
            .vm_details()
            .cloned()
            .with_context(|| format!("{}'s substrate is not its VM {vm}", self.env.id))?;
        let keys = crate::keys::Keys::for_workspace(&self.env.workspace_root);
        let _one = self.folder_sync.lock().unwrap_or_else(|e| e.into_inner());
        crate::peer::focusing(focus, || {
            self.sync_primary_blocking(&vm_info, &keys, &path, None, 0, None)
        })
    }

    /// One of Personal's passes, one at a time, with what it settles: the
    /// folder's changes it saw, and the checkout's upstreams. `also` is
    /// told each phase besides the title bar's sync.
    fn primary_pass(
        &self,
        vm: &crate::provision::Vm,
        keys: &crate::keys::Keys,
        path: &Path,
        also: Option<crate::peer::Say>,
    ) -> Result<crate::peer::PeerSync> {
        let _one = self.folder_sync.lock().unwrap_or_else(|e| e.into_inner());
        // The changes either side had made when the pass began: a pass
        // that succeeds took Personal's snapshot and brought it here, so it
        // settles every one of them (`folder_in_step`). Marked here, by the
        // pass, not by whoever asked for it after, which was seconds later
        // and behind a tidy, so a close that waited the pass out still
        // found the folder out of step.
        let seen = self.folder_changes.load(Ordering::SeqCst);
        let pass = self.sync_primary_blocking(vm, keys, path, None, 0, also);
        self.folder_passes.fetch_add(1, Ordering::SeqCst);
        let sync = pass?;
        self.folder_settled.store(seen, Ordering::SeqCst);
        // Each pass puts the checkout's upstreams back to the folder's, so
        // one set there lasts until the next ref moves, not longer.
        if let Err(e) = crate::peer::share_tracking(&self.env.peer, &self.files(), path) {
            tracing::debug!("the checkout's upstreams were not set: {e:#}");
        }
        Ok(sync)
    }

    /// The folder's changes are about to follow the checkout into the VM,
    /// beside the container's start rather than ahead of it
    /// (`EnvironmentRegistry::place_primary_now`; David, 2026-12-13: "Move
    /// up starting Claude Code, but let it know if the sync is incomplete
    /// on its side"): from now until a pass lands them, the agent is told
    /// so and the startup page draws how far they have got.
    pub fn begin_catch_up(&self) {
        *self.catch_up.lock().unwrap() =
            Some(crate::catch_up::CatchUp::new(std::time::Instant::now()));
        self.catch_up_told.store(false, Ordering::SeqCst);
        self.withdraw_news(NEWS_CATCH_UP);
        self.publish_catch_up();
    }

    /// How long the image this start builds took the last time it was
    /// built, when it has been: the startup page draws the build's ring and
    /// time left against it.
    pub fn last_build(&self) -> Option<std::time::Duration> {
        *self.last_build.lock().unwrap()
    }

    /// Whether the folder's changes are still on their way in
    /// ([`Self::begin_catch_up`]).
    pub fn catching_up(&self) -> bool {
        self.catch_up.lock().unwrap().is_some()
    }

    /// The launch's pass ([`Self::begin_catch_up`]), its progress published
    /// for the startup page once a second and at each repository it
    /// reaches. What it did, for the step's conclusion. Blocking: minutes,
    /// on a project of many submodules.
    pub fn catch_up_blocking(&self) -> Result<crate::peer::PeerSync> {
        let Checkout::Remote { vm, path } = self.checkout() else {
            bail!("the checkout is not in a VM, so there is nothing to catch up");
        };
        let vm_info = self
            .substrate()
            .vm_details()
            .cloned()
            .with_context(|| format!("{}'s substrate is not its VM {vm}", self.env.id))?;
        let keys = crate::keys::Keys::for_workspace(&self.env.workspace_root);
        // Each repository's share, counted before the pass takes the lock:
        // a git per repository in the folder, about a second on 107k files.
        let repos = crate::catch_up::measure(&self.env.peer);
        if let Some(catch_up) = self.catch_up.lock().unwrap().as_mut() {
            catch_up.measured(repos);
        }
        self.publish_catch_up();
        let running = AtomicBool::new(true);
        let sync = std::thread::scope(|scope| {
            // The time left ticks down between the pass's own words, a
            // second at a time: no oftener, since each is a redraw.
            scope.spawn(|| {
                let mut ticks = 0u32;
                while running.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    ticks += 1;
                    if ticks.is_multiple_of(4) && running.load(Ordering::SeqCst) {
                        self.publish_catch_up();
                    }
                }
            });
            let also = |line: &str| {
                if let Some(catch_up) = self.catch_up.lock().unwrap().as_mut() {
                    catch_up.said(line, std::time::Instant::now());
                }
                if line.starts_with("syncing the submodule ") {
                    self.publish_catch_up();
                }
            };
            let sync = self.primary_pass(&vm_info, &keys, &path, Some(&also));
            running.store(false, Ordering::SeqCst);
            sync
        })?;
        self.share_personal();
        Ok(sync)
    }

    /// How far the catch-up has got, to the startup page.
    fn publish_catch_up(&self) {
        let progress = self
            .catch_up
            .lock()
            .unwrap()
            .as_mut()
            .map(|catch_up| catch_up.progress(std::time::Instant::now()));
        if let Some((fraction, detail)) = progress {
            self.events.publish(Event::StartupProgress {
                stage: taste_core::StartupStage::Place,
                fraction,
                detail,
            });
        }
    }

    /// A pass landed everything the folder had: the catch-up is over, and
    /// an agent told it was under way is owed word that it is done.
    fn land_catch_up(&self) {
        if self.catch_up.lock().unwrap().take().is_none() {
            return;
        }
        if self.catch_up_told.swap(false, Ordering::SeqCst) {
            self.post_news(NEWS_CATCH_UP, CATCH_UP_DONE);
            // The agent may have ended its turn to wait for this, and then
            // nothing else would carry it: its chat sends it if so.
            self.events.publish(Event::NewsWaiting {
                env: self.env.id.clone(),
            });
        }
    }

    /// The news an agent waits on, taken if it is waiting: the folder's
    /// changes all landed, which an agent told otherwise is not to edit
    /// until it hears ([`Event::NewsWaiting`]). Other news waits for
    /// whatever reaches the agent next.
    pub fn take_wake_news(&self) -> Option<String> {
        let mut news = self.news.lock().unwrap();
        let at = news.iter().position(|(kind, _)| *kind == NEWS_CATCH_UP)?;
        Some(news.remove(at).1)
    }

    /// Whether news an agent waits on is waiting ([`Self::take_wake_news`]).
    pub fn has_wake_news(&self) -> bool {
        self.news
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, _)| *kind == NEWS_CATCH_UP)
    }

    /// News of this environment for its agent: said once, with whichever
    /// reaches the agent first, its next prompt (the chat) or its next tool
    /// result (`taste_mcp`), and nothing wakes an idle agent for it. One
    /// word per `kind`, the latest: news of a state that has since moved on
    /// is not worth an agent's reading. The folder's catch-up says it is
    /// done here; an environment's own changes of state are said the same
    /// way.
    pub fn post_news(&self, kind: &'static str, text: impl Into<String>) {
        let text = text.into();
        let mut news = self.news.lock().unwrap();
        news.retain(|(k, _)| *k != kind);
        news.push((kind, text));
    }

    /// News of `kind` not yet delivered, withdrawn: the state it told of
    /// is gone before the agent heard of it.
    pub fn withdraw_news(&self, kind: &'static str) {
        self.news.lock().unwrap().retain(|(k, _)| *k != kind);
    }

    /// The news not yet delivered, taken: each is said once.
    pub fn take_news(&self) -> Vec<String> {
        std::mem::take(&mut *self.news.lock().unwrap())
            .into_iter()
            .map(|(_, text)| text)
            .collect()
    }

    /// Whether this environment's agent is in a turn, said by its chat as
    /// each turn starts and ends. A rebuilt image waits for a turn to end
    /// before it replaces the container the agent lives in, so a reload an
    /// agent asks for mid-turn does not cut that turn off (David,
    /// 2026-12-11: "The swap happens by itself at the agent's next quiet
    /// point"). Nobody saying, as with no window open, is no turn.
    pub fn set_turn_running(&self, running: bool) {
        self.turn.send_replace(running);
    }

    /// What is under way beside the running container, if anything —
    /// read from the state, which is the only place it is kept.
    pub fn change(&self) -> Option<taste_core::event::Change> {
        match &*self.state.lock().unwrap() {
            SupervisorState::Running { change, .. } => change.clone(),
            _ => None,
        }
    }

    /// Whether a build is under way beside the running container, and
    /// whether it is built and waiting for the agent's turn to end.
    pub fn building_beside(&self) -> Option<bool> {
        self.change()
            .filter(|c| c.in_progress())
            .map(|c| c.phase == taste_core::event::ChangePhase::Built)
    }

    /// The running container's change set to `change`, published as its
    /// state. Nothing when the environment is not running: a change is
    /// only ever beside a container that runs.
    fn set_change(&self, change: Option<taste_core::event::Change>) {
        let next = match &*self.state.lock().unwrap() {
            SupervisorState::Running { container_id, .. } => SupervisorState::Running {
                container_id: container_id.clone(),
                change,
            },
            _ => return,
        };
        self.set_state(next);
    }

    /// The running change moved to `phase`; nothing when none is running.
    fn set_change_phase(&self, phase: taste_core::event::ChangePhase) {
        if let Some(change) = self.change() {
            self.set_change(Some(taste_core::event::Change { phase, ..change }));
        }
    }

    /// A build begun beside the running container: the agent told where
    /// it is meanwhile. The guard is held for as long as the build and its
    /// wait for the swap run; whatever way that ends without saying how it
    /// ended — an early return, a panic, a cancelled future — the change is
    /// a failure rather than a build still going with nothing behind it,
    /// which is what a build that stopped silently once left on screen
    /// (2026-12-21).
    fn begin_beside(&self, from_baseline: bool) -> ChangeGuard<'_> {
        self.log(if from_baseline {
            "building the project's environment beside the baseline, which keeps running until \
             it is built"
        } else {
            "building beside the running container, which keeps running until the new image is \
             built"
        });
        *self.beside_step.lock().unwrap() = None;
        self.post_news(NEWS_ENVIRONMENT, beside_words(from_baseline, None));
        self.set_change(Some(taste_core::event::Change {
            from_baseline,
            phase: taste_core::event::ChangePhase::Building,
        }));
        ChangeGuard(self)
    }

    /// A line of a build beside: its step, said in the agent's news.
    fn beside_line(&self, line: &str) {
        let Some(step) = build_step(line) else {
            return;
        };
        let Some(change) = self.change().filter(|c| c.in_progress()) else {
            return;
        };
        *self.beside_step.lock().unwrap() = Some(step);
        self.post_news(
            NEWS_ENVIRONMENT,
            beside_words(change.from_baseline, Some(step)),
        );
    }

    /// A build beside that failed: nothing running was touched, and the
    /// agent is told it stays where it is, and why.
    fn beside_failed(&self, error: &anyhow::Error) {
        let Some(change) = self.change().filter(|c| c.in_progress()) else {
            return;
        };
        // The network's failure, not the project's: the page says it waits
        // for the network, unmarked, and the agent, whose container runs on
        // untouched, is told nothing — there is nothing for it to do
        // (David, 2026-12-17: "expected errors should either be avoided or
        // handled thoughtfully, not surfaced in ways that make the user
        // think things are misbehaving").
        if let Some(line) = self.offline.lock().unwrap().clone() {
            self.set_change_phase(taste_core::event::ChangePhase::Offline { line });
            return;
        }
        // Said where the build's own lines are: a failure before podman
        // ran — the staging, an image tag — once left the log ending on
        // the step before it, as though the build were still going.
        self.log(format!(
            "the build beside the running container ended without an image: {error:#}"
        ));
        let reason = beside_reason(&format!("{error:#}"));
        // The page quotes the reason this failure was remembered with,
        // which carries podman's own `Error:` line, where there is one; an
        // earlier failure's, still remembered, is not this one's.
        let error_said = error.to_string();
        let said = self
            .build_failed
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, said)| said.clone())
            .filter(|said| said.contains(&error_said))
            .unwrap_or_else(|| reason.clone());
        self.set_change_phase(taste_core::event::ChangePhase::Failed { reason: said });
        self.post_news(
            NEWS_ENVIRONMENT,
            if change.from_baseline {
                format!(
                    "The project's devcontainer did not build or start, so you are in the \
                     IDE's baseline environment: {reason}. Call environment for the log's end; fix \
                     .devcontainer/ and call devcontainer_reload to try again."
                )
            } else {
                format!(
                    "The new container did not build or start: {reason}. Call environment for \
                     where you are now and the log's end."
                )
            },
        );
    }

    /// A build beside that succeeded: the agent told it moves at the end of
    /// its turn, and the swap waits for that, or for [`SWAP_DEADLINE`].
    async fn wait_for_quiet(&self) {
        let from_baseline = self.change().is_some_and(|c| c.from_baseline);
        self.set_change_phase(taste_core::event::ChangePhase::Built);
        let mut turn = self.turn.subscribe();
        let mut waiters = self.reload_waiters.subscribe();
        if !*turn.borrow_and_update() {
            self.log("built; the agent is between turns, so the switch is now");
            return;
        }
        if *waiters.borrow_and_update() > 0 {
            self.log("built; the agent is waiting on this rebuild, so the switch is now");
            return;
        }
        self.post_news(
            NEWS_ENVIRONMENT,
            if from_baseline {
                "The project's devcontainer is built. The IDE moves you into it when your \
                 current turn ends; this conversation continues there."
            } else {
                "The new container is built. The IDE moves you into it when your current \
                 turn ends; this conversation continues there."
            },
        );
        self.log(format!(
            "built; waiting for the agent's turn to end before switching (at most {} min)",
            SWAP_DEADLINE.as_secs() / 60
        ));
        // An agent that starts waiting on this rebuild meanwhile is as
        // quiet as one whose turn ended: it is waiting for exactly the
        // swap, and it is told the outcome as its next message (David,
        // 2026-12-19: "It's waiting on the agent, and the agent is waiting
        // on it").
        let quiet = async {
            tokio::select! {
                _ = turn.wait_for(|running| !running) => {}
                _ = waiters.wait_for(|n| *n > 0) => {
                    self.log("the agent is waiting on this rebuild; switching now");
                }
            }
        };
        if tokio::time::timeout(SWAP_DEADLINE, quiet).await.is_err() {
            self.log("the agent's turn ran past the deadline; switching now");
        }
    }

    /// Held while one of the agent's calls waits for this environment's
    /// reload to settle; while any is held, a built image swaps in at once
    /// rather than at the turn's end ([`Self::wait_for_quiet`]).
    pub fn waiting_on_reload(self: &Arc<Self>) -> ReloadWaiter {
        self.reload_waiters.send_modify(|n| *n += 1);
        ReloadWaiter(self.clone())
    }

    /// The swap after a build beside is done: the agent told it has moved.
    fn beside_landed(&self, from_baseline: bool) {
        self.post_news(
            NEWS_ENVIRONMENT,
            if from_baseline {
                "You are now in the project's devcontainer. The files are as you left them; \
                 anything you started in the baseline has stopped."
            } else {
                "You are now in the rebuilt container. The files are as you left them; \
                 anything you started in the old container has stopped."
            },
        );
    }

    /// What the agent is told while the folder's changes are on their way
    /// in, as its situation's `folder_sync`; `None` once they have landed.
    /// Saying it is what makes the agent owed the word that they have.
    fn catch_up_words(&self) -> Option<String> {
        let catch_up = self.catch_up.lock().unwrap();
        let pending = catch_up.as_ref()?.pending();
        self.catch_up_told.store(true, Ordering::SeqCst);
        Some(match pending {
            crate::catch_up::Pending::Everything => CATCH_UP_EVERYTHING.to_string(),
            crate::catch_up::Pending::Under(paths) => format!(
                "incomplete: changes the user made on their machine under {} are still \
                 being copied into this checkout, so files there may be out of date. Do not \
                 edit under those paths until a message says the sync is done; the rest of \
                 the checkout is current.",
                some_paths(&paths)
            ),
        })
    }

    /// For a file tool's result: a note when `rel`, a path in the checkout,
    /// is among what the catch-up has not landed yet. Saying it is what
    /// makes the agent owed the word that it has.
    pub fn catch_up_note_for(&self, rel: &Path) -> Option<String> {
        let catch_up = self.catch_up.lock().unwrap();
        let within = match catch_up.as_ref()?.pending() {
            crate::catch_up::Pending::Everything => None,
            crate::catch_up::Pending::Under(paths) => {
                Some(paths.into_iter().find(|repo| rel.starts_with(repo))?)
            }
        };
        self.catch_up_told.store(true, Ordering::SeqCst);
        Some(match within {
            None => format!(
                "Note: the sync from the user's machine has not finished, so {} may be out \
                 of date. Do not edit it until a message says the sync is done.",
                rel.display()
            ),
            Some(repo) => format!(
                "Note: {} is in {}, which the sync from the user's machine has not reached \
                 yet, so it may be out of date. Do not edit it until a message says the sync \
                 is done.",
                rel.display(),
                repo.display()
            ),
        })
    }

    /// The primary's sync, and what follows from it: a write that did not
    /// land, because its side changed the path after the pass observed it,
    /// is decided by another pass at once, as are the working copies after
    /// a pass that pushed the folder's commits in and so mirrored nothing
    /// (a pass or two, never a loop: `depth` stops it); a conflict is
    /// published for the window to ask about, and its going is published
    /// too.
    fn sync_primary_blocking(
        &self,
        vm: &crate::provision::Vm,
        keys: &crate::keys::Keys,
        path: &Path,
        resolve: Option<&crate::peer::Resolve>,
        depth: u8,
        also: Option<crate::peer::Say>,
    ) -> Result<crate::peer::PeerSync> {
        let events = self.events.clone();
        events.publish(Event::FolderSync(taste_core::FolderSync::Running {
            step: "Comparing your folder with Personal".into(),
            done: 0,
            total: 0,
        }));
        let on_send = {
            let events = events.clone();
            move |done: usize, total: usize, next: &Path| {
                events.publish(Event::FolderSync(taste_core::FolderSync::Running {
                    step: format!("Sending {} to Personal", next.display()),
                    done,
                    total,
                }));
            }
        };
        // When each phase began, for the log line a slow pass leaves.
        let started = std::time::Instant::now();
        let phases: Arc<Mutex<Vec<(String, std::time::Instant)>>> = Arc::default();
        // The pass's phases as the running step, the first word raised as
        // the badge's other steps are written.
        let say = {
            let events = events.clone();
            let phases = phases.clone();
            move |line: &str| {
                phases
                    .lock()
                    .unwrap()
                    .push((line.to_string(), std::time::Instant::now()));
                if let Some(also) = also {
                    also(line);
                }
                let mut chars = line.chars();
                let step = match chars.next() {
                    Some(first) => first.to_uppercase().chain(chars).collect(),
                    None => String::new(),
                };
                events.publish(Event::FolderSync(taste_core::FolderSync::Running {
                    step,
                    done: 0,
                    total: 0,
                }));
            }
        };
        let sync = crate::peer::sync_primary_peer_tracked(
            &self.env.peer,
            vm,
            keys,
            &self.files(),
            path,
            resolve,
            &on_send,
            &say,
            Some(&self.transfers),
        );
        // Whatever the pass came to, nothing is on its way any more.
        self.transfers.settle();
        log_slow_pass(started, &phases.lock().unwrap());
        if let Err(e) = &sync {
            events.publish(Event::FolderSync(taste_core::FolderSync::Failed {
                reason: plain_failure(None, e),
            }));
        }
        let sync = sync?;
        let had_conflict = !self.folder_conflicts.lock().unwrap().is_empty();
        if sync.conflicts.is_empty() == had_conflict {
            self.events.publish(Event::FolderConflict {
                paths: sync.conflicts.clone(),
            });
        }
        *self.folder_conflicts.lock().unwrap() = sync.conflicts.clone();
        events.publish(Event::FolderSync(taste_core::FolderSync::Done {
            summary: folder_sync_summary(&sync),
        }));
        if sync.sent > 0 {
            self.log(format!(
                "sent {} change(s) from your folder to the checkout in the VM",
                sync.sent
            ));
        }
        // Commits the user made — or a rewrite they did — in the folder,
        // outside this conversation, went into the checkout: its agent is
        // told, rather than finding its branch moved.
        if sync.pushed {
            let branch = sync.branch.as_deref().unwrap_or("the branch");
            self.note_for_agent(format!(
                "The user's folder sent {branch} to your checkout: commits they made, or a \
                 rewrite they did, outside this conversation. Read `git log` before relying \
                 on what you last saw of it."
            ));
        }
        if (sync.missed > 0 || sync.pushed || sync.rules_moved) && depth < 2 {
            // Said, since each is a whole pass more: what a close waits on
            // when a pass goes three times over (2026-10-26).
            let mut why = Vec::new();
            if sync.missed > 0 {
                let named: Vec<String> = sync
                    .missed_paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect();
                why.push(format!(
                    "{} write(s) missed ({})",
                    sync.missed,
                    named.join(", ")
                ));
            }
            if sync.pushed {
                why.push("the folder's commits went to Personal".into());
            }
            if sync.rules_moved {
                why.push("a .gitignore or .gitattributes crossed".into());
            }
            tracing::info!("Personal's sync goes again: {}", why.join("; "));
            let last = self.sync_primary_blocking(vm, keys, path, None, depth + 1, also)?;
            // What is still not written is the last pass's to say: the
            // outcome of the first, whatever the later passes landed, was
            // what the startup page drew, and it claimed the two in step
            // while every pass refused the same file (2026-12-19).
            let mut sync = sync;
            sync.missed = last.missed;
            sync.missed_paths = last.missed_paths;
            return Ok(sync);
        }
        // Nothing left for another pass, and neither side partway through
        // an operation that held the pass back: what the folder had is in
        // the checkout.
        let held = sync
            .note
            .as_deref()
            .is_some_and(|note| note.contains(" is partway through "));
        // A focused pass (`ide_sync_wait`) passed over the submodules it
        // was not asked about, so it cannot say the folder is all there.
        if sync.missed == 0 && !sync.pushed && !held && !crate::peer::focused() {
            self.land_catch_up();
        }
        Ok(sync)
    }

    /// Watch the user's folder — the primary's peer, on this host — so a
    /// file changed here reaches the checkout (the mirror's other way): a
    /// sync two seconds after the last change of a burst. Reads are not
    /// changes, and the mirror reads every file it compares, so an access
    /// event would be the sync triggering itself (`configwatch` learnt the
    /// same thing at 96,000 events a second). The mirror's own writes do
    /// start one more sync, which finds the two sides agreeing and does
    /// nothing: quieting the watch for a moment after each sync, as it once
    /// did, also dropped a save the user made in that moment, which then
    /// waited for the next change anywhere (review, 2026-09-23). The quiet
    /// that remains is the burst's: the sync runs two seconds after its
    /// LAST event, so a checkout or a build writing for longer is not sent
    /// half-written.
    /// The folder's watch started before the checkout is placed, which is
    /// while the window is the user's and a save can land between the
    /// seed's snapshot and the keeper's arrival (docs/spikes/async-bringup.md):
    /// until [`Self::set_keeper`] it only notes that something changed,
    /// and the keeper's arrival sends it. Nothing if a watch is up.
    pub fn watch_folder_ahead(self: &Arc<Self>) {
        if !self.env.id.is_primary() || self.folder_watch.lock().unwrap().is_some() {
            return;
        }
        self.watch_folder(ChangeJudge::for_folder(Some(self.env.peer.as_path())));
    }

    /// Each directory is watched alone (`taste_core::watcher::DirWatches`),
    /// within the IDE's share of the user's inotify watches, and only where
    /// a change can be one the sync carries: a directory git ignores whole
    /// with no sync line reaching into it is not watched, nor git's objects
    /// and logs. A recursive watch took a watch for every directory a
    /// flatpak-builder made in its ignored cache, the whole of the user's
    /// limit, until the session bus could not reload and the desktop
    /// session ended (2026-12-19). New directories are watched from a
    /// thread of the watch's own, since notify's callback cannot add one.
    fn watch_folder(self: &Arc<Self>, carried: ChangeJudge) {
        let folder = self.env.peer.clone();
        let watches = Arc::new(taste_core::watcher::DirWatches::new(format!(
            "Watching {} for changes to send to the checkout",
            folder.display()
        )));
        let (dirs, made) = std::sync::mpsc::channel::<PathBuf>();
        let gone = watches.clone();
        let walk_judge = carried.clone();
        let live = self.folder_live.clone();
        let missed = self.folder_missed.clone();
        let weak = Arc::downgrade(self);
        let pending = Arc::new(AtomicBool::new(false));
        let last = Arc::new(Mutex::new(std::time::Instant::now()));
        let root = folder.clone();
        let events = self.events.clone();
        let transfers = self.transfers.clone();
        let folder_changes = self.folder_changes.clone();
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else { return };
            if matches!(event.kind, notify::EventKind::Access(_)) {
                return;
            }
            // A directory made, or renamed in, is watched by the walk; one
            // that went, or was renamed away, gives its watch back.
            use notify::event::{ModifyKind, RenameMode};
            match event.kind {
                notify::EventKind::Remove(_)
                | notify::EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                    for path in &event.paths {
                        gone.forget(path);
                    }
                }
                notify::EventKind::Create(_) | notify::EventKind::Modify(ModifyKind::Name(_)) => {
                    for path in &event.paths {
                        if path.is_dir() {
                            let _ = dirs.send(path.clone());
                        }
                    }
                }
                _ => {}
            }
            // The rules changed: a directory they kept out may hold a
            // change to carry now, so the walk goes over the folder again
            // (what is watched already costs it no watch).
            let excludes = root.join(".git/info/exclude");
            let rules = event.paths.iter().any(|path| {
                path.file_name()
                    .is_some_and(|name| name == ".gitignore" || name == ".gitattributes")
                    || *path == excludes
            });
            if rules {
                // The judge's `check-ignore` read the old rules once, at
                // its start; the next question starts one on the new.
                if event.paths.contains(&excludes) {
                    carried.rules_moved();
                }
                let _ = dirs.send(root.clone());
            }
            // Before the keeper, noted and nothing more: there is no
            // checkout to send it to yet.
            if !live.load(Ordering::SeqCst) {
                let counts = event.paths.iter().any(|path| {
                    path.strip_prefix(&root).is_ok_and(|rel| {
                        let rel = rel.to_string_lossy();
                        !rel.is_empty() && git_part(&rel).is_none() && carried.counts(&rel)
                    })
                });
                if counts {
                    folder_changes.fetch_add(1, Ordering::SeqCst);
                    missed.store(true, Ordering::SeqCst);
                }
                return;
            }
            // Each working-tree file the folder changed is waiting to go up.
            for path in &event.paths {
                if let Ok(rel) = path.strip_prefix(&root) {
                    let text = rel.to_string_lossy();
                    if !text.is_empty() && git_part(&text).is_none() && carried.counts(&text) {
                        transfers.changed(rel, true);
                    }
                }
            }
            let relevant = event.paths.iter().any(|path| {
                path.strip_prefix(&root).is_ok_and(|rel| {
                    let rel = rel.to_string_lossy();
                    match git_part(&rel) {
                        // The working tree: an edit to send.
                        None => !rel.is_empty() && carried.counts(&rel),
                        // A commit or switch in a submodule is its pair's
                        // to carry, and a fetch there moves its
                        // remote-tracking refs, which the sync gives
                        // Personal's copy (`peer`). Nothing else a
                        // submodule's git directory holds is a change: the
                        // sync's own fetches and records land there.
                        Some((true, inside)) => moves_a_ref(inside, true),
                        // The folder's own `.git` is the sync's, but for
                        // its remote-tracking refs: a fetch or a push the
                        // user made in a terminal moves them, and the pass
                        // gives them to Personal (`peer::share_fetched_refs`);
                        // and its excludes, which the pass carries too
                        // (`peer::share_excludes`).
                        Some((false, inside)) => {
                            inside.starts_with("refs/remotes/") || inside == "info/exclude"
                        }
                    }
                })
            });
            if !relevant {
                return;
            }
            folder_changes.fetch_add(1, Ordering::SeqCst);
            *last.lock().unwrap() = std::time::Instant::now();
            if pending.swap(true, Ordering::SeqCst) {
                return;
            }
            events.publish(Event::FolderSync(taste_core::FolderSync::Pending));
            let weak = weak.clone();
            let pending = pending.clone();
            let last = last.clone();
            std::thread::spawn(move || {
                let settle = std::time::Duration::from_secs(2);
                loop {
                    let since = last.lock().unwrap().elapsed();
                    if since >= settle {
                        break;
                    }
                    std::thread::sleep(settle - since);
                }
                pending.store(false, Ordering::SeqCst);
                if let Some(supervisor) = weak.upgrade() {
                    // The folder's change, sent into the checkout, is a
                    // change there too: its watcher counts it, and the
                    // snapshot that follows settles it.
                    if let Err(e) = supervisor.sync_peer_blocking() {
                        tracing::warn!("sync after a change in your folder: {e:#}");
                    }
                }
            });
        });
        let watcher = match watcher {
            Ok(watcher) => Arc::new(Mutex::new(watcher)),
            Err(e) => {
                tracing::warn!(
                    "watching {} for changes to send to the checkout: {:#}",
                    folder.display(),
                    taste_core::watcher::name_the_inotify_limit(e)
                );
                return;
            }
        };
        // The walk holds the watcher weakly: the watch replaced, or the
        // supervisor gone, ends it, and the channel's sender, which the
        // watcher's callback holds, goes with the watcher.
        let weak = Arc::downgrade(&watcher);
        *self.folder_watch.lock().unwrap() = Some(watcher);
        let spawned = std::thread::Builder::new()
            .name("taste-folder-watch".into())
            .spawn(move || {
                watch_folder_dirs(&weak, &watches, &folder, folder.clone(), &walk_judge);
                for dir in made {
                    watch_folder_dirs(&weak, &watches, &folder, dir, &walk_judge);
                }
            });
        if let Err(e) = spawned {
            tracing::warn!("watching the folder for changes: {e}");
        }
    }

    /// Whether Personal's checkout and the folder are known to be in step,
    /// with a snapshot of the checkout as it stands: no change either
    /// watcher saw since a snapshot and a sync that both succeeded began,
    /// and no conflict between them waiting. What lets a close skip both
    /// rather than make them again (David, 2026-10-22: "Exiting the IDE
    /// should be basically instant if things are already synced").
    pub fn folder_in_step(&self) -> bool {
        self.folder_settled.load(Ordering::SeqCst) == self.folder_changes.load(Ordering::SeqCst)
            && self.folder_conflicts().is_empty()
    }

    /// Why the folder is not [`Self::folder_in_step`], in a few words, for
    /// the close's log line: a close that has to sync says what it is
    /// catching up on.
    pub fn folder_out_of_step(&self) -> String {
        let settled = self.folder_settled.load(Ordering::SeqCst);
        let changes = self.folder_changes.load(Ordering::SeqCst);
        let conflicts = self.folder_conflicts().len();
        if conflicts > 0 {
            format!("{conflicts} conflict(s) waiting")
        } else if settled == u64::MAX {
            "no pass has finished since the IDE started".into()
        } else {
            format!(
                "{} change(s) seen since the last pass began",
                changes.saturating_sub(settled)
            )
        }
    }

    /// A change the folder's watch saw before it went live is left to a
    /// pass already on its way (`EnvironmentRegistry::place_primary_with`'s
    /// catch-up), rather than sent by the keeper's arrival as well.
    pub fn forget_folder_missed(&self) {
        self.folder_missed.store(false, Ordering::SeqCst);
    }

    /// The placement's own pass found the folder and the checkout in step,
    /// before either watcher counted a change: settled as of now.
    pub fn settle_folder_at_placement(&self) {
        self.folder_settled
            .store(self.folder_changes.load(Ordering::SeqCst), Ordering::SeqCst);
    }

    /// Return once no pass of Personal's sync is running: one under way may
    /// be what brings the folder in step, so a close waits it out before
    /// deciding to make one of its own.
    pub fn wait_for_folder_pass(&self) {
        drop(self.folder_sync.lock().unwrap_or_else(|e| e.into_inner()));
    }

    /// The paths the folder and the checkout both changed, differently,
    /// as the last sync found them; empty when they agree.
    pub fn folder_conflicts(&self) -> Vec<std::path::PathBuf> {
        self.folder_conflicts.lock().unwrap().clone()
    }

    /// The user's answer to a conflict between their folder and the
    /// primary's checkout: `keep_folder` sends the folder's side of each
    /// path they were asked about into the checkout; otherwise the
    /// checkout's side is written over the folder's. Only those paths: one
    /// that came into conflict since is asked about in its turn
    /// (docs/SYNC.md, P2). Blocking.
    pub fn resolve_folder_conflict(&self, keep_folder: bool) -> Result<()> {
        let Checkout::Remote { vm, path } = self.checkout() else {
            return Ok(());
        };
        let vm_info = self
            .substrate()
            .vm_details()
            .cloned()
            .with_context(|| format!("{}'s substrate is not its VM {vm}", self.env.id))?;
        let keys = crate::keys::Keys::for_workspace(&self.env.workspace_root);
        let _one = self.folder_sync.lock().unwrap_or_else(|e| e.into_inner());
        let resolve = crate::peer::Resolve {
            keep: if keep_folder {
                crate::peer::Side::Folder
            } else {
                crate::peer::Side::Checkout
            },
            paths: self
                .folder_conflicts
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .collect(),
        };
        self.sync_primary_blocking(&vm_info, &keys, &path, Some(&resolve), 0, None)
            .map(|_| ())
    }

    /// Write the peer's `refnames` into the checkout in the VM, forced: a
    /// branch the IDE settled on this host that the checkout is the
    /// authority for from now on — a published environment branch, which
    /// the coordinator reviews and merges over there, and which the sync
    /// then carries home like any other of the checkout's branches.
    /// Nothing for a local checkout, which is the peer. Blocking.
    pub fn push_refs_to_checkout_blocking(&self, refnames: &[String]) -> Result<()> {
        let Checkout::Remote { vm, path } = self.checkout() else {
            return Ok(());
        };
        let vm_info = self
            .substrate()
            .vm_details()
            .cloned()
            .with_context(|| format!("{}'s substrate is not its VM {vm}", self.env.id))?;
        let keys = crate::keys::Keys::for_workspace(&self.env.workspace_root);
        let specs: Vec<String> = refnames.iter().map(|r| format!("+{r}:{r}")).collect();
        let refs: Vec<&str> = specs.iter().map(String::as_str).collect();
        crate::peer::push_to_guest(&self.env.peer, &vm_info, &keys, &path, &refs)
    }

    /// Give the checkout in the VM the peer's remote-tracking refs, so a
    /// rebase over there has the tip the user just fetched here — with
    /// the user's keys, which never enter the VM. Nothing for a local
    /// checkout. Blocking.
    pub fn share_remotes_blocking(&self) -> Result<()> {
        let Checkout::Remote { vm, path } = self.checkout() else {
            return Ok(());
        };
        let vm_info = self
            .substrate()
            .vm_details()
            .cloned()
            .with_context(|| format!("{}'s substrate is not its VM {vm}", self.env.id))?;
        let keys = crate::keys::Keys::for_workspace(&self.env.workspace_root);
        // Pushed whatever the pass's mark says, since the caller reads them
        // over there next, and the mark kept, so the next pass does not
        // push them again.
        crate::peer::share_fetched_refs(&self.env.peer, &vm_info, &keys, &path, true)?;
        // Personal's checkout tracks what the folder tracks: the remote
        // the refs just given belong to, and each branch's upstream.
        if self.env.id.is_primary() {
            crate::peer::share_tracking(&self.env.peer, &self.files(), &path)?;
        }
        // And each submodule's, which the fetch may have moved too.
        crate::peer::share_submodules_remotes(
            &self.env.peer,
            &vm_info,
            &keys,
            &self.files(),
            &path,
        );
        Ok(())
    }

    /// The workspace this environment belongs to.
    pub fn workspace_root(&self) -> &Path {
        &self.env.workspace_root
    }

    /// This environment's execution target. One per environment; the
    /// workspace holds a handle to the primary's for the call sites that
    /// predate environments.
    pub fn exec(&self) -> &ExecContext {
        &self.exec
    }

    /// Who the running container's commands run as: its config's
    /// `remoteUser` or `containerUser`, the user [`Self::exec`] runs
    /// everything as. `None` is the image's own user, and so is a
    /// container that is not running.
    pub fn container_user(&self) -> Option<String> {
        self.git_exec
            .lock()
            .unwrap()
            .clone()
            .and_then(|(_, user)| user)
    }

    pub fn state(&self) -> SupervisorState {
        self.state.lock().unwrap().clone()
    }

    /// Test seam: say what this environment is doing, with no podman
    /// involved.
    ///
    /// The states the gates read — [`SupervisorState::holds_a_container`]
    /// above all, which is what the orchestration cap counts — are otherwise
    /// reachable only by building a container for real, which a unit test
    /// cannot do and should not want to. Nothing outside a test calls this:
    /// the state is the supervisor's own account of what it has done, and
    /// anything else setting it would be a second account.
    #[doc(hidden)]
    pub fn set_state_for_tests(&self, state: SupervisorState) {
        self.set_state(state);
    }

    /// Whose config the running container was built from.
    ///
    /// This is the environment fact that distinguishes the two modes now
    /// that both are containers, and it is what the fleet row, the strip and
    /// the traffic light read to say "safe mode (baseline)" honestly — a
    /// container that is green-healthy inside and still wants the user's
    /// attention, because the project's own config is missing or broken.
    pub fn config_authority(&self) -> ConfigAuthority {
        *self.authority.lock().unwrap()
    }

    /// Resolve which configuration this environment should run — the top two
    /// rungs of the ladder.
    ///
    /// The project's own config wins whenever it is present, parseable,
    /// valid and confined. Anything else — absent, malformed, incomplete, or
    /// refused by the security validator — falls to the IDE's baseline,
    /// which is what makes every environment usable rather than only the
    /// ones whose repo already got its devcontainer right.
    ///
    /// The security validator runs *here*, before the baseline is chosen, so
    /// a repo config that reaches outside the workspace is refused exactly
    /// as it was before: it does not get to replace the baseline, and the
    /// reason lands in the log where the repair loop can read it.
    fn resolve_config(&self) -> Result<ResolvedConfig> {
        let resolved = self.resolve_config_uncached();
        if let Ok(resolved) = &resolved {
            *self.declared_ports.lock().unwrap() = resolved.config.ports();
            // Nothing is said about a config that could not be looked at:
            // with the files service not connected yet, every reason is a
            // guess (2026-10-04: "the user's checkout has a devcontainer
            // config that is not committed", toasted while the VM came up).
            if self.files().is_connected() {
                self.note_passed_over(resolved.reason.clone());
            }
        }
        resolved
    }

    /// Remember why the project's config was passed over, and log it once
    /// per distinct reason. Not a toast: the environment's row says
    /// "devcontainer.json passed over" with the reason, and its startup
    /// page does when it is in front, which is the one place a rebuild's
    /// outcome is told (CLAUDE.md → "Configuration authority"). A toast
    /// fired at every build that failed while an agent worked through its
    /// config — three in a quarter of an hour, each fixed within the
    /// minute, so the user saw a warning with nothing wrong (David,
    /// 2026-11-12: "Why did I just get a 'devcontainer was passed over'
    /// toast when everything looks fine?").
    fn note_passed_over(&self, reason: Option<String>) {
        let changed = {
            let mut slot = self.passed_over.lock().unwrap();
            let changed = *slot != reason;
            *slot = reason.clone();
            changed
        };
        if !changed {
            return;
        }
        match reason {
            Some(reason) => self.log(format!(
                "the project's configuration was passed over: {reason}"
            )),
            None => self.log("the project's configuration is in force".to_string()),
        }
    }

    /// Why the project's config is being passed over right now, if a
    /// config exists and is — `None` for a config in force or no config.
    pub fn config_passed_over(&self) -> Option<String> {
        self.passed_over.lock().unwrap().clone()
    }

    /// This environment's situation as an agent needs to hear it: the
    /// facts that decide its next call, in words designed for the smallest
    /// model that will read them (CLAUDE.md → House rules). The MCP
    /// `environment` tool carries it, and the chat puts it ahead of a
    /// prompt whenever the environment has changed under the agent, so the
    /// two never disagree about what is writable or what to do.
    pub fn situation(&self) -> Situation {
        let state = self.state();
        let exec = self.exec();
        let container = exec.is_container();
        let (mode, authority) = if container {
            ("container", "project")
        } else if exec.has_exec_target() {
            ("safe", "baseline")
        } else {
            ("safe", "none")
        };
        // The same in every mode since 2026-12-12 (David: "this ends the
        // general restrictions during safe mode"); said anyway, since an
        // agent briefed under the old rule is told the new one here. Said
        // without "but its .git", which an agent read as "you cannot
        // commit" (2026-12-12): git writes its own directory through
        // ide_exec as it always has.
        let writable = "the whole checkout".to_string();
        let passed_over = self.config_passed_over();
        let failure = match &state {
            SupervisorState::Failed { message } => Some(format!("the build failed: {message}")),
            _ => passed_over
                .as_ref()
                .map(|reason| {
                    format!("the project's devcontainer config was passed over: {reason}")
                })
                .or_else(|| {
                    self.hook_failure()
                        .map(|message| format!("a lifecycle command failed: {message}"))
                })
                .or_else(|| {
                    let gaps = self.capability_gaps();
                    (!gaps.is_empty()).then(|| {
                        format!(
                            "the environment is up but lacks what the project needs: {}",
                            gaps.join("; ")
                        )
                    })
                }),
        };
        // The CONFIG decides, not the folder: the IDE makes `.devcontainer/`
        // itself as the bind source the agent writes into, so an empty one
        // is the ordinary state of a project with no config yet.
        let has_config =
            !matches!(
                state,
                SupervisorState::NoConfig | SupervisorState::Preparing { .. }
            ) && !matches!(DevcontainerConfig::discover(&self.config_root()), Ok(None));
        let next = match &state {
            SupervisorState::Building | SupervisorState::Starting => {
                "The environment is coming up. Wait a few seconds and call environment again."
                    .to_string()
            }
            _ if container && failure.is_some() => {
                "The container is up and the checkout is writable. Fix the failed command \
                 under .devcontainer/, then call devcontainer_reload."
                    .to_string()
            }
            _ if container => {
                "The checkout is writable and ide_exec runs in the container. Work normally."
                    .to_string()
            }
            _ if !has_config && self.uncommitted_main_config().is_some() => {
                "The user's checkout has a devcontainer config that is not committed, so \
                 this clone has none. Ask the user to commit .devcontainer/ in their \
                 checkout; then update_from_main, rebase onto their branch, and call \
                 devcontainer_reload."
                    .to_string()
            }
            _ if !exec.has_exec_target() => {
                "No container is running, so ide_exec has nowhere to run. Call environment \
                 with include [\"log\"], fix .devcontainer/ if the log names a cause, then \
                 call devcontainer_reload."
                    .to_string()
            }
            _ if !has_config => "This checkout has no devcontainer config, so the IDE's \
                 baseline container runs in its place and ide_exec runs there. Work \
                 normally. To give the project its own environment, write \
                 .devcontainer/devcontainer.json (and its Containerfile, if it builds one), \
                 then call devcontainer_reload. A single container runs as a non-root user \
                 named dev with uid 1000: create it in the Containerfile (useradd --uid 1000 \
                 --create-home dev) and set \"remoteUser\": \"dev\". A Compose config \
                 (\"dockerComposeFile\") sets \"remoteUser\": \"root\" instead. \
                 ide_conventions names the exact paths."
                .to_string(),
            _ => "The IDE's baseline container runs in place of the project's, and \
                 ide_exec runs there. To fix the project's own, read the failure above, fix \
                 it under .devcontainer/, then call devcontainer_reload. Call environment \
                 with include [\"log\"] for the build output."
                .to_string(),
        };
        Situation {
            mode,
            authority,
            writable,
            failure,
            next,
            author: (*self.authorless.lock().unwrap() == Some(true)).then_some(NO_AUTHOR),
            folder_sync: self.catch_up_words(),
        }
    }

    /// Whether the config is passed over because its image would not build
    /// or pull — as against being refused or unreadable. The banner's two
    /// sentences, and the two prompts an agent gets.
    pub fn build_failed(&self) -> bool {
        self.build_failed.lock().unwrap().is_some()
    }

    /// How many containers this environment's start brings up, which is
    /// how its startup page words the step ("Start container" or "Start
    /// containers"): set before the state says `Starting`, and one until
    /// a Compose project has said otherwise.
    pub fn containers(&self) -> usize {
        self.containers.load(Ordering::SeqCst) as usize
    }

    /// The lifecycle command that failed on the last start, if one did:
    /// the container is up regardless, and this is what the row and
    /// `devcontainer_status` say about it.
    pub fn hook_failure(&self) -> Option<String> {
        self.hook_failure.lock().unwrap().clone()
    }

    /// What the last start's probes found missing, each with its remedy
    /// (`probe_capabilities`). Empty when nothing was, or nothing asked.
    pub fn capability_gaps(&self) -> Vec<String> {
        self.capability_gaps.lock().unwrap().clone()
    }

    /// The forwarded ports of the config this environment last resolved,
    /// with their attributes. Empty until the first resolution, and empty
    /// for a baseline (the IDE's own config forwards nothing).
    pub fn ports(&self) -> Vec<crate::config::PortSpec> {
        let published = self.published_ports.lock().unwrap();
        self.declared_ports
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .map(|mut spec| {
                if let Some(host) = published.get(&spec.port) {
                    spec.host = *host;
                }
                spec
            })
            .collect()
    }

    /// The localhost port each of the config's forwarded ports will be
    /// published on: its own number when that is free, a free one when it
    /// is not. Two environments of one project forward the same numbers,
    /// and the second `podman run` failed with "Couldn't listen on
    /// requested ports" (David, 2026-09-16: "Got this error"); a server of
    /// the user's own on that port did the same. Remembered on the
    /// supervisor for `ports()`, and on the container (`LABEL_PORTS`) for
    /// adoption. Said in the log when a port moves, because the address
    /// the config names is then not the address that answers.
    ///
    /// A moved port lands on the nearest free number above its own, never
    /// on one the kernel picks: 8000 taken reads as 8001, which a person
    /// recognises as the same service, where 34603 reads as nothing
    /// (David, 2026-09-16: "choose the closest non-privileged port number
    /// greater than the collision. It will help people recognize the
    /// services"). Numbers this config forwards itself, and numbers this
    /// pass has already handed out, are skipped, so one config's 8000 and
    /// 8001 cannot land on each other.
    ///
    /// Free means free on BOTH ends of the way in: this host's loopback,
    /// where the tunnel listens, and the VM's, where the container is
    /// published — the tunnel uses one number for both (`Keys::
    /// ssh_tunnel_argv`). `taken` is the far side, asked at start
    /// ([`Self::ports_taken_elsewhere`]); two environments in one VM
    /// forwarding the same port collided there while this host saw it free
    /// (2026-10-04: "Couldn't listen on requested ports", pasta in the
    /// guest).
    ///
    /// **A config's own numbers are Personal's.** Every environment of a
    /// project forwards the same ports, and the one the user means by
    /// `localhost:8080` is their own — so any other environment starts at
    /// the next number up, whether or not Personal is running, and the
    /// two can never race for it (2026-10-04: Personal fell to safe mode
    /// because an agent's environment came up on its port first).
    ///
    /// The choice is made under one lock for the whole process, and kept
    /// there ([`claimed_ports`]): environments starting at once see each
    /// other's picks, which neither `ss` nor a container label can say
    /// before the containers exist.
    fn publish_ports(
        &self,
        config: &DevcontainerConfig,
        taken: &std::collections::HashSet<u16>,
    ) -> Vec<(u16, u16)> {
        let mut claims = claimed_ports().lock().unwrap_or_else(|e| e.into_inner());
        let own = self.container_name();
        let claimed: std::collections::HashSet<u16> = claims
            .iter()
            .filter(|(name, _)| **name != own)
            .flat_map(|(_, ports)| ports.iter().copied())
            .collect();
        let taken: std::collections::HashSet<u16> = taken.union(&claimed).copied().collect();
        let primary = self.env.id.is_primary();
        let free = |port: u16| primary && !taken.contains(&port) && port_is_free(port);
        let specs = config.ports();
        let declared: std::collections::HashSet<u16> = specs.iter().map(|s| s.port).collect();
        let mut assigned: std::collections::HashSet<u16> = std::collections::HashSet::new();
        let pairs: Vec<(u16, u16)> = specs
            .into_iter()
            .map(|spec| {
                let host = if free(spec.port) {
                    spec.port
                } else {
                    next_free_port_above(spec.port, |candidate| {
                        !declared.contains(&candidate)
                            && !assigned.contains(&candidate)
                            && !taken.contains(&candidate)
                    })
                    .unwrap_or(spec.port)
                };
                assigned.insert(host);
                if host != spec.port {
                    self.log(if primary {
                        format!(
                            "port {} is in use on this machine or in the VM (another \
                             environment's container, or a server of the user's), so it is \
                             published on localhost:{host} instead",
                            spec.port
                        )
                    } else {
                        format!(
                            "port {} is Personal's, so this environment's is published on \
                             localhost:{host}",
                            spec.port
                        )
                    });
                }
                (spec.port, host)
            })
            .collect();
        *self.published_ports.lock().unwrap() = pairs.iter().copied().collect();
        claims.insert(own, pairs.iter().map(|(_, host)| *host).collect());
        pairs
    }

    fn resolve_config_uncached(&self) -> Result<ResolvedConfig> {
        let baseline = |reason: Option<String>| -> Result<ResolvedConfig> {
            Ok(ResolvedConfig {
                config: crate::baseline::ensure_baseline_config()?,
                authority: ConfigAuthority::Baseline,
                reason,
            })
        };

        if let Err(e) = self.refresh_config_mirror() {
            // The last copy, while the files service is still connecting:
            // what the checkout had when it was last reachable.
            let kept = !self.files().is_connected()
                && matches!(
                    DevcontainerConfig::discover(&self.config_root()),
                    Ok(Some(_))
                );
            if !kept {
                return baseline(Some(format!(
                    "the project config could not be read from its VM: {e:#}"
                )));
            }
        }
        let config = match DevcontainerConfig::discover(&self.config_root()) {
            Ok(Some(config)) => config,
            // No config at all is the commonest reason to be here, and it is
            // not an error any more: a repo with no devcontainer gets the
            // baseline immediately.
            // Having no devcontainer is not a fault to report — except in
            // a clone whose main checkout HAS one: a clone is made from a
            // commit, so a config the user wrote and never committed is
            // exactly what it lacks, and "safe mode" with no reason left
            // that to be guessed (David, 2026-09-16: "I rebuilt the
            // container, and it seemed to launch okay. Why is this env in
            // safe mode?").
            Ok(None) => return baseline(self.uncommitted_main_config()),
            Err(e) => {
                return baseline(Some(format!("the project config could not be read: {e:#}")))
            }
        };
        if let Err(e) = config.validate() {
            return baseline(Some(format!("the project config is not usable: {e:#}")));
        }
        if let Err(e) =
            crate::security::validate_security_via(&self.files(), &config, self.checkout().path())
        {
            return baseline(Some(format!("the project config was refused: {e:#}")));
        }
        // A setup that would not build or pull last time, unchanged since:
        // the baseline stands in until any of its files move.
        let failed = self.build_failed.lock().unwrap().clone();
        if let Some((hash, reason)) = failed {
            if self.setup_hash(&config).as_deref() == Some(hash.as_str()) {
                return baseline(Some(format!("it could not be built or started: {reason}")));
            }
            self.build_failed.lock().unwrap().take();
            self.failed_build_log.lock().unwrap().take();
        }
        Ok(ResolvedConfig {
            config,
            authority: ConfigAuthority::Project,
            reason: None,
        })
    }

    /// The reason a clone has no config while the user's checkout has one
    /// on disk: the config is not committed, and clones carry commits.
    /// `None` for the primary, and for a clone whose main checkout has no
    /// config either.
    fn uncommitted_main_config(&self) -> Option<String> {
        if self.env.is_main_checkout() {
            return None;
        }
        let main_has_config = !matches!(
            DevcontainerConfig::discover(&self.env.workspace_root),
            Ok(None)
        );
        main_has_config.then(|| {
            "the user's checkout has a devcontainer config that is not committed; this \
             environment is a clone of a commit, so it has none"
                .to_string()
        })
    }

    /// The project's image failed to build or pull: remember which, so
    /// resolution passes the config over until it changes.
    fn remember_build_failure(&self, config: &DevcontainerConfig, error: &anyhow::Error) {
        let hash = self.setup_hash(config).unwrap_or_default();
        let log = self.logs_tail(FAILED_BUILD_LOG_LINES);
        // podman's exit status says only that it failed; its `Error:` line
        // says what, and rides in the reason every surface quotes.
        let said = log
            .iter()
            .rev()
            .map(|line| line.trim())
            .find(|line| line.starts_with("Error:") || line.starts_with("error:"))
            .map(str::to_string);
        let reason = match said {
            Some(said) => format!("{error} — {said}"),
            None => error.to_string(),
        };
        *self.offline.lock().unwrap() = network_failure(&log);
        let reason = match self.offline.lock().unwrap().as_deref() {
            Some(line) => format!("the build could not reach the network — {line}"),
            None => reason,
        };
        let reason = match self.space_note(&reason, &log) {
            Some(note) => format!("{note} — {reason}"),
            None => reason,
        };
        *self.build_failed.lock().unwrap() = Some((hash, reason));
        *self.failed_build_log.lock().unwrap() = Some(log);
    }

    /// The line of the last build's log that says it could not reach the
    /// network, while that is why it failed: the IDE tries it again itself
    /// ([`Self::reload`]'s waits, then [`Self::watch_for_network`]), so it is
    /// nobody's to investigate.
    pub fn waiting_for_network(&self) -> Option<String> {
        self.offline.lock().unwrap().clone()
    }

    /// A failed build or pull, said as the environment's state — unless it
    /// failed for the network and another try follows, which is no
    /// failure yet ([`Self::reload_reporting`]). One that failed for the
    /// network says so, so the page and the banner read it as the
    /// connection rather than the project's configuration.
    fn say_build_failed(&self, error: &anyhow::Error) {
        let offline = self.offline.lock().unwrap().clone();
        if offline.is_some() && self.network_retry_follows.load(Ordering::SeqCst) {
            return;
        }
        let message = match offline {
            Some(line) => format!("the build could not reach the network — {line}"),
            None => error.to_string(),
        };
        let message = match self.space_note(&message, &[]) {
            Some(note) => format!("{note} — {message}"),
            None => message,
        };
        self.set_state(SupervisorState::Failed { message });
    }

    /// When a build failed for want of room — "no space left on device" in
    /// its error or its log — that said first, with why the VM's disk did
    /// not grow when it knows: the Dockerfile is not the fault, and its
    /// last command is only where the room ran out.
    fn space_note(&self, error: &str, log: &[String]) -> Option<String> {
        const FULL: &str = "no space left on device";
        let full = error.contains(FULL) || log.iter().any(|line| line.contains(FULL));
        if !full {
            return None;
        }
        let why = self
            .substrate()
            .vm_details()
            .and_then(|vm| crate::provision::disk_short_reason(&vm.domain));
        Some(match why {
            Some(why) => format!("the VM's disk filled up, and {why}"),
            None => "the VM's disk filled up".to_string(),
        })
    }

    /// Wait for the network to come back, then build the project's
    /// environment again — once per failure, in the background, while the
    /// safe-mode environment stands in. Whether it is back is asked of the
    /// running container, which shares the VM's network: a lookup of the
    /// host the build could not reach, every half minute for an hour.
    /// Asking that, rather than rebuilding on a timer, leaves the
    /// safe-mode environment and its agent alone until there is a reason
    /// to replace them.
    fn watch_for_network(&self) {
        if self.network_watch.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = self.me.clone();
        tokio::spawn(async move {
            let started = std::time::Instant::now();
            loop {
                tokio::time::sleep(NETWORK_WATCH_EVERY).await;
                let Some(this) = weak.upgrade() else { return };
                let Some(line) = this.offline.lock().unwrap().clone() else {
                    this.network_watch.store(false, Ordering::SeqCst);
                    return;
                };
                if started.elapsed() > NETWORK_WATCH_FOR || this.is_moving() {
                    this.log(
                        "stopped waiting for the network; Rebuild builds the project's \
                         environment again"
                            .to_string(),
                    );
                    this.network_watch.store(false, Ordering::SeqCst);
                    return;
                }
                if !this.network_answers(&line).await {
                    continue;
                }
                this.log(
                    "the network answers again; building the project's environment".to_string(),
                );
                this.network_watch.store(false, Ordering::SeqCst);
                this.build_failed.lock().unwrap().take();
                this.offline.lock().unwrap().take();
                if let Err(e) = this.reload().await {
                    this.log(format!(
                        "building it again after the network came back: {e:#}"
                    ));
                }
                return;
            }
        });
    }

    /// Whether the host a build could not reach — named in `line` — now
    /// resolves from the running container; a well-known host when the
    /// line names none.
    pub async fn network_answers(&self, line: &str) -> bool {
        let host = host_named(line).unwrap_or_else(|| "registry.fedoraproject.org".to_string());
        let args: Vec<String> = ["exec", &self.container_name(), "getent", "hosts", &host]
            .map(String::from)
            .to_vec();
        self.run_captured(args).await.is_ok()
    }

    /// The last failed build's own log, while that failure stands.
    pub fn failed_build_log(&self) -> Option<Vec<String>> {
        if self.build_failed.lock().unwrap().is_none() {
            return None;
        }
        self.failed_build_log.lock().unwrap().clone()
    }

    /// The whole setup as one hash — every file the config reads, plus
    /// the IDE's own mounts — so that any edit reads as a change.
    fn setup_hash(&self, config: &DevcontainerConfig) -> Option<String> {
        config_hash(config, &self.ide_mounts(config)).ok()
    }

    pub fn pending_changes(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    /// Whose config a reload would build from right now, and why the
    /// project's was passed over when it was — the answer `reload` logs,
    /// available before the reload so the tool that starts one can say it
    /// to the agent. A baseline the IDE itself cannot write is reported as
    /// a baseline with that as the reason; it is not this reader's job to
    /// fail.
    pub fn resolve_authority(&self) -> (ConfigAuthority, Option<String>) {
        match self.resolve_config_uncached() {
            Ok(resolved) => (resolved.authority, resolved.reason),
            Err(e) => (ConfigAuthority::Baseline, Some(format!("{e:#}"))),
        }
    }

    /// Test seam: force the pending-changes flag, so the confirmation gate
    /// keyed on it can be exercised without a running container to drift
    /// against.
    #[doc(hidden)]
    pub fn set_pending_for_tests(&self, pending: bool) {
        self.set_pending(pending);
    }

    /// Hash of the config the running container was built from, if running.
    pub fn running_hash(&self) -> Option<String> {
        self.running_hash.lock().unwrap().clone()
    }

    /// Whether this environment's container can host a relocated agent.
    ///
    /// [`AgentHosting::Unknown`] until [`Self::probe_agent_hosting`] has
    /// answered, and a chat reading `Unknown` must keep the
    /// outside-confined topology: guessing yes and being wrong is an agent
    /// that will not start.
    pub fn agent_hosting(&self) -> AgentHosting {
        self.hosting.lock().unwrap().clone()
    }

    /// The `bin` directory of the IDE's own node in this environment's
    /// container, when the last probe found it running there
    /// (`crate::agentnode`); `None` means the agent uses the image's.
    pub fn agent_node_bin(&self) -> Option<String> {
        self.agent_node.lock().unwrap().clone()
    }

    /// Whether commands in this environment's container run as root, as
    /// its start found: `None` when not known.
    pub fn exec_is_root(&self) -> Option<bool> {
        self.exec_uid.lock().unwrap().map(|uid| uid == 0)
    }

    /// The uid commands in this environment's container run as, as its
    /// start found.
    pub fn exec_uid(&self) -> Option<u32> {
        *self.exec_uid.lock().unwrap()
    }

    /// The directory of the IDE's own Task in this environment's container,
    /// when the last probe found it running there: what an agent's `PATH`
    /// ends with, so `task` is there whatever the image carries.
    pub fn agent_task_dir(&self) -> Option<String> {
        self.agent_task.lock().unwrap().clone()
    }

    /// Ask the container whether it can host an agent, and remember the
    /// answer for as long as that container lives.
    ///
    /// Three questions, and a perfectly good devcontainer may answer no to
    /// any of them:
    ///
    /// - **`node`.** Every ACP adapter here is a node program, and so is
    ///   the MCP stdio bridge that gives it the IDE's tools. The IDE's own
    ///   node is mounted into every container in a VM
    ///   (`crate::agentnode`), so the image need not carry one; the probe
    ///   runs it, since a build the image's C library cannot load is
    ///   there and useless, and falls back to the image's own node.
    /// - **A writable agent home.** The per-environment home volume mounts
    ///   at [`taste_core::policy::AGENT_HOME_IN_DEVCONTAINER`], and podman
    ///   creates a fresh named volume owned by the container's root when
    ///   the image has nothing at that path. The agent's history lives in
    ///   there, so an unwritable home is a chat that silently forgets. One
    ///   `chown` as container-root fixes it — under rootless podman that is
    ///   the user's own uid seen through the userns, so it grants nothing
    ///   on the host — and if even that fails, the answer is no.
    /// - **The IDE's sockets, actually reachable.** Mounting them is not
    ///   the same as reaching them, and the difference is not theoretical:
    ///   the endpoints are inside the container now (see [`crate::channel`]
    ///   for why the direction had to invert), but "the host bound them"
    ///   is not "a client gets an answer through them". So the container is
    ///   asked to dial each one and get a real reply out of the IDE — an
    ///   MCP response, an HTTP response from the proxy. Anything less would
    ///   be a probe of a proxy for the mechanism rather than of the
    ///   mechanism, and the failure it would let through is the worst kind:
    ///   a relocated agent that comes up fine with no IDE tools and no way
    ///   to pay for a turn.
    ///
    /// Deliberately not fatal to anything: a `No` costs relocation and
    /// nothing else.
    ///
    /// Asked while one is already under way, it answers `Unknown` at once
    /// and leaves the republish to the probe in flight.
    pub async fn probe_agent_hosting(&self) -> AgentHosting {
        if !matches!(self.state(), SupervisorState::Running { .. }) {
            return AgentHosting::Unknown;
        }
        if self.probing.swap(true, Ordering::SeqCst) {
            return AgentHosting::Unknown;
        }
        // A container met running was settled when the start that made it
        // asked (`start`, which settles first): the walks over the home
        // and the checkout come after the answer here, and were most of
        // a relaunch's wait for its agent (2026-12-20: the probe held the
        // chat 6 s on a warm start). Asked again settled if the answer is
        // no, for a container whose start never got that far.
        let (mut hosting, after) = self.probe_container_with(false).await;
        if matches!(hosting, AgentHosting::No { .. }) && after.is_some() {
            hosting = self.probe_container_with(true).await.0;
        }
        self.probing.store(false, Ordering::SeqCst);
        // Republish Running so a chat that already connected — because the
        // answer was still Unknown when it did — gets the one event it
        // relocates on. Same channel, no second mechanism, and idempotent
        // for every other subscriber.
        // The state as it stands, a change beside it included.
        let now = self.state();
        if hosting != AgentHosting::Unknown && matches!(now, SupervisorState::Running { .. }) {
            self.set_state(now);
        }
        if let (AgentHosting::Yes, Some(after)) = (&hosting, after) {
            self.settle_after(after).await;
        }
        hosting
    }

    /// [`Self::probe_agent_hosting`] without the state check or the
    /// republish, for `start` — which knows the container is up because it
    /// just started it, and has not announced it yet. Probing there is what
    /// keeps the common case to one spawn: by the time a chat sees
    /// `Running`, the answer is already in.
    async fn probe_container(&self) -> AgentHosting {
        self.probe_container_with(true).await.0
    }

    /// The probe, settling the container user's files first when
    /// `settle_first`, or else handing back what is to be settled — and
    /// checked — once the answer is out ([`Self::settle_after`]). Every
    /// step's time goes to the log with the answer.
    async fn probe_container_with(&self, settle_first: bool) -> (AgentHosting, Option<Settle>) {
        if self.inside {
            return (AgentHosting::Unknown, None);
        }
        // Asked again when it goes on: the registry says the state again.
        if let Some(why) = self.vm_paused() {
            self.log(format!(
                "not asking whether an agent can move into this container yet: its VM is \
                 paused: {why}"
            ));
            return (AgentHosting::Unknown, None);
        }
        let began = std::time::Instant::now();
        let mut lap = began;
        let mut steps: Vec<(&str, u128)> = Vec::new();
        let mut time = |step: &'static str| {
            let now = std::time::Instant::now();
            steps.push((step, now.duration_since(lap).as_millis()));
            lap = now;
        };
        let name = self.container_name();
        // As the user the container's commands run as, which is who the
        // answers are about.
        let user = self.container_user();
        let sh = |script: String| {
            let mut args: Vec<String> = vec!["exec".into()];
            if let Some(user) = &user {
                args.extend(["--user".into(), user.clone()]);
            }
            args.extend([name.clone(), "sh".into(), "-c".into(), script]);
            args
        };
        let home = taste_core::policy::AGENT_HOME_IN_DEVCONTAINER;
        let writable = format!("mkdir -p {home} 2>/dev/null; test -w {home}");

        // Our node first (`crate::agentnode`), the image's own after it.
        let probed = self.run_probe(sh(crate::agentnode::PROBE.into())).await;
        // What our node said when it was there and would not run — the
        // probe's last line, after podman's own words for a failed exec.
        // Podman failing to run the check at all is no answer about node.
        let podman_failed = probed
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<PodmanFault>())
            .map(|fault| fault.0.clone());
        let ours_said = probed.as_ref().err().and_then(|e| {
            let said = e.to_string();
            let said = said
                .strip_prefix("podman exec failed: ")
                .unwrap_or(&said)
                .trim()
                .to_string();
            (said != "no output" && !said.is_empty()).then_some(said)
        });
        let ours = probed
            .ok()
            .map(|bin| bin.trim().to_string())
            .filter(|bin| !bin.is_empty());
        *self.agent_node.lock().unwrap() = ours.clone();
        time("node");
        // The IDE's Task, which is static and so runs where its node may
        // not (an Alpine image).
        let task = self
            .run_probe(sh(crate::agentnode::task_probe()))
            .await
            .ok()
            .map(|dir| dir.trim().to_string())
            .filter(|dir| !dir.is_empty());
        *self.agent_task.lock().unwrap() = task;
        time("task");
        // Who the container's commands run as, for `ide_exec` to know a
        // package install it would run can only fail.
        let owner: Option<(u32, u32)> = self
            .run_probe(sh("id -u; id -g".into()))
            .await
            .ok()
            .and_then(|ids| {
                let mut ids = ids.split_whitespace().map(|id| id.parse().ok());
                Some((ids.next()??, ids.next()??))
            });
        *self.exec_uid.lock().unwrap() = owner.map(|(uid, _)| uid);
        time("user");
        let mut after = None;
        if let Some((uid, gid)) = owner {
            if settle_first {
                self.settle_ownership(&name, uid, gid).await;
                time("ownership");
            } else {
                after = Some(Settle { uid, gid });
            }
        }
        // Set where the probe got no answer, rather than a no.
        let mut unanswered = false;
        let hosting =
            if ours.is_none() && self.run_probe(sh("command -v node".into())).await.is_err() {
                unanswered = podman_failed.is_some();
                AgentHosting::No {
                    reason: match (podman_failed, ours_said) {
                        (Some(said), _) => format!(
                            "podman could not run a command in {name}, asked {PROBE_TRIES} times \
                         ({said}); restart the environment to ask again"
                        ),
                        (None, Some(said)) => format!(
                            "{name} has no node the agent can run on: the IDE's own would not \
                         run there ({said}), and the image carries none"
                        ),
                        (None, None) => format!(
                            "{name} has no node the agent can run on: the IDE's own is not \
                         mounted there, and the image carries none"
                        ),
                    },
                }
            } else {
                match self.run_probe(sh(writable)).await {
                    Err(e) => {
                        unanswered = e.downcast_ref::<PodmanFault>().is_some();
                        AgentHosting::No {
                            reason: format!("{name} cannot write the agent home at {home} ({e})"),
                        }
                    }
                    // The channel not coming up, or its answer not coming
                    // back, is as likely the VM as the container: no
                    // answer, until the tries are spent.
                    Ok(_) => match self.probe_channel(&name).await {
                        Ok(()) => AgentHosting::Yes,
                        Err(e) => {
                            unanswered = true;
                            AgentHosting::No {
                                reason: format!(
                                    "{name} cannot reach the IDE through its environment \
                                 channel ({e})"
                                ),
                            }
                        }
                    },
                }
            };
        time("home and channel");
        let hosting = self.unless_unanswered(hosting, unanswered);
        let said = match &hosting {
            AgentHosting::Yes => "yes",
            AgentHosting::No { .. } => "no",
            AgentHosting::Unknown => "no answer",
        };
        let steps = steps
            .iter()
            .map(|(step, ms)| format!("{step} {ms}"))
            .collect::<Vec<_>>()
            .join(", ");
        let line = format!(
            "asked whether an agent can move into this container: {said}, in {} ms ({steps})",
            began.elapsed().as_millis()
        );
        tracing::info!("{}: {line}", self.env.id);
        self.log(line);
        // The reason is the fact alone; its consequence is said here and
        // by each chat in its own terms (where its agent goes instead).
        if let AgentHosting::No { reason } = &hosting {
            self.log(format!("no agent can move into this container: {reason}"));
        }
        *self.hosting.lock().unwrap() = hosting.clone();
        if after.is_none() {
            self.check_checkout_writable(&name).await;
        }
        (hosting, after)
    }

    /// What a probe of a container met running left for after its answer
    /// ([`Self::probe_container_with`]): its user's files settled, and the
    /// checkout's writability said.
    async fn settle_after(&self, after: Settle) {
        let name = self.container_name();
        self.settle_ownership(&name, after.uid, after.gid).await;
        self.check_checkout_writable(&name).await;
    }

    /// Under the project's config the checkout is bound read-write, and
    /// the container's user must be able to write it, or every agent edit
    /// fails as "read-only" against a read-write mount. Said plainly when
    /// it is not so — the cause is a uid the mapping did not cover, and
    /// the rebuild is the fix.
    async fn check_checkout_writable(&self, name: &str) {
        let user = self.container_user();
        let sh = |script: String| {
            let mut args: Vec<String> = vec!["exec".into()];
            if let Some(user) = &user {
                args.extend(["--user".into(), user.clone()]);
            }
            args.extend([name.to_string(), "sh".into(), "-c".into(), script]);
            args
        };
        if self.config_authority() == ConfigAuthority::Project {
            let root = self.checkout().path().display().to_string();
            if self
                .run_probe(sh(format!("test -w '{root}'")))
                .await
                .is_err()
            {
                let who = self
                    .run_probe(sh("id -u".into()))
                    .await
                    .unwrap_or_else(|_| "?".into());
                let line = format!(
                    "the checkout at {root} is not writable by the container's user (uid \
                     {who}): the host's files belong to another uid inside. Rebuild to map \
                     your uid onto the container's user."
                );
                self.log(line.clone());
                self.events
                    .publish(Event::Toast(format!("{}: {line}", self.env.id)));
            }
        }
    }

    /// What the IDE serves down this environment's channel.
    ///
    /// Set once, by the window, for every supervisor the registry owns. Not
    /// a constructor argument because the MCP server is built *from* the
    /// registry — the cycle is real, and a setter is the honest way to
    /// close it.
    pub fn set_channel_services(&self, services: Arc<dyn ChannelServices>) {
        *self.channel_services.lock().unwrap() = Some(services);
    }

    /// This environment's live channel, attached if it is not (or not any
    /// more — a bridge dies with its container, with a `podman restart`
    /// that leaves the container's name pointing somewhere new, and with
    /// its agent host). The host is started first if it is not running,
    /// and found running otherwise: it outlives every IDE that attaches.
    ///
    /// One attachment per environment, shared by everything in the
    /// container: the exec costs ~190 ms, which is a price to pay once per
    /// container and never per connection.
    pub async fn ensure_channel(&self) -> Result<Arc<EnvChannel>> {
        let SupervisorState::Running { .. } = self.state() else {
            bail!("environment {} has no container running", self.env.id);
        };
        if let Some(why) = self.vm_paused() {
            bail!("its VM is paused: {why}");
        }
        self.open_channel().await
    }

    /// This environment's agent host as a session reaches it
    /// (`taste_core::agent_host`): through whichever attachment is live,
    /// attached again if the last one ended, and refused once the
    /// environment has no container — so an agent's session that lost its
    /// stream finds the same agent again when the attachment alone went,
    /// and learns at once when the container did.
    pub fn host_link(self: &Arc<Self>) -> Arc<dyn taste_core::agent_host::HostLink> {
        Arc::new(SupervisorLink(Arc::downgrade(self)))
    }

    /// [`Self::ensure_channel`] without the state check, for the one caller
    /// that has not announced the container yet.
    ///
    /// The check in `ensure_channel` asks the *published* state, and
    /// [`Self::start`] deliberately probes before it publishes — so routing
    /// the start-time probe through the public door made the supervisor
    /// refuse its own container for not being announced. That refusal was
    /// not a probe failing: it was latched as `AgentHosting::No` for the
    /// life of the container, and the reason it carried — "cannot reach the
    /// IDE through its environment channel (environment X has no container
    /// running)" — was then shown in the chat, about a container that had
    /// just come up. A private door with no state check keeps "is the
    /// container announced" from being asked where the answer is knowably
    /// stale.
    async fn open_channel(&self) -> Result<Arc<EnvChannel>> {
        let services = self
            .channel_services
            .lock()
            .unwrap()
            .clone()
            .context("the IDE has not wired its services to environment channels")?;
        let mut slot = self.channel.lock().await;
        if let Some(channel) = slot.as_ref() {
            if channel.alive() {
                return Ok(channel.clone());
            }
        }
        self.learn_agent_node().await;
        let node = self.node_program();
        let channel = EnvChannel::start(
            self.env.id.clone(),
            &self.container_name(),
            self.container_user().as_deref(),
            &node,
            &self.substrate(),
            services,
        )
        .await?;
        *slot = Some(channel.clone());
        Ok(channel)
    }

    /// Where the IDE's node is in this container, asked of the container
    /// when no hosting probe has answered: the keeper attaches to what runs
    /// and probes nothing, so it started the bridge with the image's `node`
    /// — none in an image of a project that is not node's — and served no
    /// agent at all through an IDE's restart, whose model requests were
    /// held and then cut (2026-12-06, "API Error: Connection dropped
    /// (ECONNRESET)"). Once a probe has answered, what it found stands,
    /// the image's own node included.
    async fn learn_agent_node(&self) {
        if self.inside
            || self.agent_hosting() != AgentHosting::Unknown
            || self.agent_node_bin().is_some()
        {
            return;
        }
        let mut args: Vec<String> = vec!["exec".into()];
        if let Some(user) = self.container_user() {
            args.extend(["--user".into(), user]);
        }
        args.extend([
            self.container_name(),
            "sh".into(),
            "-c".into(),
            crate::agentnode::PROBE.into(),
        ]);
        if let Ok(bin) = self.run_probe(args).await {
            let bin = bin.trim();
            if !bin.is_empty() {
                *self.agent_node.lock().unwrap() = Some(bin.to_string());
            }
        }
    }

    /// The `node` the IDE's own programs in this container run on: the
    /// IDE's pinned node by its path when the probe found it running there
    /// — it is on no PATH, since it is mounted rather than installed — and
    /// the image's `node` otherwise. The agent is told the same thing
    /// through `agent_node_bin`; the agent host, its bridge, and the reach probe are
    /// node programs too, and asked the image's PATH alone they failed in
    /// every image without a node of its own.
    fn node_program(&self) -> String {
        match self.agent_node_bin() {
            Some(bin) => format!("{}/node", bin.trim_end_matches('/')),
            None => "node".to_string(),
        }
    }

    /// The in-container endpoints a relocated spawn points at, if this
    /// environment's channel is up. `None` is a chat that stays
    /// outside-confined — an agent told to dial a socket nothing is serving
    /// would come up with no tools.
    pub fn channel_paths(&self) -> Option<ChannelPaths> {
        let channel = self.channel.try_lock().ok()?;
        let channel = channel.as_ref()?;
        channel.alive().then(|| channel.paths().clone())
    }

    /// Can something in this container get a real answer out of the IDE
    /// through the channel? The question itself is
    /// [`crate::channel::REACH_PROBE`]; this opens the channel and asks it.
    ///
    /// Only services the IDE actually offers are probed: with
    /// `TASTE_AUTH_PROXY=0` there is no proxy to answer, and failing an
    /// environment for a door the IDE never opened would be a lie.
    async fn probe_channel(&self, name: &str) -> Result<()> {
        // `open_channel`, not `ensure_channel`: this runs from `start`,
        // before `Running` is published, and the state check would refuse
        // the very container being probed.
        let channel = self.open_channel().await?;
        let serves_auth = self
            .channel_services
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|services| services.serves(crate::channel::Service::Auth));
        // As the agent will dial it.
        let mut args: Vec<String> = vec!["exec".into()];
        if let Some(user) = self.container_user() {
            args.extend(["--user".into(), user]);
        }
        args.extend([
            name.to_string(),
            self.node_program(),
            "-e".into(),
            crate::channel::REACH_PROBE.into(),
            channel.paths().mcp.display().to_string(),
        ]);
        if serves_auth {
            args.push(channel.paths().auth.display().to_string());
        }
        self.run_captured(args).await.map(|_| ())
    }

    /// [`Self::probe_container`]'s answer once a probe that got none is
    /// accounted for: `Unknown`, and asked again in a while, until
    /// [`HOSTING_ASKED_AGAIN`] is spent; the no it would have been after.
    /// A no latched for a probe that got no answer is a container that
    /// never hosts its agent until it is restarted, and a VM paused for
    /// its host's disk made one of every probe that ran while it was.
    fn unless_unanswered(&self, hosting: AgentHosting, unanswered: bool) -> AgentHosting {
        let AgentHosting::No { reason } = &hosting else {
            self.hosting_unanswered.store(0, Ordering::SeqCst);
            return hosting;
        };
        if !unanswered {
            return hosting;
        }
        let tries = self.hosting_unanswered.fetch_add(1, Ordering::SeqCst) as usize;
        let Some(wait) = HOSTING_ASKED_AGAIN.get(tries).copied() else {
            return hosting;
        };
        self.log(format!(
            "could not ask whether an agent can move into this container ({reason}); \
             asking again in {}s",
            wait.as_secs()
        ));
        let me = self.me.clone();
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            if let Some(me) = me.upgrade() {
                if me.agent_hosting() == AgentHosting::Unknown {
                    me.probe_agent_hosting().await;
                }
            }
        });
        AgentHosting::Unknown
    }

    /// Why this environment's VM is paused, while it is.
    pub fn vm_paused(&self) -> Option<String> {
        self.vm_paused.lock().unwrap().clone()
    }

    /// The registry read this environment's VM paused, for `why`, or going
    /// on (`None`).
    pub fn set_vm_paused(&self, why: Option<String>) {
        *self.vm_paused.lock().unwrap() = why;
    }

    fn forget_agent_hosting(&self) {
        self.hosting_unanswered.store(0, Ordering::SeqCst);
        *self.hosting.lock().unwrap() = AgentHosting::Unknown;
        *self.agent_node.lock().unwrap() = None;
        // The agent host lives in the container; a container that is gone
        // (or about to be) is not one to keep an address for. Dropping the
        // attachment kills its bridge, and the host closes every connection
        // that started on it, which is what a relocated agent's death
        // already looks like from the IDE side.
        if let Ok(mut channel) = self.channel.try_lock() {
            *channel = None;
        }
    }

    /// Keep this environment's log on disk from now on, as well as in its
    /// ring. Opened with a line saying which process it is, since a file
    /// outlives the run that wrote it and the next run appends.
    pub fn set_log_file(&self, file: Arc<taste_core::logfile::LogFile>) {
        file.line(&format!(
            "--- taste-ide {} (pid {}) supervising {}",
            env!("CARGO_PKG_VERSION"),
            std::process::id(),
            self.env.id
        ));
        *self.log_file.lock().unwrap() = Some(file);
    }

    /// Last `n` lines of build/startup output (for the MCP `devcontainer_logs`
    /// tool and the supervisor console tab's backfill).
    pub fn logs_tail(&self, n: usize) -> Vec<String> {
        let logs = self.logs.lock().unwrap();
        logs.iter().rev().take(n).rev().cloned().collect()
    }

    /// Say a running environment's state again, after its VM was paused
    /// or went on: nothing about the container changed, so nothing else
    /// would, and a chat that tried its channel once while the VM was
    /// frozen waits on a settled state to try again (`chat.rs`,
    /// `on_environment_state`). `Running` is republished already when the
    /// hosting probe answers, so a listener takes it twice without harm.
    pub fn republish_running(&self) {
        let state = self.state();
        if matches!(state, SupervisorState::Running { .. }) {
            self.set_state(state);
        }
    }

    fn set_state(&self, state: SupervisorState) {
        // Mid-move, what the move is doing is the state, whatever the
        // steps of it would otherwise have said.
        let state = match (self.moving.lock().unwrap().as_ref(), state) {
            (Some((what, _)), state) if !matches!(state, SupervisorState::Preparing { .. }) => {
                SupervisorState::Preparing { what: what.clone() }
            }
            (_, state) => state,
        };
        *self.state.lock().unwrap() = state.clone();
        self.events.publish(Event::DevcontainerState {
            env: self.env.id.clone(),
            state: state.to_event(),
        });
        self.sync_log_follower(&state);
        self.sync_tunnel(&state);
    }

    /// Last `n` lines the container itself wrote — its main process's
    /// stdout and stderr, as `podman logs` keeps them.
    pub fn container_logs_tail(&self, n: usize) -> Vec<String> {
        let logs = self.container_logs.lock().unwrap();
        logs.iter().rev().take(n).rev().cloned().collect()
    }

    /// Keep the runtime log's followers alive while the container runs,
    /// and none otherwise. Two streams, because the one the devcontainer
    /// spec formally gives a container — its main process's output,
    /// `podman logs --follow` — is empty for nearly every devcontainer:
    /// `overrideCommand` is on by default and PID 1 is `sleep infinity`,
    /// which writes nothing, ever (David, 2026-09-21: "I never see
    /// anything in runtime logs"). So podman's own events about the
    /// container are followed beside it — started, died with its exit
    /// code, OOM-killed, an exec session that ended badly — and the
    /// commands agents run in it are told here by the MCP server
    /// (`ide_exec`). For a systemd image the first stream is the
    /// journal's console, and it carries the rest of the story.
    fn sync_log_follower(&self, state: &SupervisorState) {
        let running = matches!(state, SupervisorState::Running { .. });
        let mut slot = self.log_follower.lock().unwrap();
        if !running {
            for follower in slot.drain(..) {
                follower.abort();
            }
            return;
        }
        if slot.iter().any(|follower| !follower.is_finished()) {
            return;
        }
        slot.clear();
        // Only where there is a runtime to follow on: a state set from a
        // test's thread has nobody to read the stream for it.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        self.push_container_output(
            "[taste-ide] following the container: its main process's output, podman's events \
             about it, and the commands agents run in it"
                .to_string(),
        );
        slot.push(self.spawn_events_follower(&runtime));
        let args: Vec<String> = vec![
            "logs".into(),
            "--follow".into(),
            "--tail".into(),
            "500".into(),
            self.container_name(),
        ];
        // For as long as the IDE runs and no longer: a follower that
        // outlived its window held the guest's idle power-off off for
        // hours (`crate::lifelong`).
        let mut command = self.substrate().lifelong_command(&args);
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let ring = self.container_logs.clone();
        let events = self.events.clone();
        let env = self.env.id.clone();
        let task = runtime.spawn(async move {
            let mut child = match crate::lifelong::Lifelong::spawn(command) {
                Ok(child) => child,
                Err(e) => {
                    tracing::debug!("{env}: podman logs --follow did not start: {e}");
                    return;
                }
            };
            let stdout = child.stdout();
            let stderr = child.stderr();
            let push = move |line: String| {
                ring_push(&mut ring.lock().unwrap(), line.clone());
                events.publish(Event::ContainerOutput {
                    env: env.clone(),
                    line,
                });
            };
            let push = Arc::new(push);
            let read = |stream: Option<tokio::process::ChildStdout>,
                        push: Arc<dyn Fn(String) + Send + Sync>| async move {
                let Some(stream) = stream else { return };
                let mut lines = crate::redraw_lines::Lines::new(stream);
                while let Ok(Some(line)) = lines.next_line().await {
                    push(line);
                }
            };
            let read_err = |stream: Option<tokio::process::ChildStderr>,
                            push: Arc<dyn Fn(String) + Send + Sync>| async move {
                let Some(stream) = stream else { return };
                let mut lines = crate::redraw_lines::Lines::new(stream);
                while let Ok(Some(line)) = lines.next_line().await {
                    push(line);
                }
            };
            let out: Arc<dyn Fn(String) + Send + Sync> = push.clone();
            let err: Arc<dyn Fn(String) + Send + Sync> = push;
            tokio::join!(read(stdout, out), read_err(stderr, err));
            child.wait().await;
        });
        slot.push(task.abort_handle());
    }

    /// One line into the runtime log's ring and onto the bus, from the
    /// IDE's side of the container.
    pub fn push_container_output(&self, line: String) {
        {
            let mut ring = self.container_logs.lock().unwrap();
            if ring.len() >= LOG_RING_CAPACITY {
                ring.pop_front();
            }
            ring.push_back(line.clone());
        }
        self.events.publish(Event::ContainerOutput {
            env: self.env.id.clone(),
            line,
        });
    }

    /// `podman events --stream` for this container, into the runtime log:
    /// the lifecycle podman sees — start, died with its exit code, oom,
    /// kill, stop, restart, pause, health — and an exec session that ended
    /// with a non-zero exit. Not every `exec` and `exec_died`: the IDE
    /// itself execs into the container constantly (the files service, a
    /// recheck, a probe), and a log of those is a log of the IDE.
    fn spawn_events_follower(&self, runtime: &tokio::runtime::Handle) -> tokio::task::AbortHandle {
        let args: Vec<String> = vec![
            "events".into(),
            "--stream".into(),
            "--filter".into(),
            format!("container={}", self.container_name()),
            "--format".into(),
            "json".into(),
        ];
        // As long as the IDE runs and no longer, as the log's follower.
        let mut command = self.substrate().lifelong_command(&args);
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let ring = self.container_logs.clone();
        let events = self.events.clone();
        let env = self.env.id.clone();
        let task = runtime.spawn(async move {
            let mut child = match crate::lifelong::Lifelong::spawn(command) {
                Ok(child) => child,
                Err(e) => {
                    tracing::debug!("{env}: podman events --stream did not start: {e}");
                    return;
                }
            };
            let Some(stdout) = child.stdout() else {
                return;
            };
            let mut lines = tokio::io::BufReader::new(stdout).lines();
            while let Ok(Some(raw)) = lines.next_line().await {
                let Some(line) = podman_event_line(&raw) else {
                    continue;
                };
                {
                    let mut ring = ring.lock().unwrap();
                    if ring.len() >= LOG_RING_CAPACITY {
                        ring.pop_front();
                    }
                    ring.push_back(line.clone());
                }
                events.publish(Event::ContainerOutput {
                    env: env.clone(),
                    line,
                });
            }
            child.wait().await;
        });
        task.abort_handle()
    }

    fn set_pending(&self, pending: bool) {
        if self.pending.swap(pending, Ordering::SeqCst) != pending {
            self.events.publish(Event::DevcontainerPendingChanges {
                env: self.env.id.clone(),
                pending,
            });
        }
    }

    /// The log ring is per-supervisor, so it is per-environment for free —
    /// no de-interleaving, no shared buffer. The event carries the id so a
    /// subscriber showing one environment's build can drop the rest.
    pub(crate) fn log(&self, line: impl Into<String>) {
        let line = line.into();
        let read = taste_core::redraw::read(&line);
        // The file has each line once, as it ends: a progress bar's last
        // state, and none of its passing ones (`taste_core::redraw`).
        if !read.open {
            if let Some(file) = self.log_file.lock().unwrap().as_ref() {
                file.line(read.text);
            }
        }
        ring_push(&mut self.logs.lock().unwrap(), line.clone());
        self.events.publish(Event::DevcontainerLog {
            env: self.env.id.clone(),
            line,
        });
    }

    /// Re-evaluate config presence and drift. Called at startup and by the
    /// file watcher on every relevant filesystem event.
    pub fn recheck(&self) -> Result<()> {
        // Self-hosting FALLBACK (no reachable runtime): we ARE the
        // devcontainer, running by definition; drift is managed from the
        // host IDE. With a forwarded podman socket this branch is skipped
        // and the devcontainer is supervised as a real sibling.
        if self.inside {
            if self.state()
                != (SupervisorState::Running {
                    container_id: "self".into(),
                    change: None,
                })
            {
                self.set_state(SupervisorState::Running {
                    container_id: "self".into(),
                    change: None,
                });
            }
            self.set_pending(false);
            return Ok(());
        }
        // Watch `.devcontainer/` whenever it exists, before anything is
        // parsed. Arming this on a *successful* parse was a real hole: a
        // malformed devcontainer.json made discovery fail, recheck returned
        // early, and the watcher was never armed — so the agent's edits
        // fixing that very file raised no event, and the environment sat
        // broken until something else happened to trigger a recheck. The
        // file the repair loop edits is the one it cannot afford to stop
        // watching.
        self.watch_devcontainer_dir();
        // A checkout in a VM is read through its mirror, which is brought
        // up to date first: a recheck reads what the checkout has now.
        if let Err(e) = self.refresh_config_mirror() {
            self.log(format!("the config mirror could not be refreshed: {e:#}"));
        }
        // "Is there a project config at all" — the question that separates
        // NoConfig from ConfigDetected. Whether it is *usable* is
        // `resolve_config`'s business, not this one's.
        let project = DevcontainerConfig::discover(&self.config_root())
            .ok()
            .flatten();
        let current = self.state();
        match &current {
            SupervisorState::Running { .. } => {
                // Drift is one question now: does the container that is
                // running match what the ladder would resolve today? That
                // covers the cases the old three-armed version handled and
                // the two the baseline introduces —
                //
                //   * a baseline container running beside a repo that has no
                //     config is the correct steady state, not drift (the old
                //     code flagged "config deleted" unconditionally); and
                //   * a project config that has just become healthy while
                //     the baseline runs IS drift, which is precisely how the
                //     repair loop finishes: the banner lights up, and
                //     `devcontainer_reload` asks the user to apply it.
                let resolved = self.resolve_config()?;
                let hash = config_hash(&resolved.config, &self.ide_mounts(&resolved.config))?;
                let drift = self.running_hash().as_deref() != Some(hash.as_str())
                    // A change of authority is drift even if the hashes
                    // somehow agreed: it is a change of mode.
                    || resolved.authority != self.config_authority();
                self.set_pending(drift);
            }
            SupervisorState::NoConfig | SupervisorState::Preparing { .. } => {
                // A previous IDE instance may have left a container running
                // — of either authority. Adopt it rather than sitting in
                // safe mode next to a healthy environment.
                if let Some(container_id) = self.adopt_running_container() {
                    self.set_state(SupervisorState::Running {
                        container_id,
                        change: None,
                    });
                } else if project.is_some() {
                    self.set_state(SupervisorState::ConfigDetected);
                    self.set_pending(false);
                } else {
                    // NoConfig — which is no longer a dead end. It is the
                    // state a workspace with no devcontainer starts in, and
                    // `reload` will bring the baseline up from here. Said
                    // when the stages left it in Preparing: the window
                    // brings the baseline up on the NoConfig it is TOLD,
                    // and a primary left in "placing the checkout" never
                    // told it anything — the startup sat on "the container
                    // comes next" for an hour (2026-09-22).
                    if matches!(current, SupervisorState::Preparing { .. }) {
                        self.set_state(SupervisorState::NoConfig);
                    }
                    self.set_pending(false);
                }
            }
            // A config edit after a failure (or stop) is the fix loop in
            // action: return to ConfigDetected so Start reappears and MCP
            // reports progress instead of a stale failure.
            SupervisorState::Failed { .. } | SupervisorState::Stopped if project.is_some() => {
                self.set_state(SupervisorState::ConfigDetected);
                self.set_pending(false);
            }
            _ => {}
        }
        Ok(())
    }

    /// Idempotently watch `.devcontainer/` once it exists. notify tolerates
    /// re-watching the same path; errors are non-fatal.
    fn watch_devcontainer_dir(&self) {
        let watch = self.config_watch.lock().unwrap().clone();
        // Nobody is watching this environment, so there is nothing to
        // re-arm — the root watch is not on either. A supervisor reaches
        // that state exactly one way: built straight from a constructor,
        // which only the tests do.
        // inotify watches host directories. A checkout in a VM has its
        // config directory watched from over there, by the files service,
        // which re-arms the mirror this supervisor reads.
        if let (Some(watch), Some(root)) = (
            watch.as_ref().and_then(std::sync::Weak::upgrade),
            self.checkout().local_path(),
        ) {
            watch.arm_devcontainer_dir(root);
        }
    }

    /// Told where the fleet's config watcher is, by that watcher, as it
    /// takes this environment on ([`crate::configwatch::ConfigWatch::add`]).
    ///
    /// There is no `start_watching` here any more: an environment does not
    /// own an inotify instance, because instances are per-uid and scarce
    /// while descriptors are not.
    pub fn set_config_watch(&self, watch: std::sync::Weak<crate::configwatch::ConfigWatch>) {
        *self.config_watch.lock().unwrap() = Some(watch);
    }

    /// At startup: if this environment's container is already running,
    /// point execution into it and report honest drift from the config
    /// hash it was created with (stored as a container label).
    ///
    /// Reconciliation is by **label**, not by name lookup. Names are ours
    /// to compute and they will keep changing; the labels are the container's
    /// own claim about which workspace and environment it belongs to, so a
    /// container built by a build whose naming we no longer produce is still
    /// recognised — and a container that merely happens to sit at a name we
    /// would have chosen is not adopted.
    /// The authority comes off the container's own label rather than from
    /// the config now on disk, because those two legitimately disagree in
    /// the case that matters most: a baseline container still running beside
    /// a project config the agent has since repaired. Reading the config
    /// would adopt that container as though it were the project's, quietly
    /// unlocking the workspace to writes the read-only mount still refuses.
    fn adopt_running_container(&self) -> Option<String> {
        // Through the substrate, like everything else. This call site used
        // to build its own `podman`/`flatpak-spawn` command and re-detect
        // the sandbox for itself, which meant adoption was the one podman
        // invocation that would have kept looking at the host after the
        // rest of the IDE moved into a VM — and it would have adopted
        // nothing, silently, forever.
        let output = self
            .substrate()
            .std_command(&[])
            .args([
                "ps",
                "--filter",
                &format!("label={LABEL_WORKSPACE}={}", self.workspace_key()),
                "--filter",
                &format!("label={LABEL_ENV}={}", self.env.id),
                "--format",
                &format!(
                    r#"{{{{.Names}}}}|{{{{.Label "{LABEL_CONFIG_HASH}"}}}}|{{{{.Label "{LABEL_AUTHORITY}"}}}}|{{{{.Label "{LABEL_PORTS}"}}}}"#
                ),
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let line = text.lines().find(|l| !l.trim().is_empty())?;
        let mut fields = line.trim().split('|');
        let name = fields.next()?.to_string();
        let started_hash = fields.next()?.to_string();
        // Absent or `<no value>` reads as Project — the meaning every
        // container that ran before this label existed already had.
        let authority =
            ConfigAuthority::from_label(crate::reconcile::label(fields.next().unwrap_or_default()));
        // Where its ports actually landed, so the rows dial the right
        // address; a container from before the label reads as "each on
        // its own number", which is what it did.
        *self.published_ports.lock().unwrap() =
            parse_ports_label(crate::reconcile::label(fields.next().unwrap_or_default()))
                .into_iter()
                .collect();

        // Resolve against the same ladder a reload would take, so the drift
        // comparison is like-for-like.
        let resolved = self.resolve_config().ok()?;
        // Personal's baseline left running beside a project config that is
        // usable now — the last launch's stand-in for a build that failed —
        // is not adopted: the baseline is for a config absent or broken,
        // and adopting it put Personal in safe mode behind a Rebuild button
        // (David, 2026-10-04: "I shouldn't see this!!!!"). Not adopted,
        // Personal reads as a config not yet built, and the window's own
        // bring-up builds it (`reload_baseline`), replacing this container.
        if self.env.id.is_primary()
            && authority == ConfigAuthority::Baseline
            && resolved.authority == ConfigAuthority::Project
        {
            self.log(format!(
                "{name} is the baseline, left running beside a project config that is \
                 usable now; the project's environment is built instead"
            ));
            return None;
        }
        // The adopted container's working directory is the one its OWN
        // config gave it, which its authority label names: the baseline's
        // `/workspace` for a baseline container, the project's
        // `workspaceFolder` for a project one. It used to be the resolved
        // config's regardless, and while the project image built in a new
        // VM the baseline ran with the project's workdir on the exec
        // target — every shell and agent exec died on `crun: chdir to
        // /workspaces/taste-ide: No such file or directory` (David,
        // 2026-09-22). The drift flag below still says the two rungs
        // disagree; the workdir just stops lying about the container.
        // Its user likewise.
        let own = match authority {
            ConfigAuthority::Baseline => crate::baseline::ensure_baseline_config().ok(),
            ConfigAuthority::Project => None,
        };
        let own = own.as_ref().unwrap_or(&resolved.config);
        // With the spec's variables said, as the start that made it said
        // them: adopted raw, a Compose config's
        // `/workspaces/${localWorkspaceFolderBasename}` was every exec's
        // working directory after an IDE restart, and each died before it
        // ran, exit 127 (Hetchy, 2026-12-06).
        let workdir = self.expand_workspace_vars(own.workspace_folder());
        let user = own.effective_user().map(str::to_string);
        self.exec
            .set_container_as(name.clone(), workdir, authority, user.clone());
        *self.authority.lock().unwrap() = authority;
        *self.running_hash.lock().unwrap() = Some(started_hash.clone());
        *self.git_exec.lock().unwrap() = Some((name.clone(), user));
        let drift = config_hash(&resolved.config, &self.ide_mounts(&resolved.config))
            .map(|hash| hash != started_hash)
            .unwrap_or(true)
            || authority != resolved.authority;
        self.set_pending(drift);
        self.log(format!(
            "adopted running container {name} ({} config)",
            authority.label()
        ));
        Some(name)
    }

    /// Does the container this environment believes it is running still
    /// exist on the substrate?
    ///
    /// **This is what a recreated machine looks like from up here.** A
    /// machine is cattle — the answer to one that is wrong is `rm` and
    /// `init`, not repair — and every container inside it dies with it. The
    /// supervisor's own state is host-side and survives, so without this it
    /// would go on reporting `Running` against a container id that names
    /// nothing, `ide_exec` would fail with podman's "no such container"
    /// instead of the IDE's "this environment is down", and a chat would
    /// keep trying to relocate into it.
    ///
    /// The same check covers the mundane cases it was always worth having:
    /// a container the user removed by hand, and a podman that was
    /// restarted underneath us.
    ///
    /// Returns whether the environment is still up. Only ever demotes —
    /// finding a container is not grounds to claim a state the lifecycle
    /// did not produce.
    pub async fn reconcile_container_presence(&self) -> bool {
        if self.inside {
            return true; // we are the container; it exists by construction
        }
        if !matches!(self.state(), SupervisorState::Running { .. }) {
            return false;
        }
        let name = self.container_name();
        let present = self
            .run_captured(vec![
                "ps".into(),
                "--filter".into(),
                format!("name=^{name}$"),
                "--format".into(),
                "{{.Names}}".into(),
            ])
            .await
            .map(|out| out.lines().any(|line| line.trim() == name))
            // A podman that cannot be asked is not a container that is
            // gone. Tearing an environment down because the substrate was
            // briefly unreachable would be worse than the stale state.
            .unwrap_or(true);
        if present {
            return true;
        }
        self.log(format!(
            "{name} is gone from {} — the environment is down; \
             reload to bring it back",
            self.substrate().provider().describe()
        ));
        *self.running_hash.lock().unwrap() = None;
        *self.git_exec.lock().unwrap() = None;
        self.exec.set_host();
        self.forget_agent_hosting();
        self.set_state(SupervisorState::Stopped);
        self.set_pending(false);
        false
    }

    fn workspace_key(&self) -> String {
        environment::workspace_key(&self.env.workspace_root)
    }

    /// This environment's container name. Derived in one place for the
    /// whole IDE — see [`taste_core::environment`].
    pub fn container_name(&self) -> String {
        environment::env_container_name(&self.env.workspace_root, &self.env.id)
    }

    /// The labels every container and image of this environment carries.
    /// They are what reconciliation and cleanup enumerate by.
    fn resource_labels(&self) -> Vec<String> {
        vec![
            "--label".into(),
            format!("{LABEL_WORKSPACE}={}", self.workspace_key()),
            "--label".into(),
            format!("{LABEL_ENV}={}", self.env.id),
        ]
    }

    /// A repo-declared volume name, namespaced to this environment.
    fn namespaced_volume(&self, declared: &str) -> String {
        environment::env_config_volume(&self.env.workspace_root, &self.env.id, declared)
    }

    /// A repo-declared mount spec with its named volume namespaced.
    fn namespaced_mount(&self, mount: &str) -> String {
        crate::config::rewrite_volume_source(mount, |declared| self.namespaced_volume(declared))
    }

    /// The mounts the IDE adds on its own account, regardless of what the
    /// repo asked for. Separate from `start` so the same list can be
    /// HASHED — see `config_hash`. Change what is mounted and every running
    /// container goes stale by itself, which is the only version of this
    /// that survives someone forgetting.
    fn ide_mounts(&self, config: &DevcontainerConfig) -> Vec<String> {
        let workdir = config.workspace_folder().to_string();
        let mut mounts: Vec<String> = Vec::new();

        // The workspace a SECOND time, at its host path. That is what makes
        // every path an agent exchanges with the IDE mean the same thing on
        // both sides — no translation layer — and it keeps the agent
        // conversation history findable, since the adapter keys history by
        // working directory.
        // Both binds carry the same flags.
        let host_path = self.checkout().path().display().to_string();
        if host_path != workdir {
            mounts.push("-v".into());
            mounts.push(format!(
                "{host_path}:{host_path}:{}",
                workspace_bind_flags(!self.checkout().is_local())
            ));
        }

        // The agent own home. A volume so credentials and history outlive a
        // rebuild; not /home/dev, which is the USER home in here. Per
        // ENVIRONMENT, not per machine: the old single global volume would
        // have put every environment's agent in one home directory.
        mounts.push("-v".into());
        mounts.push(format!(
            "{}:{}",
            environment::env_home_volume(&self.env.workspace_root, &self.env.id),
            taste_core::policy::AGENT_HOME_IN_DEVCONTAINER
        ));

        // The agent's own node, read-only, so an agent moves into a
        // project's container whatever its image carries
        // (`crate::agentnode`). In a VM only: that is where it is deployed,
        // and where every environment's container runs.
        if !self.checkout().is_local() {
            mounts.push("-v".into());
            mounts.push(crate::agentnode::mount_arg());
        }

        // **No IDE socket is mounted here, deliberately.** The MCP socket
        // and the auth proxy's socket used to ride in at their host paths,
        // and on an SELinux-enforcing host that was theatre: the mount
        // succeeded, the file was readable, and `connect(2)` returned EACCES
        // because a `container_t` process may not `connectto` a socket the
        // unconfined IDE bound. The direction is inverted now — the IDE
        // execs a host that binds those endpoints *inside* the container
        // (see `crate::channel`) — so the repo's own container is handed one
        // host path and one only: its checkout.
        //
        // Removing these two mounts changes the config hash, so every
        // running container is stale by itself the first time this ships,
        // which is exactly what should happen: their contents changed.

        // A generation mark for the user-namespace mapping (`userns_flag_for`),
        // hashed like the mounts so that a container started before the
        // mapping existed reads as stale and is offered its rebuild — an
        // adopted one kept running unmapped, with the checkout owned by
        // root inside and the agent unable to write a byte of it (David,
        // 2026-09-16: "Still an issue"). Bump it whenever what the IDE does
        // to a container's identity changes.
        mounts.push("--label".into());
        mounts.push(format!("{LABEL_USERNS_GENERATION}=1"));

        mounts
    }

    /// The image tag for a config — keyed by the BUILD hash, so every
    /// environment of this workspace whose config hashes the same shares
    /// one image instead of each holding its own copy.
    fn image_tag(&self, config: &DevcontainerConfig) -> Result<String> {
        Ok(environment::env_image_tag(&build_hash(config)?))
    }

    /// The image `config` runs from, as podman names it: the tag it
    /// builds to, or the registry image it pulls. `None` for a config that
    /// names neither.
    fn project_image_ref(&self, config: &DevcontainerConfig) -> Option<String> {
        if config.dockerfile_path().is_some() {
            self.image_tag(config).ok()
        } else {
            config.image.clone()
        }
    }

    /// The image tag of the config currently on disk, if it builds one.
    /// `None` means "nothing for us to remove": no config, or a config that
    /// pulls a registry image rather than building.
    fn current_image_tag(&self) -> Option<String> {
        let config = DevcontainerConfig::discover(&self.config_root())
            .ok()
            .flatten()?;
        config.dockerfile_path()?;
        self.image_tag(&config).ok()
    }

    /// Which podman service this environment's containers live on.
    pub fn substrate(&self) -> Arc<crate::substrate::Substrate> {
        self.substrate.lock().unwrap().clone()
    }

    /// Point this environment at a substrate. The registry's job, and it
    /// does every environment at once — see
    /// [`crate::EnvironmentRegistry::set_substrate`].
    pub fn set_substrate(&self, substrate: Arc<crate::substrate::Substrate>) {
        // The exec context resolves `podman exec` against a target of its
        // own, aimed at construction; a substrate that moves must move it
        // too, or terminals and `ide_exec` keep dialling the podman the
        // container is no longer on.
        self.exec.set_podman_target(substrate.target().clone());
        *self.substrate.lock().unwrap() = substrate;
    }

    /// Podman never runs *in* the IDE's sandbox and — since the substrate
    /// work — not necessarily on the IDE's host either. Both facts live on
    /// the substrate; this is the only place either is consulted.
    fn podman(&self, args: &[String]) -> tokio::process::Command {
        crate::reconcile::podman(&self.substrate(), args)
    }

    /// Run a podman command, streaming its output into the log ring —
    /// and saying something when the command goes quiet, because a build
    /// that has stopped printing has not stopped working. After a RUN's
    /// last line podman commits the layer, and under rootless
    /// fuse-overlayfs a multi-gigabyte layer is minutes of silence before
    /// the layer id prints; read cold, that is a hang (David, 2026-09-06:
    /// "Improve the build output so this isn't surprising"). So the loop
    /// keeps a clock on the current step, and every [`QUIET_AFTER`] of
    /// nothing it logs what is going on and for how long.
    async fn run_logged(&self, args: Vec<String>) -> Result<()> {
        self.log(format!("$ podman {}", args.join(" ")));
        let mut child = self
            .podman(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .spawn()
            .context("spawning podman")?;
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        // Cut at a lone `\r` too: a RUN's progress bar comes as redraws
        // of its line (`taste_core::redraw`).
        let mut out_lines = crate::redraw_lines::Lines::new(stdout);
        let mut err_lines = crate::redraw_lines::Lines::new(stderr);
        let mut progress = BuildProgress::default();
        // Branch guards keep a closed stream from spinning the select loop.
        let (mut out_done, mut err_done) = (false, false);
        while !(out_done && err_done) {
            tokio::select! {
                line = out_lines.next_line(), if !out_done => match line? {
                    Some(l) => {
                        if let Some(note) = progress.saw(&l) {
                            self.log(note);
                        }
                        self.beside_line(&l);
                        self.log(l);
                    }
                    None => out_done = true,
                },
                line = err_lines.next_line(), if !err_done => match line? {
                    Some(l) => {
                        if let Some(note) = progress.saw(&l) {
                            self.log(note);
                        }
                        self.log(l);
                    }
                    None => err_done = true,
                },
                _ = tokio::time::sleep(QUIET_AFTER) => {
                    if let Some(note) = progress.quiet() {
                        self.log(note);
                    }
                }
            }
        }
        let status = child.wait().await?;
        if !status.success() {
            bail!(
                "podman {} failed: {status}",
                args.first().cloned().unwrap_or_default()
            );
        }
        Ok(())
    }

    /// Run a podman command and capture stdout (for ids and inspection).
    async fn run_captured(&self, args: Vec<String>) -> Result<String> {
        let output = self
            .podman(&args)
            .output()
            .await
            .context("running podman")?;
        if !output.status.success() {
            // The whole command and everything podman said go to the log;
            // the error is podman's own last line, which is what a banner,
            // a toast, or a prompt has room for (the full `podman run …`
            // with every mount in it was what an agent got handed as "the
            // failure", 2026-09-16).
            let err = String::from_utf8_lossy(&output.stderr);
            self.log(format!("$ podman {}", args.join(" ")));
            for line in err.lines().filter(|l| !l.trim().is_empty()) {
                self.log(line.to_string());
            }
            let last = err
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("no output");
            let verb = args.first().map(String::as_str).unwrap_or("command");
            bail!("podman {verb} failed: {last}");
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// [`Self::run_captured`] for the hosting probe's questions, whose
    /// failures are answers: a script that exits 1 has said no. Podman
    /// failing to run the script at all — its own exit, 125, a signal, or
    /// an exec whose attach socket reset under it (`read unixpacket …:
    /// connection reset by peer`, 2026-12-06) — says nothing about the
    /// container, and taking it for "the IDE's node would not run there"
    /// refused the chat its agent for as long as the container lived. So
    /// that is asked again, [`PROBE_TRIES`] times in all with a growing
    /// pause, and still failing it is a [`PodmanFault`], which the probe
    /// reports as podman's failure rather than the container's answer.
    async fn run_probe(&self, args: Vec<String>) -> Result<String> {
        let mut pause = std::time::Duration::from_millis(500);
        for attempt in 1..=PROBE_TRIES {
            let output = self
                .podman(&args)
                .output()
                .await
                .context("running podman")?;
            if output.status.success() {
                return Ok(String::from_utf8_lossy(&output.stdout).trim().to_string());
            }
            let err = String::from_utf8_lossy(&output.stderr).to_string();
            let last = podman_cause(&err);
            if !podman_side(output.status.code(), &err) {
                self.log(format!("$ podman {}", args.join(" ")));
                for line in err.lines().filter(|l| !l.trim().is_empty()) {
                    self.log(line.to_string());
                }
                bail!("podman exec failed: {last}");
            }
            if attempt == PROBE_TRIES {
                self.log(format!("$ podman {}", args.join(" ")));
                self.log(format!(
                    "podman itself failed {PROBE_TRIES} times running that: {last}"
                ));
                return Err(PodmanFault(last).into());
            }
            self.log(format!(
                "podman itself failed running a hosting check ({last}); asking again in {}ms",
                pause.as_millis()
            ));
            tokio::time::sleep(pause).await;
            pause *= 2;
        }
        unreachable!("the last try returns")
    }

    /// Full (re)build-and-start cycle. Idempotent: tears down any previous
    /// container for this workspace first. Editor buffers, git state, and
    /// agent sessions are structurally out of reach of this function — the
    /// design's "never interrupt the AI session" guarantee.
    /// The reload about to run was asked for by this environment's agent:
    /// its outcome is reported to that agent when it is in
    /// (`Event::ReloadReport`).
    pub fn note_agent_reload(&self) {
        self.agent_reload.store(true, Ordering::SeqCst);
    }

    /// Rebuild this environment's image from nothing and start its
    /// container on it: the base image pulled, no layer cached, so every
    /// package step installs what is current. What the weekly package
    /// refresh does (`crate::migration`).
    pub async fn refresh_packages(&self) -> Result<()> {
        self.fresh_build.store(true, Ordering::SeqCst);
        let result = self.reload().await;
        self.fresh_build.store(false, Ordering::SeqCst);
        result
    }

    /// Start this environment's container again on the image its tag
    /// names now, building nothing when the tag is there — the refresh of
    /// an environment whose image another environment rebuilt from
    /// nothing today (`crate::migration`).
    pub async fn restart_on_current_image(&self) -> Result<()> {
        self.reuse_image.store(true, Ordering::SeqCst);
        let result = self.reload().await;
        self.reuse_image.store(false, Ordering::SeqCst);
        result
    }

    pub async fn reload(&self) -> Result<()> {
        let result = self.reload_reporting(false).await;
        if self.agent_reload.swap(false, Ordering::SeqCst) {
            self.events.publish(Event::ReloadReport {
                env: self.env.id.clone(),
                ok: result.is_ok(),
                message: result
                    .as_ref()
                    .err()
                    .map(|e| format!("{e:#}"))
                    .unwrap_or_default(),
            });
        }
        result
    }

    /// Bring the environment up unless it already is: a start, where
    /// [`Self::reload`] is a rebuild. Asked under the lifecycle lock, so a
    /// start that waits behind another finds the environment that one
    /// brought up and leaves it. Every start goes through here — the
    /// editor's and the backlog's Start, a message sent to a stopped
    /// environment's chat — and two of them at once used to rebuild it
    /// twice: the second replaced the container the first had just started,
    /// and took down with it the agent that had just been handed the
    /// user's message (2026-10-24).
    pub async fn start(&self) -> Result<()> {
        self.reload_reporting(true).await
    }

    /// One reload; with `only_if_down`, none when the environment is
    /// already running ([`Self::start`]).
    async fn reload_reporting(&self, only_if_down: bool) -> Result<()> {
        self.refuse_while_moving()?;
        if self.inside {
            bail!(
                "the IDE is running inside this devcontainer; rebuild it from \
                 the host-side IDE (a container cannot rebuild itself, and no \
                 container runtime is forwarded in here — that would hand the \
                 agent and the repo's own build the host)"
            );
        }
        // One lifecycle operation at a time: a second reload (agent via MCP,
        // second button press) waits instead of interleaving podman calls.
        let _lifecycle = self.lifecycle.lock().await;
        if only_if_down {
            if let SupervisorState::Running { container_id, .. } = self.state() {
                self.log(format!(
                    "start requested; the environment is already running ({container_id}), so \
                     nothing is done"
                ));
                return Ok(());
            }
        }
        // A reason the network was down is the last build's; this one has
        // yet to say (and a watch waiting on it stands down if it builds).
        // Nor is a build that failed for the network passed over as broken
        // (`resolve_config`): nothing in the project was wrong, so it is
        // built again. A mirror's outage once left a project on the
        // baseline, and its agent, told the config was passed over, offered
        // to wrap the Containerfile's dnf in a retry loop (2026-12-17).
        if self.offline.lock().unwrap().take().is_some() {
            self.build_failed.lock().unwrap().take();
            self.failed_build_log.lock().unwrap().take();
        }
        let failed_before = self.build_failed.lock().unwrap().clone();
        // A build that could not reach the network is tried again after a
        // wait, a few times, before anything is said to have failed: a
        // connection that drops for a minute — a laptop's Wi-Fi, a VM's
        // first moments — is not a broken configuration, and the safe-mode
        // environment once stood in for one (David, 2026-10-27: "I'll be
        // on flakey connections often").
        let mut tries = 0;
        let result = loop {
            self.network_retry_follows
                .store(tries < NETWORK_RETRY_WAITS.len(), Ordering::SeqCst);
            let result = self.reload_locked_with(false).await;
            let offline = self.offline.lock().unwrap().clone();
            let failed_now = self.build_failed.lock().unwrap().clone();
            match offline {
                Some(line)
                    if result.is_err()
                        && failed_now.is_some()
                        && failed_now != failed_before
                        && tries < NETWORK_RETRY_WAITS.len() =>
                {
                    let wait = NETWORK_RETRY_WAITS[tries];
                    tries += 1;
                    self.log(format!(
                        "waiting for the network: trying again in {} s ({tries} of {}); the \
                         build could not reach it ({line})",
                        wait.as_secs(),
                        NETWORK_RETRY_WAITS.len()
                    ));
                    // A build beside a running container leaves it running
                    // through the wait as through the build.
                    if !matches!(self.state(), SupervisorState::Running { .. }) {
                        self.set_state(SupervisorState::Building);
                    }
                    // Forgotten, so the next try builds the project's own
                    // config rather than passing it over as failed.
                    self.build_failed.lock().unwrap().take();
                    self.offline.lock().unwrap().take();
                    tokio::time::sleep(wait).await;
                }
                _ => break result,
            }
        };
        self.network_retry_follows.store(false, Ordering::SeqCst);
        let failed_after = self.build_failed.lock().unwrap().clone();
        if result.is_err()
            && failed_after.is_some()
            && self.offline.lock().unwrap().is_some()
            && !self.fresh_build.load(Ordering::SeqCst)
        {
            // Still unreachable: the safe-mode environment stands in, and
            // the project's build follows the network back. A refresh from
            // nothing has its own watch, the reinstantiation's
            // (`EnvironmentRegistry::relocate`), which builds it from
            // nothing again; this one would build from the cache first.
            self.watch_for_network();
        }
        // A build beside a container that runs on replaced nothing, and
        // nothing stands in for it: the container that ran still does.
        let still_running = matches!(self.state(), SupervisorState::Running { .. });
        if let Err(e) = &result {
            // Said to the agent if a build beside it got this far.
            self.beside_failed(e);
        }
        if result.is_err()
            && failed_after.is_some()
            && failed_after != failed_before
            && !still_running
        {
            // The project's image would not build or pull. Nothing running
            // is the one outcome that helps nobody — the agent that could
            // repair the config lands outside any container, on a stand-in
            // it cannot write — so the baseline stands in, and the banner
            // and `devcontainer_status` carry podman's reason.
            self.log(
                "the project's environment could not be built or started; the baseline \
                 stands in so the configuration can be repaired"
                    .to_string(),
            );
            return self.reload_locked_with(false).await;
        }
        result
    }

    /// Bring the baseline up without building the project's own config —
    /// safe mode as a container, which is what safe mode is meant to be.
    ///
    /// This is what runs when the user's checkout has no container: at
    /// launch with a devcontainer.json that has not been built, after a
    /// failure and a relaunch, after a stop and a config edit. Without it
    /// the environment sat in "configured, not started" with nothing
    /// running, and its agent landed on the rung below both — outside any
    /// container, on a stand-in workspace where the config it had just
    /// written read as "File does not exist" (David, 2026-09-16: "I really
    /// need you to actually fix these reads"; "Safe mode was supposed to
    /// be its own containerized environment"). A baseline already running
    /// is left alone.
    ///
    /// **A project config is built, not set aside** (David, 2026-09-23).
    /// The automatic start used to put a config whose image this VM had
    /// never built on the baseline and wait for a Rebuild, because building
    /// runs the config's lifecycle commands and that was the user's act
    /// while they ran on the user's kernel. They run in the VM now and the
    /// reload asks nobody, so an environment placed in a VM that had not
    /// built its image — a new issue's, most often — came up in safe mode
    /// for no reason anyone could see, its agent oriented to it, and
    /// rebuilt from there. Now the start builds it, the startup page shows
    /// the build, and the baseline follows only a failure
    /// (`reload_reporting`). A config whose last build failed is still
    /// passed over by `resolve_config` until one of its files changes, so
    /// a broken build is not retried at every launch.
    pub async fn reload_baseline(&self) -> Result<()> {
        self.refuse_while_moving()?;
        if self.inside {
            bail!("the IDE is running inside this devcontainer; nothing to bring up from here");
        }
        let resolved = self.resolve_config().ok();
        let project = resolved
            .as_ref()
            .is_some_and(|r| r.authority == ConfigAuthority::Project);
        if project {
            let running = matches!(self.state(), SupervisorState::Running { .. });
            if running && self.config_authority() == ConfigAuthority::Project {
                return Ok(());
            }
            // **The baseline first, and the project's build beside it**
            // (David, 2026-12-13, through the coordinator: the agent in the
            // baseline "while the project's devcontainer builds"). A config
            // this VM has never built is minutes of build before anything
            // runs; the baseline is up in seconds, its agent works there
            // meanwhile, told so (`NEWS_ENVIRONMENT`), and the reload below
            // builds the project's image beside it and moves the agent at
            // the end of a turn. A Compose project builds as it starts, so
            // it is built as before.
            let config = resolved.as_ref().map(|r| &r.config);
            if !running
                && config.is_some_and(|c| !c.is_compose())
                && !self.project_image_built(config).await
            {
                let _lifecycle = self.lifecycle.lock().await;
                if !matches!(self.state(), SupervisorState::Running { .. }) {
                    self.reload_locked_with(true).await?;
                }
            }
            return self.reload_reporting(false).await;
        }
        let _lifecycle = self.lifecycle.lock().await;
        if matches!(self.state(), SupervisorState::Running { .. })
            && self.config_authority() == ConfigAuthority::Baseline
        {
            return Ok(());
        }
        self.reload_locked_with(true).await
    }

    /// Whether the image a project config runs is on the substrate already.
    async fn project_image_built(&self, config: Option<&DevcontainerConfig>) -> bool {
        match config.and_then(|c| self.project_image_ref(c)) {
            Some(reference) => self
                .run_captured(vec!["image".into(), "exists".into(), reference])
                .await
                .is_ok(),
            None => false,
        }
    }

    /// One reload, under the lifecycle lock: resolve, build or pull beside
    /// whatever runs, wait for a quiet point if something does, tear down,
    /// start. A project image that fails to build or pull is
    /// remembered (`remember_build_failure`) and the error returned; the
    /// caller decides whether the baseline follows. With `baseline_only`
    /// a project config that resolved is set aside for the baseline — not
    /// passed over, just not built yet — so the banner offers its Rebuild.
    async fn reload_locked_with(&self, baseline_only: bool) -> Result<()> {
        // The first line of every lifecycle run says what asked for it and
        // what it found: a baseline started under a running one is a
        // container replaced under its agent, and the state at entry is
        // what decided that (2026-09-21: two baseline starts fifty seconds
        // apart, and nothing in the log to say why the second ran).
        self.log(format!(
            "{} requested; the environment was {}",
            if baseline_only {
                "baseline start"
            } else {
                "reload"
            },
            match self.state() {
                SupervisorState::Running { container_id, .. } => {
                    format!("running ({container_id}), which this replaces")
                }
                SupervisorState::Preparing { what } => format!("getting ready ({what})"),
                SupervisorState::NoConfig => "not yet configured".to_string(),
                SupervisorState::ConfigDetected => "configured but not started".to_string(),
                SupervisorState::Building => "building".to_string(),
                SupervisorState::Starting => "starting".to_string(),
                SupervisorState::Failed { message } => format!("failed ({message})"),
                SupervisorState::Stopped => "stopped".to_string(),
            }
        ));
        // Nowhere to run: no VM was supplied, or the checkout is somewhere
        // this substrate cannot reach. Refused with the reason, in the
        // state the row and the banner read — never started on a lesser
        // rung, because there is none (docs/ENVIRONMENTS.md → "There is
        // no rung below VM isolation").
        if !self.substrate().can_host(&self.checkout()) {
            // Before the ladder has run there is nothing to refuse and
            // nothing to place into: the start waits. Reconcile places the
            // checkout and checks the environment on its own once the VM is
            // up, which is what starts it (2026-09-21: a start pressed for
            // in the first seconds put the primary in Failed with "the
            // workspace's VM is still coming up").
            if self.substrate().is_pending() {
                self.log(
                    "the workspace's VM is not up yet; the environment starts on its own once \
                     its checkout is placed there",
                );
                self.set_state(SupervisorState::Preparing {
                    what: "waiting for the workspace's VM".into(),
                });
                self.set_pending(false);
                return Ok(());
            }
            // A checkout in a VM that is down — a cloud host stopped while
            // nothing ran in it — has its VM brought up first.
            let waker = self.waker.lock().unwrap().clone();
            if let Some(waker) = waker {
                if matches!(self.checkout(), Checkout::Remote { .. }) {
                    self.log("bringing up the VM this environment's checkout is in");
                    self.set_state(SupervisorState::Preparing {
                        what: "starting its VM".into(),
                    });
                    match tokio::task::spawn_blocking(move || waker()).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => return Err(self.refuse_start(format!("{e:#}"))),
                        Err(e) => {
                            return Err(self
                                .refuse_start(format!("bringing its VM up did not finish: {e}")))
                        }
                    }
                }
            }
            // A checkout that can be put where it runs is put there first:
            // the primary's, pressed for before reconcile got to it.
            let placer = self.placer.lock().unwrap().clone();
            if let Some(placer) = placer {
                self.log("placing this environment's checkout in the workspace's VM first");
                match tokio::task::spawn_blocking(move || placer()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => return Err(self.refuse_start(format!("{e:#}"))),
                    Err(e) => {
                        return Err(
                            self.refuse_start(format!("placing the checkout did not finish: {e}"))
                        )
                    }
                }
            }
            let substrate = self.substrate();
            let checkout = self.checkout();
            if !substrate.can_host(&checkout) {
                return Err(self.refuse_start(substrate.refusal(&checkout)));
            }
        }
        // Pick the config: the project's when it is present and confined,
        // the IDE's baseline otherwise. Every early error must land in a
        // *state* — the banner and MCP read states, not Results — and the
        // only error left that can reach here is a broken IDE install (the
        // bundled baseline failing to write or parse), which is a genuine
        // failure rather than a reason to sit in safe mode.
        let resolved = match self.resolve_config() {
            Ok(resolved) => resolved,
            Err(e) => {
                self.log(format!("no usable configuration: {e:#}"));
                self.set_state(SupervisorState::Failed {
                    message: e.to_string(),
                });
                return Err(e);
            }
        };
        // A new start is a new chance for the lifecycle commands, and a
        // new image a new answer to what it has.
        self.hook_failure.lock().unwrap().take();
        self.capability_gaps.lock().unwrap().clear();
        // An automatic start sets a project config aside for the baseline
        // when its image has never been built: building it runs the
        // config's lifecycle commands, and that is the user's Rebuild (or
        // the agent's approved reload), never a launch's. A config whose
        // image IS on the substrate was built by that very act, so it runs
        // — the launch after a Rebuild lands in the project's environment,
        // not in safe mode with a banner asking for the Rebuild again
        // (David, 2026-09-21). On this host a container of the last
        // session was still running to adopt; in a VM the containers stop
        // with the window, and this is what takes adoption's place.
        let resolved = if baseline_only && resolved.authority == ConfigAuthority::Project {
            let built = match self.project_image_ref(&resolved.config) {
                Some(reference) => self
                    .run_captured(vec!["image".into(), "exists".into(), reference])
                    .await
                    .is_ok(),
                None => false,
            };
            if built {
                self.log(
                    "the project's environment was built before, so it runs; the baseline \
                     stands in only for a config that has not been built",
                );
                resolved
            } else {
                ResolvedConfig {
                    config: crate::baseline::ensure_baseline_config()?,
                    authority: ConfigAuthority::Baseline,
                    reason: Some(
                        "the project's configuration has not been built yet; it builds beside \
                         this one"
                            .to_string(),
                    ),
                }
            }
        } else {
            resolved
        };
        let ResolvedConfig {
            config,
            authority,
            reason,
        } = resolved;
        if authority == ConfigAuthority::Baseline {
            // Say why, once, at the top of the build log. "Why am I in safe
            // mode" is the first question the repair loop asks.
            match &reason {
                Some(reason) => self.log(format!("baseline environment: {reason}")),
                None => self.log(
                    "baseline environment: this checkout has no devcontainer configuration"
                        .to_string(),
                ),
            }
        }
        let hash = config_hash(&config, &self.ide_mounts(&config))?;
        let name = self.container_name();
        // How long this image took the last time, for the page's time left
        // (David, 2026-12-13: "I want progress and a countdown"): read here,
        // off the GTK thread, before the state that asks for it is said.
        let building_tag = config
            .dockerfile_path()
            .and_then(|_| self.image_tag(&config).ok());
        *self.last_build.lock().unwrap() = building_tag
            .as_deref()
            .and_then(|tag| crate::timings::last_build(&self.env.workspace_root, tag));
        let building_since = std::time::Instant::now();

        // Prepare beside what runs (docs/spikes/async-bringup.md, part two,
        // 2): the image is built or pulled BEFORE anything running is
        // touched, so a running container keeps its agent, its shell, its
        // tasks, and its ports through the build, and a build that fails
        // replaces nothing — where it once replaced the project's
        // container with the baseline. The swap that follows waits for the
        // agent's turn to end ([`Self::wait_for_quiet`]). With nothing
        // running there is nothing to keep, and the order changes nothing
        // but when the state says `Building`. A Compose project builds as
        // it starts, so it is torn down first, as before.
        let compose = config.is_compose() && authority == ConfigAuthority::Project;
        let beside = !compose && matches!(self.state(), SupervisorState::Running { .. });
        let from_baseline = self.config_authority() == ConfigAuthority::Baseline
            && authority == ConfigAuthority::Project;
        // The build beside's guard, held through the build and the wait
        // for the swap ([`ChangeGuard`]).
        let mut guard = None;
        let image = if compose {
            None
        } else {
            if beside {
                // Out of the baseline into the project's own, or a rebuild
                // of what runs: the agent is told which.
                guard = Some(self.begin_beside(from_baseline));
            } else {
                self.set_state(SupervisorState::Building);
            }
            match self
                .prepare_image(&config, authority, &name, building_since, beside)
                .await
            {
                Ok(image) => Some(image),
                Err(e) => {
                    self.beside_failed(&e);
                    return Err(e);
                }
            }
        };
        if beside {
            self.wait_for_quiet().await;
        }

        // In transition BEFORE the teardown, not after it: a relocated
        // agent lives in the container being removed, and it dies during
        // the `rm` below. Its chat reads this state to tell a rebuild's
        // ordinary death from a crash, and to wait for the environment
        // rather than respawn into the gap with no exec target; reading
        // `Running` there showed the dying exec's error as a failure and
        // raced a respawn outside the container (2026-10-02).
        if beside || compose {
            self.set_state(SupervisorState::Building);
        }
        // The swap is the state's now (`Building`, then a start), and the
        // change it ends is no longer beside anything.
        drop(guard);
        // Tear down any previous instance (ignore "no such container").
        // Each step of the teardown and the staging is said as it starts:
        // the page's step reads "Build environment image" from here, and
        // a log that said nothing until `podman build` began left 43
        // seconds of that step with no line under it (David, 2026-11-16:
        // "This log doesn't match the step"). The timestamps say which
        // step took the time.
        self.exec.set_host();
        self.forget_agent_hosting();
        self.log(format!(
            "removing the previous container ({name}), if there is one"
        ));
        let _ = self
            .run_captured(vec![
                "rm".into(),
                "-f".into(),
                "-t".into(),
                "2".into(),
                name.clone(),
            ])
            .await;

        // Any services an earlier start left beside the container: a
        // Compose config's, or one's that is a single container now.
        self.remove_services().await;
        // The working folder, with the spec's variables in it said: a
        // Compose config's is usually `/workspaces/${localWorkspaceFolderBasename}`.
        let workdir = self.expand_workspace_vars(config.workspace_folder());
        let container_id = if config.is_compose() && authority == ConfigAuthority::Project {
            self.start_compose(&config, authority, &hash, &name).await?
        } else {
            let Some(image) = image else {
                bail!("no image was prepared for {name}");
            };

            // Start the container.
            self.containers.store(1, Ordering::SeqCst);
            self.set_state(SupervisorState::Starting);
            let mut args: Vec<String> = vec![
                "run".into(),
                "-d".into(),
                "--name".into(),
                name.clone(),
                "--label".into(),
                format!("{LABEL_CONFIG_HASH}={hash}"),
                "--label".into(),
                format!("{LABEL_AUTHORITY}={}", authority.label()),
                "--workdir".into(),
                workdir.clone(),
            ];
            args.extend(self.resource_labels());
            // `${localWorkspaceFolder}` means THIS environment's checkout — the
            // clone, for a non-primary environment. The whole config is
            // evaluated against this environment's checkout, which is what
            // makes one config serve N environments without a single
            // conditional — and a checkout in a VM is bound at ITS path there,
            // since the podman doing the binding is the VM's.
            let local_workspace_folder = self.checkout().path().display().to_string();
            // A repo's mount that asks for a private label (`Z`) is written for
            // a host, where it keeps one environment's files from another
            // container. In a VM the keeper is another container over the same
            // files by design, and a private label locked it out: every `git`
            // it ran in the checkout failed with EACCES the moment the
            // project's container came up (2026-09-21). So the label is shared
            // there, as `workspace_bind_flags` already makes the IDE's own.
            let in_vm = !self.checkout().is_local();
            let repo_mount = |mount: &str| -> String {
                let expanded = mount.replace("${localWorkspaceFolder}", &local_workspace_folder);
                if in_vm {
                    share_label_in_vm(&expanded)
                } else {
                    expanded
                }
            };
            match &config.workspace_mount {
                Some(mount) => {
                    args.push("--mount".into());
                    args.push(self.namespaced_mount(&repo_mount(mount)));
                }
                None => {
                    args.push("-v".into());
                    args.push(format!(
                        "{local_workspace_folder}:{workdir}:{}",
                        workspace_bind_flags(!self.checkout().is_local())
                    ));
                }
            }
            for mount in &config.mounts {
                if let Some(m) = mount.as_str() {
                    args.push("--mount".into());
                    args.push(self.namespaced_mount(&repo_mount(m)));
                }
            }

            args.extend(self.ide_mounts(&config));
            for (k, v) in &config.container_env {
                args.push("-e".into());
                args.push(format!("{k}={v}"));
            }
            // forwardPorts: published on localhost only — services in the
            // container become reachable from the host without exposing them
            // to the network.
            // A tunnel an earlier IDE left holds the ports it forwarded on this
            // machine; gone first, or this container's land one above them.
            if !self.checkout().is_local() {
                let keys = crate::keys::Keys::for_workspace(&self.env.workspace_root);
                if keys.reap_orphan_tunnels() > 0 {
                    // A moment for the kernel to let the ports go.
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
            let taken = self.ports_taken_elsewhere().await;
            let published = self.publish_ports(&config, &taken);
            for (port, host) in &published {
                args.push("-p".into());
                args.push(format!("127.0.0.1:{host}:{port}"));
            }
            if !published.is_empty() {
                args.push("--label".into());
                args.push(format!("{LABEL_PORTS}={}", ports_label(&published)));
            }
            // The user namespace, when the config does not choose one. Rootless
            // podman maps the host user to container ROOT by default, so a
            // bind-mounted checkout shows as root's inside, and an image whose
            // user is not root — this one's `agent`, uid 1000 — cannot write a
            // byte of it: the agent reported ".devcontainer is mounted
            // read-only" of a read-write mount (David, 2026-09-16: "Shouldn't
            // this be writable?"). `keep-id` with that user's uid maps the host
            // user onto it instead, which is what the baseline's own template
            // has always passed. The uid is the image's word, asked of the
            // image; a root user needs no mapping, and a config with its own
            // `--userns` is left alone.
            if let Some(flag) = self.userns_flag_for(&config, &image).await {
                self.log(format!(
                    "{flag}: mapping your uid onto the container's user, so the checkout is \
                     writable inside"
                ));
                args.push(flag);
            }
            // The list `security` validated, entry for entry.
            args.extend(crate::security::run_args_to_pass(&config));
            let nesting = crate::security::privileged_run_args(&config);
            if !nesting.is_empty() {
                self.log(format!(
                    "privileged: not passed as asked; granted as what running podman inside the \
                     container needs ({})",
                    nesting.join(" ")
                ));
                args.extend(nesting);
            }
            // The grant's memory, enforced: what the pool placed this
            // environment by is what its container may use. Swap equal to
            // memory, so the ceiling is a ceiling; the guest delegates the cpu
            // and memory controllers to rootless podman (verified on the guest,
            // 2026-09-21). After the config's own runArgs, because podman takes
            // the last `--memory` it is given: before them, a config's
            // `--memory=64g` raised its own ceiling past what it was placed by,
            // on a VM its neighbours share. The CPUs follow the memory
            // (`Grant::cpu_ceiling`): a build sizes its jobs from the CPUs it
            // sees, and its jobs are what take the memory.
            let grant = self.grant_for(&config, authority);
            args.push("--cpus".into());
            args.push(grant.cpu_ceiling().to_string());
            args.push("--memory".into());
            args.push(format!("{}m", grant.memory_mib));
            args.push("--memory-swap".into());
            args.push(format!("{}m", grant.memory_mib));
            args.extend(priority_args(self.env.id.is_primary(), grant));
            *self.applied_grant.lock().unwrap() = Some(grant);
            let sleeps = config.override_command != Some(false);
            if sleeps {
                args.push(KEEP_UP_INIT.into());
            }
            args.push(image);
            if sleeps {
                args.push("sleep".into());
                args.push("infinity".into());
            }
            // The bind sources the config reads from the workspace, made
            // before the run: podman refuses a missing one ("statfs …: no
            // such file or directory"), and a project that binds its vendor
            // folder has none until its first install (2026-09-16).
            if authority == ConfigAuthority::Project {
                for source in crate::security::bind_sources(&config, self.checkout().path()) {
                    if self.exists_in_checkout(&source) {
                        continue;
                    }
                    match self.make_dir_in_checkout(&source) {
                        Ok(()) => self.log(format!(
                            "created {} for the config's bind mount",
                            source.display()
                        )),
                        Err(e) => self.log(format!(
                            "could not create {} for the config's bind mount: {e}",
                            source.display()
                        )),
                    }
                }
            }
            let container_id = self.run_captured(args).await.inspect_err(|e| {
                // A run that fails is the config's fault as much as a build
                // that does: remembered, so the baseline follows.
                if authority == ConfigAuthority::Project {
                    self.remember_build_failure(&config, e);
                }
                self.set_state(SupervisorState::Failed {
                    message: e.to_string(),
                })
            })?;
            container_id
        };
        self.log(format!("container started: {container_id}"));

        // The working folder before anything runs in it: every exec, every
        // terminal, and every lifecycle command starts there, and one the
        // container does not have fails each of them with crun's "chdir …:
        // No such file or directory", which podman reports as exit 127, a
        // command not found (bandit, 2026-12-09: a Compose mount of
        // `/workspaces/${localWorkspaceFolderBasename}`, blank in Compose,
        // under a workspaceFolder that was not). A config's fault, said
        // once with both paths, and the baseline follows, as for a build.
        if let Some(why) = self.workdir_missing(&config, &name, &workdir).await {
            let e = anyhow::anyhow!(why);
            if authority == ConfigAuthority::Project {
                self.remember_build_failure(&config, &e);
            }
            self.log(e.to_string());
            self.set_state(SupervisorState::Failed {
                message: e.to_string(),
            });
            let _ = self
                .run_captured(vec![
                    "rm".into(),
                    "-f".into(),
                    "-t".into(),
                    "2".into(),
                    name.clone(),
                ])
                .await;
            self.remove_services().await;
            return Err(e);
        }

        // Git identity: the project's own, settled BEFORE the lifecycle
        // hooks (which may themselves commit) — never the host's.
        self.settle_git_identity(&name, config.effective_user())
            .await;
        // Before the hooks too: they are what writes a new volume first.
        self.settle_new_volumes(&config, &name).await;

        // Lifecycle hooks, in spec order.
        for hook in [
            &config.on_create_command,
            &config.post_create_command,
            &config.post_start_command,
        ]
        .into_iter()
        .flatten()
        {
            for argv in lifecycle_commands(hook) {
                let mut exec_args: Vec<String> =
                    vec!["exec".into(), "--workdir".into(), workdir.clone()];
                if let Some(user) = config.effective_user() {
                    exec_args.push("--user".into());
                    exec_args.push(user.to_string());
                }
                exec_args.push(name.clone());
                exec_args.extend(argv);
                let shown = argv_for_log(&exec_args);
                if let Err(e) = self.run_logged(exec_args).await {
                    // The command is the project's; the container it ran in
                    // is up and real. Keep it, say so, and stop running the
                    // commands after it — they assumed this one.
                    let reason = format!("{shown}: {e}");
                    self.log(format!(
                        "lifecycle command failed: {reason} — the container stays up; fix the \
                         command or the image, then Rebuild"
                    ));
                    *self.hook_failure.lock().unwrap() = Some(reason.clone());
                    // In the runtime log too: the container is up, and a
                    // reader of what it writes should see what did not
                    // run in it (David, 2026-09-16: "shouldn't that be in
                    // my env runtime log?"). The command's own output is
                    // in the build log, where lifecycle output goes.
                    self.events.publish(Event::ContainerOutput {
                        env: self.env.id.clone(),
                        line: format!(
                            "[taste-ide] lifecycle command failed: {} — its output is in the \
                             Environment Build log",
                            first_line(&reason)
                        ),
                    });
                    // With the repair one button away (the window routes
                    // the action to the same Prompt Agent path the banner
                    // uses), and up long enough to reach it.
                    self.events.publish(Event::ToastAction {
                        message: format!(
                            "{}: a lifecycle command failed — {} (full log under Logs → \
                             Environment Build)",
                            self.env.id,
                            first_line(&reason)
                        ),
                        label: "Prompt Agent".into(),
                        action: format!("prompt-repair:{}", self.env.id),
                        timeout_seconds: taste_core::event::ACTION_TOAST_SECS,
                    });
                    break;
                }
            }
            if self.hook_failure.lock().unwrap().is_some() {
                break;
            }
        }

        if authority == ConfigAuthority::Project {
            self.probe_capabilities(&config, &name, &workdir).await;
        }

        // Success: record the hash, clear drift, re-point execution.
        *self.running_hash.lock().unwrap() = Some(hash);
        *self.authority.lock().unwrap() = authority;
        self.set_pending(false);
        self.exec.set_container_as(
            name,
            workdir,
            authority,
            config.effective_user().map(str::to_string),
        );
        // Answered before anyone can ask. A chat reacting to the Running
        // event decides its topology from this, and `Unknown` would cost it
        // a spawn outside followed by a respawn inside. Said first, since
        // the step's detail is the log's last line, and a wait here was
        // read as the Taskfile check before it (2026-10-24).
        self.log("asking the container for the agent's node and the IDE's Task");
        self.probe_container().await;
        self.set_state(SupervisorState::Running {
            container_id,
            change: None,
        });
        // Moved, after a build beside: the agent is told where it is now.
        if beside {
            self.beside_landed(from_baseline);
        }
        Ok(())
    }

    /// The image a start runs, built or pulled, with nothing running
    /// touched ([`Self::reload_locked_with`]). A failure is remembered
    /// against a project config, and said as the environment's state
    /// unless it was `beside` a container that runs on.
    async fn prepare_image(
        &self,
        config: &DevcontainerConfig,
        authority: ConfigAuthority,
        name: &str,
        building_since: std::time::Instant,
        beside: bool,
    ) -> Result<String> {
        let image = if let Some(dockerfile) = config.dockerfile_path() {
            let tag = self.image_tag(config)?;
            // Build from a STAGED copy, never from the live directory.
            // Validation alone cannot hold here: the config scope is the
            // one thing an agent may write in either mode, so a directory
            // checked at parse can be a symlink by the time podman reads
            // it. Staging closes that window by construction — walk it
            // once, refuse symlinks on the way, build from bytes already
            // ours.
            self.log(format!(
                "copying the build files from {}",
                config.build_context().display()
            ));
            let staged = {
                let _mirror = self.config_mirror.lock().unwrap();
                stage_build_context(&config.build_context(), name)
            }?;
            let staged_dockerfile = dockerfile
                .file_name()
                .map(|f| staged.join(f))
                .unwrap_or_else(|| staged.join("Containerfile"));
            // The argument list is `crate::image::build_args`, shared with
            // the keeper's build of the baseline in a VM: the decisions in
            // it — what a build is denied, the memory ceiling, the label —
            // live in one place and this is not it.
            let mut args = crate::image::build_args(
                config,
                &tag,
                &staged_dockerfile,
                &staged,
                &self.workspace_key(),
            );
            let reuse = self.reuse_image.swap(false, Ordering::SeqCst)
                && self
                    .run_captured(vec!["image".into(), "exists".into(), tag.clone()])
                    .await
                    .is_ok();
            if reuse {
                self.log(format!(
                    "starting on {tag} as it stands: another environment rebuilt it with \
                     updated packages today"
                ));
                args.clear();
            } else if self.fresh_build.swap(false, Ordering::SeqCst) {
                self.log("building from nothing: the base image pulled, no layer cached, so every package is current".to_string());
                args.splice(1..1, ["--no-cache".to_string(), "--pull=newer".to_string()]);
            }
            let built = if args.is_empty() {
                Ok(())
            } else {
                let built = self.run_logged(args).await;
                // A build that ran, kept as this image's last time, the
                // staging with it, as the page's step counts them.
                if built.is_ok() {
                    crate::timings::record_build(
                        &self.env.workspace_root,
                        &tag,
                        building_since.elapsed(),
                    );
                }
                built
            };
            built.inspect_err(|e| {
                if authority == ConfigAuthority::Project {
                    self.remember_build_failure(config, e);
                }
                if !beside {
                    self.say_build_failed(e);
                }
            })?;
            tag
        } else {
            let image = config.image.clone().unwrap();
            self.run_logged(vec!["pull".into(), image.clone()])
                .await
                .inspect_err(|e| {
                    if authority == ConfigAuthority::Project {
                        self.remember_build_failure(config, e);
                    }
                    if !beside {
                        self.say_build_failed(e);
                    }
                })?;
            image
        };
        Ok(image)
    }

    /// Ask the started container for what the project will need of it,
    /// and remember each gap with its remedy (`capability_gaps`).
    ///
    /// These are the dead ends an agent writing a devcontainer met only by
    /// failing, each a fact about one distribution or one image build
    /// rather than about the project (2026-09-23): Task packaged under
    /// another name, nested podman's `newuidmap` stripped of its file
    /// capabilities by the image build, the user's subordinate IDs outside
    /// the container's range, fuse-overlayfs missing. The container is up
    /// either way, so a gap is reported, never fatal; what it buys is that
    /// the agent reads the remedy in its next prompt, rather than finding
    /// the cause by bisecting its own Containerfile. As the container's
    /// user, in its workdir, since that is who runs the project's work.
    async fn probe_capabilities(&self, config: &DevcontainerConfig, name: &str, workdir: &str) {
        let mut gaps = Vec::new();
        let exec = |script: &str| {
            let mut args: Vec<String> =
                vec!["exec".into(), "--workdir".into(), workdir.to_string()];
            if let Some(user) = config.effective_user() {
                args.push("--user".into());
                args.push(user.to_string());
            }
            args.extend([
                name.to_string(),
                "sh".into(),
                "-c".into(),
                script.to_string(),
            ]);
            args
        };
        let has_taskfile = taste_core::conventions::TASKFILE_NAMES
            .iter()
            .any(|file| self.exists_in_checkout(&self.checkout().path().join(file)));
        if has_taskfile {
            let found = self
                .podman(&exec(&format!(
                    "{}; [ -n \"$t\" ]",
                    taste_core::tasks::locate_task()
                )))
                .output()
                .await
                .is_ok_and(|out| out.status.success());
            self.log(format!(
                "check: task (the project has a Taskfile) — {}",
                if found { "ok" } else { "missing" }
            ));
            if !found {
                gaps.push(
                    "task (taskfile.dev) is not in the image, as task or as Fedora's go-task, \
                     and the IDE's own Task is not deployed in the VM; install it in the \
                     Containerfile (Fedora: dnf install go-task)"
                        .to_string(),
                );
            }
        }
        if crate::security::asks_for_nesting(config) {
            let gap = match self.podman(&exec(NESTING_PROBE)).output().await {
                Ok(out) if out.status.success() => None,
                Ok(out) => Some(nesting_gap(&String::from_utf8_lossy(&out.stdout))),
                Err(e) => Some(format!("nested podman could not be checked: {e}")),
            };
            self.log(format!(
                "check: nested podman (the config is privileged) — {}",
                gap.as_deref().unwrap_or("ok")
            ));
            gaps.extend(gap);
        }
        *self.capability_gaps.lock().unwrap() = gaps;
    }

    /// Why `workdir` is not a folder in the container `name`, when it is
    /// not: where the checkout is mounted instead, and, for a Compose
    /// config, why the two parted. `None` when it is there, or when the
    /// container cannot say: only `test`'s own no (exit 1) counts, and an
    /// image without `test` is not this check's to judge.
    async fn workdir_missing(
        &self,
        config: &DevcontainerConfig,
        name: &str,
        workdir: &str,
    ) -> Option<String> {
        let asked: Vec<String> = ["exec", name, "test", "-d", workdir]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let out = self.podman(&asked).output().await.ok()?;
        if out.status.code() != Some(1) {
            return None;
        }
        let mounts = self
            .run_captured(vec![
                "inspect".into(),
                "--format".into(),
                "{{range .Mounts}}{{.Source}}\t{{.Destination}}\n{{end}}".into(),
                name.to_string(),
            ])
            .await
            .unwrap_or_default();
        let checkout = self.checkout().path().to_path_buf();
        let mounted = mounts
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .find(|(source, _)| Path::new(source) == checkout)
            .map(|(_, target)| target.to_string());
        Some(workdir_missing_reason(
            workdir,
            mounted.as_deref(),
            config.is_compose(),
        ))
    }

    /// `folder` with the spec's workspace variables in it said:
    /// `${localWorkspaceFolderBasename}` is the name of the folder the user
    /// opened, and `${localWorkspaceFolder}` this environment's checkout,
    /// as a mount's is (`repo_mount`).
    fn expand_workspace_vars(&self, folder: &str) -> String {
        let basename = self
            .env
            .workspace_root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        folder
            .replace("${localWorkspaceFolderBasename}", &basename)
            .replace(
                "${localWorkspaceFolder}",
                &self.checkout().path().display().to_string(),
            )
    }

    /// The services of this environment that are not its container — a
    /// Compose config's others — removed, by their label. Every start does
    /// it before its own, so a config that stopped being Compose leaves
    /// none behind; `stop` and `nuke` do too. Their network goes with the
    /// project's `down`. How many there were.
    async fn remove_services(&self) -> usize {
        let ids = self
            .run_captured(vec![
                "ps".into(),
                "-aq".into(),
                "--filter".into(),
                format!("label={LABEL_WORKSPACE}={}", self.workspace_key()),
                "--filter".into(),
                format!("label={}={}", crate::compose::LABEL_SERVICE_OF, self.env.id),
            ])
            .await
            .unwrap_or_default();
        let ids: Vec<String> = ids.split_whitespace().map(str::to_string).collect();
        if ids.is_empty() {
            return 0;
        }
        self.log(format!(
            "removing {} service container{} an earlier start left",
            ids.len(),
            if ids.len() == 1 { "" } else { "s" }
        ));
        let mut args: Vec<String> = vec!["rm".into(), "-f".into(), "-t".into(), "2".into()];
        args.extend(ids.iter().cloned());
        let _ = self.run_captured(args).await;
        // The project's network, and anything else Compose made for it.
        let _ = self
            .compose(vec!["down".into(), "--remove-orphans".into()], None, false)
            .await;
        ids.len()
    }

    /// Run the pinned Compose (`crate::compose::VERSION`) in this
    /// environment's VM, against the VM's podman, as project
    /// [`Self::container_name`]: `tail` after `docker compose -p <project>`,
    /// `stdin` piped to it when given. When `logged`, everything it prints
    /// goes to the build log as it comes — a build's own output, each
    /// step's and the failing command's, is on stdout, and only Compose's
    /// summary of it on stderr — and a failure says both its last lines.
    /// Otherwise what it prints on stdout comes back, for reading.
    async fn compose(
        &self,
        tail: Vec<String>,
        stdin: Option<Vec<u8>>,
        logged: bool,
    ) -> Result<String> {
        let Some(vm) = self.substrate().vm_details().cloned() else {
            bail!("a Compose environment runs in a VM, and this one has none");
        };
        let binary = crate::agentnode::guest_dir()
            .join(format!("compose-v{}", crate::compose::VERSION))
            .join("docker-compose");
        let mut words: Vec<String> = vec![
            "env".into(),
            format!(
                "DOCKER_HOST=unix://{}",
                crate::provision::GUEST_PODMAN_SOCKET
            ),
            // The classic builder, which is the one podman serves; said, so
            // Compose does not warn at every build that it fell back to it.
            "DOCKER_BUILDKIT=0".into(),
            binary.display().to_string(),
        ];
        let shown = words.len();
        words.extend(["-p".to_string(), self.container_name()]);
        words.extend(tail);
        if logged {
            self.log(format!("$ docker compose {}", words[shown..].join(" ")));
        }
        // ssh hands the guest's shell one line: every word quoted, since
        // service names and paths are the repository's.
        let line = words
            .iter()
            .map(|w| crate::compose::shell_word(w))
            .collect::<Vec<_>>()
            .join(" ");
        let keys = crate::keys::Keys::for_workspace(&self.env.workspace_root);
        let (program, args) = keys.ssh_argv(vm.ssh, [line]);
        let mut child = tokio::process::Command::new(program)
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("running ssh to reach Compose in the VM")?;
        if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
            use tokio::io::AsyncWriteExt;
            pipe.write_all(&bytes).await?;
            drop(pipe);
        }
        let stdout = child.stdout.take().context("ssh took no stdout")?;
        let stderr = child.stderr.take().context("ssh took no stderr")?;
        // Cut at a lone `\r` too: a RUN's progress bar comes as redraws
        // of its line (`taste_core::redraw`).
        let mut out_lines = crate::redraw_lines::Lines::new(stdout);
        let mut err_lines = crate::redraw_lines::Lines::new(stderr);
        let mut out = String::new();
        let (mut last_out, mut last_err) = (String::new(), String::new());
        let (mut out_done, mut err_done) = (false, false);
        while !(out_done && err_done) {
            tokio::select! {
                line = out_lines.next_line(), if !out_done => match line? {
                    Some(line) => {
                        if !line.trim().is_empty() {
                            last_out = line.trim().to_string();
                        }
                        if logged {
                            self.log(line);
                        } else {
                            // What a caller parses: each line once, as it
                            // ends, never a bar's passing states.
                            let read = taste_core::redraw::read(&line);
                            if !read.open {
                                out.push_str(read.text);
                                out.push('\n');
                            }
                        }
                    }
                    None => out_done = true,
                },
                line = err_lines.next_line(), if !err_done => match line? {
                    Some(line) => {
                        if !line.trim().is_empty() {
                            last_err = line.trim().to_string();
                        }
                        if logged {
                            self.log(line);
                        }
                    }
                    None => err_done = true,
                },
            }
        }
        let status = child.wait().await?;
        if !status.success() {
            bail!(
                "docker compose failed: {}",
                failure_words(&last_err, &last_out, logged)
            );
        }
        Ok(out)
    }

    /// Bring this environment up from its Compose config: Compose's own
    /// reading of the files, the IDE's model made from it
    /// (`crate::compose::plan`), its images pulled and built, the dev
    /// service's user asked of its image for the user mapping, and the
    /// project up. The dev service's container is the environment's, by
    /// its name, so what follows a start is the same as a single
    /// container's. Its id back.
    async fn start_compose(
        &self,
        config: &DevcontainerConfig,
        authority: ConfigAuthority,
        hash: &str,
        name: &str,
    ) -> Result<String> {
        let failed = |e: anyhow::Error| -> anyhow::Error {
            self.remember_build_failure(config, &e);
            self.say_build_failed(&e);
            e
        };
        let checkout = self.checkout().path().to_path_buf();
        // The files where they are in the VM: the config was read from the
        // mirror, whose root is the checkout's.
        let mut tail: Vec<String> = Vec::new();
        for file in config.compose_files() {
            let relative = file.strip_prefix(&config.root).unwrap_or(&file);
            tail.push("-f".into());
            tail.push(checkout.join(relative).display().to_string());
        }
        let mut reading = tail.clone();
        reading.extend(["config".into(), "--format".into(), "json".into()]);
        let model = self
            .compose(reading, None, false)
            .await
            .context("Compose could not read the files")
            .map_err(failed)?;
        let model: serde_json::Value = serde_json::from_str(&model)
            .context("Compose's reading of the files is not JSON")
            .map_err(failed)?;

        if !self.checkout().is_local() {
            let keys = crate::keys::Keys::for_workspace(&self.env.workspace_root);
            if keys.reap_orphan_tunnels() > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
        let taken = self.ports_taken_elsewhere().await;
        let published = self.publish_ports(config, &taken);
        let named: std::collections::HashMap<u16, Option<String>> = config
            .ports()
            .into_iter()
            .map(|spec| (spec.port, spec.service))
            .collect();
        let ports: Vec<crate::compose::Forward> = published
            .iter()
            .map(|(port, host)| crate::compose::Forward {
                service: named.get(port).cloned().flatten(),
                target: *port,
                published: *host,
            })
            .collect();
        let grant = self.grant_for(config, authority);
        *self.applied_grant.lock().unwrap() = Some(grant);
        let mut dev_labels = std::collections::BTreeMap::from([
            (LABEL_CONFIG_HASH.to_string(), hash.to_string()),
            (LABEL_AUTHORITY.to_string(), authority.label().to_string()),
            (LABEL_WORKSPACE.to_string(), self.workspace_key()),
            (LABEL_ENV.to_string(), self.env.id.to_string()),
        ]);
        if !published.is_empty() {
            dev_labels.insert(LABEL_PORTS.to_string(), ports_label(&published));
        }
        let service_labels = std::collections::BTreeMap::from([
            (LABEL_WORKSPACE.to_string(), self.workspace_key()),
            (
                crate::compose::LABEL_SERVICE_OF.to_string(),
                self.env.id.to_string(),
            ),
        ]);
        let ide = self.ide_mounts(config);
        let files = self.files();
        let path_check = |path: &Path| {
            crate::security::bind_stays_inside(&files, &checkout, path).map_err(|e| e.to_string())
        };
        let volume_name = |declared: &str| self.namespaced_volume(declared);
        let image_prefix = environment::env_image_tag(&build_hash(config)?);
        let primary = self.env.id.is_primary();
        let service = config.service.clone().unwrap_or_default();
        let plan_with = |userns: Option<String>| {
            crate::compose::plan(
                &model,
                &crate::compose::Context {
                    project: name,
                    service: &service,
                    run_services: &config.run_services,
                    checkout: &checkout,
                    folder: &self.env.workspace_root,
                    container_name: name,
                    image_prefix: &image_prefix,
                    dev_labels: dev_labels.clone(),
                    service_labels: service_labels.clone(),
                    ide_mounts: &ide,
                    userns,
                    ports: &ports,
                    memory_mib: grant.memory_mib,
                    cpus: grant.cpu_ceiling(),
                    cpu_shares: if primary { 1024 } else { 256 },
                    memory_reservation_mib: primary.then_some(grant.memory_mib),
                    // Stated for the primary too, at the score its
                    // processes would inherit anyway: Compose sends every
                    // service a score, 0 when the file names none, and
                    // crun writes the container's score into each exec —
                    // which, under the VM's floor of 100
                    // (`taste_core::oom`), the kernel refuses, so no
                    // `podman exec` into a Compose primary ran at all
                    // (hetchy, 2026-12-06: "crun: write to
                    // `/proc/self/oom_score_adj`: Permission denied"). A
                    // `podman run` primary states none and inherits.
                    oom_score_adj: Some(if primary {
                        taste_core::oom::WORKLOAD_SCORE
                    } else {
                        500
                    }),
                    override_command: config.override_command == Some(true),
                    volume_name: &volume_name,
                    path_check: &path_check,
                },
            )
            .map_err(|refusal| anyhow::anyhow!("the Compose files were refused: {refusal}"))
        };
        let first = plan_with(None).map_err(failed)?;
        for note in &first.notes {
            self.log(note.clone());
        }
        let ide_volumes = crate::compose::ide_volumes(&ide);
        let model_bytes = |plan: &crate::compose::Plan| -> Result<Vec<u8>> {
            let mut plan = plan.clone();
            crate::compose::declare_ide_volumes(&mut plan, &ide_volumes);
            Ok(serde_json::to_vec(&plan.model)?)
        };
        // The agent's home, which the model names as external: made here,
        // as `podman run` would have made it.
        for volume in &ide_volumes {
            let _ = self
                .run_captured(vec![
                    "volume".into(),
                    "create".into(),
                    "--ignore".into(),
                    volume.clone(),
                ])
                .await;
        }

        // Images first, so the dev service's can be asked who it runs as.
        let fresh = self.fresh_build.swap(false, Ordering::SeqCst);
        let mut pull: Vec<String> = vec!["-f".into(), "-".into(), "pull".into()];
        pull.extend(["--ignore-buildable".into(), "--policy".into()]);
        pull.push(if fresh { "always" } else { "missing" }.into());
        self.compose(pull, Some(model_bytes(&first)?), true)
            .await
            .map_err(failed)?;
        let mut build: Vec<String> = vec!["-f".into(), "-".into(), "build".into()];
        if fresh {
            self.log("building from nothing: base images pulled, no layer cached".to_string());
            build.extend(["--no-cache".into(), "--pull".into()]);
        }
        self.compose(build, Some(model_bytes(&first)?), true)
            .await
            .map_err(failed)?;
        let dev_image = first.model["services"][service.as_str()]["image"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let userns = match self.userns_flag_for(config, &dev_image).await {
            Some(flag) => {
                self.log(format!(
                    "{flag}: mapping your uid onto the container's user, so the checkout is \
                     writable inside"
                ));
                flag.strip_prefix("--userns=").map(str::to_string)
            }
            None => None,
        };
        let plan = plan_with(userns).map_err(failed)?;

        let services = plan.model["services"].as_object().map_or(1, |m| m.len());
        self.containers
            .store(services.max(1) as u64, Ordering::SeqCst);
        self.set_state(SupervisorState::Starting);
        let mut up: Vec<String> = vec![
            "-f".into(),
            "-".into(),
            "up".into(),
            "-d".into(),
            "--remove-orphans".into(),
            "--no-build".into(),
        ];
        up.extend(plan.services.iter().cloned());
        self.compose(up, Some(model_bytes(&plan)?), true)
            .await
            .inspect_err(|e| {
                self.remember_build_failure(config, e);
                self.set_state(SupervisorState::Failed {
                    message: e.to_string(),
                })
            })?;
        self.run_captured(vec![
            "inspect".into(),
            "--format".into(),
            "{{.Id}}".into(),
            name.to_string(),
        ])
        .await
        .map(|id| id.trim().to_string())
    }

    /// The `--userns` flag the run wants, if the config chose none and the
    /// container's user is not root: `keep-id` onto that user's uid and
    /// gid, read off the image (`id -u; id -g` as the user the container
    /// runs as — `remoteUser`/`containerUser` when the config names one,
    /// the image's default otherwise). `None` when the config has its own
    /// `--userns`, when the user is root, or when the image will not say.
    async fn userns_flag_for(&self, config: &DevcontainerConfig, image: &str) -> Option<String> {
        if config
            .run_args
            .iter()
            .any(|arg| arg.starts_with("--userns"))
        {
            return None;
        }
        let mut probe: Vec<String> = vec!["run".into(), "--rm".into()];
        if let Some(user) = config.effective_user() {
            probe.push("--user".into());
            probe.push(user.to_string());
        }
        probe.extend([
            "--entrypoint".into(),
            "sh".into(),
            image.to_string(),
            "-c".into(),
            "id -u; id -g".into(),
        ]);
        let out = match self.run_captured(probe).await {
            Ok(out) => out,
            Err(e) => {
                self.log(format!(
                    "could not ask the image which user it runs as ({e}); the host user maps \
                     to root inside"
                ));
                return None;
            }
        };
        let mut ids = out
            .lines()
            .map(str::trim)
            .filter_map(|l| l.parse::<u32>().ok());
        let (uid, gid) = (ids.next()?, ids.next()?);
        keep_id_flag(&config.run_args, uid, gid)
    }

    /// A named volume the config declares is made by podman, owned by the
    /// container's root, when the image has nothing at its target — and
    /// the container's user, who runs the hooks, the tasks, and the
    /// agent's shell, then cannot write it: a database pointed at it fails
    /// on its first start. So a target that is still empty and still
    /// root's is given to that user, before the hooks that would write it
    /// first. Nothing else is: a volume with anything in it is as the
    /// project left it (a Postgres data directory is the postgres user's on
    /// purpose), nothing inside one is touched, and a container whose user
    /// is root needs nothing. An empty volume has no owner to keep: podman
    /// gives it to root again on every mount, which is why this runs on
    /// every start. Never fatal.
    async fn settle_new_volumes(&self, config: &DevcontainerConfig, name: &str) {
        let targets = config.named_volume_targets();
        if targets.is_empty() {
            return;
        }
        let mut ask: Vec<String> = vec!["exec".into()];
        if let Some(user) = config.effective_user() {
            ask.push("--user".into());
            ask.push(user.to_string());
        }
        ask.extend([name.into(), "sh".into(), "-c".into(), "id -u; id -g".into()]);
        let Ok(owner) = self.run_captured(ask).await else {
            return;
        };
        let owner: Vec<&str> = owner.split_whitespace().collect();
        let [uid, gid] = owner[..] else {
            return;
        };
        if uid == "0" {
            return;
        }
        let mut settle: Vec<String> = [
            "exec",
            "--user",
            "root",
            name,
            "sh",
            "-c",
            NEW_VOLUME_OWNER,
            "sh",
            uid,
            gid,
        ]
        .map(String::from)
        .to_vec();
        settle.extend(targets);
        match self.run_captured(settle).await {
            Ok(given) => {
                for target in given.lines().filter(|line| !line.is_empty()) {
                    self.log(format!(
                        "the new volume at {target} is the container user's ({uid}:{gid})"
                    ));
                }
            }
            Err(e) => self.log(format!("the new volumes' owner could not be settled: {e}")),
        }
    }

    /// What the container's commands write is theirs to write again: the
    /// agent's home, the channel's directory, and the checkout, given to
    /// the user they run as ([`Self::container_user`], `uid`:`gid`) where
    /// someone else holds them. Until 2026-10-28 an image whose last
    /// `USER` was root ran every command as container root whatever its
    /// `remoteUser` said, and under `keep-id` that is a subordinate uid in
    /// the VM: the checkout's `.git` held objects the IDE's own push into
    /// it could not add to, an agent environment's `target/` and
    /// `Cargo.lock` were root's, and so was its agent's home — every
    /// conversation in it — which the agent, run as the config's user now,
    /// would no longer have been able to write. So what root left is taken
    /// back here, on every start, before the channel binds and the agent
    /// moves in. The home is the IDE's own volume and goes whole; the
    /// checkout is the user's, and only what root owns in it goes, never
    /// what is mounted inside it. Never fatal.
    async fn settle_ownership(&self, name: &str, uid: u32, gid: u32) {
        let settle: Vec<String> = vec![
            "exec".into(),
            "--user".into(),
            "root".into(),
            name.into(),
            "sh".into(),
            "-c".into(),
            OWNERSHIP.into(),
            "sh".into(),
            uid.to_string(),
            gid.to_string(),
            taste_core::policy::AGENT_HOME_IN_DEVCONTAINER.into(),
            environment::container_channel_dir(&self.env.id)
                .display()
                .to_string(),
            self.checkout().path().display().to_string(),
        ];
        match self.run_captured(settle).await {
            Ok(said) => {
                for line in said.lines().map(str::trim) {
                    match line {
                        "home" => self.log(format!(
                            "the agent's home was given to the container's user ({uid}:{gid})"
                        )),
                        "" | "0" => {}
                        count => self.log(format!(
                            "{count} file(s) container root left in the checkout were given \
                             to the container's user ({uid}:{gid})"
                        )),
                    }
                }
            }
            Err(e) => self.log(format!(
                "the container user's files could not be settled: {e}"
            )),
        }
    }

    /// The container's git identity is the project's and nobody else's.
    /// Earlier versions copied the host's `user.name`/`user.email` into
    /// every container's global config, and placement copied it into the
    /// primary's checkout, so a project that names no author committed as
    /// the user — the user's machine state carried into a project, which
    /// nothing may do (CLAUDE.md → "Credentials are the project's"). What
    /// those copies left is taken back out here, on every start, wherever
    /// it is exactly the host's pair: the container user's global config,
    /// the agent home's, and the checkout's own. Then the project's author
    /// is carried in, and a project that names none commits as nobody,
    /// with git's "Author identity unknown" saying so. Never fatal: a
    /// container without git installed must still start.
    ///
    /// A project whose author IS the host's pair — the file tree's banner
    /// copied it in, on the user's say-so (`author_bar.rs`) — has it in the
    /// checkout's own config because it belongs there, so that config is
    /// left alone rather than emptied and filled again, which logged a
    /// removal that was not one and left the checkout without an author
    /// for the moment between.
    async fn settle_git_identity(&self, name: &str, user: Option<&str>) {
        *self.git_exec.lock().unwrap() = Some((name.to_string(), user.map(str::to_string)));
        if let Some(host) = taste_git::host_identity() {
            let root = self.workspace_root().to_path_buf();
            let chosen = tokio::task::spawn_blocking(move || project_author(&root))
                .await
                .ok()
                .flatten()
                .is_some_and(|author| author == host);
            let checkout = self.checkout().path().display().to_string();
            let agent_home = Some(taste_core::policy::AGENT_HOME_IN_DEVCONTAINER);
            // Where, the checkout (`git -C`) when it is the checkout's own
            // config, the scope, and the HOME a global config is read under.
            let places = [
                ("the container's global config", None, "--global", None),
                (
                    "the agent home's global config",
                    None,
                    "--global",
                    agent_home,
                ),
                (
                    "the checkout's own config",
                    Some(&checkout),
                    "--local",
                    None,
                ),
            ];
            for (place, dir, scope, home) in places {
                if chosen && scope == "--local" {
                    continue;
                }
                let exec = |tail: &[&str]| {
                    let mut args: Vec<String> = vec!["exec".into()];
                    if let Some(user) = user {
                        args.push("--user".into());
                        args.push(user.to_string());
                    }
                    if let Some(home) = home {
                        args.push("--env".into());
                        args.push(format!("HOME={home}"));
                    }
                    args.push(name.to_string());
                    args.push("git".into());
                    if let Some(dir) = dir {
                        args.extend(["-C".to_string(), dir.clone()]);
                    }
                    args.extend(["config".to_string(), scope.to_string()]);
                    args.extend(tail.iter().map(|s| s.to_string()));
                    args
                };
                let get = |key: &'static str| self.run_captured(exec(&["--get", key]));
                let (got_name, got_email) = (get("user.name").await, get("user.email").await);
                let copied = matches!((&got_name, &got_email), (Ok(n), Ok(e))
                    if n.trim() == host.name && e.trim() == host.email);
                if !copied {
                    continue;
                }
                for key in ["user.name", "user.email"] {
                    if let Err(e) = self.run_captured(exec(&["--unset", key])).await {
                        self.log(format!(
                            "the host's git identity not removed from {place}: {e}"
                        ));
                    }
                }
                self.log(format!(
                    "removed the host's git identity from {place}: an earlier version copied it \
                     there, and a project commits only as its own author"
                ));
            }
        }
        self.carry_repo_identity().await;
    }

    /// The project's author carried into this environment's checkout now,
    /// while its container runs — after the user gave the project one from
    /// the file tree's banner, so a commit there need not wait for a
    /// restart. Nothing when the container is not running.
    pub async fn carry_project_author(&self) {
        let running = self.git_exec.lock().unwrap().is_some();
        if running {
            self.carry_repo_identity().await;
        } else {
            // Carried at the next start; what the situation says is true now.
            let root = self.workspace_root().to_path_buf();
            if let Ok(found) = tokio::task::spawn_blocking(move || project_author(&root)).await {
                *self.authorless.lock().unwrap() = Some(found.is_none());
            }
        }
    }

    /// The project's author ([`project_author`]) written into this
    /// environment's checkout as its own, on every start, the primary's
    /// included. An agent environment's checkout was made by a push into
    /// an empty repository, which carries no config (David, 2026-10-23:
    /// "The repo's configured git author should carry into non-personal
    /// envs"). On every start rather than at the clone, so environments
    /// made before this, and a change to the project's author since, are
    /// carried too. Never fatal.
    async fn carry_repo_identity(&self) {
        let root = self.workspace_root().to_path_buf();
        let Ok(found) = tokio::task::spawn_blocking(move || project_author(&root)).await else {
            return;
        };
        *self.authorless.lock().unwrap() = Some(found.is_none());
        let Some(identity) = found else {
            return;
        };
        // Through the files service, which keeps the checkout in the VM,
        // and not through the container: safe mode's baseline binds the
        // checkout read-only, so `git config` run in it could not lock
        // `.git/config`, and a project in safe mode never got its author
        // ("could not lock config file .git/config: Read-only file
        // system", 2026-11-12). Writing it is the IDE's act, not the
        // agent's, and the read-only mount is about the agent's shell.
        let files = self.files();
        let checkout = self.checkout().path().to_path_buf();
        let wanted = identity.clone();
        let carried =
            tokio::task::spawn_blocking(move || carry_identity(&files, &checkout, &wanted)).await;
        match carried {
            Ok(Ok(true)) => self.log(format!(
                "the project's git author carried into the checkout: {} <{}>",
                identity.name, identity.email
            )),
            Ok(Ok(false)) => {}
            Ok(Err(e)) => self.log(format!("the project's git author not carried ({e})")),
            Err(e) => self.log(format!("the project's git author not carried: {e}")),
        }
    }

    /// Stop and remove the container; execution falls back to the host.
    /// [`Self::stop`], after asking the container to stop on its own
    /// first: `podman stop` with a real grace period, so a systemd image
    /// runs its units' ExecStop and a dev server flushes what it was
    /// writing, where `stop`'s two seconds are for a container whose VM is
    /// staying up. For the VM's own Stop, Rebuild, and Delete (David,
    /// 2026-09-21: "attempt orderly shutdown of envs on a VM prior to
    /// stopping/rebuilding/deleting the VM").
    pub async fn stop_orderly(&self) -> Result<()> {
        if self.inside {
            bail!("cannot stop the container the IDE itself runs in");
        }
        let name = self.container_name();
        self.log(format!(
            "asking {name} to stop (up to 15s) before its VM goes"
        ));
        let _ = self
            .run_captured(vec!["stop".into(), "-t".into(), "15".into(), name])
            .await;
        self.stop().await
    }

    pub async fn stop(&self) -> Result<()> {
        if self.inside {
            bail!("cannot stop the container the IDE itself runs in");
        }
        let _lifecycle = self.lifecycle.lock().await;
        let name = self.container_name();
        self.log(format!("stopping {name}"));
        // Before the teardown, as a reload does: a relocated agent dies
        // during the `rm`, and its chat tells a stop's ordinary death from
        // a crash by this environment no longer having an exec target.
        // Whatever that container could host, it can host nothing now.
        self.exec.set_host();
        self.forget_agent_hosting();
        let _ = self
            .run_captured(vec![
                "rm".into(),
                "-f".into(),
                "-t".into(),
                "2".into(),
                name,
            ])
            .await;
        self.remove_services().await;
        *self.running_hash.lock().unwrap() = None;
        *self.git_exec.lock().unwrap() = None;
        self.set_state(SupervisorState::Stopped);
        self.set_pending(false);
        Ok(())
    }

    /// Nuke: remove the container *and* its image, so the next start is a
    /// from-scratch rebuild. Named volumes are deliberately untouched —
    /// they are caches with their own removal affordance.
    ///
    /// The image is content-addressed, so it is shared with anything on the
    /// machine whose config hashes the same — any environment of this
    /// workspace, and any environment of any OTHER window's workspace, since
    /// N windows are open at once by design. The removal is therefore
    /// best-effort on purpose: `rmi` without `-f` is refused while any
    /// container anywhere still references the image, and that refusal is
    /// the right answer whoever the other container belongs to. Nuking one
    /// environment must not tear the floor out from under another.
    ///
    /// The one case that gets through is an image built but not yet run by
    /// somebody else, and its whole cost is that they rebuild. Nothing is
    /// lost, because there is nothing in an image that its config does not
    /// already determine.
    pub async fn nuke(&self) -> Result<()> {
        if self.inside {
            bail!("cannot nuke the container the IDE itself runs in");
        }
        let _lifecycle = self.lifecycle.lock().await;
        let name = self.container_name();
        self.log(format!("nuking {name}: removing container and image"));
        let _ = self
            .run_captured(vec![
                "rm".into(),
                "-f".into(),
                "-t".into(),
                "2".into(),
                name,
            ])
            .await;
        self.remove_services().await;
        if let Some(tag) = self.current_image_tag() {
            if let Err(e) = self.run_captured(vec!["rmi".into(), tag.clone()]).await {
                self.log(format!(
                    "image {tag} kept: {e} (something else on this machine \
                     shares it — the tag is the config's content hash)"
                ));
            }
        }
        *self.running_hash.lock().unwrap() = None;
        *self.git_exec.lock().unwrap() = None;
        self.exec.set_host();
        // Whatever that container could host, it can host nothing now.
        self.forget_agent_hosting();
        self.set_state(SupervisorState::Stopped);
        self.set_pending(false);
        Ok(())
    }

    /// Every podman volume this environment owns: the agent home plus the
    /// namespaced form of each volume the config declares.
    pub fn env_volumes(&self) -> Vec<String> {
        let mut volumes = vec![environment::env_home_volume(
            &self.env.workspace_root,
            &self.env.id,
        )];
        if let Ok(Some(config)) = DevcontainerConfig::discover(&self.config_root()) {
            volumes.extend(
                config
                    .named_volumes()
                    .iter()
                    .map(|declared| self.namespaced_volume(declared)),
            );
        }
        volumes
    }

    /// [`Self::env_volumes`], and the volumes podman holds for this
    /// environment's Compose project: each named in the Compose files, so
    /// only Compose's reading of them knows the names, and Compose labels
    /// every volume it makes with its project, which is this
    /// environment's alone ([`Self::container_name`]). Asked of podman
    /// rather than remembered from the last start, so a destroy or a move
    /// after the IDE restarted still finds the database's data (an
    /// earlier version kept them in memory, and left them behind then).
    pub async fn owned_volumes(&self) -> Vec<String> {
        self.owned_volumes_on(&self.substrate()).await
    }

    /// [`Self::owned_volumes`], asked of `substrate`'s podman: the one a
    /// move is carrying them out of.
    pub async fn owned_volumes_on(&self, substrate: &crate::substrate::Substrate) -> Vec<String> {
        let mut volumes = self.env_volumes();
        let listed = crate::reconcile::capture(
            substrate,
            vec![
                "volume".into(),
                "ls".into(),
                "--filter".into(),
                format!(
                    "label={}={}",
                    crate::compose::LABEL_PROJECT,
                    self.container_name()
                ),
                "--format".into(),
                "{{.Name}}".into(),
            ],
        )
        .await
        .unwrap_or_default();
        for name in listed.lines().map(str::trim).filter(|n| !n.is_empty()) {
            if !volumes.iter().any(|v| v == name) {
                volumes.push(name.to_string());
            }
        }
        volumes
    }

    /// Remove one named volume — but only one this ENVIRONMENT owns.
    /// Anything else is refused: the environment view manages this
    /// environment, not podman at large, and certainly not a sibling
    /// environment's cache.
    pub async fn remove_volume(&self, volume: &str) -> Result<()> {
        if !self.owned_volumes().await.iter().any(|v| v == volume) {
            bail!(
                "volume {volume} does not belong to environment {}",
                self.env.id
            );
        }
        self.remove_owned_volume(volume).await
    }

    /// [`Self::remove_volume`] without asking the config again, for a
    /// destroy, which reads [`Self::env_volumes`] once, before the
    /// checkout goes. Asked after, the config was gone or going — the
    /// checkout's `.devcontainer/` removed, and its mirror here following
    /// it — and the config's own volumes were refused as "does not belong
    /// to environment" and left behind (2026-10-28).
    pub(crate) async fn remove_owned_volume(&self, volume: &str) -> Result<()> {
        self.log(format!("removing volume {volume}"));
        self.run_captured(vec![
            "volume".into(),
            "rm".into(),
            "-f".into(),
            volume.into(),
        ])
        .await?;
        Ok(())
    }

    /// This environment's checkout in its VM, removed through the files
    /// service — and, where that is refused, by root in the VM's keeper
    /// container. What a container's root wrote there is a subordinate
    /// uid's in the VM, which the files service, running as the VM's
    /// user, may not delete: an agent environment's `target/`, built as
    /// container root before its commands ran as the config's user, kept
    /// its checkout on "EACCES: permission denied, rmdir" (2026-10-28).
    /// The keeper's root is that same uid, since both containers map the
    /// VM's user with `keep-id`, and it holds every uid of the namespace
    /// besides; the environment's own container cannot do it, being
    /// stopped by now, and often stopped long since. Nothing for a local
    /// checkout.
    pub(crate) async fn remove_remote_checkout(&self) -> Result<()> {
        let Checkout::Remote { path, .. } = self.checkout().clone() else {
            return Ok(());
        };
        let files = self.files();
        let target = path.clone();
        let refused = match tokio::task::spawn_blocking(move || files.remove(&target, true))
            .await
            .context("the removal did not finish")?
        {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => e,
        };
        self.log(format!(
            "the files service could not remove {} ({refused}); removing it as root in the \
             keeper",
            path.display()
        ));
        self.run_captured(vec![
            "exec".into(),
            "--user".into(),
            "root".into(),
            crate::keeper::container_name(&self.env.workspace_root),
            "rm".into(),
            "-rf".into(),
            "--".into(),
            path.display().to_string(),
        ])
        .await
        .with_context(|| format!("{refused}; and as root in the keeper"))?;
        Ok(())
    }

    /// What this environment costs on disk: its checkout plus the volumes
    /// it owns.
    ///
    /// Deliberately measured, never estimated, and deliberately **not**
    /// something the fleet view computes on its own: walking a checkout
    /// (`target/` and all) is filesystem work, so it happens here, on
    /// demand, off the caller's thread, and the fleet view caches what
    /// comes back. Volumes that cannot be measured — no mountpoint, or one
    /// this process cannot read, which is the Flatpak case — are counted as
    /// unmeasured rather than folded in as zero. A footprint that quietly
    /// under-reports is worse than one that says how much it could not see.
    pub async fn disk_usage(&self) -> DiskUsage {
        let mut usage = DiskUsage::default();
        let walk = self.walk(false).await;
        usage.checkout_bytes = walk.apparent_bytes;
        let volumes = self.volume_usage().await;
        usage.volume_bytes = volumes.apparent_bytes;
        usage.volumes_measured = volumes.measured;
        usage.volumes_unmeasured = volumes.unmeasured;
        // This walk saw everything, so it can answer the budget's question
        // under either scope — and a user who pressed Refresh has paid for
        // the artifacts already. Recording it here is what lets the whole
        // footprint be known at all under the clone scope, whose own
        // cadence never descends that far.
        self.record_disk(DiskSample {
            budget_bytes: match taste_core::environment::DISK_BUDGET_SCOPE {
                DiskBudgetScope::ClonesOnly => walk.clone_on_disk_bytes,
                DiskBudgetScope::WholeEnvironments => walk.on_disk_bytes + volumes.on_disk_bytes,
            },
            whole_bytes: Some(walk.on_disk_bytes + volumes.on_disk_bytes),
            unmeasured_volumes: volumes.unmeasured,
            at: std::time::Instant::now(),
        });
        usage
    }

    /// This environment's footprint against the disk budget, measured now
    /// and cached for the gates to read.
    ///
    /// The walk is the scope's: under
    /// [`DiskBudgetScope::ClonesOnly`] it prunes at every ignored directory
    /// and never touches the volumes, which is what makes a background
    /// cadence affordable at all — the clone is hundreds of megabytes and
    /// `target/` is a hundred gigabytes. Under
    /// [`DiskBudgetScope::WholeEnvironments`] it walks everything, volumes
    /// included, and the cost of that is part of what choosing that scope
    /// chooses.
    pub async fn measure_disk(&self, scope: DiskBudgetScope) -> DiskSample {
        let artifacts = scope.counts_build_artifacts();
        let walk = self.walk(!artifacts).await;
        let volumes = if artifacts {
            self.volume_usage().await
        } else {
            VolumeUsage::default()
        };
        let sample = DiskSample {
            budget_bytes: if artifacts {
                walk.on_disk_bytes + volumes.on_disk_bytes
            } else {
                walk.clone_on_disk_bytes
            },
            // A pruned walk saw none of the build output, so it has nothing
            // to say about the whole. Whatever an earlier full walk learned
            // stands until something walks it again.
            whole_bytes: (!walk.pruned_ignored)
                .then_some(walk.on_disk_bytes + volumes.on_disk_bytes)
                .or_else(|| self.measured_disk().and_then(|old| old.whole_bytes)),
            unmeasured_volumes: volumes.unmeasured,
            at: std::time::Instant::now(),
        };
        self.record_disk(sample);
        sample
    }

    fn record_disk(&self, sample: DiskSample) {
        *self.disk.lock().unwrap() = Some(sample);
    }

    /// What the last walk found, or `None` if nothing has walked this
    /// environment yet. Cheap by construction: this is the accessor the
    /// gates use, and it touches no filesystem.
    pub fn measured_disk(&self) -> Option<DiskSample> {
        *self.disk.lock().unwrap()
    }

    /// Test seam, the disk's counterpart to [`Self::set_state_for_tests`]:
    /// say what this environment costs, with nothing walked.
    ///
    /// The gates read the cache, so a test about a budget that is already
    /// spent would otherwise have to write ten gibibytes into a tempdir to
    /// pose the question. Nothing outside a test calls it: the sample is the
    /// walk's own account of what it found, and a second author of it would
    /// be a second account.
    #[doc(hidden)]
    pub fn set_disk_for_tests(&self, budget_bytes: u64) {
        self.record_disk(DiskSample {
            budget_bytes,
            whole_bytes: None,
            unmeasured_volumes: 0,
            at: std::time::Instant::now(),
        });
    }

    /// The volumes this environment owns, summed. Podman-side work — one
    /// `volume inspect` apiece — so it is skipped entirely by the scope
    /// that does not count volumes.
    async fn volume_usage(&self) -> VolumeUsage {
        let mut usage = VolumeUsage::default();
        if self.inside {
            // Self-hosting: podman is not reachable in here, so the volumes
            // are honestly unknown rather than zero.
            usage.unmeasured = self.env_volumes().len();
            return usage;
        }
        for volume in self.owned_volumes().await {
            let mountpoint = self
                .run_captured(vec![
                    "volume".into(),
                    "inspect".into(),
                    volume.clone(),
                    "--format".into(),
                    "{{.Mountpoint}}".into(),
                ])
                .await
                .ok()
                .map(|out| PathBuf::from(out.trim()))
                .filter(|path| path.is_dir());
            let Some(mountpoint) = mountpoint else {
                // Absent volumes cost nothing and are not "unmeasured";
                // only one that exists and could not be read is.
                continue;
            };
            match tokio::task::spawn_blocking(move || walk_checkout(&mountpoint, false)).await {
                Ok(walk) => {
                    usage.apparent_bytes += walk.apparent_bytes;
                    usage.on_disk_bytes += walk.on_disk_bytes;
                    usage.measured += 1;
                }
                Err(_) => usage.unmeasured += 1,
            }
        }
        usage
    }

    /// Everything podman-side associated with this environment: the
    /// container, its image, and the config's named volumes.
    pub async fn list_resources(&self) -> Vec<ResourceInfo> {
        if self.inside {
            return vec![ResourceInfo {
                kind: ResourceKind::Container,
                name: "this container (self-hosted session)".into(),
                id: "self".into(),
                status: "running — manage from the host IDE".into(),
                up_since: None,
            }];
        }
        let mut resources = Vec::new();
        // Nothing to list before the ladder has resolved, and nothing to
        // ask: every query would fail against the connection that does
        // not exist and land in the log as noise.
        if !self.substrate().is_resolved() {
            return resources;
        }

        // The substrate first, when it is not the user's own host. It is
        // not this environment's resource — one machine hosts every
        // environment — but it is the line that explains a footprint no
        // per-environment number accounts for, and the Resources view is
        // where the user goes to ask where the memory and the disk went.
        resources.extend(self.substrate().resource());

        // By label, not by name: same reason as adoption — the container's
        // own claim about which environment it is outlives our naming.
        if let Ok(out) = self
            .run_captured(vec![
                "ps".into(),
                "-a".into(),
                "--filter".into(),
                format!("label={LABEL_WORKSPACE}={}", self.workspace_key()),
                "--filter".into(),
                format!("label={LABEL_ENV}={}", self.env.id),
                "--format".into(),
                "{{.ID}}\t{{.Names}}\t{{.State}}\t{{.StartedAt}}\t{{.Status}}".into(),
            ])
            .await
        {
            let grant = self
                .applied_grant
                .lock()
                .unwrap()
                .map(|grant| format!("{} granted", grant.describe()));
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            for line in out.lines() {
                let mut fields = line.split('\t');
                if let (Some(id), Some(name), Some(state), Some(started), Some(status)) = (
                    fields.next(),
                    fields.next(),
                    fields.next(),
                    fields.next(),
                    fields.next(),
                ) {
                    // A running container's uptime is worked out where it
                    // is shown (`UpSince`); anything else keeps podman's
                    // words, sentence-cased here ("Exited (0) About an
                    // hour ago" capitalizes mid-sentence), so the IDE's own
                    // text beside them keeps its case.
                    let up_since = (state == "running")
                        .then(|| started.trim().parse::<i64>().ok())
                        .flatten()
                        .filter(|&started| started > 0)
                        .map(|started| UpSince {
                            started,
                            tail: grant.clone().unwrap_or_default(),
                        });
                    // The grant beside the status, so the VM's arithmetic
                    // is visible where the VM's own numbers are.
                    let said = status.to_lowercase();
                    let mut resource = ResourceInfo {
                        kind: ResourceKind::Container,
                        name: name.to_string(),
                        id: id.to_string(),
                        status: match &grant {
                            Some(grant) => format!("{said} · {grant}"),
                            None => said,
                        },
                        up_since,
                    };
                    resource.status = resource.status_at(now);
                    resources.push(resource);
                }
            }
        }

        if let Some(tag) = self.current_image_tag() {
            if let Ok(out) = self
                .run_captured(vec![
                    "images".into(),
                    "--filter".into(),
                    format!("reference={tag}"),
                    "--format".into(),
                    "{{.ID}}\t{{.Repository}}\t{{.Size}}".into(),
                ])
                .await
            {
                for line in out.lines() {
                    let mut fields = line.split('\t');
                    if let (Some(id), Some(repo), Some(size)) =
                        (fields.next(), fields.next(), fields.next())
                    {
                        resources.push(ResourceInfo {
                            kind: ResourceKind::Image,
                            name: repo.to_string(),
                            id: id.to_string(),
                            status: size.to_string(),
                            up_since: None,
                        });
                    }
                }
            }
        }

        for volume in self.owned_volumes().await {
            let exists = self
                .run_captured(vec![
                    "volume".into(),
                    "ls".into(),
                    "-q".into(),
                    "--filter".into(),
                    format!("name={volume}"),
                ])
                .await
                .map(|out| out.lines().any(|l| l == volume))
                .unwrap_or(false);
            resources.push(ResourceInfo {
                kind: ResourceKind::Volume,
                name: volume,
                id: String::new(),
                status: if exists { "present" } else { "absent" }.to_string(),
                up_since: None,
            });
        }

        resources
    }
}

/// Copy a build context somewhere podman can read it and the repo cannot
/// change it, and hand back the staged path.
///
/// Regular files and directories only. **Symlinks are refused, not
/// followed**: a link is the one entry that can mean something outside the
/// tree being copied, and whether `COPY` would dereference it is podman
/// business we would rather not depend on. Refusing is also the honest
/// error — a devcontainer context that needs a symlink out of itself is
/// not machine-independent and would not survive being sent to Codespaces.
///
/// Staged fresh each build, under the IDE own cache rather than a
/// world-writable temp dir, so no other user can plant the bytes we are
/// about to build.
pub(crate) fn stage_build_context(source: &Path, name: &str) -> Result<PathBuf> {
    let staged = staging_root().join(name);
    let _ = std::fs::remove_dir_all(&staged);
    std::fs::create_dir_all(&staged)
        .with_context(|| format!("creating build staging dir {}", staged.display()))?;
    copy_context_into(source, &staged)?;
    Ok(staged)
}

/// The author this project's commits go out under, when it has one of its
/// own: the folder's `user.name` and `user.email`, remembered in the
/// workspace's state (`git-author`) so a re-clone of the folder does not
/// hand every environment the host's identity
/// (`taste_git::project_identity`). Blocking: file IO on both sides.
/// `identity` written into the repository at `checkout` as its own author,
/// by `git config --local` run where `files` runs commands: `Ok(true)` when
/// it was written, `Ok(false)` when the checkout already named it.
fn carry_identity(
    files: &taste_core::files::Files,
    checkout: &Path,
    identity: &taste_git::GitIdentity,
) -> Result<bool, String> {
    let git = |tail: &[&str]| {
        let mut argv: Vec<String> = vec!["git".into(), "config".into(), "--local".into()];
        argv.extend(tail.iter().map(|s| s.to_string()));
        files.exec(checkout, &argv)
    };
    let current = |key: &str| {
        git(&["--get", key])
            .ok()
            .filter(|out| out.success())
            .map(|out| out.stdout_utf8().trim().to_string())
    };
    let _writing = crate::peer::CHECKOUT_CONFIG
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if current("user.name").as_deref() == Some(identity.name.as_str())
        && current("user.email").as_deref() == Some(identity.email.as_str())
    {
        return Ok(false);
    }
    // Tried again for a few seconds while the file is locked: the lock is
    // git's own, so an agent's `git config` or `git remote` in the checkout
    // holds it too, and nothing waits for it.
    const PATIENCE: std::time::Duration = std::time::Duration::from_secs(5);
    for (key, value) in [
        ("user.name", &identity.name),
        ("user.email", &identity.email),
    ] {
        let since = std::time::Instant::now();
        loop {
            let out = git(&[key, value]).map_err(|e| format!("{key}: {e}"))?;
            if out.success() {
                break;
            }
            let said = out.stderr_utf8().trim().to_string();
            // "could not lock config file .git/config: File exists" is a
            // lock someone holds; the same words ending in "Read-only file
            // system" are a mount, which waiting does not change.
            let held = said.contains("could not lock config file") && said.contains("File exists");
            if !held || since.elapsed() >= PATIENCE {
                return Err(format!("{key}: {said}"));
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    Ok(true)
}

pub fn project_author(workspace_root: &Path) -> Option<taste_git::GitIdentity> {
    taste_git::project_identity(
        workspace_root,
        &taste_core::state::workspace_state_dir(workspace_root).join("git-author"),
    )
}

fn staging_root() -> PathBuf {
    std::env::var("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
            Path::new(&home).join(".cache")
        })
        .join("taste-ide")
        .join("build-context")
}

fn copy_context_into(source: &Path, target: &Path) -> Result<()> {
    for entry in std::fs::read_dir(source)
        .with_context(|| format!("reading build context {}", source.display()))?
    {
        let entry = entry?;
        let kind = entry.file_type()?;
        let from = entry.path();
        let to = target.join(entry.file_name());
        if kind.is_symlink() {
            bail!(
                "{}: symlinks are not allowed in a devcontainer build context — a link \
                 can point outside the repository, and a context that needs one is not \
                 portable",
                from.display()
            );
        } else if kind.is_dir() {
            std::fs::create_dir_all(&to)?;
            copy_context_into(&from, &to)?;
        } else if kind.is_file() {
            std::fs::copy(&from, &to).with_context(|| format!("staging {}", from.display()))?;
        }
        // Anything else (fifo, socket, device) is silently skipped: it
        // cannot contribute to an image build.
    }
    Ok(())
}

/// How long a build may print nothing before the log says why.
const QUIET_AFTER: std::time::Duration = std::time::Duration::from_secs(20);

/// The clock on a `podman build`: which step is running, when it began,
/// when it last printed, and whether it printed at all — from which the
/// quiet-time note is written.
#[derive(Debug, Default)]
pub(crate) struct BuildProgress {
    /// `STEP 2/5: RUN dnf install …`, as podman printed it.
    step: Option<String>,
    /// The step's own last line, for the startup page's detail.
    last_line: Option<String>,
    step_began: Option<std::time::Instant>,
    last_output: Option<std::time::Instant>,
    /// Lines the step's own command has printed.
    step_lines: u32,
    /// Quiet notes already written for this step, so the second one can
    /// say "still" and none of them repeat the explanation.
    notes: u32,
}

impl BuildProgress {
    /// A line arrived. Returns a note to log *before* it when the line
    /// ends a stretch of silence the log had already remarked on — so the
    /// reader learns the commit landed, and how long it took.
    pub(crate) fn saw(&mut self, line: &str) -> Option<String> {
        let now = std::time::Instant::now();
        let mut note = None;
        if line.starts_with("STEP ") {
            self.step = Some(line.trim().to_string());
            self.step_began = Some(now);
            self.step_lines = 0;
            self.notes = 0;
            self.last_line = None;
        } else if line.starts_with("--> ") || line.starts_with("COMMIT ") {
            // The layer id: the silence was the commit, and it is over.
            if self.notes > 0 {
                if let Some(since) = self.last_output {
                    note = Some(format!(
                        "… committed after {}s of silence",
                        since.elapsed().as_secs()
                    ));
                }
            }
        } else {
            self.step_lines += 1;
            if !line.trim().is_empty() {
                self.last_line = Some(line.trim().to_string());
            }
        }
        self.last_output = Some(now);
        note
    }

    /// How far the build has got, in one short line for the startup
    /// page's detail: the step and its command, then the step's latest
    /// line while it prints, then — once it has been quiet for
    /// [`QUIET_AFTER`] — that the layer is being written, and for how
    /// long, which is the silence that reads as a hang. `None` before the
    /// first step.
    pub(crate) fn detail(&self) -> Option<String> {
        let step = self.step.as_deref()?;
        let (head, command) = step.split_once(": ").unwrap_or((step, ""));
        let (n, m) = head
            .strip_prefix("STEP ")
            .and_then(|nm| nm.split_once('/'))
            .unwrap_or(("?", "?"));
        let clip = |text: &str, max: usize| {
            let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if text.chars().count() > max {
                format!("{}…", text.chars().take(max).collect::<String>())
            } else {
                text
            }
        };
        let quiet = self
            .last_output
            .map(|at| at.elapsed())
            .filter(|quiet| *quiet >= QUIET_AFTER);
        Some(match (quiet, &self.last_line) {
            (Some(quiet), Some(_)) if command.starts_with("RUN ") => format!(
                "Step {n} of {m} · writing the layer, quiet for {}s — podman hashes every file \
                 the step wrote",
                quiet.as_secs()
            ),
            (_, Some(line)) => format!("Step {n} of {m} · {}", clip(line, 90)),
            (_, None) => format!("Step {n} of {m}: {}", clip(command, 90)),
        })
    }

    /// Nothing has arrived for [`QUIET_AFTER`]: what to say about it, if
    /// the silence is inside a step. Between commands there is nothing to
    /// explain, and nothing is said.
    fn quiet(&mut self) -> Option<String> {
        let step = self.step.as_deref()?;
        let since = self.last_output?.elapsed().as_secs();
        let for_ = self.step_began?.elapsed().as_secs();
        self.notes += 1;
        Some(quiet_note(step, self.step_lines, since, for_, self.notes))
    }
}

/// The sentence for a quiet stretch. The first one explains; the rest keep
/// the clock running.
fn quiet_note(step: &str, step_lines: u32, quiet_secs: u64, step_secs: u64, nth: u32) -> String {
    let name = step.split_once(": ").map(|(head, _)| head).unwrap_or(step);
    let is_run = step.contains(": RUN ");
    if nth > 1 {
        return format!("… still {name}: quiet for {quiet_secs}s, {step_secs}s in total");
    }
    if is_run && step_lines > 0 {
        format!(
            "… {name} has printed nothing for {quiet_secs}s. Its command is done; podman \
             is committing the layer — every file it wrote is read back out through the \
             overlay and hashed, which for a multi-gigabyte layer under rootless \
             fuse-overlayfs takes minutes and prints nothing until the layer id lands."
        )
    } else if is_run {
        format!(
            "… {name} has printed nothing for {quiet_secs}s. The command is running \
             without output (a download, a long compile); podman prints nothing more \
             until it does."
        )
    } else {
        format!(
            "… {name} has printed nothing for {quiet_secs}s (copying into the layer, or \
             committing it)."
        )
    }
}

/// The command a `podman exec` ran, for a log line: everything after the
/// container's name.
fn argv_for_log(exec_args: &[String]) -> String {
    let at = exec_args
        .iter()
        .position(|arg| arg.starts_with("taste-"))
        .map(|i| i + 1)
        .unwrap_or(exec_args.len());
    exec_args[at..].join(" ")
}

/// The first line of a message, for a toast or a row.
fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or(text)
}

/// `--userns=keep-id:uid=U,gid=G` for a non-root container user when the
/// config has not chosen a user namespace itself; nothing otherwise.
/// What a sync pass moved, in the words the title bar's status lists it
/// with; `None` when nothing moved.
/// Why the folder is not in step, in a sentence for the title bar's
/// history, `lead` (what was being done) ahead of it when given. git's own
/// words — a fetch's stderr, five lines of pack statistics and zlib — go to
/// the log, where the IDE's faults go, and not in front of the person: in
/// the title bar they said nothing they could act on, five times over
/// (2026-10-19).
pub fn plain_failure(lead: Option<&str>, error: &anyhow::Error) -> String {
    tracing::warn!("the folder's sync: {error:#}");
    let chain = format!("{error:#}");
    // As the context the pass put on its error, or anywhere under it.
    let lost = error
        .downcast_ref::<crate::peer::Lost>()
        .or_else(|| {
            error
                .chain()
                .find_map(|cause| cause.downcast_ref::<crate::peer::Lost>())
        })
        .map(|lost| lost.0.clone());
    let replaced = error
        .downcast_ref::<crate::replaced::PersonalReplaced>()
        .map(ToString::to_string);
    let why = if let Some(replaced) = replaced {
        replaced
    } else if let Some(lost) = lost {
        format!("{lost}. The sync stops there until they are restored")
    } else if crate::repair::damaged(&chain) {
        "git could not read an object, and neither Personal's repository nor your folder's \
         had one to repair; it tries again on the next change, and the IDE log has the detail"
            .to_string()
    } else if [
        "Connection refused",
        "Connection closed",
        "Connection reset",
        "Could not resolve",
        "No route to host",
        "timed out",
    ]
    .iter()
    .any(|sign| chain.contains(sign))
    {
        "Personal's VM did not answer; the sync tries again when it does".to_string()
    } else if let Some(room) = error
        .chain()
        .map(|cause| cause.to_string())
        .find(|cause| cause.contains("free for the desktop"))
    {
        room
    } else {
        // The IDE's own words for what it was doing, without what git
        // printed under them, nor the place in the VM and the VM's name,
        // which filled the title bar and said nothing (2026-12-24).
        let doing = error.to_string();
        let doing = if doing.starts_with("fetching from ") {
            "your folder could not get Personal's changes"
        } else if doing.starts_with("pushing to ") {
            "your folder's changes could not be sent to Personal"
        } else {
            doing.as_str()
        };
        format!("{doing}; the IDE log has the detail")
    };
    match lead {
        Some(lead) => format!("{lead}: {why}"),
        None => why,
    }
}

/// What became of one path an agent asked to have synced
/// ([`Supervisor::sync_paths_blocking`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathSync {
    /// The two differed, and now agree.
    Arrived,
    /// The two agreed already.
    Agreed,
    /// Neither side has it.
    Absent,
    /// It is there, and ignored, so it does not sync: the rule that ignores
    /// it (`source:line:pattern`, when git names one), and the line that
    /// would sync it, for `attributes_file`.
    Ignored {
        rule: Option<String>,
        attribute: String,
        attributes_file: PathBuf,
    },
    /// Changed on both sides; the user chooses which to keep.
    Conflict,
    /// Still on its way at the deadline: how many files, and how many of
    /// their bytes have moved, of how many.
    InTransit {
        files: usize,
        moved: u64,
        total: Option<u64>,
    },
    /// Apart, and passes move nothing: why, as the sync said it.
    Held { reason: String },
}

fn folder_sync_summary(sync: &crate::peer::PeerSync) -> Option<String> {
    let plural =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let mut parts = Vec::new();
    // First: a repository repaired is the news of the pass.
    if let Some(repaired) = &sync.repaired {
        parts.push(repaired.clone());
    }
    if sync.sent > 0 {
        parts.push(format!(
            "Sent {} to Personal",
            plural(sync.sent, "change", "changes")
        ));
    }
    if sync.switched {
        if let Some(branch) = &sync.branch {
            parts.push(format!("Switched your folder to {branch}"));
        }
    }
    if sync.received > 0 {
        parts.push(format!(
            "Brought {} into your folder",
            plural(sync.received, "change", "changes")
        ));
    }
    if !sync.conflicts.is_empty() {
        parts.push(format!(
            "{} changed on both sides",
            plural(sync.conflicts.len(), "file", "files")
        ));
    }
    // Why the folder was left as it is — a branch ahead, a merge under
    // way, a switch of the user's — is the one thing the title bar must
    // not keep to itself, or the sync just looks stuck.
    if let Some(note) = &sync.note {
        let mut chars = note.chars();
        if let Some(first) = chars.next() {
            parts.push(first.to_uppercase().chain(chars).collect());
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// A path a build or a package manager churns, which the mirror's
/// watches do not react to: none of it is anything git would show in a
/// project that ignores its build output, and reacting to it would
/// snapshot the checkout every two seconds through a build. A project
/// that TRACKS a file under one of these still has it mirrored, on the
/// next change anywhere else, since the snapshot is the whole working
/// copy.
/// Where a watched path falls in git's terms: `None` in a working tree,
/// or inside a git directory — `(false, rest)` the project's own `.git`,
/// `(true, rest)` a submodule's, whether kept under `.git/modules/` (as
/// git keeps one it cloned) or inline as `<path>/.git` (as it keeps a
/// repository adopted with `git submodule add`). A watch that took an
/// inline one for the working tree saw the sync's own fetch into it as
/// the user's edit, synced again, fetched again, and never stopped
/// (2026-10-09: six submodules "repeated over and over").
fn git_part(rel: &str) -> Option<(bool, &str)> {
    let mut offset = 0;
    for (index, part) in rel.split('/').enumerate() {
        if part == ".git" {
            let inside = rel.get(offset + part.len() + 1..).unwrap_or("");
            if index > 0 {
                return Some((true, inside));
            }
            return Some(match inside.strip_prefix("modules/") {
                Some(rest) => (true, rest),
                None => (false, inside),
            });
        }
        offset += part.len() + 1;
    }
    None
}

/// Whether a path inside a submodule's git directory (`git_part`'s rest)
/// is one of its refs moving: HEAD, the packed refs, a branch — and, with
/// `remotes`, a remote-tracking ref. Under `.git/modules/` the rest starts
/// with the submodule's name, which may hold slashes, so these are matched
/// at the end. Its logs, objects, index, and the IDE's own refs are not.
/// What [`Supervisor::workdir_missing`] says: devcontainer.json's
/// workspaceFolder, where the checkout is mounted instead, and what to
/// write. In a Compose file a `${...}` variable is Compose's to read from
/// the environment, which neither VS Code nor this IDE fills in with the
/// spec's, so it comes out blank: that is how the two part.
fn workdir_missing_reason(workdir: &str, mounted: Option<&str>, compose: bool) -> String {
    let mut said =
        format!("devcontainer.json's workspaceFolder, {workdir}, is not a folder in the container");
    match mounted {
        Some(at) => said.push_str(&format!("; the checkout is mounted at {at}")),
        None => said.push_str("; the checkout is not mounted in it"),
    }
    if compose {
        said.push_str(
            ". Write one path, in full, as both the target of the `..` mount in the Compose \
             file and workspaceFolder: a ${...} variable in a Compose file is blank, since \
             Compose reads it from the environment and neither VS Code nor this IDE sets it",
        );
    } else {
        said.push_str(". workspaceMount's target and workspaceFolder must name the same folder");
    }
    said
}

fn moves_a_ref(inside: &str, remotes: bool) -> bool {
    if inside.starts_with("logs/") || inside.contains("/logs/") {
        return false;
    }
    let under = |dir: &str| inside.starts_with(dir) || inside.contains(&format!("/{dir}"));
    inside == "HEAD"
        || inside.ends_with("/HEAD")
        || inside == "packed-refs"
        || inside.ends_with("/packed-refs")
        || under("refs/heads/")
        || (remotes && under("refs/remotes/"))
}

/// A pass of Personal's sync that took over five seconds, said in the log
/// with how long each repository took and, within it, each of its phases
/// (`say`'s words, merged where a phase repeats them as its progress), so
/// what a slow close waited on is on record rather than guessed at:
/// php-src's pass took eighteen seconds and the log said nothing of where
/// (2026-10-26).
fn log_slow_pass(started: std::time::Instant, phases: &[(String, std::time::Instant)]) {
    let total = started.elapsed();
    if total < std::time::Duration::from_secs(5) {
        return;
    }
    tracing::info!(
        "Personal's sync took {:.1} s: {}",
        total.as_secs_f64(),
        slow_pass_words(started, phases, std::time::Instant::now())
    );
}

/// [`log_slow_pass`]'s words: each repository the pass reached, in the
/// order it reached them, as `name N.N s (phase N.N s, …)`. A phase's time
/// runs to the next one's start, or to `end`; a phase said again — git's
/// progress through one transfer, or the same words later in the pass — is
/// added to its first mention; and one under a twentieth of a second is
/// left out of the parentheses, though not out of its repository's sum.
///
/// A submodule's pass says its lines as `path: words`, nested ones as
/// `path: path: words`, and the parent says `syncing the submodule path`
/// as it starts each, which is the submodule's first phase (what it does
/// before its own first line, which is finding the pair). A prefix is taken for a repository only once that line has
/// named it, so words of a phase's own with a colon in them stay the
/// phase's. Cutting every line at its first colon, as this once did,
/// folded each submodule's phases into one: lib/simplicity_sdk's 428.9 s
/// said nothing of where they went (2026-12-13, docs/spikes/sync-cost.md).
fn slow_pass_words(
    started: std::time::Instant,
    phases: &[(String, std::time::Instant)],
    end: std::time::Instant,
) -> String {
    const PARENT: &str = "the parent";
    const STARTING: &str = "syncing the submodule ";
    // Its first few words: a progress line says the phase, then how far.
    let name = |line: &str| -> String {
        let cut = line.find(|c: char| c.is_ascii_digit() || c == '(' || c == ':');
        line[..cut.unwrap_or(line.len())].trim().to_string()
    };
    let mut known: std::collections::HashSet<String> = Default::default();
    // Each repository in the order reached: its name, its sum, and its
    // phases in the order said, with their sums.
    type Phases = Vec<(String, f64)>;
    let mut repos: Vec<(String, f64, Phases)> = Vec::new();
    for (i, (line, at)) in phases.iter().enumerate() {
        let until = phases.get(i + 1).map_or(end, |(_, next)| *next);
        let took = until.duration_since(*at).as_secs_f64();
        let mut repo = String::new();
        let mut rest = line.as_str();
        while let Some((head, tail)) = rest.split_once(": ") {
            let inside = if repo.is_empty() {
                head.to_string()
            } else {
                format!("{repo}/{head}")
            };
            if !known.contains(&inside) {
                break;
            }
            repo = inside;
            rest = tail;
        }
        let (repo, phase) = match rest.strip_prefix(STARTING) {
            Some(sub) => {
                let sub = name(sub);
                let sub = if repo.is_empty() {
                    sub
                } else {
                    format!("{repo}/{sub}")
                };
                known.insert(sub.clone());
                (sub, "starting".to_string())
            }
            None if repo.is_empty() => (PARENT.to_string(), name(rest)),
            None => (repo, name(rest)),
        };
        let at = match repos.iter().position(|(r, _, _)| *r == repo) {
            Some(at) => at,
            None => {
                repos.push((repo, 0.0, Vec::new()));
                repos.len() - 1
            }
        };
        let (_, sum, said) = &mut repos[at];
        *sum += took;
        match said.iter_mut().find(|(p, _)| *p == phase) {
            Some((_, t)) => *t += took,
            None => said.push((phase, took)),
        }
    }
    let mut words = Vec::new();
    if let Some((_, first)) = phases.first() {
        let before = first.duration_since(started).as_secs_f64();
        if before >= 0.1 {
            words.push(format!("starting {before:.1} s"));
        }
    }
    for (repo, sum, said) in &repos {
        let inner: Vec<String> = said
            .iter()
            .filter(|(_, t)| *t >= 0.05)
            .map(|(p, t)| format!("{p} {t:.1} s"))
            .collect();
        words.push(if inner.is_empty() {
            format!("{repo} {sum:.1} s")
        } else {
            format!("{repo} {sum:.1} s ({})", inner.join(", "))
        });
    }
    words.join("; ")
}

/// Whether a change in Personal's working tree, or the folder's, is one
/// the mirror carries (`taste_git::sync_ignored::Carried`): what decides
/// that the sync has something to do, and that the folder is out of step
/// until it has. Ignored paths are not, unless set to sync, so a build
/// writing its output in the tree keeps nothing waiting. Read by the
/// folder's rules for both sides, since the two track the same
/// `.gitignore` files. Without a folder to read them from, a fixed list
/// of build directories stands in, as it did for everything before.
#[derive(Clone)]
struct ChangeJudge(Option<Arc<Mutex<taste_git::sync_ignored::Carried>>>);

impl ChangeJudge {
    fn for_folder(folder: Option<&Path>) -> Self {
        Self(
            folder
                .and_then(taste_git::sync_ignored::Carried::open)
                .map(|carried| Arc::new(Mutex::new(carried))),
        )
    }

    fn counts(&self, rel: &str) -> bool {
        match &self.0 {
            Some(carried) => carried
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .carries(Path::new(rel)),
            None => !churn_path(rel),
        }
    }
}

impl ChangeJudge {
    /// The excludes changed: the next question is asked of the new ones.
    fn rules_moved(&self) {
        if let Some(carried) = &self.0 {
            carried
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rules_moved();
        }
    }

    /// Whether a change under the directory `rel` can be one the mirror
    /// carries, and so whether the folder's watch watches it.
    fn watches_under(&self, rel: &str) -> bool {
        match &self.0 {
            Some(carried) => carried
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .may_carry_under(Path::new(rel)),
            None => !churn_path(rel),
        }
    }
}

/// Watch `start` and the directories under it the folder's watch watches
/// ([`folder_dir_watched`]), each alone, until the share runs out or the
/// watcher goes.
fn watch_folder_dirs(
    watcher: &std::sync::Weak<Mutex<notify::RecommendedWatcher>>,
    watches: &taste_core::watcher::DirWatches,
    root: &Path,
    start: PathBuf,
    carried: &ChangeJudge,
) {
    use taste_core::watcher::Watched;
    let mut stack = vec![start];
    while let Some(dir) = stack.pop() {
        let Ok(rel) = dir.strip_prefix(root) else {
            continue;
        };
        let rel = rel.to_string_lossy();
        if !rel.is_empty() && !folder_dir_watched(&dir, &rel, carried) {
            continue;
        }
        let Some(alive) = watcher.upgrade() else {
            return;
        };
        let watched = watches.add(&mut *alive.lock().unwrap(), &dir);
        drop(alive);
        match watched {
            Watched::Yes => {}
            Watched::Refused => continue,
            Watched::OverShare => return,
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                // Not followed through a link: one out of the folder stays
                // unwatched.
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(entry.path());
                }
            }
        }
    }
}

/// Whether the folder's watch watches the directory `dir` (`rel` in the
/// folder): in a git directory, all but what holds no ref — its objects,
/// logs, and the like, which only a directory with a `HEAD` beside them
/// is taken to be — and in the working tree, what [`ChangeJudge`] says
/// can hold a change to carry.
fn folder_dir_watched(dir: &Path, rel: &str, carried: &ChangeJudge) -> bool {
    const NO_REFS: [&str; 6] = ["objects", "logs", "lfs", "hooks", "rr-cache", "worktrees"];
    if git_part(rel).is_some() {
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        return !(NO_REFS.contains(&name)
            && dir.parent().is_some_and(|p| p.join("HEAD").is_file()));
    }
    carried.watches_under(rel)
}

fn churn_path(rel: &str) -> bool {
    const CHURN: [&str; 6] = ["target", "node_modules", ".cache", "dist", "build", ".venv"];
    rel.split('/').any(|part| CHURN.contains(&part))
}

/// One forwarded port on one of this host's loopbacks: listen on `host`,
/// and relay each connection to the tunnel's `socket` once the app's
/// activation has had its say about `port`, the container's
/// (`crate::activation`).
async fn relay_port(
    env: EnvironmentId,
    address: std::net::IpAddr,
    host: u16,
    port: u16,
    socket: PathBuf,
) {
    // A port another process holds is waited for, however long it holds
    // it. The tunnel this replaces lets go a moment after it is aborted,
    // but a keeper draining, the window this one replaced still closing,
    // or a program of the user's may hold it a minute or more, and a relay
    // that stopped trying after three seconds left the port refused until
    // the IDE was started again (2026-12-10: bandit's 8080, while the
    // keeper the returning window had asked to stop drained). Quickly at
    // first, for the tunnel's race, then once a second, said once each
    // way. Any other refusal is not a holder that will go, and is given
    // up on.
    let started = std::time::Instant::now();
    let quick = std::time::Duration::from_secs(3);
    let mut waited = false;
    let listener = loop {
        match tokio::net::TcpListener::bind((address, host)).await {
            Ok(listener) => {
                if waited {
                    tracing::info!("{env}: localhost:{host} on {address} is open here now");
                }
                break listener;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                let early = started.elapsed() < quick;
                if !early && !waited {
                    tracing::warn!(
                        "{env}: localhost:{host} on {address} is held by another process; \
                         waiting for it to let go"
                    );
                    waited = true;
                }
                let pause = if early { 100 } else { 1000 };
                tokio::time::sleep(std::time::Duration::from_millis(pause)).await;
            }
            Err(e) => {
                tracing::warn!(
                    "{env}: localhost:{host} on {address} could not be opened here: {e}"
                );
                return;
            }
        }
    };
    loop {
        match listener.accept().await {
            Ok((client, _)) => {
                tokio::spawn(relay_connection(env.clone(), client, port, socket.clone()));
            }
            Err(e) => {
                tracing::debug!("{env}: accepting on localhost:{host}: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
}

/// One connection to a forwarded port: its service brought up first when
/// it should be, then joined to the tunnel's socket, which appears a
/// moment after the tunnel connects.
async fn relay_connection(
    env: EnvironmentId,
    mut client: tokio::net::TcpStream,
    port: u16,
    socket: PathBuf,
) {
    crate::activation::activate(env.clone(), port).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut upstream = loop {
        match tokio::net::UnixStream::connect(&socket).await {
            Ok(upstream) => break upstream,
            Err(_) if std::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(e) => {
                tracing::warn!("{env}: port {port}'s tunnel is not there ({e})");
                return;
            }
        }
    };
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
}

/// The container user's ids, whose files a probe of a container met
/// running settles after its answer ([`Supervisor::settle_after`]).
struct Settle {
    uid: u32,
    gid: u32,
}

/// Run as the container's root with the user's uid and gid and then the
/// volumes' targets: each target that is a directory, root's, and empty
/// is given to that uid and gid, and printed ([`Supervisor::settle_new_volumes`]).
const NEW_VOLUME_OWNER: &str = r#"u=$1; g=$2; shift 2
for t in "$@"; do
  [ -d "$t" ] || continue
  [ "$(stat -c %u "$t")" = 0 ] || continue
  [ -z "$(ls -A "$t")" ] || continue
  chown "$u:$g" "$t" && printf '%s\n' "$t"
done"#;

/// Run as the container's root with the user's uid and gid, the agent's
/// home, the channel's directory, and the checkout
/// ([`Supervisor::settle_ownership`]): the home is given to the user whole
/// when anything in it is not theirs, the channel's directory whenever it
/// is there, and in the checkout what root owns, less whatever is mounted
/// inside it — the project's volumes are as the project left them. Prints
/// `home` when the home was given, then how many of the checkout's files
/// were.
const OWNERSHIP: &str = r#"u=$1; g=$2; home=$3; chan=$4; root=$5
mkdir -p "$home"
if [ -n "$(find "$home" -xdev ! -uid "$u" 2>/dev/null | head -n 1)" ]; then
  chown -R "$u:$g" "$home" && echo home
fi
[ -e "$chan" ] && chown -R "$u:$g" "$chan"
[ "$u" = 0 ] && exit 0
set --
for m in $(awk -v r="$root/" 'index($5, r) == 1 { print $5 }' /proc/self/mountinfo); do
  set -- "$@" -path "$m" -prune -o
done
find "$root" "$@" -uid 0 -print -exec chown -h "$u:$g" {} + | wc -l"#;

/// Nested podman, end to end and offline: a user namespace, then an image
/// built FROM scratch and a container run on it — which mounts storage,
/// sets up `/dev/pts` and `/proc`, starts its network (pasta), and names
/// its host exactly as a real one does, with the DEFAULT flags a
/// project's own `podman run` uses. The image is `true` and the libraries
/// it links, copied from the container itself, because a real one is
/// what is needed: podman checks an image for its command before it
/// creates anything, so a probe of a missing executable (which this was)
/// exited 127 before a namespace, a network, or a hostname existed, and
/// passed containers that could not run anything. It prints the stage
/// that failed and podman's `Error:` line; the IDE's remedy is chosen
/// from them (`nesting_gap`).
const NESTING_PROBE: &str = r#"say() { printf '%s %s\n' "$1" "$(printf '%s\n' "$2" | grep -m1 -E 'uid_map|gid_map|Error:|Failed' || printf '%s\n' "$2" | grep -v '^[[:space:]]*$' | tail -n1)"; }
command -v podman >/dev/null || { echo "missing podman"; exit 1; }
out=$(podman unshare true 2>&1) || { say userns "$out"; exit 1; }
t=/usr/bin/true; [ -x "$t" ] || t=/bin/true; d=$(mktemp -d); mkdir -p "$d/r"
for f in "$t" $( (ldd "$t" 2>/dev/null || /lib64/ld-linux-x86-64.so.2 --list "$t" 2>/dev/null) | grep -o '/[^ ]*'); do mkdir -p "$d/r${f%/*}"; cp -L "$f" "$d/r$f"; done
printf 'FROM scratch\nCOPY r/ /\nLABEL taste.probe=1\n' > "$d/Containerfile"
out=$(podman build -q -t localhost/taste-ide-probe "$d" 2>&1); rc=$?; rm -rf "$d"
[ $rc = 0 ] || { say storage "$out"; exit 1; }
out=$(podman run --rm localhost/taste-ide-probe "$t" 2>&1); rc=$?
podman rmi -f localhost/taste-ide-probe >/dev/null 2>&1
[ $rc = 0 ] || { say run "$out"; exit 1; }"#;

/// A failed nesting probe's report, as the gap and what to change. Each
/// remedy is one measured in a Fedora CoreOS 44 guest against an image
/// built the way an agent builds one (2026-09-23): setuid on `newuidmap`
/// did NOT fix it there, a `setcap` in a RUN step after the package
/// install did.
fn nesting_gap(report: &str) -> String {
    let report = report.trim();
    let (stage, said) = report.split_once(' ').unwrap_or((report, ""));
    let remedy = if stage == "missing" {
        "install podman, fuse-overlayfs, and passt in the Containerfile"
    } else if said.contains("pasta") && said.contains("not found") {
        "podman's network helper is missing; install passt in the Containerfile"
    } else if said.contains("should have setuid or have filecaps") {
        "newuidmap and newgidmap lost their file capabilities in the image build; after the \
         package install, add RUN setcap cap_setuid+ep /usr/bin/newuidmap && setcap \
         cap_setgid+ep /usr/bin/newgidmap"
    } else if said.contains("uid_map") || said.contains("gid_map") || said.contains("subuid") {
        "the user's subordinate IDs are outside the container's range (0-65536; useradd's \
         default is not); for a user with uid 1000, write USER:1:999 and USER:1001:64535 to \
         /etc/subuid and /etc/subgid"
    } else if said.contains("sethostname") {
        "the container's seccomp filter refuses sethostname to a nested container; rebuild \
         so the IDE grants CAP_SYS_ADMIN (it comes with \"privileged\": true)"
    } else if said.contains("/dev/net/tun") || said.contains("pasta failed") {
        "the container has no /dev/net/tun for pasta; rebuild so the IDE grants it (it comes \
         with \"privileged\": true)"
    } else if said.contains("fuse-overlayfs") || said.contains("mount program") {
        "container storage is on the container's overlay root and needs fuse-overlayfs; \
         install fuse-overlayfs in the Containerfile"
    } else {
        "podman's error above is the cause"
    };
    // podman's cause is at the END of its line, after the storage paths
    // and container ids: keep that end.
    let said = match said.char_indices().rev().nth(179) {
        _ if said.is_empty() => "no output".to_string(),
        Some((cut, _)) => format!("…{}", &said[cut..]),
        None => said.to_string(),
    };
    format!("nested podman fails at {stage} ({said}); {remedy}")
}

fn keep_id_flag(run_args: &[String], uid: u32, gid: u32) -> Option<String> {
    if run_args.iter().any(|arg| arg.starts_with("--userns")) || uid == 0 {
        return None;
    }
    Some(format!("--userns=keep-id:uid={uid},gid={gid}"))
}

/// The ports each container this process has started publishes, by
/// container name, kept for the life of the process: what
/// [`Supervisor::publish_ports`] chose last, so the next choice, made for
/// another environment, steers clear of it.
fn claimed_ports() -> &'static Mutex<std::collections::HashMap<String, Vec<u16>>> {
    static CLAIMED: std::sync::OnceLock<Mutex<std::collections::HashMap<String, Vec<u16>>>> =
        std::sync::OnceLock::new();
    CLAIMED.get_or_init(Default::default)
}

/// The TCP ports listening in `ss -ltnH`'s output, any address.
fn listening_ports(ss: &str) -> std::collections::HashSet<u16> {
    ss.lines()
        .filter_map(|line| line.split_whitespace().nth(3))
        .filter_map(|local| local.rsplit(':').next()?.parse().ok())
        .collect()
}

/// Whether nothing on this machine holds `port` on loopback right now: a
/// bind that succeeds, released at once. Another environment's published
/// port, or a server of the user's, makes it fail. Both loopbacks, where
/// the host has two: the port is reached as `localhost` (`PortSpec::url`),
/// and a server of the user's on `::1` alone would answer for it.
fn port_is_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
        && (!taste_core::network::ipv6_loopback()
            || std::net::TcpListener::bind(("::1", port)).is_ok())
}

/// The first port above `port` that is free on loopback, not privileged
/// (1024 and up), and `eligible` — the caller's word on numbers already
/// spoken for. `None` when the range runs out.
fn next_free_port_above(port: u16, eligible: impl Fn(u16) -> bool) -> Option<u16> {
    (port.saturating_add(1).max(1024)..=u16::MAX)
        .find(|candidate| eligible(*candidate) && port_is_free(*candidate))
}

/// A loopback port nothing holds, chosen by the kernel: a test's way to
/// name one that is certainly free.
#[cfg(test)]
fn free_port() -> Option<u16> {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .ok()
}

/// `LABEL_PORTS`'s value for these pairs: `container:host`, comma-joined.
/// What a failed Compose run is said to have failed with: Compose's own
/// last word, and, for a run whose output was the build's, that output's
/// last line — the failing command's own, which Compose's summary of the
/// step ("exit status 127") leaves out: "apt-key: not found" is the
/// reason, and the status is only its number.
fn failure_words(last_err: &str, last_out: &str, logged: bool) -> String {
    match (
        last_err.is_empty(),
        logged && !last_out.is_empty() && last_out != last_err,
    ) {
        (false, true) => format!("{last_err} — {last_out}"),
        (false, false) => last_err.to_string(),
        (true, _) if !last_out.is_empty() => last_out.to_string(),
        (true, _) => "it said nothing".to_string(),
    }
}

fn ports_label(pairs: &[(u16, u16)]) -> String {
    pairs
        .iter()
        .map(|(port, host)| format!("{port}:{host}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// The pairs back out of a `LABEL_PORTS` value; anything malformed is
/// skipped, and an absent label is no pairs.
fn parse_ports_label(value: &str) -> Vec<(u16, u16)> {
    value
        .split(',')
        .filter_map(|pair| {
            let (port, host) = pair.trim().split_once(':')?;
            Some((port.parse().ok()?, host.parse().ok()?))
        })
        .collect()
}

/// One `podman events --format json` record as a runtime-log line, or
/// nothing for the statuses that are the IDE's own doing or say nothing:
/// `exec` (every files-service call is one), `exec_died` that exited
/// zero, `cleanup`, `attach`, and everything not about a container.
fn podman_event_line(raw: &str) -> Option<String> {
    let event: serde_json::Value = serde_json::from_str(raw).ok()?;
    if event.get("Type").and_then(|t| t.as_str()) != Some("container") {
        return None;
    }
    let status = event.get("Status").and_then(|s| s.as_str())?;
    let exit = event.get("ContainerExitCode").and_then(|c| c.as_i64());
    let line = match status {
        "start" => "[podman] container started".to_string(),
        "died" => match exit {
            Some(code) => format!("[podman] container died — exit {code}"),
            None => "[podman] container died".to_string(),
        },
        "oom" => "[podman] container hit its memory limit (OOM)".to_string(),
        "kill" => "[podman] container was sent a signal".to_string(),
        "stop" => "[podman] container stopped".to_string(),
        "restart" => "[podman] container restarted".to_string(),
        "pause" => "[podman] container paused".to_string(),
        "unpause" => "[podman] container unpaused".to_string(),
        "health_status" => format!(
            "[podman] health: {}",
            event
                .get("HealthStatus")
                .and_then(|h| h.as_str())
                .unwrap_or("reported")
        ),
        "exec_died" => match exit {
            Some(code) if code != 0 => format!("[podman] an exec session ended with exit {code}"),
            _ => return None,
        },
        _ => return None,
    };
    Some(line)
}

#[cfg(test)]
mod tests {
    /// A workspaceFolder the container lacks is said with where the
    /// checkout went, and, for Compose, why a variable put it there.
    #[test]
    fn a_missing_workspace_folder_is_said_with_where_the_checkout_went() {
        let compose =
            super::workdir_missing_reason("/workspaces/bandit", Some("/workspaces"), true);
        assert!(compose.starts_with(
            "devcontainer.json's workspaceFolder, /workspaces/bandit, is not a folder in the \
             container; the checkout is mounted at /workspaces."
        ));
        assert!(compose.contains("a ${...} variable in a Compose file is blank"));
        let single = super::workdir_missing_reason("/src", None, false);
        assert!(single.contains("the checkout is not mounted in it"));
        assert!(single.contains("workspaceMount's target"));
    }

    /// Podman failing to run a hosting check is told from the check's own
    /// answer: the attach that reset under an exec (2026-12-06) is asked
    /// again, and a script's exit 1, 127, or a crash is the container's no.
    #[test]
    fn a_failed_exec_is_podmans_or_the_commands() {
        let reset =
            "Error: read unixpacket @->/proc/self/fd/13/attach: read: connection reset by peer";
        assert!(podman_side(Some(125), ""));
        assert!(podman_side(Some(255), ""));
        assert!(podman_side(None, ""));
        assert!(podman_side(Some(1), reset));
        for answer in [1, 126, 127, 139] {
            assert!(!podman_side(Some(answer), "node: not found"), "{answer}");
        }
        // The runtime's refusal is the cause, not the attach it cut.
        let refused = format!(
            "Error: crun: write to `/proc/self/oom_score_adj`: Permission denied: OCI \
             permission denied\n{reset}\n"
        );
        assert!(podman_cause(&refused).starts_with("Error: crun: write to"));
        assert_eq!(podman_cause(&format!("{reset}\n")), reset);
        assert_eq!(podman_cause(""), "no output");
    }

    /// A slow pass's log line names each phase once, with how long it
    /// took: git's progress through one transfer is the phase it is in.
    #[test]
    fn a_slow_pass_says_where_its_time_went() {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let phases = vec![
            ("looking at Personal's working copy".to_string(), at(0)),
            (
                "fetching Personal's branches and working copy".to_string(),
                at(2000),
            ),
            ("receiving objects 10% (1 of 10)".to_string(), at(2500)),
            ("receiving objects 90% (9 of 10)".to_string(), at(9000)),
            ("comparing the working copies".to_string(), at(12000)),
        ];
        assert_eq!(
            super::slow_pass_words(start, &phases, at(18000)),
            "the parent 18.0 s (looking at Personal's working copy 2.0 s, fetching Personal's \
             branches and working copy 0.5 s, receiving objects 9.5 s, comparing the working \
             copies 6.0 s)"
        );
    }

    /// A submodule's phases stay its own, under its name, and a nested
    /// one's under both, each repository with its sum: cut at the first
    /// colon, every phase of a submodule was one, said with its name
    /// (2026-12-13).
    #[test]
    fn a_slow_pass_says_each_repositorys_phases() {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let phases: Vec<(String, Instant)> = [
            ("looking at Personal's working copy", 0),
            ("syncing the submodule lib/sdk (1 of 2)", 1000),
            ("lib/sdk: looking at Personal's working copy", 1500),
            (
                "lib/sdk: fetching Personal's branches and working copy",
                5500,
            ),
            ("lib/sdk: syncing the submodule deep", 6000),
            ("lib/sdk: deep: looking at Personal's working copy", 6200),
            ("lib/sdk: deep: waiting: a rebase", 7000),
            ("syncing the submodule tiny (2 of 2)", 8000),
            ("tiny: looking at Personal's working copy", 8010),
        ]
        .into_iter()
        .map(|(line, ms)| (line.to_string(), at(ms)))
        .collect();
        assert_eq!(
            super::slow_pass_words(start, &phases, at(9000)),
            "the parent 1.0 s (looking at Personal's working copy 1.0 s); lib/sdk 5.0 s \
             (starting 0.5 s, looking at Personal's working copy 4.0 s, fetching Personal's \
             branches and working copy 0.5 s); lib/sdk/deep 2.0 s (starting 0.2 s, looking at \
             Personal's working copy 0.8 s, waiting 1.0 s); tiny 1.0 s (looking at Personal's \
             working copy 1.0 s)"
        );
    }

    /// The title bar says why in a sentence, never git's output: damage it
    /// could not repair, a VM that did not answer, a disk too full.
    #[test]
    fn a_failure_is_said_plainly() {
        use anyhow::anyhow;
        let lost =
            anyhow!("git fetch: error: inflate: data stream error\nfatal: unpack-objects failed")
                .context(crate::peer::Lost(
                    "1 damaged object could not be read in either copy and is lost: f3e3ca6ebb"
                        .into(),
                ));
        let said = super::plain_failure(None, &lost);
        assert!(
            said.starts_with("1 damaged object could not be read"),
            "{said}"
        );
        assert!(!said.contains("inflate"), "{said}");

        let damaged =
            anyhow!("git fetch: error: inflate: data stream error\nfatal: unpack-objects failed")
                .context("fetching from /var/home/core/taste/x/primary in taste-x-vm");
        let said = super::plain_failure(
            Some("Personal's working copy could not be snapshotted"),
            &damaged,
        );
        assert!(
            said.starts_with(
                "Personal's working copy could not be snapshotted: git could not read"
            ),
            "{said}"
        );
        assert!(!said.contains("unpack-objects"), "{said}");

        let refused = anyhow!("ssh: connect to host 127.0.0.1 port 33053: Connection refused")
            .context("fetching from /x in taste-x-vm");
        assert_eq!(
            super::plain_failure(None, &refused),
            "Personal's VM did not answer; the sync tries again when it does"
        );

        let unknown = anyhow!("git fetch: fatal: something new")
            .context("fetching from /var/home/core/taste/x/primary in taste-x-vm");
        assert_eq!(
            super::plain_failure(None, &unknown),
            "your folder could not get Personal's changes; the IDE log has the detail"
        );
    }

    #[test]
    fn podman_events_become_lines_only_when_they_say_something() {
        let died = r#"{"ContainerExitCode":137,"Name":"x","Status":"died","Type":"container"}"#;
        assert_eq!(
            super::podman_event_line(died).as_deref(),
            Some("[podman] container died — exit 137")
        );
        let exec = r#"{"Name":"x","Status":"exec","Type":"container"}"#;
        assert_eq!(super::podman_event_line(exec), None);
        let exec_ok = r#"{"ContainerExitCode":0,"Status":"exec_died","Type":"container"}"#;
        assert_eq!(super::podman_event_line(exec_ok), None);
        let exec_bad = r#"{"ContainerExitCode":2,"Status":"exec_died","Type":"container"}"#;
        assert!(super::podman_event_line(exec_bad).is_some());
        let system = r#"{"Status":"refresh","Type":"system"}"#;
        assert_eq!(super::podman_event_line(system), None);
    }

    /// A repo's private label is shared in a VM, and nothing else in the
    /// mount changes.
    /// What `ss` in the guest says is listening, on any address, is taken.
    #[test]
    fn ports_listening_in_the_vm_are_read_from_ss() {
        let ss = "LISTEN 0 4096 0.0.0.0:5355 0.0.0.0:*\n\
                  LISTEN 0 128 127.0.0.1:8080 0.0.0.0:*\n\
                  LISTEN 0 4096 127.0.0.53%lo:53 0.0.0.0:*\n\
                  LISTEN 0 128 [::]:22 [::]:*\n";
        let ports = super::listening_ports(ss);
        for port in [5355, 8080, 53, 22] {
            assert!(ports.contains(&port), "{port}: {ports:?}");
        }
        assert_eq!(ports.len(), 4);
    }

    /// A VM checkout's changes reach the panes while they are aimed at its
    /// environment, and not while they are aimed elsewhere.
    #[test]
    fn tree_events_reach_the_panes_only_while_they_watch() {
        let events = EventBus::new();
        let seen = events.subscribe();
        let watching = Arc::new(AtomicBool::new(false));
        let tree = TreeEvents::start(events.clone(), PathBuf::from("/c"), watching.clone());
        tree.saw("rename", "pulled.txt");
        std::thread::sleep(std::time::Duration::from_millis(600));
        assert!(seen.try_recv().is_err(), "published while nobody watched");
        watching.store(true, Ordering::SeqCst);
        tree.saw("rename", "pulled.txt");
        tree.saw("change", ".git/HEAD");
        std::thread::sleep(std::time::Duration::from_millis(600));
        let mut got = Vec::new();
        while let Ok(event) = seen.try_recv() {
            got.push(event);
        }
        assert!(
            got.iter().any(|e| matches!(e, Event::FileTreeChanged)),
            "{got:?}"
        );
        assert!(
            got.iter().any(|e| matches!(e, Event::GitStatusChanged)),
            "{got:?}"
        );
        assert!(got
            .iter()
            .any(|e| matches!(e, Event::FilesChanged(paths) if paths.iter().any(|p| p == Path::new("/c/pulled.txt")))));
    }

    #[test]
    fn a_repo_mounts_private_label_is_shared_in_a_vm() {
        assert_eq!(
            super::share_label_in_vm("source=/w,target=/workspaces/x,type=bind,Z"),
            "source=/w,target=/workspaces/x,type=bind,z"
        );
        assert_eq!(
            super::share_label_in_vm("type=bind,source=/w,target=/x,relabel=private,ro"),
            "type=bind,source=/w,target=/x,relabel=shared,ro"
        );
        assert_eq!(
            super::share_label_in_vm("type=volume,source=cargo,target=/home/dev/.cargo"),
            "type=volume,source=cargo,target=/home/dev/.cargo"
        );
    }

    /// The primary outranks agent environments on a contended VM: more CPU
    /// weight, a memory floor, and never the first the OOM killer takes.
    #[test]
    fn the_primary_outranks_agent_environments() {
        let grant = crate::config::Grant::DEFAULT;
        assert_eq!(
            super::priority_args(true, grant),
            ["--cpu-shares", "1024", "--memory-reservation", "4096m"]
        );
        assert_eq!(
            super::priority_args(false, grant),
            ["--cpu-shares", "256", "--oom-score-adj", "500"]
        );
    }

    /// A forwarded port whose number is taken on this machine is published
    /// on the nearest free number above it, said in the log, and
    /// remembered for the rows; a free one stays where the config put it.
    /// The label carries the pairs to an adopting IDE and back.
    /// A config's own port is Personal's: another environment publishes on
    /// the next number up even while it is free, and two environments
    /// choosing in turn never land on one number, before either container
    /// exists to say so.
    #[test]
    fn an_agents_environment_leaves_the_configs_port_to_personal() {
        let dir = tempfile::tempdir().unwrap();
        // A free number, and a few free above it, below the kernel's
        // ephemeral range (32768 up), where every test binding port 0 in
        // parallel lands: a number found free there was once taken before
        // Personal published.
        let port = (20_000..32_000)
            .step_by(97)
            .find(|p| (0..4).all(|i| port_is_free(p + i)))
            .unwrap();
        let config_path = dir.path().join("devcontainer.json");
        std::fs::write(
            &config_path,
            format!(r#"{{"image": "x", "forwardPorts": [{port}]}}"#),
        )
        .unwrap();
        let config = DevcontainerConfig::load(&config_path).unwrap();
        let agent = |id: &str| {
            make_env(
                dir.path(),
                EnvironmentIdentity::local_at(
                    dir.path(),
                    EnvironmentId::parse(id).unwrap(),
                    dir.path().to_path_buf(),
                ),
            )
        };
        let personal = make(dir.path()).publish_ports(&config, &Default::default());
        assert_eq!(personal, [(port, port)]);
        let first = agent("i-0901").publish_ports(&config, &Default::default());
        let second = agent("i-0902").publish_ports(&config, &Default::default());
        assert!(first[0].1 > port, "{first:?}");
        assert!(second[0].1 > port, "{second:?}");
        assert_ne!(first[0].1, second[0].1, "two environments, one port");
        // A port another container was made with counts as taken.
        let taken = std::collections::HashSet::from([first[0].1, second[0].1, port + 1]);
        let third = agent("i-0903").publish_ports(&config, &taken);
        assert!(
            !taken.contains(&third[0].1) && third[0].1 != port,
            "{third:?}"
        );
    }

    /// A workspace folder's variables are said as the spec has them: the
    /// opened folder's name, and this environment's checkout. Both a start
    /// and an adoption read the container's working directory through it.
    #[test]
    fn a_workspace_folders_variables_are_said() {
        let dir = tempfile::tempdir().unwrap();
        let sup = make(dir.path());
        let name = dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert_eq!(
            sup.expand_workspace_vars("/workspaces/${localWorkspaceFolderBasename}"),
            format!("/workspaces/{name}")
        );
        assert_eq!(
            sup.expand_workspace_vars("${localWorkspaceFolder}/sub"),
            format!("{}/sub", sup.checkout().path().display())
        );
        assert_eq!(sup.expand_workspace_vars("/workspace"), "/workspace");
    }

    #[test]
    fn a_taken_port_is_published_elsewhere_and_the_label_says_where() {
        let dir = tempfile::tempdir().unwrap();
        let sup = make(dir.path());
        // Hold one loopback port for the duration, so it reads as taken.
        let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let taken = held.local_addr().unwrap().port();
        let free = free_port().unwrap();
        let config_path = dir.path().join("devcontainer.json");
        std::fs::write(
            &config_path,
            format!(r#"{{"image": "x", "forwardPorts": [{taken}, {free}]}}"#),
        )
        .unwrap();
        let config = DevcontainerConfig::load(&config_path).unwrap();
        *sup.declared_ports.lock().unwrap() = config.ports();
        let published = sup.publish_ports(&config, &Default::default());
        let (moved, stayed) = if published[0].0 == taken {
            (published[0], published[1])
        } else {
            (published[1], published[0])
        };
        assert_ne!(moved.1, taken, "{published:?}");
        // The nearest free number above, not one from the kernel: every
        // number between the taken one and the one chosen is itself taken
        // (or is the other port this config forwards).
        assert!(moved.1 > taken, "{published:?}");
        assert!(moved.1 >= 1024);
        for skipped in (taken + 1)..moved.1 {
            assert!(
                skipped == free || !port_is_free(skipped),
                "{skipped} was free and nearer than {}",
                moved.1
            );
        }
        assert_eq!(stayed, (free, free), "{published:?}");
        let rows = sup.ports();
        let row = rows.iter().find(|spec| spec.port == taken).unwrap();
        assert_eq!(row.host, moved.1);
        assert!(row.moved());
        assert!(row.url().ends_with(&format!(":{}", moved.1)));
        assert!(!rows.iter().find(|spec| spec.port == free).unwrap().moved());
        assert!(sup
            .logs_tail(5)
            .iter()
            .any(|line| line.contains(&format!("port {taken} is in use"))));

        let label = ports_label(&published);
        assert_eq!(parse_ports_label(&label), published);
        assert!(parse_ports_label("").is_empty());
        assert!(parse_ports_label(crate::reconcile::label("<no value>")).is_empty());
    }

    /// One config's own ports are never each other's landing place: with
    /// 8000 taken and 8001 forwarded too, 8000 moves past 8001.
    #[test]
    fn a_moved_port_skips_the_numbers_its_own_config_forwards() {
        let dir = tempfile::tempdir().unwrap();
        let sup = make(dir.path());
        // Two adjacent free ports, the lower one then held.
        let (lower, upper) = loop {
            let a = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let p = a.local_addr().unwrap().port();
            if p < u16::MAX - 2 && port_is_free(p + 1) {
                break (a, p + 1);
            }
        };
        let taken = lower.local_addr().unwrap().port();
        let config_path = dir.path().join("devcontainer.json");
        std::fs::write(
            &config_path,
            format!(r#"{{"image": "x", "forwardPorts": [{taken}, {upper}]}}"#),
        )
        .unwrap();
        let config = DevcontainerConfig::load(&config_path).unwrap();
        let published = sup.publish_ports(&config, &Default::default());
        let host_of = |port: u16| published.iter().find(|(p, _)| *p == port).unwrap().1;
        assert_eq!(host_of(upper), upper, "{published:?}");
        assert!(host_of(taken) > upper, "{published:?}");
    }

    #[test]
    fn a_quiet_run_step_is_explained_once_and_then_timed() {
        let step = "STEP 2/5: RUN dnf install -y gcc";
        let first = super::quiet_note(step, 400, 20, 95, 1);
        assert!(
            first.starts_with("… STEP 2/5 has printed nothing for 20s"),
            "{first}"
        );
        assert!(first.contains("committing the layer"), "{first}");
        let second = super::quiet_note(step, 400, 40, 115, 2);
        assert_eq!(second, "… still STEP 2/5: quiet for 40s, 115s in total");
        // A RUN that never printed is not being committed yet.
        let silent = super::quiet_note(step, 0, 20, 20, 1);
        assert!(silent.contains("running without output"), "{silent}");
        // COPY has no command output to speak of.
        let copy = super::quiet_note("STEP 3/5: COPY . /src", 0, 20, 20, 1);
        assert!(copy.contains("copying into the layer"), "{copy}");
    }

    #[test]
    fn the_clock_follows_steps_and_the_commit_closes_the_silence() {
        let mut progress = super::BuildProgress::default();
        // Before any step, quiet means nothing.
        assert!(progress.quiet().is_none());
        assert!(progress.saw("STEP 1/2: FROM fedora:44").is_none());
        assert!(progress.saw("STEP 2/2: RUN dnf install -y gcc").is_none());
        assert!(progress.saw("Installing: gcc").is_none());
        assert!(progress.saw("Complete!").is_none());
        let note = progress.quiet().expect("a quiet note inside a step");
        assert!(note.contains("committing the layer"), "{note}");
        // The layer id lands: the note before it says the silence is over.
        let landed = progress
            .saw("--> a1b2c3d4e5f6")
            .expect("the commit closes the silence");
        assert!(landed.starts_with("… committed after"), "{landed}");
        // No commit was pending: no note.
        assert!(progress.saw("STEP 3/3: COPY . /src").is_none());
        assert!(progress.saw("--> 0f0f0f").is_none());
    }

    use super::*;

    /// A submodule's git directory is git's, wherever it is kept: the
    /// sync's own fetches into one are not an edit, and a branch moving in
    /// one is a ref move, not a working-tree change.
    #[test]
    fn a_submodules_git_directory_is_gits_wherever_it_is_kept() {
        for (path, expected) in [
            ("src/main.rs", None),
            ("ext/amutablectl/README.md", None),
            (".git", Some((false, ""))),
            (".git/refs/heads/main", Some((false, "refs/heads/main"))),
            (".git/modules/tpl/HEAD", Some((true, "tpl/HEAD"))),
            ("ext/amutablectl/.git/HEAD", Some((true, "HEAD"))),
            (
                "ext/amutablectl/.git/refs/taste/vm/main",
                Some((true, "refs/taste/vm/main")),
            ),
        ] {
            assert_eq!(git_part(path), expected, "{path}");
        }
        // What the sync writes into a submodule's git directory is not a
        // change; a commit or a fetch the user made there is.
        for inside in [
            "refs/taste/vm/main",
            "refs/taste/mirror/primary",
            "objects/ab/cdef",
            "index",
            "FETCH_HEAD",
            "logs/HEAD",
            "ext/tpl/logs/refs/heads/main",
        ] {
            assert!(!moves_a_ref(inside, true), "{inside}");
        }
        for inside in [
            "HEAD",
            "packed-refs",
            "refs/heads/main",
            "ext/tpl/HEAD",
            "tpl/refs/heads/x",
        ] {
            assert!(moves_a_ref(inside, false), "{inside}");
        }
        assert!(moves_a_ref("refs/remotes/origin/main", true));
        assert!(!moves_a_ref("refs/remotes/origin/main", false));
    }

    /// The startup page's line for a build: the step and its command, the
    /// step's latest line while it prints, and the layer being written
    /// once it has gone quiet.
    #[test]
    fn a_builds_detail_says_its_step_its_line_and_its_quiet() {
        let mut progress = BuildProgress::default();
        assert_eq!(progress.detail(), None);
        progress.saw("STEP 2/4: RUN microdnf install -y poppler-utils");
        assert_eq!(
            progress.detail().as_deref(),
            Some("Step 2 of 4: RUN microdnf install -y poppler-utils")
        );
        progress.saw("Installing: poppler-24.02.0-6.fc44.x86_64   100% |   1.2 MiB/s");
        assert_eq!(
            progress.detail().as_deref(),
            Some("Step 2 of 4 · Installing: poppler-24.02.0-6.fc44.x86_64 100% | 1.2 MiB/s")
        );
        progress.last_output = Some(std::time::Instant::now() - std::time::Duration::from_secs(45));
        assert!(progress
            .detail()
            .unwrap()
            .starts_with("Step 2 of 4 · writing the layer, quiet for 45s"));
    }

    fn make(root: &std::path::Path) -> Arc<Supervisor> {
        make_env(root, EnvironmentIdentity::primary(root))
    }

    /// The situation an agent is told is the one the environment is in,
    /// and it always ends in something to do: a status with no next step
    /// is a status the smallest model cannot act on.
    #[test]
    fn the_situation_names_the_next_call_in_every_state() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = make(dir.path());
        // Nothing built, nothing configured: write the config, then reload.
        let fresh = supervisor.situation();
        assert_eq!(fresh.mode, "safe");
        assert!(fresh.failure.is_none(), "{fresh:?}");
        assert_eq!(fresh.writable, "the whole checkout", "{fresh:?}");
        assert!(fresh.next.contains("devcontainer_reload"), "{fresh:?}");
        // A failed build is named, and the log is where to look.
        supervisor.set_state_for_tests(SupervisorState::Failed {
            message: "manifest unknown".into(),
        });
        let failed = supervisor.situation();
        assert_eq!(
            failed.failure.as_deref(),
            Some("the build failed: manifest unknown")
        );
        assert!(failed.next.contains("devcontainer_reload"), "{failed:?}");
        // Mid-build, the only thing to do is wait — and the situation says so
        // rather than sending the agent to repair a config still building.
        supervisor.set_state_for_tests(SupervisorState::Building);
        let building = supervisor.situation();
        assert!(building.next.contains("Wait"), "{building:?}");
        assert!(
            !building.next.contains("devcontainer_reload"),
            "{building:?}"
        );
    }

    /// The fleet view's disk column is only as honest as this walk: it must
    /// count nested files and must not follow a link out of the tree (which
    /// would charge an environment for a directory it does not own — or
    /// loop).
    #[test]
    fn a_checkout_is_measured_by_walking_it_without_following_links() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), vec![b'x'; 100]).unwrap();
        std::fs::create_dir_all(dir.path().join("nested/deep")).unwrap();
        std::fs::write(dir.path().join("nested/deep/b"), vec![b'y'; 250]).unwrap();
        assert_eq!(walk_checkout(dir.path(), false).apparent_bytes, 350);

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::fs::write(outside.path().join("huge"), vec![b'z'; 10_000]).unwrap();
            std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
            assert_eq!(
                walk_checkout(dir.path(), false).apparent_bytes,
                350,
                "a link is not this env's disk"
            );
        }
        // An unreadable path is zero, not a panic and not a refusal.
        assert_eq!(
            walk_checkout(&dir.path().join("no-such-dir"), false).apparent_bytes,
            0
        );
    }

    /// The folder's watch watches what can hold a change to carry, each
    /// directory alone: not a directory ignored whole, however deep, nor
    /// git's objects and logs; and a directory made later is watched when
    /// the walk is given it. A recursive watch followed a flatpak-builder's
    /// ignored cache until the user's every inotify watch was spent
    /// (2026-12-19).
    #[test]
    fn the_folder_watch_leaves_out_what_is_ignored_and_git_objects() {
        use notify::Watcher;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        taste_git::cli::Git::exactly(root, None)
            .run(&["init", "-q"])
            .unwrap();
        std::fs::write(
            root.join(".gitignore"),
            ".flatpak-builder
/out/
",
        )
        .unwrap();
        for made in [
            "src/app",
            ".flatpak-builder/cache/objects/54",
            ".flatpak-builder/build/deep/er",
            "out/x",
        ] {
            std::fs::create_dir_all(root.join(made)).unwrap();
        }
        let judge = ChangeJudge::for_folder(Some(root));
        let watcher = Arc::new(Mutex::new(
            notify::recommended_watcher(|_: notify::Result<notify::Event>| {}).unwrap(),
        ));
        let watches = taste_core::watcher::DirWatches::new("test");
        let weak = Arc::downgrade(&watcher);
        watch_folder_dirs(&weak, &watches, root, root.to_path_buf(), &judge);
        for watched in ["", "src", "src/app", ".git", ".git/refs", ".git/refs/heads"] {
            assert!(
                watches.watching(&root.join(watched)),
                "{watched} not watched"
            );
        }
        for left in [
            ".flatpak-builder",
            ".flatpak-builder/cache",
            "out",
            ".git/objects",
            ".git/hooks",
        ] {
            assert!(!watches.watching(&root.join(left)), "{left} watched");
        }
        // Made later, and given to the walk as the callback gives it.
        std::fs::create_dir_all(root.join("src/new/inner")).unwrap();
        watch_folder_dirs(&weak, &watches, root, root.join("src/new"), &judge);
        assert!(watches.watching(&root.join("src/new/inner")));
        std::fs::create_dir_all(root.join(".flatpak-builder/more")).unwrap();
        watch_folder_dirs(
            &weak,
            &watches,
            root,
            root.join(".flatpak-builder/more"),
            &judge,
        );
        assert!(!watches.watching(&root.join(".flatpak-builder/more")));
        // Every watch is notify's too: the watcher stops watching on unwatch.
        assert!(watcher.lock().unwrap().unwatch(&root.join("src")).is_ok());
    }

    /// The clone and its build output are one tree and two numbers, and the
    /// disk budget only ever weighs the first. `.gitignore` is what
    /// separates them — the project's own statement of which files are a
    /// cache nobody has to keep — and a pruned walk must not so much as
    /// descend into what it excludes: on this repository that side of the
    /// line is a hundred gigabytes, and walking it to subtract it would cost
    /// exactly as much as counting it.
    #[test]
    fn the_clone_is_what_git_does_not_ignore_and_a_pruned_walk_never_enters_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        taste_git::cli::Git::exactly(root, None)
            .run(&["init", "-q"])
            .unwrap();
        std::fs::write(root.join(".gitignore"), "target\n").unwrap();

        // What the repository costs before any of this test's files: `.git`
        // is real disk and is counted, and how much of it there is belongs
        // to git rather than to this assertion.
        let empty_whole = walk_checkout(root, false);
        let empty_clone = walk_checkout(root, true);

        std::fs::write(root.join("main.rs"), vec![b'x'; 4_096]).unwrap();
        std::fs::create_dir_all(root.join("target/debug/deps")).unwrap();
        std::fs::write(
            root.join("target/debug/deps/libtaste.rlib"),
            vec![b'z'; 200_000],
        )
        .unwrap();

        // Counting everything: the artifacts dominate, and the clone is the
        // small remainder the budget is a budget of.
        let whole = walk_checkout(root, false);
        assert!(!whole.pruned_ignored);
        assert_eq!(whole.apparent_bytes - empty_whole.apparent_bytes, 204_096);
        assert!(
            whole.on_disk_bytes > whole.clone_on_disk_bytes + 100_000,
            "the ignored build output is the bulk of the tree: {whole:?}"
        );

        // Pruning: `target/` is never descended into, so its bytes are
        // absent from every total rather than subtracted from one of them —
        // and the clone's own number is the same either way, which is what
        // makes the cheap walk answer the expensive walk's question.
        let clone = walk_checkout(root, true);
        assert!(clone.pruned_ignored);
        assert_eq!(clone.apparent_bytes - empty_clone.apparent_bytes, 4_096);
        assert_eq!(clone.on_disk_bytes, clone.clone_on_disk_bytes);
        assert_eq!(clone.clone_on_disk_bytes, whole.clone_on_disk_bytes);

        // Apparent and allocated are answers to different questions, and
        // which of them is larger is the filesystem's business — one that
        // allocates in blocks rounds every file up, one that compresses can
        // go the other way — so what is pinned here is only that the budget
        // reads the allocated number and that it is a real measurement.
        assert!(clone.on_disk_bytes > 0);
    }

    /// A directory that is not a checkout at all has no ignore rules to ask
    /// about, and neither has one whose repository is somebody else's: a
    /// stand-in workspace nested under another clone must be measured
    /// against its own `.gitignore` or against none, never against the
    /// ancestor's.
    #[test]
    fn a_tree_with_no_repository_of_its_own_ignores_nothing() {
        let outer = tempfile::tempdir().unwrap();
        taste_git::cli::Git::exactly(outer.path(), None)
            .run(&["init", "-q"])
            .unwrap();
        std::fs::write(outer.path().join(".gitignore"), "target\n").unwrap();
        let inner = outer.path().join("nested");
        std::fs::create_dir_all(inner.join("target")).unwrap();
        std::fs::write(inner.join("target/artifact"), vec![b'z'; 8_192]).unwrap();

        let walk = walk_checkout(&inner, true);
        assert_eq!(walk.apparent_bytes, 8_192);
        assert_eq!(
            walk.clone_on_disk_bytes, walk.on_disk_bytes,
            "the ancestor's rules are not this tree's: {walk:?}"
        );
    }

    #[test]
    fn disk_usage_says_when_part_of_the_footprint_is_unknown() {
        let complete = DiskUsage {
            checkout_bytes: 10,
            volume_bytes: 5,
            volumes_measured: 1,
            volumes_unmeasured: 0,
        };
        assert_eq!(complete.total_bytes(), 15);
        assert!(!complete.partial());
        assert!(DiskUsage {
            volumes_unmeasured: 1,
            ..complete
        }
        .partial());
    }

    /// A running container's row says how long it has been up as of
    /// when it is read, not as of when it was listed, and its grant beside
    /// that keeps the case it was written in.
    #[test]
    fn a_running_containers_uptime_moves_with_the_clock() {
        let row = ResourceInfo {
            kind: ResourceKind::Container,
            name: "taste-x-primary".into(),
            id: "abc".into(),
            status: "up less than a minute · 4.0 GiB granted".into(),
            up_since: Some(UpSince {
                started: 1_000,
                tail: "4.0 GiB granted".into(),
            }),
        };
        assert_eq!(
            row.status_at(1_000),
            "up less than a minute · 4.0 GiB granted"
        );
        assert_eq!(
            row.status_at(1_000 + 24 * 60),
            "up 24 minutes · 4.0 GiB granted"
        );
        assert_eq!(
            row.status_at(1_000 + 6 * 3600 + 5),
            "up 6 hours · 4.0 GiB granted"
        );
        assert_eq!(
            row.status_at(1_000 + 3 * 86400),
            "up 3 days · 4.0 GiB granted"
        );
        // A clock stepped back reads as just started, not as a negative.
        assert_eq!(
            row.status_at(900),
            "up less than a minute · 4.0 GiB granted"
        );
        assert_eq!(uptime(60), "1 minute");
        assert_eq!(uptime(3600), "1 hour");
        assert_eq!(uptime(47 * 3600), "47 hours");
    }

    fn make_env(_root: &std::path::Path, env: EnvironmentIdentity) -> Arc<Supervisor> {
        Supervisor::new_outside_container_for_tests(
            env,
            EventBus::new(),
            ExecContext::host_unsandboxed_for_tests(),
            crate::substrate::Substrate::host_for_tests(),
        )
    }

    /// Which states hold a container, stated on the predicate itself —
    /// because it answers a question with a cost attached: how many
    /// environments the orchestration cap counts
    /// ([`taste_core::environment::MAX_ORCHESTRATED_ENVIRONMENTS`]). A
    /// variant that drifted from one side to the other would move a
    /// container and a slot at once.
    #[test]
    fn a_container_up_or_on_its_way_is_the_machine_being_spent() {
        for state in [
            SupervisorState::Running {
                container_id: "abc".into(),
                change: None,
            },
            SupervisorState::Starting,
            SupervisorState::Building,
        ] {
            assert!(state.holds_a_container(), "{state:?}");
        }
        for state in [
            SupervisorState::Stopped,
            SupervisorState::NoConfig,
            SupervisorState::ConfigDetected,
            SupervisorState::Failed {
                message: "boom".into(),
            },
        ] {
            assert!(
                !state.holds_a_container(),
                "a clone on disk and nothing more: {state:?}"
            );
        }
    }

    fn env(slug: &str) -> EnvironmentId {
        EnvironmentId::parse(slug).unwrap()
    }

    /// A failed build is said with the failing command's own last line
    /// beside Compose's summary of the step, which has only its status.
    #[test]
    fn a_failed_compose_build_says_what_the_command_said() {
        assert_eq!(
            failure_words(
                "building at STEP \"RUN apt-key add k\": while running runtime: exit status 127",
                "/bin/sh: 1: apt-key: not found",
                true,
            ),
            "building at STEP \"RUN apt-key add k\": while running runtime: exit status 127 \
             — /bin/sh: 1: apt-key: not found"
        );
        // A reading's stdout is its answer, not a reason.
        assert_eq!(failure_words("no such file", "{", false), "no such file");
        assert_eq!(failure_words("", "only this", true), "only this");
    }

    /// A build that ran out of room says so first, from its error or its
    /// log, and nothing else does.
    #[test]
    fn a_build_out_of_room_says_the_disk_filled() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = make_env(
            dir.path(),
            EnvironmentIdentity::cloned(dir.path(), env("calm-1")),
        );
        let full = "writing blob: unpacking failed: open /usr/share/x.mo: no space left on device";
        assert_eq!(
            supervisor.space_note(full, &[]).as_deref(),
            Some("the VM's disk filled up")
        );
        assert!(supervisor
            .space_note("exit status 1", &[full.to_string()])
            .is_some());
        assert_eq!(supervisor.space_note("exit status 127", &[]), None);
    }

    /// While the folder's changes are on their way in, the situation says
    /// so, a file tool touching what has not landed gets a note, and the
    /// agent that was told is owed the word that it is done — once, and
    /// not at all by one that never heard.
    #[test]
    fn a_build_step_is_read_and_other_lines_are_not() {
        assert_eq!(build_step("STEP 3/9: RUN dnf install -y gcc"), Some((3, 9)));
        assert_eq!(build_step("[1/2] STEP 1/4: FROM x"), None);
        assert_eq!(build_step("--> Using cache 4c1d"), None);
        assert_eq!(
            beside_reason("podman build failed\n\nError: exit 1\n"),
            "Error: exit 1"
        );
    }

    #[test]
    fn the_agent_hears_of_a_build_beside_it_and_where_it_lands() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = make_env(
            dir.path(),
            EnvironmentIdentity::cloned(dir.path(), env("calm-1")),
        );
        assert_eq!(supervisor.building_beside(), None);
        // Only beside something that runs.
        let _ignored = supervisor.begin_beside(true);
        assert_eq!(supervisor.building_beside(), None);
        let running = |id: &str| SupervisorState::Running {
            container_id: id.into(),
            change: None,
        };
        supervisor.set_state(running("old"));
        supervisor.take_news();
        let guard = supervisor.begin_beside(true);
        assert_eq!(supervisor.building_beside(), Some(false));
        supervisor.beside_line("STEP 2/6: RUN dnf install -y gcc");
        supervisor.beside_line("Installing gcc");
        let said = supervisor.take_news();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("baseline environment") && said[0].contains("(step 2 of 6)"),
            "{}",
            said[0]
        );
        // Between turns, the switch is at once, and nothing more is said
        // until the agent has moved.
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(supervisor.wait_for_quiet());
        assert!(supervisor.take_news().is_empty());
        assert_eq!(supervisor.building_beside(), Some(true));
        // The swap: the state moves on, and the change with it.
        supervisor.set_state(SupervisorState::Building);
        drop(guard);
        supervisor.set_state(running("new"));
        supervisor.beside_landed(true);
        let said = supervisor.take_news();
        assert!(said[0].starts_with("You are now in the project's devcontainer"));
        assert_eq!(supervisor.building_beside(), None);
        assert_eq!(supervisor.change(), None);

        // A build that fails says so, and why, once, and stays failed.
        let guard = supervisor.begin_beside(false);
        supervisor.take_news();
        supervisor.beside_failed(&anyhow::anyhow!("podman build failed\nError: no such file"));
        supervisor.beside_failed(&anyhow::anyhow!("again"));
        drop(guard);
        let said = supervisor.take_news();
        assert_eq!(said.len(), 1);
        assert!(said[0].contains("Error: no such file"), "{}", said[0]);
        assert_eq!(supervisor.building_beside(), None);
        assert!(matches!(
            supervisor.change().map(|c| c.phase),
            Some(taste_core::event::ChangePhase::Failed { reason }) if reason.contains("no such file")
        ));
    }

    /// A build beside that ends with nothing said — an early return, a
    /// panic, a dropped future — is a failure, never a build left going
    /// with nothing behind it; one waiting for the network stays waiting.
    #[test]
    fn a_build_beside_that_stops_unsaid_is_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = make_env(
            dir.path(),
            EnvironmentIdentity::cloned(dir.path(), env("calm-1")),
        );
        supervisor.set_state(SupervisorState::Running {
            container_id: "c".into(),
            change: None,
        });
        drop(supervisor.begin_beside(true));
        let change = supervisor.change().expect("the change stays on the state");
        assert!(change.from_baseline);
        assert!(!change.in_progress());
        assert!(
            supervisor
                .logs_tail(10)
                .iter()
                .any(|l| l.contains("stopped before it finished")),
            "the log says why"
        );

        let guard = supervisor.begin_beside(false);
        assert!(
            supervisor.change().unwrap().in_progress(),
            "a new build replaces it"
        );
        *supervisor.offline.lock().unwrap() = Some("dial tcp: no route".into());
        supervisor.beside_failed(&anyhow::anyhow!("pull failed"));
        drop(guard);
        assert_eq!(
            supervisor.change().map(|c| c.phase),
            Some(taste_core::event::ChangePhase::Offline {
                line: "dial tcp: no route".into()
            })
        );
        assert_eq!(supervisor.building_beside(), Some(false));
    }

    #[test]
    fn a_built_image_waits_for_the_turn_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = make_env(
            dir.path(),
            EnvironmentIdentity::cloned(dir.path(), env("calm-1")),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        supervisor.set_state(SupervisorState::Running {
            container_id: "c".into(),
            change: None,
        });
        runtime.block_on(async {
            let _guard = supervisor.begin_beside(false);
            supervisor.set_turn_running(true);
            let waiting = {
                let supervisor = supervisor.clone();
                tokio::spawn(async move { supervisor.wait_for_quiet().await })
            };
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert!(!waiting.is_finished(), "switched in the middle of a turn");
            let said = supervisor.take_news();
            assert!(said.last().unwrap().contains("when your current turn ends"));
            supervisor.set_turn_running(false);
            tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
                .await
                .expect("the end of the turn did not release the switch")
                .unwrap();
        });
    }

    #[test]
    fn the_agent_hears_of_the_catch_up_and_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = make_env(
            dir.path(),
            EnvironmentIdentity::cloned(dir.path(), env("calm-1")),
        );
        assert_eq!(supervisor.situation().folder_sync, None);
        supervisor.begin_catch_up();
        let said = supervisor.situation().folder_sync.unwrap();
        assert!(
            said.starts_with("incomplete:") && said.contains("any file"),
            "{said}"
        );
        assert!(supervisor
            .catch_up_note_for(Path::new("src/main.rs"))
            .unwrap()
            .contains("has not finished"));
        {
            let mut catch_up = supervisor.catch_up.lock().unwrap();
            let catch_up = catch_up.as_mut().unwrap();
            catch_up.measured(vec![
                crate::catch_up::Repo {
                    path: PathBuf::new(),
                    units: 1.0,
                },
                crate::catch_up::Repo {
                    path: PathBuf::from("lib/tinyusb"),
                    units: 1.0,
                },
            ]);
            catch_up.said(
                "syncing the submodule lib/tinyusb (1 of 1)",
                std::time::Instant::now(),
            );
        }
        let said = supervisor.situation().folder_sync.unwrap();
        assert!(said.contains("under lib/tinyusb"), "{said}");
        assert_eq!(supervisor.catch_up_note_for(Path::new("src/main.rs")), None);
        assert!(supervisor
            .catch_up_note_for(Path::new("lib/tinyusb/src/usb.c"))
            .unwrap()
            .contains("is in lib/tinyusb"));
        assert!(supervisor.take_news().is_empty(), "nothing done yet");
        let seen = supervisor.events.subscribe();
        supervisor.land_catch_up();
        assert_eq!(supervisor.situation().folder_sync, None);
        // An agent that ended its turn to wait is sent it: its chat is
        // told the news is waiting, and can take it alone.
        let mut woke = false;
        while let Ok(event) = seen.try_recv() {
            woke |= matches!(event, Event::NewsWaiting { .. });
        }
        assert!(woke, "the chat was not told");
        assert!(supervisor.has_wake_news());
        assert_eq!(supervisor.take_wake_news().as_deref(), Some(CATCH_UP_DONE));
        assert!(!supervisor.has_wake_news());
        // Or it rides on the next result, once.
        supervisor.begin_catch_up();
        supervisor.catch_up_note_for(Path::new("src/main.rs"));
        supervisor.land_catch_up();
        assert_eq!(supervisor.take_news(), vec![CATCH_UP_DONE.to_string()]);
        assert!(supervisor.take_news().is_empty(), "said once");
        assert_eq!(supervisor.take_wake_news(), None);
        // Never told, owed nothing.
        supervisor.begin_catch_up();
        supervisor.land_catch_up();
        assert!(supervisor.take_news().is_empty());
    }

    /// One word per kind, the latest, and a withdrawn one is gone.
    #[test]
    fn news_keeps_the_latest_of_each_kind() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = make_env(
            dir.path(),
            EnvironmentIdentity::cloned(dir.path(), env("calm-1")),
        );
        supervisor.post_news("build", "building, step 2 of 9");
        supervisor.post_news(NEWS_CATCH_UP, CATCH_UP_DONE);
        supervisor.post_news("build", "building, step 5 of 9");
        assert_eq!(
            supervisor.take_news(),
            vec![
                CATCH_UP_DONE.to_string(),
                "building, step 5 of 9".to_string()
            ]
        );
        supervisor.post_news("build", "building");
        supervisor.withdraw_news("build");
        assert!(supervisor.take_news().is_empty());
    }

    #[test]
    fn a_few_paths_and_how_many_more() {
        let paths = |n: usize| -> Vec<PathBuf> {
            (0..n).map(|i| PathBuf::from(format!("lib/{i}"))).collect()
        };
        assert_eq!(some_paths(&paths(1)), "lib/0");
        assert_eq!(some_paths(&paths(2)), "lib/0 and lib/1");
        assert_eq!(some_paths(&paths(3)), "lib/0, lib/1, and lib/2");
        assert_eq!(
            some_paths(&paths(8)),
            "lib/0, lib/1, lib/2, lib/3, lib/4, and 3 more"
        );
    }

    /// The situation says the project names no author only once a carry
    /// has found none: not before anything looked, and not once one is
    /// named.
    #[test]
    fn the_situation_says_when_the_project_names_no_author() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = make_env(
            dir.path(),
            EnvironmentIdentity::cloned(dir.path(), env("calm-1")),
        );
        assert_eq!(supervisor.situation().author, None);
        *supervisor.authorless.lock().unwrap() = Some(true);
        assert_eq!(supervisor.situation().author, Some(NO_AUTHOR));
        *supervisor.authorless.lock().unwrap() = Some(false);
        assert_eq!(supervisor.situation().author, None);
    }

    /// The project's author goes into a checkout by `git config` run where
    /// the files service runs commands, needing no container: written once,
    /// and left alone when the checkout already names it.
    #[test]
    fn the_project_author_is_carried_without_a_container() {
        let dir = tempfile::tempdir().unwrap();
        let ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let identity = taste_git::GitIdentity {
            name: "Ada Example".into(),
            email: "ada@example.com".into(),
        };
        let files = taste_core::files::Files::Local;
        assert_eq!(carry_identity(&files, dir.path(), &identity), Ok(true));
        let local = |key: &str| {
            taste_git::cli::Git::exactly(dir.path(), None)
                .text(&["config", "--local", key])
                .unwrap()
        };
        assert_eq!(local("user.name"), "Ada Example");
        assert_eq!(local("user.email"), "ada@example.com");
        assert_eq!(carry_identity(&files, dir.path(), &identity), Ok(false));
    }

    fn write_config(root: &std::path::Path) {
        let dc = root.join(".devcontainer");
        std::fs::create_dir_all(&dc).unwrap();
        std::fs::write(
            dc.join("devcontainer.json"),
            r#"{"image": "registry.example/img:1"}"#,
        )
        .unwrap();
    }

    /// The top of the ladder: a project config that parses, validates and
    /// passes the security validator is what runs. The baseline exists for
    /// when that is not true, not as something to prefer.
    #[test]
    fn a_healthy_project_config_is_what_runs() {
        let dir = tempfile::tempdir().unwrap();
        let sup = make(dir.path());
        write_config(dir.path());

        let resolved = sup.resolve_config().unwrap();
        assert_eq!(resolved.authority, ConfigAuthority::Project);
        assert_eq!(
            resolved.config.image.as_deref(),
            Some("registry.example/img:1")
        );
        assert!(resolved.reason.is_none(), "nothing to explain");
    }

    /// A clone is made from a commit, so a config the user wrote and did
    /// not commit is exactly what it lacks — and the row, the tool, and the
    /// orientation all say so instead of an unexplained "safe mode".
    #[test]
    fn a_clone_missing_the_uncommitted_main_config_says_why() {
        let main = tempfile::tempdir().unwrap();
        write_config(main.path());
        let clone_root = tempfile::tempdir().unwrap();
        let clone = make_env(
            main.path(),
            EnvironmentIdentity::local_at(
                main.path(),
                EnvironmentId::parse("i-0001").unwrap(),
                clone_root.path().to_path_buf(),
            ),
        );
        let resolved = clone.resolve_config().unwrap();
        assert_eq!(resolved.authority, ConfigAuthority::Baseline);
        let reason = resolved.reason.expect("the missing config is explained");
        assert!(reason.contains("not committed"), "{reason}");
        let situation = clone.situation();
        assert!(
            situation.next.contains("commit .devcontainer/"),
            "{situation:?}"
        );
        assert!(situation.next.contains("update_from_main"), "{situation:?}");
        // The primary with no config at all is still not a fault.
        let bare = tempfile::tempdir().unwrap();
        assert!(make(bare.path()).resolve_config().unwrap().reason.is_none());
    }

    /// The middle rung, reached three ways. Each of these used to be a
    /// workspace where nothing could run; each is now a baseline container.
    #[test]
    fn absent_malformed_and_refused_configs_all_fall_to_the_baseline() {
        // (a) No config at all — the commonest case, and not an error.
        let dir = tempfile::tempdir().unwrap();
        let sup = make(dir.path());
        let resolved = sup.resolve_config().unwrap();
        assert_eq!(resolved.authority, ConfigAuthority::Baseline);
        assert!(
            resolved.reason.is_none(),
            "having no devcontainer is not a fault to report"
        );

        // (b) Present but unparseable. The agent is mid-edit; the
        // environment should still come up so it can finish the edit.
        let dir = tempfile::tempdir().unwrap();
        let sup = make(dir.path());
        let dc = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&dc).unwrap();
        std::fs::write(dc.join("devcontainer.json"), "{ this is not json").unwrap();
        let resolved = sup.resolve_config().unwrap();
        assert_eq!(resolved.authority, ConfigAuthority::Baseline);
        assert!(
            resolved
                .reason
                .is_some_and(|r| r.contains("could not be read")),
            "the log should say why"
        );

        // (c) Parses, but names neither an image nor a dockerfile.
        let dir = tempfile::tempdir().unwrap();
        let sup = make(dir.path());
        let dc = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&dc).unwrap();
        std::fs::write(dc.join("devcontainer.json"), r#"{"name": "empty"}"#).unwrap();
        let resolved = sup.resolve_config().unwrap();
        assert_eq!(resolved.authority, ConfigAuthority::Baseline);
        assert!(resolved.reason.is_some_and(|r| r.contains("not usable")));
    }

    /// A repo config that tries to reach outside the workspace is refused
    /// exactly as it was before the baseline existed — it does not get to
    /// *replace* the baseline, and the reason is reported rather than
    /// swallowed. The untrusted-repo gate runs before the rung is chosen.
    /// The probe's reports as the guest printed them (2026-09-23), each to
    /// the remedy measured for it.
    #[test]
    fn a_nesting_report_names_its_remedy() {
        let caps = nesting_gap(
            "userns Error: cannot set up namespace using \"/usr/bin/newuidmap\": should have \
             setuid or have filecaps setuid: exit status 1",
        );
        assert!(
            caps.contains("setcap cap_setuid+ep /usr/bin/newuidmap"),
            "{caps}"
        );
        let ids = nesting_gap(
            "userns time=\"…\" level=error msg=\"running `/usr/bin/newuidmap 13 0 1000 1 1 \
             524288 65536`: newuidmap: write to uid_map failed: Operation not permitted\"",
        );
        assert!(ids.contains("/etc/subuid"), "{ids}");
        let fuse = nesting_gap(&format!(
            "storage Error: mounting new container: {}: using mount program \
             /usr/bin/fuse-overlayfs: fuse: device /dev/fuse not found. Kernel module not loaded?",
            "x".repeat(400)
        ));
        assert!(fuse.contains("install fuse-overlayfs"), "{fuse}");
        assert!(
            fuse.contains("/dev/fuse not found"),
            "the cause survives the cut: {fuse}"
        );
        assert!(fuse.len() < 500, "{fuse}");
        assert!(nesting_gap("missing podman").contains("install podman"));
        let tun = nesting_gap("run Error: pasta failed with exit code 1:");
        assert!(tun.contains("/dev/net/tun"), "{tun}");
        let uts = nesting_gap(
            "run Error: crun: sethostname: Operation not permitted: OCI permission denied",
        );
        assert!(uts.contains("CAP_SYS_ADMIN"), "{uts}");
    }

    #[test]
    fn a_config_the_validator_refuses_does_not_become_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let sup = make(dir.path());
        let dc = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&dc).unwrap();
        std::fs::write(
            dc.join("devcontainer.json"),
            r#"{"image": "img", "runArgs": ["--privileged", "--security-opt=seccomp=unconfined"]}"#,
        )
        .unwrap();

        let resolved = sup.resolve_config().unwrap();
        assert_eq!(resolved.authority, ConfigAuthority::Baseline);
        let reason = resolved.reason.expect("a refusal is worth explaining");
        assert!(reason.contains("refused"), "{reason}");
        assert!(reason.contains("security-opt"), "{reason}");
    }

    /// A refetched config mirror is swapped in only when it differs from
    /// the one in place: any file's bytes, a file more or less, a file
    /// turned folder.
    #[test]
    fn a_mirror_is_the_same_only_when_every_file_is() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        for side in [&a, &b] {
            std::fs::create_dir_all(side.join(".devcontainer/sub")).unwrap();
            std::fs::write(side.join(".devcontainer/devcontainer.json"), "{}").unwrap();
            std::fs::write(side.join(".devcontainer/sub/x"), "x").unwrap();
        }
        assert!(same_tree(&a, &b));
        std::fs::write(b.join(".devcontainer/sub/x"), "y").unwrap();
        assert!(!same_tree(&a, &b), "a file's bytes");
        std::fs::write(b.join(".devcontainer/sub/x"), "x").unwrap();
        std::fs::write(b.join(".devcontainer/Containerfile"), "FROM x").unwrap();
        assert!(!same_tree(&a, &b), "a file more");
        std::fs::remove_file(b.join(".devcontainer/Containerfile")).unwrap();
        std::fs::remove_file(b.join(".devcontainer/sub/x")).unwrap();
        std::fs::create_dir(b.join(".devcontainer/sub/x")).unwrap();
        assert!(!same_tree(&a, &b), "a file turned folder");
        assert!(!same_tree(&a, &dir.path().join("missing")));
        assert!(same_tree(
            &dir.path().join("missing"),
            &dir.path().join("gone")
        ));
    }

    /// While its VM's files service is still connecting, an environment's
    /// config is not judged: the last copy of it stays, and nothing says it
    /// was passed over — not "not committed", which is what reading an
    /// unreachable checkout as an empty one claimed.
    #[test]
    fn a_config_that_cannot_be_reached_yet_is_not_called_missing() {
        let dir = tempfile::tempdir().unwrap();
        let main_dc = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&main_dc).unwrap();
        std::fs::write(main_dc.join("devcontainer.json"), r#"{"image": "img"}"#).unwrap();
        let identity = EnvironmentIdentity {
            id: EnvironmentId::parse("i-0001").unwrap(),
            workspace_root: dir.path().to_path_buf(),
            checkout: Checkout::Remote {
                vm: "taste-x".into(),
                path: PathBuf::from("/var/home/core/taste/x/i-0001"),
            },
            peer: dir.path().join("peer"),
        };
        let remote = make_env(dir.path(), identity);
        assert!(!remote.files().is_connected());
        let seen = remote.events.subscribe();
        let kept = remote.config_root().join(".devcontainer/devcontainer.json");
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(&kept, r#"{"image": "img"}"#).unwrap();

        remote.resolve_config().unwrap();
        assert!(kept.exists(), "the last copy was wiped");
        assert_eq!(remote.config_passed_over(), None);
        while let Ok(event) = seen.try_recv() {
            assert!(!matches!(event, Event::Toast(_)), "{event:?}");
        }
    }

    /// In a VM the binds carry the shared label, so the keeper — another
    /// container over the same files — can still read and remove them.
    #[test]
    fn a_checkout_in_a_vm_is_bound_with_the_shared_label() {
        let dir = tempfile::tempdir().unwrap();
        let identity = EnvironmentIdentity {
            id: EnvironmentId::parse("i-0001").unwrap(),
            workspace_root: dir.path().to_path_buf(),
            checkout: Checkout::Remote {
                vm: "taste-x".into(),
                path: PathBuf::from("/var/home/core/taste/x/i-0001"),
            },
            peer: dir.path().to_path_buf(),
        };
        let remote = make_env(dir.path(), identity);
        let config =
            crate::baseline::ensure_baseline_config_in(&dir.path().join("baseline")).unwrap();
        let mounts = remote.ide_mounts(&config).join(" ");
        assert!(
            mounts.contains("/var/home/core/taste/x/i-0001:/var/home/core/taste/x/i-0001:z"),
            "{mounts}"
        );
        assert!(!mounts.contains(":Z"), "no private label in a VM: {mounts}");
        assert_eq!(workspace_bind_flags(true), "z");
        assert_eq!(workspace_bind_flags(false), "Z");
    }

    /// The checkout is writable under the baseline as under the project's
    /// own config — on BOTH binds, and with no config bind over it, since
    /// nothing is read-only for one to punch through.
    #[test]
    fn the_baseline_mounts_the_checkout_writable_on_every_bind() {
        let dir = tempfile::tempdir().unwrap();
        let sup = make(dir.path());
        let config =
            crate::baseline::ensure_baseline_config_in(&tempfile::tempdir().unwrap().keep())
                .unwrap();
        let mounts = sup.ide_mounts(&config).join(" ");
        let host_path = dir.path().display().to_string();
        assert!(
            mounts.contains(&format!("{host_path}:{host_path}:Z")) && !mounts.contains("ro,"),
            "{mounts}"
        );
        assert!(!mounts.contains("/.devcontainer:"), "{mounts}");
    }

    /// A project image that would not build or pull is passed over for the
    /// baseline, with podman's reason, until the config builds a different
    /// image — which is a new attempt.
    /// A failed build keeps its own lines for the repair, whatever the
    /// baseline writes after it, and the reason says podman's error rather
    /// than only its exit status.
    #[test]
    fn a_failed_build_keeps_its_own_log_and_names_podmans_error() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("devcontainer.json"),
            r#"{"image": "example.invalid/php:nope"}"#,
        )
        .unwrap();
        let sup = make(dir.path());
        sup.log("STEP 2/3: RUN dnf install -y gti");
        sup.log("Error: building at STEP \"RUN dnf install -y gti\": exit status 1");
        let config = DevcontainerConfig::discover(dir.path()).unwrap().unwrap();
        sup.remember_build_failure(
            &config,
            &anyhow::anyhow!("podman build failed: exit status: 1"),
        );
        for n in 0..200 {
            sup.log(format!("the baseline's build, line {n}"));
        }
        let kept = sup.failed_build_log().expect("the failure's log is kept");
        assert!(
            kept.last().unwrap().starts_with("Error: building at STEP"),
            "{kept:?}"
        );
        assert!(!kept.iter().any(|line| line.contains("baseline")));
        let (_, reason) = sup.resolve_authority();
        assert!(
            reason.as_deref().is_some_and(|r| r.contains("gti")),
            "{reason:?}"
        );
    }

    #[test]
    fn a_failed_image_is_passed_over_until_the_config_moves() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("devcontainer.json");
        std::fs::write(&config_path, r#"{"image": "example.invalid/php:nope"}"#).unwrap();
        let sup = make(dir.path());
        let (authority, _) = sup.resolve_authority();
        assert_eq!(authority, ConfigAuthority::Project);

        let config = DevcontainerConfig::discover(dir.path()).unwrap().unwrap();
        sup.remember_build_failure(
            &config,
            &anyhow::anyhow!("podman pull failed: exit status: 125"),
        );
        let (authority, reason) = sup.resolve_authority();
        assert_eq!(authority, ConfigAuthority::Baseline);
        assert!(
            reason
                .as_deref()
                .is_some_and(|r| r.contains("exit status: 125")),
            "{reason:?}"
        );

        // Same files, still passed over; any edit — here one that leaves
        // the image alone — is a new attempt.
        assert_eq!(sup.resolve_authority().0, ConfigAuthority::Baseline);
        std::fs::write(
            &config_path,
            r#"{"image": "example.invalid/php:nope", "forwardPorts": [8000]}"#,
        )
        .unwrap();
        assert_eq!(sup.resolve_authority().0, ConfigAuthority::Project);
        assert!(sup.build_failed.lock().unwrap().is_none());
    }

    /// A non-root container user gets the host user mapped onto it; root,
    /// or a config with its own userns, gets nothing added.
    #[test]
    fn the_host_user_is_mapped_onto_a_non_root_container_user() {
        assert_eq!(
            keep_id_flag(&[], 1000, 1000).as_deref(),
            Some("--userns=keep-id:uid=1000,gid=1000")
        );
        assert_eq!(keep_id_flag(&[], 0, 0), None);
        assert_eq!(
            keep_id_flag(&["--userns=keep-id".to_string()], 1000, 1000),
            None
        );
        assert_eq!(
            keep_id_flag(
                &["--init".to_string(), "--userns=host".to_string()],
                1000,
                1000
            ),
            None
        );
    }

    /// The agent's two invariants must hold in the baseline exactly as they
    /// do in a project devcontainer, or `session/load` loses the
    /// conversation the moment a user repairs their config and reloads.
    /// This is the property the whole relocation design rests on.
    #[test]
    fn the_baseline_preserves_the_cwd_and_home_invariants() {
        let dir = tempfile::tempdir().unwrap();
        let sup = make(dir.path());
        let config =
            crate::baseline::ensure_baseline_config_in(&tempfile::tempdir().unwrap().keep())
                .unwrap();
        let host_path = dir.path().display().to_string();

        for authority in [ConfigAuthority::Project, ConfigAuthority::Baseline] {
            let mounts = sup.ide_mounts(&config).join(" ");
            // cwd: the checkout at its REAL host path, both topologies.
            assert!(
                mounts.contains(&format!("{host_path}:{host_path}")),
                "{authority:?} must bind the checkout at its host path: {mounts}"
            );
            // HOME: this environment's own volume, at the one path.
            assert!(
                mounts.contains(&format!(
                    "{}:{}",
                    environment::env_home_volume(dir.path(), &EnvironmentId::primary()),
                    taste_core::policy::AGENT_HOME_IN_DEVCONTAINER
                )),
                "{authority:?} must mount this environment's agent home: {mounts}"
            );
        }
    }

    #[test]
    fn recheck_walks_noconfig_to_configdetected() {
        let dir = tempfile::tempdir().unwrap();
        let sup = make(dir.path());
        sup.recheck().unwrap();
        assert_eq!(sup.state(), SupervisorState::NoConfig);

        write_config(dir.path());
        sup.recheck().unwrap();
        assert_eq!(sup.state(), SupervisorState::ConfigDetected);
        assert!(!sup.pending_changes());
    }

    /// A move is said as its state from start to end: the container's
    /// stop and a recheck along the way do not show it at rest, each step
    /// says itself, and the end puts back what it was — or, with a start
    /// to follow, leaves the state to that start.
    #[test]
    fn a_move_is_preparing_from_start_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let sup = make(dir.path());
        let running = SupervisorState::Running {
            container_id: "abc".into(),
            change: None,
        };
        sup.set_state_for_tests(running.clone());
        sup.begin_move("moving: saving its uncommitted work");
        assert!(sup.is_moving());
        sup.set_state_for_tests(SupervisorState::Stopped);
        let _ = sup.recheck();
        assert_eq!(
            sup.state(),
            SupervisorState::Preparing {
                what: "moving: saving its uncommitted work".into()
            }
        );
        sup.move_step("moving: placing its checkout");
        assert_eq!(
            sup.state(),
            SupervisorState::Preparing {
                what: "moving: placing its checkout".into()
            }
        );
        sup.end_move(false);
        assert!(!sup.is_moving());
        assert_eq!(sup.state(), running);

        sup.begin_move("moving: placing its checkout");
        sup.end_move(true);
        assert!(matches!(sup.state(), SupervisorState::Preparing { .. }));
        sup.set_state_for_tests(SupervisorState::Building);
        assert_eq!(sup.state(), SupervisorState::Building, "the start says");
    }

    /// A checkout with no config, left in Preparing by the startup's
    /// stages, is checked back to NoConfig — the state the window brings
    /// the baseline up on — rather than staying in "placing the checkout"
    /// with nothing ever told.
    #[test]
    fn recheck_ends_the_stages_when_there_is_no_config() {
        let dir = tempfile::tempdir().unwrap();
        let sup = make(dir.path());
        sup.announce_preparing("placing the checkout in the VM");
        assert!(matches!(sup.state(), SupervisorState::Preparing { .. }));
        sup.recheck().unwrap();
        assert_eq!(sup.state(), SupervisorState::NoConfig);
    }

    /// Staging is what makes the context ours: a directory validated at
    /// parse can be a symlink by the time podman reads it, and the config
    /// scope is the one thing an agent may write in either mode.
    #[test]
    fn staging_copies_the_context_and_refuses_symlinks() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Containerfile"), "FROM scratch\n").unwrap();
        std::fs::create_dir(source.path().join("scripts")).unwrap();
        std::fs::write(source.path().join("scripts/setup.sh"), "echo hi\n").unwrap();

        let staged = stage_build_context(source.path(), "taste-test-ctx").unwrap();
        assert_eq!(
            std::fs::read_to_string(staged.join("Containerfile")).unwrap(),
            "FROM scratch\n"
        );
        assert!(
            staged.join("scripts/setup.sh").is_file(),
            "nested files come too"
        );

        // The escape a lexical check misses, and the reason staging exists.
        std::os::unix::fs::symlink("/etc", source.path().join("escape")).unwrap();
        let error = stage_build_context(source.path(), "taste-test-ctx")
            .unwrap_err()
            .to_string();
        assert!(error.contains("symlinks are not allowed"), "{error}");

        let _ = std::fs::remove_dir_all(staging_root().join("taste-test-ctx"));
    }

    /// Restaged every build: yesterday files must not ride along into
    /// today image.
    #[test]
    fn staging_is_fresh_each_time() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Containerfile"), "FROM scratch\n").unwrap();
        let staged = stage_build_context(source.path(), "taste-test-fresh").unwrap();
        std::fs::write(staged.join("leftover"), "stale").unwrap();
        let staged = stage_build_context(source.path(), "taste-test-fresh").unwrap();
        assert!(!staged.join("leftover").exists());
        let _ = std::fs::remove_dir_all(staging_root().join("taste-test-fresh"));
    }

    /// Everything a relocated agent reaches the IDE through has to be in
    /// the container, and each of these is load-bearing: the checkout at
    /// its HOST path (so the adapter's history key does not move), the
    /// per-environment home volume (so the history survives a rebuild),
    /// the MCP socket (so it has tools), and the auth proxy socket (so it
    /// can pay for a turn from inside its own network namespace).
    #[test]
    fn the_ide_mounts_carry_everything_a_relocated_agent_needs() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let sup = make(dir.path());
        let config = DevcontainerConfig::discover(dir.path()).unwrap().unwrap();
        let mounts = sup.ide_mounts(&config).join(" ");

        let root = dir.path().display().to_string();
        assert!(mounts.contains(&format!("{root}:{root}:Z")), "{mounts}");
        assert!(
            mounts.contains(&format!(
                "{}:{}",
                environment::env_home_volume(dir.path(), sup.id()),
                taste_core::policy::AGENT_HOME_IN_DEVCONTAINER
            )),
            "{mounts}"
        );
        // And nothing else. The repo's own container gets ONE host path —
        // its checkout — plus volumes the IDE named. No IDE socket rides in
        // any more: a confined container may not dial one the unconfined
        // IDE bound, so the endpoints moved inside (see `crate::channel`),
        // and a mount that cannot be used is a mount that should not exist.
        assert!(!mounts.contains(".sock"), "{mounts}");
    }

    /// The hash covers the IDE's own mounts, so changing the set makes every
    /// running container stale by itself rather than by anyone remembering
    /// to say so — which is what carries containers across the move to the
    /// environment channel.
    #[test]
    fn the_ide_mounts_are_hashed_like_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let sup = make(dir.path());
        let config = DevcontainerConfig::discover(dir.path()).unwrap().unwrap();
        let full = config_hash(&config, &sup.ide_mounts(&config)).unwrap();
        let without: Vec<String> = sup
            .ide_mounts(&config)
            .into_iter()
            .filter(|m| !m.contains(&environment::env_home_volume(dir.path(), sup.id())))
            .collect();
        assert_ne!(full, config_hash(&config, &without).unwrap());
    }

    /// Relocation needs somewhere to point an agent, and there is nowhere
    /// until a container is up and its agent host has bound. Guessing an
    /// address here would produce the failure this whole batch exists to
    /// remove: an agent that starts fine and has no tools.
    /// A connection to a relayed port is held for the activation hook,
    /// given the container's port, and then joined to the tunnel's socket.
    #[tokio::test]
    async fn a_relayed_connection_is_activated_then_joined_to_the_tunnel() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        static ASKED: tracing_mutex::stdsync::Mutex<Vec<(String, u16)>> =
            tracing_mutex::stdsync::Mutex::new(Vec::new());
        crate::activation::set(std::sync::Arc::new(|env, port| {
            Box::pin(async move {
                ASKED.lock().unwrap().push((env.to_string(), port));
            })
        }));
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("port.sock");
        // The tunnel's end: an echo.
        let tunnel = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = tunnel.accept().await {
                tokio::spawn(async move {
                    let (mut read, mut write) = stream.split();
                    let _ = tokio::io::copy(&mut read, &mut write).await;
                });
            }
        });
        let host = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        tokio::spawn(relay_port(
            EnvironmentId::parse("i-relay").unwrap(),
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            host,
            3000,
            socket,
        ));
        let mut client = loop {
            match tokio::net::TcpStream::connect(("127.0.0.1", host)).await {
                Ok(client) => break client,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            }
        };
        client.write_all(b"ping").await.unwrap();
        let mut echoed = [0u8; 4];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ping");
        assert!(ASKED
            .lock()
            .unwrap()
            .contains(&("i-relay".to_string(), 3000)));
    }

    /// A port another process holds is waited for past the first quick
    /// tries, and taken when it is let go: a relay that gave up after three
    /// seconds left bandit's 8080 refused for good while the keeper the
    /// returning window had asked to stop drained (2026-12-10).
    #[tokio::test]
    async fn a_held_port_is_relayed_once_its_holder_lets_go() {
        // Whether the relay listens is the question; what it carries is
        // `a_relayed_connection_is_activated_then_joined_to_the_tunnel`'s.
        let dir = tempfile::tempdir().unwrap();
        let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = holder.local_addr().unwrap().port();
        let relay = tokio::spawn(relay_port(
            EnvironmentId::parse("i-held").unwrap(),
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            host,
            3000,
            dir.path().join("port.sock"),
        ));
        tokio::time::sleep(std::time::Duration::from_millis(4500)).await;
        assert!(!relay.is_finished(), "the relay gave up on a held port");
        drop(holder);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::net::TcpStream::connect(("127.0.0.1", host))
            .await
            .is_err()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the port was never taken"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(!relay.is_finished(), "the relay ended instead of listening");
        relay.abort();
    }

    /// A start of an environment that is running leaves it running: no
    /// reload is asked of podman, and the log says why. Two starts asked at
    /// once each rebuilt it, the second replacing the container the first
    /// had just started, with the agent in it (2026-10-24).
    #[tokio::test]
    async fn a_start_leaves_a_running_environment_alone() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let sup = make(dir.path());
        sup.set_state(SupervisorState::Running {
            container_id: "deadbeef".into(),
            change: None,
        });
        sup.start().await.unwrap();
        assert_eq!(
            sup.state(),
            SupervisorState::Running {
                container_id: "deadbeef".into(),
                change: None
            }
        );
        let log = sup.logs_tail(5).join("\n");
        assert!(log.contains("already running (deadbeef)"), "{log}");
        assert!(!log.contains("reload requested"), "{log}");
    }

    #[test]
    fn there_is_no_channel_address_without_a_channel() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let sup = make(dir.path());
        assert_eq!(sup.channel_paths(), None);
    }

    /// ...and the channel cannot even be attempted without a container, or
    /// without the IDE having said what it serves.
    #[tokio::test]
    async fn a_channel_needs_a_container_and_something_to_serve() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let sup = make(dir.path());
        let refusal = sup.ensure_channel().await.err().unwrap().to_string();
        assert!(refusal.contains("no container running"), "{refusal}");

        sup.set_state(SupervisorState::Running {
            container_id: "deadbeef".into(),
            change: None,
        });
        let refusal = sup.ensure_channel().await.err().unwrap().to_string();
        assert!(refusal.contains("has not wired"), "{refusal}");
    }

    /// A VM the disk guard paused answers nothing: its channel is refused
    /// at once with the pause's reason, and its container is not asked
    /// whether it can host an agent until the VM goes on.
    #[tokio::test]
    async fn a_paused_vm_is_refused_at_once_with_why() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let sup = make(dir.path());
        sup.set_state(SupervisorState::Running {
            container_id: "deadbeef".into(),
            change: None,
        });
        sup.set_vm_paused(Some("frozen for the disk".into()));
        let refusal = sup.ensure_channel().await.err().unwrap().to_string();
        assert_eq!(refusal, "its VM is paused: frozen for the disk");
        assert_eq!(sup.probe_agent_hosting().await, AgentHosting::Unknown);
        sup.set_vm_paused(None);
        let refusal = sup.ensure_channel().await.err().unwrap().to_string();
        assert!(refusal.contains("has not wired"), "{refusal}");
    }

    /// ...but the start-time probe is not who that check is for.
    ///
    /// [`Supervisor::start`] probes the container it has just started
    /// *before* publishing `Running`, so a channel that asks the published
    /// state refuses the very container being probed. That refusal was not
    /// a transient miss: `probe_container` latches it as
    /// `AgentHosting::No` for the life of the container, and the reason it
    /// carries — "cannot reach the IDE through its environment channel
    /// (environment X has no container running)" — then surfaces in the
    /// chat as "agent not relocated", about an environment that is up.
    #[tokio::test]
    async fn the_start_time_probe_is_not_refused_for_being_unannounced() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let sup = make(dir.path());
        // Exactly `start`'s position: the container is up, and its state
        // has not been announced yet.
        assert!(!matches!(sup.state(), SupervisorState::Running { .. }));
        let refusal = sup.open_channel().await.err().unwrap().to_string();
        assert!(
            !refusal.contains("no container running"),
            "the start-time probe must not refuse its own container: {refusal}"
        );
        // It gets as far as the next real question, which is as far as a
        // test without podman can follow it.
        assert!(refusal.contains("has not wired"), "{refusal}");
    }

    /// Relocation is never assumed: until the container is asked, and
    /// whenever there is no container to ask, the answer is `Unknown` and a
    /// chat keeps the outside-confined topology.
    #[test]
    fn agent_hosting_starts_unknown_and_is_forgotten_with_the_container() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let sup = make(dir.path());
        assert_eq!(sup.agent_hosting(), AgentHosting::Unknown);

        *sup.hosting.lock().unwrap() = AgentHosting::Yes;
        sup.forget_agent_hosting();
        assert_eq!(
            sup.agent_hosting(),
            AgentHosting::Unknown,
            "a container that is gone hosts nothing, and cannot be assumed to again"
        );
    }

    /// A probe that got no answer — podman failing, the channel not
    /// coming up, as under a paused VM — is asked again rather than
    /// latched as a no, until the tries are spent; a no the container gave
    /// is a no at once, and an answer starts the count again.
    #[tokio::test]
    async fn a_probe_that_got_no_answer_is_asked_again_before_it_says_no() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let sup = make(dir.path());
        let no = || AgentHosting::No {
            reason: "the channel did not come up".into(),
        };
        assert_eq!(sup.unless_unanswered(no(), false), no(), "a real no");
        for _ in HOSTING_ASKED_AGAIN {
            assert_eq!(sup.unless_unanswered(no(), true), AgentHosting::Unknown);
        }
        assert_eq!(sup.unless_unanswered(no(), true), no(), "the tries spent");
        assert_eq!(
            sup.unless_unanswered(AgentHosting::Yes, false),
            AgentHosting::Yes
        );
        assert_eq!(
            sup.unless_unanswered(no(), true),
            AgentHosting::Unknown,
            "an answer starts the count again"
        );
        sup.forget_agent_hosting();
        assert_eq!(sup.hosting_unanswered.load(Ordering::SeqCst), 0);
    }

    /// Nothing to exec into: the probe answers `Unknown` rather than
    /// running a podman command against a container that is not there.
    #[tokio::test]
    async fn probing_a_stopped_environment_asks_podman_nothing() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let sup = make(dir.path());
        assert_eq!(sup.probe_agent_hosting().await, AgentHosting::Unknown);
    }

    #[test]
    fn drift_while_running_raises_pending() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path());
        let sup = make(dir.path());

        // Simulate a running container recorded at the current hash.
        let config = DevcontainerConfig::discover(dir.path()).unwrap().unwrap();
        *sup.running_hash.lock().unwrap() =
            Some(config_hash(&config, &sup.ide_mounts(&config)).unwrap());
        sup.set_state(SupervisorState::Running {
            container_id: "x".into(),
            change: None,
        });
        sup.recheck().unwrap();
        assert!(!sup.pending_changes());

        std::fs::write(
            dir.path().join(".devcontainer/devcontainer.json"),
            r#"{"image": "registry.example/img:2"}"#,
        )
        .unwrap();
        sup.recheck().unwrap();
        assert!(sup.pending_changes());
    }

    #[tokio::test]
    async fn remove_volume_refuses_unreferenced_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let dc = dir.path().join(".devcontainer");
        std::fs::create_dir_all(&dc).unwrap();
        std::fs::write(
            dc.join("devcontainer.json"),
            r#"{"image": "img", "mounts": ["source=my-cache,target=/c,type=volume"]}"#,
        )
        .unwrap();
        let sup = make(dir.path());
        // Not this environment's: refused before podman is ever invoked.
        let err = sup.remove_volume("some-other-volume").await.unwrap_err();
        assert!(err.to_string().contains("does not belong"), "{err}");
        // Nor the name the config literally declares — that string is not
        // what podman ends up holding.
        let err = sup.remove_volume("my-cache").await.unwrap_err();
        assert!(err.to_string().contains("does not belong"), "{err}");
        // The namespaced form is this environment's, and is offered.
        let owned = sup.namespaced_volume("my-cache");
        assert!(
            sup.env_volumes().contains(&owned),
            "{:?}",
            sup.env_volumes()
        );
    }

    /// The new contract, replacing `container_name_is_stable_per_workspace`:
    /// a name is stable per workspace AND environment, and two environments
    /// of one workspace never collide.
    #[test]
    fn container_names_are_stable_per_workspace_and_environment() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let primary = || make(root).container_name();
        assert_eq!(primary(), primary(), "stable across supervisors");
        assert!(primary().starts_with("taste-"));

        let review = make_env(root, EnvironmentIdentity::cloned(root, env("review")));
        assert_ne!(primary(), review.container_name());
        assert!(review.container_name().ends_with("-review"));

        // Same environment slug, different workspace: still distinct.
        let other = tempfile::tempdir().unwrap();
        assert_ne!(
            review.container_name(),
            make_env(
                other.path(),
                EnvironmentIdentity::cloned(other.path(), env("review"))
            )
            .container_name()
        );
    }

    /// A non-primary environment is rooted at its clone, and every podman
    /// name it derives keys off the WORKSPACE — otherwise two environments
    /// of one workspace would look like two unrelated workspaces and the
    /// fleet could never be enumerated.
    #[test]
    fn a_cloned_environment_roots_at_its_clone_but_keys_off_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let review = make_env(root, EnvironmentIdentity::cloned(root, env("review")));
        assert_ne!(
            review.checkout().path(),
            root,
            "the clone, not the main checkout"
        );
        assert!(review.checkout().path().ends_with("review/repo"));
        assert_eq!(review.peer(), review.checkout().path());
        assert_eq!(review.workspace_root(), root);
        assert_eq!(
            review.workspace_key(),
            taste_core::environment::workspace_key(root)
        );
    }

    /// Two environments of one workspace must not silently share the
    /// repo's declared caches, but must share its IMAGE.
    #[test]
    fn environments_split_volumes_and_share_images() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let dc = root.join(".devcontainer");
        std::fs::create_dir_all(&dc).unwrap();
        std::fs::write(
            dc.join("devcontainer.json"),
            r#"{"build": {"dockerfile": "Containerfile"},
                "mounts": ["source=cargo,target=/c,type=volume"]}"#,
        )
        .unwrap();
        std::fs::write(dc.join("Containerfile"), "FROM scratch\n").unwrap();

        let a = make(root);
        let b = make_env(root, EnvironmentIdentity::cloned(root, env("review")));
        let config = DevcontainerConfig::discover(root).unwrap().unwrap();

        assert_eq!(
            a.image_tag(&config).unwrap(),
            b.image_tag(&config).unwrap(),
            "identical config must not mean two copies of one image"
        );
        assert!(a.image_tag(&config).unwrap().starts_with("taste-img-"));

        let (va, vb) = (a.env_volumes(), b.env_volumes());
        assert!(va.iter().all(|v| !vb.contains(v)), "{va:?} vs {vb:?}");
        assert!(va.iter().any(|v| v.ends_with("-cfg-cargo")));
        assert!(va.iter().any(|v| v.ends_with("-home")));
    }

    /// The mount string podman receives carries the namespaced volume, not
    /// the verbatim one the repo wrote — and bind mounts are untouched.
    #[test]
    fn declared_volume_mounts_are_namespaced_at_run_time() {
        let dir = tempfile::tempdir().unwrap();
        let sup = make(dir.path());
        let rewritten = sup.namespaced_mount("source=cargo,target=/c,type=volume");
        assert!(
            rewritten.contains(&sup.namespaced_volume("cargo")),
            "{rewritten}"
        );
        assert!(rewritten.ends_with(",target=/c,type=volume"), "{rewritten}");

        let bind = "type=bind,source=/etc/hosts,target=/etc/hosts";
        assert_eq!(sup.namespaced_mount(bind), bind);
    }

    /// Self-hosting means the IDE's own container IS the environment, and
    /// lifecycle operations belong to a host-side IDE. There is no socket
    /// forwarded in that could make it a sibling — by design.
    #[tokio::test]
    async fn self_hosted_lifecycle_is_refused_not_remoted() {
        let dir = tempfile::tempdir().unwrap();
        let inside = Supervisor::with_inside(
            EnvironmentIdentity::primary(dir.path()),
            EventBus::new(),
            ExecContext::host_unsandboxed_for_tests(),
            crate::substrate::Substrate::host_for_tests(),
            true,
        );
        let error = inside.reload().await.unwrap_err().to_string();
        assert!(error.contains("host-side IDE"), "{error}");
        assert!(inside.stop().await.is_err());
        assert!(inside.nuke().await.is_err());
    }
}

#[cfg(test)]
mod network_tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(String::from).collect()
    }

    /// The sb build that fell back to safe mode on a dropped connection
    /// reads as the network; a real failure, and an earlier try's lines
    /// before this build's own command, do not.
    #[test]
    fn a_build_that_could_not_reach_the_network_is_told_apart() {
        let dnf = lines(concat!(
            "$ podman build -t taste-img-1 -f Containerfile .\n",
            "STEP 2/6: RUN microdnf install -y php\n",
            ">>> Curl error (6): Could not resolve hostname for ",
            "https://mirrors.fedoraproject.org/metalink?repo=fedora-44&arch=x86_64 ",
            "[Could not resolve host: mirrors.fedoraproject.org]\n",
            "Error: building at STEP \"RUN microdnf install -y php\": exit status 1",
        ));
        let said = network_failure(&dnf).expect("a network failure");
        assert!(said.contains("mirrors.fedoraproject.org"), "{said}");
        assert_eq!(
            host_named(&said).as_deref(),
            Some("mirrors.fedoraproject.org")
        );

        let typo = lines(concat!(
            "$ podman build -t taste-img-1 -f Containerfile .\n",
            "error: No package matches 'phpp'\n",
            "Error: building at STEP \"RUN microdnf install -y phpp\": exit status 1",
        ));
        assert_eq!(network_failure(&typo), None);

        let after_a_retry = lines(concat!(
            "waiting for the network: the build could not reach it ",
            "(Could not resolve host: x.org)\n",
            "$ podman build -t taste-img-1 -f Containerfile .\n",
            "error: No package matches 'phpp'",
        ));
        assert_eq!(network_failure(&after_a_retry), None);

        let pull = lines(concat!(
            "$ podman pull quay.io/x/y\n",
            "Error: initializing source docker://quay.io/x/y: pinging container registry ",
            "quay.io: Get \"https://quay.io/v2/\": dial tcp: lookup quay.io: no such host",
        ));
        let said = network_failure(&pull).expect("a network failure");
        assert_eq!(host_named(&said).as_deref(), Some("quay.io"));

        let npm = lines(concat!(
            "$ podman build .\n",
            "npm error code EAI_AGAIN\n",
            "npm error request to https://registry.npmjs.org/x failed",
        ));
        assert!(network_failure(&npm).is_some());

        // The mirror that cut its TLS connections off partway, as remise's
        // package refresh met it (2026-12-15).
        let cut = lines(concat!(
            "$ podman build -t taste-img-1 -f Containerfile .\n",
            ">>> Curl error (35): SSL connect error for ",
            "https://mirrors.fedoraproject.org/metalink?repo=fedora-44&arch=x86_64 ",
            "[TLS connect error: error:0A000126:SSL routines::unexpected eof while reading]\n",
            "Failed to download metadata (metalink: \"https://mirrors.fedoraproject.org/",
            "metalink?repo=updates-released-f44&arch=x86_64\") for repository \"updates\"\n",
            "Error: building at STEP \"RUN dnf -y install git\": exit status 1",
        ));
        let said = network_failure(&cut).expect("a network failure");
        assert!(said.contains("SSL connect error"), "{said}");
    }
}

/// A supervisor's agent host, as [`Supervisor::host_link`] hands it out.
struct SupervisorLink(std::sync::Weak<Supervisor>);

impl taste_core::agent_host::HostLink for SupervisorLink {
    fn open(
        &self,
        service: taste_core::agent_host::HostService,
    ) -> taste_core::agent_host::Opening {
        let supervisor = self.0.upgrade();
        Box::pin(async move {
            let supervisor = supervisor.context("the environment no longer exists")?;
            supervisor
                .ensure_channel()
                .await?
                .open_stream(service.into())
                .await
        })
    }
}
