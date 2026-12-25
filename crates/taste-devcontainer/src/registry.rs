//! The workspace's environments: N supervisors, one per environment.
//!
//! This is what replaced "the devcontainer". A workspace has a **primary**
//! environment — the main checkout, always present — plus any number of
//! named environments, each with its own clone, its own container, its own
//! [`ExecContext`], its own log ring and its own drift flag. The registry
//! owns them; nothing else holds a supervisor it did not ask the registry
//! for.
//!
//! The primary is not privileged in here. It exists at startup because a
//! workspace always has a main checkout, and it is the environment the
//! window's panes happen to be aimed at — but the registry knows it only as
//! the environment whose slug is `primary`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing_mutex::stdsync::Mutex;

use anyhow::{bail, Context, Result};
use taste_core::environment::{self, EnvironmentId};
use taste_core::{Event, EventBus, ExecContext};

use crate::config::{DevcontainerConfig, Grant};
use crate::keeper::Keeper;
use crate::provision::Vm;
use crate::reconcile::{self, SweepReport};
use crate::substrate::Substrate;
use crate::supervisor::{EnvironmentIdentity, Supervisor};
use taste_core::environment::Checkout;
use taste_core::files::Files;

/// What was found and what was cleaned up when the IDE opened a workspace.
#[derive(Debug, Clone, Default)]
pub struct ReconcileReport {
    /// Non-primary environments whose clone directories were still on disk
    /// and are now supervised again.
    pub restored: Vec<EnvironmentId>,
    /// Old-scheme podman resources that were removed.
    pub swept: SweepReport,
}

/// What destroying an environment found and freed.
#[derive(Debug, Clone, Default)]
pub struct DestroyReport {
    /// Work in the clone that the main checkout has never seen. Enumerated
    /// BEFORE anything is removed, because the clone may hold the only copy.
    pub unpublished: Vec<taste_git::UnpublishedBranch>,
    /// Files modified in the clone's working tree but never committed —
    /// also unrecoverable, and also worth saying out loud.
    pub dirty_files: usize,
    pub removed_volumes: Vec<String>,
    /// The clone the removal could not take, if it could not take it.
    ///
    /// Reported for the same reason as `kept_volumes`, and it matters
    /// more: this one used to abort the destroy. See the `?` that is not
    /// in `destroy` any more.
    pub kept_clone: Option<PathBuf>,
    /// Volumes podman would not remove.
    ///
    /// Said out loud because it is unrecoverable by name: the environment
    /// is gone from the registry a moment later, so nothing can compute
    /// this list again, and what is left behind is a record pointing at
    /// storage nobody will ever ask for. Two of them broke `podman system
    /// df` on the author's host for a day (David, 2026-09-17), which is
    /// how anyone found out this was silent.
    pub kept_volumes: Vec<String>,
    /// A checkout in a VM that could not be removed from it, with the
    /// reason. The peer and the record on this host are gone regardless.
    pub kept_checkout: Option<String>,
    pub removed_clone: Option<PathBuf>,
}

impl DestroyReport {
    /// What the destroy could not take, in the words both surfaces use.
    /// Empty when it took everything, so a caller can append it
    /// unconditionally.
    pub fn leftovers_clause(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.kept_volumes.is_empty() {
            parts.push(format!(
                "{} could not be removed ({})",
                if self.kept_volumes.len() == 1 {
                    "1 volume".to_string()
                } else {
                    format!("{} volumes", self.kept_volumes.len())
                },
                self.kept_volumes.join(", ")
            ));
        }
        if let Some(path) = &self.kept_clone {
            parts.push(format!("the clone is still at {}", path.display()));
        }
        if let Some(checkout) = &self.kept_checkout {
            parts.push(format!("the checkout is still at {checkout}"));
        }
        if parts.is_empty() {
            return String::new();
        }
        format!(" · {}", parts.join(" · "))
    }

    /// Whether anything was lost that nobody else has a copy of.
    pub fn had_unsaved_work(&self) -> bool {
        !self.unpublished.is_empty() || self.dirty_files > 0
    }
}

/// What this workspace's agent environments take on disk, weighed against
/// [`environment::MAX_ORCHESTRATED_DISK_BYTES`].
///
/// Summed from what each supervisor last measured, never from a walk taken
/// now: this is read on a tool call's request path, and the walk it
/// summarises is minutes of filesystem work.
///
/// The primary is not in it. The user's own checkout is not the tool's
/// spend — the same reason it is outside the running cap — and folding a
/// hundred gigabytes of the user's own `target/` into the agents' budget
/// would refuse every start forever, for a reason no agent could act on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskBudget {
    /// Bytes the measured environments account for. A **floor** when
    /// [`Self::unmeasured`] or [`Self::unmeasured_volumes`] is non-zero.
    pub used_bytes: u64,
    /// The ceiling those bytes are held against.
    pub budget_bytes: u64,
    /// How many agent environments contributed a measurement.
    pub measured: usize,
    /// How many have never been walked — nothing has measured them *yet*,
    /// which is a few seconds at startup and a bug if it persists.
    pub unmeasured: usize,
    /// Volumes that exist and could not be read, across all of them.
    pub unmeasured_volumes: usize,
    /// Age of the oldest measurement in the sum, in seconds.
    pub oldest_seconds: Option<u64>,
}

impl DiskBudget {
    /// Whether the budget is spent.
    ///
    /// A floor that has already crossed the ceiling has crossed it — an
    /// unmeasured environment can only add to the sum — so this is honest
    /// while the measurements are still coming in. The other direction is
    /// the deliberate one: with nothing measured the sum is zero and this
    /// is `false`, because a ceiling that refused on a number nobody has
    /// taken would refuse for a reason no one could check.
    pub fn spent(&self) -> bool {
        self.used_bytes >= self.budget_bytes
    }

    /// What is left, or zero when the budget is spent.
    pub fn remaining_bytes(&self) -> u64 {
        self.budget_bytes.saturating_sub(self.used_bytes)
    }
}

/// What the volume the environments are written to has left, weighed
/// against [`environment::MIN_FREE_DISK_BYTES`].
///
/// Neither a sum nor a cache: one `statvfs` at the moment the question is
/// asked. The budget is read off measurements taken minutes ago because
/// walking a checkout costs minutes; free space costs a syscall, and it is
/// the one number that moves under you while a build runs — a cached answer
/// would be a promise about a disk that has since filled.
///
/// It is also the ceiling that binds, and the two are independent by
/// construction: the budget's scope prunes at `target/`, so the clones can
/// be well inside ten gibibytes on a disk with nothing left on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreeDisk {
    /// Bytes an ordinary user could still write there, or `None` when the
    /// kernel would not say.
    pub free_bytes: Option<u64>,
    /// The floor those bytes are held against.
    pub floor_bytes: u64,
    /// The directory the question was asked about — the environments' own,
    /// which is the honest one: if the clones and the user's checkout sit on
    /// different filesystems, it is the clones' filesystem that a clone
    /// fills.
    pub volume: PathBuf,
}

impl FreeDisk {
    /// Whether taking any more would put the disk under the floor.
    ///
    /// An unanswerable `statvfs` does not refuse, the same way an unmeasured
    /// workspace does not (see [`DiskBudget::spent`]): a ceiling enforced on
    /// a number nobody has would refuse for a reason no one could check.
    /// Here that is the rarer case by far — the kernel answers this question
    /// for any path that exists, and the walk up handles the paths that do
    /// not yet.
    pub fn below_floor(&self) -> bool {
        self.free_bytes.is_some_and(|free| free < self.floor_bytes)
    }

    /// How much would have to be freed to clear the floor, or zero when it
    /// is already clear. This is the number the user acts on, and it is
    /// theirs to act on: it is usually not ours to free.
    pub fn shortfall_bytes(&self) -> u64 {
        self.free_bytes
            .map_or(0, |free| self.floor_bytes.saturating_sub(free))
    }
}

/// Where an environment's checkout was placed, recorded beside its peer
/// when it was made. The one fact the disk cannot say on its own: a peer
/// with an empty working tree is a peer, but of a checkout in WHICH VM is
/// this file's to answer.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Placement {
    vm: String,
    path: PathBuf,
}

impl Placement {
    const FILE: &'static str = "placement.json";

    /// The checkout a move left behind and has not yet cleared, in the
    /// same shape: written once the checkout is placed anew, removed when
    /// the old copy has been dealt with (`finish_move`), and read at the
    /// next launch when a close or a crash came between the two
    /// (`resume_retirements`).
    const RETIRING: &'static str = "retiring.json";

    fn read(env_dir: &Path) -> Option<Self> {
        Self::read_named(env_dir, Self::FILE)
    }

    fn read_named(env_dir: &Path, file: &str) -> Option<Self> {
        let text = std::fs::read_to_string(env_dir.join(file)).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn clear_named(env_dir: &Path, file: &str) {
        let _ = std::fs::remove_file(env_dir.join(file));
    }

    /// Written whole or not at all: a part file, synced, then renamed over
    /// the last. A placement cut off by a power loss read as none, and the
    /// environment was placed again from a peer with nothing in it
    /// (2026-10-22's audit).
    fn write(&self, env_dir: &Path) -> Result<()> {
        self.write_named(env_dir, Self::FILE)
    }

    fn write_named(&self, env_dir: &Path, file: &str) -> Result<()> {
        use std::io::Write;
        let path = env_dir.join(file);
        let part = env_dir.join(format!("{file}.part"));
        let mut file =
            std::fs::File::create(&part).with_context(|| format!("writing {}", part.display()))?;
        file.write_all(serde_json::to_string_pretty(self)?.as_bytes())
            .and_then(|()| file.sync_all())
            .with_context(|| format!("writing {}", part.display()))?;
        std::fs::rename(&part, &path).with_context(|| format!("writing {}", path.display()))
    }
}

/// The VM the primary's checkout was placed in, as recorded beside its
/// environment directory — what the ladder prefers when the pool has
/// several, so the primary stays where its checkout is rather than
/// following whichever VM sorts first (2026-09-21: a second VM made for
/// idle environments sorted first, and the primary was seeded anew there).
pub fn pinned_primary_vm(workspace_root: &Path) -> Option<String> {
    Placement::read(&environment::env_dir(
        workspace_root,
        &EnvironmentId::primary(),
    ))
    .map(|placement| placement.vm)
}

/// Which VM's story to follow for an environment: the VM its checkout is
/// in (`placed`); for one not placed yet — the primary while the
/// workspace's VM is still coming up, which is when the story is most
/// wanted — the VM the workspace's containers have resolved onto
/// (`resolved`), then the VM the primary is pinned to while this launch is
/// telling that VM's story, then the one VM whose story is being told
/// (`told`). A pin is where the checkout WAS: when its VM is gone and a new
/// one is being made, the new one is the story, and a pin taken at its
/// word sent the whole of it — the files service's build, its log — to a
/// page waiting on a VM that no longer existed (2026-10-22: "Start files
/// service in VM" a minute with no line under it).
fn story_domain(
    placed: Option<String>,
    resolved: Option<String>,
    pinned: Option<String>,
    told: &[&str],
) -> Option<String> {
    placed
        .or(resolved)
        .or_else(|| pinned.filter(|pin| told.is_empty() || told.contains(&pin.as_str())))
        .or_else(|| (told.len() == 1).then(|| told[0].to_string()))
}

/// What the registry asks of the keepers (`taste_serve::keeper`), which
/// sit a layer above it: whether one serves a folder, and to stand it
/// down. Set by whoever assembles the IDE ([`EnvironmentRegistry::
/// set_keeper_door`]); without one, a folder whose lock is held is taken
/// for a window's, and its VM is never stopped from here.
pub trait KeeperDoor: Send + Sync {
    /// How long a keeper, rather than a window, has held `root`, which is
    /// how long its window has been closed: `None` when none holds it.
    fn serving_for(&self, root: &Path) -> Option<std::time::Duration>;
    /// Ask the keeper serving `root` to let it go, and wait a while for
    /// it to. Blocking.
    fn stand_down(&self, root: &Path);
}

/// What one VM has been doing over the last five minutes, in the
/// sparkline's own buckets (`taste_core::activity`: sixty of five seconds),
/// with the latest reading beside each series for the tooltip. CPU is a
/// percentage of the VM's vCPUs; memory is resident MiB; disk and network
/// are KiB per second through all its disks and interfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmUsage {
    pub cpu: [taste_core::activity::Count; taste_core::activity::BUCKETS],
    pub memory: [taste_core::activity::Count; taste_core::activity::BUCKETS],
    pub disk: [taste_core::activity::Count; taste_core::activity::BUCKETS],
    pub network: [taste_core::activity::Count; taste_core::activity::BUCKETS],
    pub cpu_now: u16,
    pub memory_now_mib: u32,
    pub disk_now_kib_s: u32,
    pub network_now_kib_s: u32,
}

impl Default for VmUsage {
    fn default() -> Self {
        Self {
            cpu: [0; taste_core::activity::BUCKETS],
            memory: [0; taste_core::activity::BUCKETS],
            disk: [0; taste_core::activity::BUCKETS],
            network: [0; taste_core::activity::BUCKETS],
            cpu_now: 0,
            memory_now_mib: 0,
            disk_now_kib_s: 0,
            network_now_kib_s: 0,
        }
    }
}

impl VmUsage {
    /// One more reading: the series shift by a bucket and take it.
    pub fn push(&mut self, cpu: u16, memory_mib: u32, disk_kib_s: u32, network_kib_s: u32) {
        fn shift(ring: &mut [taste_core::activity::Count], value: u32) {
            ring.rotate_left(1);
            if let Some(last) = ring.last_mut() {
                *last = u16::try_from(value).unwrap_or(u16::MAX);
            }
        }
        shift(&mut self.cpu, u32::from(cpu));
        shift(&mut self.memory, memory_mib);
        shift(&mut self.disk, disk_kib_s);
        shift(&mut self.network, network_kib_s);
        self.cpu_now = cpu;
        self.memory_now_mib = memory_mib;
        self.disk_now_kib_s = disk_kib_s;
        self.network_now_kib_s = network_kib_s;
    }
}

/// One port counter's identity: the environment's chain name (its id with
/// underscores), the port, and whether it counts bytes in.
type CounterKey = (String, u16, bool);

/// One VM's meter: the last raw reading, for the differences, and the
/// series so far.
struct VmMeter {
    last: Option<(std::time::Instant, crate::provision::VmStats)>,
    usage: VmUsage,
}

/// One container's meter, on its VM's clock: the last cumulative
/// counters, for the differences, and the series so far
/// ([`EnvironmentRegistry::container_usage`]).
struct ContainerMeter {
    domain: String,
    last: Option<(std::time::Instant, ContainerCounters)>,
    usage: VmUsage,
}

/// What `podman stats` says of one container, cumulative since it
/// started: CPU time, resident memory, and bytes through every interface
/// of its network namespace, both ways.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ContainerCounters {
    cpu_ns: u64,
    memory: u64,
    network: u64,
}

/// The `--format` that has `podman stats` print each container's raw
/// numbers, a JSON object a line: its default JSON is rounded words
/// ("44.56MB / 10.75GB").
const CONTAINER_STATS_FORMAT: &str = "{{json .ContainerStats}}";

/// Each container `podman stats` printed, by name, with its counters. A
/// line that does not parse is left out rather than failing the rest.
fn parse_container_stats(stdout: &str) -> Vec<(String, ContainerCounters)> {
    stdout
        .lines()
        .filter_map(|line| {
            let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
            let name = v.get("Name")?.as_str()?.to_string();
            let network = v
                .get("Network")
                .and_then(serde_json::Value::as_object)
                .map(|interfaces| {
                    interfaces
                        .values()
                        .map(|i| {
                            let bytes = |key: &str| i.get(key).and_then(serde_json::Value::as_u64);
                            bytes("RxBytes")
                                .unwrap_or(0)
                                .saturating_add(bytes("TxBytes").unwrap_or(0))
                        })
                        .fold(0u64, u64::saturating_add)
                })
                .unwrap_or(0);
            Some((
                name,
                ContainerCounters {
                    cpu_ns: v.get("CPUNano")?.as_u64()?,
                    memory: v
                        .get("MemUsage")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0),
                    network,
                },
            ))
        })
        .collect()
}

/// One reading of a container against the last: CPU in hundredths of one
/// CPU (250 is two and a half), resident MiB, and network KiB/s. Disk is
/// none: the guest delegates its user cgroups no `io` controller, so
/// podman counts no container's block I/O.
fn container_rates(
    before: &ContainerCounters,
    now: &ContainerCounters,
    seconds: f64,
) -> (u16, u32, u32) {
    let seconds = seconds.max(0.001);
    let cpu = (now.cpu_ns.saturating_sub(before.cpu_ns) as f64 / 1e9 / seconds * 100.0)
        .round()
        .clamp(0.0, f64::from(u16::MAX)) as u16;
    let memory = u32::try_from(now.memory / (1024 * 1024)).unwrap_or(u32::MAX);
    let network =
        (now.network.saturating_sub(before.network) as f64 / 1024.0 / seconds).round() as u32;
    (cpu, memory, network)
}

/// The action a stray VM's notice carries, before its domain: the
/// window's Remove… asks the user (`Stray::question`), then
/// [`EnvironmentRegistry::remove_stray_vm`].
pub const STRAY_ACTION: &str = "remove-stray-vm:";

pub struct EnvironmentRegistry {
    workspace_root: PathBuf,
    events: EventBus,
    /// Where environment clones live —
    /// `$XDG_STATE_HOME/taste-ide/environments` in real use, a tempdir
    /// under test. Held rather than recomputed so the tests do not have to
    /// mutate process-global environment variables to say where "state" is.
    environments_base: PathBuf,
    /// Test seam, mirrored from [`Supervisor`]: the suite runs inside a
    /// container and must not get self-hosting semantics.
    outside_container_for_tests: bool,
    /// Environments' logs are kept on disk (`keep_logs_on_disk`): set by
    /// the window that supervises this workspace, and by no other — a
    /// second window or a probe writing the same file would interleave
    /// its lines with the real one's.
    logs_on_disk: AtomicBool,
    /// Which podman service this workspace's containers live on.
    ///
    /// Held by the registry rather than by each supervisor because it is a
    /// property of the workspace, not of an environment: **one machine
    /// hosts every environment**, which is the whole reason the substrate
    /// is affordable. Every supervisor gets a handle to this one, and every
    /// [`ExecContext`] is pointed at it, so `ide_exec`, terminals and the
    /// language server land wherever the containers actually are.
    /// Swappable, because resolving it can take twenty seconds — a VM has
    /// to boot — and the GTK thread may not wait for that. The registry
    /// therefore opens on the local host and learns the truth in
    /// [`Self::reconcile`], which runs on the runtime. Nothing is lost in
    /// the gap: environments are lazy, so there is no container yet that
    /// could be in the wrong place, and [`Self::set_substrate`] re-points
    /// every supervisor and every [`ExecContext`] the moment there is one.
    substrate: Mutex<Arc<Substrate>>,
    environments: Mutex<BTreeMap<EnvironmentId, Arc<Supervisor>>>,
    /// One keeper per VM the workspace has checkouts in, keyed by domain.
    /// The files service for every environment on that VM; connected on
    /// first need and kept for as long as it answers.
    keepers: Mutex<BTreeMap<String, Arc<Keeper>>>,
    /// Environments being made — cloned, placed, seeded — before they have
    /// a supervisor, and the stage each is at (`creating`). A Start used to
    /// say nothing for the minutes that takes: the row stayed queued and no
    /// page came up until the environment existed (David, 2026-10-18: "It
    /// should go to that immediately if I've requested startup").
    creating: Mutex<BTreeMap<EnvironmentId, String>>,
    /// One substrate per VM of the pool that hosts an environment, by
    /// domain: the resolved one and every other the registry brought up
    /// for a restored or newly placed environment. An environment's
    /// substrate is its VM's (`substrate_for`).
    substrates: Mutex<BTreeMap<String, Arc<Substrate>>>,
    /// Held while the primary is being placed: reconcile and a Rebuild
    /// pressed during the boot can both ask, and a checkout is made once.
    placing_primary: Mutex<()>,
    /// Held for the length of a `reconcile`.
    reconciling: tokio::sync::Mutex<()>,
    /// The keepers, for whether one holds a folder ([`KeeperDoor`]).
    keeper_door: Mutex<Option<Arc<dyn KeeperDoor>>>,
    /// Whether a reconcile is waiting for room ([`Self::wait_for_room`]).
    waiting_for_room: AtomicBool,
    /// VMs the user said to stop for room now (Stop Now), by domain.
    stop_now: Mutex<BTreeSet<String>>,
    /// Wakes the wait for room when one is added there.
    room_wake: tokio::sync::Notify,
    /// When this IDE first saw each other project's VM with no window,
    /// by domain ([`Self::room_vms`]).
    room_seen: Mutex<BTreeMap<String, std::time::Instant>>,
    /// Why each VM's last stop for room did not happen, by domain, for its
    /// row until it is tried again.
    room_refused: Mutex<BTreeMap<String, String>>,
    /// Whether the environments on disk have been read back yet
    /// ([`Self::restored`]).
    restored: AtomicBool,
    /// Per VM, what its counters have said every five seconds
    /// (`start_vm_meter`), as the Resources view's sparklines read it.
    vm_meters: Mutex<BTreeMap<String, VmMeter>>,
    /// This host's own, on the same clock (`crate::host`), as the
    /// Resources view's first row reads it.
    host_meter: Mutex<crate::host::HostMeter>,
    /// The VMs the meter last read frozen — the disk guard's pause, this
    /// window's or another's, since one host has one guard — so a pause
    /// and the going on after it are each acted on once
    /// ([`Self::vm_paused_changed`]).
    paused_vms: Mutex<std::collections::BTreeSet<String>>,
    /// The running containers' meters, by container name, read on the VM
    /// meter's clock (David, 2026-12-06: "sparklines per container, not
    /// just per VM").
    container_meters: Mutex<BTreeMap<String, ContainerMeter>>,
    vm_meter_started: AtomicBool,
    /// The registry itself, weakly: what a supervisor's waker reaches back
    /// through (`Supervisor::set_waker`).
    me: std::sync::OnceLock<std::sync::Weak<EnvironmentRegistry>>,
    /// Since when each cloud host has held no running container, for
    /// [`Self::stop_idle_cloud_hosts`].
    cloud_idle: Mutex<BTreeMap<String, std::time::Instant>>,
    /// Per environment, Personal's branches as last given to it
    /// ([`Self::share_personal`]), so a sync that moved none of them pushes
    /// nothing.
    personal_shared: Mutex<BTreeMap<EnvironmentId, String>>,
    /// Per environment and published port, bytes through it over the last
    /// five minutes (`crate::ports`), and the last raw counters for the
    /// differences.
    port_traffic: Mutex<BTreeMap<(String, u16), crate::ports::PortTraffic>>,
    port_counters_last: Mutex<BTreeMap<CounterKey, (std::time::Instant, u64)>>,
    /// Per VM, its story: the provisioner's steps and the guest's serial
    /// console, as the Logs section's Virtual Machine row shows it
    /// (`vm_log_tail`). Shared with the console followers and the step
    /// sink, which hold no reference to the registry.
    vm_logs: Arc<Mutex<BTreeMap<String, VecDeque<String>>>>,
    /// The domains whose serial console is being followed
    /// (`follow_vm_consoles`), so each is followed once.
    console_followers: Arc<Mutex<BTreeSet<String>>>,
    /// The VMs building the current files service image behind a keeper
    /// that runs on an older one (`Self::catch_up_service_image`), so each
    /// builds it once.
    catching_up: Arc<Mutex<BTreeSet<String>>>,
    /// What the IDE serves down every environment channel, once the window
    /// has said. Held here as well as on each supervisor so an environment
    /// created later inherits it.
    channel_services: Mutex<Option<Arc<dyn crate::channel::ChannelServices>>>,
    /// **One** inotify instance for every environment's config, held here
    /// because the registry is the only thing that knows what the fleet is
    /// (`crate::configwatch` says why one rather than one each).
    config_watch: Arc<crate::configwatch::ConfigWatch>,
    /// Whether the disk budget's background walk is already running. One
    /// per workspace: a second would double the filesystem work and agree
    /// with the first about every number it produced.
    disk_meter_started: AtomicBool,
    /// Environments in a VM behind the stream, and where each one's move
    /// stands (`crate::migration`); mirrored in each environment's
    /// directory so the clock survives a restart.
    migrations: Mutex<BTreeMap<EnvironmentId, crate::migration::Migration>>,
    /// Whether the migration clock is running. One per workspace.
    migration_clock_started: AtomicBool,
    /// Moves under way, so the clock does not start a second of one.
    relocations_in_flight: Mutex<std::collections::BTreeSet<EnvironmentId>>,
    /// Moves that failed because their build could not reach the network,
    /// and the log line that said so: each is tried again when the network
    /// answers rather than on the clock ([`Self::await_network_for_move`]).
    moves_awaiting_network: Mutex<BTreeMap<EnvironmentId, String>>,
    /// One move at a time: each is a container stopped and a checkout
    /// re-seeded, and two at once contend for one host.
    relocating: tokio::sync::Mutex<()>,
    /// Whether the new release's base image is being fetched ahead of the
    /// moves that need it.
    prefetching_guest: AtomicBool,
    /// Whether this launch has started preparing the current release's
    /// golden base for VMs made before it ([`Self::prepare_golden`]).
    preparing_golden: AtomicBool,
    /// Package checks under way, by image, so one image is asked once.
    image_checks: Mutex<std::collections::BTreeSet<String>>,
    /// One writer at a time for the image records file.
    image_records_lock: Mutex<()>,
    /// Test seam: what `statvfs` would have said about the environments'
    /// volume. The floor is the one ceiling whose input the suite has to
    /// substitute for — a unit test cannot fill a disk, and a test that
    /// only passed on a full one would never run — so this stands in for
    /// the syscall and nothing else. `None` means ask the kernel;
    /// `Some(None)` means the kernel would not say, which is the
    /// fail-open case.
    free_disk_for_tests: Mutex<Option<Option<u64>>>,
}

impl EnvironmentRegistry {
    /// Open a workspace's environments. The primary is created immediately
    /// (a workspace always has a main checkout) with the workspace's own
    /// [`ExecContext`], which is why terminals and `ide_exec` keep working
    /// unchanged. Everything else appears through [`Self::reconcile`] or
    /// [`Self::create`].
    pub fn new(
        workspace_root: impl Into<PathBuf>,
        events: EventBus,
        primary_exec: ExecContext,
    ) -> Arc<Self> {
        Self::build(
            workspace_root,
            events,
            primary_exec,
            environment::environments_base(),
            // Nothing until reconcile resolves the ladder: no environment
            // starts before its substrate is known.
            Arc::new(Substrate::unresolved()),
            false,
        )
    }

    #[doc(hidden)]
    pub fn new_for_tests(
        workspace_root: impl Into<PathBuf>,
        events: EventBus,
        primary_exec: ExecContext,
        environments_base: impl Into<PathBuf>,
    ) -> Arc<Self> {
        Self::build(
            workspace_root,
            events,
            primary_exec,
            environments_base.into(),
            Substrate::host_for_tests(),
            true,
        )
    }

    fn build(
        workspace_root: impl Into<PathBuf>,
        events: EventBus,
        primary_exec: ExecContext,
        environments_base: PathBuf,
        substrate: Arc<Substrate>,
        outside_container_for_tests: bool,
    ) -> Arc<Self> {
        let workspace_root = workspace_root.into();
        // The primary's context predates the registry (the workspace hands
        // it in), so it is pointed at the substrate here rather than at
        // construction. Every other context is created below and pointed at
        // the same one.
        primary_exec.set_podman_target(substrate.target().clone());
        let registry = Arc::new(Self {
            workspace_root: workspace_root.clone(),
            events: events.clone(),
            environments_base,
            outside_container_for_tests,
            logs_on_disk: AtomicBool::new(false),
            substrate: Mutex::new(substrate),
            environments: Mutex::new(BTreeMap::new()),
            channel_services: Mutex::new(None),
            config_watch: crate::configwatch::ConfigWatch::new(),
            disk_meter_started: AtomicBool::new(false),
            migrations: Mutex::new(BTreeMap::new()),
            migration_clock_started: AtomicBool::new(false),
            relocations_in_flight: Mutex::new(std::collections::BTreeSet::new()),
            moves_awaiting_network: Mutex::new(BTreeMap::new()),
            relocating: tokio::sync::Mutex::new(()),
            prefetching_guest: AtomicBool::new(false),
            preparing_golden: AtomicBool::new(false),
            image_checks: Mutex::new(std::collections::BTreeSet::new()),
            image_records_lock: Mutex::new(()),
            free_disk_for_tests: Mutex::new(None),
            keepers: Mutex::new(BTreeMap::new()),
            creating: Mutex::new(BTreeMap::new()),
            substrates: Mutex::new(BTreeMap::new()),
            placing_primary: Mutex::new(()),
            reconciling: tokio::sync::Mutex::new(()),
            keeper_door: Mutex::new(None),
            waiting_for_room: AtomicBool::new(false),
            stop_now: Mutex::new(BTreeSet::new()),
            room_wake: tokio::sync::Notify::new(),
            room_seen: Mutex::new(BTreeMap::new()),
            room_refused: Mutex::new(BTreeMap::new()),
            restored: AtomicBool::new(false),
            vm_meters: Mutex::new(BTreeMap::new()),
            host_meter: Mutex::new(crate::host::HostMeter::default()),
            paused_vms: Mutex::new(std::collections::BTreeSet::new()),
            container_meters: Mutex::new(BTreeMap::new()),
            vm_meter_started: AtomicBool::new(false),
            me: std::sync::OnceLock::new(),
            cloud_idle: Mutex::new(BTreeMap::new()),
            personal_shared: Mutex::new(BTreeMap::new()),
            port_traffic: Mutex::new(BTreeMap::new()),
            port_counters_last: Mutex::new(BTreeMap::new()),
            vm_logs: Arc::new(Mutex::new(BTreeMap::new())),
            console_followers: Arc::new(Mutex::new(BTreeSet::new())),
            catching_up: Arc::new(Mutex::new(BTreeSet::new())),
        });
        let _ = registry.me.set(Arc::downgrade(&registry));
        let primary =
            registry.make_supervisor(EnvironmentIdentity::primary(workspace_root), primary_exec);
        // The primary can put itself where it runs when a start finds it
        // still on this host — a Rebuild pressed before reconcile placed
        // it — through the registry, which owns placement.
        primary.set_placer(Arc::new({
            let registry = Arc::downgrade(&registry);
            move || {
                let registry = registry
                    .upgrade()
                    .context("the environment registry is gone")?;
                registry.place_primary_now().map(|_| ())
            }
        }));
        registry
            .environments
            .lock()
            .unwrap()
            .insert(EnvironmentId::primary(), primary);
        registry
    }

    fn make_supervisor(&self, identity: EnvironmentIdentity, exec: ExecContext) -> Arc<Supervisor> {
        // The substrate this checkout can run on — and the exec context
        // aimed at it before the supervisor can resolve a single command
        // against it.
        let substrate = self.substrate_for(&identity.checkout);
        exec.set_podman_target(substrate.target().clone());
        let supervisor = if self.outside_container_for_tests {
            Supervisor::new_outside_container_for_tests(
                identity,
                self.events.clone(),
                exec,
                substrate,
            )
        } else {
            Supervisor::new(identity, self.events.clone(), exec, substrate)
        };
        // An environment created after the window wired itself up must be
        // able to host an agent too — the alternative is relocation working
        // for environments that existed at startup and silently not for the
        // ones a chat makes for itself, which is the common case.
        if let Some(services) = self.channel_services.lock().unwrap().clone() {
            supervisor.set_channel_services(services);
        }
        if self.logs_on_disk.load(Ordering::SeqCst) {
            self.open_log_file(&supervisor);
        }
        // A start finds its VM brought up first when it is down — a cloud
        // host stopped while nothing ran in it, most of all
        // (`Self::wake_vm_of`).
        if !supervisor.id().is_primary() {
            if let Some(me) = self.me.get().cloned() {
                let id = supervisor.id().clone();
                supervisor.set_waker(Arc::new(move || {
                    let registry = me.upgrade().context("the environment registry is gone")?;
                    registry.wake_vm_of(&id)
                }));
            }
        }
        // Personal's commits reach every other environment as its
        // `personal` remote: given to all of them when Personal syncs, and
        // to one when it syncs, which is how one whose VM was down catches
        // up (`crate::peer::PERSONAL_REMOTE`).
        if let Some(me) = self.me.get().cloned() {
            let id = supervisor.id().clone();
            supervisor.set_sharer(Arc::new(move || {
                let registry = me.upgrade().context("the environment registry is gone")?;
                registry.share_personal((!id.is_primary()).then_some(&id))
            }));
        }
        supervisor
    }

    /// Keep every environment's log on disk — present and future — at
    /// `<env_dir>/supervisor.log`, beside its clone rather than in it.
    ///
    /// Called once, by the window that supervises this workspace.
    pub fn keep_logs_on_disk(&self) {
        self.logs_on_disk.store(true, Ordering::SeqCst);
        let supervisors: Vec<Arc<Supervisor>> = self
            .environments
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for supervisor in supervisors {
            self.open_log_file(&supervisor);
        }
    }

    fn open_log_file(&self, supervisor: &Supervisor) {
        let path = self.env_dir(supervisor.id()).join("supervisor.log");
        match taste_core::logfile::LogFile::open(&path) {
            Some(file) => supervisor.set_log_file(file),
            None => tracing::warn!("cannot keep a log at {}", path.display()),
        }
    }

    /// Tell every environment — present and future — what the IDE serves
    /// down its channel.
    ///
    /// Called once by the window. It cannot be a constructor argument: the
    /// MCP server on the other end is built *from* this registry.
    pub fn set_channel_services(&self, services: Arc<dyn crate::channel::ChannelServices>) {
        *self.channel_services.lock().unwrap() = Some(services.clone());
        for supervisor in self.environments.lock().unwrap().values() {
            supervisor.set_channel_services(services.clone());
        }
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// The substrate the ladder resolved for this workspace: its VM, when
    /// it has one, or the machine, connection, or local podman the ladder
    /// ended on. Where a checkout that is IN the VM runs, and what the
    /// window stops when it closes — not necessarily where every
    /// environment's containers are; see [`Self::substrate_for`].
    pub fn substrate(&self) -> Arc<Substrate> {
        self.substrate.lock().unwrap().clone()
    }

    /// Where a checkout's containers run. **The substrate follows the
    /// checkout.** A checkout in a VM runs in that VM; a checkout on this
    /// host runs on the host's podman even when the workspace has a VM,
    /// because a VM shares no filesystem and a host path bound into a
    /// container there would fail at the bind. Until every checkout has
    /// moved, a workspace is therefore half on its VM and half on the host
    /// by design, and each environment's exec context is aimed at its own
    /// half.
    pub fn substrate_for(&self, checkout: &taste_core::environment::Checkout) -> Arc<Substrate> {
        let resolved = self.substrate();
        if resolved.can_host(checkout) {
            return resolved;
        }
        // A checkout in another VM of the pool: that VM's substrate, when
        // the registry has brought it up.
        if let taste_core::environment::Checkout::Remote { vm, .. } = checkout {
            if let Some(substrate) = self.substrates.lock().unwrap().get(vm) {
                return substrate.clone();
            }
        }
        // Nothing can run it — a checkout still on this host beside a VM
        // substrate, or one in a VM the pool no longer has. The resolved
        // substrate is returned so the refusal names the real situation
        // (`Substrate::refusal`); there is no host rung to fall to.
        resolved
    }

    /// Bring a VM of the pool up and put everything back that lives in it:
    /// the Resources row's Start. `reconcile` does the rest — keepers,
    /// placement, each environment's first check — and is idempotent.
    pub async fn start_vm(self: &Arc<Self>, domain: &str) -> Result<()> {
        self.note_vm(domain, "start requested");
        let pool = self.pool();
        if let Ok(vms) = pool.vms().await {
            self.follow_vm_consoles(&vms);
        }
        let (vm, facts) = pool
            .ensure_vm(domain)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))
            .with_context(|| format!("bringing up VM {domain}"))?;
        let substrate = self.register_vm(&vm, facts);
        if !self.substrate().is_resolved() {
            self.set_substrate(substrate);
        }
        self.reconcile().await;
        Ok(())
    }

    /// Shut a VM of the pool down: its environments' containers first, so
    /// each is Stopped rather than found gone, then the guest, by ACPI.
    /// Its keeper is forgotten (the next start reconnects one) and its
    /// facts re-read, so the row says shut off. The Resources row's Stop.
    pub async fn stop_vm(&self, domain: &str) -> Result<()> {
        self.note_vm(
            domain,
            "stop requested: its environments snapshotted and stopped in order, then the guest",
        );
        let pool = self.pool();
        // A VM the disk guard froze answers no ssh, so snapshotting its
        // environments first stalled on every one's timeout before the stop
        // could thaw it. It is thawed first: a stop asked for is the user
        // choosing to let it write what it must to go down cleanly.
        if let Some(vm) = pool
            .all_vms()
            .await
            .ok()
            .and_then(|vms| vms.into_iter().find(|vm| vm.domain == domain))
        {
            if pool.state(&vm).await.ok() == Some(crate::provision::VmState::Paused) {
                if let Err(e) = pool.session().thaw(domain).await {
                    tracing::warn!("{domain}: could not be thawed before its stop: {e:#}");
                }
            }
        }
        self.settle_environments_in(domain).await;
        let vms = pool.all_vms().await?;
        let vm = vms
            .into_iter()
            .find(|vm| vm.domain == domain)
            .with_context(|| format!("this workspace's pool has no VM {domain}"))?;
        pool.stop(&vm).await?;
        self.keepers.lock().unwrap().remove(domain);
        // The facts, once it is down: `running` is what the row's buttons
        // read. A guest takes a few seconds to stop; wait for it, bounded.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while pool.state(&vm).await?.is_up() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        if let Ok(facts) = pool.facts(&vm).await {
            let sandboxed = self.substrate().target().sandboxed();
            let substrate = Arc::new(Substrate::vm(&vm, facts, sandboxed));
            self.substrates
                .lock()
                .unwrap()
                .insert(domain.to_string(), substrate.clone());
            if self.substrate().vm_details().map(|v| v.domain.as_str()) == Some(domain) {
                *self.substrate.lock().unwrap() = substrate;
            }
        }
        Ok(())
    }

    /// Replace a VM of the pool with a fresh one from the pinned image,
    /// and put its environments back into it: the Resources row's Rebuild,
    /// and the restore path run on purpose (docs/ENVIRONMENTS.md →
    /// "VMs are cattle"). The VM goes ([`Self::delete_vm`]'s teardown), a
    /// new one is made before anything is placed — so a rebuild always
    /// ends with a replacement, where a delete ends with one only when
    /// what lived in the old VM has nowhere else to go — and `reconcile`
    /// seeds the primary from the folder (its last snapshot restored when
    /// the folder is clean) and places every orphaned environment anew
    /// from its peer and snapshot.
    pub async fn rebuild_vm(self: &Arc<Self>, domain: &str) -> Result<()> {
        self.note_vm(
            domain,
            "rebuild requested: a fresh VM from the pinned image replaces this one",
        );
        // A cloud host is replaced by a cloud host: its environments are put
        // on a fresh one rather than brought home, which is Delete's.
        if self.pool().is_cloud_host(domain) {
            let held: Vec<EnvironmentId> = self
                .list()
                .into_iter()
                .filter(|s| s.checkout().vm() == Some(domain))
                .map(|s| s.id().clone())
                .collect();
            self.tear_down_vm(domain).await?;
            for id in held {
                let registry = self.clone();
                let placed = tokio::task::spawn_blocking(move || {
                    let supervisor = registry.get(&id).context("the environment is gone")?;
                    let vm =
                        registry.place_by_capacity(supervisor.grant(), environment::Host::Cloud)?;
                    registry.place_env_in(&id, &vm)
                })
                .await;
                if !matches!(placed, Ok(Ok(()))) {
                    tracing::warn!("an environment of the rebuilt cloud host was not placed again; reconcile places it");
                }
            }
            self.reconcile().await;
            return Ok(());
        }
        let pool = self.tear_down_vm(domain).await?;
        // The image is on this host already — a VM just ran from it — so
        // the fetch report has nothing to say and goes nowhere.
        match pool.make_one(Arc::new(|_| {})).await {
            Ok(vm) => self.follow_vm_consoles(std::slice::from_ref(&vm)),
            Err(e) => {
                tracing::warn!(
                    "the replacement VM was not made: {e:?}; reconcile places what it can"
                );
            }
        }
        self.reconcile().await;
        Ok(())
    }

    /// Remove a VM of the pool for good: the Resources row's Delete
    /// (David, 2026-09-21: "give me deletion for the VM, too"). The
    /// containers in it stop, the VM and its disk go, and `reconcile`
    /// places what lived in it across the pool's other VMs — making a new
    /// one only when the primary, or an orphan, has no room anywhere else,
    /// since the primary always lives somewhere.
    pub async fn delete_vm(self: &Arc<Self>, domain: &str) -> Result<()> {
        self.note_vm(
            domain,
            "deletion requested: what lives here is placed across the pool's other VMs",
        );
        self.tear_down_vm(domain).await?;
        self.reconcile().await;
        Ok(())
    }

    /// Every environment in the VM brought to rest before the VM is
    /// stopped, rebuilt, or deleted (David, 2026-09-21: "attempt orderly
    /// shutdown of envs on a VM prior to stopping/rebuilding/deleting the
    /// VM — all of which should trigger last-minute snapshots"): a fresh
    /// snapshot of each, synced to its peer, so what comes back — or what
    /// is placed anew — is the working copy as it stands now and not as it
    /// stood at the last cadence; then an orderly stop of its container,
    /// with the grace a systemd image or a dev server needs. A snapshot
    /// that fails — the keeper gone, the guest not answering — is said in
    /// the VM's story, and the peer's last snapshot stands, which is what
    /// it always had.
    async fn settle_environments_in(&self, domain: &str) {
        for supervisor in self.list() {
            if supervisor.checkout().vm() != Some(domain) {
                continue;
            }
            let env = supervisor.id().clone();
            let for_snapshot = supervisor.clone();
            let outcome =
                tokio::task::spawn_blocking(move || for_snapshot.snapshot_and_sync_blocking())
                    .await;
            match outcome {
                Ok(Ok(())) => self.note_vm(domain, format!("{env}: snapshotted")),
                Ok(Err(e)) => self.note_vm(
                    domain,
                    format!("{env}: a fresh snapshot failed ({e:#}); its peer's last snapshot stands"),
                ),
                Err(e) => self.note_vm(
                    domain,
                    format!(
                        "{env}: a fresh snapshot did not finish ({e}); its peer's last snapshot stands"
                    ),
                ),
            }
            match supervisor.stop_orderly().await {
                Ok(()) => self.note_vm(domain, format!("{env}: container stopped")),
                Err(e) => self.note_vm(domain, format!("{env}: stopping its container: {e:#}")),
            }
        }
    }

    /// The teardown Rebuild and Delete share: every environment in the VM
    /// is settled (`settle_environments_in`), the VM and its disk go,
    /// its keeper and substrate are forgotten, and the primary's pin is
    /// cleared when it named this VM, so the ladder picks afresh and the
    /// placement pins the new one. Returns the pool, for whatever the
    /// caller makes next.
    async fn tear_down_vm(self: &Arc<Self>, domain: &str) -> Result<crate::pool::Pool> {
        self.settle_environments_in(domain).await;
        let pool = self.pool();
        let vms = pool.all_vms().await?;
        let vm = vms
            .into_iter()
            .find(|vm| vm.domain == domain)
            .with_context(|| format!("this workspace's pool has no VM {domain}"))?;
        pool.destroy(&vm)
            .await
            .with_context(|| format!("removing VM {domain}"))?;
        self.keepers.lock().unwrap().remove(domain);
        self.substrates.lock().unwrap().remove(domain);
        if self.substrate().vm_details().map(|v| v.domain.as_str()) == Some(domain) {
            *self.substrate.lock().unwrap() = Arc::new(Substrate::unresolved());
        }
        if pinned_primary_vm(&self.workspace_root).as_deref() == Some(domain) {
            let pin = environment::env_dir(&self.workspace_root, &EnvironmentId::primary())
                .join(Placement::FILE);
            let _ = std::fs::remove_file(pin);
        }
        Ok(pool)
    }

    /// Every VM of the pool the registry has brought up, by domain: what
    /// the window stops when it closes.
    pub fn vm_domains(&self) -> Vec<String> {
        let mut domains: Vec<String> = self.substrates.lock().unwrap().keys().cloned().collect();
        if let Some(vm) = self.substrate().vm_details() {
            if !domains.contains(&vm.domain) {
                domains.push(vm.domain.clone());
            }
        }
        domains
    }

    /// The workspace's pool, its provisioner telling its steps to the VM
    /// log. Every pool the registry makes comes from here, so no step is
    /// told to the IDE log alone.
    fn pool(&self) -> crate::pool::Pool {
        crate::pool::Pool::new(&self.workspace_root).with_sink(self.vm_log_sink())
    }

    /// [`Self::pool`], telling `named` the first VM other than `leaving`
    /// it says anything of: the VM a move is making or starting, named as
    /// soon as it is, before its boot rather than after.
    fn pool_naming(&self, leaving: Option<String>, named: VmNamed) -> crate::pool::Pool {
        let sink = self.vm_log_sink();
        let told = tracing_mutex::stdsync::Mutex::new(None::<String>);
        crate::pool::Pool::new(&self.workspace_root).with_sink(Arc::new(
            move |domain: &str, line: String| {
                if leaving.as_deref() != Some(domain) {
                    let mut told = told.lock().unwrap();
                    if told.as_deref() != Some(domain) {
                        *told = Some(domain.to_string());
                        named(domain);
                    }
                }
                sink(domain, line);
            },
        ))
    }

    /// Where a VM's step lines go: the ring, and the bus, as the IDE's
    /// own lines — marked, so they read apart from the guest's console.
    fn vm_log_sink(&self) -> crate::provision::StepSink {
        let logs = self.vm_logs.clone();
        let events = self.events.clone();
        Arc::new(move |domain: &str, line: String| {
            push_vm_log(&logs, &events, domain, format!("[taste-ide] {line}"));
        })
    }

    /// A step of the registry's own in a VM's story: placement, the files
    /// service, a stop or a rebuild by request.
    pub fn note_vm(&self, domain: &str, line: impl Into<String>) {
        let line = line.into();
        tracing::info!("{domain}: {line}");
        push_vm_log(
            &self.vm_logs,
            &self.events,
            domain,
            format!("[taste-ide] {line}"),
        );
    }

    /// How far the step the VM's story is at has got: the startup
    /// page's detail for it, and not a line of the log.
    pub fn progress_vm(&self, domain: &str, line: impl Into<String>) {
        self.events.publish(Event::VmProgress {
            domain: domain.to_string(),
            line: line.into(),
        });
    }

    /// A move's next step: the environment's state, and a line in the
    /// story of the VM it is in — or going to — so the log keeps the move
    /// as it happened, step by step, rather than its first line alone.
    fn move_step(&self, env: &EnvironmentId, supervisor: &Supervisor, moving: &str, step: &str) {
        supervisor.move_step(&format!("{moving}: {step}"));
        if let Some(domain) = self.vm_log_domain_for(env) {
            self.note_vm(&domain, format!("{env}: {step}"));
        }
    }

    /// How a volume being carried is going, as the active step's detail:
    /// what has gone so far and how fast, and — carrying in, where the
    /// size is known — how much of it, and how long is left.
    fn carry_reporter(
        self: &Arc<Self>,
        env: &EnvironmentId,
        step: String,
        total: Option<u64>,
    ) -> Arc<dyn Fn(u64) + Send + Sync> {
        let (registry, env) = (self.clone(), env.clone());
        let began = std::time::Instant::now();
        Arc::new(move |done: u64| {
            if let Some(domain) = registry.vm_log_domain_for(&env) {
                registry.progress_vm(&domain, carry_words(&step, done, total, began.elapsed()));
            }
        })
    }

    /// A volume carried: how much, and in how long, in the story.
    fn carried(&self, env: &EnvironmentId, what: &str, bytes: u64, began: std::time::Instant) {
        if let Some(domain) = self.vm_log_domain_for(env) {
            self.note_vm(
                &domain,
                format!(
                    "{env}: {what}: {} in {}",
                    size_words(bytes),
                    duration_words(began.elapsed())
                ),
            );
        }
    }

    /// The last `n` lines of a VM's story.
    pub fn vm_log_tail(&self, domain: &str, n: usize) -> Vec<String> {
        let logs = self.vm_logs.lock().unwrap();
        logs.get(domain)
            .map(|lines| lines.iter().rev().take(n).rev().cloned().collect())
            .unwrap_or_default()
    }

    /// Which VM's story an environment's Virtual Machine log row shows,
    /// and whose progress its startup page hears ([`story_domain`]).
    pub fn vm_log_domain_for(&self, env: &EnvironmentId) -> Option<String> {
        // A move follows the VM it is going to as soon as that VM has a
        // name: its boot is the move's story, and the checkout names the
        // VM being left until it is placed — a move showed one line of
        // its own for minutes while the new VM's whole boot went to a log
        // nothing drew (2026-10-26).
        if let Some(target) = self.get(env).and_then(|s| s.move_target()) {
            return Some(target);
        }
        let placed = self
            .get(env)
            .and_then(|s| s.checkout().vm().map(str::to_string));
        if placed.is_some() {
            return placed;
        }
        let resolved = self.substrate().vm_details().map(|vm| vm.domain.clone());
        let pinned = pinned_primary_vm(&self.workspace_root);
        let logs = self.vm_logs.lock().unwrap();
        let told: Vec<&str> = logs.keys().map(String::as_str).collect();
        story_domain(None, resolved, pinned, &told)
    }

    /// Follow each VM's serial console into its story, once per VM: the
    /// guest's own account of its boot — kernel, systemd, sshd — and
    /// vmspawn's, read from the file its unit writes them to, a second at a
    /// time, off the main thread (David, 2026-09-21: "a Logs entry for the
    /// setup/boot activity for the VM"). A console file that is rewritten
    /// (emptied on every start, `provision::VmSession::start`) is read
    /// from its top again, with a line saying so; one that disappears (the
    /// VM was destroyed) ends the follower. What a guest writes there is
    /// its own to make as long as it likes, so it is read a bounded chunk
    /// a second ([`CONSOLE_CHUNK`]), made lines no longer than
    /// `console::LINE_CAP`, and the file emptied whenever it passes
    /// `provision::SERIAL_LOG_CAP` — the unit appends, so the guest's next
    /// line lands at the top, which reads as the console starting over.
    fn follow_vm_consoles(&self, vms: &[Vm]) {
        for vm in vms {
            if !self
                .console_followers
                .lock()
                .unwrap()
                .insert(vm.domain.clone())
            {
                continue;
            }
            let logs = self.vm_logs.clone();
            let events = self.events.clone();
            let followers = self.console_followers.clone();
            let domain = vm.domain.clone();
            let path = vm.serial_log_path();
            tokio::spawn(async move {
                let mut cursor: u64 = 0;
                let mut lines = crate::console::ConsoleLines::default();
                let mut seen = false;
                // systemd's two lines per event made one (`crate::console`).
                let mut fold = crate::console::ConsoleFold::default();
                let mut boot = crate::console::BeforeKernel::default();
                loop {
                    let read_path = path.clone();
                    let read =
                        tokio::task::spawn_blocking(move || read_console_from(&read_path, cursor))
                            .await
                            .unwrap_or(Ok(None));
                    match read {
                        Ok(Some((next, bytes))) => {
                            seen = true;
                            if next < cursor {
                                lines.restart();
                                boot.restart();
                                push_vm_log(
                                    &logs,
                                    &events,
                                    &domain,
                                    "[taste-ide] — the guest's console starts over —".into(),
                                );
                            }
                            cursor = next;
                            // Quiet for a poll: a kernel line held for the
                            // status line that never came is said now.
                            if bytes.is_empty() {
                                if let Some(line) = fold.flush() {
                                    push_vm_log(&logs, &events, &domain, line);
                                }
                            }
                            for line in lines.push(&bytes) {
                                let line = clean_console_line(&line);
                                if line.trim().is_empty() {
                                    continue;
                                }
                                for line in boot.push(&line) {
                                    for line in fold.push(&line) {
                                        push_vm_log(&logs, &events, &domain, line);
                                    }
                                }
                            }
                        }
                        Ok(None) if seen => break,
                        Ok(None) => {}
                        Err(e) => {
                            tracing::debug!("reading {}: {e}", path.display());
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
                followers.lock().unwrap().remove(&domain);
            });
        }
    }

    /// Stop every running Taste VM that no IDE owns (`Pool::unowned_vms`)
    /// and that is not still at work — run at the top of every reconcile,
    /// before this workspace asks the host for room. A VM runs on after its
    /// window closes, for as long as its guest's idle power-off allows
    /// (`provision::GUEST_IDLE_OFF_SCRIPT`), so each is asked first
    /// (`VmSession::detached_status`): one working — a busy marker, or its
    /// containers busy in the last couple of minutes — and not past its
    /// time is left running, and said, with what keeps it, since it may be
    /// what this project's VM is refused room for (David, 2026-12-02: "let
    /// things continue running while the IDE is detached"). The rest are
    /// stopped, a marked one's re-check run first, as its window's watcher
    /// would have (`disposable::run_recheck`). When the host had no room
    /// for one more VM, the ones just stopped are waited for, up to a
    /// minute, so the bring-up that follows finds the room they held. Said
    /// in the app log and on the startup page's own step, which names the
    /// projects by folder (`conclude_sweep`) — never in a toast as well,
    /// since the page already draws the step (David, 2026-10-22: "I don't
    /// need a toast for stopping other VMs when it's an explicit step in
    /// the spinup panel"). Returns the folders stopped, and those kept with
    /// why.
    async fn stop_unowned_vms(&self, pool: &crate::pool::Pool) -> (Vec<String>, Vec<String>) {
        let unowned = match pool.unowned_vms().await {
            Ok(unowned) if !unowned.is_empty() => unowned,
            _ => return (Vec::new(), Vec::new()),
        };
        // A step of the operation the banner's bar draws, ahead of the
        // VM's boot (David, 2026-09-22: "Shutting down unsupervised VMs
        // should be shown as a step in the progress bar banner").
        self.primary()
            .announce_preparing("stopping other projects' VMs that no window owns");
        let full = matches!(
            pool.room_for_one().await,
            Err(crate::pool::PoolError::AtCapacity { .. })
        );
        let mut stopped = Vec::new();
        let mut kept = Vec::new();
        for vm in &unowned {
            let status = pool.session().detached_status(vm).await;
            match crate::provision::sweep_verdict(status.as_ref()) {
                crate::provision::SweepVerdict::Keep(why) => {
                    let name = project_names(std::slice::from_ref(vm)).remove(0);
                    tracing::info!("{}: kept running for {name}: {why}", vm.domain);
                    kept.push(format!("{name}: {why}"));
                    continue;
                }
                crate::provision::SweepVerdict::Stop(why) => {
                    tracing::info!("{}: stopping, no window owns it: {why}", vm.domain);
                }
            }
            crate::disposable::run_recheck(&vm.domain).await;
            match pool.session().stop(vm).await {
                Ok(()) => stopped.push(vm.clone()),
                Err(e) => tracing::warn!("stopping unowned VM {}: {e:#}", vm.domain),
            }
        }
        if !kept.is_empty() {
            taste_core::app_log::push(
                "info",
                "substrate",
                &format!(
                    "Left {} of other projects running, still at work with no IDE window open \
                     ({})",
                    vms_words(kept.len()),
                    kept.join("; ")
                ),
            );
        }
        if stopped.is_empty() {
            return (Vec::new(), kept);
        }
        let names = project_names(&stopped);
        taste_core::app_log::push(
            "info",
            "substrate",
            &format!(
                "Stopped {} of other projects that had no IDE window open ({})",
                vms_words(names.len()),
                names.join(", ")
            ),
        );
        if full {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            for vm in &stopped {
                while std::time::Instant::now() < deadline
                    && pool
                        .session()
                        .state(vm)
                        .await
                        .is_ok_and(|state| state.is_up())
                {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            }
        }
        (names, kept)
    }

    /// The keepers' door ([`KeeperDoor`]).
    pub fn set_keeper_door(&self, door: Arc<dyn KeeperDoor>) {
        *self.keeper_door.lock().unwrap() = Some(door);
    }

    /// Who holds `root` — nobody, a keeper, or a window — and, for a
    /// keeper, how long it has, in seconds. Blocking.
    fn room_holder(&self, root: &Path) -> (taste_core::RoomHolder, Option<u64>) {
        use taste_core::RoomHolder;
        if root.as_os_str().is_empty() || !taste_core::instance::held_elsewhere(root) {
            return (RoomHolder::Nobody, None);
        }
        let door = self.keeper_door.lock().unwrap().clone();
        match door.and_then(|door| door.serving_for(root)) {
            Some(serving) => (RoomHolder::Keeper, Some(serving.as_secs())),
            None => (RoomHolder::Window, None),
        }
    }

    /// Every other project's VM running on this machine, as the wait for
    /// room draws it ([`Self::wait_for_room`]) and the startup page offers
    /// it when there is none: its folder, what it commits, who holds it,
    /// what is at work in it, and when it is stopped for the room.
    ///
    /// **A VM whose window has closed is a spot instance**: it runs on for
    /// its work while the host has room, and once its window has been
    /// closed for [`crate::provision::SPOT_AFTER`] it is stopped for a
    /// project that needs the room (David, 2026-12-10: "After the IDE
    /// closes and some minutes elapse, consider them like 'spot'
    /// instances"). How long it has been closed is the longest of what its
    /// guest says, how long a keeper has served it in its window's place,
    /// and how long this IDE has seen it with no window — the guest's
    /// count restarting with any stray client it takes for the IDE.
    pub async fn room_vms(&self) -> Vec<taste_core::RoomVm> {
        let pool = self.pool();
        let mine = crate::provision::vm_prefix(&self.workspace_root);
        let Ok(vms) = pool.session().list_all().await else {
            return Vec::new();
        };
        let memory: std::collections::HashMap<String, Option<u64>> = pool
            .session()
            .running_memory()
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
        let mut room = Vec::new();
        for vm in vms
            .into_iter()
            .filter(|vm| vm.state.is_up() && !vm.domain.starts_with(&mine))
        {
            let root = vm.workspace_root.clone();
            let (holder, kept_secs) = {
                let registry = self.me.get().and_then(std::sync::Weak::upgrade);
                match registry {
                    Some(registry) => {
                        tokio::task::spawn_blocking(move || registry.room_holder(&root))
                            .await
                            .unwrap_or((taste_core::RoomHolder::Window, None))
                    }
                    None => self.room_holder(&root),
                }
            };
            let status = pool.session().detached_status(&vm).await;
            let working = status
                .as_ref()
                .filter(|status| status.working())
                .map(crate::provision::DetachedStatus::working_words);
            let unwatched = {
                let mut seen = self.room_seen.lock().unwrap();
                if holder == taste_core::RoomHolder::Window {
                    seen.remove(&vm.domain);
                    None
                } else {
                    Some(
                        seen.entry(vm.domain.clone())
                            .or_insert_with(std::time::Instant::now)
                            .elapsed()
                            .as_secs(),
                    )
                }
            };
            // The longest of what says it: the guest's count restarts with
            // any client it takes for the IDE, and this IDE's own begins
            // only when it first looked; a keeper took over the moment its
            // window closed.
            let closed_secs = [status.as_ref().and_then(|s| s.left), unwatched, kept_secs]
                .into_iter()
                .flatten()
                .max();
            let spot = crate::provision::SPOT_AFTER.as_secs();
            let stops_in_secs = match holder {
                taste_core::RoomHolder::Window => None,
                _ if self.stop_now.lock().unwrap().contains(&vm.domain) => Some(0),
                // One that does not say whether anything in it is working
                // is stopped, as the launch's sweep stops it.
                _ if status.is_none() => Some(0),
                _ => Some(spot.saturating_sub(closed_secs.unwrap_or(0))),
            };
            room.push(taste_core::RoomVm {
                project: project_names(std::slice::from_ref(&vm)).remove(0),
                memory_mib: memory.get(&vm.domain).copied().flatten(),
                folder: vm.workspace_root.clone(),
                refused: self.room_refused.lock().unwrap().get(&vm.domain).cloned(),
                domain: vm.domain,
                holder,
                working,
                closed_secs,
                stops_in_secs,
            });
        }
        room
    }

    /// Wait for the host to have room for this workspace's VM, stopping
    /// the spot VMs that hold it as each comes due ([`Self::room_vms`]),
    /// and saying what it waits on as it waits (`Event::RoomWait`), with
    /// a Stop Now on the startup page that brings one forward
    /// ([`Self::stop_for_room`]) — David, 2026-12-10: "if we have to wait,
    /// let the IDE do that and keep me informed. Let me override it, too".
    /// A VM open in another window is waited on as well, never stopped:
    /// its window closing starts its clock. Gives up, leaving the ladder to
    /// refuse, only when no other project's VM is running at all.
    async fn wait_for_room(&self, pool: &crate::pool::Pool) {
        // Room is for a VM to boot. One of this workspace's already up
        // needs none, and the ladder resolves onto it: asked anyway, the
        // wait stopped remise's VM for a workspace whose VM was running
        // (2026-12-10).
        if pool
            .vms()
            .await
            .is_ok_and(|vms| vms.iter().any(|vm| vm.state.is_up()))
        {
            return;
        }
        let mut waited = false;
        let mut stopped: Vec<String> = Vec::new();
        self.waiting_for_room.store(true, Ordering::SeqCst);
        loop {
            if !matches!(
                pool.room_for_one().await,
                Err(crate::pool::PoolError::AtCapacity { .. })
            ) {
                break;
            }
            let room = self.room_vms().await;
            let due: Vec<&taste_core::RoomVm> = room
                .iter()
                .filter(|vm| vm.stops_in_secs == Some(0))
                .collect();
            if !due.is_empty() {
                // Said before it is done: a stop is up to a minute, and a
                // Stop Now pressed with nothing changing reads as a button
                // that does nothing.
                self.events.publish(Event::RoomWait { vms: room.clone() });
                for vm in due {
                    match self.stop_room_vm(pool, vm).await {
                        Ok(()) => stopped.push(vm.project.clone()),
                        Err(e) => {
                            tracing::warn!("{}: not stopped for room: {e:#}", vm.domain);
                            self.stop_now.lock().unwrap().remove(&vm.domain);
                            self.room_seen.lock().unwrap().remove(&vm.domain);
                            self.room_refused
                                .lock()
                                .unwrap()
                                .insert(vm.domain.clone(), format!("{e:#}"));
                        }
                    }
                }
                continue;
            }
            // Nothing but this workspace's own VMs holds the room: no wait
            // brings it, and the ladder says so. One a window holds is
            // waited on too, since its window closing starts its clock.
            if room.is_empty() {
                break;
            }
            let next = room
                .iter()
                .filter_map(|vm| vm.stops_in_secs)
                .min()
                .unwrap_or(15);
            if !waited {
                taste_core::app_log::push(
                    "info",
                    "substrate",
                    "This machine has no room for this workspace's VM: waiting for other \
                     projects' VMs whose windows have closed",
                );
                self.primary().announce_preparing(
                    "waiting for room held by other projects' VMs that no window owns",
                );
            }
            waited = true;
            self.events.publish(Event::RoomWait { vms: room });
            let nap = std::time::Duration::from_secs(next.clamp(1, 15));
            tokio::select! {
                () = tokio::time::sleep(nap) => {}
                () = self.room_wake.notified() => {}
            }
        }
        self.waiting_for_room.store(false, Ordering::SeqCst);
        self.stop_now.lock().unwrap().clear();
        if waited {
            self.events.publish(Event::RoomWait { vms: Vec::new() });
        }
        if !stopped.is_empty() {
            let room = match pool.memory_room().await {
                Ok(room) => format!(" {}", room_words(&room)),
                Err(_) => String::new(),
            };
            self.conclude(
                taste_core::StartupStage::Sweep,
                format!(
                    "Stopped {} of other projects to make room ({}).{room}",
                    vms_words(stopped.len()),
                    stopped.join(", ")
                ),
            );
        }
    }

    /// Stop another project's VM for the room this workspace needs: its
    /// keeper stood down first, refused while a window holds it, its
    /// marked re-check run as the sweep's is (`disposable::run_recheck`),
    /// and waited for, up to a minute, so what follows finds the memory
    /// free.
    async fn stop_room_vm(
        &self,
        pool: &crate::pool::Pool,
        room: &taste_core::RoomVm,
    ) -> Result<()> {
        let vm = pool
            .session()
            .list_all()
            .await?
            .into_iter()
            .find(|vm| vm.domain == room.domain)
            .with_context(|| format!("no VM {} on this machine", room.domain))?;
        if vm
            .domain
            .starts_with(&crate::provision::vm_prefix(&self.workspace_root))
        {
            bail!("{} is this workspace's own VM", vm.domain);
        }
        let root = vm.workspace_root.clone();
        let door = self.keeper_door.lock().unwrap().clone();
        let held = tokio::task::spawn_blocking(move || {
            if root.as_os_str().is_empty() {
                return false;
            }
            if let Some(door) = door.filter(|door| door.serving_for(&root).is_some()) {
                door.stand_down(&root);
            }
            taste_core::instance::held_elsewhere(&root)
        })
        .await
        .unwrap_or(true);
        if held {
            bail!(
                "{} is open in an IDE, which stops its VM itself",
                room.project
            );
        }
        if !vm.state.is_up() {
            return Ok(());
        }
        crate::disposable::run_recheck(&vm.domain).await;
        pool.session().stop(&vm).await?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < deadline
            && pool
                .session()
                .state(&vm)
                .await
                .is_ok_and(|state| state.is_up())
        {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        self.room_seen.lock().unwrap().remove(&vm.domain);
        self.room_refused.lock().unwrap().remove(&vm.domain);
        taste_core::app_log::push(
            "info",
            "substrate",
            &format!(
                "Stopped {}'s VM to make room for this workspace's{}",
                room.project,
                if self.stop_now.lock().unwrap().remove(&vm.domain) {
                    ", as asked"
                } else {
                    ": its window had been closed long enough"
                }
            ),
        );
        Ok(())
    }

    /// The startup page's Stop Now: `domain` stopped for the room without
    /// waiting out its time. While this workspace waits for room, the wait
    /// does it at once; otherwise — the start already refused — it is
    /// stopped here, and the start tried again.
    pub async fn stop_for_room(self: &Arc<Self>, domain: &str) -> Result<()> {
        self.room_refused.lock().unwrap().remove(domain);
        self.stop_now.lock().unwrap().insert(domain.to_string());
        if self.waiting_for_room.load(Ordering::SeqCst) {
            self.room_wake.notify_one();
            return Ok(());
        }
        let room = self
            .room_vms()
            .await
            .into_iter()
            .find(|vm| vm.domain == domain)
            .with_context(|| format!("{domain} is not running"))?;
        let stopped = self.stop_room_vm(&self.pool(), &room).await;
        self.stop_now.lock().unwrap().remove(domain);
        stopped?;
        self.reconcile().await;
        Ok(())
    }

    /// What a startup step came to, for the startup page's row: said once
    /// the step is done, as what is now true.
    pub fn conclude(&self, stage: taste_core::StartupStage, summary: impl Into<String>) {
        let summary = summary.into();
        tracing::info!("startup {stage:?}: {summary}");
        self.events
            .publish(Event::StartupConcluded { stage, summary });
    }

    /// The sweep's conclusion: how many VMs it stopped, those it left at
    /// work and why, and the memory the room check now sees for this IDE's
    /// VMs.
    async fn conclude_sweep(&self, pool: &crate::pool::Pool, stopped: &[String], kept: &[String]) {
        let mut stopped = match (stopped.len(), kept.len()) {
            (0, 0) => "No unused VMs were running.".to_string(),
            (0, _) => String::new(),
            (n, _) => format!(
                "Stopped {} unused {} ({}).",
                n,
                vms_noun(n),
                stopped.join(", ")
            ),
        };
        if !kept.is_empty() {
            if !stopped.is_empty() {
                stopped.push(' ');
            }
            stopped.push_str(&format!(
                "Left {} at work ({}).",
                vms_words(kept.len()),
                kept.join("; ")
            ));
        }
        let summary = match pool.memory_room().await {
            Ok(room) => format!("{stopped} {}", room_words(&room)),
            Err(_) => stopped,
        };
        self.conclude(taste_core::StartupStage::Sweep, summary);
    }

    /// The guest image's and the VM's conclusions, once the ladder has
    /// resolved onto the workspace's VM (the guest image's own conclusion
    /// is `guest_image_words`, said when that step is done). `fetched`
    /// says the image came down in this
    /// start; `was_running` that the VM was already up before it; `took`
    /// how long the bring-up was.
    async fn conclude_vm(
        &self,
        pool: &crate::pool::Pool,
        fetched: bool,
        was_running: bool,
        took: std::time::Duration,
    ) {
        let substrate = self.substrate();
        let Some(vm) = substrate.vm_details().cloned() else {
            return;
        };
        let Ok(image) = crate::guest::image() else {
            return;
        };

        if let Some(facts) = substrate.vm_facts() {
            let size = format!(
                "{} vCPUs, {:.1} GiB",
                facts.cpus,
                facts.memory_mib as f64 / 1024.0
            );
            let mut words = if was_running {
                format!("Already running: {size}")
            } else if fetched {
                format!("Booted: {size}")
            } else {
                // The boot's own time, kept for the next one's estimate; a
                // boot that waited on the guest image's download is not.
                let root = self.workspace_root.clone();
                let _ =
                    tokio::task::spawn_blocking(move || crate::timings::record_boot(&root, took))
                        .await;
                format!("Booted in {}: {size}", duration_words(took))
            };
            match (
                pool.session().release_of(&vm).await,
                pool.outdated(&vm, &image).await,
            ) {
                (Some(release), Some(_)) if release == image.release => {
                    words.push_str(&format!(
                        ", on {release}, made before its golden base; its environments move to \
                         a VM on it"
                    ));
                }
                (Some(release), Some(_)) => {
                    words.push_str(&format!(
                        ", on {release} — behind stable's {}; its environments move to a VM \
                         on the new release",
                        image.release
                    ));
                }
                (Some(release), None) => words.push_str(&format!(", on {release}")),
                (None, _) => {}
            }
            words.push('.');
            self.conclude(taste_core::StartupStage::Vm, words);
        }
    }

    /// The workspace's resources as one tree (`crate::resources`): each VM
    /// of the pool, and under each one that runs, every container of the
    /// workspace's in it with its image and volumes, and what none uses.
    /// Three podman calls per running VM, against its own substrate.
    pub async fn workspace_resources(&self) -> Vec<crate::resources::ResourceRow> {
        use crate::resources::{self, ResourceRow, Role, VmListing};
        let workspace = environment::workspace_key(&self.workspace_root);
        let envs: Vec<String> = self.ids().iter().map(ToString::to_string).collect();
        let grants: BTreeMap<String, String> = self
            .list()
            .iter()
            .filter_map(|s| {
                s.applied_grant()
                    .map(|grant| (s.id().to_string(), format!("{} granted", grant.describe())))
            })
            .collect();
        let mut rows = Vec::new();
        for vm in self.pool_resources().await {
            let domain = vm.name.clone();
            let up = !["stopped", "shut off", "paused"]
                .iter()
                .any(|state| vm.status.starts_with(state));
            rows.push(ResourceRow {
                info: vm,
                role: Role::Vm,
                depth: 0,
                key: format!("vm:{domain}"),
                parent: None,
                env: None,
                vm: Some(domain.clone()),
            });
            let Some(substrate) = self.substrate_of_vm(&domain).filter(|_| up) else {
                continue;
            };
            let ids = podman_out(
                &substrate,
                &[
                    "ps",
                    "-aq",
                    "--filter",
                    &format!("label={}={workspace}", environment::LABEL_WORKSPACE),
                ],
            )
            .await
            .unwrap_or_default();
            let ids: Vec<&str> = ids.split_whitespace().collect();
            let containers = if ids.is_empty() {
                Vec::new()
            } else {
                let mut args = vec!["inspect", "--format", resources::INSPECT_FORMAT];
                args.extend(ids.iter().copied());
                resources::parse_inspect(&podman_out(&substrate, &args).await.unwrap_or_default())
            };
            let images = resources::parse_images(
                &podman_out(
                    &substrate,
                    &["images", "--format", resources::IMAGES_FORMAT],
                )
                .await
                .unwrap_or_default(),
            );
            let volumes: Vec<String> =
                podman_out(&substrate, &["volume", "ls", "--format", "{{.Name}}"])
                    .await
                    .unwrap_or_default()
                    .lines()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string)
                    .collect();
            rows.extend(resources::vm_tree(
                &VmListing {
                    domain: &domain,
                    containers: &containers,
                    images: &images,
                    volumes: &volumes,
                },
                &workspace,
                &envs,
                &grants,
            ));
        }
        rows
    }

    /// Every VM of the pool as a Resources row, whether or not the ladder
    /// has resolved onto it. The row exists from the moment the VM
    /// does, so a VM that is still booting is on the list while the banner
    /// says it is (David, 2026-09-21: "I should already see the VM in
    /// resources at this stage"). A VM the registry has brought up says
    /// what it costs, in `VmFacts::summary`'s words; one it has not says
    /// what state its unit is in. The words matter: the console reads the
    /// row's state from them (`stopped`, `shut off`) because a render on
    /// the main thread cannot ask the user's systemd.
    pub async fn pool_resources(&self) -> Vec<crate::supervisor::ResourceInfo> {
        use crate::provision::VmState;
        use crate::supervisor::{ResourceInfo, ResourceKind};
        let pool = self.pool();
        let Ok(vms) = pool.all_vms().await else {
            return Vec::new();
        };
        vms.into_iter()
            .map(|vm| {
                // A cloud host says where it is, and that a stopped one is
                // the ordinary state of one nothing runs in.
                let place = vm
                    .cloud
                    .as_ref()
                    .map(|place| format!("Google Cloud, {} on {} · ", place.zone, place.machine));
                let brought_up = self
                    .substrate_of_vm(&vm.domain)
                    .and_then(|substrate| substrate.vm_facts().cloned())
                    // The facts are the registry's memory of the VM; when
                    // its unit disagrees about whether it runs, the unit is
                    // right and the memory is stale.
                    .filter(|facts| facts.running == (vm.state == VmState::Running));
                let status = match (brought_up, &vm.state) {
                    // Frozen by the disk guard, and amber on the console
                    // for its first word.
                    (_, VmState::Paused) => {
                        format!("paused — {}", crate::provision::paused_reason(&vm.domain))
                    }
                    (Some(facts), _) => facts.summary(),
                    (None, VmState::ShutOff) if vm.is_cloud() => {
                        "stopped — starts with the next environment started in it".into()
                    }
                    (None, VmState::Running) => "booting — not answering yet".into(),
                    (None, VmState::ShutOff) => "shut off".into(),
                    (None, VmState::Other(state)) => state.clone(),
                };
                let status = format!("{}{status}", place.unwrap_or_default());
                ResourceInfo {
                    kind: ResourceKind::Substrate,
                    name: vm.domain.clone(),
                    id: vm.domain,
                    status,
                    up_since: None,
                }
            })
            .collect()
    }

    /// Reconnect every files service that has died: a new keeper for each
    /// VM whose cached one is gone, handed to the environments in it, and
    /// the primary's panes re-aimed at it (`Event::CheckoutMoved`, same
    /// place, new service). Blocking; the backlog's Refresh runs it, which
    /// is the user's way back from a keeper that stopped answering.
    /// Returns how many were reconnected.
    pub fn revive_keepers(&self) -> Result<usize> {
        let mut revived = 0;
        for domain in self.vm_domains() {
            let dead = self
                .keepers
                .lock()
                .unwrap()
                .get(&domain)
                .is_none_or(|keeper| !keeper.alive());
            if !dead {
                continue;
            }
            let Some(vm) = self
                .substrate_of_vm(&domain)
                .and_then(|s| s.vm_details().cloned())
            else {
                continue;
            };
            let keeper = self
                .keeper_for(&vm)
                .with_context(|| format!("reconnecting the files service for VM {domain}"))?;
            for supervisor in self.list() {
                if supervisor.checkout().vm() != Some(domain.as_str()) {
                    continue;
                }
                supervisor.set_keeper(keeper.clone());
                if supervisor.id().is_primary() {
                    self.events.publish(Event::CheckoutMoved {
                        env: EnvironmentId::primary(),
                        checkout: supervisor.checkout(),
                        files: Files::Remote(keeper.clone()),
                    });
                }
            }
            taste_core::app_log::push(
                "info",
                "environments",
                &format!("the files service for VM {domain} was reconnected"),
            );
            revived += 1;
        }
        Ok(revived)
    }

    /// The substrate of one VM of the pool, when the registry has it.
    pub fn substrate_of_vm(&self, domain: &str) -> Option<Arc<Substrate>> {
        if let Some(vm) = self.substrate().vm_details() {
            if vm.domain == domain {
                return Some(self.substrate());
            }
        }
        self.substrates.lock().unwrap().get(domain).cloned()
    }

    /// Record a VM of the pool as brought up, and point every environment
    /// whose checkout is in it at it.
    fn register_vm(&self, vm: &Vm, facts: crate::provision::VmFacts) -> Arc<Substrate> {
        let sandboxed = self.substrate().target().sandboxed();
        let substrate = Arc::new(Substrate::vm(vm, facts, sandboxed));
        self.substrates
            .lock()
            .unwrap()
            .insert(vm.domain.clone(), substrate.clone());
        for supervisor in self.list() {
            if supervisor.checkout().vm() == Some(vm.domain.as_str()) {
                supervisor.set_substrate(substrate.clone());
            }
        }
        substrate
    }

    /// Point the workspace at the substrate the ladder resolved.
    ///
    /// Every supervisor and every [`ExecContext`] together, in one place —
    /// each at the substrate its own checkout can run on
    /// ([`Self::substrate_for`]).
    pub fn set_substrate(&self, substrate: Arc<Substrate>) {
        if let (Some(vm), Some(facts)) = (substrate.vm_details(), substrate.vm_facts()) {
            self.substrates.lock().unwrap().insert(
                vm.domain.clone(),
                Arc::new(Substrate::vm(
                    vm,
                    facts.clone(),
                    substrate.target().sandboxed(),
                )),
            );
        }
        *self.substrate.lock().unwrap() = substrate;
        for supervisor in self.environments.lock().unwrap().values() {
            supervisor.set_substrate(self.substrate_for(&supervisor.checkout()));
        }
    }

    /// Ask every environment whether the container it believes in is still
    /// there, and demote the ones that are not.
    ///
    /// The case this exists for is a **recreated machine**: the substrate
    /// is cattle, the containers die with it, and the supervisors' state
    /// lives on the host and does not. Called at reconcile time and
    /// available to anything that has reason to suspect the substrate moved
    /// under it.
    pub async fn reconcile_containers(&self) {
        for supervisor in self.list() {
            supervisor.reconcile_container_presence().await;
        }
    }

    /// What the agent environments take on disk right now, as last
    /// measured. Cheap: a sum over cached samples, no filesystem touched.
    pub fn disk_budget(&self) -> DiskBudget {
        let now = std::time::Instant::now();
        let mut budget = DiskBudget {
            budget_bytes: environment::MAX_ORCHESTRATED_DISK_BYTES,
            ..DiskBudget::default()
        };
        for supervisor in self.list() {
            if supervisor.id().is_primary() {
                continue;
            }
            match supervisor.measured_disk() {
                None => budget.unmeasured += 1,
                Some(sample) => {
                    budget.used_bytes += sample.budget_bytes;
                    budget.measured += 1;
                    budget.unmeasured_volumes += sample.unmeasured_volumes;
                    let age = now.saturating_duration_since(sample.at).as_secs();
                    budget.oldest_seconds =
                        Some(budget.oldest_seconds.map_or(age, |old| old.max(age)));
                }
            }
        }
        budget
    }

    /// What the disk under the environments has left, asked now.
    ///
    /// The environments' own volume rather than the workspace's: the clone
    /// lands here, so this is the filesystem a clone can fill. Answered even
    /// before the directory exists — `free_bytes` walks up to the nearest
    /// ancestor that does — which is what a workspace whose first
    /// environment has yet to be created needs.
    pub fn free_disk(&self) -> FreeDisk {
        FreeDisk {
            free_bytes: match *self.free_disk_for_tests.lock().unwrap() {
                Some(pretend) => pretend,
                None => environment::free_bytes(&self.environments_base),
            },
            floor_bytes: environment::MIN_FREE_DISK_BYTES,
            volume: self.environments_base.clone(),
        }
    }

    /// Answer [`Self::free_disk`] with this instead of asking the kernel.
    #[doc(hidden)]
    pub fn set_free_disk_for_tests(&self, free_bytes: Option<u64>) {
        *self.free_disk_for_tests.lock().unwrap() = Some(free_bytes);
    }

    /// Walk every agent environment once and cache what it costs.
    ///
    /// One at a time rather than joined: this is filesystem work on a
    /// machine whose user is compiling, and six concurrent walks would be
    /// the IDE competing with the build it exists to run.
    pub async fn measure_disk(&self) {
        for supervisor in self.list() {
            if supervisor.id().is_primary() {
                continue;
            }
            supervisor
                .measure_disk(environment::DISK_BUDGET_SCOPE)
                .await;
        }
    }

    /// Start the background measurement: a walk now, and another every
    /// [`environment::DiskBudgetScope::measurement_interval`].
    ///
    /// The cadence is here rather than in the window because the budget is
    /// a fact about the workspace, and the gates that read it are served on
    /// sockets that answer whether or not anyone has the IDE open. It stops
    /// when the registry is dropped — the task holds a `Weak`, so a closed
    /// workspace does not keep walking its own disk.
    /// Read every running VM's counters on the sparkline's cadence and keep
    /// five minutes of each (`VmUsage`; David, 2026-09-21: "The VM section
    /// should have graphs for resource usage"). One `VmSession::vm_stats` per
    /// VM per five seconds, on the runtime; the first reading of a VM is
    /// the baseline for the differences and draws nothing.
    pub fn start_vm_meter(self: &Arc<Self>) {
        if self.vm_meter_started.swap(true, Ordering::SeqCst) {
            return;
        }
        // Cloud hosts nothing runs in are stopped on the same clock's
        // lifetime: for as long as this window is the workspace's.
        {
            let weak = Arc::downgrade(self);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    let Some(registry) = weak.upgrade() else {
                        break;
                    };
                    registry.stop_idle_cloud_hosts().await;
                }
            });
        }
        // The host's disk guarded against a guest writing it full
        // (`VmSession::guard_disk`): a statfs every three seconds, and the
        // VMs' units read only while the host is short, or every fifth look
        // to thaw what an earlier window froze.
        {
            let weak = Arc::downgrade(self);
            tokio::spawn(async move {
                let session = crate::provision::VmSession::new();
                let mut looks: u32 = 0;
                loop {
                    tokio::time::sleep(crate::sizing::DISK_GUARD_EVERY).await;
                    if weak.strong_count() == 0 {
                        break;
                    }
                    let (_, warning) = session.guard_disk(looks.is_multiple_of(5)).await;
                    if let (Some(warning), Some(registry)) = (warning, weak.upgrade()) {
                        taste_core::app_log::push("warn", "substrate", &warning);
                        registry.events.publish(taste_core::Event::Toast(warning));
                    }
                    looks = looks.wrapping_add(1);
                }
            });
        }
        // The host's room, watched while its VMs write to it
        // (`VmSession::watch_disk`), on a clock of its own: a build can
        // write gigabytes in a minute.
        {
            let weak = Arc::downgrade(self);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(crate::sizing::DISK_CHECK_EVERY).await;
                    let Some(registry) = weak.upgrade() else {
                        break;
                    };
                    registry.watch_disks().await;
                }
            });
        }
        // A container the guest kernel stopped giving CPU to after the host
        // slept, let go (`crate::stall`): everything in it, every exec into
        // it, and the chat waiting on that exec stood still until it was.
        {
            let weak = Arc::downgrade(self);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(crate::stall::CHECK_EVERY).await;
                    let Some(registry) = weak.upgrade() else {
                        break;
                    };
                    registry.unstick_containers().await;
                }
            });
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let session = crate::provision::VmSession::new();
            let mut ticks = 0u32;
            loop {
                tokio::time::sleep(taste_core::activity::BUCKET).await;
                let Some(registry) = weak.upgrade() else {
                    break;
                };
                // The host first, whatever VMs there are: its counters,
                // off the reactor, and every sixth tick what its VMs
                // commit of its memory, which asks systemd.
                let host = tokio::task::spawn_blocking(|| {
                    crate::host::read(&crate::provision::disks_dir())
                })
                .await;
                if let Ok(stats) = host {
                    registry
                        .host_meter
                        .lock()
                        .unwrap()
                        .take(std::time::Instant::now(), stats);
                }
                if ticks.is_multiple_of(6) {
                    if let Ok(room) = registry.pool().memory_room().await {
                        registry.host_meter.lock().unwrap().usage.room = Some(room);
                    }
                }
                ticks = ticks.wrapping_add(1);
                for domain in registry.vm_domains() {
                    let Some(substrate) = registry.substrate_of_vm(&domain) else {
                        continue;
                    };
                    let (Some(vm), Some(facts)) = (substrate.vm_details(), substrate.vm_facts())
                    else {
                        continue;
                    };
                    // A cloud host's counters are GCP's, not this host's.
                    if vm.is_cloud() {
                        continue;
                    }
                    // Down, or not read: no baseline kept, so the next
                    // reading starts one rather than being measured against
                    // a boot that is over.
                    let Ok(stats) = session.vm_stats(vm).await else {
                        if let Some(meter) = registry.vm_meters.lock().unwrap().get_mut(&domain) {
                            meter.last = None;
                        }
                        continue;
                    };
                    let now = std::time::Instant::now();
                    // In a block of its own: the guard must be gone before
                    // the await below, or the task cannot cross threads.
                    {
                        let mut meters = registry.vm_meters.lock().unwrap();
                        let meter = meters.entry(domain.clone()).or_insert(VmMeter {
                            last: None,
                            usage: VmUsage::default(),
                        });
                        if let Some((then, before)) = meter.last {
                            let seconds = now.duration_since(then).as_secs_f64().max(0.001);
                            let vcpus = facts.cpus.max(1) as f64;
                            let cpu = (stats.cpu_time_ns.saturating_sub(before.cpu_time_ns) as f64
                                / 1e9
                                / seconds
                                / vcpus
                                * 100.0)
                                .round()
                                .clamp(0.0, 100.0) as u16;
                            let (disk, network, memory_mib) = meter_rates(&before, &stats, seconds);
                            // A memory not read this time is the last one
                            // drawn, not a dip to nothing.
                            let memory_mib = memory_mib.unwrap_or(meter.usage.memory_now_mib);
                            meter.usage.push(cpu, memory_mib, disk, network);
                        }
                        meter.last = Some((now, stats));
                    }
                    let changed = {
                        let mut paused = registry.paused_vms.lock().unwrap();
                        if stats.frozen {
                            paused.insert(domain.clone())
                        } else {
                            paused.remove(&domain)
                        }
                    };
                    if changed {
                        registry.vm_paused_changed(&domain, stats.frozen);
                    }
                    // The ports' counters, from the same VM on the same
                    // cadence: one `nft -j list` over ssh, off the reactor —
                    // and not from a frozen guest, which answers nothing.
                    if stats.frozen {
                        continue;
                    }
                    // Its containers', the same way: one `podman stats`
                    // through the forwarded socket for all of them.
                    registry.meter_containers(&domain, &substrate, now).await;
                    let keys = crate::keys::Keys::for_workspace(&registry.workspace_root);
                    let vm_for_ports = vm.clone();
                    let counters = tokio::task::spawn_blocking(move || {
                        crate::ports::read_counters(&keys, &vm_for_ports)
                    })
                    .await;
                    if let Ok(Ok(counters)) = counters {
                        registry.record_port_counters(now, &counters);
                    }
                }
                drop(registry);
            }
        });
    }

    /// Whether `env`'s VM is paused, and why, as its row says it: a chat
    /// waiting on that environment says so rather than waiting on a
    /// channel that cannot open while its VM is frozen.
    pub fn paused_vm_of(&self, env: &EnvironmentId) -> Option<String> {
        self.get(env)?.vm_paused()
    }

    /// `domain` was paused, or went on. Either way its running
    /// environments say their state again, so what waits on them reads
    /// the change (a chat's line names the pause; its held agent tries its
    /// channel again once the VM goes on). Going on, its files service is
    /// connected again first: the pause outlasts the ssh under the
    /// keeper's pipe and the forwarded podman socket, and before this a
    /// VM that went on came back with neither its files nor its agents
    /// until a Refresh (2026-12-06).
    fn vm_paused_changed(self: &Arc<Self>, domain: &str, paused: bool) {
        tracing::info!(
            "{domain}: {}",
            if paused {
                "read paused; its environments say so"
            } else {
                "going on; its files service and channels are connected again"
            }
        );
        // Said to each of its environments first, so nothing asks a frozen
        // VM from here on, and what was refused for it asks again below.
        let why = paused.then(|| crate::provision::paused_reason(domain));
        for supervisor in self.list() {
            if supervisor.checkout().vm() == Some(domain) {
                supervisor.set_vm_paused(why.clone());
            }
        }
        let registry = self.clone();
        let domain = domain.to_string();
        tokio::spawn(async move {
            if !paused {
                let revived = {
                    let registry = registry.clone();
                    tokio::task::spawn_blocking(move || registry.revive_keepers()).await
                };
                match revived {
                    Ok(Err(e)) => tracing::warn!("{domain}: reconnecting its files service: {e:#}"),
                    Ok(Ok(n)) if n > 0 => {
                        tracing::info!("{domain}: its files service reconnected")
                    }
                    _ => {}
                }
            }
            for supervisor in registry.list() {
                if supervisor.checkout().vm() == Some(domain.as_str()) {
                    supervisor.republish_running();
                }
            }
        });
    }

    /// Turn one reading of every counter into a bucket per (environment,
    /// port, direction): the difference from the last reading, per second,
    /// in KiB. The first reading of a counter is its baseline.
    fn record_port_counters(&self, now: std::time::Instant, counters: &[crate::ports::Counter]) {
        let mut last = self.port_counters_last.lock().unwrap();
        let mut traffic = self.port_traffic.lock().unwrap();
        let mut rates: BTreeMap<(String, u16), (u32, u32)> = BTreeMap::new();
        for counter in counters {
            let Some((env, ingress)) = crate::ports::env_of_chain(&counter.chain) else {
                continue;
            };
            let key = (env.to_string(), counter.port, ingress);
            let rate = match last.insert(key, (now, counter.bytes)) {
                Some((then, before)) => {
                    let seconds = now.duration_since(then).as_secs_f64().max(0.001);
                    (counter.bytes.saturating_sub(before) as f64 / 1024.0 / seconds).round() as u32
                }
                None => continue,
            };
            let entry = rates
                .entry((env.to_string(), counter.port))
                .or_insert((0, 0));
            if ingress {
                entry.0 = rate;
            } else {
                entry.1 = rate;
            }
        }
        for ((env, port), (ingress, egress)) in rates {
            traffic
                .entry((env, port))
                .or_default()
                .push(ingress, egress);
        }
    }

    /// Bytes through each of `env`'s published ports, by host port, as the
    /// counters have read them: the last five minutes.
    pub fn port_traffic(
        &self,
        env: &EnvironmentId,
    ) -> std::collections::HashMap<u16, crate::ports::PortTraffic> {
        let (input, _) = crate::ports::chains(env);
        let key = input.trim_start_matches("in_").to_string();
        self.port_traffic
            .lock()
            .unwrap()
            .iter()
            .filter(|((owner, _), _)| *owner == key)
            .map(|((_, port), traffic)| (*port, traffic.clone()))
            .collect()
    }

    /// One reading of every container running in `domain`, onto its
    /// meter; a container no longer listed has its meter dropped. A
    /// `podman stats` that fails or hangs reads nothing this time, and the
    /// next starts the differences again rather than spanning the gap.
    async fn meter_containers(&self, domain: &str, substrate: &Substrate, now: std::time::Instant) {
        let stdout = podman_out(
            substrate,
            &["stats", "--no-stream", "--format", CONTAINER_STATS_FORMAT],
        )
        .await;
        let mut meters = self.container_meters.lock().unwrap();
        let Some(stdout) = stdout else {
            for meter in meters.values_mut().filter(|m| m.domain == domain) {
                meter.last = None;
            }
            return;
        };
        let read = parse_container_stats(&stdout);
        meters.retain(|name, meter| meter.domain != domain || read.iter().any(|(n, _)| n == name));
        for (name, counters) in read {
            let meter = meters.entry(name).or_insert_with(|| ContainerMeter {
                domain: domain.to_string(),
                last: None,
                usage: VmUsage::default(),
            });
            if let Some((then, before)) = meter.last {
                // A counter that went backwards is a container started
                // again under the same name: this reading is its baseline.
                if counters.cpu_ns >= before.cpu_ns {
                    let seconds = now.duration_since(then).as_secs_f64();
                    let (cpu, memory, network) = container_rates(&before, &counters, seconds);
                    meter.usage.push(cpu, memory, 0, network);
                }
            }
            meter.last = Some((now, counters));
        }
    }

    /// Every metered container's last five minutes, by name: CPU in
    /// hundredths of one CPU, and no disk ([`container_rates`]).
    pub fn container_usage(&self) -> Vec<(String, VmUsage)> {
        self.container_meters
            .lock()
            .unwrap()
            .iter()
            .map(|(name, meter)| (name.clone(), meter.usage.clone()))
            .collect()
    }

    /// This host's last five minutes.
    pub fn host_usage(&self) -> crate::host::HostUsage {
        self.host_meter.lock().unwrap().usage.clone()
    }

    /// Every metered VM's last five minutes, by domain.
    pub fn vm_usage(&self) -> Vec<(String, VmUsage)> {
        self.vm_meters
            .lock()
            .unwrap()
            .iter()
            .map(|(domain, meter)| (domain.clone(), meter.usage.clone()))
            .collect()
    }

    pub fn start_disk_meter(self: &Arc<Self>) {
        if self.disk_meter_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let interval = environment::DISK_BUDGET_SCOPE.measurement_interval();
            loop {
                let Some(registry) = weak.upgrade() else {
                    break;
                };
                registry.measure_disk().await;
                drop(registry);
                tokio::time::sleep(interval).await;
            }
        });
    }

    /// The IDE-owned directory holding one environment's state.
    pub fn env_dir(&self, id: &EnvironmentId) -> PathBuf {
        self.environments_base
            .join(environment::workspace_key(&self.workspace_root))
            .join(id.as_str())
    }

    /// An environment's checkout: the main one for the primary, its clone
    /// otherwise.
    pub fn env_repo(&self, id: &EnvironmentId) -> PathBuf {
        if id.is_primary() {
            self.workspace_root.clone()
        } else {
            self.env_dir(id).join("repo")
        }
    }

    /// The environment backing the main checkout. Always present.
    pub fn primary(&self) -> Arc<Supervisor> {
        self.get(&EnvironmentId::primary())
            .expect("the primary environment always exists")
    }

    pub fn get(&self, id: &EnvironmentId) -> Option<Arc<Supervisor>> {
        self.environments.lock().unwrap().get(id).cloned()
    }

    /// Let go of every environment's ports on this host, leaving their
    /// tunnels ([`Supervisor::release_ports`]).
    pub fn release_ports(&self) {
        for supervisor in self.list() {
            supervisor.release_ports();
        }
    }

    /// Every environment, primary first, then the rest by slug.
    pub fn list(&self) -> Vec<Arc<Supervisor>> {
        let environments = self.environments.lock().unwrap();
        let mut out: Vec<Arc<Supervisor>> = environments
            .values()
            .filter(|s| !s.id().is_primary())
            .cloned()
            .collect();
        if let Some(primary) = environments.get(&EnvironmentId::primary()) {
            out.insert(0, primary.clone());
        }
        out
    }

    pub fn ids(&self) -> Vec<EnvironmentId> {
        self.list().iter().map(|s| s.id().clone()).collect()
    }

    /// Register a supervisor for an environment whose clone already exists.
    ///
    /// Both entry points come through here — a freshly cloned environment
    /// and one restored from disk — and both announce themselves the same
    /// way, because a restored environment needs its MCP socket bound
    /// exactly as much as a new one does.
    fn adopt(&self, id: EnvironmentId) -> Arc<Supervisor> {
        self.adopt_identity(self.identity_on_disk(&id))
    }

    fn adopt_identity(&self, identity: EnvironmentIdentity) -> Arc<Supervisor> {
        let id = identity.id.clone();
        // A fresh context per environment: each supervisor points its own
        // at its own container. There is no shared target to race over, and
        // a clone never inherits the self-hosting "the IDE's container is
        // the environment" flag — that is true of the primary alone.
        let supervisor = self.make_supervisor(identity, ExecContext::for_cloned_environment());
        // A checkout in a VM whose keeper is already connected gets its
        // files at once; one whose keeper is not is connected by
        // `reconcile`, and refuses reads by name until then.
        if let Checkout::Remote { vm, .. } = supervisor.checkout() {
            let keeper = self.keepers.lock().unwrap().get(&vm).cloned();
            if let Some(keeper) = keeper {
                supervisor.set_keeper(keeper);
            }
        }
        self.environments
            .lock()
            .unwrap()
            .insert(id.clone(), supervisor.clone());
        self.events.publish(Event::EnvironmentCreated { env: id });
        supervisor
    }

    /// [`Self::place_primary`] in the workspace's resolved VM, one caller
    /// at a time. Refuses, saying so, while the VM is still coming up —
    /// reconcile places the primary and starts it on its own once it is —
    /// and when the workspace resolved to something with no VM in it.
    pub fn place_primary_now(&self) -> Result<Option<crate::peer::PeerSync>> {
        let _one_at_a_time = self.placing_primary.lock().unwrap();
        let substrate = self.substrate();
        let Some(vm) = substrate.vm_details().cloned() else {
            if substrate.is_resolved() {
                bail!(
                    "this workspace runs on {}, which has no VM to place the checkout in",
                    substrate.provider().describe()
                );
            }
            if substrate.is_pending() {
                bail!(
                    "the workspace's VM is still coming up; the environment is placed in it \
                     and started on its own once it is"
                );
            }
            // The ladder ran and supplied nothing: its own reason, not a
            // promise about a VM that is not coming.
            bail!("{}", substrate.refusal(&self.primary().checkout()));
        };
        self.place_primary_with(&vm, true)
    }

    /// Put the primary's checkout in `vm`, or bring it and the user's
    /// folder up to date with each other when it is already there.
    ///
    /// The folder the user opened becomes the primary's **peer**: its refs
    /// go into a checkout made in the VM by push, its uncommitted work goes
    /// as a snapshot ref and is restored over there, and from then on the
    /// panes show the checkout in the VM (`Event::CheckoutMoved`). The
    /// folder's own working tree is fast-forwarded when it is clean, and
    /// otherwise left with a note (`crate::peer::sync_primary_peer`). A
    /// folder that is not a git repository has nothing to move and stays.
    /// Blocking; the peer sync it did is returned for the log.
    pub fn place_primary(&self, vm: &Vm) -> Result<Option<crate::peer::PeerSync>> {
        self.place_primary_with(vm, false)
    }

    /// [`Self::place_primary`]; `ahead`, a checkout already in the VM is
    /// handed to the primary at once and the folder's changes follow it on
    /// a thread of their own (`Supervisor::catch_up_blocking`), so the
    /// container, and the agent with it, start without waiting for them
    /// (David, 2026-12-13: "Move up starting Claude Code, but let it know if
    /// the sync is incomplete on its side (i.e., stuff on the host it can't
    /// see yet) -- and let it know when done"). What only the folder has is
    /// what the agent is told is not there yet; what only the checkout has
    /// is nothing it lacks. The panes stay on the folder until the pass has
    /// landed it, since the folder is the newer of the two for everything
    /// the user changed while the IDE was closed: shown the checkout, an
    /// open file would go back to what it was before their edit, under
    /// their cursor. `None` is returned then, the pass's outcome said by
    /// its own conclusion when it lands.
    fn place_primary_with(&self, vm: &Vm, ahead: bool) -> Result<Option<crate::peer::PeerSync>> {
        let primary = self.primary();
        // Placed already, its catch-up still on its way: nothing more to do,
        // and a second pass begun beside it would only queue behind it.
        if ahead && primary.catching_up() && !primary.checkout().is_local() {
            return Ok(None);
        }
        let peer = self.workspace_root.clone();
        // A repository the host's git refuses is still the user's history,
        // and nothing can carry it into the VM; placing a stand-in in its
        // place put a one-commit history of the IDE's own under the user's
        // work (2026-12-06, a SHA-256 clone while libgit2 was the judge).
        // So it is not placed, and the reason is git's.
        if let Some(why) = taste_git::private::unreadable_repository(&peer) {
            bail!(
                "git refuses the repository at {} ({why}), so its history cannot be carried \
                 into the VM",
                peer.display()
            );
        }
        // A folder without git is tracked in a repository of the IDE's own
        // (`taste_git::private`), so it can be placed like any other.
        match taste_git::private::ensure_repository(&peer) {
            Ok(true) => self.note_vm(
                &vm.domain,
                format!(
                    "{} has no git of its own; tracking it in a private repository, the \
                     folder untouched",
                    peer.display()
                ),
            ),
            Ok(false) => {}
            Err(e) => tracing::warn!("tracking {}: {e:#}", peer.display()),
        }
        let Some(host) = taste_git::GitWorkspace::discover(&peer) else {
            tracing::info!(
                "{} is not a git repository; the primary environment stays on this machine",
                peer.display()
            );
            return Ok(None);
        };
        // Watching before the seed's snapshot, so a save made while the
        // checkout is placed reaches it (`Supervisor::watch_folder_ahead`).
        primary.watch_folder_ahead();
        let keeper = self.keeper_for(vm)?;
        // Back to this stage's own words if the keeper's image had to be
        // built on the way.
        primary.announce_preparing("placing the checkout in the VM");
        let files = Files::Remote(keeper.clone());
        let path = crate::provision::guest_checkout_path(&peer, &EnvironmentId::primary());
        let keys = crate::keys::Keys::for_workspace(&peer);
        // Each step into the VM's story, since "placing the checkout" is
        // a stage of the banner's bar with View Log beside it, and a stage
        // that writes nothing reads as a stall (David, 2026-09-22).
        if set_aside_partial(&files, &path)? {
            self.note_vm(
                &vm.domain,
                "an unfinished checkout from an earlier placement was set aside; placing anew",
            );
        }
        // Not knowing is not "no": read as absent, a checkout the files
        // service could not be asked about was placed over.
        let placed = files
            .there(&path.join(".git"))
            .context("looking for the primary's checkout")?;
        let sync = if placed {
            harden_checkout(&files, &path);
            self.note_vm(
                &vm.domain,
                format!(
                    "the primary's checkout is already at {}; syncing it with the folder",
                    path.display()
                ),
            );
            // Each phase, and git's progress through the slow ones, is the
            // step's detail while it runs.
            let say = |line: &str| self.progress_vm(&vm.domain, format!("syncing: {line}"));
            // Back still marked from its close: what the folder holds now was
            // done since, and Personal takes it whole before the ordinary
            // sync, which then finds the two in step.
            match crate::peer::make_the_win_owed(&peer, vm, &keys, &files, &path, &say) {
                Ok(Some(done)) => self.note_vm(&vm.domain, done),
                Ok(None) => {}
                // Owed still: the pass that follows makes it first.
                Err(e) => self.note_vm(
                    &vm.domain,
                    format!("the folder could not be made Personal's yet: {e:#}"),
                ),
            }
            if ahead {
                // The catch-up is said from here on, before anything can
                // start an agent that would not be told of it.
                primary.begin_catch_up();
                self.note_vm(
                    &vm.domain,
                    "the folder's changes follow the checkout in on their own; the container \
                     starts meanwhile",
                );
                Landing::Behind
            } else {
                let sync = crate::peer::sync_primary_peer(&peer, vm, &keys, &files, &path, &say)?;
                // A whole pass, before the watchers start: when it left
                // nothing for another, the folder is in step, and a close
                // soon after need make none (it said "no pass has finished",
                // 2026-10-26).
                if sync.missed == 0 && !sync.pushed && sync.conflicts.is_empty() {
                    primary.settle_folder_at_placement();
                }
                self.conclude_in_step(vm, &sync);
                Landing::Synced(sync)
            }
        } else {
            let standing = host.standing()?;
            let on = match &standing.head {
                Some(head @ taste_git::mirror::Head::Commit(_)) => head.describe(),
                _ => standing.shown.unwrap_or_else(|| "main".to_string()),
            };
            let workspace_dir = crate::provision::guest_workspace_dir(&peer);
            self.note_vm(
                &vm.domain,
                format!(
                    "placing the primary's checkout at {} — a fresh repository on {on}",
                    path.display()
                ),
            );
            // The whole repository crosses here, so git's own progress is
            // the step's detail as it goes, and each phase's end is a line
            // of the log.
            let mut pace = crate::peer::ProgressPace::default();
            // The sending phase's last print: what crossed, for the
            // conclusion.
            let mut sent: Option<crate::peer::GitProgress> = None;
            // The phase under way, when it began, and its time left as
            // shown: git's percentage is the phase's own, so each phase
            // has its ring and its countdown.
            let mut phase: Option<(String, std::time::Instant, taste_core::eta::Countdown)> = None;
            let seeded = seed_primary(
                &peer,
                vm,
                &keys,
                &files,
                &path,
                &workspace_dir,
                &|line| self.note_vm(&vm.domain, line),
                &mut |p| {
                    if !p.remote && p.phase == "Writing objects" {
                        sent = Some(p.clone());
                    }
                    if !pace.due(p) {
                        return;
                    }
                    let said = format!("seeding the checkout: {}", p.words());
                    if p.done {
                        self.note_vm(&vm.domain, said);
                        if p.remote {
                            // What receive-pack does next says nothing: the
                            // branch checked out into the working tree.
                            self.progress_vm(
                                &vm.domain,
                                "seeding the checkout: writing its files in the VM",
                            );
                        }
                    } else if let Some(percent) = p.percent.filter(|percent| *percent < 100) {
                        let now = std::time::Instant::now();
                        if phase.as_ref().is_none_or(|(name, _, _)| *name != p.phase) {
                            phase = Some((p.phase.clone(), now, Default::default()));
                        }
                        let mut detail = said;
                        if let Some((_, began, countdown)) = phase.as_mut() {
                            let into = now.saturating_duration_since(*began);
                            // A pace from a few percent and a few seconds:
                            // before that, the fraction alone.
                            if percent >= 3 && into >= std::time::Duration::from_secs(3) {
                                let left =
                                    into.mul_f64(f64::from(100 - percent) / f64::from(percent));
                                detail.push_str(" · ");
                                detail.push_str(&taste_core::eta::left_words(
                                    countdown.observe(now, left),
                                ));
                            }
                        }
                        self.events.publish(Event::StartupProgress {
                            stage: taste_core::StartupStage::Place,
                            fraction: f64::from(percent) / 100.0,
                            detail,
                        });
                    } else {
                        self.progress_vm(&vm.domain, said);
                    }
                },
            )?;
            self.note_vm(&vm.domain, "the checkout is placed");
            let mut words = format!("Placed fresh on {on}");
            if let Some(sent) = &sent {
                if let Some((_, objects)) = sent.count {
                    words.push_str(&format!(": {objects} objects"));
                    if let Some(bytes) = &sent.bytes {
                        words.push_str(&format!(", {bytes}"));
                    }
                }
            }
            words.push_str(if seeded.dirty {
                "; the folder's uncommitted work carried over."
            } else if seeded.restored {
                "; the last snapshot's uncommitted work restored."
            } else {
                "."
            });
            self.conclude(taste_core::StartupStage::Place, words);
            Landing::Seeded
        };
        let checkout = Checkout::Remote {
            vm: vm.domain.clone(),
            path: path.clone(),
        };
        // Pinned, so the next launch's ladder brings THIS VM up for the
        // primary (`pinned_primary_vm`).
        let pin_dir = environment::env_dir(&self.workspace_root, &EnvironmentId::primary());
        if let Err(e) = std::fs::create_dir_all(&pin_dir).and_then(|()| {
            Placement {
                vm: vm.domain.clone(),
                path: path.clone(),
            }
            .write(&pin_dir)
            .map_err(std::io::Error::other)
        }) {
            tracing::warn!("recording the primary's placement: {e}");
        }
        primary.set_checkout(checkout.clone());
        primary.set_substrate(self.substrate_for(&checkout));
        if matches!(sync, Landing::Behind) {
            // A change the folder's watch saw before now is the catch-up's
            // to carry, which starts once the watch is live: sent besides by
            // the keeper's arrival, it was a second whole pass, minutes on
            // a project of many submodules.
            primary.forget_folder_missed();
        }
        primary.set_keeper(keeper);
        // A privately tracked folder's excludes are the checkout's too:
        // they live in the private repository, not in a .gitignore the
        // checkout would have, and without them the checkout's snapshots
        // carry the build output the folder never tracked.
        if let Some(dir) = taste_git::private::find_private(&peer) {
            if let Ok(text) = std::fs::read_to_string(dir.join("info/exclude")) {
                if let Err(e) = files.write(&path.join(".git/info/exclude"), text.as_bytes()) {
                    tracing::warn!("giving the checkout the folder's excludes: {e}");
                }
            }
        }
        let sync = match sync {
            Landing::Behind => {
                self.catch_up_behind(vm.clone(), checkout, files);
                return Ok(None);
            }
            Landing::Synced(sync) => Some(sync),
            Landing::Seeded => None,
        };
        self.note_vm(
            &vm.domain,
            "the panes now read the checkout through the files service; the container comes next",
        );
        self.events.publish(Event::CheckoutMoved {
            env: EnvironmentId::primary(),
            checkout,
            files,
        });
        if let Err(e) = self.share_personal(None) {
            tracing::info!("Personal's branches not shared with every environment: {e:#}");
        }
        Ok(sync)
    }

    /// The placement's pass, said as the startup page's conclusion for
    /// the step and a line of the VM's story.
    fn conclude_in_step(&self, vm: &Vm, sync: &crate::peer::PeerSync) {
        // Not in step while a write the passes made did not land: said,
        // with what, rather than claimed.
        if sync.missed > 0 {
            let named: Vec<String> = sync
                .missed_paths
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            let words = format!(
                "{} file(s) not yet the same in the folder and the checkout ({}); the next \
                 change tries again",
                sync.missed,
                named.join(", ")
            );
            self.note_vm(&vm.domain, format!("checkout and folder: {words}"));
            let branch = sync.branch.as_deref().unwrap_or("its branch");
            self.conclude(
                taste_core::StartupStage::Place,
                format!("Already in the VM, on {branch}; {words}."),
            );
            return;
        }
        self.note_vm(
            &vm.domain,
            match &sync.note {
                Some(note) => format!("checkout and folder in step: {note}"),
                None if sync.fast_forwarded => {
                    "checkout and folder in step; the folder was fast-forwarded".to_string()
                }
                None => "checkout and folder in step".to_string(),
            },
        );
        let branch = sync.branch.as_deref().unwrap_or("its branch");
        self.conclude(
            taste_core::StartupStage::Place,
            match (&sync.note, sync.fast_forwarded, sync.pushed) {
                (Some(note), _, _) => format!("Already in the VM, on {branch}; {note}."),
                (None, true, _) => {
                    format!("Already in the VM, on {branch}; the folder was fast-forwarded to it.")
                }
                (None, _, true) => {
                    format!("Already in the VM, on {branch}; it took the folder's new commits.")
                }
                (None, false, false) => {
                    format!("Already in the VM, on {branch}, in step with the folder.")
                }
            },
        );
    }

    /// The folder's changes following a checkout already handed to the
    /// primary ([`Self::place_primary_with`]), on a thread of their own:
    /// the pass, its conclusion, and then the panes moved onto the checkout
    /// it brought in step. A pass that fails still moves them — the
    /// checkout is the primary's either way, and the title bar's sync says
    /// what failed and tries again with the next change — and says so where
    /// the user is looking.
    fn catch_up_behind(&self, vm: Vm, checkout: Checkout, files: Files) {
        let Some(registry) = self.me.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        let spawned = std::thread::Builder::new()
            .name("catch-up".into())
            .spawn(move || {
                let primary = registry.primary();
                let began = std::time::Instant::now();
                match primary.catch_up_blocking() {
                    Ok(sync) => {
                        registry.conclude_in_step(&vm, &sync);
                        tracing::info!(
                            "the folder's changes caught up with Personal in {:.1} s",
                            began.elapsed().as_secs_f64()
                        );
                        if let Some(note) = sync.note {
                            let note = format!("the folder you opened: {note}");
                            taste_core::app_log::push("info", "environments", &note);
                            registry.events.publish(Event::Toast(note));
                        }
                    }
                    Err(e) => {
                        let note = format!(
                            "the folder's changes did not all reach Personal's checkout \
                             ({e:#}); they go with the next change either side makes"
                        );
                        registry.note_vm(&vm.domain, &note);
                        registry.conclude(
                            taste_core::StartupStage::Place,
                            format!(
                                "Already in the VM; the folder's changes did not all reach it \
                                 yet ({}).",
                                crate::supervisor::plain_failure(None, &e)
                            ),
                        );
                        taste_core::app_log::push("warn", "environments", &note);
                    }
                }
                registry.note_vm(
                    &vm.domain,
                    "the panes now read the checkout through the files service",
                );
                registry.events.publish(Event::CheckoutMoved {
                    env: EnvironmentId::primary(),
                    checkout,
                    files,
                });
                if let Err(e) = registry.share_personal(None) {
                    tracing::info!("Personal's branches not shared with every environment: {e:#}");
                }
            });
        if let Err(e) = spawned {
            tracing::warn!("the folder's catch-up could not start: {e}");
        }
    }

    /// Where the environment's checkout is, as recorded when it was made:
    /// in a VM, by the placement file beside its peer; on this host
    /// otherwise, where the clone is the checkout.
    fn identity_on_disk(&self, id: &EnvironmentId) -> EnvironmentIdentity {
        let repo = self.env_repo(id);
        match Placement::read(&self.env_dir(id)) {
            Some(placement) => EnvironmentIdentity {
                id: id.clone(),
                workspace_root: self.workspace_root.clone(),
                checkout: Checkout::Remote {
                    vm: placement.vm,
                    path: placement.path,
                },
                peer: repo,
            },
            None => EnvironmentIdentity::local_at(self.workspace_root.clone(), id.clone(), repo),
        }
    }

    /// The keeper for `vm` — the files service every checkout in that VM
    /// is reached through — connected on first need. Blocking: it may
    /// build the baseline image in the guest and exec into a container.
    /// [`Self::keeper_for`] for a client that must start nothing (the
    /// headless keeper, `taste_serve::keeper`): the files service of `vm`
    /// connected to when its container runs as this build makes it, and
    /// `None` otherwise — no image built, no container started or
    /// replaced, no node deployed. Blocking.
    pub fn running_keeper(&self, vm: &Vm) -> Result<Option<Arc<Keeper>>> {
        if let Some(keeper) = self.keepers.lock().unwrap().get(&vm.domain) {
            if keeper.alive() {
                return Ok(Some(keeper.clone()));
            }
        }
        let Some(substrate) = self.substrate_of_vm(&vm.domain) else {
            bail!("{} is not a VM this workspace has registered", vm.domain);
        };
        if !crate::keeper::is_up(&substrate, &self.workspace_root) {
            return Ok(None);
        }
        let container = crate::keeper::container_name(&self.workspace_root);
        let keeper = Keeper::in_container(&substrate, &container, format!("VM {}", vm.domain))?;
        self.keepers
            .lock()
            .unwrap()
            .insert(vm.domain.clone(), keeper.clone());
        Ok(Some(keeper))
    }

    pub fn keeper_for(&self, vm: &Vm) -> Result<Arc<Keeper>> {
        if let Some(keeper) = self.keepers.lock().unwrap().get(&vm.domain) {
            if keeper.alive() {
                return Ok(keeper.clone());
            }
        }
        let Some(substrate) = self.substrate_of_vm(&vm.domain) else {
            bail!(
                "{} is not a VM this workspace has brought up (its substrate is {})",
                vm.domain,
                self.substrate().provider().describe()
            );
        };
        // The files service runs from the baseline image, and a VM that
        // has never built it builds it now — minutes, in the guest. Its
        // own stage on the banner and every line of it in the VM log,
        // where before it was silence under the previous stage's words
        // (David, 2026-09-22: "hanging on placing the checkout into the
        // VM").
        let baseline = crate::baseline::ensure_baseline_config()?;
        // A keeper already there is connected to as it is, on the image it
        // was made from, so only a keeper being made waits on the image. A
        // missing image under a kept keeper is built after the connect
        // (below), not under this stage's words: it is not what the files
        // service is waiting on (David, 2026-11-17, of a build drawn under
        // "Start files service in VM" while the keeper ran: "That is not
        // about connecting to the files service").
        let kept = crate::keeper::will_keep(&substrate, &self.workspace_root);
        let current = crate::image::image_exists(&substrate, &baseline);
        let building = !kept && !current;
        // An earlier VM of this workspace left a copy of the image on this
        // machine (`image::ensure_image_kept`): loaded, not built.
        let key = environment::workspace_key(&self.workspace_root);
        let loading = building && crate::image::has_kept_copy(&baseline, &key);
        // The primary's VM is the one the startup page is about.
        let primarys = self
            .substrate()
            .vm_details()
            .map(|v| v.domain.as_str() == vm.domain)
            == Some(true);
        if building && primarys {
            self.primary().announce_preparing(if loading {
                "loading the files service image an earlier VM built"
            } else {
                "building the files service image (once per VM)"
            });
        }
        if loading {
            self.note_vm(
                &vm.domain,
                "loading the files service image from this machine's copy, saved by an earlier VM \
                 of this workspace",
            );
        } else if building {
            self.note_vm(
                &vm.domain,
                "building the files service image in the guest — once per VM, minutes the first time",
            );
        }
        let domain = vm.domain.clone();
        if loading && primarys {
            self.progress_vm(
                &domain,
                "Loading the copy an earlier VM of this project built, instead of building it",
            );
        }
        let started = std::time::Instant::now();
        // The build's progress on the startup page, not only in the log:
        // the step it is at and its latest line, and — through the quiet
        // that follows a RUN while podman writes the layer — a clock, from
        // a ticker, since nothing prints then (David, 2026-10-05: "This
        // should show progress").
        let progress = std::sync::Arc::new(tracing_mutex::stdsync::Mutex::new((
            crate::supervisor::BuildProgress::default(),
            std::time::Instant::now(),
        )));
        let built = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        if building && primarys {
            let (progress, built, events, domain) = (
                progress.clone(),
                built.clone(),
                self.events.clone(),
                domain.clone(),
            );
            std::thread::spawn(move || {
                while !built.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    let detail = progress.lock().unwrap().0.detail();
                    if let Some(line) = detail.filter(|d| d.contains("quiet for")) {
                        events.publish(Event::VmProgress {
                            domain: domain.clone(),
                            line,
                        });
                    }
                }
            });
        }
        let ensured =
            crate::keeper::ensure_container(&substrate, vm, &self.workspace_root, &|line| {
                if building && primarys {
                    let detail = {
                        let mut progress = progress.lock().unwrap();
                        progress.0.saw(&line);
                        // A line a fifth of a second, at most: a package
                        // manager's output is a line a package.
                        let due = progress.1.elapsed() >= std::time::Duration::from_millis(200);
                        if due {
                            progress.1 = std::time::Instant::now();
                        }
                        progress
                            .0
                            .detail()
                            .filter(|_| due || line.starts_with("STEP "))
                    };
                    if let Some(detail) = detail {
                        self.progress_vm(&domain, detail);
                    }
                }
                push_vm_log(&self.vm_logs, &self.events, &domain, line)
            });
        built.store(true, std::sync::atomic::Ordering::SeqCst);
        let container = ensured?;
        // A copy that would not load is removed, and the image built.
        let loaded = loading && crate::image::has_kept_copy(&baseline, &key);
        if building {
            self.note_vm(
                &vm.domain,
                if loaded {
                    "the files service image is loaded"
                } else {
                    "the files service image is built"
                },
            );
        }
        if primarys {
            self.conclude(
                taste_core::StartupStage::ServiceImage,
                if loaded {
                    format!(
                        "Loaded in {}, from the copy an earlier VM of this project built.",
                        duration_words(started.elapsed())
                    )
                } else if building {
                    format!("Built in {}.", duration_words(started.elapsed()))
                } else if kept {
                    "Already running in this VM.".to_string()
                } else {
                    "Already built in this VM.".to_string()
                },
            );
        }
        if primarys {
            self.primary()
                .announce_preparing("connecting the files service");
        }
        let connecting = std::time::Instant::now();
        let keeper = Keeper::in_container(&substrate, &container, format!("VM {}", vm.domain))?;
        if primarys {
            self.conclude(
                taste_core::StartupStage::Files,
                format!(
                    "Connected in {} ms, over ssh to the VM.",
                    connecting.elapsed().as_millis().max(1)
                ),
            );
        }
        self.keepers
            .lock()
            .unwrap()
            .insert(vm.domain.clone(), keeper.clone());
        // The agent's own node, for the environments' containers on this
        // VM to mount (`crate::agentnode`): before any of them starts, and
        // once per VM, since it lands on the VM's disk. A failure is not
        // the files service's: the containers still start, and their agent
        // runs on the image's own node or says why it cannot.
        self.deploy_agent_node(vm);
        if kept && !current {
            self.catch_up_service_image(&substrate, vm);
        }
        Ok(keeper)
    }

    /// [`crate::agentnode::ensure_in_vm`] for `vm`, its outcome in the VM's
    /// log. Blocking.
    fn deploy_agent_node(&self, vm: &Vm) {
        let deploying = std::time::Instant::now();
        match crate::agentnode::ensure_in_vm(vm.ssh, &self.workspace_root) {
            Ok((build, said)) => self.note_vm(
                &vm.domain,
                format!(
                    "the agent's node is {build}, {} ({} ms)",
                    // What the deploy said is whichever of Task, Compose,
                    // and the adapter did not arrive, in its own words.
                    match said {
                        None => format!(
                            "with Task {}, Compose, and the adapter beside it",
                            taste_core::tasks::IDE_TASK_VERSION
                        ),
                        Some(said) => format!("but not everything beside it arrived: {said}"),
                    },
                    deploying.elapsed().as_millis().max(1)
                ),
            ),
            Err(e) => self.note_vm(
                &vm.domain,
                format!("the agent's own node is not deployed: {e:#}"),
            ),
        }
    }

    /// The current files service image, built in `vm` behind a keeper that
    /// runs on an older one, and the agent's node deployed again over it.
    /// The keeper stays on its image until it is next made, but the node
    /// takes its libraries from the current one (`agentnode::SELF_CONTAIN`),
    /// which a VM that outlived a change to the baseline does not have
    /// (remise's, 2026-11-17: "taste-img-e5d85151c9cb: image not known").
    /// On a thread of its own and said in the VM's log alone, since nothing
    /// on the startup page waits on it: the containers start meanwhile, and
    /// their agent runs on the node that runs.
    fn catch_up_service_image(&self, substrate: &Arc<crate::substrate::Substrate>, vm: &Vm) {
        let Some(me) = self.me.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        if !self.catching_up.lock().unwrap().insert(vm.domain.clone()) {
            return;
        }
        let (substrate, vm) = (substrate.clone(), vm.clone());
        std::thread::spawn(move || {
            me.note_vm(
                &vm.domain,
                "building the current files service image, which the agent's node takes its \
                 libraries from, while the files service runs on the one it started with",
            );
            let key = environment::workspace_key(&me.workspace_root);
            let built = crate::baseline::ensure_baseline_config().and_then(|baseline| {
                crate::image::ensure_image_kept(&substrate, &baseline, &key, &|line| {
                    push_vm_log(&me.vm_logs, &me.events, &vm.domain, line)
                })
            });
            match built {
                Ok(_) => {
                    me.note_vm(&vm.domain, "the current files service image is built");
                    me.deploy_agent_node(&vm);
                }
                Err(e) => me.note_vm(
                    &vm.domain,
                    format!("the current files service image did not build: {e:#}"),
                ),
            }
            me.catching_up.lock().unwrap().remove(&vm.domain);
        });
    }

    /// What each VM of the pool has granted to the environments RUNNING on
    /// it. An idle environment holds a checkout and nothing else — no
    /// container, so no CPU and no memory — and counting its grant would
    /// have a workspace of nine mostly idle environments boot a second and
    /// third VM for containers that do not exist (which is what the first
    /// launch with grants did). Environments therefore pack onto the VMs
    /// they have; the ceilings on each container still hold, so a VM whose
    /// idle environments all wake at once contends within itself rather
    /// than taking the host.
    fn occupancy(&self) -> std::collections::HashMap<String, Grant> {
        let mut occupancy: std::collections::HashMap<String, Grant> =
            std::collections::HashMap::new();
        for supervisor in self.list() {
            // The primary's room is reserved whether or not it is running:
            // the agents may fill what is left of its VM and never what is
            // its (David, 2026-09-21: "first priority for any resource
            // access").
            let counts = supervisor.id().is_primary()
                || matches!(
                    supervisor.state(),
                    crate::supervisor::SupervisorState::Running { .. }
                        | crate::supervisor::SupervisorState::Starting
                        | crate::supervisor::SupervisorState::Building
                );
            if !counts {
                continue;
            }
            if let Some(vm) = supervisor.checkout().vm() {
                let entry = occupancy.entry(vm.to_string()).or_insert(Grant {
                    cpus: 0,
                    memory_mib: 0,
                });
                *entry = entry.plus(supervisor.grant());
            }
        }
        occupancy
    }

    /// The grant a checkout at `repo` on this host asks for: its config's
    /// `hostRequirements`, or the default; the baseline's when it has no
    /// config at all, since that is what will run.
    fn grant_of(repo: &Path) -> Grant {
        match DevcontainerConfig::discover(repo) {
            Ok(Some(config)) => config.grant(),
            _ => Grant::BASELINE,
        }
    }

    /// The VM one more environment goes on: the pool's choice by fit
    /// (`Pool::place`) for `demand`, brought up and registered. Blocking,
    /// from the runtime's blocking pool — creation runs there.
    fn place_by_capacity(&self, demand: Grant, host: environment::Host) -> Result<Vm> {
        self.place_replacing(demand, host, None, None)
    }

    /// [`Self::place_by_capacity`] for a move out of `retiring`, the VM it
    /// removes once it is done (`Pool::place`).
    fn place_replacing(
        &self,
        demand: Grant,
        host: environment::Host,
        retiring: Option<&str>,
        named: Option<VmNamed>,
    ) -> Result<Vm> {
        let pool = match named {
            Some(named) => self.pool_naming(retiring.map(str::to_string), named),
            None => self.pool(),
        };
        let occupancy = self.occupancy();
        let handle = tokio::runtime::Handle::try_current()
            .context("placing an environment needs the runtime")?;
        let placed = handle.block_on(pool.place(
            demand,
            &occupancy,
            host,
            retiring,
            Arc::new(crate::substrate::report_download),
        ));
        let (vm, facts) = match placed {
            Ok(placed) => placed,
            Err(crate::pool::PoolError::AtCapacity {
                running,
                committed_mib,
                host_mib,
            }) => bail!(
                "no VM of this workspace has room for a grant of {}, and the host has no \
                 room for another VM ({running} running, {:.1} of {:.1} GiB committed)",
                demand.describe(),
                committed_mib as f64 / 1024.0,
                host_mib as f64 / 1024.0
            ),
            Err(crate::pool::PoolError::Skipped) => bail!("a probe run provisions nothing"),
            Err(crate::pool::PoolError::Unavailable(e)) => {
                return Err(e).context("the workspace's provisioner is not available")
            }
            Err(crate::pool::PoolError::Failed { domain, error }) => {
                return Err(error).with_context(|| match domain {
                    Some(domain) => format!("bringing up VM {domain}"),
                    None => "making a VM".to_string(),
                })
            }
        };
        self.register_vm(&vm, facts);
        Ok(vm)
    }

    /// Move an environment whose checkout is a clone on this host — made
    /// before checkouts lived in VMs — into a VM of the pool.
    ///
    /// Its uncommitted work is snapshotted first, so the strip that turns
    /// the clone into a peer loses nothing; the checkout is made over
    /// there the way a new one is (`place_in_vm`: refs pushed, the
    /// snapshot ref among them, the clone stripped, the placement
    /// recorded), and the snapshot is restored over it. Blocking; returns
    /// the VM.
    fn migrate_environment(&self, id: &EnvironmentId) -> Result<String> {
        let supervisor = self
            .get(id)
            .with_context(|| format!("no environment {id}"))?;
        let Checkout::Local(repo) = supervisor.checkout() else {
            bail!("environment {id}'s checkout is already in a VM");
        };
        let git = taste_git::GitWorkspace::discover(&repo)
            .with_context(|| format!("{} is not a git repository", repo.display()))?;
        let snapshot_ref = taste_git::snapshot_ref(id.as_str());
        let dirty = !git.status()?.is_empty();
        if dirty {
            git.snapshot_worktree(&snapshot_ref)
                .context("snapshotting the clone's uncommitted work before the move")?;
        }
        let vm = self.place_by_capacity(Self::grant_of(&repo), environment::Host::Local)?;
        let identity = self.place_in_vm(id, &repo, &vm)?;
        let keeper = self.keeper_for(&vm)?;
        if dirty {
            let files = Files::Remote(keeper.clone());
            let restore = taste_git::snapshot::restore_script(&snapshot_ref, true)?;
            let out = files
                .exec(
                    identity.checkout.path(),
                    &["sh".into(), "-c".into(), restore],
                )
                .with_context(|| {
                    format!("restoring {id}'s uncommitted work in VM {}", vm.domain)
                })?;
            if !out.success() {
                bail!(
                    "restoring {id}'s uncommitted work in VM {}: {}",
                    vm.domain,
                    out.stderr_utf8().trim()
                );
            }
        }
        supervisor.set_checkout(identity.checkout.clone());
        supervisor.set_substrate(self.substrate_for(&identity.checkout));
        supervisor.set_keeper(keeper);
        Ok(vm.domain)
    }

    /// Place an environment whose VM is gone into a VM the pool has, from
    /// what this host kept: the peer's refs and its last snapshot.
    ///
    /// The checkout is made the way a new one is (`place_in_vm`'s
    /// transport, without the strip — the peer is already refs only), the
    /// branch the snapshot was taken on is checked out (the branch whose
    /// tip is the snapshot's parent; detached at that commit when no branch
    /// names it), and the snapshot is restored over it
    /// (`taste_git::snapshot::restore_script`). What the agent had is what
    /// it has again, as `git status` shows it; the chat comes back from
    /// this host's stash on its own. Blocking; returns the VM.
    fn replace_environment(&self, id: &EnvironmentId) -> Result<String> {
        let supervisor = self
            .get(id)
            .with_context(|| format!("no environment {id}"))?;
        let vm = self.place_by_capacity(supervisor.grant(), environment::Host::Local)?;
        self.place_env_in(id, &vm)?;
        Ok(vm.domain)
    }

    /// [`Self::replace_environment`]'s placement, in a VM already chosen:
    /// the checkout made in `vm` from the peer's refs and its last
    /// snapshot, and the environment pointed at it.
    fn place_env_in(&self, id: &EnvironmentId, vm: &Vm) -> Result<()> {
        let supervisor = self
            .get(id)
            .with_context(|| format!("no environment {id}"))?;
        let peer = supervisor.peer().to_path_buf();
        let git = taste_git::GitWorkspace::discover(&peer)
            .with_context(|| format!("{} is not a git repository", peer.display()))?;
        let keeper = self.keeper_for(vm)?;
        let files = Files::Remote(keeper.clone());
        let path = crate::provision::guest_checkout_path(&self.workspace_root, id);
        let workspace_dir = crate::provision::guest_workspace_dir(&self.workspace_root);
        let run = |cwd: &Path, argv: &[&str]| -> Result<String> {
            let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
            let out = files
                .exec(cwd, &argv)
                .with_context(|| format!("running {} in VM {}", argv.join(" "), vm.domain))?;
            if !out.success() {
                bail!(
                    "{} in VM {}: {}",
                    argv.join(" "),
                    vm.domain,
                    out.stderr_utf8().trim()
                );
            }
            Ok(out.stdout_utf8())
        };
        // An earlier placement cut off before it finished — a repository
        // with no ref in it — is set aside rather than taken for the
        // environment's checkout or refused forever as someone else's.
        if set_aside_partial(&files, &path)? {
            self.note_vm(
                &vm.domain,
                format!("{id}: an unfinished checkout from an earlier placement was set aside"),
            );
        }
        if files
            .there(&path)
            .with_context(|| format!("looking for {}", path.display()))?
        {
            bail!(
                "{} already exists in VM {}; it is not this environment's",
                path.display(),
                vm.domain
            );
        }
        files.mkdir_all(&workspace_dir)?;
        // Built beside its place and moved in whole (`staging_path`).
        let staging = staging_path(&path);
        clear_staging(&files, &staging)?;
        run(
            &workspace_dir,
            &["git", "init", "-q", &staging.display().to_string()],
        )?;
        run(
            &staging,
            &[
                "git",
                "config",
                "receive.denyCurrentBranch",
                "updateInstead",
            ],
        )?;
        let keys = crate::keys::Keys::for_workspace(&self.workspace_root);
        crate::peer::push_to_guest(&peer, vm, &keys, &staging, &crate::peer::PEER_REFSPECS)?;
        // Where HEAD was: the snapshot's first parent, and the branch that
        // names it. Without a snapshot, the one branch the peer has.
        let snapshot_ref = taste_git::snapshot_ref(id.as_str());
        let base = git
            .read_ref(&snapshot_ref)?
            .and_then(|snapshot| git.first_parent(snapshot).ok().flatten());
        let branches: Vec<_> = git
            .refs_under("refs/heads/")?
            .into_iter()
            .filter(|(name, _)| {
                name != &format!("refs/heads/{}", taste_git::clone::PEER_HEAD_BRANCH)
            })
            .collect();
        let at = base.and_then(|base| {
            branches
                .iter()
                .find(|(_, oid)| *oid == base)
                .map(|(name, _)| name.trim_start_matches("refs/heads/").to_string())
        });
        match (at, base, branches.as_slice()) {
            (Some(branch), _, _) => {
                run(&staging, &["git", "checkout", "-q", &branch])?;
            }
            (None, Some(base), _) => {
                run(
                    &staging,
                    &["git", "checkout", "-q", "--detach", &base.to_string()],
                )?;
            }
            (None, None, [(name, _)]) => {
                let branch = name.trim_start_matches("refs/heads/").to_string();
                run(&staging, &["git", "checkout", "-q", &branch])?;
            }
            (None, None, _) => {
                bail!("environment {id}'s peer has no snapshot and no single branch to check out")
            }
        }
        if base.is_some() {
            let restore = taste_git::snapshot::restore_script(&snapshot_ref, true)?;
            run(&staging, &["sh", "-c", &restore])?;
        }
        harden_checkout(&files, &staging);
        put_in_place(&files, &staging, &path)?;
        Placement {
            vm: vm.domain.clone(),
            path: path.clone(),
        }
        .write(&self.env_dir(id))?;
        let checkout = Checkout::Remote {
            vm: vm.domain.clone(),
            path,
        };
        supervisor.set_checkout(checkout.clone());
        supervisor.set_substrate(self.substrate_for(&checkout));
        supervisor.set_keeper(keeper.clone());
        self.events.publish(Event::CheckoutMoved {
            env: id.clone(),
            checkout,
            files: Files::Remote(keeper),
        });
        // A checkout made anew has none of what the old one was given.
        self.personal_shared.lock().unwrap().remove(id);
        if let Err(e) = self.share_personal(Some(id)) {
            tracing::info!("environment {id}: Personal's branches not shared yet: {e:#}");
        }
        Ok(())
    }

    /// Put a freshly cloned environment's checkout into `vm`, leaving the
    /// clone behind as its peer.
    ///
    /// The checkout is made by git's own transport: an empty repository in
    /// the guest, the peer's refs pushed into it over the VM's ssh
    /// (`receive.denyCurrentBranch=updateInstead` makes the push check the
    /// branch out), then the peer stripped to refs and objects. Blocking,
    /// on the caller's thread — this runs from `create`, off the GTK
    /// thread by its callers' contract.
    fn place_in_vm(&self, id: &EnvironmentId, peer: &Path, vm: &Vm) -> Result<EnvironmentIdentity> {
        let keeper = self.keeper_for(vm)?;
        let files = Files::Remote(keeper);
        let path = crate::provision::guest_checkout_path(&self.workspace_root, id);
        let peer_git = taste_git::GitWorkspace::discover(peer)
            .with_context(|| format!("{} is not a git repository", peer.display()))?;
        let branch = peer_git.branch_name().unwrap_or_else(|| "main".to_string());
        let format = peer_git
            .git()
            .object_format()
            .with_context(|| format!("reading {}'s object format", peer.display()))?;
        let workspace_dir = crate::provision::guest_workspace_dir(&self.workspace_root);
        let run = |cwd: &Path, argv: &[&str]| -> Result<()> {
            let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
            let out = files
                .exec(cwd, &argv)
                .with_context(|| format!("running {} in VM {}", argv.join(" "), vm.domain))?;
            if !out.success() {
                bail!(
                    "{} in VM {}: {}",
                    argv.join(" "),
                    vm.domain,
                    out.stderr_utf8().trim()
                );
            }
            Ok(())
        };
        if files
            .there(&path)
            .with_context(|| format!("looking for {}", path.display()))?
        {
            bail!(
                "{} already exists in VM {}; an environment's checkout is made once",
                path.display(),
                vm.domain
            );
        }
        files.mkdir_all(&workspace_dir)?;
        let [init, accept] = fresh_checkout_commands(&path, &branch, &format);
        run(&workspace_dir, &as_strs(&init))?;
        run(&path, &as_strs(&accept))?;
        let keys = crate::keys::Keys::for_workspace(&self.workspace_root);
        // The whole repository crosses here: git's progress is the stage's
        // detail while it does.
        let mut pace = crate::peer::ProgressPace::default();
        crate::peer::push_to_guest_with_progress(
            peer,
            vm,
            &keys,
            &path,
            &crate::peer::PEER_REFSPECS,
            &mut |p| {
                if pace.due(p) && self.creating.lock().unwrap().contains_key(id) {
                    self.creating_stage(id, &format!("placing its checkout: {}", p.words()));
                }
            },
        )?;
        taste_git::strip_worktree(peer)?;
        Placement {
            vm: vm.domain.clone(),
            path: path.clone(),
        }
        .write(&self.env_dir(id))?;
        Ok(EnvironmentIdentity {
            id: id.clone(),
            workspace_root: self.workspace_root.clone(),
            checkout: Checkout::Remote {
                vm: vm.domain.clone(),
                path,
            },
            peer: peer.to_path_buf(),
        })
    }

    /// Watch one environment's config for drift, on the fleet's single
    /// inotify instance.
    ///
    /// This replaced `Supervisor::start_watching`, which opened an instance
    /// per environment — a per-uid resource capped at 128 that the user's
    /// desktop session spends from as well, so a fleet could quietly run
    /// the IDE out of it and each environment's failure was a logged
    /// warning nobody would ever see (`crate::configwatch`).
    pub fn watch_config(&self, supervisor: &Arc<Supervisor>) -> Result<()> {
        self.config_watch.add(supervisor)
    }

    /// How many environments the fleet's one watcher is watching. For the
    /// tests, and for saying so in a log.
    pub fn watching_config(&self) -> usize {
        self.config_watch.watching()
    }

    /// Create a new environment: clone the main checkout, then supervise
    /// that clone.
    ///
    /// The clone is made by the host's git through `taste_git::clone`,
    /// which runs no hooks — cloning an untrusted repository must not
    /// execute any of its code. The container
    /// is *not* built here: environments are lazy by policy (clone on
    /// create, build on first need, agent on first prompt).
    /// The branch Personal's checkout is on, and its tip as the folder
    /// last fetched it (`refs/taste/vm/<branch>`): where a new environment
    /// starts. `None` for a checkout on this host, which is the folder.
    fn personal_branch_tip(&self) -> Option<(String, taste_git::Oid)> {
        let primary = self.get(&EnvironmentId::primary())?;
        let Checkout::Remote { path, .. } = primary.checkout() else {
            return None;
        };
        let head = primary
            .files()
            .read_to_string(&path.join(".git/HEAD"))
            .ok()?;
        let branch = head.trim().strip_prefix("ref: refs/heads/")?.to_string();
        let tip = taste_git::GitWorkspace::discover(&self.workspace_root)?
            .read_ref(&format!("refs/taste/vm/{branch}"))
            .ok()??;
        Some((branch, tip))
    }

    /// A new environment on this machine's pool.
    pub fn create(&self, id: EnvironmentId) -> Result<Arc<Supervisor>> {
        self.create_on(id, environment::Host::Local)
    }

    /// A new environment on `host`: a VM of this machine's pool, or a host
    /// in the project's cloud.
    /// The environments being made, and the stage each is at: rows for
    /// the panel and the backlog before there is a supervisor to ask.
    pub fn creating(&self) -> Vec<(EnvironmentId, String)> {
        self.creating
            .lock()
            .unwrap()
            .iter()
            .map(|(id, what)| (id.clone(), what.clone()))
            .collect()
    }

    /// `id` is being made, now at `what`: said as its state, which its
    /// startup page and its row already listen for.
    fn creating_stage(&self, id: &EnvironmentId, what: &str) {
        self.creating
            .lock()
            .unwrap()
            .insert(id.clone(), what.to_string());
        self.events.publish(Event::DevcontainerState {
            env: id.clone(),
            state: taste_core::event::DevcontainerStateEvent::Preparing {
                what: what.to_string(),
            },
        });
    }

    /// A fresh id for an environment made without an issue: `e-` and six
    /// characters of `[a-z0-9]`, the VMs' scheme rather than a counter
    /// (David, 2026-09-20: "I don't want to deal with a counter"). Drawn
    /// again when this registry already knows the id, is making it, or has
    /// its directory on disk; [`mint_environment_id`] is the loop.
    pub fn fresh_id(&self) -> Result<EnvironmentId> {
        mint_environment_id(
            || taste_git::random_slug(crate::provision::NAME_ENTROPY),
            |id| {
                self.get(id).is_some()
                    || self.creating.lock().unwrap().contains_key(id)
                    || self.env_dir(id).exists()
            },
        )
    }

    pub fn create_on(&self, id: EnvironmentId, host: environment::Host) -> Result<Arc<Supervisor>> {
        if id.is_primary() {
            bail!("the primary environment is the main checkout; it is never created");
        }
        if self.get(&id).is_some() {
            bail!("environment {id} already exists");
        }
        self.creating_stage(&id, "making its clone of your checkout");
        let made = self.create_staged(id.clone(), host);
        self.creating.lock().unwrap().remove(&id);
        if let Err(e) = &made {
            // Its page says how it ended; the row goes back to the queue.
            self.events.publish(Event::DevcontainerState {
                env: id.clone(),
                state: taste_core::event::DevcontainerStateEvent::Failed {
                    message: format!("{e:#}"),
                },
            });
        }
        made
    }

    fn create_staged(&self, id: EnvironmentId, host: environment::Host) -> Result<Arc<Supervisor>> {
        let repo = self.env_repo(&id);
        if repo.exists() {
            bail!("{} already exists", repo.display());
        }
        taste_git::clone_local(&self.workspace_root, &repo)
            .with_context(|| format!("creating environment {id}"))?;
        // Branched from Personal's branch, not the folder's HEAD: the
        // folder mirrors Personal, but not while a conflict has the mirror
        // paused, and "whatever branch I'm using for personal" is the
        // base asked for (David, 2026-09-23).
        if let Some((branch, tip)) = self.personal_branch_tip() {
            let started = taste_git::GitWorkspace::discover(&repo)
                .context("the new environment's clone is not a repository")
                .and_then(|git| git.start_on(&branch, tip));
            if let Err(e) = started {
                let _ = std::fs::remove_dir_all(self.env_dir(&id));
                return Err(e).with_context(|| format!("starting {id} on Personal's {branch}"));
            }
        }
        // Where the checkout lives: in a VM of the workspace's pool, chosen
        // by capacity, and this clone becomes the peer that holds the
        // refs. On this host only for the test suites' host substrate,
        // where the clone is the checkout.
        let identity = if self.substrate().vm_details().is_some() {
            // Sized for what will run: the clone's config, or Personal's
            // that it will be given (`crate::seed`), as the folder has it.
            let grant = match DevcontainerConfig::discover(&repo) {
                Ok(Some(config)) => config.grant(),
                _ => Self::grant_of(&self.workspace_root),
            };
            self.creating_stage(
                &id,
                if host == environment::Host::Cloud {
                    "finding it a cloud host, which can take a few minutes"
                } else {
                    "finding room for it in the workspace's VMs"
                },
            );
            let placed = self.place_by_capacity(grant, host).and_then(|vm| {
                self.creating_stage(&id, "placing its checkout in the VM");
                self.place_in_vm(&id, &repo, &vm)
            });
            match placed {
                Ok(identity) => identity,
                Err(e) => {
                    // Half an environment is worse than none: the peer goes
                    // with the failure, so a retry starts clean.
                    let _ = std::fs::remove_dir_all(self.env_dir(&id));
                    return Err(e).with_context(|| format!("placing environment {id} in a VM"));
                }
            }
        } else if self.substrate().can_host(&Checkout::Local(repo.clone())) {
            EnvironmentIdentity::local_at(self.workspace_root.clone(), id.clone(), repo)
        } else {
            let _ = std::fs::remove_dir_all(self.env_dir(&id));
            bail!(
                "environment {id} has nowhere to run: {}",
                self.substrate().refusal(&Checkout::Local(repo))
            );
        };
        let supervisor = self.adopt_identity(identity);
        self.seed_from_personal(&supervisor);
        // Supervised for real from its first second, the way a restored
        // environment is (see `reconcile`): the clone carries the project's
        // .devcontainer, and a supervisor left in NoConfig would report a
        // perfectly configured environment as "not configured" until the
        // next restart — which is what it did.
        if let Err(e) = supervisor.recheck() {
            tracing::warn!("environment {id} recheck failed: {e:#}");
        }
        if let Err(e) = self.watch_config(&supervisor) {
            tracing::warn!("environment {id} watcher failed: {e:#}");
        }
        if let Err(e) = self.share_personal(Some(&id)) {
            tracing::info!("environment {id}: Personal's branches not shared yet: {e:#}");
        }
        Ok(supervisor)
    }

    /// Give a new environment the configuration its clone lacks from
    /// Personal's working copy (`crate::seed`), before anything has looked
    /// for its config: read through Personal's files service, or from the
    /// folder, which mirrors it, while that service is not connected yet.
    /// Said in the environment's log; a failure is said and the environment
    /// goes on without, as it would have.
    fn seed_from_personal(&self, supervisor: &Supervisor) {
        let personal = self
            .get(&EnvironmentId::primary())
            .filter(|primary| primary.files().is_connected())
            .map(|primary| (primary.files(), primary.checkout().path().to_path_buf()))
            .unwrap_or_else(|| (Files::Local, self.workspace_root.clone()));
        let (from, from_root) = personal;
        let to_root = supervisor.checkout().path().to_path_buf();
        match crate::seed::from_personal(&from, &from_root, &supervisor.files(), &to_root) {
            Ok(copied) if copied.is_empty() => {}
            Ok(copied) => supervisor.log(format!(
                "this clone had no {} of its own; copied from Personal's working copy",
                copied.join(", ")
            )),
            Err(e) => supervisor.log(format!(
                "copying configuration from Personal's working copy failed: {e:#}"
            )),
        }
    }

    /// Give other environments Personal's branches, as the `personal`
    /// remote in their checkouts (`crate::peer::share_personal`): `only`
    /// that one, or every environment but Personal. What the folder last
    /// fetched from Personal (`refs/taste/vm/*`) is what goes, and an
    /// environment already given exactly that is skipped, as is one whose
    /// checkout is not in a VM that is up — it is given them when it next
    /// syncs. Blocking. The first failure is returned once every
    /// environment has been tried.
    pub fn share_personal(&self, only: Option<&EnvironmentId>) -> Result<()> {
        // One share at a time: a fetch's share runs on a thread of its own
        // now, and two at once would push the same refs twice and race on
        // each checkout's config.
        static SHARING: tracing_mutex::stdsync::Mutex<()> = tracing_mutex::stdsync::Mutex::new(());
        let _sharing = SHARING.lock().unwrap_or_else(|e| e.into_inner());
        let folder = self.workspace_root.clone();
        let Some(git) = taste_git::GitWorkspace::discover(&folder) else {
            return Ok(());
        };
        let branches = git.refs_under("refs/taste/vm/")?;
        if branches.is_empty() {
            return Ok(());
        }
        // The folder's fetched branches go with Personal's, as `upstream/*`
        // (`crate::peer::UPSTREAM_REMOTE`): a fetch that moved them is a
        // share as much as a commit in Personal is.
        let fetched = git
            .refs_under(&format!("refs/remotes/{}/", git.default_remote()))
            .unwrap_or_default();
        let fingerprint = branches
            .iter()
            .chain(fetched.iter())
            .map(|(name, oid)| format!("{name} {oid}\n"))
            .collect::<String>();
        let keys = crate::keys::Keys::for_workspace(&folder);
        let mut first_error = None;
        for supervisor in self.list() {
            let id = supervisor.id().clone();
            if id.is_primary() || only.is_some_and(|only| *only != id) {
                continue;
            }
            let Checkout::Remote { path, .. } = supervisor.checkout() else {
                continue;
            };
            let Some(vm) = supervisor.substrate().vm_details().cloned() else {
                continue;
            };
            // The peer pulls from Personal too, which is what the file
            // tree's Pull reads and rebases by: its branch, the one the
            // checkout has out, upstream of `personal/<branch>`.
            let branch = supervisor
                .files()
                .read_to_string(&path.join(".git/HEAD"))
                .ok()
                .and_then(|head| taste_git::mirror::Head::parse(&head));
            if let (Some(taste_git::mirror::Head::Branch(branch)), Some(peer)) =
                (branch, taste_git::GitWorkspace::discover(supervisor.peer()))
            {
                if let Err(e) = peer.track_personal(&folder, &branch) {
                    first_error.get_or_insert(e.context(format!("environment {id}'s peer")));
                }
            }
            if self.personal_shared.lock().unwrap().get(&id) == Some(&fingerprint) {
                continue;
            }
            match crate::peer::share_personal(&folder, &vm, &keys, &supervisor.files(), &path) {
                Ok(()) => {
                    self.personal_shared
                        .lock()
                        .unwrap()
                        .insert(id, fingerprint.clone());
                }
                Err(e) => {
                    first_error.get_or_insert(e.context(format!("environment {id}")));
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Destroy an environment — but say what it held first.
    ///
    /// The enumeration happens before a single byte is removed, and the
    /// result comes back to the caller whether or not anything was found:
    /// the clone can be the only copy of an agent's unreviewed work, and a
    /// cleanup that quietly eats it is the worst failure this subsystem
    /// has. Images are deliberately left alone — they are shared between
    /// environments with identical config, and reclaiming them is a
    /// separate, explicit garbage-collection action.
    pub async fn destroy(&self, id: &EnvironmentId) -> Result<DestroyReport> {
        if id.is_primary() {
            bail!("the primary environment is the main checkout; it cannot be destroyed");
        }
        let Some(supervisor) = self.get(id) else {
            bail!("no environment {id}");
        };
        // The peer: what the main checkout has never seen is a question
        // about refs, and the dirty count is what the last snapshot holds
        // when the working copy is not here to ask.
        let repo = supervisor.peer().to_path_buf();

        let mut report = DestroyReport::default();
        if repo.is_dir() {
            report.unpublished =
                taste_git::unpublished_work(&repo, &self.workspace_root).unwrap_or_default();
            report.dirty_files = taste_git::GitWorkspace::discover(&repo)
                .and_then(|git| git.status().ok())
                .map(|status| status.len())
                .unwrap_or(0);
        }

        // Its volumes, named while its config is still there to name them
        // (`Supervisor::remove_owned_volume`).
        let volumes = supervisor.owned_volumes().await;
        // Container next: a running container holds the clone's mount.
        let _ = supervisor.stop().await;
        // A checkout in a VM goes after its container, through the files
        // service. Not fatal when it cannot — the VM may be gone — but
        // named in the report, for the reason on `kept_volumes`: the first
        // live run left one behind and the only trace was a log line.
        if let Checkout::Remote { vm, path } = supervisor.checkout().clone() {
            if let Err(e) = supervisor.remove_remote_checkout().await {
                tracing::warn!("removing {id}'s checkout from VM {vm}: {e:#}");
                report.kept_checkout = Some(format!("{} in VM {vm} ({e:#})", path.display()));
            }
        }
        for volume in volumes {
            match supervisor.remove_owned_volume(&volume).await {
                Ok(()) => report.removed_volumes.push(volume),
                // Not fatal — the clone and the container still go, and an
                // environment half-destroyed would be worse than one that
                // left a volume behind — but never silent, for the reason
                // on `kept_volumes`.
                Err(e) => {
                    tracing::warn!("destroying {id}: leaving volume {volume} behind: {e:#}");
                    report.kept_volumes.push(volume);
                }
            }
        }

        let env_dir = self.env_dir(id);
        if env_dir.is_dir() {
            // **Not `?`.** This was the one fallible step between the world
            // changing and anyone being told, and `remove_dir_all` is not
            // atomic: it deletes depth-first and can stop partway on a busy
            // file, a mount a container still holds, or a directory written
            // by a mapped uid. When it did, the early return skipped
            // everything below — the registry kept the environment, the
            // supervisor stayed in the map, and `EnvironmentRemoved` was
            // never published, so the fan-out that aims the panes home
            // never ran. The panes then sat on a directory that was mostly
            // deleted, and the file tree read `not a git repository` off a
            // fresh look while its cached handle still answered `main`
            // (David, 2026-09-17: "Seems like a bug").
            //
            // An environment whose container and volumes are gone and whose
            // clone is half-deleted is gone. Saying so and naming the
            // leftover is strictly better than believing in it.
            match std::fs::remove_dir_all(&env_dir) {
                Ok(()) => report.removed_clone = Some(env_dir),
                Err(e) => {
                    tracing::warn!(
                        "destroying {id}: leaving {} behind: {e:#}",
                        env_dir.display()
                    );
                    report.kept_clone = Some(env_dir);
                }
            }
        }
        // The fleet's watcher holds descriptors on a directory that no
        // longer exists. A dropped supervisor used to take its own watcher
        // with it; now the only thing that can let go is this.
        self.config_watch.forget(&repo);
        self.environments.lock().unwrap().remove(id);
        // And its move, if one was pending: nothing is left to move.
        self.forget_migration(id);
        // Said last, when the environment really is gone: the MCP server
        // unbinds its socket on this, and a socket that still answered
        // would be an identity with nothing behind it.
        self.events
            .publish(Event::EnvironmentRemoved { env: id.clone() });
        Ok(report)
    }

    /// Match the registry to what is actually on disk and in podman.
    ///
    /// Two jobs, both at startup: pick the workspace's existing environment
    /// clones back up, and remove what the single-environment naming scheme
    /// left behind. The sweep reports itself once through the event bus and
    /// the app log — a reset the user is not told about looks like a bug.
    /// Whether this launch has read its environments back from disk. Until
    /// it has, an environment missing from [`Self::list`] may only not be
    /// back yet — which is not the same as there being none.
    pub fn restored(&self) -> bool {
        self.restored.load(Ordering::SeqCst)
    }

    pub async fn reconcile(self: &Arc<Self>) -> ReconcileReport {
        // One at a time: Refresh re-runs this when the ladder never resolved,
        // and two reconciles placing the same checkouts would be two of
        // everything.
        let _one_at_a_time = self.reconciling.lock().await;
        // The last window's watcher first, before any VM's state is read:
        // stopped while it waits, and waited out while it is at work, so
        // no guest it is powering off is taken for a running one
        // (`VmSession::settle_deferred_shutdown`). Every bring-up asks
        // again, for the paths that come here without a reconcile. Not
        // from a probe, which provisions nothing and must not cancel the
        // real window's shutdown of the folder it opened.
        //
        // Then a keeper's marker, gone from every running VM before this
        // window uses one, so the window is the IDE to their idle
        // power-off again (`provision::GUEST_KEEPER_MARKER`). A window
        // reconciles only once it holds the folder, which a keeper serving
        // it let go only after its marker was written
        // (`taste_serve::keeper`), so nothing writes one after this; and
        // whoever wrote it, since a keeper that crashed never removed its
        // own.
        if crate::pool::Pool::provisioning_allowed() {
            let pool = self.pool();
            pool.session()
                .settle_deferred_shutdown(&self.workspace_root, None)
                .await;
            pool.session()
                .keeper_mark(
                    &self.workspace_root,
                    &crate::provision::KeeperMark::ClearAny,
                )
                .await;
        }
        // Where the containers live, before anything asks podman anything.
        // This is the first await of the workspace's life and the only
        // place a VM is allowed to cost a minute — or, once per machine,
        // the guest image's download, which is drawn as it runs (the
        // backlog's header, the startup page) because a gigabyte with no
        // explanation is a hang.
        // The stream first: what it names is what a VM made in this
        // reconcile is built from, and what every VM's release is judged
        // against (`crate::guest` → the stream, followed).
        // Not on a metered connection: a new release found is a gigabyte
        // to fetch by choice, so the check that would find one waits too.
        let stream = if taste_core::network::metered() {
            tracing::info!(
                "the {} stream was not read: the connection is metered",
                crate::guest::STREAM
            );
            StreamRead::Skipped
        } else {
            match crate::guest::refresh_from_stream().await {
                Ok(record) => {
                    tracing::info!(
                        "the {} stream is at {}",
                        crate::guest::STREAM,
                        record.release
                    );
                    StreamRead::Read
                }
                Err(e) => {
                    let e = format!("{e:#}");
                    tracing::warn!("the {} stream could not be read: {e}", crate::guest::STREAM);
                    StreamRead::Failed(e)
                }
            }
        };
        let pool = self.pool();
        // A download happens only for a VM that has to be made: a stream
        // that moved while this workspace's VM exists downloads nothing
        // now, since that VM keeps its release.
        let fetching = pool.will_download() && pool.vms().await.map_or(true, |vms| vms.is_empty());
        if fetching {
            let notice = if taste_core::network::metered() {
                "Fetching the guest image for this machine's VMs (about 1 GiB, once) on a \
                 metered connection: there is none here to boot instead"
            } else {
                "Fetching the guest image for this machine's VMs (about 1 GiB, once)"
            };
            // The log only: the backlog's header draws the fetch as it runs
            // and the startup page has it as a step, so a toast said it a
            // third time (David, 2026-10-24: "I don't need a toast for
            // this").
            taste_core::app_log::push("info", "substrate", notice);
        }
        // The download drawn in the window as it runs: every phase change
        // and every few megabytes, never every chunk — the bus reaches the
        // GTK thread, and a gigabyte arrives in a great many chunks.
        let reporter = {
            let events = self.events.clone();
            let last: Mutex<Option<(std::time::Instant, taste_core::GuestImageFetch)>> =
                Mutex::new(None);
            let stream_for_conclusion = stream.clone();
            let concluded = std::sync::atomic::AtomicBool::new(false);
            Arc::new(move |fetch: taste_core::GuestImageFetch| {
                crate::substrate::report_download(fetch.clone());
                // Downloaded and verified: the step's conclusion now, while
                // the VM is still to boot.
                if fetch.phase == taste_core::GuestImagePhase::Ready
                    && !concluded.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    if let Some(summary) = guest_image_words(&stream_for_conclusion, true) {
                        tracing::info!("startup GuestImage: {summary}");
                        events.publish(Event::StartupConcluded {
                            stage: taste_core::StartupStage::GuestImage,
                            summary,
                        });
                    }
                }
                if fetch_is_news(&last, &fetch) {
                    events.publish(Event::GuestImage(fetch));
                }
            })
        };
        // Other projects' VMs that no window owns go first: they hold the
        // host's memory for nothing, and possibly the room this one needs.
        // Announced as its own step, so it comes BEFORE the boot's
        // announcement — the banner read "stopping other projects' VMs"
        // over a guest already booting when the order was the other way
        // (David, 2026-09-22).
        // What closed IDEs left following their containers first: each is
        // a client of a guest's podman socket, which the guest takes for
        // the IDE being there, so the VM it follows never powers off and
        // never comes due (`crate::lifelong`).
        let reaped = tokio::task::spawn_blocking(crate::lifelong::reap_orphan_followers)
            .await
            .unwrap_or(0);
        if reaped > 0 {
            taste_core::app_log::push(
                "info",
                "substrate",
                &format!(
                    "Ended {reaped} container follower{} closed IDEs had left running, which \
                     kept their VMs from powering off",
                    if reaped == 1 { "" } else { "s" }
                ),
            );
        }
        let (stopped, kept) = self.stop_unowned_vms(&pool).await;
        // And the images no VM is built on any more, at every launch: an
        // old release's base outlived its last VM, a gigabyte and a half,
        // because nothing that removes a VM pruned (2026-12-02).
        let freed = tokio::task::spawn_blocking(|| {
            crate::guest::prune_unused_bases() + crate::guest::drop_unpacked_downloads()
        })
        .await
        .unwrap_or(0);
        if freed > 0 {
            tracing::info!(
                "removed {} MiB of base images and downloads no VM is built on",
                freed >> 20
            );
        }
        self.conclude_sweep(&pool, &stopped, &kept).await;
        // A host with no room for this workspace's VM waits for the spot
        // VMs that hold it, rather than refusing at once.
        if crate::pool::Pool::provisioning_allowed() {
            self.wait_for_room(&pool).await;
        }
        // The guest image is this machine's already: its step is done now,
        // before the VM boots on it.
        if !fetching {
            if let Some(words) = guest_image_words(&stream, false) {
                self.conclude(taste_core::StartupStage::GuestImage, words);
            }
        }
        self.primary()
            .announce_preparing("bringing up the workspace's VM");
        // The VMs' consoles, followed from before the boot so the story
        // has its first lines; again after, for a VM that was made just
        // now.
        let mut was_running = false;
        if let Ok(vms) = pool.vms().await {
            was_running = vms.iter().any(|vm| vm.state.is_up());
            self.follow_vm_consoles(&vms);
        }
        // A VM to boot, as against one already up: how long the last boot
        // took, for the page's ring and time left.
        if !was_running {
            let root = self.workspace_root.clone();
            if let Ok(Some(last)) =
                tokio::task::spawn_blocking(move || crate::timings::last_boot(&root)).await
            {
                self.events.publish(Event::StartupLast {
                    stage: taste_core::StartupStage::Vm,
                    took: last,
                });
            }
        }
        let bringing_up = std::time::Instant::now();
        self.set_substrate(Substrate::resolve_in(&pool, reporter).await);
        self.conclude_vm(&pool, fetching, was_running, bringing_up.elapsed())
            .await;
        if let Ok(vms) = pool.vms().await {
            self.follow_vm_consoles(&vms);
        }

        let substrate = self.substrate();
        // Short, on purpose: the banner's title wraps, and a wrapped title
        // is a window taller than its minimum ("AdwToastOverlay exceeds
        // AdwApplicationWindow height", 2026-09-21). The VM's name is in
        // the Resources view for whoever wants it.
        if let Some(vm) = substrate.vm_details() {
            // The files service's steps are announced by `keeper_for`, in
            // their order: its image first, then the connection. Said here
            // too, "connecting" came before "building the image", and the
            // startup page lit a step it had already passed (2026-10-05:
            // "How did you connect to the files service when it's still
            // starting?").
            self.note_vm(
                &vm.domain,
                "the ladder resolved onto this VM; starting the files service",
            );
        }
        // The primary's checkout, first: it moves into the VM — seeded from
        // the user's folder, uncommitted work included — or, when it is
        // already there, the folder is brought up to date with it. Before
        // the housekeeping and the pool's other VMs, which nothing here
        // reads: behind them, the startup page sat on "Start workspace VM"
        // while other environments' VMs booted and their files services
        // were built, under a log line already saying the files service
        // was starting (David, 2026-10-26: "Why does it stay an earlier
        // stage up top but 'starting files service' below?").
        if substrate.vm_details().is_some() {
            // Not announced here: the placement starts the files service
            // first, building its image when the VM has none, and says
            // each of those and then itself in that order
            // (`place_primary_now`, `keeper_for`). Said here as well, the
            // startup page lit "Sync checkout into VM" first, and the image
            // build — minutes, with its progress — ran under that row,
            // since the page never steps back (2026-10-05).
            let registry = self.clone();
            match tokio::task::spawn_blocking(move || registry.place_primary_now()).await {
                Ok(Ok(Some(sync))) => {
                    if let Some(note) = sync.note {
                        let note = format!("the folder you opened: {note}");
                        taste_core::app_log::push("info", "environments", &note);
                        self.events.publish(Event::Toast(note));
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(e)) => {
                    let note = format!(
                        "the primary environment's checkout could not be placed in the \
                         workspace's VM ({e:#}); it stays on this machine"
                    );
                    taste_core::app_log::push("warn", "environments", &note);
                    self.events.publish(Event::Toast(note));
                }
                Err(e) => tracing::warn!("placing the primary did not finish: {e}"),
            }
        }

        // The primary is not in `restored` (it is not a clone). Its first
        // check waits for its checkout to be placed rather than running
        // with the window's first frame: a container started before that
        // would bind the folder on this host, and the one started now binds
        // the checkout in the VM. It does NOT wait for the fleet below:
        // moving, restoring, and rechecking every other environment one at
        // a time is minutes on a restored fleet, and the primary's startup
        // page sat on "the container comes next" through all of it (David,
        // 2026-09-22: "This is not enough progress info for such a slow
        // step"). Nothing the fleet does is anything the primary's check
        // reads.
        let primary = self.primary();
        if let Err(e) = primary.recheck() {
            tracing::warn!("the primary environment's recheck failed: {e:#}");
        }
        if let Err(e) = self.watch_config(&primary) {
            tracing::warn!("the primary environment's watcher failed: {e:#}");
        }
        primary.probe_agent_hosting().await;

        // The legacy scheme's containers were made before any checkout
        // could be in a VM, so they are wherever a local checkout runs.
        let mut swept = reconcile::sweep_legacy_resources(
            &self.workspace_root,
            &self.substrate_for(&taste_core::environment::Checkout::Local(
                self.workspace_root.clone(),
            )),
        )
        .await;
        // VMs whose workspaces have left this machine. Asked only where a
        // VM could have been made, so a host that cannot run one is not
        // asked anything.
        if substrate.vm_details().is_some() || crate::pool::Pool::provisioning_allowed() {
            if let Ok(stale) = pool.stale().await {
                let (cleared, kept) = crate::disposable::clear_strays(pool.session(), stale).await;
                for (domain, folder, bytes) in cleared {
                    taste_core::app_log::push(
                        "info",
                        "substrate",
                        &format!(
                            "removed VM {domain}: {} is no longer on this machine, and the VM \
                             held nothing it lacked when its window last closed ({:.1} GiB)",
                            folder.display(),
                            bytes as f64 / f64::from(1u32 << 30)
                        ),
                    );
                }
                swept.stray_vms = kept;
            }
            match pool.session().sweep_orphans().await {
                Ok(sweep) => {
                    if !sweep.removed.is_empty() {
                        taste_core::app_log::push(
                            "info",
                            "substrate",
                            &format!(
                                "cleared {} leftover(s) of VMs that were never made or were \
                                 lost: {}",
                                sweep.removed.len(),
                                sweep
                                    .removed
                                    .iter()
                                    .map(|path| path.display().to_string())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        );
                    }
                    // Left, with their disks: the pool cannot see these VMs,
                    // and only a person can say what their disks are worth.
                    for (record, why) in sweep.unreadable {
                        let disk = record.with_file_name(
                            record
                                .file_name()
                                .and_then(|n| n.to_str())
                                .and_then(|n| n.strip_suffix(".machine.json"))
                                .map(|vm| format!("{vm}.qcow2"))
                                .unwrap_or_default(),
                        );
                        taste_core::app_log::push(
                            "warn",
                            "substrate",
                            &format!(
                                "the VM record {} cannot be read ({why}), so its VM is left out \
                                 of every pool and its disk {} is kept; remove both to reclaim \
                                 the disk",
                                record.display(),
                                disk.display()
                            ),
                        );
                    }
                }
                Err(e) => tracing::debug!("sweeping VMs' leftovers: {e:#}"),
            }
            // What is no longer wanted, though nothing is short of room yet:
            // VMs long unused, and downloads whose base is unpacked.
            let retired =
                crate::disposable::retire_idle(pool.session(), &self.workspace_root).await;
            let dropped = tokio::task::spawn_blocking(crate::guest::drop_unpacked_downloads)
                .await
                .unwrap_or(0);
            let gib = |bytes: u64| bytes as f64 / f64::from(1u32 << 30);
            if !retired.is_empty() {
                taste_core::app_log::push(
                    "info",
                    "substrate",
                    &format!(
                        "removed {} VM(s) unused for {} days, {:.1} GiB: {}",
                        retired.len(),
                        crate::disposable::IDLE_RETIREMENT.as_secs() / 86_400,
                        gib(retired.iter().map(|(_, size)| size).sum()),
                        retired
                            .iter()
                            .map(|(domain, _)| domain.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                );
            }
            if dropped > 0 {
                taste_core::app_log::push(
                    "info",
                    "substrate",
                    &format!(
                        "removed guest image downloads already unpacked: {:.1} GiB",
                        gib(dropped)
                    ),
                );
            }
        }
        let mut report = ReconcileReport {
            restored: self.restore_from_disk(),
            swept,
        };
        self.restored.store(true, Ordering::SeqCst);
        report.restored.sort();

        // The pool's other VMs: every VM a restored environment's checkout
        // is in is brought up and registered, so its environments have
        // their substrate; a VM the pool no longer has leaves its
        // environments to be placed anew below.
        if substrate.vm_details().is_some() {
            // Not a cloud host: one is started when an environment in it is
            // (`Self::wake_vm_of`), since it bills while it runs.
            let wanted: std::collections::BTreeSet<String> = self
                .list()
                .into_iter()
                .filter_map(|s| s.checkout().vm().map(str::to_string))
                .filter(|vm| self.substrate_of_vm(vm).is_none())
                .filter(|vm| !pool.is_cloud_host(vm))
                .collect();
            for domain in wanted {
                match pool.ensure_vm(&domain).await {
                    Ok((vm, facts)) => {
                        self.register_vm(&vm, facts);
                    }
                    Err(e) => {
                        let note = format!(
                            "VM {domain} holds environments of this workspace and could not \
                             be brought up ({e:?})"
                        );
                        taste_core::app_log::push("warn", "environments", &note);
                    }
                }
            }
        }
        // Checkouts in a VM get their files service now that the VM is
        // up, one keeper per VM. Off the reactor: connecting a keeper may
        // build an image.
        let mut by_vm: std::collections::BTreeMap<String, Vec<Arc<Supervisor>>> =
            std::collections::BTreeMap::new();
        for supervisor in self.list() {
            if let Some(vm) = supervisor.checkout().vm() {
                by_vm.entry(vm.to_string()).or_default().push(supervisor);
            }
        }
        for (domain, remote) in by_vm {
            let Some(vm) = self
                .substrate_of_vm(&domain)
                .and_then(|s| s.vm_details().cloned())
            else {
                continue;
            };
            let registry = self.clone();
            let connected = tokio::task::spawn_blocking(move || registry.keeper_for(&vm)).await;
            match connected {
                Ok(Ok(keeper)) => {
                    for supervisor in &remote {
                        supervisor.set_keeper(keeper.clone());
                    }
                }
                Ok(Err(e)) => {
                    let note = format!(
                        "the files service for VM {domain} could not be connected ({e:#}); \
                         environments whose checkouts are in it cannot be read"
                    );
                    taste_core::app_log::push("warn", "environments", &note);
                    self.events.publish(Event::Toast(note));
                }
                Err(e) => tracing::warn!("connecting the keeper did not finish: {e}"),
            }
        }
        // Environments made before the flip have their checkouts on this
        // host, where nothing runs any more. Each is moved into a VM of the
        // pool with its uncommitted work — the clone becomes its peer, as
        // a new environment's would — before its first check, so the check
        // finds it where it can run rather than refusing it.
        if substrate.vm_details().is_some() {
            // One line for the lot: each move is in the app log, and a
            // toast per environment is nine toasts on a launch (David,
            // 2026-09-21: "Don't give me a toast with every env move").
            let mut moved: Vec<String> = Vec::new();
            let mut failed: Vec<String> = Vec::new();
            for id in report.restored.clone() {
                let Some(supervisor) = self.get(&id) else {
                    continue;
                };
                if !supervisor.checkout().is_local() {
                    continue;
                }
                supervisor.announce_preparing("moving the checkout into the VM");
                let registry = self.clone();
                let outcome = {
                    let id = id.clone();
                    tokio::task::spawn_blocking(move || registry.migrate_environment(&id)).await
                };
                match outcome {
                    Ok(Ok(vm)) => {
                        taste_core::app_log::push(
                            "info",
                            "environments",
                            &format!(
                                "environment {id}'s checkout moved from this host into VM {vm}, \
                                 with its uncommitted work; the clone here is its peer now"
                            ),
                        );
                        moved.push(id.to_string());
                    }
                    Ok(Err(e)) => {
                        taste_core::app_log::push(
                            "warn",
                            "environments",
                            &format!(
                                "environment {id}'s checkout is on this host, where nothing \
                                 runs, and moving it into the workspace's VM failed ({e:#}); it \
                                 cannot run until it is moved"
                            ),
                        );
                        failed.push(id.to_string());
                    }
                    Err(e) => tracing::warn!("moving {id} into the VM did not finish: {e}"),
                }
            }
            if !moved.is_empty() || !failed.is_empty() {
                let mut note = String::new();
                if !moved.is_empty() {
                    note.push_str(&format!(
                        "{} environment{} moved into the workspace's VM ({})",
                        moved.len(),
                        if moved.len() == 1 { "" } else { "s" },
                        moved.join(", ")
                    ));
                }
                if !failed.is_empty() {
                    if !note.is_empty() {
                        note.push_str("; ");
                    }
                    note.push_str(&format!(
                        "{} could not be moved and cannot run ({}); the app log says why",
                        failed.len(),
                        failed.join(", ")
                    ));
                }
                self.events.publish(Event::Toast(note));
            }
        }

        // The restore path: an environment whose VM is gone — undefined by
        // hand, lost with a disk, or left on another machine — is placed
        // anew from its peer and its last snapshot (docs/ENVIRONMENTS.md →
        // "Uncommitted work, backups, and artifacts"). Moving is restore.
        if substrate.vm_details().is_some() {
            // Gone means its record is gone. A VM that has one but did not
            // come up — a boot that failed, a host short of memory — still
            // holds the checkout and the agent's home: placed anew from the
            // last snapshot, both were left behind in it (2026-10-22's
            // audit). Its environments wait for it, saying why, and a pool
            // that cannot be asked places nothing anew.
            let defined: Option<std::collections::HashSet<String>> = pool
                .all_vms()
                .await
                .ok()
                .map(|vms| vms.into_iter().map(|vm| vm.domain).collect());
            let orphaned: Vec<Arc<Supervisor>> = self
                .list()
                .into_iter()
                .filter(|s| !s.id().is_primary())
                .filter(|s| {
                    s.checkout().vm().is_some_and(|vm| {
                        self.substrate_of_vm(vm).is_none()
                            && !pool.is_cloud_host(vm)
                            && defined.as_ref().is_some_and(|defined| {
                                if defined.contains(vm) {
                                    let note = format!(
                                        "environment {} waits for VM {vm}, which did not come \
                                         up; it holds its checkout, so it is not placed anew",
                                        s.id()
                                    );
                                    taste_core::app_log::push("warn", "environments", &note);
                                    false
                                } else {
                                    true
                                }
                            })
                    })
                })
                .collect();
            // One toast per VM the environments came from, counting them,
            // rather than one per environment (David, 2026-09-21: "<count>
            // environments migrated from <vm>"); each move is still its
            // own line in the app log.
            let mut migrated: BTreeMap<String, usize> = BTreeMap::new();
            let mut failed: BTreeMap<String, usize> = BTreeMap::new();
            for supervisor in orphaned {
                let id = supervisor.id().clone();
                let from = supervisor
                    .checkout()
                    .vm()
                    .unwrap_or("a VM this workspace no longer has")
                    .to_string();
                let registry = self.clone();
                let restored =
                    tokio::task::spawn_blocking(move || registry.replace_environment(&id)).await;
                match restored {
                    Ok(Ok(vm)) => {
                        taste_core::app_log::push(
                            "info",
                            "environments",
                            &format!(
                                "environment {} migrated from {from} to {vm}, from its peer and its \
                                 last snapshot",
                                supervisor.id()
                            ),
                        );
                        *migrated.entry(from).or_default() += 1;
                    }
                    Ok(Err(e)) => {
                        taste_core::app_log::push(
                            "warn",
                            "environments",
                            &format!(
                                "environment {} could not be migrated from {from} ({e:#}); it \
                                 cannot run until it is",
                                supervisor.id()
                            ),
                        );
                        *failed.entry(from).or_default() += 1;
                    }
                    Err(e) => tracing::warn!("placing an environment anew did not finish: {e}"),
                }
            }
            let plural = |n: usize| {
                if n == 1 {
                    "environment"
                } else {
                    "environments"
                }
            };
            for (from, count) in migrated {
                self.events.publish(Event::Toast(format!(
                    "{count} {} migrated from {from}",
                    plural(count)
                )));
            }
            for (from, count) in failed {
                self.events.publish(Event::Toast(format!(
                    "{count} {} could not be migrated from {from}; the app log says why",
                    plural(count)
                )));
            }
        }

        // A restored environment is supervised for real from here: it
        // re-adopts its own running container (by label) and starts
        // watching its own config. Leaving it in NoConfig would make a
        // perfectly healthy environment report safe mode to whatever binds
        // to it next.
        for id in &report.restored {
            let Some(supervisor) = self.get(id) else {
                continue;
            };
            // Before anything mounts it. A clone made by an older build
            // hardlinked its object store to the main checkout's, and a
            // `:Z` bind mount relabels an inode for everyone holding it —
            // so starting one environment took git away from all the
            // others and rewrote labels inside the user's home on the way
            // (`taste_git::clone_local` says the whole of it). New clones
            // no longer share; the ones already on disk are repaired here,
            // once, at the only moment the IDE is certainly the only thing
            // touching them.
            //
            // Idempotent and cheap after the first pass — one `stat` per
            // file in `.git` — so it needs no marker on disk saying it has
            // run. Blocking: it copies the object store the first time.
            let peer = supervisor.peer().to_path_buf();
            let unshared =
                tokio::task::spawn_blocking(move || taste_git::unshare_inodes(&peer)).await;
            match unshared {
                Ok(Ok(0)) => {}
                Ok(Ok(broken)) => {
                    let note = format!(
                        "environment {id}: gave {broken} git file{} of its own back to it \
                         (they were shared with another checkout, which is what took \
                         git away from this environment)",
                        if broken == 1 { "" } else { "s" }
                    );
                    tracing::info!("{note}");
                    taste_core::app_log::push("info", "environments", &note);
                }
                // Worth saying and not worth stopping for: the environment
                // still works for everything that is not git, and the next
                // startup tries again.
                Ok(Err(e)) => tracing::warn!("environment {id}: unsharing git objects: {e:#}"),
                Err(e) => tracing::warn!("environment {id}: the unshare task did not finish: {e}"),
            }
            if let Err(e) = supervisor.recheck() {
                tracing::warn!("environment {id} recheck failed: {e:#}");
            }
            if let Err(e) = self.watch_config(&supervisor) {
                tracing::warn!("environment {id} watcher failed: {e:#}");
            }
            // An ADOPTED container has never been asked whether it can host
            // an agent — `recheck` is synchronous and adoption happens
            // inside it, so the question waits for here. Without this, every
            // chat in an environment the IDE did not itself start would keep
            // the outside-confined topology until something restarted it.
            supervisor.probe_agent_hosting().await;
        }

        // Anything that adopted a container now confirms it is really
        // there, on the substrate that was just resolved. Usually a no-op
        // — adoption reads `podman ps`, so it cannot adopt something that
        // is gone — and it is here for the ordering rather than for today:
        // the substrate is resolved a few lines above this, and an
        // environment must never end up believing in a container that
        // belongs to a podman it is no longer talking to.
        self.reconcile_containers().await;

        // The substrate says once, at the top, when it is not the host —
        // and says loudly when it is the host and should not have been.
        // A VM the user believes they have and do not is the one substrate
        // failure that must never be silent.
        if let Some(note) = substrate.note() {
            taste_core::app_log::push("warn", "substrate", note);
            self.events.publish(Event::Toast(note.to_string()));
        } else if let Some(line) = substrate.log() {
            // Something to record, nothing to interrupt anyone for: the
            // ladder ended where it was always going to end. See
            // `substrate::Descent`.
            taste_core::app_log::push("info", "substrate", line);
        } else if substrate.is_resolved() {
            taste_core::app_log::push(
                "info",
                "substrate",
                &format!(
                    "this workspace's containers run on {}",
                    substrate.provider().describe()
                ),
            );
        }

        // Every environment that will ever be restored is supervised by
        // now, so this is the moment the disk budget can start counting a
        // complete fleet. Here rather than in the constructor because this
        // is the registry's first code to run on the runtime, and a task
        // spawned off the main thread has nowhere to go.
        self.start_disk_meter();
        self.start_vm_meter();
        self.start_migration_clock();
        {
            let registry = self.clone();
            tokio::spawn(async move { registry.resume_retirements().await });
        }

        if !report.swept.is_empty() {
            let message = report.swept.summary();
            taste_core::app_log::push("warn", "environments", &message);
            self.events.publish(Event::Toast(message));
        }
        for stray in &report.swept.stray_vms {
            let message = stray.notice();
            taste_core::app_log::push("warn", "environments", &message);
            self.events.publish(Event::ToastAction {
                message,
                label: "Remove…".into(),
                action: format!("{STRAY_ACTION}{}", stray.domain),
                // Until it is answered: removing a disk is a decision, and a
                // notice gone in five seconds is no way to be asked one.
                timeout_seconds: 0,
            });
        }
        report
    }

    /// A VM made for a folder no longer on this machine, as the notice
    /// about it named it (`STRAY_ACTION`), when it still is one: its
    /// question can be asked of it.
    pub async fn stray_vm(&self, domain: &str) -> Option<crate::disposable::Stray> {
        let stale = self.pool().stale().await.ok()?;
        let vm = stale.into_iter().find(|vm| vm.domain == domain)?;
        Some(crate::disposable::Stray {
            domain: vm.domain.clone(),
            folder: vm.workspace_root.clone(),
            bytes: std::fs::metadata(vm.disk_path())
                .map(|m| {
                    use std::os::unix::fs::MetadataExt;
                    m.blocks() * 512
                })
                .unwrap_or(0),
        })
    }

    /// Remove the VM `domain`, made for a folder no longer on this machine,
    /// on the user's word: the VM, its disk, and the rest of it
    /// (`VmSession::destroy`). Refused when its folder has come back
    /// since the notice — it is that folder's VM again.
    pub async fn remove_stray_vm(&self, domain: &str) -> Result<()> {
        let pool = self.pool();
        let stale = pool.stale().await?;
        let Some(vm) = stale.into_iter().find(|vm| vm.domain == domain) else {
            bail!("{domain} is no longer a VM of a folder that is gone; it was left as it is");
        };
        pool.session().destroy(&vm).await?;
        crate::guest::prune_unused_bases();
        taste_core::app_log::push(
            "info",
            "substrate",
            &format!(
                "removed VM {domain}, made for {}, on the user's word",
                vm.workspace_root.display()
            ),
        );
        Ok(())
    }

    /// The environments whose containers already run, picked up as they
    /// are, for a client that only attaches to what runs — the keeper
    /// (docs/spikes/agent-continuity.md, phase 5). Nothing is booted,
    /// placed, synced, built, or started: only the workspace's VMs already
    /// up on this host are looked at, each registered with its files
    /// service when that runs ([`Self::running_keeper`], which starts
    /// none), and each environment whose checkout is in one adopts its own
    /// running container by label ([`Supervisor::recheck`]). A cloud host
    /// is not looked at. The environments found running, in no
    /// particular order.
    pub async fn attach_running(self: &Arc<Self>) -> Vec<EnvironmentId> {
        self.restore_from_disk();
        let pool = self.pool();
        let vms = match pool.vms().await {
            Ok(vms) => vms,
            Err(e) => {
                tracing::warn!("the workspace's VMs could not be listed: {e:#}");
                return Vec::new();
            }
        };
        let pinned = Placement::read(&environment::env_dir(
            &self.workspace_root,
            &EnvironmentId::primary(),
        ));
        let mut running = Vec::new();
        for vm in vms.iter().filter(|vm| vm.state.is_up() && !vm.is_cloud()) {
            let facts = match pool.facts(vm).await {
                Ok(facts) => facts,
                Err(e) => {
                    tracing::warn!("VM {}: {e:#}", vm.domain);
                    continue;
                }
            };
            let substrate = self.register_vm(vm, facts);
            if let Some(placement) = pinned.as_ref().filter(|p| p.vm == vm.domain) {
                let primary = self.primary();
                primary.set_checkout(Checkout::Remote {
                    vm: vm.domain.clone(),
                    path: placement.path.clone(),
                });
                primary.set_substrate(substrate.clone());
            }
            // Connected to only if it runs: the files service is started by
            // a window, never by whoever attaches with none open. Without
            // it the environments go on, and their file requests fail
            // saying the service is not connected.
            let registry = self.clone();
            let held = vm.clone();
            let keeper =
                match tokio::task::spawn_blocking(move || registry.running_keeper(&held)).await {
                    Ok(Ok(keeper)) => keeper,
                    Ok(Err(e)) => {
                        tracing::warn!("VM {}: its files service: {e:#}", vm.domain);
                        None
                    }
                    Err(e) => {
                        tracing::warn!("VM {}: {e}", vm.domain);
                        None
                    }
                };
            if keeper.is_none() {
                tracing::info!(
                    "VM {}: its files service is not running; its environments are attached \
                     without it",
                    vm.domain
                );
            }
            for supervisor in self.list() {
                if supervisor.checkout().vm() != Some(vm.domain.as_str()) {
                    continue;
                }
                if let Some(keeper) = &keeper {
                    supervisor.set_keeper(keeper.clone());
                }
                let checking = supervisor.clone();
                match tokio::task::spawn_blocking(move || checking.recheck()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::warn!("environment {}: {e:#}", supervisor.id()),
                    Err(e) => tracing::warn!("environment {}: {e}", supervisor.id()),
                }
                if matches!(
                    supervisor.state(),
                    crate::supervisor::SupervisorState::Running { .. }
                ) {
                    running.push(supervisor.id().clone());
                }
            }
        }
        running
    }

    /// Tell this workspace's running VMs on this machine that a keeper,
    /// not a window, is attached to them, or that it is going
    /// (`VmSession::keeper_mark`): what `taste_serve::keeper` does once it
    /// has attached, and at its exit. The VMs told.
    pub async fn keeper_mark(&self, mark: &crate::provision::KeeperMark) -> Vec<String> {
        if !crate::pool::Pool::provisioning_allowed() {
            return Vec::new();
        }
        self.pool()
            .session()
            .keeper_mark(&self.workspace_root, mark)
            .await
    }

    /// Environments whose clone directory survived a restart. The directory
    /// is the inventory of record — a state file that disagreed with the
    /// disk would be a second source of truth about what exists.
    fn restore_from_disk(self: &Arc<Self>) -> Vec<EnvironmentId> {
        let base = self
            .environments_base
            .join(environment::workspace_key(&self.workspace_root));
        let Ok(entries) = std::fs::read_dir(&base) else {
            return Vec::new();
        };
        let mut restored = Vec::new();
        for entry in entries.flatten() {
            if !entry.path().join("repo").is_dir() {
                continue;
            }
            let Ok(id) = EnvironmentId::parse(entry.file_name().to_string_lossy()) else {
                continue;
            };
            if id.is_primary() || self.get(&id).is_some() {
                continue;
            }
            self.adopt(id.clone());
            restored.push(id);
        }
        restored
    }
}

/// The sentence for the VMs stopped: which other projects' VMs were
/// running with no window open, by the folder each VM's XML names.
/// The projects VMs belong to, by folder name (the domain where a VM
/// names no folder).
/// `jobs` run at once on the blocking pool, each held to `bound`: what each
/// came to, in `jobs`' order, one that ran past it said so — it goes on in
/// the background, and nothing waits for it. What a close brings home from
/// the environments with (`EnvironmentRegistry::bring_home_for_close`), so
/// a VM that does not answer holds the close for `bound` at most, not for
/// the sum of them.
pub async fn bounded_each<F>(
    jobs: Vec<(EnvironmentId, F)>,
    bound: std::time::Duration,
) -> Vec<(EnvironmentId, std::result::Result<(), String>)>
where
    F: FnOnce() -> anyhow::Result<()> + Send + 'static,
{
    // Every one started before any is waited for, so they run at once and
    // the wait is the slowest's, held to `bound`.
    let running: Vec<_> = jobs
        .into_iter()
        .map(|(id, job)| {
            let work = tokio::spawn(tokio::time::timeout(
                bound,
                tokio::task::spawn_blocking(job),
            ));
            (id, work)
        })
        .collect();
    let mut came = Vec::new();
    for (id, work) in running {
        let result = match work.await {
            Ok(Ok(Ok(Ok(())))) => Ok(()),
            Ok(Ok(Ok(Err(e)))) => Err(format!("{e:#}")),
            Ok(Ok(Err(e))) | Err(e) => Err(format!("it stopped: {e}")),
            Ok(Err(_)) => Err(format!("did not answer in {} s", bound.as_secs())),
        };
        came.push((id, result));
    }
    came
}

fn project_names(vms: &[Vm]) -> Vec<String> {
    vms.iter()
        .map(|vm| {
            vm.workspace_root
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| vm.domain.clone())
        })
        .collect()
}

fn vms_noun(n: usize) -> &'static str {
    if n == 1 {
        "VM"
    } else {
        "VMs"
    }
}

fn vms_words(n: usize) -> String {
    format!("{n} {}", vms_noun(n))
}

/// Why what the IDE would do by its own choice — a move, a fetch ahead of
/// one, a package check — waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// The connection is metered (`taste_core::network`).
    Metered,
    /// The user is presenting (`taste_core::presenting`).
    Presenting,
}

impl Hold {
    /// Whether anything is held now, and why. Reads the presentation file:
    /// for the runtime's threads, not the GTK one.
    fn now() -> Option<Self> {
        taste_core::presenting::refresh();
        if taste_core::network::metered() {
            Some(Hold::Metered)
        } else if taste_core::presenting::presenting() {
            Some(Hold::Presenting)
        } else {
            None
        }
    }

    fn while_words(self) -> &'static str {
        match self {
            Hold::Metered => "while the connection is metered",
            Hold::Presenting => "while the user is presenting",
        }
    }

    fn after_words(self) -> &'static str {
        match self {
            Hold::Metered => "once it is not",
            Hold::Presenting => "once the presentation ends",
        }
    }
}

/// How many lines of a VM's story are kept. A CoreOS boot is several
/// hundred lines of console; the page that shows them caps itself too.
const VM_LOG_CAPACITY: usize = 4000;

/// One line into a VM's story, and onto the bus.
use crate::supervisor::SupervisorState;

/// Migrations: environments in a VM behind the stream, moved to a VM on the
/// current release (`crate::migration` has the rules and the clock).
impl EnvironmentRegistry {
    /// The pending move of `env`, if its VM is behind the stream.
    pub fn migration_of(&self, env: &EnvironmentId) -> Option<crate::migration::Migration> {
        self.migrations.lock().unwrap().get(env).cloned()
    }

    /// Every minute: the stream read again every few hours, the
    /// environments' VMs judged against it, the new release's base image
    /// fetched ahead of the moves, and whatever the clock says is due.
    /// Started once, at the end of the first reconcile — the first moment
    /// the pool is known.
    pub fn start_migration_clock(self: &Arc<Self>) {
        if self.migration_clock_started.swap(true, Ordering::SeqCst) {
            return;
        }
        const TICK: std::time::Duration = std::time::Duration::from_secs(60);
        const STREAM_EVERY: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut stream_read = std::time::Instant::now();
            loop {
                tokio::time::sleep(TICK).await;
                let Some(registry) = weak.upgrade() else {
                    break;
                };
                if stream_read.elapsed() >= STREAM_EVERY && !taste_core::network::metered() {
                    if let Err(e) = crate::guest::refresh_from_stream().await {
                        tracing::warn!("reading the {} stream: {e:#}", crate::guest::STREAM);
                    }
                    stream_read = std::time::Instant::now();
                }
                registry.detect_migrations().await;
                registry.prefetch_guest_image();
                registry.tick_migrations();
            }
        });
    }

    /// Judge each environment's VM against the stream: a move recorded for
    /// one that is behind — picked back up from its directory after a
    /// restart — and cleared for one that is not. An environment other
    /// than the primary with nothing running has nobody to ask, and moves
    /// at once.
    pub async fn detect_migrations(self: &Arc<Self>) {
        if self.substrate().vm_details().is_none() {
            return;
        }
        let Ok(image) = crate::guest::image() else {
            return;
        };
        let pool = self.pool();
        let Ok(vms) = pool.all_vms().await else {
            return;
        };
        let mut releases: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut outdated: BTreeMap<String, Option<String>> = BTreeMap::new();
        for vm in &vms {
            releases.insert(vm.domain.clone(), pool.release_of(vm).await);
            outdated.insert(vm.domain.clone(), pool.outdated(vm, &image).await);
        }
        self.prepare_golden(&image, &vms).await;
        let now = now_secs();
        let mut idle = Vec::new();
        for supervisor in self.list() {
            let id = supervisor.id().clone();
            let Some(domain) = supervisor.checkout().vm().map(str::to_string) else {
                continue;
            };
            let dir = self.env_dir(&id);
            let release = releases.get(&domain).cloned().flatten();
            let Some(from) = outdated.get(&domain).cloned().flatten() else {
                // Not behind: what is left to age is the packages.
                self.detect_package_refresh(&supervisor, &domain, release.as_deref(), now)
                    .await;
                continue;
            };
            let known = self
                .migrations
                .lock()
                .unwrap()
                .get(&id)
                .cloned()
                .filter(|m| m.kind == crate::migration::Kind::Guest);
            let migration = match known.or_else(|| {
                crate::migration::Migration::read(&dir)
                    .filter(|m| m.from_vm == domain && m.kind == crate::migration::Kind::Guest)
            }) {
                Some(mut m) => {
                    m.to_release = image.release.clone();
                    m
                }
                None => {
                    let note = if from == image.release {
                        format!(
                            "environment {id} is in VM {domain}, made before {from}'s golden \
                             base; it moves to a VM on it"
                        )
                    } else {
                        format!(
                            "environment {id} is in VM {domain} on {from}, behind stable's {}; \
                             it moves to a VM on {}",
                            image.release, image.release
                        )
                    };
                    taste_core::app_log::push("info", "environments", &note);
                    crate::migration::Migration::new(&domain, &from, &image.release, now)
                }
            };
            if let Err(e) = migration.write(&dir) {
                tracing::warn!("recording {id}'s move: {e:#}");
            }
            // A move that failed waits as a forced one does before it is
            // tried again, or one with no room for it was tried, and
            // toasted, every minute (2026-10-20). Another's move finishing
            // lets it go sooner (`relocate`).
            let resting = migration
                .failed_at
                .is_some_and(|at| now.saturating_sub(at) < crate::migration::RETRY_AFTER.as_secs());
            self.migrations
                .lock()
                .unwrap()
                .insert(id.clone(), migration);
            let running = matches!(
                supervisor.state(),
                SupervisorState::Running { .. }
                    | SupervisorState::Starting
                    | SupervisorState::Building
                    | SupervisorState::Preparing { .. }
            );
            if !running && !id.is_primary() && !resting {
                idle.push(id);
            }
        }
        // Not while held: a move with nothing running in it still makes a
        // VM, which a metered connection pays for and a presentation feels.
        if Hold::now().is_some() {
            return;
        }
        for id in idle {
            self.spawn_relocate(id, "nothing was running in it".to_string());
        }
    }

    /// A package refresh recorded for `supervisor` when its image needs
    /// one — the image its tag names was rebuilt since this container
    /// started, its package manager has updates, or a week has passed since
    /// its last build from nothing — and cleared when it does not. The
    /// daily check is started from here, off the clock's tick. Only for a
    /// running container: it is what the check runs in and what a refresh
    /// restarts.
    async fn detect_package_refresh(
        self: &Arc<Self>,
        supervisor: &Arc<Supervisor>,
        domain: &str,
        release: Option<&str>,
        now: u64,
    ) {
        use crate::migration::{age_words, PACKAGES_BACKSTOP, PACKAGES_CHECK_EVERY};
        let id = supervisor.id().clone();
        let dir = self.env_dir(&id);
        let clear = || {
            if self.migrations.lock().unwrap().remove(&id).is_some() {
                crate::migration::Migration::clear(&dir);
            }
        };
        if !matches!(supervisor.state(), SupervisorState::Running { .. }) {
            // Kept while it is starting again after its own refresh;
            // dropped for one that stopped.
            if !matches!(
                supervisor.state(),
                SupervisorState::Starting | SupervisorState::Building
            ) {
                clear();
            }
            return;
        }
        let Some(image) = running_image(supervisor).await else {
            return;
        };
        let key = format!("{domain}|{}", image.name);
        let record = self.image_record(&key);
        let fresh = record.fresh_at.unwrap_or(image.tag_created);
        let why = if image.running_id != image.tag_id {
            Some("the image it runs was rebuilt since its container started".to_string())
        } else if now.saturating_sub(fresh) >= PACKAGES_BACKSTOP.as_secs() {
            Some(format!(
                "a week has passed since its last build from nothing ({})",
                age_words(now.saturating_sub(fresh))
            ))
        } else if let Some(found) = record.stale.clone() {
            Some(found)
        } else {
            let checked = record.checked_at.unwrap_or(0).max(fresh);
            if now.saturating_sub(checked) >= PACKAGES_CHECK_EVERY.as_secs() {
                self.spawn_image_check(key, supervisor.clone(), image);
            }
            None
        };
        let Some(why) = why else {
            clear();
            return;
        };
        let known = self.migrations.lock().unwrap().get(&id).cloned();
        let migration = match known.or_else(|| crate::migration::Migration::read(&dir)) {
            Some(mut m) if m.kind == crate::migration::Kind::Packages => {
                m.to_release = why;
                m
            }
            _ => {
                taste_core::app_log::push(
                    "info",
                    "environments",
                    &format!("environment {id} is due updated packages: {why}"),
                );
                crate::migration::Migration::packages(domain, release.unwrap_or("?"), &why, now)
            }
        };
        if let Err(e) = migration.write(&dir) {
            tracing::warn!("recording {id}'s package refresh: {e:#}");
        }
        self.migrations.lock().unwrap().insert(id, migration);
    }

    /// Where the workspace keeps what is known of its images' packages.
    fn image_records_path(&self) -> PathBuf {
        self.environments_base
            .join(environment::workspace_key(&self.workspace_root))
            .join("image-freshness.json")
    }

    fn image_records(&self) -> BTreeMap<String, crate::migration::ImageRecord> {
        std::fs::read_to_string(self.image_records_path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn image_record(&self, key: &str) -> crate::migration::ImageRecord {
        self.image_records().remove(key).unwrap_or_default()
    }

    fn update_image_record(
        &self,
        key: &str,
        change: impl FnOnce(&mut crate::migration::ImageRecord),
    ) {
        let _one_writer = self.image_records_lock.lock().unwrap();
        let mut records = self.image_records();
        change(records.entry(key.to_string()).or_default());
        let path = self.image_records_path();
        let part = path.with_extension("json.part");
        let written = serde_json::to_string_pretty(&records)
            .map_err(anyhow::Error::from)
            .and_then(|text| Ok(std::fs::write(&part, text)?))
            .and_then(|()| Ok(std::fs::rename(&part, &path)?));
        if let Err(e) = written {
            tracing::warn!("recording image {key}: {e:#}");
        }
    }

    /// Ask the image's package manager, in `supervisor`'s running
    /// container, whether anything has an update — or, for an image pulled
    /// from a registry rather than built, whether the registry has a newer
    /// one — and record the answer for every environment on the image.
    /// One check per image at a time.
    fn spawn_image_check(
        self: &Arc<Self>,
        key: String,
        supervisor: Arc<Supervisor>,
        image: RunningImage,
    ) {
        // A package manager's check downloads its repositories' metadata,
        // tens of megabytes for dnf, and works the container's CPU: asked
        // again once the connection is not metered and the user is not
        // presenting, since the record still says it is due.
        if Hold::now().is_some() {
            return;
        }
        if !self.image_checks.lock().unwrap().insert(key.clone()) {
            return;
        }
        let registry = self.clone();
        tokio::spawn(async move {
            let substrate = supervisor.substrate();
            let container = supervisor.container_name();
            let built_here = image.name.contains("taste-img-");
            let name = image.name.clone();
            let tag_id = image.tag_id.clone();
            let found = tokio::task::spawn_blocking(move || -> Option<String> {
                if !built_here {
                    let pulled = substrate
                        .std_command(&[])
                        .args(["pull", "-q", &name])
                        .stdin(std::process::Stdio::null())
                        .output()
                        .ok()
                        .filter(|out| out.status.success())?;
                    let pulled = String::from_utf8_lossy(&pulled.stdout).trim().to_string();
                    return Some(
                        if !pulled.is_empty()
                            && !tag_id.contains(&pulled)
                            && !pulled.contains(&tag_id)
                        {
                            "updates".to_string()
                        } else {
                            "none".to_string()
                        },
                    );
                }
                let out = substrate
                    .std_command(&[])
                    .args([
                        "exec",
                        "--user",
                        "0",
                        &container,
                        "sh",
                        "-c",
                        crate::migration::PACKAGE_CHECK_SCRIPT,
                    ])
                    .stdin(std::process::Stdio::null())
                    .output()
                    .ok()?;
                Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
            })
            .await
            .ok()
            .flatten();
            let now = now_secs();
            match found.as_deref() {
                Some("none") => registry.update_image_record(&key, |r| r.checked_at = Some(now)),
                Some("updates") => registry.update_image_record(&key, |r| {
                    r.stale = Some(if built_here {
                        "package updates are available".to_string()
                    } else {
                        "its registry image has a newer build".to_string()
                    })
                }),
                Some(_) => registry.update_image_record(&key, |r| {
                    r.stale = Some(
                        "its package manager could not be asked, so it is rebuilt to be sure"
                            .to_string(),
                    )
                }),
                // The container went away mid-check: asked again next tick.
                None => {}
            }
            registry.image_checks.lock().unwrap().remove(&key);
        });
    }

    /// An environment's package refresh: a restart on its image as it
    /// stands when another environment on it rebuilt it from nothing
    /// within the day and nothing has been found since, and otherwise a
    /// rebuild from nothing, recorded for the image so the others reuse it.
    async fn refresh_image(&self, supervisor: &Arc<Supervisor>) -> Result<()> {
        let domain = supervisor
            .checkout()
            .vm()
            .map(str::to_string)
            .unwrap_or_default();
        let key = running_image(supervisor)
            .await
            .map(|image| format!("{domain}|{}", image.name));
        let now = now_secs();
        let reuse = key
            .as_deref()
            .map(|k| self.image_record(k))
            .is_some_and(|r| {
                r.stale.is_none()
                    && r.fresh_at.is_some_and(|at| {
                        now.saturating_sub(at) < crate::migration::PACKAGES_CHECK_EVERY.as_secs()
                    })
            });
        if reuse {
            return supervisor.restart_on_current_image().await;
        }
        supervisor.refresh_packages().await?;
        if let Some(key) = key {
            self.update_image_record(&key, |r| {
                r.fresh_at = Some(now);
                r.checked_at = Some(now);
                r.stale = None;
            });
        }
        Ok(())
    }

    /// The current release's golden base, prepared in the background when a
    /// VM here was made before it and it is not here yet: what lets those
    /// VMs be found outdated and their environments moved
    /// ([`Self::detect_migrations`], `Pool::outdated`), rather than waiting
    /// for the next VM someone happens to make. Not on a metered connection
    /// or while the user presents, as the moves are not; only with room for
    /// the builder beside what the running VMs commit; and once a launch,
    /// so a host that cannot prepare one tries again at its next launch
    /// rather than every minute.
    async fn prepare_golden(self: &Arc<Self>, image: &crate::guest::GuestImage, vms: &[Vm]) {
        if image.golden_is_present() || Hold::now().is_some() {
            return;
        }
        let made_before = vms.iter().any(|vm| {
            !vm.is_cloud()
                && crate::golden::revision_of(&vm.disk_path()) != Some(crate::golden::REVISION)
        });
        if !made_before {
            return;
        }
        let pool = self.pool();
        let Ok(room) = pool.memory_room().await else {
            return;
        };
        if !crate::sizing::room_for(
            room.committed_mib,
            crate::golden::BUILDER_MEMORY_MIB,
            room.host_mib,
        ) || self.preparing_golden.swap(true, Ordering::SeqCst)
        {
            return;
        }
        let session = pool.session().clone();
        let sandboxed = self.substrate().target().sandboxed();
        let image = image.clone();
        let report = self.fetch_ahead_reporter(None);
        tokio::spawn(async move {
            let prepared = async {
                let source = image.ensure_base(sandboxed, report.clone()).await?;
                if source == image.golden_path() {
                    return Ok(source);
                }
                crate::golden::ensure(&session, &image, &source, report).await
            }
            .await;
            match prepared {
                Ok(_) => taste_core::app_log::push(
                    "info",
                    "environments",
                    &format!(
                        "prepared {}'s golden base; environments in VMs made before it move to \
                         one on it",
                        image.release
                    ),
                ),
                Err(e) => taste_core::app_log::push(
                    "warn",
                    "environments",
                    &format!(
                        "{}'s golden base could not be prepared ({e:#}); VMs made before it stay \
                         as they are",
                        image.release
                    ),
                ),
            }
        });
    }

    /// The new release's base image, fetched in the background once a move
    /// needs it, so the move itself does not wait a gigabyte.
    fn prefetch_guest_image(self: &Arc<Self>) {
        // Fetched ahead by choice, so not on a metered connection or while
        // the user presents; the moves it is for are held there too
        // (`tick_migrations`).
        if Hold::now().is_some() {
            return;
        }
        let moving = self
            .migrations
            .lock()
            .unwrap()
            .values()
            .any(|m| m.kind == crate::migration::Kind::Guest);
        if !moving {
            return;
        }
        let Ok(image) = crate::guest::image() else {
            return;
        };
        if image.base_is_present() || self.prefetching_guest.swap(true, Ordering::SeqCst) {
            return;
        }
        let sandboxed = self.substrate().target().sandboxed();
        let weak = Arc::downgrade(self);
        let report = self.fetch_ahead_reporter(None);
        tokio::spawn(async move {
            let outcome = image.ensure_base(sandboxed, report).await;
            if let Err(e) = outcome {
                tracing::warn!(
                    "fetching guest release {} ahead of the moves: {e:#}",
                    image.release
                );
            }
            if let Some(registry) = weak.upgrade() {
                registry.prefetching_guest.store(false, Ordering::SeqCst);
            }
        });
    }

    /// `env`'s pending move dropped, in memory and on disk, for an
    /// environment that is gone. Its directory goes too when the record
    /// was all that was left in it: the tick's write had made the
    /// directory again after the destroy removed it.
    fn forget_migration(&self, env: &EnvironmentId) {
        self.migrations.lock().unwrap().remove(env);
        let dir = self.env_dir(env);
        crate::migration::Migration::clear(&dir);
        let _ = std::fs::remove_dir(&dir);
    }

    /// What the clock says is due for each pending move: its agent told,
    /// the coordinator told, or the move forced.
    fn tick_migrations(self: &Arc<Self>) {
        self.tick_migrations_with(Hold::now());
    }

    /// [`Self::tick_migrations`], told whether moves are held, and why.
    fn tick_migrations_with(self: &Arc<Self>, hold: Option<Hold>) {
        use crate::migration::Due;
        let now = now_secs();
        let pending: Vec<(EnvironmentId, crate::migration::Migration)> = self
            .migrations
            .lock()
            .unwrap()
            .iter()
            .map(|(id, m)| (id.clone(), m.clone()))
            .collect();
        for (id, mut migration) in pending {
            // A move outlives nothing it was for: one whose environment
            // was destroyed is forgotten, not tried every quarter hour.
            if self.get(&id).is_none() {
                self.forget_migration(&id);
                continue;
            }
            // One under way says nothing more until it ends: its agent
            // asked, or was made to, and is told how it went.
            if self.relocations_in_flight.lock().unwrap().contains(&id) {
                continue;
            }
            // Nothing is nudged or forced while it could only fail for the
            // network: while the desktop says the connection does not reach
            // the internet, or after a try that could not reach it, until
            // the network answers again (David, 2026-12-17: "If we're not
            // online, maybe we shouldn't even attempt? Or handle failure by
            // retrying once online?"). Each is due as soon as it does.
            if taste_core::network::reach() != taste_core::network::Reach::Full
                || self
                    .moves_awaiting_network
                    .lock()
                    .unwrap()
                    .contains_key(&id)
            {
                continue;
            }
            // On a metered connection, or while the user presents, nothing
            // is nudged, told, or forced: each ends in a rebuild that
            // downloads a base image or a new VM's worth, and swaps an
            // environment out from under whoever is using it, by the IDE's
            // choice. The agent can still ask (`request_migration`), which
            // is its choice. The person sees that a nudge was held, once
            // per held stretch, in that environment's chat and not the
            // agent's context. When the stretch ends the agent is nudged
            // first, and a move held past its two hours waits
            // `AFTER_METERED` beyond that nudge.
            if let Some(hold) = hold {
                if migration.due(now).is_empty() {
                    continue;
                }
                if migration.hold_for_metering() {
                    let _ = migration.write(&self.env_dir(&id));
                    if let Some(slot) = self.migrations.lock().unwrap().get_mut(&id) {
                        *slot = migration.clone();
                    }
                    self.events.publish(Event::ChatNotice {
                        env: id.clone(),
                        key: Some("metered-migration".to_string()),
                        text: format!(
                            "The agent would have been asked to {}; not {}. It is asked {}.",
                            migration.what(),
                            hold.while_words(),
                            hold.after_words()
                        ),
                    });
                }
                continue;
            }
            let resumed = migration.resume_after_metering(now);
            let due = migration.due(now);
            if due.is_empty() {
                if resumed {
                    let _ = migration.write(&self.env_dir(&id));
                    if let Some(slot) = self.migrations.lock().unwrap().get_mut(&id) {
                        *slot = migration;
                    }
                }
                continue;
            }
            for due in due {
                match due {
                    Due::Nudge => {
                        self.events.publish(Event::MigrationNotice {
                            env: id.clone(),
                            audience: taste_core::MigrationAudience::Agent,
                            text: migration.nudge_text(id.as_str(), now),
                        });
                        migration.last_nudge = Some(now);
                    }
                    Due::TellCoordinator => {
                        self.events.publish(Event::MigrationNotice {
                            env: id.clone(),
                            audience: taste_core::MigrationAudience::Coordinator,
                            text: migration.coordinator_text(id.as_str(), now),
                        });
                        migration.coordinator_told = true;
                    }
                    Due::Force => self.spawn_relocate(
                        id.clone(),
                        if now >= migration.forced_at() {
                            "forced two hours after it became pending".to_string()
                        } else {
                            "tried again after it failed".to_string()
                        },
                    ),
                }
            }
            let _ = migration.write(&self.env_dir(&id));
            if let Some(slot) = self.migrations.lock().unwrap().get_mut(&id) {
                *slot = migration;
            }
        }
    }

    /// A move's clearing of the old checkout, cut off by a close or a crash
    /// between placing the new checkout and dealing with the old one
    /// (`finish_move`), finished at the next launch: the old copy looked at
    /// as a move looks at it, removed — with its VM, when nothing else is
    /// in it — only when it holds nothing the peer lacks, and kept, and
    /// said, when it does (2026-10-22's audit: such a VM was never
    /// removed). A VM that cannot be brought up keeps its record for
    /// another launch; a cloud host is left to its own lifecycle.
    async fn resume_retirements(self: &Arc<Self>) {
        for supervisor in self.list() {
            let id = supervisor.id().clone();
            let dir = self.env_dir(&id);
            let Some(old) = Placement::read_named(&dir, Placement::RETIRING) else {
                continue;
            };
            let clear = || Placement::clear_named(&dir, Placement::RETIRING);
            // Never moved off it after all: there is nothing to clear.
            if supervisor.checkout().vm() == Some(old.vm.as_str()) {
                clear();
                continue;
            }
            let pool = self.pool();
            let Ok(vms) = pool.all_vms().await else {
                continue;
            };
            let Some(vm) = vms.into_iter().find(|vm| vm.domain == old.vm) else {
                clear();
                continue;
            };
            if vm.is_cloud() || pool.bring_back(&old.vm).await.is_err() {
                continue;
            }
            let unique = crate::disposable::unique_to(&vm, id.as_str(), supervisor.peer())
                .await
                .unwrap_or_else(|e| vec![format!("it could not be looked at: {e:#}")]);
            if !unique.is_empty() {
                taste_core::app_log::push(
                    "warn",
                    "environments",
                    &format!(
                        "{id}: its old checkout in VM {} is kept, holding what this machine \
                         lacks — {}",
                        old.vm,
                        unique.join("; ")
                    ),
                );
                clear();
                continue;
            }
            let still_used = self
                .list()
                .iter()
                .any(|s| s.checkout().vm() == Some(old.vm.as_str()));
            if still_used {
                let keeper = self.keepers.lock().unwrap().get(&old.vm).cloned();
                let Some(keeper) = keeper else { continue };
                let (files, path) = (Files::Remote(keeper), old.path.clone());
                let removed = tokio::task::spawn_blocking(move || files.remove(&path, true)).await;
                if matches!(removed, Ok(Ok(()))) {
                    clear();
                }
            } else {
                match pool.destroy(&vm).await {
                    Ok(()) => {
                        self.keepers.lock().unwrap().remove(&old.vm);
                        self.substrates.lock().unwrap().remove(&old.vm);
                        taste_core::app_log::push(
                            "info",
                            "environments",
                            &format!(
                                "VM {} held only {id}'s old checkout, which a move left \
                                 behind; it was removed",
                                old.vm
                            ),
                        );
                        clear();
                    }
                    Err(e) => tracing::warn!("removing VM {}: {e:#}", old.vm),
                }
            }
        }
    }

    /// The agent environments a close brings their work home from: every
    /// one that is up, its container running, so its checkout answers
    /// (David, 2026-12-02: "at IDE exit, … all work the user has seen up to
    /// that point is synced back, especially committed work"). Personal is
    /// not among them: the close's own snapshot and folder sync are its.
    pub fn up_for_close(&self) -> Vec<EnvironmentId> {
        self.list()
            .into_iter()
            .filter(|s| {
                !s.id().is_primary() && matches!(s.state(), SupervisorState::Running { .. })
            })
            .map(|s| s.id().clone())
            .collect()
    }

    /// The close's bringing home of `envs`' work, each at most `bound`, all
    /// at once — each its own checkout and its own peer, so nothing they do
    /// meets: its commits fetched into its peer here, its branches and
    /// `agents/<env>` with them (`crate::peer::PEER_REFSPECS`), and its
    /// uncommitted work snapshotted into the peer, as Personal's is
    /// (`Supervisor::snapshot_and_sync_blocking`). Nothing is stopped: the
    /// environment, its container, and its agent go on. Each environment
    /// with what it came to, in `envs`' order; one that did not answer in
    /// `bound` is said so, and what it holds stays in its checkout.
    pub async fn bring_home_for_close(
        self: &Arc<Self>,
        envs: Vec<EnvironmentId>,
        bound: std::time::Duration,
    ) -> Vec<(EnvironmentId, std::result::Result<(), String>)> {
        let jobs = envs
            .into_iter()
            .map(|id| {
                let supervisor = self.get(&id);
                let job = move || match supervisor {
                    Some(supervisor) => supervisor.snapshot_and_sync_blocking(),
                    None => anyhow::bail!("it is gone"),
                };
                (id, job)
            })
            .collect();
        bounded_each(jobs, bound).await
    }

    /// The environments being moved to another VM right now.
    pub fn moving(&self) -> Vec<EnvironmentId> {
        self.relocations_in_flight
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect()
    }

    /// The app log's report of a fetch made while the environments run,
    /// and the backlog header's ([`Event::GuestImageAhead`]), throttled as
    /// the launch's fetch is. Until 2026-10-29 such a fetch went to the
    /// log alone, and a move waiting on one showed nothing anywhere: the
    /// agent said its container would stop, and for minutes nothing did
    /// (David: "I don't see any rebuild happening").
    /// `env` is the environment whose move waits on it, none for a fetch
    /// ahead of the moves.
    fn fetch_ahead_reporter(
        &self,
        env: Option<EnvironmentId>,
    ) -> Arc<dyn Fn(taste_core::GuestImageFetch) + Send + Sync> {
        let events = self.events.clone();
        let last = Mutex::new(None);
        Arc::new(move |fetch: taste_core::GuestImageFetch| {
            crate::substrate::report_download(fetch.clone());
            if fetch_is_news(&last, &fetch) {
                events.publish(Event::GuestImageAhead {
                    env: env.clone(),
                    fetch,
                });
            }
        })
    }

    /// What a move does before anything stops, when that is a download:
    /// said in the answer that starts it, so the agent does not tell the
    /// user the container is stopping while it runs on for minutes.
    fn fetched_first(migration: &crate::migration::Migration) -> Option<String> {
        if migration.kind != crate::migration::Kind::Guest {
            return None;
        }
        let image = crate::guest::image().ok()?;
        (!image.base_is_present()).then(|| {
            format!(
                "Guest image {} downloads first (about 1 GiB; the backlog's header shows \
                 it), and the container keeps running until it is in.",
                image.release
            )
        })
    }

    /// The environment's agent asks for its move. Recorded, and the
    /// coordinator asked to approve it — except for the primary, whose
    /// agent IS the coordinator, so asking is approving and it moves now.
    pub fn request_migration(self: &Arc<Self>, env: &EnvironmentId) -> Result<String> {
        let mut migration = self.migration_of(env).with_context(|| {
            format!(
                "{env} has nothing to reinstantiate: its VM runs the current guest release and \
                 its image's packages are less than a day old"
            )
        })?;
        // Asked, whoever approves it: the nudges stop.
        let now = now_secs();
        migration.requested_at.get_or_insert(now);
        migration.write(&self.env_dir(env))?;
        self.migrations
            .lock()
            .unwrap()
            .insert(env.clone(), migration.clone());
        if env.is_primary() {
            self.spawn_relocate(env.clone(), "the coordinator asked for it".to_string());
            return Ok(match Self::fetched_first(&migration) {
                Some(first) => format!(
                    "Reinstantiating now. {first} Then your container stops and this \
                     conversation resumes a few minutes later."
                ),
                None => "Reinstantiating now. Your container stops and this conversation \
                         resumes in a few minutes."
                    .to_string(),
            });
        }
        let left = migration.forced_at().saturating_sub(now) / 60;
        self.events.publish(Event::MigrationNotice {
            env: env.clone(),
            audience: taste_core::MigrationAudience::Coordinator,
            text: migration.request_text(env.as_str(), now),
        });
        Ok(format!(
            "Asked. The coordinator approves it; until then keep working or wait. It happens \
             by itself in {left} minutes if it is not approved."
        ))
    }

    /// The coordinator approves `env`'s move: it starts now.
    pub fn approve_migration(self: &Arc<Self>, env: &EnvironmentId) -> Result<String> {
        let migration = self.migration_of(env).with_context(|| {
            format!("{env} has nothing to reinstantiate: it is on the current versions")
        })?;
        self.spawn_relocate(env.clone(), "the coordinator approved it".to_string());
        let first = Self::fetched_first(&migration)
            .map(|first| format!(" {first} Then"))
            .unwrap_or_default();
        Ok(format!(
            "Reinstantiating {env} now: {}.{first} Its container stops for a few minutes; its \
             agent resumes and is told when it is done.",
            migration.row_words()
        ))
    }

    /// Try `env`'s move again as soon as the network answers, which a
    /// lookup of the host its build could not reach — named in `line` —
    /// from its running container says (`Supervisor::network_answers`),
    /// asked every half minute. The clock leaves the move alone meanwhile
    /// ([`Self::tick_migrations_with`]); after an hour, or with the
    /// environment gone, it takes the move back, at its quarter hour.
    fn await_network_for_move(self: &Arc<Self>, env: &EnvironmentId, line: String) {
        const EVERY: std::time::Duration = std::time::Duration::from_secs(30);
        const FOR: std::time::Duration = std::time::Duration::from_secs(60 * 60);
        if self
            .moves_awaiting_network
            .lock()
            .unwrap()
            .insert(env.clone(), line.clone())
            .is_some()
        {
            return;
        }
        let weak = Arc::downgrade(self);
        let env = env.clone();
        tokio::spawn(async move {
            let started = std::time::Instant::now();
            loop {
                tokio::time::sleep(EVERY).await;
                let Some(registry) = weak.upgrade() else {
                    return;
                };
                let supervisor = registry.get(&env);
                let waited_out = started.elapsed() >= FOR;
                let back = match &supervisor {
                    Some(supervisor) if !waited_out => supervisor.network_answers(&line).await,
                    _ => false,
                };
                if !back && supervisor.is_some() && !waited_out {
                    continue;
                }
                registry.moves_awaiting_network.lock().unwrap().remove(&env);
                if !back {
                    return;
                }
                // Due at the clock's next tick, as a move another's
                // finishing let go is (`relocate`).
                let retried = registry
                    .migrations
                    .lock()
                    .unwrap()
                    .get_mut(&env)
                    .and_then(|m| {
                        let failed = m.failed_at.take()?;
                        m.approved_at = m.approved_at.or(Some(failed));
                        Some(m.clone())
                    });
                if let Some(m) = retried {
                    let _ = m.write(&registry.env_dir(&env));
                    taste_core::app_log::push(
                        "info",
                        "environments",
                        &format!(
                            "the network answers again; reinstantiating environment {env} ({}) \
                             is tried again",
                            m.row_words()
                        ),
                    );
                }
                return;
            }
        });
    }

    fn spawn_relocate(self: &Arc<Self>, env: EnvironmentId, why: String) {
        if !self
            .relocations_in_flight
            .lock()
            .unwrap()
            .insert(env.clone())
        {
            return;
        }
        // Started: from here a failure is retried, not waited out to the
        // force (`Migration::due`).
        let started = {
            let mut migrations = self.migrations.lock().unwrap();
            migrations.get_mut(&env).and_then(|m| {
                m.approved_at.is_none().then(|| {
                    m.approved_at = Some(now_secs());
                    m.clone()
                })
            })
        };
        if let Some(m) = started {
            let _ = m.write(&self.env_dir(&env));
        }
        let registry = self.clone();
        tokio::spawn(async move {
            registry.relocate(&env, &why).await;
            registry.relocations_in_flight.lock().unwrap().remove(&env);
        });
    }

    /// Move `env` to a VM on the current release, and say how it went: to
    /// its agent and the user when it is done, and to the coordinator and
    /// the user when it failed — the move then tried again later — unless
    /// it failed for the network, which is only logged and tried again
    /// once the network answers.
    async fn relocate(self: &Arc<Self>, env: &EnvironmentId, why: &str) {
        let _one_at_a_time = self.relocating.lock().await;
        let Some(migration) = self.migration_of(env) else {
            return;
        };
        // Destroyed while the move waited its turn: nothing to move, and
        // nobody to tell. It once failed as "no environment", was tried
        // again every fifteen minutes, and woke the coordinator each time
        // (2026-11-19).
        if self.get(env).is_none() {
            self.forget_migration(env);
            return;
        }
        let outcome = match migration.kind {
            crate::migration::Kind::Guest => self.relocate_inner(env, self.host_of(env)).await,
            crate::migration::Kind::Packages => match self.get(env) {
                Some(supervisor) => self
                    .refresh_image(&supervisor)
                    .await
                    .map(|()| migration.from_vm.clone()),
                None => Err(anyhow::anyhow!("no environment {env}")),
            },
        };
        match outcome {
            Ok(domain) => {
                self.migrations.lock().unwrap().remove(env);
                crate::migration::Migration::clear(&self.env_dir(env));
                // A move frees what it left: the moves that failed for want
                // of room are tried again at the next tick, not a quarter of
                // an hour on.
                let retried: Vec<(EnvironmentId, crate::migration::Migration)> = self
                    .migrations
                    .lock()
                    .unwrap()
                    .iter_mut()
                    .filter(|(_, m)| m.failed_at.is_some())
                    .map(|(id, m)| {
                        let failed = m.failed_at.take();
                        m.approved_at = m.approved_at.or(failed);
                        (id.clone(), m.clone())
                    })
                    .collect();
                for (id, m) in retried {
                    let _ = m.write(&self.env_dir(&id));
                }
                let (note, toast, told) = match migration.kind {
                    crate::migration::Kind::Guest => (
                        format!(
                            "environment {env} moved from VM {} ({}) to VM {domain} on {} — {why}",
                            migration.from_vm, migration.from_release, migration.to_release
                        ),
                        format!("{env} moved to a VM on {}", migration.to_release),
                        format!(
                            "The move is done: environment {env} is in VM {domain} on Fedora \
                             CoreOS {}, with its checkout and uncommitted work as they were. \
                             Continue where you left off.",
                            migration.to_release
                        ),
                    ),
                    crate::migration::Kind::Packages => (
                        format!("environment {env}'s image was rebuilt from nothing — {why}"),
                        format!("{env} was rebuilt with updated packages"),
                        format!(
                            "The refresh is done: environment {env}'s image was rebuilt without \
                             the cache and its container restarted on it; the checkout and \
                             uncommitted work are as they were. Continue where you left off."
                        ),
                    ),
                };
                taste_core::app_log::push("info", "environments", &note);
                self.events.publish(Event::Toast(toast));
                self.events.publish(Event::MigrationNotice {
                    env: env.clone(),
                    audience: taste_core::MigrationAudience::Moved,
                    text: told,
                });
            }
            Err(e) => {
                let mut failed = migration.clone();
                failed.failed_at = Some(now_secs());
                let _ = failed.write(&self.env_dir(env));
                if let Some(slot) = self.migrations.lock().unwrap().get_mut(env) {
                    slot.failed_at = failed.failed_at;
                }
                let note = format!(
                    "reinstantiating environment {env} ({}) failed: {e:#}",
                    migration.row_words()
                );
                // A build that could not reach the network is the IDE's to
                // try again — its own waits, the network watch, and this
                // reinstantiation's retry — and nothing in the project is
                // wrong, so neither the user nor the coordinator is asked to
                // look into it: a mirror's outage once had the coordinator
                // spend a turn proving the Containerfile innocent (David,
                // 2026-12-15: "This should be handled at a higher level,
                // right?"). The log keeps it, and the row says it.
                let offline = self.get(env).and_then(|s| s.waiting_for_network());
                if let Some(line) = offline {
                    taste_core::app_log::push(
                        "info",
                        "environments",
                        &format!(
                            "reinstantiating environment {env} ({}) is waiting for the \
                             network, and is tried again once it answers: {line}",
                            migration.row_words()
                        ),
                    );
                    if migration.kind == crate::migration::Kind::Guest {
                        self.events.publish(Event::MoveFailed {
                            env: env.clone(),
                            reason: format!("the build could not reach the network — {line}"),
                            retry_minutes: 0,
                        });
                    }
                    self.await_network_for_move(env, line);
                    return;
                }
                taste_core::app_log::push("warn", "environments", &note);
                self.events.publish(Event::Toast(match migration.kind {
                    crate::migration::Kind::Guest => format!(
                        "{env} could not be reinstantiated ({}); it runs on where it was, and \
                         its Environment tab says why",
                        migration.row_words()
                    ),
                    crate::migration::Kind::Packages => format!(
                        "{env} could not be reinstantiated ({}); the app log says why",
                        migration.row_words()
                    ),
                }));
                if migration.kind == crate::migration::Kind::Guest {
                    self.events.publish(Event::MoveFailed {
                        env: env.clone(),
                        reason: format!("{e:#}"),
                        retry_minutes: crate::migration::RETRY_AFTER.as_secs() / 60,
                    });
                }
                self.events.publish(Event::MigrationNotice {
                    env: env.clone(),
                    audience: taste_core::MigrationAudience::Coordinator,
                    text: format!(
                        "Reinstantiating environment {env} ({}) failed: {e:#}. It is tried again \
                         in {} minutes.",
                        migration.row_words(),
                        crate::migration::RETRY_AFTER.as_secs() / 60
                    ),
                });
            }
        }
    }

    /// Whether this workspace can put environments in the cloud, and the
    /// sentence that says how to set it up when it cannot.
    pub fn cloud_available(&self) -> Result<String> {
        self.pool().cloud().available()
    }

    /// Where `env` runs now: in a cloud host, or on this machine.
    pub fn host_of(&self, env: &EnvironmentId) -> environment::Host {
        match self
            .get(env)
            .and_then(|s| s.checkout().vm().map(str::to_string))
        {
            Some(vm) if self.pool().is_cloud_host(&vm) => environment::Host::Cloud,
            _ => environment::Host::Local,
        }
    }

    /// Bring up the VM `env`'s checkout is in, when it is not — a cloud
    /// host stopped while nothing ran in it, or a local VM stopped from the
    /// Resources view — and give it its substrate and files service:
    /// what a start does first (`Supervisor::set_waker`). Blocking, from
    /// the runtime's blocking pool.
    pub fn wake_vm_of(&self, env: &EnvironmentId) -> Result<()> {
        let Some(domain) = self
            .get(env)
            .and_then(|s| s.checkout().vm().map(str::to_string))
        else {
            return Ok(());
        };
        let handle =
            tokio::runtime::Handle::try_current().context("bringing a VM up needs the runtime")?;
        // A substrate the registry has is not a VM that runs: the
        // Resources row's Stop puts the stopped VM's back, and a guest's
        // own idle power-off leaves its substrate as it was, and an
        // environment started in either went on into a VM that was down.
        // A VM on this machine is asked; a cloud host's state is GCP's, and
        // what the registry last had of it stands.
        if let Some(substrate) = self.substrate_of_vm(&domain) {
            let running = match substrate.vm_details() {
                Some(vm) if !vm.is_cloud() => handle
                    .block_on(self.pool().state(vm))
                    .is_ok_and(|state| state == crate::provision::VmState::Running),
                _ => substrate.vm_facts().is_none_or(|facts| facts.running),
            };
            if running {
                return Ok(());
            }
        }
        self.note_vm(&domain, format!("{env}: starting the VM it is in"));
        let (vm, facts) = handle
            .block_on(self.pool().ensure_vm(&domain))
            .map_err(|e| anyhow::anyhow!("{e:?}"))
            .with_context(|| format!("bringing up VM {domain}"))?;
        self.register_vm(&vm, facts);
        let keeper = self.keeper_for(&vm)?;
        for supervisor in self.list() {
            if supervisor.checkout().vm() == Some(domain.as_str()) {
                supervisor.set_keeper(keeper.clone());
            }
        }
        self.cloud_idle.lock().unwrap().remove(&domain);
        Ok(())
    }

    /// Move `env` to `host` — this machine's pool, or the project's cloud —
    /// keeping its checkout, its uncommitted work, and its agent's
    /// conversation, and leave it running there: what the play buttons do
    /// to an environment that is on the other kind of VM (David,
    /// 2026-10-03: "If I 'cloud play' a non-cloud environment, migrate it.
    /// If I 'regular/local play' a cloud environment, migrate it"). An
    /// environment already on `host` is only started.
    pub async fn move_to(
        self: &Arc<Self>,
        env: &EnvironmentId,
        host: environment::Host,
    ) -> Result<String> {
        if env.is_primary() {
            bail!(
                "the primary environment is the folder you opened, mirrored both ways; it stays \
                 on this machine"
            );
        }
        let supervisor = self
            .get(env)
            .with_context(|| format!("no environment {env}"))?;
        if host == environment::Host::Cloud {
            self.pool().cloud().available()?;
        }
        if self.host_of(env) == host {
            // Started where it is — and left as it is when it runs already:
            // a Start is not a Rebuild.
            supervisor.start().await?;
            return Ok(format!("{env} started on {}", host.as_str()));
        }
        // The move reads the old VM — the snapshot, the home volume — so it
        // is brought up first.
        {
            let (registry, id) = (self.clone(), env.clone());
            tokio::task::spawn_blocking(move || registry.wake_vm_of(&id))
                .await
                .context("bringing its VM up did not finish")??;
        }
        if !self
            .relocations_in_flight
            .lock()
            .unwrap()
            .insert(env.clone())
        {
            bail!("{env} is already moving");
        }
        let moved = {
            let _one_at_a_time = self.relocating.lock().await;
            self.relocate_inner(env, host).await
        };
        self.relocations_in_flight.lock().unwrap().remove(env);
        let target = moved?;
        // Started where it now is, whether or not it was running: a play
        // button was pressed.
        if !supervisor.state().holds_a_container() {
            supervisor.start().await?;
        }
        let place = match host {
            environment::Host::Cloud => format!("cloud host {target}"),
            environment::Host::Local => format!("VM {target} on this machine"),
        };
        let note = format!("{env} moved to {place}");
        taste_core::app_log::push("info", "environments", &note);
        self.events.publish(Event::Toast(note.clone()));
        self.events.publish(Event::MigrationNotice {
            env: env.clone(),
            audience: taste_core::MigrationAudience::Moved,
            text: format!(
                "Your environment moved to {place}. The checkout, uncommitted work, and this \
                 conversation came with it. Continue where you left off."
            ),
        });
        Ok(note)
    }

    /// Watch the host's room for each of this workspace's running VMs,
    /// clearing marked VMs when it is short and saying so when that is not
    /// enough (`VmSession::watch_disk`).
    pub async fn watch_disks(self: &Arc<Self>) {
        let pool = self.pool();
        for domain in self.vm_domains() {
            let Some(vm) = self
                .substrate_of_vm(&domain)
                .and_then(|s| s.vm_details().cloned())
            else {
                continue;
            };
            if vm.is_cloud()
                || pool.session().state(&vm).await.ok() != Some(crate::provision::VmState::Running)
            {
                continue;
            }
            if let Err(e) = pool.session().watch_disk(&vm).await {
                tracing::debug!("{domain}: the host's room was not checked: {e:#}");
            }
        }
    }

    /// Let go of any container in this workspace's running local VMs that
    /// its guest kernel has stopped giving CPU to (`crate::stall`), and say
    /// so in the app log. A cloud host does not sleep with this one, so it
    /// is not asked.
    pub async fn unstick_containers(self: &Arc<Self>) {
        let pool = self.pool();
        for domain in self.vm_domains() {
            let Some(vm) = self
                .substrate_of_vm(&domain)
                .and_then(|s| s.vm_details().cloned())
            else {
                continue;
            };
            if vm.is_cloud()
                || pool.session().state(&vm).await.ok() != Some(crate::provision::VmState::Running)
            {
                continue;
            }
            let keys = crate::keys::Keys::for_workspace(&self.workspace_root);
            let checked =
                tokio::task::spawn_blocking(move || crate::stall::unstick(&keys, &vm)).await;
            match checked {
                Ok(Ok(scopes)) => {
                    for scope in scopes {
                        taste_core::app_log::push(
                            "warn",
                            "environments",
                            &format!(
                                "{scope} in VM {domain} had been given no CPU for its whole \
                                 quota, period after period, as a guest's kernel can leave a \
                                 container after the host sleeps; its CPU limit was written \
                                 back as it was, which restarts it"
                            ),
                        );
                    }
                }
                Ok(Err(e)) => tracing::debug!("{domain}: {e:#}"),
                Err(e) => tracing::debug!("{domain}: the stall check did not finish: {e}"),
            }
        }
    }

    /// How long a cloud host may hold no running container before the IDE
    /// stops it: it bills while it runs, and starting it again is a minute.
    pub const CLOUD_IDLE_STOP: std::time::Duration = std::time::Duration::from_secs(10 * 60);

    /// Stop every cloud host that has held no running container for
    /// [`Self::CLOUD_IDLE_STOP`]: its files service dropped, its
    /// environments pointed at no substrate (so a start wakes it), the
    /// instance stopped. Its disk keeps everything.
    pub async fn stop_idle_cloud_hosts(self: &Arc<Self>) {
        let pool = self.pool();
        let now = std::time::Instant::now();
        for domain in self.vm_domains() {
            if !pool.is_cloud_host(&domain) {
                continue;
            }
            let busy = self.list().iter().any(|s| {
                s.checkout().vm() == Some(domain.as_str())
                    && (s.state().holds_a_container()
                        || matches!(s.state(), SupervisorState::Preparing { .. }))
            }) || self
                .relocations_in_flight
                .lock()
                .unwrap()
                .iter()
                .any(|env| {
                    self.get(env)
                        .is_some_and(|s| s.checkout().vm() == Some(domain.as_str()))
                });
            let idle_since = {
                let mut idle = self.cloud_idle.lock().unwrap();
                if busy {
                    idle.remove(&domain);
                    continue;
                }
                *idle.entry(domain.clone()).or_insert(now)
            };
            if now.duration_since(idle_since) < Self::CLOUD_IDLE_STOP {
                continue;
            }
            let Some(vm) = self
                .substrate_of_vm(&domain)
                .and_then(|s| s.vm_details().cloned())
            else {
                continue;
            };
            self.keepers.lock().unwrap().remove(&domain);
            self.substrates.lock().unwrap().remove(&domain);
            for supervisor in self.list() {
                if supervisor.checkout().vm() == Some(domain.as_str()) {
                    supervisor.set_substrate(self.substrate_for(&supervisor.checkout()));
                }
            }
            self.cloud_idle.lock().unwrap().remove(&domain);
            match pool.stop(&vm).await {
                Ok(()) => {
                    let note = format!(
                        "cloud host {domain} ran nothing for {} minutes and was stopped; it \
                         starts again with the next environment started in it",
                        Self::CLOUD_IDLE_STOP.as_secs() / 60
                    );
                    self.note_vm(&domain, note.clone());
                    taste_core::app_log::push("info", "environments", &note);
                }
                Err(e) => tracing::warn!("stopping idle cloud host {domain}: {e:#}"),
            }
        }
    }

    /// The move itself: snapshot and stop, the agent's home volume carried
    /// out, a VM on the current release chosen or made, the volume and the
    /// checkout put there, the old copy removed — and the old VM with it
    /// once nothing of this workspace is left in it — then the container
    /// started again if it was running.
    async fn relocate_inner(
        self: &Arc<Self>,
        env: &EnvironmentId,
        host: environment::Host,
    ) -> Result<String> {
        let supervisor = self
            .get(env)
            .with_context(|| format!("no environment {env}"))?;
        let Checkout::Remote {
            vm: old_domain,
            path: old_path,
        } = supervisor.checkout()
        else {
            bail!("{env}'s checkout is not in a VM");
        };
        let was_running = matches!(supervisor.state(), SupervisorState::Running { .. });
        let old_substrate = self
            .substrate_of_vm(&old_domain)
            .with_context(|| format!("VM {old_domain} is not brought up"))?;
        let moving = match (self.host_of(env), host) {
            (environment::Host::Local, environment::Host::Cloud) => "moving to a host in the cloud",
            (environment::Host::Cloud, environment::Host::Local) => {
                "moving to a VM on this machine"
            }
            _ => "moving to a VM on the current release",
        };
        self.note_vm(&old_domain, format!("{env}: {moving}"));
        // The release's image here before anything stops: fetched with the
        // environment still running, so a move waits on a gigabyte with
        // nobody's container down. One move stopped its container and then
        // waited out the whole fetch (2026-10-22: "I'm not sure this is
        // ever coming up").
        if host == environment::Host::Local {
            if let Ok(image) = crate::guest::image() {
                if !image.base_is_present() {
                    self.note_vm(
                        &old_domain,
                        format!(
                            "{env}: fetching guest image {} first; it keeps running meanwhile",
                            image.release
                        ),
                    );
                    let sandboxed = self.substrate().target().sandboxed();
                    image
                        .ensure_base(sandboxed, self.fetch_ahead_reporter(Some(env.clone())))
                        .await
                        .context("fetching the guest image the move needs")?;
                }
            }
        }
        // Said as its state from here to the start at the end, so the row,
        // the startup page, and the chat all show a move under way rather
        // than an environment at rest (`Supervisor::begin_move`).
        supervisor.begin_move(&format!("{moving}: stopping its container"));
        self.note_vm(&old_domain, format!("{env}: stopping its container"));

        // The container stops first, and is seen to be gone, so the
        // snapshot after it is the last word on the checkout: taken first,
        // anything written between it and the stop — a dev server's
        // flush, the agent's last edit in the stop's grace — was in no
        // copy but the old checkout, which the move then deletes
        // (2026-10-22's audit).
        let stopped = async {
            supervisor.stop_orderly().await?;
            if supervisor.container_exists().await? {
                bail!("its container is still there after the stop");
            }
            Ok(())
        }
        .await;
        if let Err(e) = stopped {
            self.note_vm(&old_domain, format!("{env}: stopping its container: {e:#}"));
            supervisor.end_move(was_running);
            if was_running {
                if let Err(again) = supervisor.reload().await {
                    tracing::warn!("{env} did not start again in VM {old_domain}: {again:#}");
                }
            }
            return Err(e.context("stopping its container before the move"));
        }

        // Nothing moves without a fresh snapshot: it is what carries the
        // uncommitted work.
        self.move_step(env, &supervisor, moving, "saving its uncommitted work");
        let for_snapshot = supervisor.clone();
        let snapshot =
            tokio::task::spawn_blocking(move || for_snapshot.snapshot_and_sync_blocking())
                .await
                .context("the snapshot did not finish")
                .and_then(|done| done.context("snapshotting before the move"));
        // The checkout's stashes, which no refspec carries: bundled out of
        // the old checkout while its VM is up, kept on this host, and
        // fetched into the peer so the old copy's look before it is deleted
        // finds them here (2026-10-22's audit: a move left every stash
        // behind). Put back as stashes once the checkout is placed. A
        // failure here keeps them where they are, in the old checkout,
        // which that look then keeps.
        let stashes = if snapshot.is_ok() {
            let (files, path, peer, env_dir) = (
                supervisor.files(),
                old_path.clone(),
                supervisor.peer().to_path_buf(),
                self.env_dir(env),
            );
            let (env_word, from) = (env.to_string(), old_domain.clone());
            tokio::task::spawn_blocking(move || {
                carry_stashes_out(&files, &path, &peer, &env_dir, &env_word, &from)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")))
            .unwrap_or_else(|e| {
                self.note_vm(
                    &old_domain,
                    format!("{env}: its stashes stay in the old checkout: {e:#}"),
                );
                None
            })
        } else {
            None
        };
        // Personal's branches as the folder last fetched them, where they
        // hold commits the folder's own branch does not: the checkout made
        // anew is seeded from the folder's branches, and the next fetch
        // from it moved `refs/taste/vm/*` off those commits for good
        // (2026-10-22's audit). Pinned, they stay named here.
        if snapshot.is_ok() && env.is_primary() {
            let folder = self.workspace_root.clone();
            let pin = format!("refs/taste/moved/{old_domain}/");
            let pinned = tokio::task::spawn_blocking(move || {
                taste_git::GitWorkspace::discover(&folder)
                    .context("the folder is not a git repository")?
                    .pin_uncontained("refs/taste/vm/", &pin)
            })
            .await
            .context("pinning Personal's branches did not finish")
            .and_then(|pinned| pinned);
            match pinned {
                Ok(0) => {}
                Ok(n) => self.note_vm(
                    &old_domain,
                    format!(
                        "{env}: {n} of Personal's branches held commits the folder's do not; \
                         kept as refs/taste/moved/{old_domain}/…"
                    ),
                ),
                Err(e) => {
                    supervisor.end_move(was_running);
                    if was_running {
                        if let Err(again) = supervisor.reload().await {
                            tracing::warn!(
                                "{env} did not start again in VM {old_domain}: {again:#}"
                            );
                        }
                    }
                    return Err(e.context("keeping Personal's branches before the move"));
                }
            }
        }
        if let Err(e) = snapshot {
            // Stopped, and nothing carried: it is started again where it is.
            supervisor.end_move(was_running);
            if was_running {
                if let Err(again) = supervisor.reload().await {
                    tracing::warn!("{env} did not start again in VM {old_domain}: {again:#}");
                }
            }
            return Err(e);
        }
        // Everything up to the checkout's placement leaves the environment
        // where it was: a failure there puts it back as it stood — its
        // substrate the old VM's, its container started again — rather than
        // stopped and pointed at a VM it is not in.
        match self
            .carry_and_place(env, &supervisor, &old_substrate, host, moving)
            .await
        {
            Ok(target) => {
                if let Some(bundle) = stashes {
                    self.move_step(env, &supervisor, moving, "putting its stashes back");
                    let (files, checkout) = (supervisor.files(), supervisor.checkout());
                    let put = tokio::task::spawn_blocking(move || match checkout {
                        Checkout::Remote { path, .. } => carry_stashes_in(&files, &path, &bundle),
                        Checkout::Local(path) => carry_stashes_in(&files, &path, &bundle),
                    })
                    .await
                    .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")));
                    if let Err(e) = put {
                        self.note_vm(
                            &target.domain,
                            format!(
                                "{env}: its stashes were not put back ({e:#}); they are kept \
                                 on this machine under refs/taste/carried-stashes/"
                            ),
                        );
                    }
                }
                self.move_step(env, &supervisor, moving, "clearing out the old VM");
                if let Err(e) = (Placement {
                    vm: old_domain.clone(),
                    path: old_path.clone(),
                })
                .write_named(&self.env_dir(env), Placement::RETIRING)
                {
                    tracing::warn!("recording {env}'s old checkout to clear: {e:#}");
                }
                self.finish_move(
                    env,
                    &supervisor,
                    &old_domain,
                    &old_path,
                    was_running,
                    target,
                )
                .await
            }
            Err(e) => {
                // Shut down to make room for its replacement, the old VM
                // comes back up before anything runs in it again
                // (`Pool::free_retiring`).
                if let Err(again) = self.pool().bring_back(&old_domain).await {
                    self.note_vm(
                        &old_domain,
                        format!("{env}: starting this VM again after the failed move: {again:#}"),
                    );
                }
                if env.is_primary() {
                    self.set_substrate(old_substrate.clone());
                }
                supervisor.end_move(was_running);
                if was_running {
                    if let Err(again) = supervisor.reload().await {
                        tracing::warn!("{env} did not start again in VM {old_domain}: {again:#}");
                    }
                }
                Err(e)
            }
        }
    }

    /// The volume carried and the checkout placed in a VM on the current
    /// release: the part of a move that can still be undone.
    async fn carry_and_place(
        self: &Arc<Self>,
        env: &EnvironmentId,
        supervisor: &Arc<Supervisor>,
        old_substrate: &Arc<Substrate>,
        host: environment::Host,
        moving: &str,
    ) -> Result<Vm> {
        let old_domain = old_substrate
            .vm_details()
            .map(|vm| vm.domain.clone())
            .unwrap_or_default();
        // Everything the environment keeps in volumes, carried in files on
        // this host between the two VMs' podmans: the agent's home, which
        // is its conversation, and each volume its config declares, which
        // is its data. Only the home was carried once, and a project's
        // database stayed behind in the old VM with every release
        // (2026-10-24). A volume that cannot be carried fails the move
        // here, while it can still be undone, rather than arriving without
        // its data; one never made (a declared volume no container has
        // mounted yet) has nothing to carry.
        let home = environment::env_home_volume(&self.workspace_root, env);
        let declared_prefix = environment::env_config_volume(&self.workspace_root, env, "");
        let what = |volume: &str| match volume.strip_prefix(&declared_prefix) {
            _ if volume == home => "its agent's home".to_string(),
            Some(declared) => format!("its volume {declared}"),
            None => format!("volume {volume}"),
        };
        let mut tars = CarriedFiles::default();
        let mut carried: Vec<(String, PathBuf, Vec<String>)> = Vec::new();
        for (n, volume) in supervisor
            .owned_volumes_on(old_substrate)
            .await
            .into_iter()
            .enumerate()
        {
            let began = std::time::Instant::now();
            let tar = self.env_dir(env).join(format!("volume-{n}.tar"));
            tars.0.push(tar.clone());
            let step = format!("carrying {} out", what(&volume));
            self.move_step(env, supervisor, moving, &step);
            let exported = {
                let (substrate, name, tar) = (old_substrate.clone(), volume.clone(), tar.clone());
                let report = self.carry_reporter(env, step.clone(), None);
                tokio::task::spawn_blocking(move || {
                    export_volume(&substrate, &name, &tar, &*report)
                })
                .await
                .with_context(|| format!("exporting volume {volume} did not finish"))??
            };
            if let Some(bytes) = exported {
                self.carried(env, &format!("carried {} out", what(&volume)), bytes, began);
                // Its labels go with it: Compose finds a project's volumes
                // by them, and so does `Supervisor::owned_volumes`, which
                // a volume made bare in the new VM would be lost to.
                let labels = volume_labels(old_substrate, &volume).await;
                carried.push((volume, tar, labels));
            }
        }

        self.move_step(env, supervisor, moving, "bringing up the VM it moves to");
        // The old VM goes once nothing of this workspace is left in it
        // (`finish_move`), so when this environment is the last there, it
        // may be shut down to make room for the memory of the VM replacing
        // it (`Pool::free_retiring`), and brought back if the move fails.
        let last_in_old = !self
            .list()
            .iter()
            .any(|other| other.id() != env && other.checkout().vm() == Some(old_domain.as_str()));
        let target = {
            let registry = self.clone();
            let grant = supervisor.grant();
            let retiring = last_in_old.then(|| old_domain.clone());
            // The VM it moves to is this environment's story from the
            // moment it has a name — its boot, its console — rather than
            // once the checkout is placed in it, minutes later.
            let named: VmNamed = {
                let supervisor = supervisor.clone();
                let leaving = old_domain.clone();
                Arc::new(move |domain: &str| {
                    if domain != leaving {
                        supervisor.set_move_target(domain);
                    }
                })
            };
            tokio::task::spawn_blocking(move || {
                registry.place_replacing(grant, host, retiring.as_deref(), Some(named))
            })
            .await
            .context("choosing a VM did not finish")??
        };
        supervisor.set_move_target(&target.domain);
        let target_substrate = self
            .substrate_of_vm(&target.domain)
            .with_context(|| format!("VM {} is not brought up", target.domain))?;
        self.note_vm(
            &target.domain,
            format!("{env}: moving in from VM {old_domain}"),
        );
        for (volume, tar, labels) in carried {
            let began = std::time::Instant::now();
            let step = format!("carrying {} in", what(&volume));
            self.move_step(env, supervisor, moving, &step);
            let size = std::fs::metadata(&tar).map(|m| m.len()).unwrap_or(0);
            let substrate = target_substrate.clone();
            let report = self.carry_reporter(env, step, Some(size));
            let name = volume.clone();
            tokio::task::spawn_blocking(move || {
                import_volume(&substrate, &name, &labels, &tar, &*report)
            })
            .await
            .context("importing a volume did not finish")??;
            self.carried(env, &format!("carried {} in", what(&volume)), size, began);
        }
        drop(tars);

        self.move_step(env, supervisor, moving, "placing its checkout");
        if env.is_primary() {
            self.set_substrate(target_substrate.clone());
            let (registry, vm) = (self.clone(), target.clone());
            tokio::task::spawn_blocking(move || registry.place_primary(&vm))
                .await
                .context("placing the checkout did not finish")??;
        } else {
            let (registry, id, vm) = (self.clone(), env.clone(), target.clone());
            tokio::task::spawn_blocking(move || registry.place_env_in(&id, &vm))
                .await
                .context("placing the checkout did not finish")??;
        }
        Ok(target)
    }

    /// After the checkout is placed: the old copy and — once nothing of
    /// this workspace is left in it — the old VM removed, and the
    /// container started again if it was running.
    async fn finish_move(
        self: &Arc<Self>,
        env: &EnvironmentId,
        supervisor: &Arc<Supervisor>,
        old_domain: &str,
        old_path: &Path,
        was_running: bool,
        target: Vm,
    ) -> Result<String> {
        let old_domain = old_domain.to_string();
        let old_path = old_path.to_path_buf();
        // Nothing of the old copy goes until it is seen to hold nothing this
        // machine lacks: its commits, its stashes, and its working tree, as
        // the window's close judges a VM (`disposable`). One that does — or
        // that cannot be looked at — stays, with its VM, and says why.
        let pool = self.pool();
        let old_vm = pool
            .all_vms()
            .await
            .ok()
            .and_then(|vms| vms.into_iter().find(|vm| vm.domain == old_domain));
        let unique = match &old_vm {
            Some(vm) => crate::disposable::unique_to(vm, env.as_str(), supervisor.peer())
                .await
                .unwrap_or_else(|e| vec![format!("it could not be looked at: {e:#}")]),
            // Gone already: there is nothing left to lose or to remove.
            None => Vec::new(),
        };
        if !unique.is_empty() {
            let note = format!(
                "{env}: its old checkout and VM {old_domain} are kept, holding what this \
                 machine lacks — {}",
                unique.join("; ")
            );
            self.note_vm(&old_domain, note.clone());
            taste_core::app_log::push("warn", "environments", &note);
            // Kept on purpose: nothing is left to resume.
            Placement::clear_named(&self.env_dir(env), Placement::RETIRING);
            supervisor.end_move(was_running);
            if was_running {
                if let Err(e) = supervisor.reload().await {
                    tracing::warn!("{env} did not start again after its move: {e:#}");
                }
            }
            return Ok(target.domain);
        }
        // The old copy, through the old VM's files service; best effort,
        // since the VM may go entirely below.
        let old_keeper = self.keepers.lock().unwrap().get(&old_domain).cloned();
        if let Some(keeper) = old_keeper {
            let files = Files::Remote(keeper);
            let removed = tokio::task::spawn_blocking(move || files.remove(&old_path, true)).await;
            if !matches!(removed, Ok(Ok(()))) {
                self.note_vm(
                    &old_domain,
                    format!("{env}: its old checkout stays in this VM"),
                );
            }
        }
        let still_used = self
            .list()
            .iter()
            .any(|s| s.checkout().vm() == Some(old_domain.as_str()));
        if !still_used {
            if let Some(vm) = pool
                .all_vms()
                .await
                .ok()
                .and_then(|vms| vms.into_iter().find(|vm| vm.domain == old_domain))
            {
                match pool.destroy(&vm).await {
                    Ok(()) => {
                        self.keepers.lock().unwrap().remove(&old_domain);
                        self.substrates.lock().unwrap().remove(&old_domain);
                        taste_core::app_log::push(
                            "info",
                            "environments",
                            &format!("VM {old_domain} held nothing more of this workspace and was removed"),
                        );
                    }
                    Err(e) => tracing::warn!("removing VM {old_domain}: {e:#}"),
                }
            }
        }
        Placement::clear_named(&self.env_dir(env), Placement::RETIRING);

        supervisor.end_move(was_running);
        if was_running {
            if let Err(e) = supervisor.reload().await {
                tracing::warn!("{env} did not start again after its move: {e:#}");
            }
        } else if env.is_primary() {
            let _ = supervisor.recheck();
        }
        Ok(target.domain)
    }
}

/// What a checkout in a VM is set to so a host's power loss cannot leave
/// it pointing at objects that never reached the disk: git's own
/// `core.fsync=committed` — objects, packs, and refs flushed as they are
/// written — in its `batch` method, one flush per operation rather than
/// per file. A VM's disk passes the guest's flushes through to the host
/// (qemu's default writeback cache), so what git flushes holds; what
/// it did not, by git's defaults, was its loose objects and its refs
/// (2026-10-22's audit). A git older than 2.36 ignores both; a failure
/// here is said and is no reason to stop.
fn harden_checkout(files: &Files, path: &Path) {
    for (key, value) in [("core.fsync", "committed"), ("core.fsyncMethod", "batch")] {
        let argv: Vec<String> = ["git", "config", key, value]
            .iter()
            .map(|s| s.to_string())
            .collect();
        match files.exec(path, &argv) {
            Ok(out) if out.success() => {}
            Ok(out) => tracing::warn!(
                "setting {key} in {}: {}",
                path.display(),
                out.stderr_utf8().trim()
            ),
            Err(e) => tracing::warn!("setting {key} in {}: {e}", path.display()),
        }
    }
}

/// The git a carry runs in a checkout: none of the checkout's hooks or its
/// fsmonitor, which are the project's code, run for it.
const QUIET_GIT: &str = "git -c core.fsmonitor=false -c core.hooksPath=/dev/null";

/// The stashes of the checkout at `path`, as a bundle of
/// `refs/taste/stashes/NNNN` (`0000` the newest), fetched into `peer` as
/// `refs/taste/carried-stashes/<env>/<from>/NNNN` and kept beside it in
/// `env_dir`; `None` when there are none. Their bases are left out of the
/// bundle: the peer and the checkout made from it have the branches.
fn carry_stashes_out(
    files: &Files,
    path: &Path,
    peer: &Path,
    env_dir: &Path,
    env: &str,
    from: &str,
) -> Result<Option<Vec<u8>>> {
    let script = format!(
        "set -e\n\
         n=$({QUIET_GIT} stash list | wc -l)\n\
         [ \"$n\" -gt 0 ] || exit 0\n\
         i=0\n\
         while [ \"$i\" -lt \"$n\" ]; do\n\
           {QUIET_GIT} update-ref \"refs/taste/stashes/$(printf %04d \"$i\")\" \"stash@{{$i}}\"\n\
           i=$((i+1))\n\
         done\n\
         {QUIET_GIT} bundle create - --glob='refs/taste/stashes/*' --not --branches --tags \\\n\
           --remotes 2>/dev/null\n"
    );
    let out = files
        .exec(path, &["sh".to_string(), "-c".to_string(), script])
        .context("bundling the stashes")?;
    if !out.success() {
        bail!("bundling the stashes: {}", out.stderr_utf8().trim());
    }
    if out.stdout.is_empty() {
        return Ok(None);
    }
    std::fs::create_dir_all(env_dir)?;
    let file = env_dir.join(format!("stashes-{from}.bundle"));
    std::fs::write(&file, &out.stdout).with_context(|| format!("writing {}", file.display()))?;
    let fetched = std::process::Command::new("git")
        .args(taste_git::private::cli_prefix(peer))
        .args(["fetch", "-q"])
        .arg(&file)
        .arg(format!(
            "+refs/taste/stashes/*:refs/taste/carried-stashes/{env}/{from}/*"
        ))
        .stdin(std::process::Stdio::null())
        .output()
        .context("fetching the stashes into the peer")?;
    if !fetched.status.success() {
        bail!(
            "fetching the stashes into the peer: {}",
            String::from_utf8_lossy(&fetched.stderr).trim()
        );
    }
    Ok(Some(out.stdout))
}

/// A bundle from [`carry_stashes_out`] put back as stashes in the checkout
/// at `path`, the oldest first so they keep their order, each with its own
/// message; the bundle and its refs gone after.
fn carry_stashes_in(files: &Files, path: &Path, bundle: &[u8]) -> Result<()> {
    let file = path.join(".git").join("taste-stashes.bundle");
    files
        .write(&file, bundle)
        .with_context(|| format!("writing {}", file.display()))?;
    let script = format!(
        "set -e\n\
         {QUIET_GIT} fetch -q .git/taste-stashes.bundle '+refs/taste/stashes/*:refs/taste/stashes/*'\n\
         for r in $({QUIET_GIT} for-each-ref --sort=-refname --format='%(refname)' refs/taste/stashes/); do\n\
           {QUIET_GIT} stash store -m \"$({QUIET_GIT} log -1 --format=%s \"$r\")\" \"$r\"\n\
           {QUIET_GIT} update-ref -d \"$r\"\n\
         done\n\
         rm -f .git/taste-stashes.bundle\n"
    );
    let out = files
        .exec(path, &["sh".to_string(), "-c".to_string(), script])
        .context("putting the stashes back")?;
    if !out.success() {
        bail!("putting the stashes back: {}", out.stderr_utf8().trim());
    }
    Ok(())
}

/// How the placement left the folder and the checkout
/// ([`EnvironmentRegistry::place_primary_with`]).
enum Landing {
    /// Already in the VM, and brought in step with the folder now.
    Synced(crate::peer::PeerSync),
    /// Already in the VM, the folder's changes following on their own.
    Behind,
    /// Made fresh from the folder, which it is.
    Seeded,
}

/// Where a checkout is built before it takes its place: `<path>.placing`,
/// renamed over `path` only once it is whole ([`put_in_place`]). Built in
/// place, a placement cut off midway — the IDE closed, the host lost
/// power — left a repository there that every later start took for the
/// checkout: the primary's synced with an empty Personal for good, and an
/// agent environment's was refused as "already exists" at every retry
/// (2026-10-22's audit).
fn staging_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".placing");
    path.with_file_name(name)
}

/// What a placement carried over besides the folder's commits.
pub(crate) struct Seeded {
    /// The folder's own uncommitted work.
    pub dirty: bool,
    /// The last snapshot's, there being none of the folder's own.
    pub restored: bool,
}

/// Personal's checkout made in the VM at `path`, under `workspace_dir`,
/// from the folder at `peer`, and where it is — its branch, one with no
/// commit yet, or the commit it is detached at: a fresh repository, seeded
/// over ssh and put in its place whole, and the folder's record of what the
/// two agree on begun again with it
/// ([`taste_git::GitWorkspace::record_placed`]). `note` takes a line for the
/// VM's story at each step, and `progress` git's own as the seed crosses.
#[allow(clippy::too_many_arguments)]
pub(crate) fn seed_primary(
    peer: &Path,
    vm: &Vm,
    keys: &crate::keys::Keys,
    files: &Files,
    path: &Path,
    workspace_dir: &Path,
    note: &dyn Fn(&str),
    progress: &mut dyn FnMut(&crate::peer::GitProgress),
) -> Result<Seeded> {
    let host = taste_git::GitWorkspace::discover(peer)
        .with_context(|| format!("{} is not a git working tree", peer.display()))?;
    let run = |cwd: &Path, argv: &[&str]| -> Result<()> {
        let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        let out = files
            .exec(cwd, &argv)
            .with_context(|| format!("running {} in VM {}", argv.join(" "), vm.domain))?;
        if !out.success() {
            bail!(
                "{} in VM {}: {}",
                argv.join(" "),
                vm.domain,
                out.stderr_utf8().trim()
            );
        }
        Ok(())
    };
    files.mkdir_all(workspace_dir)?;
    // Built beside its place and moved in whole (`staging_path`).
    let staging = staging_path(path);
    clear_staging(files, &staging)?;
    let format = host
        .git()
        .object_format()
        .context("reading the folder's object format")?;
    let standing = host.standing()?;
    // A detached folder is on no branch; the repository begins on the one
    // git would name, and its HEAD goes to the commit below.
    let (branch, detached) = match (&standing.head, &standing.unborn) {
        (Some(taste_git::mirror::Head::Branch(branch)), _) | (_, Some(branch)) => {
            (branch.as_str(), None)
        }
        (Some(taste_git::mirror::Head::Commit(tip)), _) => ("main", Some(*tip)),
        (None, None) => ("main", None),
    };
    let [init, accept] = fresh_checkout_commands(&staging, branch, &format);
    run(workspace_dir, &as_strs(&init))?;
    run(&staging, &as_strs(&accept))?;
    // The project's own author, when it has one, and nothing
    // otherwise: the container's global config carries the host's
    // identity already, and a copy of it here — which `git config
    // --get` over the folder's whole config chain once made — sits
    // at the checkout's own level, above anything the project
    // names later, and put every commit under the host's name.
    if let Some(identity) = crate::supervisor::project_author(peer) {
        run(&staging, &["git", "config", "user.name", &identity.name])?;
        run(&staging, &["git", "config", "user.email", &identity.email])?;
    }
    // Uncommitted work travels as a snapshot ref and is put back
    // over there as exactly what it was. Whose: the folder's, when
    // the folder has changes of its own — the user edited here, on
    // purpose — and otherwise the peer's last snapshot, which is
    // the checkout's own last state in the VM that is gone
    // (docs/ENVIRONMENTS.md → "Uncommitted work, backups, and
    // artifacts": moving is restore).
    let snapshot_ref = taste_git::snapshot_ref(EnvironmentId::primary().as_str());
    let dirty = !host.status()?.is_empty();
    // Only where what Personal had done can be told from what the folder has
    // since: beside a record of what the two agreed on, or over the commit
    // it was taken against. Put back over any other, a file the folder has
    // moved on would come back as it was; it is kept instead.
    crate::peer::adopt_snapshot(&host)?;
    let mut previous = host.read_ref(&snapshot_ref)?;
    if let Some(last) = previous {
        if !dirty && !host.has_agreed()? && !host.snapshot_is_against_head(last)? {
            crate::peer::keep_last_snapshot(&host)?;
            previous = None;
        }
    }
    if dirty {
        // The folder's work replaces the snapshot Personal left, which
        // may be work of its own the folder never took — a conflict
        // left unresolved. Pinned first, it is not lost to the
        // replacing (2026-10-22's audit).
        crate::peer::keep_last_snapshot(&host)?;
        host.snapshot_worktree(&snapshot_ref)?;
        note("the folder has uncommitted work; snapshotted it to carry over");
    }
    note("seeding the checkout from the folder: branches, tags, and snapshots over ssh");
    // A detached commit may be one no branch reaches.
    const DETACHED_AT: &str = "refs/taste/head";
    let head_spec = detached.map(|tip| format!("+{tip}:{DETACHED_AT}"));
    let mut refspecs = crate::peer::PRIMARY_SEED_REFSPECS.to_vec();
    refspecs.extend(head_spec.as_deref());
    let shallow = crate::peer::push_beginnings(peer, keys, vm, &staging)?;
    crate::peer::push_to_guest_with_progress(peer, vm, keys, &staging, &refspecs, progress)?;
    if let Some(beginnings) = shallow {
        beginnings.forget(peer, keys, vm, &staging);
    }
    if detached.is_some() {
        run(
            &staging,
            &["git", "checkout", "-q", "--detach", DETACHED_AT],
        )?;
    }
    if dirty || previous.is_some() {
        let restore = taste_git::snapshot::restore_script(&snapshot_ref, true)?;
        run(&staging, &["sh", "-c", &restore])?;
        let what = if dirty {
            "the folder's"
        } else {
            "the last snapshot's"
        };
        tracing::info!(
            "restored {what} uncommitted work in VM {} from {snapshot_ref}",
            vm.domain
        );
        note(&format!(
            "restored {what} uncommitted work into the checkout"
        ));
    }
    harden_checkout(files, &staging);
    // Before it is in place: a placement stopped between the two is made
    // again, and one in place under the old record would have the next pass
    // delete here whatever the new checkout was not given.
    let given = match (dirty || previous.is_some(), &standing.head) {
        (true, _) => host.read_ref(&snapshot_ref)?,
        (false, Some(taste_git::mirror::Head::Branch(branch))) => {
            host.read_ref(&format!("refs/heads/{branch}"))?
        }
        (false, Some(taste_git::mirror::Head::Commit(tip))) => Some(*tip),
        (false, None) => None,
    };
    match (given, &standing.head) {
        (Some(given), Some(head)) => host.record_placed(given, head, !dirty && previous.is_some()),
        _ => host.forget_agreement(),
    }
    .context("recording what Personal was given")?;
    crate::peer::forget_checkout(peer, &host).context("letting go of the last Personal")?;
    put_in_place(files, &staging, path)?;
    Ok(Seeded {
        dirty,
        restored: previous.is_some() && !dirty,
    })
}

/// An earlier attempt's half-built checkout, removed before this one is
/// built where it was. It was never anyone's checkout: nothing of the
/// user's is in it that its source does not still have.
fn clear_staging(files: &Files, staging: &Path) -> Result<()> {
    if files
        .there(staging)
        .with_context(|| format!("looking for {}", staging.display()))?
    {
        files
            .remove(staging, true)
            .with_context(|| format!("clearing {}", staging.display()))?;
    }
    Ok(())
}

/// `from` renamed to `to` in the guest, beside each other.
fn rename_in_guest(files: &Files, from: &Path, to: &Path) -> Result<()> {
    let argv: Vec<String> = vec![
        "mv".to_string(),
        "-T".to_string(),
        from.display().to_string(),
        to.display().to_string(),
    ];
    let out = files
        .exec(to.parent().unwrap_or(to), &argv)
        .with_context(|| format!("moving {} to {}", from.display(), to.display()))?;
    if !out.success() {
        bail!(
            "moving {} to {}: {}",
            from.display(),
            to.display(),
            out.stderr_utf8().trim()
        );
    }
    Ok(())
}

/// What makes the repository a checkout in a VM is seeded into, at `at`:
/// its `git init`, run beside it, and the config that lets the seed's push
/// land on the branch it has checked out, run in it. Personal's checkout
/// is built this way from the folder, and an agent environment's from its
/// peer.
///
/// On `branch`, and in `format`, the object format of the repository it is
/// seeded from: git refuses a push between repositories of two formats,
/// and a SHA-256 repository's history is SHA-256 in the VM as it is here.
fn fresh_checkout_commands(at: &Path, branch: &str, format: &str) -> [Vec<String>; 2] {
    let words = |argv: &[&str]| argv.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    [
        words(&[
            "git",
            "init",
            "-q",
            "--initial-branch",
            branch,
            &format!("--object-format={format}"),
            &at.display().to_string(),
        ]),
        words(&[
            "git",
            "config",
            "receive.denyCurrentBranch",
            "updateInstead",
        ]),
    ]
}

/// A command's words as the runners above take them.
fn as_strs(command: &[String]) -> Vec<&str> {
    command.iter().map(String::as_str).collect()
}

/// The built checkout, renamed into its place.
fn put_in_place(files: &Files, staging: &Path, path: &Path) -> Result<()> {
    rename_in_guest(files, staging, path)
}

/// A checkout at `path` that a placement from before [`staging_path`]
/// began and never finished: a repository with not one ref in it — made,
/// and nothing pushed into it. Set aside as `<path>.partial-<time>`, never
/// deleted, so the caller places the checkout anew. True when one was.
/// A repository whose refs git cannot list is left where it is: what it
/// is cannot be said, so it is not moved.
fn set_aside_partial(files: &Files, path: &Path) -> Result<bool> {
    if !files
        .there(&path.join(".git"))
        .with_context(|| format!("looking for {}", path.display()))?
    {
        return Ok(false);
    }
    let argv: Vec<String> = ["git", "for-each-ref", "--count=1", "--format=%(refname)"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let refs = files
        .exec(path, &argv)
        .with_context(|| format!("listing the refs of {}", path.display()))?;
    if !refs.success() || !refs.stdout_utf8().trim().is_empty() {
        return Ok(false);
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".partial-{}", now_secs()));
    rename_in_guest(files, path, &path.with_file_name(name))?;
    Ok(true)
}

/// The image an environment's running container runs, and what its tag
/// names now.
#[derive(Debug, Clone)]
struct RunningImage {
    /// The image name the container was made from, e.g.
    /// `localhost/taste-img-<hash>:latest`.
    name: String,
    /// The image the container runs.
    running_id: String,
    /// The image the name points at now, and when it was made.
    tag_id: String,
    tag_created: u64,
}

async fn running_image(supervisor: &Arc<Supervisor>) -> Option<RunningImage> {
    let substrate = supervisor.substrate();
    let container = supervisor.container_name();
    tokio::task::spawn_blocking(move || -> Option<RunningImage> {
        let ask = |args: &[&str]| -> Option<String> {
            let out = substrate
                .std_command(&[])
                .args(args)
                .stdin(std::process::Stdio::null())
                .output()
                .ok()
                .filter(|out| out.status.success())?;
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        let running = ask(&[
            "container",
            "inspect",
            "--format",
            "{{.Image}}|{{.ImageName}}",
            &container,
        ])?;
        let (running_id, name) = running.split_once('|')?;
        let tag = ask(&[
            "image",
            "inspect",
            "--format",
            "{{.Id}}|{{.Created.Unix}}",
            name,
        ])?;
        let (tag_id, created) = tag.split_once('|')?;
        Some(RunningImage {
            name: name.to_string(),
            running_id: running_id.to_string(),
            tag_id: tag_id.to_string(),
            tag_created: created.parse().ok()?,
        })
    })
    .await
    .ok()
    .flatten()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A podman volume out of `substrate` into a tar file on this host;
/// `false` when there is no such volume to carry.
/// The files a move carries volumes in, removed however the move ends:
/// a database's volume is as large as the database, and a move that
/// failed halfway left its exports on the host's disk.
#[derive(Default)]
struct CarriedFiles(Vec<PathBuf>);

impl Drop for CarriedFiles {
    fn drop(&mut self) {
        for file in &self.0 {
            let _ = std::fs::remove_file(file);
        }
    }
}

fn export_volume(
    substrate: &Substrate,
    volume: &str,
    to: &Path,
    progress: &(dyn Fn(u64) + Send + Sync),
) -> Result<Option<u64>> {
    // 1 is podman's "no such volume"; anything else but 0 is podman not
    // answering, which read as "nothing to carry" and the move went on
    // without the agent's conversation (2026-10-22's audit).
    let status = substrate
        .std_command(&[])
        .args(["volume", "exists", volume])
        .stdin(std::process::Stdio::null())
        .status()
        .context("asking podman for the volume")?;
    match status.code() {
        Some(0) => {}
        Some(1) => return Ok(None),
        _ => bail!("podman could not say whether volume {volume} exists ({status})"),
    }
    let file = std::fs::File::create(to).with_context(|| format!("creating {}", to.display()))?;
    let mut child = substrate
        .std_command(&[])
        .args(["volume", "export", volume])
        .stdin(std::process::Stdio::null())
        .stdout(file)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("running podman volume export")?;
    let stderr = drain(child.stderr.take());
    // The tar's size as it grows is how far the export has got: podman
    // says nothing while it writes.
    let written = || std::fs::metadata(to).map(|m| m.len()).unwrap_or(0);
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .context("waiting for podman volume export")?
        {
            break status;
        }
        progress(written());
        std::thread::sleep(CARRY_TICK);
    };
    if !status.success() {
        bail!(
            "podman volume export {volume}: {}",
            stderr.join().unwrap_or_default().trim()
        );
    }
    Ok(Some(written()))
}

/// How often a volume being carried says how far it has got.
const CARRY_TICK: std::time::Duration = std::time::Duration::from_millis(500);

/// A child's stream read to its end on a thread of its own, so a child
/// that writes more than a pipe holds is never blocked on it.
fn drain<R: std::io::Read + Send + 'static>(stream: Option<R>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut stream) = stream {
            let _ = stream.read_to_string(&mut text);
        }
        text
    })
}

/// A carry's progress, as a step's detail: `carrying its agent's home in
/// · 63% · 0.9 of 1.4 GiB · 85 MiB/s · 12 s left`, or, with no size to
/// measure against, `… · 412 MiB · 85 MiB/s`.
fn carry_words(step: &str, done: u64, total: Option<u64>, took: std::time::Duration) -> String {
    let rate = done as f64 / took.as_secs_f64().max(0.5);
    let per_second = format!("{}/s", size_words(rate as u64));
    match total.filter(|total| *total > 0) {
        Some(total) => {
            let left = total.saturating_sub(done) as f64 / rate.max(1.0);
            format!(
                "{step} · {}% · {} of {} · {per_second} · {} left",
                (done * 100 / total).min(100),
                size_words(done),
                size_words(total),
                duration_words(std::time::Duration::from_secs_f64(left))
            )
        }
        None => format!("{step} · {} · {per_second}", size_words(done)),
    }
}

/// A size as a person reads it: `412 MiB`, `1.4 GiB`.
fn size_words(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    let mib = bytes as f64 / MIB;
    if mib < 1024.0 {
        format!("{} MiB", mib.round() as u64)
    } else {
        format!("{:.1} GiB", mib / 1024.0)
    }
}

/// A volume's labels in `substrate`'s podman, each as `key=value`, for
/// making it again elsewhere; none when it will not say.
async fn volume_labels(substrate: &Substrate, volume: &str) -> Vec<String> {
    let json = crate::reconcile::capture(
        substrate,
        vec![
            "volume".into(),
            "inspect".into(),
            "--format".into(),
            "{{json .Labels}}".into(),
            volume.to_string(),
        ],
    )
    .await
    .unwrap_or_default();
    serde_json::from_str::<std::collections::BTreeMap<String, String>>(json.trim())
        .map(|labels| {
            labels
                .into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect()
        })
        .unwrap_or_default()
}

/// A tar file on this host into a podman volume of `substrate`, made for it
/// with `labels`.
fn import_volume(
    substrate: &Substrate,
    volume: &str,
    labels: &[String],
    from: &Path,
    progress: &(dyn Fn(u64) + Send + Sync),
) -> Result<()> {
    use std::io::{Read, Write};
    let mut create: Vec<String> = vec!["volume".into(), "create".into(), "--ignore".into()];
    for label in labels {
        create.push("--label".into());
        create.push(label.clone());
    }
    create.push(volume.to_string());
    let _ = substrate
        .std_command(&[])
        .args(&create)
        .stdin(std::process::Stdio::null())
        .output();
    let mut file =
        std::fs::File::open(from).with_context(|| format!("opening {}", from.display()))?;
    let mut child = substrate
        .std_command(&[])
        .args(["volume", "import", volume, "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("running podman volume import")?;
    let stderr = drain(child.stderr.take());
    // Fed here a megabyte at a time, so what has gone in is counted.
    let sent = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let feeder = {
        let (sent, stdin) = (sent.clone(), child.stdin.take());
        std::thread::spawn(move || -> std::io::Result<()> {
            let Some(mut stdin) = stdin else {
                return Ok(());
            };
            let mut buffer = vec![0u8; 1 << 20];
            loop {
                let n = file.read(&mut buffer)?;
                if n == 0 {
                    return Ok(());
                }
                stdin.write_all(&buffer[..n])?;
                sent.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
            }
        })
    };
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .context("waiting for podman volume import")?
        {
            break status;
        }
        progress(sent.load(std::sync::atomic::Ordering::Relaxed));
        std::thread::sleep(CARRY_TICK);
    };
    let fed = feeder.join();
    if !status.success() {
        bail!(
            "podman volume import {volume}: {}",
            stderr.join().unwrap_or_default().trim()
        );
    }
    match fed {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e).context("feeding podman volume import"),
        Err(_) => bail!("feeding podman volume import stopped"),
    }
}

/// The memory the room check sees, as the sweep's conclusion says it.
fn room_words(room: &crate::pool::MemoryRoom) -> String {
    let gib = |mib: u64| mib as f64 / 1024.0;
    format!(
        "{:.1} GiB of memory available for IDE VMs; one takes {:.1} GiB.",
        gib(room.available_mib()),
        gib(room.vm_mib)
    )
}

/// A duration as a conclusion says it: `41 s`, `3 min 2 s`.
pub(crate) fn duration_words(took: std::time::Duration) -> String {
    let secs = took.as_secs().max(1);
    match (secs / 60, secs % 60) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s} s"),
    }
}

/// Told the name of the VM a move is going to, as soon as the pool says
/// anything of it ([`EnvironmentRegistry::pool_naming`]).
type VmNamed = Arc<dyn Fn(&str) + Send + Sync>;

/// One VM's disk and network rates, in KiB/s, between two readings
/// `seconds` apart, and its memory now in MiB. A side either reading lacks
/// is zero for this bucket, never the difference to a reading further
/// back, which put everything since boot in one bucket; a memory not read
/// is `None`. Saturating: the network's are the guest's own numbers, which
/// it may make anything.
fn meter_rates(
    before: &crate::provision::VmStats,
    now: &crate::provision::VmStats,
    seconds: f64,
) -> (u32, u32, Option<u32>) {
    let rate = |then: Option<(u64, u64)>, now: Option<(u64, u64)>| -> u32 {
        match (then, now) {
            (Some(then), Some(now)) => {
                let bytes = now
                    .0
                    .saturating_add(now.1)
                    .saturating_sub(then.0.saturating_add(then.1));
                (bytes as f64 / 1024.0 / seconds.max(0.001)).round() as u32
            }
            _ => 0,
        }
    };
    (
        rate(before.disk, now.disk),
        rate(before.network, now.network),
        now.rss_kib
            .map(|kib| u32::try_from(kib / 1024).unwrap_or(u32::MAX)),
    )
}

/// What one podman command against `substrate` printed, or nothing when
/// it failed or took longer than four seconds.
async fn podman_out(substrate: &Substrate, args: &[&str]) -> Option<String> {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let mut command = substrate.command(&args);
    command.kill_on_drop(true);
    match tokio::time::timeout(std::time::Duration::from_secs(4), command.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            Some(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        _ => None,
    }
}

fn push_vm_log(
    logs: &Mutex<BTreeMap<String, VecDeque<String>>>,
    events: &EventBus,
    domain: &str,
    line: String,
) {
    {
        let mut logs = logs.lock().unwrap();
        let ring = logs.entry(domain.to_string()).or_default();
        if ring.len() >= VM_LOG_CAPACITY {
            ring.pop_front();
        }
        ring.push_back(line.clone());
    }
    events.publish(Event::VmLog {
        domain: domain.to_string(),
        line,
    });
}

/// The most of a serial console [`read_console_from`] reads at once: a
/// boot's whole console is a few hundred KiB, read in a second or two, and
/// a guest that writes faster than this is read this fast.
const CONSOLE_CHUNK: u64 = 256 * 1024;

/// What a serial console file has past `cursor`: the new position and
/// the bytes, at most [`CONSOLE_CHUNK`] of them, `None` while there is no
/// file yet (the VM has not started), and a position below the cursor
/// when the file was rewritten. A file past `provision::SERIAL_LOG_CAP` is
/// emptied first, and so read as rewritten.
fn read_console_from(path: &Path, cursor: u64) -> std::io::Result<Option<(u64, Vec<u8>)>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut len = file.metadata()?.len();
    if len > crate::provision::SERIAL_LOG_CAP {
        file.set_len(0)?;
        len = 0;
    }
    let from = if len < cursor { 0 } else { cursor };
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.take(CONSOLE_CHUNK).read_to_end(&mut bytes)?;
    Ok(Some((from + bytes.len() as u64, bytes)))
}

/// A console line as text: carriage returns and the terminal escapes
/// that move a cursor or set a title dropped, since the page is not a
/// screen — but the colour escapes (SGR, `ESC[…m`) kept, because the
/// log page reads them (`taste-app`'s `ansi`) and systemd's green OK and
/// red FAILED are worth having.
fn clean_console_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {}
            '\u{1b}' => match chars.peek() {
                // CSI: `ESC [`, parameters, then one final byte in @..~.
                // Kept whole when the final byte is `m`.
                Some('[') => {
                    chars.next();
                    let mut sequence = String::from("\u{1b}[");
                    for c in chars.by_ref() {
                        sequence.push(c);
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                    if sequence.ends_with('m') {
                        out.push_str(&sequence);
                    }
                }
                // OSC: `ESC ]` up to BEL or `ESC \\`.
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            chars.next();
                            break;
                        }
                    }
                }
                // A two-character escape.
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            c if c.is_control() && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}

/// The guest image step's conclusion — "44.20260912.3.0 (released
/// 2026-09-12), the latest stable as of just now; 983 MiB, verified
/// 2026-09-22" — said the moment the step is done, not after the VM it
/// is for has booted (David, 2026-09-23: "The summary should appear as the
/// step completes or is verified as completed"): at once when the image
/// was already here, and when a download reaches Ready otherwise.
/// What the reconcile learned of the stream.
#[derive(Debug, Clone)]
enum StreamRead {
    /// Read just now; its release is recorded (`crate::guest`).
    Read,
    /// Not asked: the connection is metered.
    Skipped,
    Failed(String),
}

fn guest_image_words(stream: &StreamRead, fetched: bool) -> Option<String> {
    let image = crate::guest::image().ok()?;
    // "44.20260912.3.0 (released 2026-09-12), the latest stable as of
    // just now; 983 MiB, verified 2026-09-22": which release, whether
    // it is the stream's current one and how that is known, and when
    // its digest was checked.
    let mut words = image.release.clone();
    if let Some(date) = image.release_date() {
        words.push_str(&format!(" (released {date})"));
    }
    let last = || {
        crate::guest::last_stream_check()
            .map(|record| format!("; last read {}", crate::guest::date_of(record.checked_at)))
            .unwrap_or_default()
    };
    match stream {
        StreamRead::Read => words.push_str(", the latest stable as of just now"),
        StreamRead::Skipped => {
            words.push_str(&format!(
                "; the freshness check was skipped because the connection is metered{}",
                last()
            ));
            if let Some(named) = crate::guest::held_back_by_metering() {
                words.push_str(&format!(
                    "; {named} is newer and not downloaded, so the release here is used"
                ));
            }
        }
        StreamRead::Failed(e) => {
            words.push_str(&format!(
                "; the stable stream could not be read ({}){}",
                e.lines().next().unwrap_or(e),
                last()
            ));
        }
    }
    let size = image
        .bytes
        .or_else(|| std::fs::metadata(image.path()).ok().map(|meta| meta.len()));
    let mut facts: Vec<String> = Vec::new();
    if let Some(bytes) = size {
        facts.push(format!("{} MiB", bytes / (1024 * 1024)));
    }
    if fetched {
        facts.push("downloaded and verified just now".to_string());
    } else if !image.base_is_present() {
        facts.push("downloads when a VM is next made".to_string());
    } else if let Some(date) = image.verified_on() {
        facts.push(format!("verified {date}"));
    }
    if !facts.is_empty() {
        words.push_str(&format!("; {}", facts.join(", ")));
    }
    Some(words)
}

/// Whether a guest image reading is worth a bus event: a new phase, the
/// end, four MiB on, or half a second since the last one published. The
/// bus reaches the GTK thread, and a gigabyte arrives in a great many
/// chunks.
fn fetch_is_news(
    last: &Mutex<Option<(std::time::Instant, taste_core::GuestImageFetch)>>,
    fetch: &taste_core::GuestImageFetch,
) -> bool {
    let mut last = last.lock().unwrap();
    let news = match &*last {
        None => true,
        Some((at, previous)) => {
            previous.phase != fetch.phase
                || fetch.done == fetch.total
                || fetch.done.saturating_sub(previous.done) >= 4 * 1024 * 1024
                || at.elapsed() >= std::time::Duration::from_millis(500)
        }
    };
    if news {
        *last = Some((std::time::Instant::now(), fetch.clone()));
    }
    news
}

/// What an environment made without an issue is called before anyone names
/// it: `e-` and a random slug.
pub const FRESH_ID_PREFIX: &str = "e-";

/// How many draws [`mint_environment_id`] makes before it gives up. At 36⁶
/// slugs, a run of collisions this long means the check is broken, not the
/// dice.
const FRESH_ID_ATTEMPTS: usize = 16;

/// `e-` and whatever `draw` gives, drawn again while `taken` says the id
/// is in use. Separate from [`EnvironmentRegistry::fresh_id`] so a test can
/// load the dice.
pub fn mint_environment_id(
    mut draw: impl FnMut() -> Result<String>,
    taken: impl Fn(&EnvironmentId) -> bool,
) -> Result<EnvironmentId> {
    for _ in 0..FRESH_ID_ATTEMPTS {
        let id = EnvironmentId::parse(format!("{FRESH_ID_PREFIX}{}", draw()?))?;
        if !taken(&id) {
            return Ok(id);
        }
    }
    bail!("{FRESH_ID_ATTEMPTS} environment ids in a row were already taken; nothing was created")
}

#[cfg(test)]
mod tests {
    /// A close's bringing home of the environments' work: all at once, so
    /// the wait is the slowest one's, not their sum; one that does not
    /// answer is held to the bound and said so, and does not hold the rest;
    /// one that fails is named with why; and what each came to is in the
    /// order asked.
    #[tokio::test]
    async fn the_close_brings_each_environment_home_at_once_and_bounded() {
        let id = |slug: &str| super::EnvironmentId::parse(slug).unwrap();
        type Job = Box<dyn FnOnce() -> anyhow::Result<()> + Send>;
        let job = |secs: u64, fails: bool| -> Job {
            Box::new(move || {
                std::thread::sleep(std::time::Duration::from_millis(secs));
                if fails {
                    anyhow::bail!("its VM said no")
                }
                Ok(())
            })
        };
        let started = std::time::Instant::now();
        let came = super::bounded_each(
            vec![
                (id("i-0001"), job(300, false)),
                (id("i-0002"), job(10_000, false)),
                (id("i-0003"), job(300, true)),
                (id("i-0004"), job(300, false)),
            ],
            std::time::Duration::from_secs(1),
        )
        .await;
        let took = started.elapsed();
        assert!(
            took < std::time::Duration::from_millis(2_500),
            "bounded, and at once: {took:?}"
        );
        let ids: Vec<&str> = came.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["i-0001", "i-0002", "i-0003", "i-0004"]);
        assert_eq!(came[0].1, Ok(()));
        assert_eq!(came[1].1, Err("did not answer in 1 s".to_string()));
        assert_eq!(came[2].1, Err("its VM said no".to_string()));
        assert_eq!(came[3].1, Ok(()));
    }

    /// A meter's bucket is a difference between two readings of the same
    /// side, and nothing when either lacks it: a side read again after a
    /// miss is a baseline, not everything since boot.
    #[test]
    fn a_meter_carries_nothing_over_a_side_it_missed() {
        use crate::provision::VmStats;
        let reading = |disk: Option<(u64, u64)>, network: Option<(u64, u64)>, rss| VmStats {
            disk,
            network,
            rss_kib: rss,
            ..VmStats::default()
        };
        let before = reading(Some((1024, 1024)), None, Some(4096));
        let now = reading(Some((1024, 11_264)), Some((1 << 40, 1 << 40)), None);
        // 10 KiB written in two seconds; the network missed last time.
        assert_eq!(meter_rates(&before, &now, 2.0), (5, 0, None));
        let later = reading(None, Some(((1 << 40) + 2048, 1 << 40)), Some(2 << 20));
        assert_eq!(meter_rates(&now, &later, 1.0), (0, 2, Some(2048)));
        // Counters that went backwards — a guest's own numbers — are none.
        assert_eq!(meter_rates(&later, &now, 1.0).1, 0);
    }

    /// `podman stats` read as podman 6.2 prints it under
    /// `CONTAINER_STATS_FORMAT`: every interface's bytes, both ways, and a
    /// line that is not a container's left out.
    #[test]
    fn a_containers_counters_are_read_from_podman_stats() {
        let stdout = concat!(
            r#"{"AvgCPU":0.07,"ContainerID":"fafc14adf6a2","Name":"taste-w-primary-s3","CPU":0.07,"CPUNano":1489895000,"CPUSystemNano":606730000,"SystemNano":1796608790633741759,"MemUsage":28848128,"MemLimit":4294967296,"MemPerc":0.67,"Network":{"eth0":{"RxBytes":14987,"RxDropped":0,"RxErrors":0,"RxPackets":92,"TxBytes":4614,"TxDropped":0,"TxErrors":0,"TxPackets":40},"eth1":{"RxBytes":1,"TxBytes":2}},"BlockInput":0,"BlockOutput":0,"PIDs":23,"UpTime":1489895000,"Duration":1489895000}"#,
            "\n",
            "Error: something else\n",
            r#"{"Name":"taste-w-primary","CPUNano":5,"MemUsage":1048576}"#,
            "\n",
        );
        assert_eq!(
            parse_container_stats(stdout),
            vec![
                (
                    "taste-w-primary-s3".to_string(),
                    ContainerCounters {
                        cpu_ns: 1_489_895_000,
                        memory: 28_848_128,
                        network: 14_987 + 4_614 + 3,
                    }
                ),
                (
                    "taste-w-primary".to_string(),
                    ContainerCounters {
                        cpu_ns: 5,
                        memory: 1_048_576,
                        network: 0,
                    }
                ),
            ]
        );
    }

    /// A container's CPU is in hundredths of one CPU, so a build on three
    /// of them reads 300 whatever the VM's size.
    #[test]
    fn a_containers_cpu_is_counted_in_cpus() {
        let before = ContainerCounters {
            cpu_ns: 1_000_000_000,
            memory: 0,
            network: 1024,
        };
        let now = ContainerCounters {
            cpu_ns: 16_000_000_000,
            memory: 512 * 1024 * 1024,
            network: 1024 + 50 * 1024,
        };
        // Fifteen CPU-seconds in five: three CPUs.
        assert_eq!(container_rates(&before, &now, 5.0), (300, 512, 10));
    }

    /// A fresh id is `e-` and a slug, drawn again past every one already
    /// taken, and a run of collisions ends in a refusal rather than a loop.
    #[test]
    fn a_fresh_id_draws_again_past_one_taken() {
        use super::{mint_environment_id, EnvironmentId};
        let mut dice = ["aaaaaa", "aaaaaa", "bbbbbb"].into_iter();
        let taken = EnvironmentId::parse("e-aaaaaa").unwrap();
        let id = mint_environment_id(|| Ok(dice.next().unwrap().to_string()), |id| *id == taken)
            .unwrap();
        assert_eq!(id.as_str(), "e-bbbbbb");
        let stuck = mint_environment_id(|| Ok("aaaaaa".to_string()), |id| *id == taken);
        assert!(stuck.unwrap_err().to_string().contains("already taken"));
    }

    /// The registry's own draw gives the documented shape.
    #[test]
    fn the_registry_mints_ids_in_the_vms_scheme() {
        let workspace = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let registry = super::EnvironmentRegistry::new_for_tests(
            workspace.path(),
            super::EventBus::new(),
            super::ExecContext::host_unsandboxed_for_tests(),
            state.path(),
        );
        let id = registry.fresh_id().unwrap();
        let slug = id.as_str().strip_prefix("e-").unwrap();
        assert_eq!(slug.len(), crate::provision::NAME_ENTROPY);
        assert!(slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()));
    }

    /// The startup page says why the stream was not read.
    #[test]
    fn a_skipped_freshness_check_says_why() {
        let words = super::guest_image_words(&super::StreamRead::Skipped, false).unwrap();
        assert!(
            words.contains("the freshness check was skipped because the connection is metered"),
            "{words}"
        );
        let read = super::guest_image_words(&super::StreamRead::Read, false).unwrap();
        assert!(read.contains("the latest stable as of just now"), "{read}");
    }

    #[test]
    fn a_console_line_keeps_its_colours_and_loses_the_rest() {
        let raw = "\u{1b}[2K\u{1b}[0;32m  OK  \u{1b}[0m] Reached target \u{1b}]0;x\u{7}\u{1b}[0;1;39mMulti-User System\u{1b}[0m.\r";
        assert_eq!(
            super::clean_console_line(raw),
            "\u{1b}[0;32m  OK  \u{1b}[0m] Reached target \u{1b}[0;1;39mMulti-User System\u{1b}[0m."
        );
        assert_eq!(super::clean_console_line("plain\ttabbed"), "plain\ttabbed");
    }

    /// A console is read a bounded chunk at a time, and one past its cap
    /// is emptied — read as rewritten, a position below the cursor — so a
    /// guest that writes without end fills neither memory nor the disk.
    #[test]
    fn a_console_is_read_in_chunks_and_emptied_past_its_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vm.serial.log");
        assert!(super::read_console_from(&path, 0).unwrap().is_none());
        let chunk = super::CONSOLE_CHUNK as usize;
        std::fs::write(&path, vec![b'a'; chunk + 10]).unwrap();
        let (next, bytes) = super::read_console_from(&path, 0).unwrap().unwrap();
        assert_eq!((next, bytes.len()), (chunk as u64, chunk));
        let (next, bytes) = super::read_console_from(&path, next).unwrap().unwrap();
        assert_eq!((next, bytes.len()), (chunk as u64 + 10, 10));
        // Past the cap: emptied in place, and the cursor told to go back.
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(crate::provision::SERIAL_LOG_CAP + 1).unwrap();
        let (back, bytes) = super::read_console_from(&path, next).unwrap().unwrap();
        assert!(back < next && bytes.is_empty(), "{back}");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    }

    use super::*;

    /// A pin to a VM this launch is not telling the story of gives way to
    /// the VM that is; the VM the containers resolved onto, and the one the
    /// checkout is in, come first.
    #[test]
    fn the_story_followed_is_the_vm_being_brought_up() {
        let s = |d: &str| Some(d.to_string());
        // The pinned VM is gone; a new one is being made and logged.
        assert_eq!(story_domain(None, None, s("old"), &["new"]), s("new"));
        // The pinned VM is the one coming up.
        assert_eq!(
            story_domain(None, None, s("old"), &["old", "other"]),
            s("old")
        );
        // Nothing told yet: the pin is all there is.
        assert_eq!(story_domain(None, None, s("old"), &[]), s("old"));
        assert_eq!(story_domain(None, s("new"), s("old"), &["old"]), s("new"));
        assert_eq!(story_domain(s("here"), s("new"), s("old"), &[]), s("here"));
        assert_eq!(story_domain(None, None, None, &["a", "b"]), None);
    }

    /// A checkout's stashes cross a move: bundled out of the old checkout,
    /// fetched into the peer (where the old copy's look finds them), and
    /// put back in the new checkout as stashes, in their order, with their
    /// messages.
    #[test]
    fn a_moves_stashes_come_with_it() {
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
        let old = dir.path().join("old");
        std::fs::create_dir_all(&old).unwrap();
        git(&old, &["init", "-q", "-b", "main"]);
        std::fs::write(old.join("f.txt"), "base\n").unwrap();
        git(&old, &["add", "f.txt"]);
        git(&old, &["commit", "-q", "-m", "base"]);
        let peer = dir.path().join("peer");
        git(dir.path(), &["clone", "-q", old.to_str().unwrap(), "peer"]);
        std::fs::write(old.join("f.txt"), "first\n").unwrap();
        git(&old, &["stash", "push", "-q", "-m", "the first"]);
        std::fs::write(old.join("f.txt"), "second\n").unwrap();
        git(&old, &["stash", "push", "-q", "-m", "the second"]);

        let files = Files::Local;
        let env_dir = dir.path().join("env");
        let bundle = carry_stashes_out(&files, &old, &peer, &env_dir, "i-0001", "vm-a")
            .unwrap()
            .expect("two stashes");
        // The peer has them, so the old copy's look finds nothing missing.
        let carried = git(
            &peer,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/taste/carried-stashes/",
            ],
        );
        assert_eq!(carried.lines().count(), 2, "{carried}");

        let new = dir.path().join("new");
        git(dir.path(), &["clone", "-q", peer.to_str().unwrap(), "new"]);
        carry_stashes_in(&files, &new, &bundle).unwrap();
        assert_eq!(
            git(&new, &["stash", "list", "--format=%gs"]),
            "On main: the second\nOn main: the first"
        );
        git(&new, &["stash", "pop", "-q"]);
        assert_eq!(
            std::fs::read_to_string(new.join("f.txt")).unwrap(),
            "second\n"
        );
        assert!(!new.join(".git/taste-stashes.bundle").exists());

        // None: nothing to carry.
        let clean = dir.path().join("clean");
        git(
            dir.path(),
            &["clone", "-q", peer.to_str().unwrap(), "clean"],
        );
        assert!(
            carry_stashes_out(&files, &clean, &peer, &env_dir, "i-0001", "vm-b")
                .unwrap()
                .is_none()
        );
    }

    /// A checkout is built beside its place and moved in whole; a leftover
    /// half-build is cleared; a repository with no ref in it, left where
    /// a checkout belongs, is set aside and never deleted; a real one is
    /// left where it is.
    #[test]
    fn a_checkout_takes_its_place_whole_and_a_partial_one_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::Local;
        let path = dir.path().join("i-0001");
        let staging = staging_path(&path);
        assert_eq!(staging, dir.path().join("i-0001.placing"));

        // A leftover half-build is cleared before the next one.
        std::fs::create_dir_all(staging.join("junk")).unwrap();
        clear_staging(&files, &staging).unwrap();
        assert!(!staging.exists());

        // An unfinished placement in the old way: `git init`, nothing more.
        run_git(dir.path(), &["init", "-q", &path.display().to_string()]);
        assert!(set_aside_partial(&files, &path).unwrap());
        assert!(!path.exists());
        let aside: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            aside.iter().any(|name| name.starts_with("i-0001.partial-")),
            "{aside:?}"
        );

        // Built in staging, with a commit, and put in place.
        run_git(dir.path(), &["init", "-q", &staging.display().to_string()]);
        run_git(&staging, &["commit", "-q", "--allow-empty", "-m", "first"]);
        harden_checkout(&files, &staging);
        put_in_place(&files, &staging, &path).unwrap();
        assert!(path.join(".git").exists() && !staging.exists());
        assert_eq!(run_git(&path, &["config", "core.fsync"]), "committed");
        assert_eq!(run_git(&path, &["config", "core.fsyncMethod"]), "batch");
        // A checkout with refs is the checkout: left where it is.
        assert!(!set_aside_partial(&files, &path).unwrap());
        assert!(path.join(".git").exists());
    }

    /// A checkout is made in the object format of the repository it is
    /// seeded from, so a SHA-256 folder's history crosses whole and stays
    /// SHA-256: the commands `place_primary` and `place_in_vm` run in the
    /// VM, run here by the local files service, which is the keeper's shape
    /// with the VM taken out, and the seed pushed over a path rather than
    /// the VM's ssh.
    #[test]
    fn a_checkout_is_made_in_the_object_format_of_its_folder() {
        for format in ["sha1", "sha256"] {
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("folder");
            std::fs::create_dir_all(&folder).unwrap();
            run_git(
                &folder,
                &["init", "-q", &format!("--object-format={format}")],
            );
            commit(&folder, "base");
            let host = taste_git::GitWorkspace::discover(&folder).unwrap();
            let branch = host.branch_name().unwrap();
            let read = host.git().object_format().unwrap();
            assert_eq!(read, format);

            let files = Files::Local;
            let staging = staging_path(&dir.path().join("primary"));
            let [init, accept] = fresh_checkout_commands(&staging, &branch, &read);
            let ran = files.exec(dir.path(), &init).unwrap();
            assert!(ran.success(), "{}", ran.stderr_utf8());
            let ran = files.exec(&staging, &accept).unwrap();
            assert!(ran.success(), "{}", ran.stderr_utf8());
            let mut push = vec!["push", "-q", staging.to_str().unwrap()];
            push.extend(crate::peer::PRIMARY_SEED_REFSPECS);
            run_git(&folder, &push);

            assert_eq!(
                run_git(&staging, &["rev-parse", "--show-object-format"]),
                format
            );
            assert_eq!(
                run_git(&staging, &["rev-parse", "HEAD"]),
                run_git(&folder, &["rev-parse", "HEAD"]),
                "{format}"
            );
            assert!(staging.join("base").exists(), "the branch checked out");
        }
    }
    use std::os::unix::fs::PermissionsExt;

    /// Personal's own request for a rebuild records that it asked, as an
    /// agent environment's does; and while a rebuild is under way, the
    /// clock that nudges the agent says nothing — which once queued "your
    /// image is out of date" for an agent stopped by the rebuild it had
    /// asked for (2026-10-06).
    #[test]
    fn a_gone_environments_move_is_forgotten() {
        let workspace = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let events = EventBus::new();
        let seen = events.subscribe();
        let registry = EnvironmentRegistry::new_for_tests(
            workspace.path(),
            events.clone(),
            ExecContext::host_unsandboxed_for_tests(),
            state.path(),
        );
        // A move that failed, and is due to be tried again, of an
        // environment destroyed since: its record is all that is left.
        let gone = EnvironmentId::parse("i-b0do6j").unwrap();
        let mut failed = crate::migration::Migration::new("vm", "44", "45", 0);
        failed.failed_at = Some(1);
        failed.write(&registry.env_dir(&gone)).unwrap();
        registry
            .migrations
            .lock()
            .unwrap()
            .insert(gone.clone(), failed);
        registry.tick_migrations_with(None);
        assert!(registry.migration_of(&gone).is_none(), "forgotten");
        assert!(
            !registry.env_dir(&gone).exists(),
            "and the directory its record had made again is gone"
        );
        while let Ok(event) = seen.try_recv() {
            assert!(
                !matches!(
                    event,
                    Event::MigrationNotice { .. } | Event::MoveFailed { .. } | Event::Toast(_)
                ),
                "nobody is told about a move of nothing: {event:?}"
            );
        }
    }

    #[test]
    fn a_rebuild_under_way_is_not_nudged_about() {
        let workspace = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let events = EventBus::new();
        let seen = events.subscribe();
        let registry = EnvironmentRegistry::new_for_tests(
            workspace.path(),
            events.clone(),
            ExecContext::host_unsandboxed_for_tests(),
            state.path(),
        );
        let primary = EnvironmentId::primary();
        let pending =
            crate::migration::Migration::packages("vm", "44", "package updates are available", 0);
        registry
            .migrations
            .lock()
            .unwrap()
            .insert(primary.clone(), pending);
        // Under way already, so the request starts nothing here.
        registry
            .relocations_in_flight
            .lock()
            .unwrap()
            .insert(primary.clone());
        registry.request_migration(&primary).unwrap();
        assert!(
            registry
                .migration_of(&primary)
                .unwrap()
                .requested_at
                .is_some(),
            "Personal's request is recorded"
        );
        // One nobody asked for, twenty minutes old: due a nudge, and
        // nothing is said while it runs; once it is not under way, the
        // nudge is said.
        let now = now_secs();
        let mut unasked = crate::migration::Migration::packages(
            "vm",
            "44",
            "package updates are available",
            now - 20 * 60,
        );
        unasked.requested_at = None;
        registry
            .migrations
            .lock()
            .unwrap()
            .insert(primary.clone(), unasked);
        let nudged = |seen: &async_channel::Receiver<Event>| {
            let mut said = false;
            while let Ok(event) = seen.try_recv() {
                said |= matches!(event, Event::MigrationNotice { .. });
            }
            said
        };
        let _ = nudged(&seen);
        registry.tick_migrations();
        assert!(!nudged(&seen), "nothing said about a rebuild under way");
        registry
            .relocations_in_flight
            .lock()
            .unwrap()
            .remove(&primary);
        registry.tick_migrations();
        assert!(nudged(&seen), "and the nudge is said once it is not");
    }

    /// On a metered connection a due nudge is held, and the person is told
    /// so in that environment's chat, once; off it, the nudge goes.
    #[test]
    fn a_metered_connection_holds_the_nudge_and_says_so_once() {
        let fixture = Fixture::new();
        let registry = fixture.registry();
        let seen = registry.events.subscribe();
        let primary = EnvironmentId::primary();
        let now = now_secs();
        let mut due = crate::migration::Migration::packages(
            "vm",
            "44",
            "package updates are available",
            now - 20 * 60,
        );
        due.requested_at = None;
        registry
            .migrations
            .lock()
            .unwrap()
            .insert(primary.clone(), due);
        let heard = |seen: &async_channel::Receiver<Event>| {
            let (mut nudges, mut notes) = (0, Vec::new());
            while let Ok(event) = seen.try_recv() {
                match event {
                    Event::MigrationNotice { .. } => nudges += 1,
                    Event::ChatNotice { env, key, text } => {
                        assert_eq!(env, EnvironmentId::primary());
                        assert_eq!(key.as_deref(), Some("metered-migration"));
                        notes.push(text);
                    }
                    _ => {}
                }
            }
            (nudges, notes)
        };
        let _ = heard(&seen);

        registry.tick_migrations_with(Some(Hold::Metered));
        registry.tick_migrations_with(Some(Hold::Metered));
        let (nudges, notes) = heard(&seen);
        assert_eq!(nudges, 0, "nothing asked of the agent while metered");
        assert_eq!(notes.len(), 1, "said once: {notes:?}");
        assert!(notes[0].contains("metered"), "{}", notes[0]);
        assert!(notes[0].contains("package updates"), "{}", notes[0]);

        registry.tick_migrations_with(None);
        let (nudges, notes) = heard(&seen);
        assert_eq!(nudges, 1, "asked once the connection is not metered");
        assert!(notes.is_empty());
    }

    /// A move held by a metered connection past its two hours is not forced
    /// the moment the connection frees: the agent is nudged first, and the
    /// force waits half an hour beyond that nudge.
    #[test]
    fn a_move_held_past_its_force_is_nudged_first() {
        let fixture = Fixture::new();
        let registry = fixture.registry();
        let seen = registry.events.subscribe();
        let primary = EnvironmentId::primary();
        let now = now_secs();
        let mut overdue = crate::migration::Migration::packages(
            "vm",
            "44",
            "package updates are available",
            now - 3 * 60 * 60,
        );
        overdue.requested_at = None;
        overdue.last_nudge = Some(now - 5 * 60);
        registry
            .migrations
            .lock()
            .unwrap()
            .insert(primary.clone(), overdue);
        let _ = seen.try_recv();

        registry.tick_migrations_with(Some(Hold::Metered));
        registry.tick_migrations_with(None);
        let mut nudged = false;
        while let Ok(event) = seen.try_recv() {
            nudged |= matches!(
                event,
                Event::MigrationNotice {
                    audience: taste_core::MigrationAudience::Agent,
                    ..
                }
            );
        }
        assert!(nudged, "the agent is told first");
        let after = registry.migration_of(&primary).unwrap();
        assert!(!after.held_metered);
        assert!(
            after.forced_at() >= now + crate::migration::AFTER_METERED.as_secs(),
            "and the force waits half an hour past it"
        );
        assert!(
            registry.relocations_in_flight.lock().unwrap().is_empty(),
            "nothing was forced"
        );
    }

    /// The placement file is what tells a restored environment its
    /// checkout is in a VM; without it, the clone is the checkout.
    #[test]
    fn a_placed_environment_is_restored_as_remote_and_an_unplaced_one_as_local() {
        let fixture = Fixture::new();
        let registry = fixture.registry();
        let id = env("i-0001");
        let dir = registry.env_dir(&id);
        std::fs::create_dir_all(&dir).unwrap();
        let local = registry.identity_on_disk(&id);
        assert!(local.checkout.is_local());
        assert_eq!(local.peer, registry.env_repo(&id));

        Placement {
            vm: "taste-799f-k7m2qx".into(),
            path: PathBuf::from("/var/home/core/taste/799f/i-0001"),
        }
        .write(&dir)
        .unwrap();
        assert_eq!(
            Placement::read(&dir),
            Some(Placement {
                vm: "taste-799f-k7m2qx".into(),
                path: PathBuf::from("/var/home/core/taste/799f/i-0001"),
            })
        );
        let remote = registry.identity_on_disk(&id);
        assert_eq!(remote.checkout.vm(), Some("taste-799f-k7m2qx"));
        assert_eq!(
            remote.checkout.path(),
            Path::new("/var/home/core/taste/799f/i-0001")
        );
        assert_eq!(remote.peer, registry.env_repo(&id), "the clone is the peer");
        // Adopted, it refuses file reads by name until its keeper is
        // connected — never reads the VM path off this host.
        let supervisor = registry.adopt_identity(remote);
        let err = supervisor
            .files()
            .read(Path::new("/var/home/core/taste/799f/i-0001/x"))
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotConnected);
        assert!(err.to_string().contains("taste-799f-k7m2qx"), "{err}");
    }

    /// A VM resolved for the workspace never becomes a local checkout's
    /// substrate: the primary's container would be started in the VM with
    /// a host bind that does not exist there. Caught after the batch that
    /// auto-provisioned every workspace had already pointed every
    /// supervisor at the VM.
    #[test]
    fn a_workspaces_vm_does_not_reach_a_local_checkout() {
        let fixture = Fixture::new();
        let registry = fixture.registry();
        let vm = crate::provision::Vm {
            domain: "taste-799f-k7m2qx".into(),
            ssh: crate::provision::SshAddr::Loopback(40022),
            workspace_root: fixture.workspace.path().to_path_buf(),
            state: crate::provision::VmState::Running,
            cloud: None,
        };
        let facts = crate::provision::VmFacts {
            running: true,
            cpus: 2,
            memory_mib: 4096,
            disk_ceiling_gib: 64,
            host_storage_bytes: None,
        };
        registry.set_substrate(Arc::new(Substrate::vm(&vm, facts, false)));
        // The workspace knows its VM...
        assert_eq!(registry.substrate().connection(), Some("taste-799f-k7m2qx"));
        // ...and the primary, a checkout still on this host, has nowhere
        // to run until it is placed there: no host rung. Its refusal names
        // the folder and the VM, and nothing it composes reaches the host.
        let primary = registry.primary();
        assert!(!primary.substrate().can_host(&primary.checkout()));
        let refusal = primary.substrate().refusal(&primary.checkout());
        assert!(refusal.contains("taste-799f-k7m2qx"), "{refusal}");
        let (_, args) = primary.exec().podman_target().argv(["ps"]);
        assert_eq!(args[0], "-c");
        // A new environment of a workspace with a VM is placed IN a VM of
        // the pool — which this test has none of (no runtime, no VMs),
        // so creation fails at placement, saying so, and leaves no
        // half-made environment behind for a retry to trip on.
        let refused = match registry.create(env("review")) {
            Ok(_) => panic!("a workspace with a VM must not make a local checkout"),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            refused.contains("placing environment review in a VM"),
            "{refused}"
        );
        assert!(registry.get(&env("review")).is_none());
        assert!(!registry.env_dir(&env("review")).exists());
    }

    /// What a destroy left behind is named, because nothing can name it
    /// later.
    #[test]
    fn leftovers_are_named_in_the_words_both_surfaces_use() {
        let mut report = DestroyReport::default();
        assert_eq!(report.leftovers_clause(), "", "silence when there are none");

        report.kept_volumes.push("taste-env-ws-i-0001-home".into());
        assert_eq!(
            report.leftovers_clause(),
            " · 1 volume could not be removed (taste-env-ws-i-0001-home)"
        );

        report.kept_volumes.push("taste-env-ws-i-0001-cargo".into());
        assert_eq!(
            report.leftovers_clause(),
            " · 2 volumes could not be removed \
             (taste-env-ws-i-0001-home, taste-env-ws-i-0001-cargo)"
        );

        report.kept_clone = Some(PathBuf::from("/state/ws/i-0001"));
        assert_eq!(
            report.leftovers_clause(),
            " · 2 volumes could not be removed \
             (taste-env-ws-i-0001-home, taste-env-ws-i-0001-cargo) \
             · the clone is still at /state/ws/i-0001"
        );
    }

    struct Fixture {
        workspace: tempfile::TempDir,
        state: tempfile::TempDir,
    }

    impl Fixture {
        /// A workspace that is a real git repository with one commit — the
        /// main checkout an environment clones from.
        fn new() -> Self {
            let workspace = tempfile::tempdir().unwrap();
            run_git(workspace.path(), &["init", "-q"]);
            commit(workspace.path(), "base");
            Self {
                workspace,
                state: tempfile::tempdir().unwrap(),
            }
        }

        fn registry(&self) -> Arc<EnvironmentRegistry> {
            EnvironmentRegistry::new_for_tests(
                self.workspace.path(),
                EventBus::new(),
                ExecContext::host_unsandboxed_for_tests(),
                self.state.path(),
            )
        }
    }

    /// `git` in `dir`, as the IDE runs it, what it printed trimmed; a
    /// commit made here is by `Test`.
    fn run_git(dir: &Path, args: &[&str]) -> String {
        taste_git::cli::Git::exactly(dir, None)
            .author("Test", "test@example.invalid")
            .text(args)
            .unwrap()
    }

    /// A file named `name`, holding its name, committed on what the
    /// working tree at `root` has checked out.
    fn commit(root: &Path, name: &str) {
        std::fs::write(root.join(name), name).unwrap();
        run_git(root, &["add", name]);
        run_git(root, &["commit", "-q", "-m", name]);
    }

    fn env(slug: &str) -> EnvironmentId {
        EnvironmentId::parse(slug).unwrap()
    }

    #[test]
    fn the_primary_exists_from_the_start_and_is_the_main_checkout() {
        let fixture = Fixture::new();
        let registry = fixture.registry();
        let primary = registry.primary();
        assert!(primary.id().is_primary());
        assert_eq!(primary.checkout().path(), fixture.workspace.path());
        assert_eq!(primary.peer(), fixture.workspace.path());
        assert_eq!(registry.ids(), vec![EnvironmentId::primary()]);
    }

    #[tokio::test]
    async fn the_primary_is_never_created_or_destroyed() {
        let fixture = Fixture::new();
        let registry = fixture.registry();
        assert!(registry.create(EnvironmentId::primary()).is_err());
        assert!(registry.destroy(&EnvironmentId::primary()).await.is_err());
    }

    #[test]
    fn create_clones_the_main_checkout_and_supervises_the_clone() {
        let fixture = Fixture::new();
        let registry = fixture.registry();

        let review = registry.create(env("review")).unwrap();
        assert_eq!(review.checkout().path(), registry.env_repo(&env("review")));
        assert_eq!(review.peer(), review.checkout().path());
        assert!(
            review.checkout().path().join("base").is_file(),
            "checked out"
        );
        assert!(review.checkout().path().join(".git").exists());
        assert_eq!(review.workspace_root(), fixture.workspace.path());

        // It is in the fleet, after the primary, with its own container.
        assert_eq!(
            registry.ids(),
            vec![EnvironmentId::primary(), env("review")]
        );
        assert_ne!(review.container_name(), registry.primary().container_name());

        // Creating it twice is an error, not a silent re-clone.
        assert!(registry.create(env("review")).is_err());
    }

    /// Being made, an environment is announced from its first stage as
    /// starting — a row and a startup page before there is a supervisor to
    /// ask — and nothing of that is left once it exists or has failed.
    #[test]
    fn an_environment_being_made_says_so_from_its_first_stage() {
        let fixture = Fixture::new();
        let events = EventBus::new();
        let rx = events.subscribe();
        let registry = EnvironmentRegistry::new_for_tests(
            fixture.workspace.path(),
            events,
            ExecContext::host_unsandboxed_for_tests(),
            fixture.state.path(),
        );
        registry.create(env("review")).unwrap();
        let first = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|event| match event {
                Event::DevcontainerState { env: id, state } if id == env("review") => Some(state),
                _ => None,
            })
            .expect("a state for the environment being made");
        assert!(
            matches!(
                first,
                taste_core::event::DevcontainerStateEvent::Preparing { .. }
            ),
            "{first:?}"
        );
        assert!(
            registry.creating().is_empty(),
            "made, so no longer being made"
        );

        // A failed one ends on its failure, and leaves no row behind.
        let failed = registry.create(env("review"));
        assert!(failed.is_err());
        assert!(registry.creating().is_empty());
    }

    /// Configuration that exists only uncommitted in Personal reaches a new
    /// environment, whose clone of the commit has none of it.
    #[test]
    fn a_new_environment_takes_personals_uncommitted_config() {
        let fixture = Fixture::new();
        let root = fixture.workspace.path();
        std::fs::create_dir_all(root.join(".devcontainer")).unwrap();
        std::fs::write(
            root.join(".devcontainer/devcontainer.json"),
            r#"{"image": "fedora"}"#,
        )
        .unwrap();
        std::fs::write(root.join("Taskfile.yml"), "version: '3'\n").unwrap();
        std::fs::write(root.join(".editorconfig"), "root = true\n").unwrap();
        let registry = fixture.registry();

        let review = registry.create(env("review")).unwrap();

        let checkout = review.checkout().path().to_path_buf();
        assert!(checkout.join(".devcontainer/devcontainer.json").is_file());
        assert!(checkout.join("Taskfile.yml").is_file());
        assert!(checkout.join(".editorconfig").is_file());
        assert_eq!(review.state(), SupervisorState::ConfigDetected);
    }

    /// A new environment has no container yet, so it is in safe mode — even
    /// when the IDE (and this suite) is itself running inside one. The
    /// self-hosting shortcut belongs to the primary environment alone; a
    /// clone that claimed it would send agent commands into the IDE's own
    /// container, against a checkout that is not mounted there.
    #[test]
    fn a_new_environment_starts_in_safe_mode_even_when_self_hosting() {
        let fixture = Fixture::new();
        let registry = fixture.registry();
        let review = registry.create(env("review")).unwrap();
        assert!(
            !review.exec().is_container(),
            "a clone with no container of its own is in safe mode"
        );
        assert!(!review.exec().is_inside_container());
    }

    /// Sockets follow the registry, so the registry has to say when an
    /// environment appears or goes — for a fresh clone and a restored one
    /// alike. An environment nobody announced is an environment no agent
    /// can reach.
    #[tokio::test]
    async fn appearing_and_disappearing_are_announced() {
        let fixture = Fixture::new();
        let registry = fixture.registry();
        let events = registry.events.subscribe();
        registry.create(env("review")).unwrap();
        let created = loop {
            match events.recv().await.unwrap() {
                Event::EnvironmentCreated { env: id } => break id,
                _ => continue, // the stages of its making, on the way up
            }
        };
        assert_eq!(created, env("review"));

        registry.destroy(&env("review")).await.unwrap();
        let removal = loop {
            match events.recv().await.unwrap() {
                Event::EnvironmentRemoved { env: id } => break id,
                _ => continue, // stop/volume churn on the way down
            }
        };
        assert_eq!(removal, env("review"));
        // Once, and once only. That event IS the app's forget fan-out — the
        // window's arm for it drops the chat, the editor's stowed tabs and
        // the console's caches — and it is where the panel's Destroy button
        // and the coordinator's `environment_destroy` both arrive, neither
        // of them forgetting anything itself. A second publish here would
        // be a second fan-out (i-0022).
        let mut again = 0;
        while let Ok(event) = events.try_recv() {
            if matches!(&event, Event::EnvironmentRemoved { env: id } if *id == env("review")) {
                again += 1;
            }
        }
        assert_eq!(again, 0, "one EnvironmentRemoved per destroy, no more");

        // A restart that finds a clone on disk announces it the same way:
        // a restored environment needs its socket as much as a new one.
        registry.create(env("later")).unwrap();
        let restarted = fixture.registry();
        let restored_events = restarted.events.subscribe();
        let seen = restarted.reconcile().await;
        assert_eq!(seen.restored, vec![env("later")]);
        // Past the primary's own words about what reconcile is doing for
        // it (`Preparing`), which come first.
        let announced = loop {
            match restored_events.recv().await.unwrap() {
                Event::EnvironmentCreated { env: id } => break id,
                _ => continue,
            }
        };
        assert_eq!(announced, env("later"));
    }

    /// The budget is what the *agents* spend, so the sum runs over their
    /// environments and not over the user's own checkout — folding the
    /// primary's `target/` into it would refuse every start forever, for a
    /// reason no agent could act on. And before anything has been walked the
    /// sum says so: zero used, two unmeasured, and nothing refused.
    #[tokio::test]
    async fn the_disk_budget_sums_the_agents_environments_and_not_the_users() {
        let fixture = Fixture::new();
        let registry = fixture.registry();
        registry.create(env("one")).unwrap();
        registry.create(env("two")).unwrap();

        let before = registry.disk_budget();
        assert_eq!(
            before.budget_bytes,
            environment::MAX_ORCHESTRATED_DISK_BYTES
        );
        assert_eq!((before.measured, before.unmeasured), (0, 2));
        assert_eq!(before.used_bytes, 0);
        assert!(
            !before.spent(),
            "a workspace nobody has measured refuses nothing: {before:?}"
        );

        registry.measure_disk().await;
        let after = registry.disk_budget();
        assert_eq!(
            (after.measured, after.unmeasured),
            (2, 0),
            "the primary is in neither count: {after:?}"
        );
        assert!(after.used_bytes > 0, "two clones are not free: {after:?}");
        assert!(!after.spent());
        assert_eq!(
            after.remaining_bytes(),
            after.budget_bytes - after.used_bytes
        );
        assert!(
            registry.primary().measured_disk().is_none(),
            "the user's own checkout is never walked for this"
        );
    }

    /// The ceiling, in the unit David gave it. A partial sum that has
    /// already crossed it has crossed it — an environment nobody has walked
    /// yet can only add — so the refusal stands while the measurements are
    /// still coming in.
    #[test]
    fn the_disk_budget_is_spent_when_the_measured_clones_reach_the_ceiling() {
        let fixture = Fixture::new();
        let registry = fixture.registry();
        let one = registry.create(env("one")).unwrap();
        registry.create(env("two")).unwrap();

        one.set_disk_for_tests(environment::MAX_ORCHESTRATED_DISK_BYTES);
        let budget = registry.disk_budget();
        assert!(budget.spent(), "{budget:?}");
        assert_eq!(budget.remaining_bytes(), 0);
        assert_eq!(
            (budget.measured, budget.unmeasured),
            (1, 1),
            "and the unwalked one can only add to it: {budget:?}"
        );
    }

    /// The third ceiling, and the only one that reads the machine rather
    /// than this workspace: the volume asked about is the environments'
    /// own, because that is where a clone lands, and the user's checkout
    /// may be on another disk entirely.
    #[test]
    fn the_floor_is_read_from_the_volume_the_clones_are_written_to() {
        let fixture = Fixture::new();
        let free = fixture.registry().free_disk();
        assert_eq!(free.floor_bytes, environment::MIN_FREE_DISK_BYTES);
        assert!(
            free.volume.starts_with(fixture.state.path()),
            "the environments' own volume, not the workspace's: {free:?}"
        );
        assert!(
            free.free_bytes.is_some(),
            "and the kernel answers for it before any clone exists: {free:?}"
        );
    }

    /// What the gates ask of it. A byte under the floor is under it; the
    /// floor exactly met is not; and an unanswerable `statvfs` refuses
    /// nothing, which is the same posture the budget takes towards an
    /// unmeasured workspace — a ceiling enforced on a number nobody has
    /// would refuse for a reason nobody could check.
    #[test]
    fn the_floor_binds_by_a_byte_and_never_binds_on_a_number_nobody_has() {
        let fixture = Fixture::new();
        let registry = fixture.registry();

        registry.set_free_disk_for_tests(Some(environment::MIN_FREE_DISK_BYTES - 1));
        let free = registry.free_disk();
        assert!(free.below_floor(), "{free:?}");
        assert_eq!(free.shortfall_bytes(), 1);

        registry.set_free_disk_for_tests(Some(environment::MIN_FREE_DISK_BYTES));
        let free = registry.free_disk();
        assert!(
            !free.below_floor(),
            "the floor is met, not breached: {free:?}"
        );
        assert_eq!(free.shortfall_bytes(), 0);

        registry.set_free_disk_for_tests(None);
        let free = registry.free_disk();
        assert!(!free.below_floor(), "unknown is not refused: {free:?}");
        assert_eq!(free.shortfall_bytes(), 0);
    }

    /// The clone directory is the inventory of record: an IDE restart picks
    /// the environments back up without consulting any state file.
    #[tokio::test]
    async fn reconcile_restores_environments_from_their_clones() {
        let fixture = Fixture::new();
        fixture.registry().create(env("review")).unwrap();

        let restarted = fixture.registry();
        assert_eq!(restarted.ids(), vec![EnvironmentId::primary()]);
        let report = restarted.reconcile().await;
        assert_eq!(report.restored, vec![env("review")]);
        assert!(restarted.get(&env("review")).is_some());
    }

    /// The destroy contract: enumerate first, warn with what was found,
    /// and only then remove.
    #[tokio::test]
    async fn destroy_reports_work_the_main_checkout_has_never_seen() {
        let fixture = Fixture::new();
        let registry = fixture.registry();
        let review = registry.create(env("review")).unwrap();

        commit(review.peer(), "unreviewed-work");
        std::fs::write(review.checkout().path().join("scratch.txt"), "wip").unwrap();

        let report = registry.destroy(&env("review")).await.unwrap();
        assert!(report.had_unsaved_work());
        assert_eq!(report.unpublished.len(), 1, "{report:?}");
        assert_eq!(report.unpublished[0].summary, "unreviewed-work");
        assert!(report.dirty_files >= 1);

        assert!(report.removed_clone.is_some());
        assert!(!registry.env_dir(&env("review")).exists());
        assert!(registry.get(&env("review")).is_none());
    }

    /// A clone that will not delete does not keep the environment alive.
    ///
    /// `remove_dir_all` is not atomic, and it used to be the one `?`
    /// between the world changing and anyone hearing about it: a failure
    /// there left the supervisor in the map and `EnvironmentRemoved`
    /// unpublished, so the panes stayed aimed at a directory that was
    /// already mostly gone.
    #[tokio::test]
    async fn a_clone_that_will_not_delete_still_forgets_the_environment() {
        let fixture = Fixture::new();
        let registry = fixture.registry();
        registry.create(env("stuck")).unwrap();

        // A directory whose contents cannot be unlinked: removing a file
        // needs write permission on the directory holding it, and this one
        // has none. Root ignores that, so the assertions below stand down
        // rather than lie when the tests run as root.
        let locked = registry.env_dir(&env("stuck")).join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("held"), "x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();

        let report = registry.destroy(&env("stuck")).await;
        // Put it back first, so the tempdir can clean up whatever happened.
        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700));

        let report = report.expect("a clone that will not delete is not a failed destroy");
        let Some(kept) = report.kept_clone.as_ref() else {
            return; // running as root; the removal succeeded after all
        };
        assert_eq!(kept, &registry.env_dir(&env("stuck")));
        assert!(report.removed_clone.is_none());
        assert!(
            report.leftovers_clause().contains("the clone is still at"),
            "{}",
            report.leftovers_clause()
        );
        // The invariant this test exists for: the registry has let go, so
        // the fan-out behind `EnvironmentRemoved` runs and the panes come
        // home.
        assert!(
            registry.get(&env("stuck")).is_none(),
            "a leftover directory must not keep the environment in the registry"
        );
    }

    #[tokio::test]
    async fn destroying_a_clean_environment_reports_nothing_lost() {
        let fixture = Fixture::new();
        let registry = fixture.registry();
        registry.create(env("scratch")).unwrap();

        let report = registry.destroy(&env("scratch")).await.unwrap();
        assert!(!report.had_unsaved_work(), "{report:?}");
        assert!(report.unpublished.is_empty());
        assert_eq!(report.dirty_files, 0);
        assert!(!registry.env_dir(&env("scratch")).exists());
        assert_eq!(registry.ids(), vec![EnvironmentId::primary()]);
    }

    #[tokio::test]
    async fn destroying_an_unknown_environment_is_an_error() {
        let fixture = Fixture::new();
        assert!(fixture.registry().destroy(&env("ghost")).await.is_err());
    }
}
