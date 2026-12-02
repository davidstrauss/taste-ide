//! **How big a VM is, and how many of them a host will hold.**
//!
//! Policy, kept apart from the provisioner that applies it
//! (`crate::provision`), because the question "how much of this host may
//! one VM take" belongs to whoever is deciding it rather than to the code
//! that writes `--ram=`. The numbers are David's (2026-09-20), and they
//! are derived from the host rather than configured: a sizing setting whose
//! wrong value looks like the IDE being slow is a setting nobody can
//! diagnose (CLAUDE.md → convention over configuration).
//!
//! # Why a third of the memory, and not a quarter
//!
//! The podman-machine tier took a quarter, for one machine per user. These
//! VMs are a **pool per workspace**, placed per environment by capacity,
//! and a few smaller VMs are easier to come by than one large one (David:
//! "some aspects of capacity don't scale linearly"). A third of the host
//! for each, with eight gibibytes held back for the host itself, is two
//! VMs on a 32 GiB machine — which is where [`room_for`] draws the line.
//!
//! Memory is a **ceiling the host stays able to give**: the guest hands
//! back what it frees and the page cache it has let go cold
//! (`crate::provision`'s "The balloon"), so what a VM holds follows what it
//! uses — but it can take the rest again at any moment, so placement
//! counts the configured number whole, and two VMs are never admitted on
//! the strength of one being quiet.
//!
//! # Why a disk is as large as the host's, and reserves nothing
//!
//! Disk is the other way round. A VM's disk is a qcow2 overlay on the
//! shared base image with a virtual size of the host filesystem's own
//! ([`disk_ceiling_gib`]), sparse, so it takes from the host only what its
//! guest writes, and nothing is set aside for it up front (David,
//! 2026-12-02: "Giving them large disks that auto-grow is fine. I just
//! don't want it all reserved on my host machine up front"). Its guest's
//! filesystem fills that size from its first bring-up, so a build never
//! meets a ceiling of the IDE's making — one once stopped a project's
//! `target/` with 352 GiB free on the host (2026-11-15; David: "I never
//! asked you to set that as a hard limit") — and there is no growing to
//! wait on.
//!
//! What that gives up is a promise that the disks together fit: a guest
//! can write until the host is full. So the host's room is what is
//! watched. A new VM is made only when the host has [`DISK_START_GIB`] past
//! the floor the whole IDE keeps (`taste_core::environment::
//! MIN_FREE_DISK_BYTES`, review 2026-09-23: "focus on preventing resource
//! exhaustion on the desktop, specifically on disk"), and while VMs run the
//! host is looked at every [`DISK_CHECK_EVERY`]: under [`DISK_LOW_GIB`] past
//! the floor, VMs marked as holding nothing the machine lacks are cleared
//! to make room, and what is still short is said (`provision::VmSession::
//! watch_disk`). qcow2 gives back what the guest frees only once it is
//! trimmed, which the guest does every six hours
//! (`provision::GUEST_TIDY_SERVICE`).

use std::path::Path;

use anyhow::{bail, Result};

/// The fewest vCPUs a VM is given; a build on one core is a build that
/// never finishes.
pub const VCPU_MIN: u32 = 2;
/// The host's threads a VM leaves for the desktop. A vCPU is time, not a
/// commitment — an idle one costs the host nothing, and a contended host
/// is slower rather than down — so a VM is given every thread but these
/// (David, 2026-10-17: "Unlike memory pressure, CPU pressure isn't
/// catastrophic"). The two keep the IDE's own frames ahead of a build
/// that has every vCPU busy.
pub const VCPU_HOST_RESERVE: u32 = 2;
/// The least memory the IDE considers usable for a VM that builds things.
pub const MEMORY_MIN_MIB: u64 = 4096;
/// The most it will commit to one VM.
pub const MEMORY_MAX_MIB: u64 = 16384;
/// The room past the floor a new VM needs on the host: what one writes in
/// its first days. A VM that had run a project's container for a week held
/// 7.7 GiB (2026-10-19). Also the least virtual size a disk is made at, on
/// a host whose filesystem is smaller still.
pub const DISK_START_GIB: u64 = 12;
/// The room past the floor under which the host is short for its VMs:
/// marked VMs are cleared, and the shortage said.
pub const DISK_LOW_GIB: u64 = 6;
/// How often the host's room is looked at while VMs run: a statfs, which
/// costs nothing, and a build can write gigabytes in a minute.
pub const DISK_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(15);
/// Memory held back for the host — the IDE, its helpers, and the desktop —
/// when deciding whether another VM fits.
pub const HOST_RESERVE_MIB: u64 = 8192;
/// What a VM keeps for itself before any environment is placed on it: the
/// guest OS and the keeper's container. Placement grants against the rest.
pub const GUEST_RESERVE: crate::config::Grant = crate::config::Grant {
    cpus: 1,
    memory_mib: 1024,
};

/// What one VM is given. Its disk is not sized here: it is the host's own
/// size, sparse ([`disk_ceiling_gib`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sizing {
    pub vcpus: u32,
    pub memory_mib: u64,
}

impl Sizing {
    /// Sized for the host this process is on.
    pub fn for_host() -> Self {
        Self::derive(host_cpus(), host_memory_mib().unwrap_or(MEMORY_MIN_MIB * 3))
    }

    /// The policy as a pure function: the CPUs less the desktop's, and a
    /// third of the memory clamped.
    pub fn derive(host_cpus: u32, host_memory_mib: u64) -> Self {
        Self {
            vcpus: host_cpus.saturating_sub(VCPU_HOST_RESERVE).max(VCPU_MIN),
            memory_mib: (host_memory_mib / 3).clamp(MEMORY_MIN_MIB, MEMORY_MAX_MIB),
        }
    }
}

/// Whether a host with `host_memory_mib` can take another VM of `next_mib`
/// beside the `committed_mib` its existing VMs already hold, and still keep
/// [`HOST_RESERVE_MIB`] for itself.
pub fn room_for(committed_mib: u64, next_mib: u64, host_memory_mib: u64) -> bool {
    committed_mib
        .saturating_add(next_mib)
        .saturating_add(HOST_RESERVE_MIB)
        <= host_memory_mib
}

/// Whether the host has room for a new VM's disk in `dir`: what is free,
/// less `taste_core::environment::MIN_FREE_DISK_BYTES`, covers
/// [`DISK_START_GIB`] — refused, naming the numbers, when it does not. A
/// filesystem that will not say how full it is is let through, as the
/// IDE's other free-space checks allow what they cannot measure.
pub fn room_for_new_vm(dir: &Path) -> Result<()> {
    match taste_core::environment::free_bytes(dir) {
        Some(free) => room_for_new_vm_in(free),
        None => Ok(()),
    }
}

const GIB: u64 = 1024 * 1024 * 1024;

fn room_for_new_vm_in(free: u64) -> Result<()> {
    let floor = taste_core::environment::MIN_FREE_DISK_BYTES;
    let headroom = free.saturating_sub(floor) / GIB;
    if headroom < DISK_START_GIB {
        bail!(
            "this disk has {:.1} GiB free; with {} GiB kept free for the desktop, a new VM \
             would have {headroom} GiB to write into, and it needs {DISK_START_GIB} GiB. Free \
             some space, or remove a workspace's VMs",
            free as f64 / GIB as f64,
            floor / GIB,
        );
    }
    Ok(())
}

/// Whether the host holding `dir` is short for its VMs: under
/// [`DISK_LOW_GIB`] past the floor. One that will not say is not.
pub fn host_short(dir: &Path) -> bool {
    taste_core::environment::free_bytes(dir).is_some_and(short_with)
}

fn short_with(free: u64) -> bool {
    free.saturating_sub(taste_core::environment::MIN_FREE_DISK_BYTES) < DISK_LOW_GIB * GIB
}

/// The virtual size, in GiB, a VM's disk in `dir` is made at: the size of
/// the filesystem that holds it, which no guest could outgrow without the
/// host being full first; at least [`DISK_START_GIB`]. Sparse, so the size
/// reserves nothing.
pub fn disk_ceiling_gib(dir: &Path) -> u64 {
    filesystem_bytes(dir).map_or(DISK_START_GIB, |bytes| (bytes / GIB).max(DISK_START_GIB))
}

/// The size of the filesystem holding `path`, or of the nearest ancestor
/// that exists.
fn filesystem_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    path.ancestors().find_map(|dir| {
        let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: statvfs(3) with a NUL-terminated path and a buffer it
        // fills; read only when it says it did.
        let filled = unsafe { libc::statvfs(c.as_ptr(), stat.as_mut_ptr()) } == 0;
        filled.then(|| {
            // SAFETY: filled, per the check above.
            let stat = unsafe { stat.assume_init() };
            let (blocks, size): (u64, u64) = (stat.f_blocks, stat.f_frsize);
            blocks.saturating_mul(size)
        })
    })
}

/// A qcow2's virtual size, from its header: the magic `QFI\xfb`, then the
/// size as a big-endian u64 at offset 24 (the format's documented layout).
/// `None` for anything that is not a qcow2.
pub fn qcow2_virtual_size(path: &Path) -> Option<u64> {
    use std::io::Read;
    let mut header = [0u8; 32];
    std::fs::File::open(path)
        .ok()?
        .read_exact(&mut header)
        .ok()?;
    if &header[..4] != b"QFI\xfb" {
        return None;
    }
    Some(u64::from_be_bytes(header[24..32].try_into().ok()?))
}

pub fn host_cpus() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4)
}

/// `MemTotal` from `/proc/meminfo`, in MiB.
pub fn host_memory_mib() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = meminfo.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The numbers David named, on the host he named them for: 24 CPUs and
    /// 31 GiB gives about 10 GiB, and every thread but the desktop's two.
    #[test]
    fn the_policy_on_the_host_it_was_decided_for() {
        let sizing = Sizing::derive(24, 31 * 1024);
        assert_eq!(sizing.vcpus, 22);
        assert_eq!(sizing.memory_mib, 31 * 1024 / 3);
    }

    /// Bounded both ways: a laptop gets the floor, a workstation the cap.
    #[test]
    fn sizing_is_clamped_at_both_ends() {
        let small = Sizing::derive(3, 8 * 1024);
        assert_eq!(small.vcpus, VCPU_MIN);
        assert_eq!(small.memory_mib, MEMORY_MIN_MIB);
        let large = Sizing::derive(128, 256 * 1024);
        assert_eq!(large.vcpus, 126);
        assert_eq!(large.memory_mib, MEMORY_MAX_MIB);
    }

    /// Two VMs fit on a 32 GiB host; a third does not, because the host
    /// keeps its reserve.
    #[test]
    fn a_32_gib_host_holds_two_vms_and_keeps_its_reserve() {
        let host = 32 * 1024;
        let each = Sizing::derive(24, host).memory_mib;
        assert!(room_for(0, each, host));
        assert!(room_for(each, each, host));
        assert!(!room_for(2 * each, each, host));
    }

    #[test]
    fn the_host_sizing_is_deterministic_and_within_bounds() {
        let a = Sizing::for_host();
        assert_eq!(a, Sizing::for_host());
        assert!(a.vcpus >= VCPU_MIN);
        assert!((MEMORY_MIN_MIB..=MEMORY_MAX_MIB).contains(&a.memory_mib));
    }

    /// A new VM needs its start past the floor, and the host is short
    /// under the low mark past it.
    #[test]
    fn a_new_vm_needs_room_past_the_floor_and_a_host_under_the_mark_is_short() {
        let floor = taste_core::environment::MIN_FREE_DISK_BYTES;
        assert!(room_for_new_vm_in(500 * GIB).is_ok());
        assert!(room_for_new_vm_in(floor + DISK_START_GIB * GIB).is_ok());
        let refused = room_for_new_vm_in(floor + 11 * GIB).unwrap_err();
        assert!(
            format!("{refused:#}").contains("needs 12 GiB"),
            "{refused:#}"
        );
        assert!(!short_with(floor + DISK_LOW_GIB * GIB));
        assert!(short_with(floor + (DISK_LOW_GIB - 1) * GIB));
        assert!(short_with(0));
    }

    /// A disk is as large as the filesystem that holds it, and never less
    /// than a new VM's start.
    #[test]
    fn a_disk_is_as_large_as_its_hosts_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let size = filesystem_bytes(dir.path()).expect("statvfs answers for a tempdir");
        assert_eq!(
            disk_ceiling_gib(dir.path()),
            (size / GIB).max(DISK_START_GIB)
        );
        // A directory not made yet is judged by the nearest that is.
        assert_eq!(
            disk_ceiling_gib(&dir.path().join("not/yet")),
            disk_ceiling_gib(dir.path())
        );
    }

    #[test]
    fn a_qcow2_header_names_its_virtual_size() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("vm.qcow2");
        let mut header = vec![0u8; 64];
        header[..4].copy_from_slice(b"QFI\xfb");
        header[24..32].copy_from_slice(&(64 * GIB).to_be_bytes());
        std::fs::write(&disk, &header).unwrap();
        assert_eq!(qcow2_virtual_size(&disk), Some(64 * GIB));
        std::fs::write(dir.path().join("other.qcow2"), b"not a disk at all, no").unwrap();
        assert_eq!(qcow2_virtual_size(&dir.path().join("other.qcow2")), None);
    }
}
