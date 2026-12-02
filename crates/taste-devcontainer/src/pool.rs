//! **A workspace's VMs, as a pool.**
//!
//! A workspace needs at least one VM to run its environments, and may need
//! more: environments are placed across VMs by what each is granted
//! (`config::Grant`, from the config's `hostRequirements`) against what
//! each VM has left, because a few smaller VMs are easier to obtain than
//! one large one (David, 2026-09-20). The pool is what the ladder asks for a VM, what the window
//! stops when it closes, and what the startup sweep reconciles against
//! the VMs' records. It holds nothing: every question is answered by
//! enumerating the provisioner by the workspace's name prefix
//! (`provision::vm_prefix`), so there is no list to keep in step with the
//! provisioner's.
//!
//! # Auto-provisioned, and what stops it
//!
//! A workspace with no VM gets one at reconcile, without being asked
//! (David, 2026-09-20: "auto-provision now for every workspace"). Two
//! things stop that, and both are refusals rather than fallbacks:
//!
//! - **The host is at capacity.** VMs are a memory commitment, and the sum
//!   of the running ones plus this one must leave the host its reserve
//!   (`sizing::room_for`). A third project open on a 32 GiB laptop is told
//!   so, loudly, rather than given a VM that swaps the desktop out.
//! - **A probe run.** `TASTE_PROBE_CHECK` renders and quits; a VM booted
//!   for a screenshot would be a gigabyte of disk and a minute of boot for
//!   a frame nobody watches.
//!
//! A host that cannot run the IDE's VMs — no systemd-vmspawn new enough,
//! no KVM — is neither: nothing was chosen there, so the ladder records it
//! and moves on (`substrate::Descent`).

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::cloud::CloudSession;
use crate::config::Grant;
use crate::provision::{Vm, VmFacts, VmSession, VmState};
use crate::sizing::{self, Sizing};

/// Why the pool could not supply a VM. The ladder turns each into the
/// right loudness.
#[derive(Debug)]
pub enum PoolError {
    /// A probe run. Nothing was chosen, nothing is said.
    Skipped,
    /// The provisioner cannot be used on this host at all — systemd-vmspawn
    /// absent or too old, KVM off. Nothing was chosen; a log line.
    Unavailable(anyhow::Error),
    /// The host has no room for another VM. Chosen, and refused: loud.
    AtCapacity {
        running: usize,
        committed_mib: u64,
        host_mib: u64,
    },
    /// Creating or booting the VM failed. Chosen, and lost: loud.
    Failed {
        domain: Option<String>,
        error: anyhow::Error,
    },
}

/// The host's memory against the VMs it holds ([`Pool::memory_room`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryRoom {
    pub committed_mib: u64,
    pub host_mib: u64,
    /// What one more VM of this host's size commits.
    pub vm_mib: u64,
}

impl MemoryRoom {
    /// What is left for VMs once the host keeps its reserve.
    pub fn available_mib(&self) -> u64 {
        self.host_mib
            .saturating_sub(sizing::HOST_RESERVE_MIB)
            .saturating_sub(self.committed_mib)
    }
}

/// What one VM can still take: its size less the guest's own reserve and
/// the grants already placed on it. The pure half of placement, so the
/// choice can be tested without a hypervisor.
pub fn free_in(facts: &VmFacts, used: Grant) -> Grant {
    Grant {
        cpus: u32::try_from(facts.cpus).unwrap_or(u32::MAX),
        memory_mib: facts.memory_mib,
    }
    .minus(sizing::GUEST_RESERVE)
    .minus(used)
}

/// The VM a grant goes on, among `candidates` of `(vm, facts, used)`: the
/// fullest one it still fits in, so environments pack rather than spread
/// and a new VM is the last resort. `None` when it fits nowhere.
pub fn best_fit(
    demand: Grant,
    candidates: &[(Vm, VmFacts, Grant)],
) -> Option<&(Vm, VmFacts, Grant)> {
    candidates
        .iter()
        .filter(|(_, facts, used)| demand.fits(free_in(facts, *used)))
        .min_by_key(|(_, facts, used)| {
            let free = free_in(facts, *used);
            (free.memory_mib, free.cpus)
        })
}

/// How long a move's old VM is given to shut down when its memory is
/// wanted before it is stopped hard: its container is stopped and its work
/// carried out already, so a guest that dawdles holds nothing worth the
/// wait.
const POWER_OFF_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

/// One workspace's VMs: the ones under systemd-vmspawn on this host, and
/// its cloud hosts ([`crate::cloud`]).
#[derive(Debug, Clone)]
pub struct Pool {
    session: VmSession,
    cloud: CloudSession,
    workspace_root: PathBuf,
}

impl Pool {
    pub fn new(workspace_root: &Path) -> Self {
        Self {
            session: VmSession::new(),
            cloud: CloudSession::new(workspace_root),
            workspace_root: workspace_root.to_path_buf(),
        }
    }

    /// The same pool, its provisioners telling each step to `sink`
    /// (`VmSession::with_sink`).
    pub fn with_sink(mut self, sink: crate::provision::StepSink) -> Self {
        self.session = self.session.with_sink(sink.clone());
        self.cloud = self.cloud.with_sink(sink);
        self
    }

    /// The provisioner of the VMs on this host.
    pub fn session(&self) -> &VmSession {
        &self.session
    }

    pub fn cloud(&self) -> &CloudSession {
        &self.cloud
    }

    /// Every VM of the workspace, local and cloud. [`Self::vms`] is the
    /// local ones alone, which is what the host's own bookkeeping — its
    /// memory, its stale and unowned VMs, the window's stop — is
    /// about.
    pub async fn all_vms(&self) -> Result<Vec<Vm>> {
        let mut vms = match self.vms().await {
            Ok(vms) => vms,
            // No VMs possible on this host is not no pool: its cloud hosts
            // are still its.
            Err(_) if !self.cloud.list().is_empty() => Vec::new(),
            Err(e) => return Err(e),
        };
        vms.extend(self.cloud.list());
        Ok(vms)
    }

    /// Whether `domain` is one of the workspace's cloud hosts.
    pub fn is_cloud_host(&self, domain: &str) -> bool {
        self.cloud.list().iter().any(|vm| vm.domain == domain)
    }

    /// A VM's state, from whichever provisioner made it.
    pub async fn state(&self, vm: &Vm) -> Result<VmState> {
        if vm.is_cloud() {
            self.cloud.state(vm).await
        } else {
            self.session.state(vm).await
        }
    }

    /// What a VM gives, from whichever provisioner made it.
    pub async fn facts(&self, vm: &Vm) -> Result<VmFacts> {
        if vm.is_cloud() {
            self.cloud.facts(vm)
        } else {
            self.session.facts(vm).await
        }
    }

    /// The guest release a VM was made from.
    pub async fn release_of(&self, vm: &Vm) -> Option<String> {
        if vm.is_cloud() {
            self.cloud.release_of(vm)
        } else {
            self.session.release_of(vm).await
        }
    }

    /// Stop a VM: an ACPI power-off here, an instance stop in the cloud.
    pub async fn stop(&self, vm: &Vm) -> Result<()> {
        if vm.is_cloud() {
            self.cloud.stop(vm).await
        } else {
            self.session.stop(vm).await
        }
    }

    /// Remove a VM and its disk.
    pub async fn destroy(&self, vm: &Vm) -> Result<()> {
        if vm.is_cloud() {
            self.cloud.destroy(vm).await
        } else {
            self.session.destroy(vm).await
        }
    }

    /// Bring a VM up and say what it gives.
    pub async fn bring_up(&self, vm: &Vm) -> Result<VmFacts> {
        if vm.is_cloud() {
            let cloud = self.cloud.clone();
            let host = vm.domain.clone();
            self.cloud
                .ensure_running(vm, &move |line: &str| cloud.say(&host, line))
                .await
        } else {
            self.session.ensure_running(vm).await
        }
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// The release a VM's environments move off, when they should move to
    /// a fresh VM: its release is behind `image`'s, or — a VM on this host
    /// — it was not made from the golden base `image` has here now
    /// (`crate::golden`), being on Fedora CoreOS as it ships or an earlier
    /// revision of the base (David, 2026-10-26: "Can we nudge migration to
    /// the new VMs and containers?"). Only once that golden base is here: a
    /// host that cannot prepare one makes its VMs without, and they are not
    /// outdated for it. A cloud host boots Fedora's image by design.
    pub async fn outdated(&self, vm: &Vm, image: &crate::guest::GuestImage) -> Option<String> {
        let release = self.release_of(vm).await;
        if release
            .as_deref()
            .is_some_and(|r| crate::guest::release_is_behind(r, &image.release))
        {
            return release;
        }
        let made_before = !vm.is_cloud()
            && image.golden_is_present()
            && crate::golden::revision_of(&vm.disk_path()) != Some(crate::golden::REVISION);
        made_before.then(|| release.unwrap_or_else(|| image.release.clone()))
    }

    /// Whether this process may provision at all. A probe run may not.
    pub fn provisioning_allowed() -> bool {
        std::env::var_os("TASTE_PROBE_CHECK").is_none()
    }

    /// Whether the first VM on this host will have to fetch the guest
    /// image first — the one slow step worth telling the user about before
    /// it starts, since it is a gigabyte and happens once per machine.
    pub fn will_download(&self) -> bool {
        Self::provisioning_allowed()
            && vmspawn_is_installed()
            && crate::guest::image().is_ok_and(|image| !image.base_is_present())
    }

    /// The workspace's VMs on this host, as their records have them.
    pub async fn vms(&self) -> Result<Vec<Vm>> {
        self.session.list(&self.workspace_root).await
    }

    /// A running VM for this workspace: the one the primary's checkout is
    /// in when that is known (`registry::pinned_primary_vm`), else the
    /// first of the pool, brought up, or a new one when the pool is empty
    /// and the host has room.
    pub async fn ensure_one(
        &self,
        report: std::sync::Arc<dyn Fn(taste_core::GuestImageFetch) + Send + Sync>,
    ) -> std::result::Result<(Vm, VmFacts), PoolError> {
        if !Self::provisioning_allowed() {
            return Err(PoolError::Skipped);
        }
        self.session
            .available()
            .await
            .map_err(PoolError::Unavailable)?;
        let vms = self.vms().await.map_err(PoolError::Unavailable)?;
        let pinned = crate::registry::pinned_primary_vm(&self.workspace_root);
        let preferred = vms
            .iter()
            .position(|vm| pinned.as_deref() == Some(vm.domain.as_str()))
            .unwrap_or(0);
        let vm = match vms.into_iter().nth(preferred) {
            // Starting a VM that is down commits its memory as making one
            // does, so it is refused on the same terms: reopening a
            // workspace whose VM was stopped started it past the host's
            // capacity.
            // One still shutting down is counted among those running, and
            // is waited for by the bring-up.
            Some(vm) if vm.state != VmState::ShutOff => vm,
            Some(vm) => {
                self.check_room_for(&vm).await?;
                vm
            }
            None => self.make_one(report).await?,
        };
        let facts = self
            .session
            .ensure_running(&vm)
            .await
            .map_err(|error| PoolError::Failed {
                domain: Some(vm.domain.clone()),
                error,
            })?;
        Ok((vm, facts))
    }

    /// One more VM for the pool, whatever the pool holds: sized for the
    /// host, refused when the host has no room for it, defined and
    /// started. What a Rebuild makes before it places anything, so a
    /// rebuild always ends with a replacement; the other callers make one
    /// only when nothing in the pool has room.
    pub async fn make_one(
        &self,
        report: std::sync::Arc<dyn Fn(taste_core::GuestImageFetch) + Send + Sync>,
    ) -> std::result::Result<Vm, PoolError> {
        let sizing = Sizing::for_host();
        self.check_room(&sizing).await?;
        self.session
            .create(&self.workspace_root, &sizing, report)
            .await
            .map_err(|error| PoolError::Failed {
                domain: None,
                error,
            })
    }

    /// A VM for one more environment, chosen by fit.
    ///
    /// `demand` is the environment's grant (`config::Grant`), and
    /// `occupancy` the grants already placed on each VM, by domain. The
    /// fullest VM the grant still fits in takes it ([`best_fit`]); when it
    /// fits nowhere, a new VM is made if the host has room for one and the
    /// grant fits an empty VM of the size the host gives, and refused
    /// otherwise — never oversubscribed, because a VM's capacity is why a
    /// workspace has several (David, 2026-09-20: "some aspects of capacity
    /// don't scale linearly"). Brought up, with its facts, like
    /// [`Self::ensure_one`]. `retiring` is a VM a move is leaving, and
    /// removes once it is done, and may be shut down to make room for the
    /// new one's memory ([`Self::free_retiring`]).
    pub async fn place(
        &self,
        demand: Grant,
        occupancy: &std::collections::HashMap<String, Grant>,
        host: taste_core::environment::Host,
        retiring: Option<&str>,
        report: std::sync::Arc<dyn Fn(taste_core::GuestImageFetch) + Send + Sync>,
    ) -> std::result::Result<(Vm, VmFacts), PoolError> {
        if !Self::provisioning_allowed() {
            return Err(PoolError::Skipped);
        }
        if host == taste_core::environment::Host::Cloud {
            return self.place_in_cloud(demand, occupancy).await;
        }
        self.session
            .available()
            .await
            .map_err(PoolError::Unavailable)?;
        let mut candidates: Vec<(Vm, VmFacts, Grant)> = Vec::new();
        // Nothing is placed in an outdated VM: its environments are on
        // their way out of it (`crate::migration`), and a new one would
        // only join them.
        let current = crate::guest::image().ok();
        for vm in self.vms().await.map_err(PoolError::Unavailable)? {
            if let Some(image) = &current {
                if self.outdated(&vm, image).await.is_some() {
                    continue;
                }
            }
            let facts = self
                .session
                .facts(&vm)
                .await
                .map_err(|error| PoolError::Failed {
                    domain: Some(vm.domain.clone()),
                    error,
                })?;
            let used = occupancy.get(&vm.domain).copied().unwrap_or(Grant {
                cpus: 0,
                memory_mib: 0,
            });
            candidates.push((vm, facts, used));
        }
        let vm = match best_fit(demand, &candidates) {
            // A VM that is down fits by what it would give once started,
            // and starting it commits its memory: room is made for it, and
            // asked for, as for a new one.
            Some((vm, _, _)) if vm.state == VmState::ShutOff => {
                if let Err(short) = self.check_room_for(vm).await {
                    self.free_retiring(retiring, short).await?;
                    self.check_room_for(vm).await?;
                }
                vm.clone()
            }
            Some((vm, _, _)) => vm.clone(),
            None => {
                let sizing = Sizing::for_host();
                let empty = Grant {
                    cpus: sizing.vcpus,
                    memory_mib: sizing.memory_mib,
                }
                .minus(sizing::GUEST_RESERVE);
                if !demand.fits(empty) {
                    return Err(PoolError::Failed {
                        domain: None,
                        error: anyhow::anyhow!(
                            "a grant of {} does not fit a VM of this host's size ({} after the \
                             guest's reserve); lower the config's hostRequirements",
                            demand.describe(),
                            empty.describe()
                        ),
                    });
                }
                if let Err(short) = self.check_room(&sizing).await {
                    self.free_retiring(retiring, short).await?;
                    self.check_room(&sizing).await?;
                }
                self.session
                    .create(&self.workspace_root, &sizing, report)
                    .await
                    .map_err(|error| PoolError::Failed {
                        domain: None,
                        error,
                    })?
            }
        };
        let facts = self
            .session
            .ensure_running(&vm)
            .await
            .map_err(|error| PoolError::Failed {
                domain: Some(vm.domain.clone()),
                error,
            })?;
        Ok((vm, facts))
    }

    /// A cloud host for one more environment, chosen by fit as a local VM
    /// is: the fullest host the grant still fits in, or a new one. A host
    /// that is stopped counts — starting it is cheaper than making
    /// another, and its disk already holds the images.
    async fn place_in_cloud(
        &self,
        demand: Grant,
        occupancy: &std::collections::HashMap<String, Grant>,
    ) -> std::result::Result<(Vm, VmFacts), PoolError> {
        self.cloud.available().map_err(PoolError::Unavailable)?;
        let mut candidates: Vec<(Vm, VmFacts, Grant)> = Vec::new();
        for vm in self.cloud.list() {
            let Ok(facts) = self.cloud.facts(&vm) else {
                continue;
            };
            let used = occupancy.get(&vm.domain).copied().unwrap_or(Grant {
                cpus: 0,
                memory_mib: 0,
            });
            candidates.push((vm, facts, used));
        }
        let vm = match best_fit(demand, &candidates) {
            Some((vm, _, _)) => vm.clone(),
            None => {
                let empty = Grant {
                    cpus: 8,
                    memory_mib: 30 * 1024,
                }
                .minus(sizing::GUEST_RESERVE);
                if !demand.fits(empty) {
                    return Err(PoolError::Failed {
                        domain: None,
                        error: anyhow::anyhow!(
                            "a grant of {} does not fit a cloud host ({} after the guest's \
                             reserve); lower the config's hostRequirements",
                            demand.describe(),
                            empty.describe()
                        ),
                    });
                }
                let cloud = self.cloud.clone();
                self.cloud
                    .create(&move |line: &str| cloud.say("cloud", line))
                    .await
                    .map_err(|error| PoolError::Failed {
                        domain: None,
                        error,
                    })?
            }
        };
        let facts = self
            .bring_up(&vm)
            .await
            .map_err(|error| PoolError::Failed {
                domain: Some(vm.domain.clone()),
                error,
            })?;
        Ok((vm, facts))
    }

    /// One VM of the pool by name, running, with its facts — for a VM that
    /// holds restored environments and is not the workspace's first.
    pub async fn ensure_vm(&self, domain: &str) -> std::result::Result<(Vm, VmFacts), PoolError> {
        let vms = self.all_vms().await.map_err(PoolError::Unavailable)?;
        let Some(vm) = vms.into_iter().find(|vm| vm.domain == domain) else {
            return Err(PoolError::Failed {
                domain: Some(domain.to_string()),
                error: anyhow::anyhow!("this workspace's pool has no VM {domain}"),
            });
        };
        if !vm.is_cloud() && vm.state == VmState::ShutOff {
            self.check_room_for(&vm).await?;
        }
        let facts = self
            .bring_up(&vm)
            .await
            .map_err(|error| PoolError::Failed {
                domain: Some(vm.domain.clone()),
                error,
            })?;
        Ok((vm, facts))
    }

    /// Refuse a new VM the host cannot hold beside the ones already running
    /// — every workspace's, not only this one's, because the memory is the
    /// host's.
    /// Make room for a move's new VM by shutting down the VM it leaves —
    /// `retiring`, which holds nothing of this workspace but the moving
    /// environment, whose work is carried out of it already (its snapshot
    /// in the folder, its agent's home on this host) — or give back `short`
    /// when there is no such VM.
    ///
    /// A move made its new VM before giving up the old, so a host that
    /// holds two VMs and has no room for a third could move nothing: every
    /// environment waited for another's move to free a VM, retried each
    /// minute, and failed each time (2026-10-20: three environments on two
    /// VMs of a 31 GiB host, after a release). The old VM is shut down, not
    /// removed: a move that fails after this starts it again
    /// ([`Pool::bring_back`]), and one that succeeds removes it.
    async fn free_retiring(
        &self,
        retiring: Option<&str>,
        short: PoolError,
    ) -> std::result::Result<(), PoolError> {
        let Some(domain) = retiring else {
            return Err(short);
        };
        let vms = self.vms().await.map_err(PoolError::Unavailable)?;
        let Some(old) = vms.iter().find(|vm| vm.domain == domain) else {
            return Err(short);
        };
        if !self
            .session
            .state(old)
            .await
            .is_ok_and(|state| state.is_up())
        {
            return Err(short);
        }
        self.session.say(
            domain,
            "shutting down to make room for the VM replacing it; its environment's work is \
             carried out already",
        );
        self.session
            .power_off(old, POWER_OFF_GRACE)
            .await
            .map_err(|error| PoolError::Failed {
                domain: Some(domain.to_string()),
                error,
            })
    }

    /// Start `domain` again if it is down: a move's old VM, shut down to
    /// make room ([`Pool::free_retiring`]), when the move fails.
    pub async fn bring_back(&self, domain: &str) -> Result<()> {
        let vms = self.vms().await?;
        let Some(vm) = vms.iter().find(|vm| vm.domain == domain) else {
            return Ok(());
        };
        if self.session.state(vm).await? == VmState::Running {
            return Ok(());
        }
        self.session.ensure_running(vm).await.map(|_| ())
    }

    /// [`Self::check_room`] for starting `vm`, which is down: its memory,
    /// as its record has it, beside what runs.
    async fn check_room_for(&self, vm: &Vm) -> std::result::Result<(), PoolError> {
        let mut sizing = Sizing::for_host();
        if let Ok(facts) = self.session.facts(vm).await {
            sizing.memory_mib = facts.memory_mib;
        }
        self.check_room(&sizing).await
    }

    async fn check_room(&self, sizing: &Sizing) -> std::result::Result<(), PoolError> {
        let (running, committed_mib, host_mib) = self
            .committed(sizing)
            .await
            .map_err(PoolError::Unavailable)?;
        if sizing::room_for(committed_mib, sizing.memory_mib, host_mib) {
            Ok(())
        } else {
            Err(PoolError::AtCapacity {
                running,
                committed_mib,
                host_mib,
            })
        }
    }

    /// How many VMs run on this host — every workspace's and every
    /// install's, since the memory is the host's — what they commit, and
    /// what the host has. A VM whose size cannot be read is counted as one
    /// of `sizing`'s: refusing on a number we could not read is wrong, but
    /// so is admitting one we could not count.
    async fn committed(&self, sizing: &Sizing) -> Result<(usize, u64, u64)> {
        let host_mib = sizing::host_memory_mib().unwrap_or(u64::MAX);
        let running = self.session.running_memory().await?;
        let committed_mib = running
            .iter()
            .map(|(_, memory)| memory.unwrap_or(sizing.memory_mib))
            .sum();
        Ok((running.len(), committed_mib, host_mib))
    }

    /// The host's memory as the room check counts it: what the running
    /// VMs — every workspace's — commit, what the host has, and what one
    /// more VM would take.
    pub async fn memory_room(&self) -> Result<MemoryRoom> {
        let sizing = Sizing::for_host();
        let (_, committed_mib, _) = self.committed(&sizing).await?;
        Ok(MemoryRoom {
            committed_mib,
            host_mib: sizing::host_memory_mib().unwrap_or(0),
            vm_mib: sizing.memory_mib,
        })
    }

    /// Whether the host has room for one more VM of the size it gives.
    pub async fn room_for_one(&self) -> std::result::Result<(), PoolError> {
        self.check_room(&Sizing::for_host()).await
    }

    /// Running Taste VMs that no IDE owns: the VM wears another
    /// workspace's prefix, and either its record names no folder or nobody
    /// holds that folder's supervision lock. A launch stops these outright
    /// (David, 2026-09-22: "simply stop any local Taste IDE VMs that lack
    /// an active owning IDE"). Each would stop on its own within minutes —
    /// the closed window's sleeper, the guest's own timer — but a launch
    /// wants its room now, and a VM nobody is using is a commitment of the
    /// host's memory for nothing.
    pub async fn unowned_vms(&self) -> Result<Vec<Vm>> {
        let mine = crate::provision::vm_prefix(&self.workspace_root);
        Ok(self
            .session
            .list_all()
            .await?
            .into_iter()
            .filter(|vm| vm.state.is_up())
            .filter(|vm| !vm.domain.starts_with(&mine))
            .filter(|vm| {
                vm.workspace_root.as_os_str().is_empty()
                    || !taste_core::instance::held_elsewhere(&vm.workspace_root)
            })
            .collect())
    }

    /// An ACPI power-off for every VM of the pool that is running.
    pub async fn stop_all(&self) -> Result<usize> {
        let mut stopped = 0;
        for vm in self.vms().await? {
            if vm.state.is_up() {
                self.session.stop(&vm).await?;
                stopped += 1;
            }
        }
        Ok(stopped)
    }

    /// VMs the IDE made for workspaces that are no longer on this machine —
    /// the folder they name is gone. Reported, never removed here: a VM's
    /// disk may hold work (`disposable::clear_strays` removes only what is
    /// marked, and asks about the rest).
    pub async fn stale(&self) -> Result<Vec<Vm>> {
        Ok(self
            .session
            .list_all()
            .await?
            .into_iter()
            .filter(|vm| !vm.workspace_root.as_os_str().is_empty() && !vm.workspace_root.exists())
            .collect())
    }
}

/// Is `systemd-vmspawn` on the host at all? A `PATH` walk, which is what
/// the shell would do; through the sandbox it asks the host's `PATH` by
/// running it.
fn vmspawn_is_installed() -> bool {
    if taste_core::podman::sandboxed() {
        return std::process::Command::new("flatpak-spawn")
            .args(["--host", "sh", "-c", "command -v systemd-vmspawn"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
    }
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| dir.join("systemd-vmspawn").is_file())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A probe run never provisions: a VM for a screenshot is a gigabyte
    /// and a minute for a frame nobody watches.
    #[tokio::test]
    async fn a_probe_run_is_skipped_before_anything_is_asked() {
        // `TASTE_PROBE_CHECK` is process-global; this test sets it and
        // restores it, and runs alone against it.
        let before = std::env::var_os("TASTE_PROBE_CHECK");
        std::env::set_var("TASTE_PROBE_CHECK", "1");
        assert!(!Pool::provisioning_allowed());
        let pool = Pool::new(Path::new("/work/proj"));
        assert!(!pool.will_download());
        assert!(matches!(
            pool.ensure_one(std::sync::Arc::new(|_| {})).await,
            Err(PoolError::Skipped)
        ));
        match before {
            Some(v) => std::env::set_var("TASTE_PROBE_CHECK", v),
            None => std::env::remove_var("TASTE_PROBE_CHECK"),
        }
    }

    /// The choice `place` makes, as the pure function it is: the fullest
    /// VM the grant fits in, and none when it fits nowhere.
    #[test]
    fn placement_is_the_fullest_vm_the_grant_fits_in() {
        let vm = |domain: &str| Vm {
            domain: domain.into(),
            ssh: crate::provision::SshAddr::Loopback(40001),
            workspace_root: "/work/proj".into(),
            state: VmState::Running,
            cloud: None,
        };
        let facts = VmFacts {
            running: true,
            cpus: 12,
            memory_mib: 10240,
            disk_ceiling_gib: 64,
            host_storage_bytes: None,
        };
        let grant = |cpus: u32, memory_mib: u64| Grant { cpus, memory_mib };
        // 10240 - 1024 reserve = 9216 MiB to grant per VM.
        let candidates = vec![
            (vm("taste-a-x"), facts.clone(), grant(2, 4096)),
            (vm("taste-a-y"), facts.clone(), grant(0, 0)),
            (vm("taste-a-z"), facts.clone(), grant(8, 8192)),
        ];
        let chosen = best_fit(Grant::DEFAULT, &candidates).map(|(vm, _, _)| vm.domain.as_str());
        assert_eq!(
            chosen,
            Some("taste-a-x"),
            "the fullest one with room, not the empty one"
        );
        let big = best_fit(grant(8, 8192), &candidates).map(|(vm, _, _)| vm.domain.as_str());
        assert_eq!(
            big,
            Some("taste-a-y"),
            "only the empty one has room for a big grant"
        );
        // CPUs are shared, never a reason to look elsewhere: a grant asking
        // for more than any VM has still packs by its memory.
        assert_eq!(
            best_fit(grant(12, 4096), &candidates).map(|(vm, _, _)| vm.domain.as_str()),
            Some("taste-a-x"),
        );
        assert!(
            best_fit(grant(1, 9300), &candidates).is_none(),
            "more memory than any VM has free"
        );
        assert_eq!(free_in(&facts, grant(2, 4096)), grant(9, 5120));
    }

    /// A stale VM is one whose workspace folder is gone; a VM the IDE did
    /// not make (no workspace in its metadata) is not judged at all.
    #[test]
    fn staleness_is_a_missing_folder_not_a_missing_label() {
        let gone = Vm {
            domain: "taste-a-1".into(),
            ssh: crate::provision::SshAddr::Loopback(40001),
            workspace_root: "/definitely/not/here/proj".into(),
            state: VmState::ShutOff,
            cloud: None,
        };
        let unlabelled = Vm {
            workspace_root: PathBuf::new(),
            ..gone.clone()
        };
        let here = Vm {
            workspace_root: std::env::temp_dir(),
            ..gone.clone()
        };
        let stale: Vec<&Vm> = [&gone, &unlabelled, &here]
            .into_iter()
            .filter(|vm| !vm.workspace_root.as_os_str().is_empty() && !vm.workspace_root.exists())
            .collect();
        assert_eq!(stale, vec![&gone]);
    }
}
