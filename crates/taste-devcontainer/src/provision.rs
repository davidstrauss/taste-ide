//! **VM provisioners: where virtual machines come from.**
//!
//! A provisioner makes a VM and hands back a podman connection; everything
//! downstream — lifecycle, builds, the environment channel, `ide_exec`,
//! relocation — takes that connection and is otherwise unchanged
//! (docs/ENVIRONMENTS.md → "VM provisioners"). This module is the first
//! implementation, **systemd-vmspawn** on the machine the IDE is running
//! on, rootless, each VM a user service of its own: the two things every
//! provisioner has to produce whatever it provisions into — what the
//! machine IS ([`MachineRecord`], and the command made of it,
//! [`vmspawn_argv`]) and what the guest is told when it boots
//! ([`guest_credentials`]) — and the lifecycle that turns them into a
//! running guest with a registered connection ([`VmSession`]).
//!
//! # A pool per workspace, named with entropy
//!
//! A workspace does not have *a* VM; it has as many as its environments
//! need, placed by capacity, because a few small VMs are easier to obtain
//! than one large one and some capacity does not scale linearly (David,
//! 2026-09-20). What keeps them a pool rather than a crowd is the name:
//! every VM is `taste-<workspace-key>-<slug>`, so [`vm_prefix`] enumerates
//! a workspace's VMs from the records beside their disks, and nothing else
//! has to be remembered about them. The slug is six random characters from
//! the same draw as environment ids — never a counter, which would promise
//! an ordering and a reuse that nothing here keeps.
//!
//! One VM serves one workspace. That is clause 5 of the standard — other
//! projects the user has open — and it is why the pool is per workspace
//! rather than per user.
//!
//! # systemd's own tools, through their documented surfaces
//!
//! A VM is a transient user service, `taste-vm-<name>.service`, running
//! `systemd-vmspawn --user --keep-unit`: started by `systemd-run --user`,
//! registered with the user's own `systemd-machined`, and stopped by
//! `machinectl --user poweroff` (an ACPI power-down, through the QMP
//! monitor vmspawn keeps for itself) or `terminate`. Being the user's
//! service rather than the IDE's child, it outlives the window that
//! started it, as the deferred shutdown wants; and being nobody's domain
//! in a hypervisor other programs share, nothing else on the desktop can
//! save it, pause it, or claim it — which is why it moved here: GNOME
//! Boxes, quitting, saved every VM in the session hypervisor it shared
//! with the IDE, the IDE's among them (docs/spikes/vmspawn.md). Every command runs on the
//! host through `taste_core::podman::host_argv`, as podman does, so the
//! Flatpak reaches them the same way; `systemd-run`, `systemctl`,
//! `machinectl`, and `qemu-img` are documented CLIs, which is what this
//! project's rules say to use, and nothing native is linked.
//!
//! # Rootless, and no port into the guest
//!
//! `/dev/kvm` and `/dev/vhost-vsock` are the user's on the hosts this
//! targets, and vmspawn's user-mode network keeps the guest's network
//! stack inside qemu, off the host's bridges — the things a privileged
//! hypervisor would add are things a VM full of untrusted project code
//! should not have. The way in is ssh over **vsock**: the guest's systemd
//! serves sshd on vsock port 22, and systemd's proxy hands ssh a
//! connection to the CID the VM was pinned to ([`crate::keys::SshAddr`]),
//! with the IDE's own key and its pinned host key. podman's remote
//! connection takes no vsock address, so a second user service per VM
//! forwards the guest's podman socket to one of the user's own over that
//! same ssh ([`podman_forward_argv`]), and podman connects to `unix://`
//! that. Nothing is forwarded into the guest over TCP, for anything.
//!
//! # The balloon, and what a VM holds
//!
//! vmspawn gives every guest a virtio balloon with **free page reporting**:
//! never inflated, it is there for the guest to tell qemu which of its
//! pages are free, so qemu drops them from its resident set. Without it a
//! VM's RSS climbed to its configured memory and stayed there — a guest
//! using 1.2 GiB held 6.3 GiB of the host's (2026-10-26) — because nothing
//! the guest frees ever reached the host. Page cache is not free, so the
//! guest also reclaims what of it has gone cold ([`GUEST_RECLAIM_SCRIPT`]);
//! between the two a throwaway guest holding 2.6 GiB after a large read
//! went to 764 MiB, under the 829 it booted at (2026-10-26). The configured
//! memory stays the ceiling, and placement still counts it whole
//! (`crate::sizing`): a guest can grow back into it at any moment.
//!
//! A VM's disk is the other way round: a qcow2 overlay as large as the
//! host's own disk, sparse, so nothing is reserved up front and its file
//! grows only as the guest writes (David, 2026-12-02: "Giving them large
//! disks that auto-grow is fine. I just don't want it all reserved on my
//! host machine up front"). The guest's root filesystem is grown to fill
//! it at bring-up ([`GUEST_GROW_SCRIPT`]), and it is the host, not the
//! guest, that runs short ([`VmSession::watch_disk`]).
//!
//! # Rootless podman in the guest, as `core`
//!
//! The guest runs podman rootless as its `core` user (uid 1000) — the shape
//! the substrate spike measured and the one `podman machine` uses — so the
//! supervisor's `--userns=keep-id` mapping and everything else it does with
//! a checkout's ownership are unchanged when the checkout is over there.
//! Its credentials arrange it: `core` lingers, and the user `podman.socket`
//! is enabled, which is the socket the podman forward reaches.
//!
//! # The guest is never updated; it is replaced
//!
//! Fedora CoreOS would update itself through zincati, and zincati
//! **reboots** the guest to apply an update — which is every container in
//! it killed mid-work at a time nobody chose. So auto-updates are off, and
//! a guest runs the release it was built from until it is replaced: the
//! pin (`crate::guest`) decides what new VMs boot, and an environment moves
//! to a fresh VM by backup and restore — its snapshot ref, its config, its
//! agent's home volume — rather than the VM changing under it (David,
//! 2026-09-20: "instead of ever updating the VMs, leveraging backup +
//! restore to move envs to new hosts"). A pin that has fallen behind the
//! stream is a fact to surface, not a reboot to schedule.
//!
//! # One fact, one place
//!
//! What a VM is — its workspace, its size, its vsock CID, its release, its
//! credentials — is in `<name>.machine.json` beside its disk
//! ([`MachineRecord`]) and nowhere else: the vmspawn command is made from
//! it at every start, so a VM boots with what its record says now, and
//! the pool is read back from these files. Whether it runs is the user
//! manager's to say, from its unit.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use taste_core::podman::{host_argv, PodmanTarget};

pub use crate::keys::SshAddr;
use crate::keys::{HostKey, Keys};
use crate::sizing::Sizing;

/// What a closed window's watcher runs every time its timer fires
/// ([`VmSession::shutdown_deferred`]), as `sh -c` with the workspace's VM
/// prefix, the disks' directory, how long the guests it powers off get, in
/// seconds, and its own timer's name. The guests decide when they go
/// ([`GUEST_IDLE_OFF_SCRIPT`]); what the host adds is the one thing a
/// guest cannot do for itself: a VM its window marked disposable at the
/// close has a re-check beside its marker (`disposable::recheck_script`),
/// the look again with its containers stopped, which only costs nothing
/// once the VM is going down. So for each of the workspace's running VMs
/// with a re-check, the guest is asked whether it is due to power off
/// (the re-check's `due`); one that is has its re-check run and is asked
/// to power off, and those are waited for, and any still up at the end
/// thawed and terminated — a guest that ignores the power-off, one qemu
/// paused because the host's disk was full, would otherwise hold its
/// memory until the next launch. A VM without a re-check is left to its
/// guest. With none of the workspace's VMs running, the timer stops
/// itself. One line, as the transient unit's command it becomes is.
pub const DEFERRED_SHUTDOWN_SCRIPT: &str =
    "up() { systemctl --user list-units --plain --no-legend \
     --state=active \"taste-vm-$1*.service\" | cut -d' ' -f1; }; \
     running=$(up \"$1\"); \
     if [ -z \"$running\" ]; then systemctl --user stop \"$4\" >/dev/null 2>&1; exit 0; fi; \
     off=; for u in $running; do m=${u#taste-vm-}; m=${m%.service}; \
     r=\"$2/$m.recheck\"; [ -f \"$r\" ] || continue; \
     timeout 30 sh \"$r\" due || continue; \
     timeout 60 sh \"$r\"; \
     machinectl --user poweroff \"$m\" >/dev/null 2>&1; off=\"$off $u\"; done; \
     [ -n \"$off\" ] || exit 0; \
     waited=0; while [ \"$waited\" -lt \"$3\" ]; do still=; \
     for u in $off; do systemctl --user is-active --quiet \"$u\" && still=1; done; \
     [ -n \"$still\" ] || break; sleep 1; waited=$((waited + 1)); done; \
     for u in $off; do systemctl --user is-active --quiet \"$u\" || continue; \
     m=${u#taste-vm-}; m=${m%.service}; systemctl --user thaw \"$u\" >/dev/null 2>&1; \
     machinectl --user terminate \"$m\" >/dev/null 2>&1 || \
     systemctl --user stop \"$u\" >/dev/null 2>&1; done; true";

/// How long the guests a closed window's watcher powered off get before
/// it terminates them ([`DEFERRED_SHUTDOWN_SCRIPT`]): every unit in a guest
/// stops in ten seconds ([`GUEST_STOP_DROPINS`]), so a minute is a guest
/// that is not going to.
pub const DEFERRED_POWER_OFF_WAIT: Duration = Duration::from_secs(60);

/// How often a closed window's watcher asks its workspace's marked guests
/// whether they are due to power off ([`DEFERRED_SHUTDOWN_SCRIPT`]), well
/// inside the [`GUEST_DUE_GRACE`] they give it.
pub const DETACHED_WATCH_EVERY: Duration = Duration::from_secs(60);

/// How long a bring-up waits for a deferred shutdown that went out as it
/// began ([`VmSession::settle_deferred_shutdown`]): the shutdown's own
/// minute for its guests ([`DEFERRED_POWER_OFF_WAIT`]), the re-checks it
/// runs before, and its terminates after.
pub const FIRED_SHUTDOWN_WAIT: Duration = Duration::from_secs(180);

/// What a closed window's deferred shutdown was when a bring-up looked
/// ([`VmSession::settle_deferred_shutdown`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredShutdown {
    /// None was set, or it has finished.
    Nothing,
    /// Its timer was still waiting, and was stopped: nothing went out.
    Cancelled,
    /// Its timer had fired and its service was powering the VMs off.
    Fired,
}

/// `systemctl show --property=Id,ActiveState,SubState` of a deferred
/// shutdown's `timer` and `service`, as what settling it would make of it
/// ([`DeferredShutdown`]): a timer active and `waiting` has not fired, and
/// is cancelled; a service up is one that has. A timer left `active (elapsed)` — set before timers were made
/// to go when they fire — is one that fired, whose service is read for
/// whether it is still at work.
fn deferred_shutdown_of(text: &str, timer: &str, service: &str) -> DeferredShutdown {
    let mut timer_waiting = false;
    let mut service_up = false;
    for block in text.split("\n\n") {
        let field = |name: &str| {
            block
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let (id, active, sub) = (field("Id"), field("ActiveState"), field("SubState"));
        if id == timer {
            timer_waiting = active == "active" && sub == "waiting";
        } else if id == service {
            service_up = matches!(
                active.as_str(),
                "active" | "activating" | "deactivating" | "reloading"
            );
        }
    }
    if service_up {
        DeferredShutdown::Fired
    } else if timer_waiting {
        DeferredShutdown::Cancelled
    } else {
        DeferredShutdown::Nothing
    }
}

/// The guest's user: Fedora CoreOS's default, uid 1000, and the one that
/// owns every checkout in the VM.
pub const GUEST_USER: &str = "core";
/// Where rootless podman's API socket is for that user, which is the far
/// end of every podman connection the IDE makes.
pub const GUEST_PODMAN_SOCKET: &str = "/run/user/1000/podman/podman.sock";
/// Characters of entropy in a VM name's slug.
pub const NAME_ENTROPY: usize = 6;
/// How long a VM found shutting down is given to finish before the ladder
/// gives up on it.
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(90);

/// How long a guest gets from `start` to a podman that answers over ssh.
/// A first boot without a golden base writes the whole guest before sshd
/// is up, and podman's user socket comes after login.
pub const READY_TIMEOUT: Duration = Duration::from_secs(240);

/// The systemd that proved this provisioner: 262's `systemd-vmspawn` runs
/// rootless (`--user`), registers with the user's `systemd-machined`, and
/// is powered off through it (docs/spikes/vmspawn.md). An older one is
/// refused by [`VmSession::available`] rather than tried.
pub const MIN_SYSTEMD: u32 = 262;

/// The unit-file environment variable a VM's unit carries its record's
/// path in ([`vmspawn_argv`]): how a running VM is attributed, by any
/// install of the IDE, to the record that says what it is. Ours, set on
/// our own unit; vmspawn does not read it.
pub const RECORD_ENV: &str = "TASTE_VM_RECORD";

/// `taste-<workspace-key>-` — what every VM of a workspace is named under.
pub fn vm_prefix(workspace_root: &Path) -> String {
    format!(
        "taste-{}-",
        taste_core::environment::workspace_key(workspace_root)
    )
}

/// A fresh VM name for a workspace: its prefix and [`NAME_ENTROPY`]
/// random characters.
pub fn mint_vm_name(workspace_root: &Path) -> Result<String> {
    Ok(format!(
        "{}{}",
        vm_prefix(workspace_root),
        taste_git::random_slug(NAME_ENTROPY)?
    ))
}

/// Where a workspace's checkouts live inside its VMs:
/// `/var/home/core/taste/<workspace-key>`. Under core's home because core
/// owns them (rootless podman, keep-id), and keyed like everything else so
/// two workspaces could never share a directory even if clause 5 let them
/// share a VM.
pub fn guest_workspace_dir(workspace_root: &Path) -> PathBuf {
    PathBuf::from(format!(
        "/var/home/{GUEST_USER}/taste/{}",
        taste_core::environment::workspace_key(workspace_root)
    ))
}

/// One environment's checkout inside a VM: the workspace directory and
/// the environment's id. The same path in every VM of the pool, so an
/// environment moved to a fresh VM lands where its agent's history says it
/// was.
pub fn guest_checkout_path(
    workspace_root: &Path,
    env: &taste_core::environment::EnvironmentId,
) -> PathBuf {
    guest_workspace_dir(workspace_root).join(env.as_str())
}

/// What a VM is, kept beside its disk as `<name>.machine.json`
/// ([`Vm::record_path`]): everything its vmspawn command is made of
/// ([`vmspawn_argv`]), and what the pool is read back from. Sizing is the
/// caller's ([`crate::sizing`]): this module runs what it is told to run.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MachineRecord {
    /// The VM's name: its machine in `systemd-machined`, its units, its
    /// hostname, and its podman connection ([`mint_vm_name`]).
    pub name: String,
    /// The workspace it serves, so a VM the IDE has forgotten is still
    /// attributable.
    pub workspace_root: PathBuf,
    pub vcpus: u32,
    pub memory_mib: u64,
    /// The vsock CID it was pinned to when it was made ([`mint_vsock_cid`]):
    /// where its ssh reaches it, and what `known_hosts` names it by.
    pub vsock_cid: u32,
    /// The guest release its disk was made from: a VM keeps that release
    /// for its whole life, and one behind the stream is flagged for its
    /// environments to move.
    pub release: String,
    /// The qcow2 it boots — an overlay on the release's golden base or on
    /// the pinned image (`crate::guest`), never the base itself, which
    /// every machine shares.
    pub disk: PathBuf,
    /// Where its credentials are, a file each, `0600`
    /// ([`place_credentials`]).
    pub credentials_dir: PathBuf,
    /// The credentials' names, which are what the guest is told them as.
    pub credentials: Vec<String>,
    /// Where its serial console is written, with vmspawn's own words: a
    /// guest that fails to come up is read here rather than guessed at.
    pub serial_log: PathBuf,
}

impl MachineRecord {
    pub fn read(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))
    }

    /// Written whole or not at all, and kept: a part file, synced, renamed
    /// into place, and the directory synced after, so a power cut leaves
    /// the old record or the new one — a rename that reached the disk
    /// before the bytes it names left an empty file, which no VM could be
    /// read back from.
    pub fn write(&self, path: &Path) -> Result<()> {
        use std::io::Write as _;
        let part = path.with_extension("json.part");
        let mut file =
            std::fs::File::create(&part).with_context(|| format!("writing {}", part.display()))?;
        file.write_all((serde_json::to_string_pretty(self)? + "\n").as_bytes())
            .and_then(|()| file.sync_all())
            .with_context(|| format!("writing {}", part.display()))?;
        std::fs::rename(&part, path).with_context(|| format!("writing {}", path.display()))?;
        if let Some(dir) = path.parent() {
            std::fs::File::open(dir)
                .and_then(|dir| dir.sync_all())
                .with_context(|| format!("syncing {}", dir.display()))?;
        }
        Ok(())
    }
}

/// Whether `name` is one a credential can have: systemd's own rule (a file
/// name, printable, no `:`) narrowed to what needs no quoting anywhere it
/// travels — a file name, vmspawn's `--load-credential=ID:PATH`, a
/// tmpfiles line — and kept to a length a person can read.
pub fn credential_name_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-~@".contains(&b))
}

/// `credentials` written into `dir`, a file each and `0600` from the first
/// byte, and their names back, for the record. vmspawn reads them by path
/// and hands each to qemu as an SMBIOS type 11 string read from a file of
/// its own, so no value — the private host key among them — is on any
/// command line (docs/spikes/vmspawn.md, finding 2).
pub fn place_credentials(credentials: Vec<Credential>, dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for credential in credentials {
        if !credential_name_valid(&credential.name) {
            bail!("{:?} cannot be a credential's name", credential.name);
        }
        write_private(&dir.join(&credential.name), &credential.value)?;
        names.push(credential.name);
    }
    Ok(names)
}

/// The unit a VM runs as.
pub fn vm_unit(name: &str) -> String {
    format!("taste-vm-{name}.service")
}

/// The unit that forwards a VM's podman socket ([`podman_forward_argv`]).
pub fn podman_unit(name: &str) -> String {
    format!("taste-podman-{name}.service")
}

/// The `systemd-run` arguments of a closed window's watcher
/// ([`VmSession::shutdown_deferred`]): a transient timer firing every
/// [`DETACHED_WATCH_EVERY`], and the service it starts running
/// [`DEFERRED_SHUTDOWN_SCRIPT`].
fn shutdown_timer_argv(workspace_root: &Path) -> Vec<String> {
    let unit = shutdown_unit(workspace_root);
    let every = DETACHED_WATCH_EVERY.as_secs().max(1);
    vec![
        "--user".to_string(),
        format!("--unit={unit}"),
        "--collect".into(),
        "--expand-environment=no".into(),
        format!("--on-active={every}"),
        format!("--timer-property=OnUnitActiveSec={every}"),
        "--timer-property=AccuracySec=1s".into(),
        format!(
            "--description=taste-ide: power off {}'s VMs when their guests say so",
            workspace_root.display()
        ),
        "--".into(),
        "sh".into(),
        "-c".into(),
        DEFERRED_SHUTDOWN_SCRIPT.into(),
        "taste-shutdown".into(),
        vm_prefix(workspace_root),
        disks_dir().display().to_string(),
        DEFERRED_POWER_OFF_WAIT.as_secs().to_string(),
        format!("{unit}.timer"),
    ]
}

/// The deferred shutdown's units for a workspace, a timer and the service
/// it starts, without their suffix ([`VmSession::shutdown_deferred`]).
fn shutdown_unit(workspace_root: &Path) -> String {
    format!(
        "taste-shutdown-{}",
        taste_core::environment::workspace_key(workspace_root)
    )
}

/// Where a VM's podman socket is forwarded to on this host:
/// `$XDG_RUNTIME_DIR/taste-ide/vm-<name>/podman.sock`, in a directory the
/// forward's unit makes and removes with itself (`RuntimeDirectory=`),
/// which only the user can enter. The path is the host's: the Flatpak's
/// runtime directory is at the same place.
pub fn podman_socket_path(name: &str) -> PathBuf {
    runtime_dir()
        .join(podman_runtime_dir(name))
        .join("podman.sock")
}

/// [`podman_socket_path`]'s directory, relative to the runtime directory,
/// as `RuntimeDirectory=` takes it.
fn podman_runtime_dir(name: &str) -> String {
    format!("taste-ide/vm-{name}")
}

/// The VM's unit's `/var/tmp`: a tmpfs of the unit's own, the user's
/// alone (`TemporaryFileSystem=`, which a user unit is given by a user
/// namespace of its own). Where vmspawn puts its copies of the
/// credentials ([`vmspawn_argv`]).
pub const VMSPAWN_TMP: &str = "/var/tmp:mode=0700";

/// How large a VM's serial log may grow before the IDE empties it: a
/// boot writes a few hundred KiB, and a guest that writes its console
/// without end fills no disk. The console's follower empties it, and
/// reads the emptied file as "the guest's console starts over".
pub const SERIAL_LOG_CAP: u64 = 32 * 1024 * 1024;

/// How long a stop of a VM's unit waits for its guest to power off before
/// the unit is ended by signal ([`vm_unit_stop`]). A guest's units each
/// stop in ten seconds and its user manager in fifteen
/// ([`GUEST_STOP_DROPINS`]), and the user's own manager gives all of its
/// units a minute at a logout (`user@.service`'s `TimeoutStopSec=`), so
/// the wait fits inside that with room for the guest's last writes.
pub const VM_UNIT_STOP_WAIT: Duration = Duration::from_secs(40);

/// The unit's own stop timeout: [`VM_UNIT_STOP_WAIT`] and a little for
/// what follows it, then systemd's `SIGKILL`.
pub const VM_UNIT_STOP_TIMEOUT: Duration = Duration::from_secs(50);

/// The properties that make a stop of `name`'s unit a power-off of its
/// guest. systemd-vmspawn meets `SIGTERM` by halting qemu ("Trying to halt
/// qemu", measured on 262.1: the guest's console ends mid-line, no
/// shutdown), and the unit's default `KillMode=control-group` sends
/// `SIGTERM` to qemu itself as well — either is a power cut. So:
///
/// - an **`ExecStop=`** that asks machined for the power-off (the same
///   ACPI power-down `machinectl poweroff` is everywhere else) and, when it
///   was taken, waits for vmspawn — the unit's main process, which exits
///   with qemu — for up to [`VM_UNIT_STOP_WAIT`] (`waitpid`, util-linux,
///   which [`VmSession::available`] asks for). A VM that already went down
///   by itself, or that machined does not have yet (vmspawn starting), has
///   no power-off to wait for, and the line succeeds at once rather than
///   failing the unit. The shell's `$` are `$$`, systemd's escape for one,
///   and `MAINPID` is read from the environment systemd gives a control
///   process, so nothing is expanded by systemd at all.
/// - **`KillMode=mixed`**: what is still there after it gets `SIGTERM` in
///   vmspawn alone, and qemu is ended only by the final `SIGKILL`.
/// - **`TimeoutStopSec=`** of [`VM_UNIT_STOP_TIMEOUT`].
///
/// A frozen unit cannot be stopped at all (systemd 262: "Cannot perform
/// operation on frozen unit"), so whoever stops one thaws it first
/// ([`VmSession::stop_unit`]).
pub fn vm_unit_stop(name: &str) -> [String; 3] {
    [
        "KillMode=mixed".into(),
        format!("TimeoutStopSec={}s", VM_UNIT_STOP_TIMEOUT.as_secs()),
        format!(
            "ExecStop=sh -c 'machinectl --user poweroff \"$$1\" >/dev/null 2>&1 && \
             waitpid --exited --timeout={} \"$$MAINPID\"; exit 0' taste-vm-stop {name}",
            VM_UNIT_STOP_WAIT.as_secs()
        ),
    ]
}

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        // SAFETY: getuid(2) cannot fail.
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })))
}

/// A VM unit's CPU and IO weight, against the 100 every other unit of the
/// user's has ([`vmspawn_argv`]).
pub const VM_WEIGHT: u32 = 20;

/// The `systemd-run` arguments that run `record` as a VM: a transient user
/// service, [`vm_unit`], running `systemd-vmspawn --user --keep-unit` on
/// the record's disk with the record's size, its pinned vsock CID, and its
/// credentials. What each choice is for:
///
/// - **`--collect`**, so a VM that stopped, however it stopped, leaves no
///   unit to be cleared before the next start; the serial log keeps what
///   it said.
/// - **`--expand-environment=no`**, so a `$` in a path is a `$`.
/// - **stdout to the serial log** — the console is read-only on the
///   serial port, which is where Fedora CoreOS writes — and stderr with
///   it, so vmspawn's own refusal is read in the same place as a guest's.
///   Appended (`O_APPEND`), not `truncate:`, so that the IDE may cut the
///   file short under a running VM and the next write lands at its new
///   end rather than past a hole: the IDE empties it before each start
///   ([`VmSession::start`]), and again whenever it passes
///   [`SERIAL_LOG_CAP`], since what a guest writes to its console is
///   otherwise without limit.
/// - **A `/var/tmp` of its own, in memory** ([`VMSPAWN_TMP`]): vmspawn
///   copies each credential into `/var/tmp/vmspawn-smbios-XXXXXX` for
///   qemu to read — the guest's private host key among them — and on the
///   host's `/var/tmp` a crash or a power cut left the copy on the disk
///   for good. The path is vmspawn's own, not `$TMPDIR`'s (262 ignores
///   it, measured), so the unit is given its own mount namespace with a
///   tmpfs there instead, which goes with the unit however it ends.
/// - **`IOAccounting=yes`**, for the disk's sparkline ([`VmSession::vm_stats`]).
/// - **A fifth of a desktop app's CPU and IO weight** ([`VM_WEIGHT`]), so a
///   VM's work yields to the user's own under contention and takes the
///   whole machine when nothing else wants it. At the default weight a
///   VM's six busy vCPUs and its disk, a firmware build beside a sync of a
///   hundred thousand files, competed as an equal with the desktop and
///   lagged the whole machine (David, 2026-12-13: "ensure it doesn't
///   consume all IO and CPU … Or deprioritize it"). A weight, not a quota:
///   a cap would slow the build when the machine is idle, which is when it
///   should be fastest.
/// - **[`RECORD_ENV`]**, the record's path, so a running VM is attributed
///   to it by whichever install of the IDE asks ([`VmSession::running_memory`]).
/// - **`--tpm=no`** — nothing in the guest seals anything — and
///   **`--pass-ssh-key=no`**: vmspawn's own key comes with a drop-in that
///   points sshd at that key alone, past the `authorized_keys.d` the IDE's
///   key is written into (docs/spikes/vmspawn.md, finding 7).
/// - **`--network-user-mode`**: the guest's network in qemu, off the
///   host's bridges, with no inbound door.
/// - **`--efi-nvram-state=off`**: the firmware's variables kept for the
///   run alone, not in a file beside the disk that would outlive the VM.
///   Fedora CoreOS boots from its disk's fallback loader, so every boot
///   from the firmware's template is as its first was.
/// - **A stop of the unit is the guest's power-off** ([`vm_unit_stop`]):
///   whoever stops it — the IDE's fallbacks, the user's manager at a
///   logout or a host shutdown, a person with `systemctl` — the guest
///   shuts down as it does for `machinectl poweroff`, rather than losing
///   its power with its filesystem and podman's storage mid-write.
pub fn vmspawn_argv(record: &MachineRecord, record_path: &Path) -> Result<Vec<String>> {
    if record.name.is_empty()
        || record
            .name
            .contains(|c: char| c.is_whitespace() || c == '/')
    {
        bail!("{:?} cannot be a VM's name", record.name);
    }
    if record.vcpus == 0 || record.memory_mib == 0 {
        bail!("a VM needs at least one vCPU and some memory");
    }
    if record.vsock_cid < 3 {
        bail!("vsock CID {} is reserved", record.vsock_cid);
    }
    for name in &record.credentials {
        if !credential_name_valid(name) {
            bail!("{name:?} cannot be a credential's name");
        }
    }
    let mut argv: Vec<String> = vec![
        "--user".into(),
        format!("--unit={}", vm_unit(&record.name)),
        "--collect".into(),
        "--expand-environment=no".into(),
        format!(
            "--description=taste-ide VM {} for {}",
            record.name,
            record.workspace_root.display()
        ),
        "-p".into(),
        format!("StandardOutput=append:{}", record.serial_log.display()),
        "-p".into(),
        "StandardError=inherit".into(),
        "-p".into(),
        "IOAccounting=yes".into(),
        "-p".into(),
        format!("CPUWeight={VM_WEIGHT}"),
        "-p".into(),
        format!("IOWeight={VM_WEIGHT}"),
        "-p".into(),
        format!("Environment=\"{RECORD_ENV}={}\"", record_path.display()),
        "-p".into(),
        format!("TemporaryFileSystem={VMSPAWN_TMP}"),
    ];
    for property in vm_unit_stop(&record.name) {
        argv.push("-p".into());
        argv.push(property);
    }
    argv.extend([
        "--".into(),
        "systemd-vmspawn".into(),
        "--user".into(),
        "--keep-unit".into(),
        format!("--machine={}", record.name),
        format!("--image={}", record.disk.display()),
        "--image-format=qcow2".into(),
        format!("--ram={}M", record.memory_mib),
        format!("--cpus={}", record.vcpus),
        "--tpm=no".into(),
        "--pass-ssh-key=no".into(),
        "--network-user-mode".into(),
        "--console=read-only".into(),
        "--console-transport=serial".into(),
        "--efi-nvram-state=off".into(),
        format!("--vsock-cid={}", record.vsock_cid),
    ]);
    for name in &record.credentials {
        argv.push(format!(
            "--load-credential={name}:{}",
            record.credentials_dir.join(name).display()
        ));
    }
    Ok(argv)
}

/// The `systemd-run` arguments for a VM's podman forward: a user service,
/// [`podman_unit`], running `ssh -N` to the VM over vsock with the
/// workspace's key, forwarding the guest's rootless podman socket to
/// [`podman_socket_path`] — a socket only the user can open
/// (`StreamLocalBindMask=0177`) in a directory the unit makes and removes
/// with itself. podman's remote connection takes `ssh://` or `unix://`,
/// not vsock (docs/spikes/vmspawn.md, finding 6), and this keeps ssh end to
/// end. Bound to its VM's unit, so it stops when the VM does, and restarted
/// whenever it drops while the VM runs.
pub fn podman_forward_argv(keys: &Keys, name: &str, cid: u32) -> Vec<String> {
    let spec = format!(
        "{}:{GUEST_PODMAN_SOCKET}",
        podman_socket_path(name).display()
    );
    let mut argv: Vec<String> = vec![
        "--user".into(),
        format!("--unit={}", podman_unit(name)),
        "--collect".into(),
        "--expand-environment=no".into(),
        format!("--description=taste-ide podman socket of VM {name}"),
        "-p".into(),
        format!("BindsTo={}", vm_unit(name)),
        "-p".into(),
        format!("After={}", vm_unit(name)),
        "-p".into(),
        "Restart=always".into(),
        "-p".into(),
        "RestartSec=2".into(),
        "-p".into(),
        "StartLimitIntervalSec=0".into(),
        "-p".into(),
        format!("RuntimeDirectory={}", podman_runtime_dir(name)),
        "-p".into(),
        "RuntimeDirectoryMode=0700".into(),
        "--".into(),
        "ssh".into(),
    ];
    argv.extend(keys.forward_args(
        SshAddr::Vsock(cid),
        &[spec],
        &["StreamLocalBindUnlink=yes", "StreamLocalBindMask=0177"],
    ));
    argv
}

/// A vsock CID for a new VM: drawn at random from the 32-bit space, past
/// the reserved few and the low numbers other tools count up from, and
/// none of `taken`. Pinned in its record for the VM's life, since its
/// host key is known by it; a CID another program's VM holds is a start
/// that fails at once, and says so in the serial log.
pub fn mint_vsock_cid(taken: &[u32]) -> Result<u32> {
    loop {
        let mut bytes = [0u8; 4];
        getrandom::fill(&mut bytes).context("drawing a vsock CID")?;
        let cid = 0x0100_0000 + u32::from_le_bytes(bytes) % 0xF000_0000;
        if !taken.contains(&cid) {
            return Ok(cid);
        }
    }
}

/// The size a VM's disk stays under until the VM first boots: a qcow2
/// overlay as `qemu-img create` makes it is a few hundred KiB, and a first
/// boot writes hundreds of MiB.
const NEVER_BOOTED: u64 = 16 * 1024 * 1024;

/// Where the VMs' disks and records live:
/// `$XDG_DATA_HOME/taste-ide/guests/machines`, beside the base images they
/// overlay. Data, not state: a disk is derived and disposable, the way
/// every VM is.
pub fn disks_dir() -> PathBuf {
    crate::guest::images_dir().join("machines")
}

/// The networks a guest may not reach: RFC1918, link-local, and the
/// carrier-grade NAT range, which is where every Tailscale address is.
///
/// A random VM on the internet cannot reach the user's router, NAS,
/// printer, or tailnet. A VM on their laptop can, and that is the one
/// place the standard this design is held to leaks (docs/ENVIRONMENTS.md
/// → "Isolation").
pub const PRIVATE_NETWORKS: [&str; 5] = [
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
    "100.64.0.0/10",
];
/// The IPv6 half of the same, for what is neither TCP nor UDP. Those two
/// are held to [`GLOBAL_UNICAST_V6`] instead, which is narrower; ICMPv6 is
/// let through everywhere, since neighbour discovery is ICMPv6 to
/// link-local and multicast addresses, and the guest's IPv6 is nothing
/// without it.
pub const PRIVATE_NETWORKS_V6: [&str; 2] = ["fc00::/7", "fe80::/10"];
/// The only IPv6 a guest's TCP and UDP may reach: global unicast. qemu's
/// user-mode network gives the guest IPv6 in `fec0::/64`, outside both of
/// [`PRIVATE_NETWORKS_V6`], and answers at `fec0::2` with this host's own
/// `::1` — where the IDE's port tunnels and relays listen, other projects'
/// among them. A list of ranges to refuse is a list that misses one, so
/// for the two protocols anything is reached by, it is a list of the one
/// range to allow.
pub const GLOBAL_UNICAST_V6: &str = "2000::/3";
/// Where a guest on this machine resolves names: qemu's user-mode
/// network answers DNS at these two addresses of its own, and passes the
/// queries to this host's resolver. The only private addresses DNS is let
/// through to.
pub const USER_MODE_RESOLVERS: [&str; 2] = ["10.0.2.3", "fec0::3"];
/// A cloud guest's metadata server, which is also its resolver, its DHCP
/// server, and its clock.
pub const METADATA_SERVER: &str = "169.254.169.254";

/// What the guest is, on first boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestSpec {
    /// The public half of the key the IDE will reach this VM with. The
    /// private half never leaves the host, and the VM never holds a
    /// credential of the user's — that is the boundary this whole design
    /// defends.
    pub ssh_public_key: String,
    /// The guest's hostname, which is the VM's name.
    pub hostname: String,
    /// Refuse traffic to the user's own network.
    ///
    /// **Enforced in the guest, and that limit is worth stating plainly.**
    /// The right place is the host, outside the VM, where a compromised
    /// guest cannot reach it — and there is no way to say it there:
    /// vmspawn's user-mode network is qemu's, which has no egress filter
    /// vmspawn exposes, and a host firewall rule would need root, which
    /// this design has nowhere.
    ///
    /// So it is nftables inside the guest. That stops the threat that
    /// actually exists — project code in a container reaching the LAN,
    /// since containers do not get `NET_ADMIN` and a repo-supplied config
    /// asking for it is refused — and does not stop someone who has become
    /// root in the guest itself. Host-side enforcement is the hardening
    /// this wants next, and it is not done.
    pub deny_private_networks: bool,
    /// The guest's ssh host key, when the IDE minted one ([`Keys`]). With
    /// it, the guest's identity is known before it boots; without it, sshd
    /// mints its own on first boot and the first connection has to trust
    /// whatever it finds.
    pub host_key: Option<HostKey>,
    /// A cloud guest's metadata server, 169.254.169.254, is its DHCP and
    /// time server as well as its resolver, so those two are let through
    /// the private-network refusal above; its HTTP port is not, since it
    /// serves this config — host key and all — to anything that asks.
    pub metadata_server: bool,
}

/// The systemd drop-ins that make the guest stop in seconds rather than
/// in minutes: written by a new VM's credentials, and by
/// [`VmSession::tune_guest`] into one that predates them.
pub const GUEST_STOP_DROPINS: [(&str, &str); 3] = [
    (
        "/etc/systemd/system.conf.d/10-taste-stop.conf",
        "[Manager]\nDefaultTimeoutStopSec=10s\n",
    ),
    (
        "/etc/systemd/user.conf.d/10-taste-stop.conf",
        "[Manager]\nDefaultTimeoutStopSec=10s\n",
    ),
    (
        "/etc/systemd/system/user@.service.d/10-taste-stop.conf",
        "[Service]\nTimeoutStopSec=15s\n",
    ),
];

/// The guest's inotify limits, raised: every dev server, bundler, test
/// watcher, language server, and editor in its containers takes watches
/// and instances from one per-user pool, and the kernel's defaults (128
/// instances) are what agents kept running into as "too many open files"
/// and ENOSPC from a watcher (David, 2026-09-23: "We should set the VM OS
/// file watch limits high. It's a common issue agents are running
/// into"). The VM is the environment's own machine, and a watch costs
/// about a kilobyte of kernel memory, so a million of them is a gigabyte
/// at the very worst. Written by a new VM's credentials, and by
/// [`VmSession::tune_guest`] — and applied at once — into
/// one that predates it.
pub const GUEST_INOTIFY_SYSCTL: (&str, &str) = (
    "/etc/sysctl.d/90-taste-inotify.conf",
    "fs.inotify.max_user_watches = 1048576\nfs.inotify.max_user_instances = 8192\nfs.inotify.max_queued_events = 65536\n",
);

/// The guest's sshd, sized for its one client. Every git transfer, port
/// tunnel, and podman connection the IDE makes arrives from one address —
/// the host, through the VM's user-mode network — and sshd's defaults are
/// for a server facing strangers: past ten handshakes in flight
/// (`MaxStartups 10:30:100`) it began dropping them, which a sync with
/// six submodules did ("kex_exchange_identification: read: Connection
/// reset by peer", 2026-10-09); and its per-source penalties would answer
/// a few failed connections by refusing that one address — the IDE,
/// whole — for up to ten minutes. And git's transfers share one
/// connection (`Keys::git_ssh_command`), where sshd's ten sessions a
/// connection would refuse the eleventh outright rather than queue it. The door is loopback on the host and a
/// key only the workspace holds, so neither limit guards anything here.
/// Read before Fedora's own drop-ins (sshd takes the first value it sees).
/// Written by a new VM's credentials, and into one that predates it at
/// bring-up ([`VmSession::tune_guest`]), sshd reloaded.
pub const GUEST_SSHD_CONF: (&str, &str) = (
    "/etc/ssh/sshd_config.d/10-taste-ide.conf",
    "# Written by taste-ide: the IDE on this VM's host is its only client.\n\
     MaxStartups 200:30:400\nPerSourceMaxStartups none\nPerSourcePenalties no\n\
     MaxSessions 100\n",
);

/// The guest's user podman service, at the out-of-memory killer's
/// [`taste_core::oom::WORKLOAD_SCORE`]: every process a `podman exec`
/// starts takes the score the service started with, so whatever an
/// environment runs is what the killer takes first, and the IDE's own
/// processes lower themselves out of its way (`taste_core::oom`). Written
/// by a new VM's credentials, and into one that predates it at bring-up
/// ([`VmSession::tune_guest`]), the service restarted then
/// — before the IDE has anything attached to it — since it reads the
/// score once, when it starts.
pub const GUEST_PODMAN_OOM: (&str, &str) = (
    "/etc/systemd/user/podman.service.d/10-taste-oom.conf",
    "[Service]\nOOMScoreAdjust=1000\n",
);

/// The guest's podman makes no kernel keyring for a container, nor for an
/// exec into one, which otherwise takes a session keyring each. The guest
/// allows its user 200 keys, and a key is held as long as any process
/// that has it, a zombie included: a day of Kubernetes conformance runs
/// left 359 zombies under one container's `sleep`, the 200 ran out, and
/// every exec into the VM's containers failed with crun's "join keyctl:
/// Disk quota exceeded" (2026-12-07). Nothing the IDE or a dev container
/// runs uses a container's keyring. Measured in the guest: with this, a
/// run and an exec take no key. Written by a new VM's credentials, and
/// into one that predates it at bring-up ([`VmSession::tune_guest`]),
/// podman's service restarted with [`GUEST_PODMAN_OOM`]'s, since it reads
/// its configuration when it starts; a container keeps the setting it was
/// made with.
pub const GUEST_PODMAN_KEYRING: (&str, &str) = (
    "/etc/containers/containers.conf.d/10-taste-keyring.conf",
    "[containers]\nkeyring = false\n",
);

/// Where the guest's podman finds the init it puts in front of a kept-up
/// container (`supervisor::KEEP_UP_INIT`): a copy of its own catatonit,
/// labelled `container_file_t`. The original is `bin_t`, which a
/// container in `container_t` may execute and one in
/// `container_engine_t` — the domain nesting asks for
/// (`security::NESTING_RUN_ARGS`) — may not, so every container of a
/// config that runs podman inside failed at its start with "exec
/// container process `/run/podman-init`: Permission denied" from
/// 2026-12-07, when the init came in, until 2026-12-10. Measured in the
/// guest: the same binary, relabelled, starts under both domains. The
/// copy is made, and its label kept, at every bring-up
/// ([`guest_tuning_script`]), since a guest image's update may bring a
/// new catatonit.
pub const GUEST_PODMAN_INIT: &str = "/var/lib/taste/podman-init";

/// podman told to use [`GUEST_PODMAN_INIT`] for every `--init` — a single
/// container's, a Compose service's `init: true`, and the keeper's — in a
/// new VM's files and an old one's tuning, the service restarted when it
/// is new, as [`GUEST_PODMAN_KEYRING`]'s is. A container keeps the init it
/// was made with, so one made before this is made again.
pub const GUEST_PODMAN_INIT_CONF: (&str, &str) = (
    "/etc/containers/containers.conf.d/10-taste-init.conf",
    "[containers]\ninit_path = \"/var/lib/taste/podman-init\"\n",
);

/// The guest's idle power-off: a timer, every minute, that decides
/// whether the VM may go, and powers it off when it may.
///
/// **While the IDE is here, never.** The IDE holds a connection for as
/// long as it lives — its agents' `podman exec`s — so that is the sign of
/// it. On this machine podman's connections reach the guest through one
/// ssh that lives as long as the VM (`podman_forward_argv`), so it is a
/// client of podman's own socket that counts, not a session; on a cloud
/// host, where podman runs over ssh, a session on port 22 is one.
///
/// **The keeper is not the IDE**, though its attachments are clients just
/// the same (`taste_serve::keeper`): it writes [`GUEST_KEEPER_MARKER`] once
/// it holds the folder and has attached, and while that is there the
/// clients count for nothing, so the rules below run as they would with
/// no client at all — the agents' busy markers hold the VM up, and the
/// ceiling counts from the first look that found the marker. A returning
/// window removes it before it uses the VM
/// ([`VmSession::keeper_mark`]), a keeper that crashed included.
///
/// **Once it has gone, the work in the VM goes on**, however the IDE left
/// — closed, crashed, killed, logged out of (David, 2026-12-02: "let
/// things continue running while the IDE is detached"; "I explicitly want
/// to allow an agent to continue working and builds to continue running
/// through an IDE restart"). A VM on this machine powers off once its
/// containers have been quiet for [`DETACHED_QUIET_OFF`] since the IDE
/// left, or [`DETACHED_CEILING`] after it left whatever is running,
/// whichever comes first; a cloud host [`CLOUD_DETACHED_CEILING`] after it
/// left, busy or not ("For cloud VMs, I'd like to let them run for at
/// least a week on their own"). A guest is a cloud host when its config
/// says so ([`GUEST_CLOUD_FLAG`], written by [`cloud_ignition`] alone).
///
/// **Quiet** is two things. No fresh busy marker (`taste_core::busy`: a
/// file of `<until> <reason>` under [`taste_core::busy::GUEST_DIR`] here,
/// or [`taste_core::busy::CONTAINER_DIR`] in any running container, read
/// as `core` through `/proc/<pid>/root`) — what knows it is working says
/// so, an agent's turn or a task's run (David, 2026-12-02: "Can we also ask
/// the agent?"). And, failing one, the containers using less than
/// [`GUEST_BUSY_PERMILLE`] per mille of one CPU over the minute since the
/// last look: the CPU time of `core`'s user manager, read from its cgroup's
/// `cpu.stat`, which every container, its conmon, and podman's service sit
/// under, and which counts what a container that has exited used too. Not
/// the load average, which counts the guest's own housekeeping and
/// processes waiting on the disk, and moves by whole processes rather than
/// by how much they ran; not `podman stats`, which asks the service the
/// IDE's presence is judged by. A build is hundreds of per mille, an idle
/// agent or a `sleep infinity` none. Markers never hold a VM past the
/// ceiling.
///
/// **Every time is read off `/proc/uptime`**, the boot clock, which a
/// change of the wall clock does not move; a time in its state that this
/// boot has not reached is forgotten. Its state is in `/run`, so a boot
/// starts it over.
///
/// **A grace before the power-off** ([`GUEST_DUE_GRACE`]): a VM whose
/// window marked it disposable at its close has a re-check to run before
/// it goes down, with its containers stopped, which the host's watcher
/// runs once the guest says it is due ([`VmSession::shutdown_deferred`]);
/// the guest waits that long for it before it powers off by itself.
///
/// **What it found is in [`GUEST_IDLE_STATE`]** every minute, for the IDE
/// to read — a launch's sweep of other projects' VMs stops only one that is
/// quiet or past its time ([`DetachedStatus`]). Written by a new VM's
/// credentials, and into one that predates it at bring-up
/// ([`VmSession::tune_guest`]); a cloud host has it from its Ignition
/// config.
pub const GUEST_IDLE_OFF_SCRIPT_PATH: &str = "/usr/local/bin/taste-idle-off";
pub static GUEST_IDLE_OFF_SCRIPT: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    GUEST_IDLE_OFF_TEMPLATE
        .replace("@QUIET@", &DETACHED_QUIET_OFF.as_secs().to_string())
        .replace("@CEILING@", &DETACHED_CEILING.as_secs().to_string())
        .replace(
            "@CLOUD_CEILING@",
            &CLOUD_DETACHED_CEILING.as_secs().to_string(),
        )
        .replace("@GRACE@", &GUEST_DUE_GRACE.as_secs().to_string())
        .replace("@PERMILLE@", &GUEST_BUSY_PERMILLE.to_string())
        .replace("@CLOUD_FLAG@", GUEST_CLOUD_FLAG)
        .replace("@CGROUP@", GUEST_WORKLOAD_CGROUP)
        .replace("@GUEST_BUSY@", taste_core::busy::GUEST_DIR)
        .replace("@CONTAINER_BUSY@", taste_core::busy::CONTAINER_DIR)
        .replace("@REASON_MAX@", &taste_core::busy::REASON_MAX.to_string())
        .replace("@GUEST_USER@", GUEST_USER)
        .replace("@SOCKET@", GUEST_PODMAN_SOCKET)
        .replace("@KEEPER_MARKER@", GUEST_KEEPER_MARKER)
        .replace("@STATE_DIR@", GUEST_IDLE_STATE_DIR)
});

/// How long a VM on this machine runs on once the IDE has left and its
/// containers have gone quiet ([`GUEST_IDLE_OFF_SCRIPT`]). Quiet counts
/// from the later of the IDE leaving and the last busy minute, so a
/// relaunch of the IDE, however quiet the VM had been, finds it up.
pub const DETACHED_QUIET_OFF: Duration = Duration::from_secs(30 * 60);

/// How long a VM on this machine runs on after the IDE left, whatever is
/// running in it ([`GUEST_IDLE_OFF_SCRIPT`]): a VM's memory is committed
/// for as long as it runs, and a build or an agent left at work overnight
/// is done by morning or is not going to be.
pub const DETACHED_CEILING: Duration = Duration::from_secs(8 * 3600);

/// How long a cloud host runs on after the IDE left, busy or not
/// ([`GUEST_IDLE_OFF_SCRIPT`]). While the IDE is attached, one with no
/// running container is stopped after ten minutes instead
/// (`EnvironmentRegistry::CLOUD_IDLE_STOP`).
pub const CLOUD_DETACHED_CEILING: Duration = Duration::from_secs(7 * 86_400);

/// How long a guest that is due to power off waits before it does it
/// itself: the host's watcher looks every minute, and runs a disposable
/// marker's re-check before it powers the VM off ([`VmSession::shutdown_deferred`]).
pub const GUEST_DUE_GRACE: Duration = Duration::from_secs(180);

/// The containers' CPU, in per mille of one CPU over a minute, at and
/// above which the minute was busy ([`GUEST_IDLE_OFF_SCRIPT`]): a twentieth
/// of a CPU.
pub const GUEST_BUSY_PERMILLE: u32 = 50;

/// The cgroup every container in a guest runs under: `core`'s user
/// manager, where rootless podman puts each container's scope and its
/// conmon, and its own service.
pub const GUEST_WORKLOAD_CGROUP: &str =
    "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service";

/// The file that makes a guest a cloud host to its idle power-off,
/// written by [`cloud_ignition`].
pub const GUEST_CLOUD_FLAG: &str = "/etc/taste/cloud";

/// The keeper's word to the guest that the podman clients it finds are a
/// keeper's and not the IDE's ([`GUEST_IDLE_OFF_SCRIPT`]): a file in
/// [`GUEST_USER`]'s runtime directory, which is there for as long as the
/// podman socket the keeper attaches through is (`core` lingers), is
/// [`GUEST_USER`]'s own to write over ssh with no sudo and no new guest
/// configuration — so a VM running when this was written needs only its
/// script brought up to date ([`VmSession::tune_guest`]) — and is on a
/// tmpfs, so no boot inherits it from the last. Root only asks whether it
/// is there, never reads it. What is in it is the keeper's token, so one
/// keeper's exit never removes the next one's.
pub const GUEST_KEEPER_MARKER: &str = "/run/user/1000/taste-keeper";

/// Where the idle power-off keeps its state, in the guest.
pub const GUEST_IDLE_STATE_DIR: &str = "/run/taste-idle";

/// What the idle power-off found at its last look, for the IDE
/// ([`DetachedStatus`]): `key=value` lines, times in seconds ago.
pub const GUEST_IDLE_STATE: &str = "/run/taste-idle/state";

/// What [`VmSession::keeper_mark`] does to the guests' [`GUEST_KEEPER_MARKER`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeeperMark {
    /// A keeper holds the folder and has attached: the marker written,
    /// holding this token (`<pid>-<started ms>`, digits and dashes).
    Set(String),
    /// That keeper is going: the marker removed if it still holds its token
    /// — a later keeper's is not this one's to remove.
    Clear(String),
    /// A window is back: the marker removed whoever wrote it, a keeper that
    /// crashed included, before the window uses the VM.
    ClearAny,
}

/// How long [`VmSession::keeper_mark`] gives each guest.
pub const KEEPER_MARK_TIMEOUT: Duration = Duration::from_secs(8);

/// The shell line, for the guest user's shell, that does `mark` to the
/// marker at `path`; `None` for a token that is not digits and dashes,
/// which would not be a keeper's and would not be safe on a command line.
pub fn keeper_mark_command(path: &str, mark: &KeeperMark) -> Option<String> {
    let token_ok =
        |token: &str| !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit() || b == b'-');
    Some(match mark {
        KeeperMark::Set(token) if token_ok(token) => {
            format!("umask 077 && printf '%s\\n' {token} > {path}.part && mv -f {path}.part {path}")
        }
        KeeperMark::Clear(token) if token_ok(token) => {
            format!("if [ \"$(cat {path} 2>/dev/null)\" = {token} ]; then rm -f {path}; fi")
        }
        KeeperMark::ClearAny => format!("rm -f {path}"),
        KeeperMark::Set(_) | KeeperMark::Clear(_) => return None,
    })
}

/// What a guest's idle power-off said at its last look
/// ([`GUEST_IDLE_STATE`]), read by the IDE over ssh
/// ([`VmSession::detached_status`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DetachedStatus {
    /// A cloud host, whose only rule is the week.
    pub cloud: bool,
    /// The IDE was here: a client of podman's socket, or an ssh session,
    /// and no keeper's marker.
    pub ide_here: bool,
    /// A keeper's marker was there ([`GUEST_KEEPER_MARKER`]): whatever
    /// clients there were are a keeper's, so the IDE is gone.
    pub keeper: bool,
    /// How long ago the IDE left, in seconds; `None` while it is here.
    pub left: Option<u64>,
    /// How long ago the containers last had a busy minute or a fresh
    /// marker, in seconds.
    pub idle: u64,
    /// The containers' CPU over the last minute, per mille of one CPU.
    pub cpu: u32,
    /// Past its time: it powers off within the grace, or has been told to.
    pub due: bool,
    /// When it powers off as things stand, in seconds from the look.
    pub off_in: Option<u64>,
    /// The fresh markers' reasons (`taste_core::busy`).
    pub markers: Vec<String>,
}

impl DetachedStatus {
    /// The state file's lines read; `None` when they are not the idle
    /// power-off's (a guest from before it wrote them, or no answer).
    pub fn parse(text: &str) -> Option<Self> {
        let mut status = Self::default();
        let mut seen = false;
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let number = || value.trim().parse::<u64>().ok();
            match key {
                "where" => {
                    seen = true;
                    status.cloud = value == "cloud";
                }
                "ide" => status.ide_here = value == "here",
                "keeper" => status.keeper = value == "here",
                "left" => status.left = number(),
                "idle" => status.idle = number().unwrap_or(0),
                "cpu" => status.cpu = number().map_or(0, |n| n.min(u64::from(u32::MAX)) as u32),
                "due" => status.due = value == "yes",
                "off_in" => status.off_in = number(),
                "marker" if !value.trim().is_empty() => status.markers.push(value.to_string()),
                _ => {}
            }
        }
        seen.then_some(status)
    }

    /// Whether anything in the VM is working now: a fresh marker, or a
    /// busy minute within the last [`SWEEP_QUIET_AFTER`].
    pub fn working(&self) -> bool {
        !self.markers.is_empty() || self.idle < SWEEP_QUIET_AFTER.as_secs()
    }

    /// What is working, in words: the markers' reasons, or the CPU.
    pub fn working_words(&self) -> String {
        if !self.markers.is_empty() {
            self.markers.join("; ")
        } else if self.cpu >= GUEST_BUSY_PERMILLE {
            format!(
                "its containers are using {:.0}% of a CPU",
                f64::from(self.cpu) / 10.0
            )
        } else {
            "its containers were busy in the last few minutes".to_string()
        }
    }
}

/// How long without a busy minute a launch's sweep takes a VM's containers
/// to be quiet: two of the guest's looks, so one quiet minute in a build
/// does not count.
pub const SWEEP_QUIET_AFTER: Duration = Duration::from_secs(150);

/// How long a VM's window has to have been closed before the VM is a spot
/// instance: stopped, working or not, for another project that needs the
/// host's room (`EnvironmentRegistry::room_vms`). Until then it runs on
/// for its work, and a project that needs the room waits for it, with a
/// Stop Now that does not.
pub const SPOT_AFTER: Duration = Duration::from_secs(10 * 60);

/// What a launch's sweep of other projects' VMs does with one that no
/// window owns (`EnvironmentRegistry::stop_unowned_vms`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SweepVerdict {
    /// Stopped, and why.
    Stop(String),
    /// Left running: within its time after its IDE left, and working.
    Keep(String),
}

/// The sweep's decision on an unowned VM from what its guest said: kept
/// while it is working and not past its time, stopped otherwise — and
/// stopped when it said nothing, a guest from before the idle power-off
/// wrote its state, which powers off five minutes after the IDE in any
/// case, or one that did not answer.
pub fn sweep_verdict(status: Option<&DetachedStatus>) -> SweepVerdict {
    let Some(status) = status else {
        return SweepVerdict::Stop("it did not say whether anything in it is working".into());
    };
    if status.due {
        return SweepVerdict::Stop("it is past its time".into());
    }
    if status.working() {
        return SweepVerdict::Keep(status.working_words());
    }
    SweepVerdict::Stop("nothing in it is working".into())
}

const GUEST_IDLE_OFF_TEMPLATE: &str = r#"#!/bin/sh
# The guest's idle power-off, every minute. Written by the IDE
# (taste_devcontainer::provision::GUEST_IDLE_OFF_SCRIPT, which says why);
# a change here is a change there.
#
# Never while the IDE is here: a client of podman's socket, or an ssh
# session on port 22 on a cloud host, unless @KEEPER_MARKER@ says the
# clients are the keeper's, which is not the IDE. Once it has gone, a VM on the user's
# machine powers off when its containers have been quiet for @QUIET@ s,
# or @CEILING@ s after the IDE left; a cloud host @CLOUD_CEILING@ s after.
# Quiet: no fresh busy marker ("<until> <reason>" files in @GUEST_BUSY@
# here and @CONTAINER_BUSY@ in each running container, until on the boot
# clock) and the containers under @GUEST_USER@'s manager under @PERMILLE@
# per mille of a CPU. Every time is off /proc/uptime. What it found goes
# to @STATE_DIR@/state.
set -u
root=${TASTE_IDLE_ROOT:-}
quiet_after=${TASTE_IDLE_QUIET:-@QUIET@}
ceiling=${TASTE_IDLE_CEILING:-@CEILING@}
cloud_ceiling=${TASTE_IDLE_CLOUD_CEILING:-@CLOUD_CEILING@}
grace=${TASTE_IDLE_GRACE:-@GRACE@}
dir=$root@STATE_DIR@
mkdir -p "$dir" || exit 0
rm -f "$root/run/taste-idle-since"
num() { case ${1:-} in ''|*[!0-9]*) return 1 ;; esac; }
now=$(cut -d. -f1 "$root/proc/uptime" 2>/dev/null)
num "$now" || exit 0
# A time this boot has not reached is not this boot's, and is forgotten.
past() { v=$(cat "$dir/$1" 2>/dev/null) && num "$v" && [ "$v" -le "$now" ] && echo "$v"; }
where=local
[ -f "$root@CLOUD_FLAG@" ] && where=cloud
markers=$dir/markers.$$
: > "$markers"
trap 'rm -f "$markers"' EXIT
say() {
  {
    echo "where=$where"
    for line in "$@"; do echo "$line"; done
    sed 's/^/marker=/' "$markers"
  } > "$dir/state.part" && chmod 644 "$dir/state.part" && mv -f "$dir/state.part" "$dir/state"
}

# The containers' CPU since the last look, in per mille of one CPU.
cpu=0
usage=$(awk '$1 == "usage_usec" { print $2 }' "$root@CGROUP@/cpu.stat" 2>/dev/null)
if num "$usage"; then
  was= at=
  { read -r was at < "$dir/cpu"; } 2>/dev/null
  if num "$was" && num "$at" && [ "$at" -lt "$now" ] && [ "$usage" -ge "$was" ]; then
    cpu=$(( (usage - was) / (now - at) / 1000 ))
  fi
  echo "$usage $now" > "$dir/cpu"
fi
[ "$cpu" -ge @PERMILLE@ ] && echo "$now" > "$dir/busy"

# The keeper's attachment is a client too, and is not the IDE: its marker,
# written by @GUEST_USER@ and only looked at, makes the clients count for
# nothing.
keeper=
[ -f "$root@KEEPER_MARKER@" ] && [ ! -L "$root@KEEPER_MARKER@" ] && keeper=keeper=here
if [ -z "$keeper" ] && {
     ss -Htn state established '( sport = :22 )' 2>/dev/null | grep -q . \
     || ss -Hx state connected src @SOCKET@ 2>/dev/null | grep -q .
   }; then
  rm -f "$dir/left" "$dir/due"
  busy=$(past busy) || busy=0
  say "ide=here" "cpu=$cpu" "idle=$((now - busy))" "due=no"
  exit 0
fi

# The IDE is gone. What knows it is working says so: fresh markers, their
# reasons cut to what a person reads.
fresh() {
  while read -r till reason; do
    num "$till" && [ "$till" -gt "$now" ] || continue
    printf '%s\n' "$reason" | tr -cd 'A-Za-z0-9 ._:/@()\n-' | cut -c1-@REASON_MAX@
  done
}
for f in "$root@GUEST_BUSY@"/*; do
  [ -f "$f" ] && [ ! -L "$f" ] && { head -n1 "$f"; echo; }
done 2>/dev/null | fresh >> "$markers"
# Each running container's, read as @GUEST_USER@, who runs them.
runuser -u @GUEST_USER@ -- env XDG_RUNTIME_DIR=/run/user/1000 sh -c '
  ids=$(podman ps -q) && [ -n "$ids" ] || exit 0
  for pid in $(podman inspect --format "{{.State.Pid}}" $ids); do
    for f in /proc/$pid/root@CONTAINER_BUSY@/*; do
      [ -f "$f" ] && [ ! -L "$f" ] && { head -n1 "$f"; echo; }
    done
  done' 2>/dev/null | fresh >> "$markers"
[ -s "$markers" ] && echo "$now" > "$dir/busy"

left=$(past left) || { left=$now; echo "$now" > "$dir/left"; }
busy=$(past busy) || busy=0
since=$left
[ "$busy" -gt "$since" ] && since=$busy
away=$((now - left)) quiet=$((now - since)) idle=$((now - busy))
due=no why=
if [ "$where" = cloud ]; then
  off_in=$((cloud_ceiling - away))
  [ "$away" -ge "$cloud_ceiling" ] && due=yes why="the IDE has been gone $((away / 86400)) days"
else
  off_in=$((ceiling - away))
  if [ ! -s "$markers" ] && [ $((quiet_after - quiet)) -lt "$off_in" ]; then
    off_in=$((quiet_after - quiet))
  fi
  if [ "$away" -ge "$ceiling" ]; then
    due=yes why="the IDE has been gone $((away / 3600)) hours"
  elif [ ! -s "$markers" ] && [ "$quiet" -ge "$quiet_after" ]; then
    due=yes why="nothing has run for $((quiet / 60)) minutes since the IDE left"
  fi
fi
if [ "$due" = yes ]; then
  due_at=$(past due) || { due_at=$now; echo "$now" > "$dir/due"; }
  off_in=$((grace - (now - due_at)))
  [ "$off_in" -lt 0 ] && off_in=0
else
  rm -f "$dir/due"
fi
say "ide=gone" ${keeper:+"$keeper"} "left=$away" "cpu=$cpu" "idle=$idle" "quiet=$quiet" "due=$due" "off_in=$off_in"
if [ "$due" = yes ] && [ "$off_in" -eq 0 ]; then
  logger -t taste-idle-off "$why; powering off"
  systemctl poweroff
fi
"#;
pub const GUEST_IDLE_OFF_SERVICE: &str = "[Unit]\nDescription=Power off when the IDE has been gone a while\n\n[Service]\nType=oneshot\nExecStart=/usr/local/bin/taste-idle-off\n";
pub const GUEST_IDLE_OFF_TIMER: &str = "[Unit]\nDescription=Check every minute whether the IDE is still here\n\n[Timer]\nOnBootSec=5min\nOnUnitActiveSec=1min\n\n[Install]\nWantedBy=timers.target\n";

/// The other half of the balloon (the module's "The balloon"): page cache the guest has not
/// touched lately, handed back. The balloon reports free pages, and cache
/// is not free, so a guest that had read a gigabyte once held it in the
/// host's memory for good. The kernel's own cold-page reclaimer,
/// DAMON_RECLAIM, was tried first and is in this kernel: it spent its
/// budget scanning the guest's free memory, which looks as cold to it as
/// cache does, and returned 0.46 GiB of 1.8 (2026-10-26). The cgroup's
/// `memory.reclaim` took the rest in 73 ms. What it takes is the inactive
/// file list past half a gibibyte — cache the kernel itself has judged
/// cold, coldest first — and a page taken is read back through the host's
/// own page cache, which the host can reclaim, rather than kept twice. A
/// guest without the balloon (a cloud host, or a VM between this being
/// written and its next boot) has nobody to give memory to, and does
/// nothing.
///
/// Then the guest's memory is compacted. The balloon reports free memory
/// only in whole 2 MiB blocks (`page_reporting_order` 9), and a guest whose
/// agents' heaps and page cache had interleaved held 1.63 GiB of the
/// host's while using 1.06: one compaction, 137 ms, gave back 292 MiB, and
/// a run on a guest already compact takes 15–20 ms (2026-10-26). Measured
/// beside it on three idle agents, for comparison: KSM merged 50 MiB at
/// the cost of a scanner waking fifty times a second, and zram took 40 MiB
/// net, half of what it compressed coming back within ninety seconds.
/// Written by a new VM's credentials, and into one that predates it at
/// bring-up ([`VmSession::tune_guest`]).
pub const GUEST_RECLAIM_SCRIPT_PATH: &str = "/usr/local/bin/taste-reclaim";
pub const GUEST_RECLAIM_SCRIPT: &str = r#"#!/bin/sh
# Hand the host back the page cache this guest has not touched lately: the
# balloon reports free pages to it, and cache is not free. Written by the
# IDE (taste_devcontainer::provision); a change here is a change there.
ls /sys/bus/virtio/drivers/virtio_balloon/ 2>/dev/null | grep -q '^virtio' || exit 0
keep=524288
inactive=$(awk '/^Inactive\(file\):/ { print $2 }' /proc/meminfo)
if [ "${inactive:-0}" -gt "$keep" ]; then
    echo "$((inactive - keep))K" > /sys/fs/cgroup/memory.reclaim 2>/dev/null || true
fi
# The balloon reports free memory in whole 2 MiB blocks: what is free in
# smaller pieces stays the host's loss until it is compacted.
echo 1 > /proc/sys/vm/compact_memory 2>/dev/null || true
"#;
pub const GUEST_RECLAIM_SERVICE: &str = "[Unit]\nDescription=Hand the host back cold page cache\n\n[Service]\nType=oneshot\nLogLevelMax=notice\nExecStart=/usr/local/bin/taste-reclaim\n";
pub const GUEST_RECLAIM_TIMER: &str = "[Unit]\nDescription=Hand the host back cold page cache every minute\n\n[Timer]\nOnBootSec=2min\nOnUnitActiveSec=1min\nAccuracySec=10s\n\n[Install]\nWantedBy=timers.target\n";

/// The guest's tidy: the IDE's stale images collected, then the freed
/// blocks trimmed back to the host. Every config edit mints a
/// `taste-img-<hash>` and nothing removed the one it replaced, so a VM's
/// podman store kept every generation; and what the guest frees reaches
/// the host only when it is trimmed — vmspawn's disk passes discards
/// through (`--discard-disk`, on by default), but Fedora's own
/// `fstrim.timer` is weekly, and a
/// VM that had written 53 GiB still held 51 of them (2026-10-26). The
/// collecting is `build-aux/prune-images.sh`, the same file, run as
/// `core` — one policy, by reachability, for the host's podman and a
/// VM's — with its untagged images older than an hour, which no build
/// still running can want. The trim waits half a minute after the collect:
/// XFS will not discard an extent freed since its last log checkpoint, and
/// a trim straight after a delete handed back 121 MiB of a gibibyte where
/// one ten seconds later handed back all of it (2026-10-26); thirty is the
/// interval XFS checkpoints on. Every hour, and ten minutes after boot:
/// what a guest has freed is the host's to have back, and a host short of
/// room while its guests held tens of gibibytes already freed waited up to
/// six hours for them when this ran every six (the review of 2026-12-02).
/// A host that is short does not wait for the hour at all: the IDE trims
/// every running guest itself first ([`VmSession::trim_guests`]).
pub const GUEST_PRUNE_SCRIPT_PATH: &str = "/usr/local/bin/taste-prune-images";
pub const GUEST_PRUNE_SCRIPT: &str = include_str!("../../../build-aux/prune-images.sh");
pub const GUEST_TIDY_SERVICE: &str = "[Unit]\nDescription=Collect stale images and hand freed disk back to the host\n\n[Service]\nType=oneshot\nNice=19\nIOSchedulingClass=idle\nExecStart=-runuser -u core -- env XDG_RUNTIME_DIR=/run/user/1000 /usr/local/bin/taste-prune-images --apply --dangling\nExecStart=sync\nExecStart=sleep 30\nExecStart=fstrim --all --quiet-unsupported\n";
pub const GUEST_TIDY_TIMER: &str = "[Unit]\nDescription=Tidy the guest's images and disk every hour\n\n[Timer]\nOnBootSec=10min\nOnUnitActiveSec=1h\n\n[Install]\nWantedBy=timers.target\n";

/// The guest's journal, held to a quarter of a gibibyte. journald sizes
/// itself to the filesystem it is on — a tenth of it, up to four
/// gibibytes — and a guest's root is grown to its disk's size
/// ([`GUEST_GROW_SCRIPT`]), so by default it would keep four of the host's
/// gibibytes of a guest's logs, which nobody reads past the last few days.
/// Written by a new VM's credentials, and into one that predates it at
/// bring-up ([`VmSession::tune_guest`]), journald restarted then, since it
/// reads its settings when it starts.
pub const GUEST_JOURNALD_CONF: (&str, &str) = (
    "/etc/systemd/journald.conf.d/10-taste.conf",
    "[Journal]\nSystemMaxUse=256M\n",
);

/// Units of Fedora CoreOS's that a VM made to be thrown away has no use
/// for, masked. zincati updates the guest by rebooting it, which a VM
/// never does (module docs), and masked it is a process gone rather than
/// one running with nothing to do — 24 MiB of every guest; the timers
/// count the machine to Fedora, fetch firmware metadata for virtual
/// hardware, and scrub a RAID there is none of.
pub const GUEST_MASKED_UNITS: [&str; 4] = [
    "zincati.service",
    "rpm-ostree-countme.timer",
    "fwupd-refresh.timer",
    "raid-check.timer",
];

/// A cloud host's Ignition config, handed to Compute Engine as the
/// instance's `user-data` (`crate::cloud`). The one guest still configured
/// by Ignition, because a cloud instance has no credential channel this
/// release of Fedora CoreOS reads: no SMBIOS strings a project can set, and
/// no `fw_cfg`. It says what [`guest_credentials`] says to a VM on this
/// machine, and a test holds the two to the same files — but for
/// [`GUEST_CLOUD_FLAG`], which makes it a cloud host to its idle
/// power-off.
///
/// Deliberately small. Podman is already in FCOS, so what is said here is
/// who may log in, what the machine is called, that `core` runs podman
/// rootless and reachable, and what the guest may not talk to. Every
/// additional thing here is a thing that has to keep working across a
/// guest release.
pub fn cloud_ignition(spec: &GuestSpec) -> Result<String> {
    if spec.ssh_public_key.trim().is_empty() {
        bail!("a guest with no ssh key is a guest the IDE cannot reach");
    }
    let core_user = serde_json::json!({ "name": GUEST_USER });
    let core_group = serde_json::json!({ "name": GUEST_USER });
    let mut files = vec![
        serde_json::json!({
            "path": "/etc/hostname",
            "mode": 420,
            "overwrite": true,
            "contents": { "source": data_url(&spec.hostname) },
        }),
        // `core` lingers, so its user manager — and the podman socket under
        // it — is up from boot rather than from a login nobody performs.
        // This is what `loginctl enable-linger core` writes.
        serde_json::json!({
            "path": format!("/var/lib/systemd/linger/{GUEST_USER}"),
            "mode": 420,
            "overwrite": true,
            "contents": { "source": "data:," },
        }),
    ];
    // The user podman.socket, enabled the way `systemctl --user enable`
    // would: a symlink into sockets.target.wants. The directories are made
    // explicitly and owned by core, because Ignition would otherwise create
    // them as root inside core's own home.
    let user_units = format!("/var/home/{GUEST_USER}/.config/systemd/user");
    let directories: Vec<serde_json::Value> = [
        format!("/var/home/{GUEST_USER}/.config"),
        format!("/var/home/{GUEST_USER}/.config/systemd"),
        user_units.clone(),
        format!("{user_units}/sockets.target.wants"),
    ]
    .into_iter()
    .map(|path| {
        serde_json::json!({
            "path": path,
            "mode": 493,
            "user": core_user,
            "group": core_group,
        })
    })
    .collect();
    let links = vec![serde_json::json!({
        "path": format!("{user_units}/sockets.target.wants/podman.socket"),
        "target": "/usr/lib/systemd/user/podman.socket",
        "user": core_user,
        "group": core_group,
    })];
    // No self-updates: an update reboots the guest, and a reboot kills
    // every container in it. Fresh releases arrive as fresh VMs. zincati
    // is masked with the rest of what a throwaway VM has no use for.
    let mut units: Vec<serde_json::Value> = GUEST_MASKED_UNITS
        .iter()
        .map(|name| serde_json::json!({ "name": name, "mask": true }))
        .collect();
    if let Some(host_key) = &spec.host_key {
        files.push(serde_json::json!({
            "path": "/etc/ssh/ssh_host_ed25519_key",
            "mode": 384,
            "overwrite": true,
            "contents": { "source": data_url(&host_key.private) },
        }));
        files.push(serde_json::json!({
            "path": "/etc/ssh/ssh_host_ed25519_key.pub",
            "mode": 420,
            "overwrite": true,
            "contents": { "source": data_url(&host_key.public) },
        }));
    }
    if spec.deny_private_networks {
        files.push(serde_json::json!({
            "path": GUEST_EGRESS_RULES_PATH,
            "mode": 420,
            "overwrite": true,
            "contents": { "source": data_url(&egress_ruleset(spec.metadata_server)) },
        }));
        units.push(serde_json::json!({
            "name": "nftables.service",
            "enabled": true,
        }));
    }
    // The guest stops quickly. systemd's defaults give every unit and
    // scope ninety seconds to die, and a podman exec session that ignores
    // SIGTERM held the whole shutdown for that long, with the IDE waiting
    // on the other side (David, 2026-09-22: "A ton of time gets wasted
    // waiting on this"). Ten seconds for a unit, fifteen for the user
    // manager that holds the containers.
    for (path, contents) in GUEST_STOP_DROPINS.into_iter().chain([
        GUEST_INOTIFY_SYSCTL,
        GUEST_SSHD_CONF,
        GUEST_PODMAN_OOM,
        GUEST_PODMAN_KEYRING,
        GUEST_PODMAN_INIT_CONF,
    ]) {
        files.push(serde_json::json!({
            "path": path,
            "mode": 420,
            "overwrite": true,
            "contents": { "source": data_url(contents) },
        }));
    }
    // ...and stops on its own when the IDE is gone (`GUEST_IDLE_OFF_*`),
    // as a cloud host does: a week after it left (`GUEST_CLOUD_FLAG`).
    files.push(serde_json::json!({
        "path": GUEST_CLOUD_FLAG,
        "mode": 420,
        "overwrite": true,
        "contents": { "source": "data:," },
    }));
    files.push(serde_json::json!({
        "path": GUEST_IDLE_OFF_SCRIPT_PATH,
        "mode": 493,
        "overwrite": true,
        "contents": { "source": data_url(&GUEST_IDLE_OFF_SCRIPT) },
    }));
    units.push(serde_json::json!({
        "name": "taste-idle-off.service",
        "contents": GUEST_IDLE_OFF_SERVICE,
    }));
    units.push(serde_json::json!({
        "name": "taste-idle-off.timer",
        "enabled": true,
        "contents": GUEST_IDLE_OFF_TIMER,
    }));
    // ...and keeps only what it is using of the host's memory and disk
    // (`GUEST_RECLAIM_*`, `GUEST_TIDY_*`).
    for (path, contents) in [
        (GUEST_RECLAIM_SCRIPT_PATH, GUEST_RECLAIM_SCRIPT),
        (GUEST_PRUNE_SCRIPT_PATH, GUEST_PRUNE_SCRIPT),
    ] {
        files.push(serde_json::json!({
            "path": path,
            "mode": 493,
            "overwrite": true,
            "contents": { "source": data_url(contents) },
        }));
    }
    for (name, contents, enabled) in [
        ("taste-reclaim.service", GUEST_RECLAIM_SERVICE, false),
        ("taste-reclaim.timer", GUEST_RECLAIM_TIMER, true),
        ("taste-tidy.service", GUEST_TIDY_SERVICE, false),
        ("taste-tidy.timer", GUEST_TIDY_TIMER, true),
    ] {
        let mut unit = serde_json::json!({ "name": name, "contents": contents });
        if enabled {
            unit["enabled"] = serde_json::json!(true);
        }
        units.push(unit);
    }
    let config = serde_json::json!({
        "ignition": { "version": "3.4.0" },
        "passwd": {
            "users": [{
                "name": GUEST_USER,
                "sshAuthorizedKeys": [spec.ssh_public_key.trim()],
            }],
        },
        "storage": {
            "directories": directories,
            "files": files,
            "links": links,
        },
        "systemd": { "units": units },
    });
    serde_json::to_string_pretty(&config).context("serialising the ignition config")
}

/// What a VM's disk has been made into already, which is what decides how
/// much of the guest its credentials have to say ([`guest_credentials`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestBase {
    /// A golden base (`crate::golden`): everything but what makes one
    /// machine rather than another is on the disk, so that is all its
    /// credentials say — that, and the egress ruleset, which is the IDE's
    /// of the day rather than the base's.
    Golden,
    /// Fedora CoreOS as it ships: the VM a golden base is prepared in, and
    /// a VM whose release has no golden base. Told everything.
    AsShipped,
}

/// A systemd system credential: a name one of systemd's own units reads,
/// and its value. A `secret` one is the guest's private host key, which a
/// cloud host is given by other means (`crate::cloud`); here every
/// credential is a file `0600` ([`place_credentials`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credential {
    pub name: String,
    pub value: String,
    pub secret: bool,
}

impl Credential {
    fn public(name: impl Into<String>, value: impl Into<String>) -> Self {
        Credential {
            name: name.into(),
            value: value.into(),
            secret: false,
        }
    }
}

/// The credential the guest's private host key travels in: apart from the
/// rest because it is the one secret, and in the `tmpfiles.` namespace
/// `systemd-tmpfiles-setup.service` imports, so a `^` line in
/// `tmpfiles.extra` writes it where sshd reads it.
pub const GUEST_HOST_KEY_CREDENTIAL: &str = "tmpfiles.ssh-host-key";

/// The IDE's own units in every guest, `(name, contents)`: the idle
/// power-off, the cache reclaim, and the tidy, each a timer and the
/// service it runs.
pub const GUEST_UNITS: [(&str, &str); 6] = [
    ("taste-idle-off.service", GUEST_IDLE_OFF_SERVICE),
    ("taste-idle-off.timer", GUEST_IDLE_OFF_TIMER),
    ("taste-reclaim.service", GUEST_RECLAIM_SERVICE),
    ("taste-reclaim.timer", GUEST_RECLAIM_TIMER),
    ("taste-tidy.service", GUEST_TIDY_SERVICE),
    ("taste-tidy.timer", GUEST_TIDY_TIMER),
];

/// The timers among [`GUEST_UNITS`], enabled in every guest.
pub const GUEST_TIMERS: [&str; 3] = [
    "taste-idle-off.timer",
    "taste-reclaim.timer",
    "taste-tidy.timer",
];

/// Where a new VM's credentials put [`GUEST_VSOCK_SSH_POLICY`], named for
/// the module, since `semodule -i` names a module for its file.
pub fn guest_vsock_policy_path() -> String {
    format!("/etc/taste/{}.cil", GUEST_VSOCK_SSH_POLICY.0)
}

/// The unit that installs [`GUEST_VSOCK_SSH_POLICY`] on a new VM's first
/// boot, `(name, contents)`, as finding 7 of docs/spikes/vmspawn.md did by
/// hand: early, with no default dependencies, once the root is mounted
/// and tmpfiles has written the policy, and before `sshd-vsock.socket`
/// tries to listen, which without the module it fails to. Skipped where
/// the module is in already — the policy store is on the disk, so a golden
/// base has it — and in the initrd, which the extra units reach too.
pub fn guest_vsock_policy_unit() -> (&'static str, String) {
    let name = GUEST_VSOCK_SSH_POLICY.0;
    (
        "taste-vsock-policy.service",
        format!(
            "[Unit]\nDescription=Let systemd's vsock ssh through SELinux\n\
             DefaultDependencies=no\nConditionPathExists=!/etc/initrd-release\n\
             After=local-fs.target systemd-tmpfiles-setup.service\n\
             Before=sshd-vsock.socket\n\n\
             [Service]\nType=oneshot\nRemainAfterExit=yes\n\
             ExecCondition=/bin/sh -c '! semodule -l | grep -qx {name}'\n\
             ExecStart=semodule -i {path}\n",
            path = guest_vsock_policy_path(),
        ),
    )
}

/// Where the guest's egress ruleset is, which `nftables.service` loads.
pub const GUEST_EGRESS_RULES_PATH: &str = "/etc/sysconfig/nftables.conf";

/// The preset that keeps what a guest enables enabled: `enable` lines for
/// the IDE's timers, and for nftables when the guest is kept off the
/// user's network. A golden base is generalised to `uninitialized`
/// (`crate::golden::GENERALISE_SCRIPT`), so systemd treats every VM's
/// first boot as a first boot and applies the preset policy, whose last
/// word on Fedora is `disable *`: without this, a VM made from the golden
/// base came up with its egress ruleset and its timers disabled, and a
/// container in it reached the user's router (2026-12-01, the live test).
/// Ignition wrote the same, as `20-ignition.preset`. A mask needs none: a
/// preset does not unmask.
pub const GUEST_PRESET_PATH: &str = "/etc/systemd/system-preset/20-taste.preset";

fn guest_preset(spec: &GuestSpec) -> String {
    let mut units: Vec<&str> = GUEST_TIMERS.to_vec();
    if spec.deny_private_networks {
        units.push("nftables.service");
    }
    units
        .iter()
        .map(|unit| format!("enable {unit}\n"))
        .collect()
}

/// Every file a VM of the IDE's carries beyond who it is, `(path, mode,
/// contents)`: the stop timeouts, the inotify limits, sshd's settings,
/// podman's out-of-memory score, the journal's size, the egress ruleset
/// when asked for, the scripts, the IDE's units, the preset that keeps
/// them enabled, and the vsock policy.
fn guest_files(spec: &GuestSpec) -> Vec<(String, u32, String)> {
    let mut files: Vec<(String, u32, String)> = GUEST_STOP_DROPINS
        .into_iter()
        .chain([
            GUEST_INOTIFY_SYSCTL,
            GUEST_SSHD_CONF,
            GUEST_PODMAN_OOM,
            GUEST_PODMAN_KEYRING,
            GUEST_PODMAN_INIT_CONF,
            GUEST_JOURNALD_CONF,
        ])
        .map(|(path, contents)| (path.to_string(), 0o644, contents.to_string()))
        .collect();
    if spec.deny_private_networks {
        files.push((
            GUEST_EGRESS_RULES_PATH.into(),
            0o644,
            egress_ruleset(spec.metadata_server),
        ));
    }
    for (path, contents) in [
        (GUEST_IDLE_OFF_SCRIPT_PATH, GUEST_IDLE_OFF_SCRIPT.as_str()),
        (GUEST_RECLAIM_SCRIPT_PATH, GUEST_RECLAIM_SCRIPT),
        (GUEST_PRUNE_SCRIPT_PATH, GUEST_PRUNE_SCRIPT),
    ] {
        files.push((path.to_string(), 0o755, contents.to_string()));
    }
    for (name, contents) in GUEST_UNITS {
        files.push((
            format!("/etc/systemd/system/{name}"),
            0o644,
            contents.to_string(),
        ));
    }
    files.push((GUEST_PRESET_PATH.into(), 0o644, guest_preset(spec)));
    files.push((
        guest_vsock_policy_path(),
        0o644,
        GUEST_VSOCK_SSH_POLICY.1.to_string(),
    ));
    files
}

/// The guest as systemd system credentials, read by systemd's own units
/// and nothing of ours: on Fedora CoreOS as it ships, the whole of it, and
/// on a golden base only what makes it this VM ([`GuestBase`]).
///
/// **The credentials are the interface, not the transport.** Here they
/// are systemd-vmspawn's `--load-credential`s ([`vmspawn_argv`]), which
/// qemu hands the guest as SMBIOS strings read from files; and systemd's IMDS
/// support (`systemd-imds-import.service`, systemd 261) imports a cloud
/// instance's userdata `systemd.credentials` the same way. Who the VM is:
///
/// - `system.hostname`: PID 1 sets the hostname from it at the earliest
///   point. A transient name alone lost to DHCP a minute in, and a
///   user-mode network's DHCP may carry the host's own hostname, so the same name is
///   written to `/etc/hostname` below as well.
/// - `tmpfiles.extra`: `systemd-tmpfiles-setup` writes `/etc/hostname`,
///   core's authorized key, and the public host key, and the private one
///   out of [`GUEST_HOST_KEY_CREDENTIAL`]. The initrd's run of it fails on
///   `core`, who does not exist there, and the real root's writes it all a
///   moment later; numeric ids would quiet that by writing the host key
///   into the initrd's tmpfs.
///
/// The rest, on Fedora CoreOS as it ships, comes in two layers, because
/// systemd has loaded its units before tmpfiles runs, where Ignition wrote
/// everything before PID 1 started:
///
/// - **On the disk, for every boot after this one**: every file, unit,
///   enabling link, and mask, written by `tmpfiles.extra` where `systemctl
///   enable` and `mask` would put them, a preset that keeps the enabled
///   ones so through the first boot of every VM made from the disk
///   ([`GUEST_PRESET_PATH`]), and core's lingering and podman socket. This
///   is what a golden base carries.
/// - **In force on this boot**, for the VM a golden base is prepared in
///   and a VM with no golden base: a drop-in on each masked unit that
///   skips it once its mask is on the disk (zincati would otherwise reboot
///   the builder mid-build to update it), the IDE's units as
///   `systemd.extra-unit.*`, `systemd.unit-dropin.multi-user.target~
///   taste` wanting the timers and the egress ruleset, `sysctl.extra` for
///   the inotify limits, and the vsock policy's installer
///   ([`guest_vsock_policy_unit`]), wanted by `sockets.target`.
pub fn guest_credentials(spec: &GuestSpec, base: GuestBase) -> Result<Vec<Credential>> {
    use base64::Engine as _;
    if spec.ssh_public_key.trim().is_empty() {
        bail!("a guest with no ssh key is a guest the IDE cannot reach");
    }
    if spec.hostname.is_empty() || spec.hostname.contains(char::is_whitespace) {
        bail!("{:?} cannot be a guest's hostname", spec.hostname);
    }
    let b64 = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
    let user = GUEST_USER;
    let home = format!("/var/home/{user}");
    let mut lines = vec![
        format!("f+ /etc/hostname 0644 root root - {}", spec.hostname),
        format!("d {home}/.ssh 0700 {user} {user} -"),
        format!("d {home}/.ssh/authorized_keys.d 0700 {user} {user} -"),
        format!(
            "f+~ {home}/.ssh/authorized_keys.d/taste 0600 {user} {user} - {}",
            b64(&format!("{}\n", spec.ssh_public_key.trim()))
        ),
    ];
    let mut credentials = vec![Credential::public("system.hostname", spec.hostname.clone())];
    if base == GuestBase::Golden && spec.deny_private_networks {
        // The egress ruleset of the IDE that made the VM, over the golden
        // base's, which is the ruleset of the day the base was made:
        // written before nftables.service loads it (tmpfiles runs before
        // sysinit.target), so a change to it holds from a new VM's first
        // boot without a golden base made again.
        lines.push(format!(
            "f+~ {GUEST_EGRESS_RULES_PATH} 0644 root root - {}",
            b64(&egress_ruleset(spec.metadata_server))
        ));
    }
    if let Some(host_key) = &spec.host_key {
        lines.push(format!(
            "f+^ /etc/ssh/ssh_host_ed25519_key 0600 root root - {GUEST_HOST_KEY_CREDENTIAL}"
        ));
        lines.push(format!(
            "f+~ /etc/ssh/ssh_host_ed25519_key.pub 0644 root root - {}",
            b64(&host_key.public)
        ));
        credentials.push(Credential {
            name: GUEST_HOST_KEY_CREDENTIAL.into(),
            value: host_key.private.clone(),
            secret: true,
        });
    }
    if base == GuestBase::AsShipped {
        // core's home and the user units' directories, core's — tmpfiles
        // would otherwise make the parents of a link it is asked for as
        // root, inside core's own home — and the user podman.socket
        // enabled in them, as `systemctl --user enable` would. Lingering,
        // so core's user manager, and the socket under it, is up from boot
        // rather than from a login nobody performs: what `loginctl
        // enable-linger core` writes.
        let user_units = format!("{home}/.config/systemd/user");
        lines.push(format!("d {home} 0700 {user} {user} -"));
        for dir in [
            format!("{home}/.config"),
            format!("{home}/.config/systemd"),
            user_units.clone(),
            format!("{user_units}/sockets.target.wants"),
        ] {
            lines.push(format!("d {dir} 0755 {user} {user} -"));
        }
        lines.push(format!(
            "L+ {user_units}/sockets.target.wants/podman.socket - {user} {user} - \
             /usr/lib/systemd/user/podman.socket"
        ));
        lines.push(format!(
            "f+ /var/lib/systemd/linger/{user} 0644 root root -"
        ));
        for (path, mode, contents) in guest_files(spec) {
            lines.push(format!(
                "f+~ {path} {mode:04o} root root - {}",
                b64(&contents)
            ));
        }
        // No self-updates: an update reboots the guest, and a reboot kills
        // every container in it. Fresh releases arrive as fresh VMs.
        // zincati is masked with the rest of what a throwaway VM has no use
        // for.
        for unit in GUEST_MASKED_UNITS {
            lines.push(format!("L+ /etc/systemd/system/{unit} - - - - /dev/null"));
        }
        for timer in GUEST_TIMERS {
            lines.push(format!(
                "L+ /etc/systemd/system/timers.target.wants/{timer} - - - - \
                 /etc/systemd/system/{timer}"
            ));
        }
        let mut wanted: Vec<&str> = GUEST_TIMERS.to_vec();
        if spec.deny_private_networks {
            lines.push(
                "L+ /etc/systemd/system/multi-user.target.wants/nftables.service - - - - \
                 /usr/lib/systemd/system/nftables.service"
                    .into(),
            );
            wanted.push("nftables.service");
        }

        // This boot's half, which systemd reads before it loads a unit.
        credentials.push(Credential::public("sysctl.extra", GUEST_INOTIFY_SYSCTL.1));
        for unit in GUEST_MASKED_UNITS {
            // Kept from starting by the mask tmpfiles has written by then,
            // which systemd, having loaded the unit, does not see. Not an
            // empty extra unit, which systemd-debug-generator(8) calls a
            // mask: systemd 262 wrote it as a one-byte file, a unit with
            // a bad setting rather than a mask, and first boot's
            // preset-all refused the generated file (2026-12-01).
            credentials.push(Credential::public(
                format!("systemd.unit-dropin.{unit}~taste"),
                format!("[Unit]\nConditionPathIsSymbolicLink=!/etc/systemd/system/{unit}\n"),
            ));
        }
        for (name, contents) in GUEST_UNITS {
            credentials.push(Credential::public(
                format!("systemd.extra-unit.{name}"),
                contents,
            ));
        }
        let (policy, policy_unit) = guest_vsock_policy_unit();
        credentials.push(Credential::public(
            format!("systemd.extra-unit.{policy}"),
            policy_unit,
        ));
        // Wanted by multi-user.target rather than timers.target, which the
        // initrd reaches too, and the extra units are there as well.
        credentials.push(Credential::public(
            "systemd.unit-dropin.multi-user.target~taste",
            format!("[Unit]\nWants={}\n", wanted.join(" ")),
        ));
        credentials.push(Credential::public(
            "systemd.unit-dropin.sockets.target~taste",
            format!("[Unit]\nWants={policy}\n"),
        ));
    }
    let mut tmpfiles = lines.join("\n");
    tmpfiles.push('\n');
    credentials.insert(1, Credential::public("tmpfiles.extra", tmpfiles));
    Ok(credentials)
}

/// The ruleset that keeps a guest off the user's network.
///
/// Output filtering, so it covers everything in the guest including every
/// container in it — a rootless container's traffic leaves through pasta,
/// a process of the guest's, so it is the guest's own output — and
/// written as one set per family so a reader can see at a glance that
/// nothing is missing.
fn egress_ruleset(metadata_server: bool) -> String {
    let v4 = PRIVATE_NETWORKS.join(", ");
    let v6 = PRIVATE_NETWORKS_V6.join(", ");
    // `ct state established,related accept` first: a reply to a
    // connection made INTO the guest is never refused by the rules below.
    // When the IDE's own ssh came in over TCP it arrived from the LAN-side
    // gateway, and without this the first real boot sat at "defined" until
    // the deadline (2026-09-21); the IDE's ssh comes over vsock now, which
    // no IP rule sees, and a cloud host's through its tunnel, and the rule
    // stays for whatever else is answered. Then the loopback: what goes out
    // on `lo` is delivered inside the guest and nowhere else — sshd making
    // a forwarded port's connection to `[::1]` is one, and the IPv6 rule
    // below would refuse it otherwise.
    //
    // What the rules deny is exactly what they should: connections the
    // guest INITIATES to the user's network — and to this host's own
    // loopback, which qemu's user-mode network puts at the guest's
    // gateway, 10.0.2.2 and fec0::2 — with one exception, DNS to the
    // resolver the guest was given. A user-mode network answers the guest's
    // lookups at addresses of its own inside the ranges refused below
    // ([`USER_MODE_RESOLVERS`]), so without the exception nothing in the
    // guest resolved a name, and `podman pull` failed on the first real
    // boot (2026-09-21). It names those addresses and no others: port 53
    // let through to ANY address was a way to any private service that
    // listens there, and a DNS query is all it should carry. A cloud guest
    // asks its metadata server instead, and the user-mode addresses mean
    // nothing in a cloud network — where 10.0.2.3 may well be a machine —
    // so it is given that one alone. It also leases its address from the
    // metadata server and keeps its clock by it; a lease that cannot be
    // renewed is a guest that drops off its network a day later.
    //
    // IPv6 is held tighter than IPv4, because its private space is not
    // two ranges: qemu's user-mode network numbers the guest in fec0::/64,
    // site-local, which neither of `PRIVATE_NETWORKS_V6` covers, and a
    // container reached the host's `[::1]` at fec0::2 through it — the
    // port tunnels and relays of every project open on this machine. So
    // TCP and UDP go to global unicast ([`GLOBAL_UNICAST_V6`]) or nowhere,
    // and the rest keeps the two-range refusal, ICMPv6 apart, since
    // neighbour discovery is how the guest finds its router at all.
    let dns = if metadata_server {
        format!("\t\tip daddr {METADATA_SERVER} meta l4proto {{ tcp, udp }} th dport 53 accept\n")
    } else {
        let [v4_dns, v6_dns] = USER_MODE_RESOLVERS;
        format!(
            "\t\tip daddr {v4_dns} meta l4proto {{ tcp, udp }} th dport 53 accept\n\
             \t\tip6 daddr {v6_dns} meta l4proto {{ tcp, udp }} th dport 53 accept\n"
        )
    };
    //
    // The file declares the table, deletes it, and defines it again, so
    // that loading it a second time — the tuning does, into a VM made
    // before a change to it ([`VmSession::tune_guest`]) — replaces the
    // rules in one transaction rather than adding them twice, and touches
    // no other table: nftables.service's reload flushes the whole
    // ruleset, the ports' counters and podman's own rules with it.
    let metadata = if metadata_server {
        format!("\t\tip daddr {METADATA_SERVER} udp dport {{ 67, 123 }} accept\n")
    } else {
        String::new()
    };
    format!(
        "#!/usr/sbin/nft -f\n\
         # Written by taste-ide. The internet is allowed; the machine this\n\
         # VM runs on, and everything else on its network, is not — except\n\
         # in reply to a connection made to this VM, and for DNS to the\n\
         # resolver this VM was given. Replaced whole when loaded again.\n\
         table inet taste_egress\n\
         delete table inet taste_egress\n\
         table inet taste_egress {{\n\
         \tchain output {{\n\
         \t\ttype filter hook output priority 0; policy accept;\n\
         \t\tct state established,related accept\n\
         \t\toif lo accept\n\
         {dns}\
         {metadata}\
         \t\tip daddr {{ {v4} }} reject\n\
         \t\tip6 daddr != {GLOBAL_UNICAST_V6} meta l4proto {{ tcp, udp }} reject\n\
         \t\tip6 daddr {{ {v6} }} meta l4proto != ipv6-icmp reject\n\
         \t}}\n\
         }}\n"
    )
}

/// Ignition takes file contents as a URL; plain text goes inline as a data
/// URL rather than as a second file to place.
fn data_url(text: &str) -> String {
    let encoded: String = text
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect();
    let trailing = if text.ends_with('\n') { "" } else { "%0A" };
    format!("data:,{encoded}{trailing}")
}

/// What Fedora CoreOS 45's SELinux policy (`selinux-policy-44.6`, older
/// than its systemd 262) refuses, silently, to systemd's vsock ssh: PID 1
/// listening on and accepting from its vsock socket, and sshd's two
/// processes using the connection handed to them. Exactly what a real
/// session needed with dontaudit off and nothing more
/// (docs/spikes/vmspawn.md, finding 5). Installed at a new VM's first boot
/// by its credentials ([`guest_vsock_policy_unit`]), so the golden base has
/// it, and into a VM that predates them by the guest tuning.
/// GRUB's local settings on Fedora CoreOS, which its `grub.cfg` sources
/// (`if [ -f ${prefix}/user.cfg ]; then source ${prefix}/user.cfg`): no
/// timeout and no menu. Nobody picks an entry in a VM, and GRUB drew its
/// menu over the serial console with cursor moves, which the VM log could
/// only show as the menu's text and box lines repeated (David, 2026-12-02:
/// "Can we avoid this in the VM boot log?"); a second of the boot went to
/// its countdown, too. Checked by hand on Fedora CoreOS 45: with this file
/// in place the console starts at the kernel.
pub const GUEST_GRUB_USER_CFG: (&str, &str) = (
    "/boot/grub2/user.cfg",
    "set timeout=0\nset timeout_style=hidden\n",
);

pub const GUEST_VSOCK_SSH_POLICY: (&str, &str) = (
    "taste_vsock_ssh",
    "(allow init_t self (vsock_socket (listen accept)))\n\
     (allow sshd_auth_t init_t (vsock_socket (getattr read write)))\n\
     (allow sshd_session_t init_t (vsock_socket (getattr read write)))\n",
);

/// Whether a VM runs: on this machine its unit's state, in the cloud its
/// instance's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmState {
    Running,
    ShutOff,
    /// Up, its unit frozen ([`VmSession::freeze`]): it holds its memory and
    /// everything it was doing, and runs nothing until it is thawed. The
    /// host's disk guard is what freezes a VM (`crate::sizing::disk_guard`).
    Paused,
    /// Shutting down, or a state the IDE does not bring a VM up from by
    /// itself.
    Other(String),
}

impl VmState {
    /// A VM unit's `ActiveState`: up from the moment vmspawn starts, down
    /// once it has gone — a unit that is not loaded at all is `inactive`,
    /// which `--collect` makes every stopped VM's.
    pub fn of_unit(active_state: &str) -> Self {
        match active_state.trim() {
            "active" | "activating" | "reloading" | "refreshing" => Self::Running,
            "inactive" | "failed" | "" => Self::ShutOff,
            "deactivating" => Self::Other("in shutdown".into()),
            other => Self::Other(other.to_string()),
        }
    }

    /// A VM unit's `ActiveState` and its `FreezerState`: a unit that is up
    /// and frozen, or freezing, is [`Self::Paused`]. systemd's freezer
    /// states are `running`, `freezing`, `frozen`, and `thawing`, and newer
    /// ones say why after a dash (`frozen-by-parent`).
    pub fn of_unit_freezer(active_state: &str, freezer_state: &str) -> Self {
        match Self::of_unit(active_state) {
            Self::Running if is_frozen(freezer_state) => Self::Paused,
            state => state,
        }
    }

    /// Whether the VM holds its memory: running, or paused.
    pub fn is_up(&self) -> bool {
        matches!(self, Self::Running | Self::Paused)
    }
}

/// Whether a unit's `FreezerState` is frozen, or on its way there.
fn is_frozen(freezer_state: &str) -> bool {
    let state = freezer_state.trim();
    state.starts_with("frozen") || state.starts_with("freezing")
}

/// One VM's counters. `cpu_time_ns` is the CPU its unit has used since it
/// started; the byte counts are cumulative; `rss_kib` is what the guest's
/// memory holds of the host's now. A part that could not be read this
/// time is `None`, never zero: a zero followed by a good reading put
/// everything since boot in one bucket of the sparkline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VmStats {
    pub cpu_time_ns: u64,
    pub rss_kib: Option<u64>,
    /// Bytes read from and written to this host's disks
    /// ([`parse_cgroup_reading`]).
    pub disk: Option<(u64, u64)>,
    /// Bytes the guest received and sent ([`parse_net_dev`]).
    pub network: Option<(u64, u64)>,
    /// Its unit frozen ([`VmState::Paused`]): nothing in the guest
    /// answers, so nothing is asked of it.
    pub frozen: bool,
}

/// `systemctl show`'s `key=value` lines for a VM's unit, into its CPU
/// counter and whether it is frozen. A counter systemd does not keep reads
/// as the largest number there is, which counts as nothing here, as does
/// one that does not parse.
pub fn parse_unit_stats(text: &str) -> VmStats {
    let mut stats = VmStats::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "FreezerState" => stats.frozen = is_frozen(value),
            "CPUUsageNSec" => {
                stats.cpu_time_ns = value
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|v| *v != u64::MAX)
                    .unwrap_or(0)
            }
            _ => {}
        }
    }
    stats
}

/// What [`VmSession::vm_stats`] reads of a VM's cgroup on the host, as
/// `sh -c` with the cgroup's directory: its `memory.stat`, its `io.stat`,
/// and which of the devices there have something stacked on them — a
/// holder of the device or of one of its partitions, as LUKS or LVM is of
/// the disk under it. Each in a section of its own, `@@failed` in one that
/// could not be read.
pub const CGROUP_READING_SCRIPT: &str = "echo @@memory; cat \"$1/memory.stat\" || echo @@failed; \
     echo @@io; cat \"$1/io.stat\" || echo @@failed; echo @@held; \
     for d in $(cut -d' ' -f1 \"$1/io.stat\" 2>/dev/null); do \
     [ -n \"$(find \"/sys/dev/block/$d/holders\" \"/sys/dev/block/$d/\"*/holders \
     -mindepth 1 -maxdepth 1 2>/dev/null | head -n 1)\" ] && echo \"$d\"; done; true";

/// [`CGROUP_READING_SCRIPT`]'s output, as the guest's memory as qemu holds
/// it ([`anon_kib`]) and the bytes read and written to this host's disks.
/// The disks are the cgroup's `io.stat` counted only on the devices
/// nothing is stacked on: systemd's `IOReadBytes` and `IOWriteBytes` sum
/// every device the I/O passed, so on an encrypted disk every byte was
/// counted twice, once on the LUKS mapping and again on the NVMe under it
/// (measured: 259:0 and 252:0, equal to the byte).
pub fn parse_cgroup_reading(text: &str) -> (Option<u64>, Option<(u64, u64)>) {
    let mut sections: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
    let mut current = "";
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("@@") {
            if name == "failed" {
                sections.remove(current);
                current = "";
            } else {
                current = name;
                sections.entry(name).or_default();
            }
            continue;
        }
        if let Some(lines) = sections.get_mut(current) {
            lines.push(line);
        }
    }
    let memory = sections
        .get("memory")
        .and_then(|lines| anon_kib(&lines.join("\n")));
    let held: Vec<&str> = sections
        .get("held")
        .map(|lines| lines.iter().map(|l| l.trim()).collect())
        .unwrap_or_default();
    let disk = sections.get("io").map(|lines| {
        let mut totals = (0u64, 0u64);
        for line in lines {
            let mut fields = line.split_whitespace();
            let Some(device) = fields.next() else {
                continue;
            };
            if held.contains(&device) {
                continue;
            }
            for field in fields {
                let Some((key, value)) = field.split_once('=') else {
                    continue;
                };
                let value: u64 = value.parse().unwrap_or(0);
                match key {
                    "rbytes" => totals.0 = totals.0.saturating_add(value),
                    "wbytes" => totals.1 = totals.1.saturating_add(value),
                    _ => {}
                }
            }
        }
        totals
    });
    (memory, disk)
}

/// A cgroup's `memory.stat`'s `anon`, in KiB: the guest's memory as qemu
/// holds it, without the host's page cache that qemu's disk writes pass
/// through, which the unit's `MemoryCurrent` counts.
pub fn anon_kib(memory_stat: &str) -> Option<u64> {
    memory_stat.lines().find_map(|line| {
        let (key, value) = line.split_once(' ')?;
        (key == "anon").then(|| value.trim().parse::<u64>().ok().map(|b| b / 1024))?
    })
}

/// The guest's `/proc/net/dev`, every interface but the loopback summed:
/// bytes received and sent. User-mode networking keeps no counter on the
/// host, so the guest's own are the network's.
pub fn parse_net_dev(text: &str) -> (u64, u64) {
    let mut totals = (0u64, 0u64);
    for line in text.lines() {
        let Some((name, counters)) = line.split_once(':') else {
            continue;
        };
        if name.trim() == "lo" {
            continue;
        }
        // The guest's numbers, so summed without trusting them: one past
        // `u64` is zero rather than a panic, and a sum past it stays there.
        let fields: Vec<u64> = counters
            .split_whitespace()
            .map(|f| f.parse().unwrap_or(0))
            .collect();
        if fields.len() >= 9 {
            totals.0 = totals.0.saturating_add(fields[0]);
            totals.1 = totals.1.saturating_add(fields[8]);
        }
    }
    totals
}

/// One VM the IDE made: on this machine under systemd-vmspawn, or in the
/// project's cloud ([`crate::cloud`]). Either is reached by ssh with the
/// workspace's key — over vsock here, through an IAP tunnel's loopback
/// end there ([`SshAddr`]) — so nothing above the pool has to know which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vm {
    /// The VM's name: its machine and units here, or its GCE instance —
    /// and its podman connection, one name for all of them.
    pub domain: String,
    /// Where its ssh reaches it.
    pub ssh: SshAddr,
    pub workspace_root: PathBuf,
    pub state: VmState,
    /// Where a cloud host is; `None` for a VM on this host.
    pub cloud: Option<crate::cloud::CloudPlace>,
}

impl Vm {
    /// The podman connection this VM is reached through. It is the VM's
    /// name: the substrate wants one word for a VM, and there is no reason
    /// to have two.
    pub fn connection(&self) -> &str {
        &self.domain
    }

    /// Whether this VM is a cloud host rather than one on this machine.
    pub fn is_cloud(&self) -> bool {
        self.cloud.is_some()
    }

    /// The URI `podman system connection add` is given: the forwarded
    /// socket on this host for a VM here ([`podman_forward_argv`]), ssh
    /// through the tunnel for a cloud host.
    pub fn podman_uri(&self) -> String {
        match self.ssh {
            SshAddr::Vsock(_) => format!("unix://{}", podman_socket_path(&self.domain).display()),
            SshAddr::Loopback(port) => {
                format!("ssh://{GUEST_USER}@127.0.0.1:{port}{GUEST_PODMAN_SOCKET}")
            }
        }
    }

    pub fn disk_path(&self) -> PathBuf {
        disks_dir().join(format!("{}.qcow2", self.domain))
    }

    /// Where its record is ([`MachineRecord`]): beside the workspaces'
    /// disks, or, for a golden base's builder, beside its own
    /// (`crate::golden::builder_dir`).
    pub fn record_path(&self) -> PathBuf {
        let dir = if self.domain.starts_with(crate::golden::BUILDER_PREFIX) {
            crate::golden::builder_dir()
        } else {
            disks_dir()
        };
        dir.join(format!("{}.machine.json", self.domain))
    }

    fn guest_dir(&self) -> PathBuf {
        Keys::for_workspace(&self.workspace_root)
            .dir()
            .to_path_buf()
    }

    /// Where a VM keeps the credentials it boots with, a file each
    /// ([`place_credentials`]).
    pub fn credentials_dir(&self) -> PathBuf {
        self.guest_dir()
            .join(format!("{}.credentials", self.domain))
    }

    pub fn serial_log_path(&self) -> PathBuf {
        self.guest_dir().join(format!("{}.serial.log", self.domain))
    }
}

/// What a VM costs, as configured and as measured.
///
/// Two of these are configuration read back from its record and one is
/// the disk's allocation on the host, and they are kept apart on purpose:
/// the memory number is what the host must be able to *give* (the guest
/// hands back what it frees — the module's "The balloon" — and can take it
/// again at any moment), while the disk number is what the VM has *taken
/// so far* of a sparse ceiling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmFacts {
    pub running: bool,
    pub cpus: u64,
    /// Configured memory: also the host RSS ceiling, which is why it is
    /// reported as a commitment.
    pub memory_mib: u64,
    pub disk_ceiling_gib: u64,
    /// Bytes the VM's disk actually occupies on the host. `None` when it
    /// could not be measured, never zero: a footprint that silently
    /// under-reports is worse than one that says it could not see.
    pub host_storage_bytes: Option<u64>,
}

impl VmFacts {
    /// One line for the Resources view.
    pub fn summary(&self) -> String {
        let mut parts = vec![
            if self.running { "running" } else { "stopped" }.to_string(),
            format!("{} vCPU", self.cpus),
            format!("{} committed", gib(self.memory_mib * 1024 * 1024)),
        ];
        match self.host_storage_bytes {
            Some(bytes) => parts.push(format!(
                "{} on disk of {} GiB",
                gib(bytes),
                self.disk_ceiling_gib
            )),
            None => parts.push(format!(
                "disk unmeasured, {} GiB ceiling",
                self.disk_ceiling_gib
            )),
        }
        parts.join(", ")
    }

    /// A VM's facts from its record and what was measured of it.
    pub fn of_record(
        record: &MachineRecord,
        running: bool,
        disk_ceiling_gib: u64,
        host_storage_bytes: Option<u64>,
    ) -> Self {
        VmFacts {
            running,
            cpus: u64::from(record.vcpus),
            memory_mib: record.memory_mib,
            disk_ceiling_gib,
            host_storage_bytes,
        }
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

// --- the provisioner --------------------------------------------------------

/// Where a provisioner's steps are told, by VM: the registry's VM log,
/// which the Logs section's Virtual Machine row shows.
pub type StepSink = std::sync::Arc<dyn Fn(&str, String) + Send + Sync>;

/// systemd-vmspawn on this host, each VM a user service. The default
/// provisioner, and the one with no credential: it is the user.
#[derive(Clone)]
pub struct VmSession {
    pub(crate) sandboxed: bool,
    /// The VM log, when the caller keeps one. Every step here is also a
    /// tracing line, so the IDE log has the story either way.
    sink: Option<StepSink>,
}

impl std::fmt::Debug for VmSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VmSession")
            .field("sandboxed", &self.sandboxed)
            .field("sink", &self.sink.is_some())
            .finish()
    }
}

impl Default for VmSession {
    fn default() -> Self {
        Self::new()
    }
}

impl VmSession {
    pub fn new() -> Self {
        Self {
            sandboxed: taste_core::podman::sandboxed(),
            sink: None,
        }
    }

    /// The same session, telling its steps to `sink` as well as to the
    /// IDE log (David, 2026-09-21: "a Logs entry for the setup/boot
    /// activity for the VM").
    pub fn with_sink(mut self, sink: StepSink) -> Self {
        self.sink = Some(sink);
        self
    }

    /// One step, told: the IDE log always, the VM log when there is one.
    pub(crate) fn say(&self, domain: &str, line: impl Into<String>) {
        let line = line.into();
        tracing::info!("{domain}: {line}");
        if let Some(sink) = &self.sink {
            sink(domain, line);
        }
    }

    /// One phrase, for notes and the log.
    pub fn describe(&self) -> &'static str {
        "systemd-vmspawn on this machine"
    }

    /// The guest release `vm` was made from, from its record.
    pub async fn release_of(&self, vm: &Vm) -> Option<String> {
        MachineRecord::read(&vm.record_path())
            .ok()
            .map(|record| record.release)
            .filter(|release| !release.is_empty())
    }

    pub(crate) async fn run(&self, program: &str, args: Vec<String>) -> Result<String> {
        let what = format!("{program} {}", subcommand(&args));
        let (program, args) = host_argv(self.sandboxed, program, args);
        let output = tokio::process::Command::new(&program)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .with_context(|| format!("running {program}"))?;
        if !output.status.success() {
            bail!(
                "{what}: {}",
                one_line(&String::from_utf8_lossy(&output.stderr))
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// `systemctl --user`, on the host.
    pub(crate) async fn systemctl(&self, args: &[&str]) -> Result<String> {
        let mut argv = vec!["--user".to_string()];
        argv.extend(args.iter().map(|s| s.to_string()));
        self.run("systemctl", argv).await
    }

    /// `machinectl --user`, on the host. A machine machined does not have
    /// is not running, which for a power-off or a terminate is done.
    async fn machinectl(&self, verb: &str, name: &str) -> Result<bool> {
        match self
            .run(
                "machinectl",
                vec!["--user".into(), verb.into(), name.into()],
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(e) if format!("{e:#}").contains("NoSuchMachine") => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Can this host provision at all? Each refusal names what is missing,
    /// because on a host without these the user's way forward is a newer
    /// systemd, the firmware's virtualization switched on, or a cloud
    /// provisioner pointed at an account (docs/ENVIRONMENTS.md → "Host
    /// packaging, settled").
    pub async fn available(&self) -> Result<()> {
        let version = self
            .run("systemd-vmspawn", vec!["--version".into()])
            .await
            .context("systemd-vmspawn is not installed; the IDE's VMs run under it")?;
        match systemd_version(&version) {
            Some(found) if found >= MIN_SYSTEMD => {}
            found => bail!(
                "systemd-vmspawn is from systemd {}; the IDE's VMs need {MIN_SYSTEMD} or later, \
                 whose vmspawn runs rootless (--user) and is powered off through the user's \
                 systemd-machined",
                found.map_or_else(|| "of an unknown version".to_string(), |v| v.to_string())
            ),
        }
        // The user's own systemd and machined, which run the VMs and stop
        // them: a desktop session has both, and a bare `ssh` login without
        // lingering may have neither.
        self.systemctl(&["show", "--property=Version"])
            .await
            .context("the user's systemd did not answer; the IDE's VMs run as its services")?;
        self.run("machinectl", vec!["--user".into(), "list".into()])
            .await
            .context("the user's systemd-machined did not answer; it registers the IDE's VMs")?;
        // Asked of the host rather than of this process, which in the
        // Flatpak may not see the devices at all. Without this the first
        // sign is a VM that dies at its start after the guest image's
        // gigabyte has been fetched for nothing.
        self.run("test", vec!["-w".into(), "/dev/kvm".into()])
            .await
            .context(
                "KVM is not available on this host: hardware virtualization (VT-x or \
                 AMD-V) is off in the firmware, or the kvm module is not loaded",
            )?;
        self.run("test", vec!["-w".into(), "/dev/vhost-vsock".into()])
            .await
            .context(
                "vsock is not available to this user (/dev/vhost-vsock); the IDE reaches its \
                 VMs over it, and the vhost_vsock module gives it",
            )?;
        self.run("test", vec!["-x".into(), crate::keys::SSH_PROXY.into()])
            .await
            .with_context(|| {
                format!(
                    "{} is not installed; the IDE's ssh reaches its VMs through it",
                    crate::keys::SSH_PROXY
                )
            })?;
        // Where vmspawn looks for qemu: the emulator for this machine, or
        // Fedora's `qemu-kvm`. Stock Silverblue carries vmspawn and not
        // qemu.
        self.run(
            "sh",
            vec![
                "-c".into(),
                "command -v qemu-system-$(uname -m) || command -v qemu-kvm || \
                 test -x /usr/libexec/qemu-kvm"
                    .into(),
            ],
        )
        .await
        .context("qemu is not installed (Fedora's qemu-kvm); systemd-vmspawn runs VMs with it")?;
        self.run("qemu-img", vec!["--version".into()])
            .await
            .context("qemu-img is not installed; the VM's disk needs it")?;
        // What a stop of a VM's unit waits for its guest with
        // ([`vm_unit_stop`]): without it, a logout would cut the guests'
        // power rather than shut them down.
        self.run("waitpid", vec!["--version".into()])
            .await
            .context(
                "waitpid (util-linux) is not installed; a VM's unit waits with it for its \
                 guest to power off",
            )?;
        Ok(())
    }

    /// This install's records in `dir` whose names start with `prefix`,
    /// sorted by name. One that cannot be read is left out, and said in the
    /// app log once per process ([`unreadable_records`]): a VM the pool
    /// cannot see is a disk nobody reclaims, and silence is how one sat
    /// there.
    fn records(dir: &Path, prefix: &str) -> Vec<MachineRecord> {
        let (mut records, unreadable) = read_records(dir, prefix);
        for (path, why) in unreadable {
            let first = UNREADABLE_TOLD.lock().unwrap().insert(path.clone());
            if first {
                taste_core::app_log::push(
                    "warn",
                    "substrate",
                    &format!(
                        "the VM record {} cannot be read ({why}); its VM is left out, and its \
                         disk is kept until it is",
                        path.display()
                    ),
                );
            }
        }
        records.sort_by(|a, b| a.name.cmp(&b.name));
        records
    }

    /// The `ActiveState` of every loaded VM unit, by VM name, and the
    /// record each names ([`RECORD_ENV`]) — every install's.
    async fn units(&self) -> Result<Vec<(String, VmState, Option<PathBuf>)>> {
        let text = self
            .systemctl(&[
                "show",
                "--property=Id,ActiveState,FreezerState,Environment",
                "taste-vm-*.service",
            ])
            .await?;
        Ok(parse_units(&text))
    }

    /// Every VM whose name starts with `prefix`, this install's, sorted by
    /// name, each in the state its unit is in.
    async fn list_prefixed(&self, prefix: &str) -> Result<Vec<Vm>> {
        let units = self.units().await?;
        Ok(Self::records(&disks_dir(), prefix)
            .into_iter()
            .map(|record| {
                let state = units
                    .iter()
                    .find(|(name, _, _)| *name == record.name)
                    .map_or(VmState::ShutOff, |(_, state, _)| state.clone());
                Vm {
                    ssh: SshAddr::Vsock(record.vsock_cid),
                    domain: record.name,
                    workspace_root: record.workspace_root,
                    state,
                    cloud: None,
                }
            })
            .collect())
    }

    /// This workspace's pool, as its records have it: this install's VMs
    /// for it.
    pub async fn list(&self, workspace_root: &Path) -> Result<Vec<Vm>> {
        self.list_prefixed(&vm_prefix(workspace_root)).await
    }

    /// Every VM this install made, for any workspace — the startup sweep's
    /// view, which stops and reports only what is its own.
    pub async fn list_all(&self) -> Result<Vec<Vm>> {
        self.list_prefixed("taste-").await
    }

    /// The memory every running Taste VM on this host commits, by name,
    /// whichever install made it — the memory is the host's either way —
    /// read from the record its unit names. One whose record cannot be
    /// read is `None`, for the caller to count as it would count one of
    /// its own.
    pub async fn running_memory(&self) -> Result<Vec<(String, Option<u64>)>> {
        Ok(self
            .units()
            .await?
            .into_iter()
            .filter(|(_, state, _)| *state != VmState::ShutOff)
            .map(|(name, _, record)| {
                let memory = record
                    .and_then(|path| MachineRecord::read(&path).ok())
                    .map(|record| record.memory_mib);
                (name, memory)
            })
            .collect())
    }

    /// What a VM's making or running left behind it, cleared, and what was
    /// removed:
    ///
    /// - a disk in [`disks_dir`] with no record, an hour or more old and
    ///   too small to have been booted (under [`NEVER_BOOTED`]): a making
    ///   cut off between the disk and the record (2026-10-22's audit). One
    ///   that was booted is a VM lost some other way, and may be the only
    ///   copy of what was in it; the hour keeps another window's making,
    ///   between the two, out of reach.
    /// - a record with no disk, and its credentials: a VM that cannot boot.
    /// - a use lock ([`use_lock_path`]) with neither, that nobody holds.
    /// - a running VM unit whose record is gone — nobody can attribute,
    ///   reach, or stop it any other way — terminated, with its podman
    ///   forward. Only a unit whose record was THIS install's, under its
    ///   disks or its golden builder's directory, and gone as the host sees
    ///   it: another install's VM names a record in a data directory of its
    ///   own, and a record this process cannot see — the Flatpak's view of
    ///   the host is not the host's — is not one that is gone.
    ///
    /// The records that cannot be read are reported, and left with their
    /// disks: a person decides about those.
    pub async fn sweep_orphans(&self) -> Result<Sweep> {
        let dir = disks_dir();
        let mut removed = Vec::new();
        let settled = std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 60);
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !name.starts_with("taste-") {
                    continue;
                }
                if let Some(vm) = name.strip_suffix(".qcow2") {
                    if dir.join(format!("{vm}.machine.json")).exists() {
                        continue;
                    }
                    let Ok(meta) = entry.metadata() else { continue };
                    let recent = meta.modified().map_or(true, |at| at > settled);
                    if recent || meta.len() >= NEVER_BOOTED {
                        continue;
                    }
                    if std::fs::remove_file(&path).is_ok() {
                        removed.push(path);
                    }
                } else if name.ends_with(".machine.json") {
                    let Ok(record) = MachineRecord::read(&path) else {
                        continue;
                    };
                    if record.disk.exists() {
                        continue;
                    }
                    let _ = std::fs::remove_dir_all(&record.credentials_dir);
                    if std::fs::remove_file(&path).is_ok() {
                        removed.push(path);
                    }
                } else if let Some(vm) = name.strip_suffix(".lock") {
                    if dir.join(format!("{vm}.machine.json")).exists()
                        || dir.join(format!("{vm}.qcow2")).exists()
                    {
                        continue;
                    }
                    // Held is in use, by a bring-up or a disposal that has
                    // not finished; let go with the file at the block's end.
                    if let Ok(Some(_held)) = crate::guest::try_lock_file(path.clone()).await {
                        if std::fs::remove_file(&path).is_ok() {
                            removed.push(path);
                        }
                    }
                }
            }
        }
        let ours = [dir.clone(), crate::golden::builder_dir()];
        for (name, state, record) in self.units().await? {
            if state == VmState::ShutOff {
                continue;
            }
            let Some(record) = record.filter(|path| record_is_ours(path, &ours)) else {
                continue;
            };
            if self.host_has(&record).await {
                continue;
            }
            self.say(&name, "running with no record of what it is; terminated");
            if !self.machinectl("terminate", &name).await.unwrap_or(false) {
                let _ = self.stop_unit(&vm_unit(&name), true).await;
            }
            let _ = self.systemctl(&["stop", &podman_unit(&name)]).await;
            removed.push(PathBuf::from(vm_unit(&name)));
        }
        Ok(Sweep {
            removed,
            unreadable: unreadable_records(),
        })
    }

    /// Whether `path` exists as the host sees it: `test -e` there, through
    /// the same way out of the sandbox every host command takes. Anything
    /// but a clear "no" — a `test` that could not run — is a yes, since
    /// this decides whether a VM is terminated.
    async fn host_has(&self, path: &Path) -> bool {
        let (program, args) = host_argv(
            self.sandboxed,
            "test",
            vec!["-e".to_string(), path.display().to_string()],
        );
        match tokio::process::Command::new(&program)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
        {
            Ok(status) => status.code() != Some(1),
            Err(_) => true,
        }
    }

    /// Make a VM for a workspace: the disk, the credentials, the record.
    /// Made and shut off; [`Self::start`] and [`Self::wait_ready`] bring it
    /// up.
    ///
    /// `report` hears the base image's phases and the download's progress,
    /// when this host has never had it — about a gigabyte, once.
    pub async fn create(
        &self,
        workspace_root: &Path,
        sizing: &Sizing,
        report: std::sync::Arc<dyn Fn(taste_core::GuestImageFetch) + Send + Sync>,
    ) -> Result<Vm> {
        // The base first: a first launch downloads it, and the room a new
        // VM is judged against is what is left after it. A release's first
        // VM prepares its golden base from it; one that cannot be prepared
        // leaves this VM on the base image as Fedora ships it, told the
        // whole guest by its credentials.
        let image = crate::guest::image()?;
        let mut base = image.ensure_base(self.sandboxed, report.clone()).await?;
        if base != image.golden_path() {
            match crate::golden::ensure(self, &image, &base, report).await {
                Ok(golden) => base = golden,
                Err(e) => {
                    taste_core::app_log::push(
                        "warn",
                        "substrate",
                        &format!(
                            "the golden base for {} could not be prepared ({e:#}); this VM \
                             boots the base image as it ships instead",
                            image.release
                        ),
                    );
                    self.say(
                        "golden",
                        format!("not prepared ({e:#}); booting the base image as it ships"),
                    );
                }
            }
        }
        let golden = base == image.golden_path();
        // The base held until the disk is made on it: until then no disk
        // overlays it, and a prune meanwhile — this window's own, clearing
        // room below, after a release came out — would take it
        // (`guest::prune_unused_bases` skips a base whose lock is held).
        let _base_held = crate::guest::lock_file(base.with_extension("qcow2.lock")).await?;
        // Made only when the host has room for what a new VM writes in its
        // first days past the floor the desktop keeps — decided, and the
        // disk made, under the host's disk budget lock, so no other
        // window's new VM spends the same room meanwhile.
        let _budget = disk_budget().await;
        crate::disposable::clear_for_room(self).await?;
        let ceiling = crate::sizing::disk_ceiling_gib(&disks_dir());

        let keys = Keys::for_workspace(workspace_root);
        keys.ensure().await?;

        let domain = mint_vm_name(workspace_root)?;
        let taken: Vec<u32> = Self::records(&disks_dir(), "taste-")
            .into_iter()
            .chain(Self::records(&crate::golden::builder_dir(), "taste-"))
            .map(|record| record.vsock_cid)
            .collect();
        let vm = Vm {
            domain: domain.clone(),
            ssh: SshAddr::Vsock(mint_vsock_cid(&taken)?),
            workspace_root: workspace_root.to_path_buf(),
            state: VmState::ShutOff,
            cloud: None,
        };
        let SshAddr::Vsock(cid) = vm.ssh else {
            unreachable!("a VM here is reached over vsock");
        };
        // Its host key pinned before there is a record to list it by: a VM
        // the pool can see has a key its ssh trusts, and a making cut off
        // here leaves a line for a CID nothing holds, which costs nothing.
        keys.record_host(vm.ssh)?;

        let guest = GuestSpec {
            ssh_public_key: keys.identity_public()?,
            hostname: domain.clone(),
            deny_private_networks: true,
            host_key: Some(keys.host_key()?),
            metadata_server: false,
        };
        let made_from = if golden {
            GuestBase::Golden
        } else {
            GuestBase::AsShipped
        };
        let credentials =
            place_credentials(guest_credentials(&guest, made_from)?, &vm.credentials_dir())?;

        let disk = vm.disk_path();
        std::fs::create_dir_all(disks_dir())
            .with_context(|| format!("creating {}", disks_dir().display()))?;
        // Sparse, at the host's own size: qemu-img preallocates nothing
        // unless asked, so the file is a few hundred KiB until the guest
        // writes.
        let made = self
            .run(
                "qemu-img",
                vec![
                    "create".into(),
                    "-q".into(),
                    "-f".into(),
                    "qcow2".into(),
                    "-b".into(),
                    base.display().to_string(),
                    "-F".into(),
                    "qcow2".into(),
                    disk.display().to_string(),
                    format!("{ceiling}G"),
                ],
            )
            .await
            .context("creating the VM's disk");
        let record = MachineRecord {
            name: domain.clone(),
            workspace_root: workspace_root.to_path_buf(),
            vcpus: sizing.vcpus,
            memory_mib: sizing.memory_mib,
            vsock_cid: cid,
            release: image.release.clone(),
            disk: disk.clone(),
            credentials_dir: vm.credentials_dir(),
            credentials,
            serial_log: vm.serial_log_path(),
        };
        if let Err(e) = made.and_then(|_| record.write(&vm.record_path())) {
            let _ = std::fs::remove_file(&disk);
            let _ = std::fs::remove_dir_all(vm.credentials_dir());
            let _ = keys.forget_host(vm.ssh);
            return Err(e);
        }
        self.say(
            &domain,
            format!(
                "made for {} — {} vCPU, {} MiB, a sparse disk of up to {ceiling} GiB on the {}, \
                 ssh over vsock CID {cid}",
                workspace_root.display(),
                sizing.vcpus,
                sizing.memory_mib,
                if golden {
                    "golden base"
                } else {
                    "pinned image"
                }
            ),
        );
        Ok(vm)
    }

    /// Whether `vm` runs, as its unit says: its `ActiveState`, and its
    /// `FreezerState`, so a VM the disk guard froze is
    /// [`VmState::Paused`] rather than running.
    pub async fn state(&self, vm: &Vm) -> Result<VmState> {
        let shown = self
            .systemctl(&[
                "show",
                "--property=ActiveState,FreezerState",
                &vm_unit(&vm.domain),
            ])
            .await?;
        let property = |name: &str| {
            shown
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
                .unwrap_or("")
                .to_string()
        };
        Ok(VmState::of_unit_freezer(
            &property("ActiveState"),
            &property("FreezerState"),
        ))
    }

    /// Freeze `vm`'s unit — its cgroup, and qemu in it — through the
    /// user's manager (`systemctl --user freeze`, documented since 246).
    /// The guest stands still where it is, its memory held, until
    /// [`Self::thaw`].
    pub async fn freeze(&self, domain: &str) -> Result<()> {
        self.systemctl(&["freeze", &vm_unit(domain)])
            .await
            .with_context(|| format!("freezing {domain}"))
            .map(drop)
    }

    /// Thaw `vm`'s unit after [`Self::freeze`]: the guest goes on from
    /// where it stood. A unit that is not frozen is left as it is.
    pub async fn thaw(&self, domain: &str) -> Result<()> {
        self.systemctl(&["thaw", &vm_unit(domain)])
            .await
            .with_context(|| format!("thawing {domain}"))
            .map(drop)
    }

    /// Run `vm` as its user service, as its record says it is.
    pub async fn start(&self, vm: &Vm) -> Result<()> {
        let path = vm.record_path();
        let record = MachineRecord::read(&path)?;
        let argv = vmspawn_argv(&record, &path)?;
        // Each start's console from its first line: the unit appends.
        empty_serial_log(&record.serial_log)?;
        self.say(
            &vm.domain,
            format!(
                "starting under systemd-vmspawn as {}: {} vCPU, {} MiB",
                vm_unit(&vm.domain),
                record.vcpus,
                record.memory_mib
            ),
        );
        match self.run("systemd-run", argv).await {
            Ok(_) => Ok(()),
            // Started meanwhile by someone else — another window's bring-up,
            // which this process's lock does not reach: up is what was
            // wanted.
            Err(e) if already_loaded(&e) && self.state(vm).await.is_ok_and(|s| s.is_up()) => {
                self.say(&vm.domain, "started meanwhile by another bring-up");
                Ok(())
            }
            Err(e) => Err(e).with_context(|| format!("starting {}", vm.domain)),
        }
    }

    /// Raise a VM's vCPUs to what this host's sizing gives now, for the
    /// boot it is about to have: a VM made when a VM was half the host
    /// keeps that until it is told otherwise. Never lowered — a vCPU idle
    /// costs nothing — and its memory stays what it was made with, which
    /// is what placement counted.
    fn raise_vcpus(&self, vm: &Vm) -> Result<()> {
        let path = vm.record_path();
        let mut record = MachineRecord::read(&path)?;
        let want = Sizing::for_host().vcpus;
        if record.vcpus >= want {
            return Ok(());
        }
        self.say(
            &vm.domain,
            format!(
                "raised its vCPUs from {} to {want} for this boot",
                record.vcpus
            ),
        );
        record.vcpus = want;
        record.write(&path)
    }

    /// Whether `vm`'s sshd lets the IDE in: one `true`, over vsock. `Err`
    /// is what ssh said last, which is the one place a refusal names its
    /// reason ("Host key verification failed.", "Permission denied").
    async fn ssh_answers(&self, vm: &Vm) -> std::result::Result<(), String> {
        let keys = Keys::for_workspace(&vm.workspace_root);
        let (program, argv) = keys.ssh_argv(vm.ssh, ["true"]);
        let run = tokio::process::Command::new(&program)
            .args(&argv)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(Duration::from_secs(30), run).await {
            Ok(Ok(output)) if output.status.success() => Ok(()),
            Ok(Ok(output)) => Err(last_line(&String::from_utf8_lossy(&output.stderr))
                .unwrap_or_else(|| format!("ssh exited with {}", output.status))),
            Ok(Err(e)) => Err(format!("ssh could not run: {e}")),
            Err(_) => Err("ssh did not finish within 30s".into()),
        }
    }

    /// What the podman forward's unit says of itself, for a bring-up that
    /// failed waiting on it: its state and result, and the last lines its
    /// ssh wrote — a forward that cannot log in says why only there.
    async fn forward_said(&self, vm: &Vm) -> String {
        let unit = podman_unit(&vm.domain);
        let shown = self
            .systemctl(&["show", "--property=ActiveState,SubState,Result", &unit])
            .await
            .unwrap_or_default()
            .replace('\n', ", ");
        let journal = self
            .run(
                "journalctl",
                vec![
                    "--user".into(),
                    "--unit".into(),
                    unit.clone(),
                    "--lines=3".into(),
                    "--output=cat".into(),
                    "--no-pager".into(),
                ],
            )
            .await
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" / ");
        if journal.is_empty() {
            format!("its podman forward ({unit}): {shown}")
        } else {
            format!("its podman forward ({unit}): {shown}; it said: {journal}")
        }
    }

    /// Wait for the guest to be usable: sshd answering over vsock, the
    /// podman socket forwarded and its connection registered, and podman in
    /// the guest answering through it. A deadline missed comes back with
    /// the serial console's last lines, which is where a guest that did not
    /// boot says why — and vmspawn, when it is vmspawn that refused.
    pub async fn wait_ready(&self, vm: &Vm, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        self.say(
            &vm.domain,
            format!(
                "waiting for the guest's sshd over {} (up to {}s)",
                vm.ssh,
                timeout.as_secs()
            ),
        );
        loop {
            let ssh_said = match self.ssh_answers(vm).await {
                Ok(()) => break,
                Err(said) => said,
            };
            // A guest that is going down while we wait for it to come up —
            // the last window's shutdown landing, or vmspawn refusing to
            // start it — is not going to answer; say so at once rather than
            // at the deadline, and let the caller bring it back
            // (`ensure_running`).
            if let Ok(state) = self.state(vm).await {
                if state != VmState::Running {
                    self.say(
                        &vm.domain,
                        format!("the guest went down while we waited for sshd (it is {state:?})"),
                    );
                    bail!(
                        "{} went down while coming up\n{}",
                        vm.domain,
                        serial_tail(&vm.serial_log_path(), 20)
                    );
                }
            }
            if Instant::now() > deadline {
                bail!(
                    "{} did not let ssh in over {} within {}s (ssh said: {ssh_said})\n{}",
                    vm.domain,
                    vm.ssh,
                    timeout.as_secs(),
                    serial_tail(&vm.serial_log_path(), 20)
                );
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        self.say(
            &vm.domain,
            "sshd answers; forwarding the guest's podman socket and waiting for podman in it",
        );
        self.forward_podman(vm).await?;
        self.register_connection(vm).await?;
        let target = PodmanTarget::connection(&vm.domain, self.sandboxed);
        loop {
            match crate::substrate::probe(&target).await {
                Ok(()) => {
                    self.say(&vm.domain, "podman in the guest answers; the VM is ready");
                    if let Err(e) = self.tune_guest(vm).await {
                        tracing::warn!("{}: guest not tuned: {e:#}", vm.domain);
                        self.say(&vm.domain, format!("the guest was not tuned: {e:#}"));
                    }
                    return Ok(());
                }
                Err(_)
                    if self
                        .state(vm)
                        .await
                        .is_ok_and(|state| state != VmState::Running) =>
                {
                    self.say(&vm.domain, "the guest went down while we waited for podman");
                    bail!("{} went down while coming up", vm.domain);
                }
                Err(e) if Instant::now() > deadline => bail!(
                    "podman in {} did not answer over connection {} within {}s ({e}); {}\n{}",
                    vm.domain,
                    vm.domain,
                    timeout.as_secs(),
                    self.forward_said(vm).await,
                    serial_tail(&vm.serial_log_path(), 20)
                ),
                Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
            }
        }
    }

    /// The guest's podman socket forwarded to this host
    /// ([`podman_forward_argv`]), unless its forward runs already.
    async fn forward_podman(&self, vm: &Vm) -> Result<()> {
        let SshAddr::Vsock(cid) = vm.ssh else {
            return Ok(());
        };
        let unit = podman_unit(&vm.domain);
        if self.unit_is_up(&unit).await {
            return Ok(());
        }
        let keys = Keys::for_workspace(&vm.workspace_root);
        match self
            .run("systemd-run", podman_forward_argv(&keys, &vm.domain, cid))
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if already_loaded(&e) && self.unit_is_up(&unit).await => Ok(()),
            Err(e) => Err(e).context("forwarding the guest's podman socket"),
        }
    }

    /// Whether `unit` is active, or on its way there.
    async fn unit_is_up(&self, unit: &str) -> bool {
        let active = self
            .systemctl(&["show", "--property=ActiveState", "--value", unit])
            .await
            .unwrap_or_default();
        VmState::of_unit(&active) == VmState::Running
    }

    /// `podman system connection add`, named for the VM. Replaces a stale
    /// one of the same name.
    async fn register_connection(&self, vm: &Vm) -> Result<()> {
        register_connection(vm, self.sandboxed).await
    }

    /// Bring a VM up if it is not, and report what it costs. One at a time
    /// per VM in this process ([`BRINGING_UP`]): a second caller waits for
    /// the first, and then finds it running and only waits for it to be
    /// ready, which is at once.
    pub async fn ensure_running(&self, vm: &Vm) -> Result<VmFacts> {
        let lock = bring_up_lock(&vm.domain);
        let _one = lock.lock().await;
        // Its host key pinned again before anything connects: a VM whose
        // line went missing — a `known_hosts` written over by a racing
        // writer, before the writes were locked — waited out the whole
        // ready timeout at every bring-up, its ssh refused as an unknown
        // host. Idempotent.
        if let SshAddr::Vsock(_) = vm.ssh {
            Keys::for_workspace(&vm.workspace_root)
                .record_host(vm.ssh)
                .with_context(|| format!("pinning {}'s host key", vm.domain))?;
        }
        self.bring_up(vm).await?;
        if let Err(first) = self.wait_ready(vm, READY_TIMEOUT).await {
            // A window closed a moment before this one opened sent the VM
            // a power-off that landed after our state read "running": the
            // guest went down while we waited for it (2026-09-21: a
            // relaunch thirty seconds after a close, and a ladder that gave
            // up). Once more from the top, then the failure is real.
            match self.state(vm).await? {
                VmState::Running => return Err(first),
                _ => {
                    self.say(
                        &vm.domain,
                        "went down while coming up — a shutdown from the last window landed; bringing it up again",
                    );
                    self.bring_up(vm).await?;
                    self.wait_ready(vm, READY_TIMEOUT).await?;
                }
            }
        }
        self.facts(vm).await
    }

    /// Start `vm` unless it is running. A VM still shutting down — the
    /// previous window's power-off in flight — is waited out first,
    /// because that is a state a VM leaves on its own within seconds, and
    /// a launch that met it used to give up on the whole workspace.
    async fn bring_up(&self, vm: &Vm) -> Result<()> {
        // Held until its unit has started: no window's disposal removes
        // it from here on ([`Self::dispose`]).
        let _in_use = crate::guest::lock_file(use_lock_path(&vm.domain)).await?;
        // What it returns with of its exit sync is read before the marker
        // goes, and judged once its state is known (`note_return`).
        let record = crate::disposable::exit_record(vm);
        // In use from here on, so what it holds is no longer known: the
        // marker its last window left goes before anything can write.
        crate::disposable::withdraw(&vm.domain);
        self.settle_deferred_shutdown(&vm.workspace_root, Some(&vm.domain))
            .await;
        let deadline = Instant::now() + SHUTDOWN_WAIT;
        let mut said_waiting = false;
        loop {
            match self.state(vm).await? {
                VmState::Running => {
                    self.say(&vm.domain, "the VM is already running");
                    crate::disposable::note_return(vm, record, true).await;
                    return Ok(());
                }
                // Frozen by the disk guard: it goes on once the host has
                // room, and not before, since what froze it was its
                // writing the host full.
                VmState::Paused => {
                    if crate::sizing::host_short(&disks_dir()) {
                        bail!("{} is paused: {}", vm.domain, paused_reason(&vm.domain));
                    }
                    self.thaw(&vm.domain).await?;
                    PAUSED_WHY.lock().unwrap().remove(&vm.domain);
                    self.say(&vm.domain, "thawed: this host has room again");
                    crate::disposable::note_return(vm, record, true).await;
                    return Ok(());
                }
                VmState::ShutOff => {
                    if let Err(e) = self.raise_vcpus(vm) {
                        self.say(&vm.domain, format!("its vCPUs could not be raised: {e:#}"));
                    }
                    crate::disposable::note_return(vm, record, false).await;
                    return self.start(vm).await;
                }
                VmState::Other(state) if state == "in shutdown" => {
                    if !said_waiting {
                        said_waiting = true;
                        self.say(
                            &vm.domain,
                            format!(
                                "still shutting down from the last window; waiting for it (up to {}s)",
                                SHUTDOWN_WAIT.as_secs()
                            ),
                        );
                    }
                    if Instant::now() >= deadline {
                        bail!(
                            "{} has been shutting down for over {}s and has not stopped",
                            vm.domain,
                            SHUTDOWN_WAIT.as_secs()
                        );
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                VmState::Other(state) => bail!(
                    "{} is {state}, which is not a state the IDE brings a VM up from",
                    vm.domain
                ),
            }
        }
    }

    /// A running VM's counters: CPU time from its unit, the disk's bytes
    /// and the guest's memory as qemu holds it from its cgroup
    /// ([`parse_cgroup_reading`]), and the network from the guest
    /// ([`parse_net_dev`]), since user-mode networking keeps no counter on
    /// this side. Cumulative where they are counters; the meter takes
    /// differences. A part that cannot be read is `None`, and a VM whose
    /// unit is not up is an error, for its last reading not to be the
    /// baseline of the next boot's first.
    pub async fn vm_stats(&self, vm: &Vm) -> Result<VmStats> {
        let shown = self
            .systemctl(&[
                "show",
                "--property=ActiveState,CPUUsageNSec,ControlGroup,FreezerState",
                &vm_unit(&vm.domain),
            ])
            .await?;
        let active = shown
            .lines()
            .find_map(|line| line.strip_prefix("ActiveState="))
            .unwrap_or("");
        if !VmState::of_unit(active).is_up() {
            bail!("{} is not running ({active})", vm.domain);
        }
        let mut stats = parse_unit_stats(&shown);
        if stats.frozen {
            return Ok(stats);
        }
        if let Some(group) = shown
            .lines()
            .find_map(|line| line.strip_prefix("ControlGroup="))
            .filter(|group| group.starts_with('/'))
        {
            if let Ok(text) = self
                .run(
                    "sh",
                    vec![
                        "-c".into(),
                        CGROUP_READING_SCRIPT.into(),
                        "sh".into(),
                        format!("/sys/fs/cgroup{group}"),
                    ],
                )
                .await
            {
                (stats.rss_kib, stats.disk) = parse_cgroup_reading(&text);
            }
        }
        let keys = Keys::for_workspace(&vm.workspace_root);
        let (program, argv) = keys.ssh_argv(vm.ssh, ["cat", "/proc/net/dev"]);
        if let Ok(Ok(output)) = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::process::Command::new(&program)
                .args(&argv)
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        {
            if output.status.success() {
                stats.network = Some(parse_net_dev(&String::from_utf8_lossy(&output.stdout)));
            }
        }
        Ok(stats)
    }

    /// Leave this workspace's VMs to their guests, which power off once
    /// the IDE has been gone a while ([`GUEST_IDLE_OFF_SCRIPT`]: half an
    /// hour quiet, eight hours at most), with a watcher on the host for the
    /// one thing a guest cannot do for itself — a VM the close marked
    /// disposable is re-checked, its containers stopped, as it goes down
    /// ([`DEFERRED_SHUTDOWN_SCRIPT`]). The watcher is a transient user timer
    /// that outlives this process — the window is closing — and that a
    /// relaunch stops ([`Self::settle_deferred_shutdown`]).
    ///
    /// It powered every VM off two minutes after the close until
    /// 2026-12-02, which ended whatever an agent or a build had going
    /// (David: "let things continue running while the IDE is detached").
    /// Its service lists the workspace's running VMs itself each time, so
    /// a VM the registry never registered this session is watched all the
    /// same. One timer per workspace, by its name. Blocking, briefly: the
    /// close runs it off the GTK thread.
    pub fn shutdown_deferred(&self, workspace_root: &Path) -> std::io::Result<()> {
        // One timer per workspace by construction, not only by the
        // caller's care: one already pending is stopped first, since its
        // name is taken while it is (2026-10-02's sleeper that stopped the
        // VM under the window that cancelled "it").
        self.cancel_deferred_shutdown(workspace_root);
        let (program, args) = host_argv(
            self.sandboxed,
            "systemd-run",
            shutdown_timer_argv(workspace_root),
        );
        let status = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()?;
        if !status.success() {
            return Err(std::io::Error::other(format!(
                "systemd-run could not set the watcher's timer ({status})"
            )));
        }
        Ok(())
    }

    /// Clear whatever [`Self::shutdown_deferred`] left for this workspace,
    /// its timer and its service, whatever state they are in — what a
    /// close does before it sets a timer of its own, whose names these
    /// are. Blocking, briefly: the close runs off the GTK thread.
    pub fn cancel_deferred_shutdown(&self, workspace_root: &Path) {
        let unit = shutdown_unit(workspace_root);
        let mut argv = vec!["--user".to_string(), "stop".to_string()];
        argv.extend([format!("{unit}.timer"), format!("{unit}.service")]);
        let (program, args) = host_argv(self.sandboxed, "systemctl", argv);
        let _ = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }

    /// The last window's watcher of this workspace's VMs
    /// ([`Self::shutdown_deferred`]), dealt with before one of them is
    /// brought up — at the top of a reconcile, and in every bring-up — and
    /// what it was:
    ///
    /// - **waiting** between its looks: its timer stopped, so it never
    ///   fires again, and its service with it.
    /// - **at work**: its service is running — asking the guests whether
    ///   they are due, which takes a second, or re-checking and powering
    ///   one off, after which a guest that heard it stays `active` until
    ///   qemu exits, and would be taken for a running one. Waited for, up
    ///   to [`FIRED_SHUTDOWN_WAIT`], so every guest it reached is down
    ///   before anything starts it again; only then is a service still at
    ///   it stopped. Not stopped at once: a re-check it is running
    ///   (`disposable::recheck_script`) is half done, and which guests had
    ///   the power-off would be anybody's guess.
    /// - **nothing**.
    ///
    /// `domain` is the VM being brought up, for its log, or `None`.
    pub async fn settle_deferred_shutdown(
        &self,
        workspace_root: &Path,
        domain: Option<&str>,
    ) -> DeferredShutdown {
        let unit = shutdown_unit(workspace_root);
        let (timer, service) = (format!("{unit}.timer"), format!("{unit}.service"));
        let read = || async {
            let shown = self
                .systemctl(&[
                    "show",
                    "--property=Id,ActiveState,SubState",
                    &timer,
                    &service,
                ])
                .await
                .unwrap_or_default();
            deferred_shutdown_of(&shown, &timer, &service)
        };
        let say = |line: &str| match domain {
            Some(domain) => self.say(domain, line),
            None => tracing::info!("{}: {line}", workspace_root.display()),
        };
        match read().await {
            DeferredShutdown::Cancelled => {
                let _ = self.systemctl(&["stop", &timer, &service]).await;
                say("the last window's watcher of its VMs stopped; they are this window's again");
                DeferredShutdown::Cancelled
            }
            DeferredShutdown::Fired => {
                say(&format!(
                    "the last window's watcher was at work as this one opened; waiting for it \
                     to finish (up to {}s) before starting its VMs again",
                    FIRED_SHUTDOWN_WAIT.as_secs()
                ));
                let deadline = Instant::now() + FIRED_SHUTDOWN_WAIT;
                while read().await == DeferredShutdown::Fired && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                let _ = self.systemctl(&["stop", &timer, &service]).await;
                DeferredShutdown::Fired
            }
            DeferredShutdown::Nothing => DeferredShutdown::Nothing,
        }
    }

    /// What `vm`'s guest said at its idle power-off's last look
    /// ([`GUEST_IDLE_STATE`]), read over its ssh in at most ten seconds;
    /// `None` when it did not answer, or said nothing the idle power-off
    /// writes. Not a client of podman's socket, so asking is not taken for
    /// the IDE being back.
    pub async fn detached_status(&self, vm: &Vm) -> Option<DetachedStatus> {
        let keys = Keys::for_workspace(&vm.workspace_root);
        let (program, argv) = keys.ssh_argv(vm.ssh, ["cat", GUEST_IDLE_STATE]);
        let output = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::process::Command::new(&program)
                .args(&argv)
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .ok()?
        .ok()?;
        if !output.status.success() {
            return None;
        }
        DetachedStatus::parse(&String::from_utf8_lossy(&output.stdout))
    }

    /// Tell `workspace_root`'s running VMs on this machine, all at once and
    /// each in at most [`KEEPER_MARK_TIMEOUT`], that a keeper is attached
    /// — or no longer is — rather than the IDE ([`GUEST_KEEPER_MARKER`]):
    /// over each one's ssh, as [`GUEST_USER`], which is no client of
    /// podman's socket. A cloud host is left alone: the keeper attaches to
    /// none (`EnvironmentRegistry::attach_running`). The VMs it was done
    /// on; one that did not answer is said in the log, and is otherwise no
    /// error, since a guest that never hears the marker treats the keeper
    /// as the IDE, which is how it was before the marker.
    pub async fn keeper_mark(&self, workspace_root: &Path, mark: &KeeperMark) -> Vec<String> {
        let Some(command) = keeper_mark_command(GUEST_KEEPER_MARKER, mark) else {
            tracing::warn!("a keeper's token that is not one: {mark:?}");
            return Vec::new();
        };
        let vms: Vec<Vm> = self
            .list(workspace_root)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|vm| vm.state == VmState::Running && vm.cloud.is_none())
            .collect();
        let mut marks = tokio::task::JoinSet::new();
        for vm in vms {
            let command = command.clone();
            marks.spawn(async move {
                let keys = Keys::for_workspace(&vm.workspace_root);
                // One argument: ssh hands the remote side one line, which
                // the guest user's shell runs.
                let (program, argv) = keys.ssh_argv(vm.ssh, [command]);
                let ran = tokio::time::timeout(
                    KEEPER_MARK_TIMEOUT,
                    tokio::process::Command::new(&program)
                        .args(&argv)
                        .stdin(std::process::Stdio::null())
                        .kill_on_drop(true)
                        .output(),
                )
                .await;
                let said = match &ran {
                    Ok(Ok(output)) if output.status.success() => None,
                    Ok(Ok(output)) => {
                        Some(String::from_utf8_lossy(&output.stderr).trim().to_string())
                    }
                    Ok(Err(e)) => Some(e.to_string()),
                    Err(_) => Some(format!(
                        "no answer within {}s",
                        KEEPER_MARK_TIMEOUT.as_secs()
                    )),
                };
                (vm.domain, said)
            });
        }
        let mut done = Vec::new();
        while let Some(joined) = marks.join_next().await {
            let Ok((domain, said)) = joined else {
                continue;
            };
            match said {
                None => done.push(domain),
                Some(said) => tracing::warn!("{domain}: the keeper's marker ({mark:?}): {said}"),
            }
        }
        done.sort();
        done
    }

    /// Bring a running VM up to what a new VM's credentials write — the
    /// stop timeouts, the idle power-off, sshd's limits, the cache
    /// reclaim, the tidy, the masks, the vsock policy, the egress
    /// ruleset — and grow its root
    /// filesystem to fill its disk ([`guest_tuning_script`]). Idempotent,
    /// and run at every bring-up — but not again in the same boot once it
    /// has run clean: a run marks the guest's `/run` with the script's
    /// digest ([`GUEST_TUNED_MARK`]), and the script ends at once where
    /// the mark is its own. A relaunch over a running VM spent over a
    /// second here on every launch (2026-12-20), redoing what was done.
    pub async fn tune_guest(&self, vm: &Vm) -> Result<()> {
        let digest = {
            use sha2::Digest;
            sha2::Sha256::digest(guest_tuning_script().as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        let script = format!(
            "[ \"$(cat {GUEST_TUNED_MARK} 2>/dev/null)\" = {digest} ] && echo tuned && exit 0\n{}",
            guest_tuning_script()
        );
        let keys = Keys::for_workspace(&vm.workspace_root);
        let (program, argv) = keys.ssh_argv(vm.ssh, ["sudo", "-n", "sh", "-s"]);
        let mut child = tokio::process::Command::new(&program)
            .args(&argv)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .context("running sh in the guest")?;
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            stdin.write_all(script.as_bytes()).await?;
        }
        let output = child.wait_with_output().await?;
        if !output.status.success() {
            bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
        }
        let said = String::from_utf8_lossy(&output.stdout);
        if said.lines().any(|line| line == "tuned") {
            return Ok(());
        }
        // A step that failed without ending the tuning says so on stderr.
        let mut clean = true;
        for failed in String::from_utf8_lossy(&output.stderr)
            .lines()
            .filter_map(|line| line.strip_prefix("taste-tune: "))
        {
            clean = false;
            tracing::warn!("{}: guest tuning: {failed}", vm.domain);
            self.say(&vm.domain, format!("guest tuning: {failed}"));
        }
        // Marked only when every step went through, so a step that failed
        // is tried again at the next bring-up.
        if clean {
            let (program, argv) = keys.ssh_argv(vm.ssh, ["sudo", "-n", "sh", "-s"]);
            let mark = format!("printf '%s\\n' {digest} > {GUEST_TUNED_MARK}\n");
            let marked = async {
                let mut child = tokio::process::Command::new(&program)
                    .args(&argv)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()?;
                if let Some(mut stdin) = child.stdin.take() {
                    use tokio::io::AsyncWriteExt;
                    stdin.write_all(mark.as_bytes()).await?;
                }
                child.wait().await
            }
            .await;
            if !marked.as_ref().is_ok_and(|status| status.success()) {
                tracing::info!("{}: the guest's tuning was not marked as done", vm.domain);
            }
        }
        if said.lines().any(|line| line == "grown") {
            self.say(
                &vm.domain,
                "its root filesystem grown to fill its disk, which takes from this host only \
                 what the guest writes",
            );
        }
        if said.lines().any(|line| line == "changed") {
            self.say(
                &vm.domain,
                "guest tuned: stop timeouts of 10s per unit and 15s for the user manager, a \
                 power-off five minutes after the IDE's last use of it, sshd's connection \
                 limits sized for the IDE, what containers run first in the out-of-memory \
                 killer's way and making them no kernel keyrings, cold page cache handed back and memory compacted every \
                 minute, stale images collected and the disk trimmed every hour, the \
                 journal held to 256 MiB, zincati and Fedora's countme, firmware, and RAID \
                 timers masked, \
                 systemd's vsock ssh let through SELinux, and the egress rules current",
            );
        }
        Ok(())
    }

    /// Whether this host still has room for what its VMs write, checked at
    /// every [`crate::sizing::DISK_CHECK_EVERY`] while `vm` runs. A VM's
    /// disk is sparse and large, so nothing was reserved for it and it
    /// never needs growing: it is the HOST that runs short. When the room
    /// past the desktop's floor is under [`crate::sizing::DISK_LOW_GIB`],
    /// the running guests are trimmed ([`Self::trim_guests`]), and then
    /// marked VMs nobody is using go, least recently used first
    /// (`disposable::clear_for_floor`), and what
    /// is still short is said once, until there is room again — and is what
    /// a build that ran out of space quotes ([`disk_short_reason`]). A VM
    /// on a cloud host is its own host.
    pub async fn watch_disk(&self, vm: &Vm) -> Result<()> {
        if vm.cloud.is_some() {
            return Ok(());
        }
        let dir = disks_dir();
        if !crate::sizing::host_short(&dir) {
            SHORT_TOLD.lock().unwrap().remove(&vm.domain);
            return Ok(());
        }
        let cleared = {
            let _budget = disk_budget().await;
            crate::disposable::clear_for_floor(self, vm).await
        };
        match cleared {
            Ok(()) => {
                SHORT_TOLD.lock().unwrap().remove(&vm.domain);
            }
            Err(why) => {
                if SHORT_TOLD.lock().unwrap().contains_key(&vm.domain) {
                    return Ok(());
                }
                let free = taste_core::environment::free_bytes(&dir).unwrap_or(0);
                let said = format!(
                    "this host has {:.1} GiB free, and {} GiB of it is kept free for the \
                     desktop; the VMs' disks take from it as their guests write, so free some \
                     space — {why}",
                    free as f64 / GIB as f64,
                    taste_core::environment::MIN_FREE_DISK_BYTES / GIB,
                );
                self.say(&vm.domain, said.clone());
                taste_core::app_log::push("warn", "substrate", &said);
                SHORT_TOLD.lock().unwrap().insert(vm.domain.clone(), said);
            }
        }
        Ok(())
    }

    /// The host's disk guarded against the guests writing it full
    /// ([`crate::sizing::disk_guard`]), once per
    /// [`crate::sizing::DISK_GUARD_EVERY`] from any window, for every VM on
    /// this host whichever window's it is — the disk is the host's: under
    /// the desktop's floor the VMs writing are frozen, the busiest first,
    /// and once the host is no longer short every frozen one is thawed.
    /// The VMs' units are read only while the host is short, or when
    /// `look_anyway` asks (the slower tick, which thaws a VM an earlier
    /// window froze), since a statfs is all a host with room needs. What
    /// it did, said on each VM's log and in the app log.
    ///
    /// With the acts, what to tell the user about the host's room, when it
    /// has just gone under one of [`crate::sizing::DISK_WARN_GIB`]: the
    /// units are read on that look too, for the rate the VMs write at.
    pub async fn guard_disk(
        &self,
        look_anyway: bool,
    ) -> (Vec<crate::sizing::DiskGuardAct>, Option<String>) {
        use crate::sizing::{DiskGuardAct, GuestWriting};
        let Some(free) = taste_core::environment::free_bytes(&disks_dir()) else {
            return (Vec::new(), None);
        };
        let short = free.saturating_sub(taste_core::environment::MIN_FREE_DISK_BYTES)
            < crate::sizing::DISK_LOW_GIB * GIB;
        let warn = crate::sizing::disk_warning_due(free, &mut DISK_TOLD.lock().unwrap());
        if !short && !look_anyway && warn.is_none() {
            return (Vec::new(), None);
        }
        let Ok(text) = self
            .systemctl(&[
                "show",
                "--property=Id,ActiveState,FreezerState,IOWriteBytes,ControlGroup",
                "taste-vm-*.service",
            ])
            .await
        else {
            return (
                Vec::new(),
                warn.map(|_| crate::sizing::disk_warning(free, None)),
            );
        };
        let mut units = parse_unit_writes(&text);
        // What each running VM wrote, counted as the meter counts it: on
        // the devices nothing is stacked on (`parse_cgroup_reading`).
        // systemd's `IOWriteBytes` sums every device the I/O passed, so on
        // an encrypted disk it is twice what was written, and a guard that
        // read it froze a VM at half the rate it meant to. That figure is
        // kept only for a VM whose cgroup could not be read.
        for (_, state, written, group) in units.iter_mut() {
            let Some(group) = group.as_deref().filter(|_| *state == VmState::Running) else {
                continue;
            };
            if let Ok(text) = self
                .run(
                    "sh",
                    vec![
                        "-c".into(),
                        CGROUP_READING_SCRIPT.into(),
                        "sh".into(),
                        format!("/sys/fs/cgroup{group}"),
                    ],
                )
                .await
            {
                if let (_, Some((_, wrote))) = parse_cgroup_reading(&text) {
                    *written = wrote;
                }
            }
        }
        let now = Instant::now();
        let vms: Vec<GuestWriting> = {
            let mut readings = WRITE_READINGS.lock().unwrap();
            readings.retain(|name, _| units.iter().any(|(unit, ..)| unit == name));
            units
                .iter()
                .filter(|(_, state, ..)| state.is_up())
                .map(|(name, state, written, _)| {
                    let rate = readings.insert(name.clone(), (now, *written)).and_then(
                        |(then, before)| {
                            let seconds = now.duration_since(then).as_secs_f64();
                            (seconds > 0.0 && seconds <= RATE_FRESH_FOR.as_secs_f64())
                                .then(|| (written.saturating_sub(before) as f64 / seconds) as u64)
                        },
                    );
                    GuestWriting {
                        name: name.clone(),
                        bytes_per_sec: rate,
                        frozen: *state == VmState::Paused,
                    }
                })
                .collect()
        };
        let warning = warn.map(|_| {
            let rates: Vec<u64> = vms
                .iter()
                .filter(|vm| !vm.frozen)
                .filter_map(|vm| vm.bytes_per_sec)
                .collect();
            crate::sizing::disk_warning(free, (!rates.is_empty()).then(|| rates.iter().sum()))
        });
        let acts = crate::sizing::disk_guard(free, &vms);
        let floor = taste_core::environment::MIN_FREE_DISK_BYTES;
        let room = floor + crate::sizing::DISK_LOW_GIB * GIB;
        for act in &acts {
            match act {
                DiskGuardAct::Freeze(name) => {
                    let rate = vms
                        .iter()
                        .find(|vm| vm.name == *name)
                        .and_then(|vm| vm.bytes_per_sec)
                        .unwrap_or(0);
                    if let Err(e) = self.freeze(name).await {
                        tracing::warn!("{name}: could not be frozen: {e:#}");
                        continue;
                    }
                    let why = format!(
                        "this host's disk was down to {:.1} GiB free, under the {} GiB kept for \
                         the desktop, while this VM wrote {} MiB/s to it; it goes on by itself \
                         once {} GiB are free",
                        free as f64 / GIB as f64,
                        floor / GIB,
                        rate >> 20,
                        room / GIB,
                    );
                    self.say(name, format!("paused: {why}"));
                    taste_core::app_log::push(
                        "warn",
                        "substrate",
                        &format!("{name} paused: {why}. Free some space on this host."),
                    );
                    PAUSED_WHY.lock().unwrap().insert(name.clone(), why);
                }
                DiskGuardAct::Thaw(name) => {
                    if let Err(e) = self.thaw(name).await {
                        tracing::warn!("{name}: could not be thawed: {e:#}");
                        continue;
                    }
                    let said = format!(
                        "going on: this host has {:.1} GiB free again",
                        free as f64 / GIB as f64
                    );
                    self.say(name, said.clone());
                    taste_core::app_log::push("info", "substrate", &format!("{name} {said}"));
                    PAUSED_WHY.lock().unwrap().remove(name);
                }
            }
        }
        (acts, warning)
    }

    /// Every running guest on this host trimmed now, whichever window's it
    /// is — `fstrim` over its ssh, as root, as its hourly tidy does
    /// ([`GUEST_TIDY_SERVICE`]) — so what the guests have freed since their
    /// last tidy is the host's again: the first thing a host short of room
    /// tries, before any VM is cleared for it (`disposable::clear_for_floor`,
    /// `disposable::clear_for_room`). A guest trimmed in the last
    /// [`TRIM_AGAIN_AFTER`] is not asked again, and a frozen one cannot be.
    /// The guests trimmed.
    pub async fn trim_guests(&self) -> usize {
        let vms: Vec<Vm> = self
            .list_all()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|vm| vm.state == VmState::Running && vm.cloud.is_none())
            .filter(|vm| {
                TRIMMED
                    .lock()
                    .unwrap()
                    .get(&vm.domain)
                    .is_none_or(|then| then.elapsed() >= TRIM_AGAIN_AFTER)
            })
            .collect();
        let mut trims = tokio::task::JoinSet::new();
        for vm in vms {
            TRIMMED
                .lock()
                .unwrap()
                .insert(vm.domain.clone(), Instant::now());
            trims.spawn(async move {
                let keys = Keys::for_workspace(&vm.workspace_root);
                let (program, argv) = keys.ssh_argv(
                    vm.ssh,
                    [
                        "sudo",
                        "-n",
                        "sh",
                        "-c",
                        "sync && fstrim --all --quiet-unsupported",
                    ],
                );
                let ran = tokio::time::timeout(
                    TRIM_TIMEOUT,
                    tokio::process::Command::new(&program)
                        .args(&argv)
                        .stdin(std::process::Stdio::null())
                        .kill_on_drop(true)
                        .output(),
                )
                .await;
                let trimmed = matches!(&ran, Ok(Ok(output)) if output.status.success());
                (vm.domain, trimmed)
            });
        }
        let mut trimmed = 0;
        while let Some(done) = trims.join_next().await {
            if let Ok((domain, ok)) = done {
                if ok {
                    trimmed += 1;
                    self.say(
                        &domain,
                        "gave the host back the disk space this VM had freed, since the host \
                         is low on room",
                    );
                } else {
                    tracing::warn!("{domain}: could not be trimmed for a host short of room");
                }
            }
        }
        trimmed
    }

    /// An ACPI power-off, through the user's machined. The guest stops
    /// cleanly and keeps its disk; the next `start` is a warm boot. A VM
    /// already down is stopped.
    pub async fn stop(&self, vm: &Vm) -> Result<()> {
        // A frozen guest hears nothing, and its vmspawn, frozen with it,
        // cannot pass the power-off on: thawed first.
        if self.state(vm).await? == VmState::Paused {
            self.say(&vm.domain, "thawed, to be powered off");
            self.thaw(&vm.domain).await?;
        }
        self.say(&vm.domain, "asked the guest to power off (ACPI)");
        let asked = self
            .machinectl("poweroff", &vm.domain)
            .await
            .with_context(|| format!("powering off {}", vm.domain))?;
        // A unit up whose machine is not registered yet — vmspawn starting
        // — is told by its manager instead.
        if !asked && self.state(vm).await? != VmState::ShutOff {
            self.stop_unit(&vm_unit(&vm.domain), false).await?;
        }
        Ok(())
    }

    /// `systemctl --user stop` of a VM's unit, thawed first: a frozen unit
    /// is refused a stop outright ([`vm_unit_stop`]). Which is a power-off
    /// of its guest, waited for unless `wait` is false.
    pub(crate) async fn stop_unit(&self, unit: &str, wait: bool) -> Result<()> {
        let _ = self.systemctl(&["thaw", unit]).await;
        if wait {
            self.systemctl(&["stop", unit]).await
        } else {
            self.systemctl(&["stop", "--no-block", unit]).await
        }
        .map(drop)
    }

    /// Ended now: the machine terminated, or its unit stopped where
    /// machined does not have it, and waited for.
    async fn terminate(&self, vm: &Vm) -> Result<()> {
        // Thawed, so it ends at once: a frozen process takes its signal
        // only once it runs.
        if self.state(vm).await.ok() == Some(VmState::Paused) {
            let _ = self.thaw(&vm.domain).await;
        }
        if !self.machinectl("terminate", &vm.domain).await? {
            self.stop_unit(&vm_unit(&vm.domain), true).await?;
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.state(vm).await? != VmState::ShutOff && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Ok(())
    }

    /// Ended, whatever it was doing, with its podman forward — for a VM
    /// about to be removed. What could not be ended is logged: removal
    /// goes on regardless.
    pub(crate) async fn end(&self, vm: &Vm) {
        if self
            .state(vm)
            .await
            .is_ok_and(|state| state != VmState::ShutOff)
        {
            if let Err(e) = self.terminate(vm).await {
                tracing::warn!("{}: could not be terminated: {e:#}", vm.domain);
            }
        }
        // Bound to the VM's unit, so already gone; stopped all the same for
        // a forward that outlived it some other way.
        let _ = self.systemctl(&["stop", &podman_unit(&vm.domain)]).await;
    }

    /// Shut `vm` down and wait until it is off: an ACPI power-off, and a
    /// terminate when the guest has not gone in `grace`. For a VM whose
    /// memory is wanted now — a move's old VM, its last environment's work
    /// already carried out of it (`Pool::place`).
    pub async fn power_off(&self, vm: &Vm, grace: Duration) -> Result<()> {
        self.stop(vm).await?;
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if self.state(vm).await? == VmState::ShutOff {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        self.say(
            &vm.domain,
            format!(
                "still up {}s after the power-off; terminated",
                grace.as_secs()
            ),
        );
        self.terminate(vm)
            .await
            .with_context(|| format!("terminating {}", vm.domain))
    }

    /// Remove a VM entirely: its machine, its disk, its record, its
    /// credentials, its log, its podman forward and connection, and its
    /// `known_hosts` line. The base image stays. A VM still up is
    /// terminated first: this is for a VM the user, or a Rebuild, said to
    /// remove. One removed because it is disposable goes through
    /// [`Self::dispose`], which never ends one that came into use.
    pub async fn destroy(&self, vm: &Vm) -> Result<()> {
        if self.state(vm).await? != VmState::ShutOff {
            self.terminate(vm)
                .await
                .with_context(|| format!("terminating {}", vm.domain))?;
        }
        self.end(vm).await;
        self.remove(vm).await
    }

    /// `vm` removed to make room, or after long disuse, only if it may
    /// still go at the moment it goes — not as a snapshot taken a while
    /// before judged it: shut off, recorded as synced at its IDE's exit and
    /// confirmed unchanged since, and held by no open window
    /// (`disposable::still_clearable`). A
    /// bring-up in this process holds it off ([`BRINGING_UP`]), and one in
    /// another window does too, through the VM's use lock
    /// ([`use_lock_path`]), which a bring-up holds from the moment it
    /// withdraws the marker until its unit has started. `Ok(false)` when it
    /// had come into use and was kept; never terminated.
    pub async fn dispose(&self, vm: &Vm) -> Result<bool> {
        let lock = bring_up_lock(&vm.domain);
        let Ok(_quiet) = lock.try_lock() else {
            return Ok(false);
        };
        let Some(_held) = crate::guest::try_lock_file(use_lock_path(&vm.domain)).await? else {
            return Ok(false);
        };
        if self.state(vm).await? != VmState::ShutOff || !crate::disposable::still_clearable(vm) {
            return Ok(false);
        }
        self.remove(vm).await?;
        Ok(true)
    }

    /// What is left of a VM that is down, removed: its files, its
    /// connection, and its pinned host key.
    async fn remove(&self, vm: &Vm) -> Result<()> {
        // Bound to the VM's unit, so already gone; stopped all the same for
        // a forward that outlived it some other way.
        let _ = self.systemctl(&["stop", &podman_unit(&vm.domain)]).await;
        for path in [
            vm.disk_path(),
            vm.record_path(),
            crate::disposable::marker_path(&vm.domain),
            crate::disposable::legacy_marker_path(&vm.domain),
            crate::disposable::recheck_path(&vm.domain),
            vm.serial_log_path(),
            use_lock_path(&vm.domain),
        ] {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!("removing {}: {e}", path.display()),
            }
        }
        let _ = std::fs::remove_dir_all(vm.credentials_dir());
        let podman = PodmanTarget::local(self.sandboxed);
        let (program, args) = podman.argv(["system", "connection", "remove", &vm.domain]);
        let _ = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .await;
        Keys::for_workspace(&vm.workspace_root).forget_host(vm.ssh)?;
        self.say(
            &vm.domain,
            "destroyed — the VM, its disk, its record, its credentials, its console log, and its connection are gone",
        );
        // The base it overlaid may have been the last of a release: gone
        // with it, rather than at whatever prunes next (David, 2026-12-02:
        // "I'd like those old images to get pruned").
        let freed = tokio::task::spawn_blocking(crate::guest::prune_unused_bases)
            .await
            .unwrap_or(0);
        if freed > 0 {
            self.say(
                &vm.domain,
                format!(
                    "removed {} MiB of base images no VM is built on",
                    freed >> 20
                ),
            );
        }
        Ok(())
    }

    /// What the VM is configured as and what it has taken.
    pub async fn facts(&self, vm: &Vm) -> Result<VmFacts> {
        let record = MachineRecord::read(&vm.record_path())?;
        let running = self.state(vm).await? == VmState::Running;
        let ceiling = crate::sizing::qcow2_virtual_size(&record.disk).map_or_else(
            || crate::sizing::disk_ceiling_gib(&disks_dir()),
            |b| b >> 30,
        );
        Ok(VmFacts::of_record(
            &record,
            running,
            ceiling,
            allocated_bytes(&record.disk),
        ))
    }
}

/// The records in `dir` whose file names start with `prefix`, read, and
/// those that could not be, with why.
fn read_records(dir: &Path, prefix: &str) -> (Vec<MachineRecord>, Vec<(PathBuf, String)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (Vec::new(), Vec::new());
    };
    let mut records = Vec::new();
    let mut unreadable = Vec::new();
    for entry in entries.flatten() {
        let named = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(prefix) && n.ends_with(".machine.json"));
        if !named {
            continue;
        }
        match MachineRecord::read(&entry.path()) {
            Ok(record) => records.push(record),
            Err(e) => unreadable.push((entry.path(), format!("{e:#}"))),
        }
    }
    (records, unreadable)
}

/// The records this install's disks directory holds that cannot be read,
/// with why: what the sweep reports, and leaves, since the disk beside
/// one may be the only copy of what its VM held.
pub fn unreadable_records() -> Vec<(PathBuf, String)> {
    read_records(&disks_dir(), "taste-").1
}

/// What [`VmSession::sweep_orphans`] did and found.
#[derive(Debug, Default)]
pub struct Sweep {
    /// What it removed or terminated: files, and units by name.
    pub removed: Vec<PathBuf>,
    /// The records it could not read, with why, left with their disks.
    pub unreadable: Vec<(PathBuf, String)>,
}

/// Whether a running VM unit's record, as its [`RECORD_ENV`] names it, is
/// this install's to judge: directly in one of `ours` (the disks
/// directory, the golden builder's), with no `..` to step out of it.
fn record_is_ours(record: &Path, ours: &[PathBuf]) -> bool {
    record.is_absolute()
        && !record
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        && record
            .parent()
            .is_some_and(|dir| ours.iter().any(|o| o == dir))
        && record
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".machine.json"))
}

/// The unreadable records already said in the app log
/// ([`VmSession::records`]).
static UNREADABLE_TOLD: tracing_mutex::stdsync::Mutex<std::collections::BTreeSet<PathBuf>> =
    tracing_mutex::stdsync::Mutex::new(std::collections::BTreeSet::new());

/// `systemctl show`'s blocks for the VM units, as `(name, state, record)`:
/// the VM's name from the unit's, its state from `ActiveState` and
/// `FreezerState`, and the record its [`RECORD_ENV`] names.
fn parse_units(text: &str) -> Vec<(String, VmState, Option<PathBuf>)> {
    let mut units = Vec::new();
    for block in text.split("\n\n") {
        let mut name = None;
        let (mut active, mut freezer) = ("", "");
        let mut record = None;
        for line in block.lines() {
            if let Some(id) = line.strip_prefix("Id=") {
                name = id
                    .strip_prefix("taste-vm-")
                    .and_then(|rest| rest.strip_suffix(".service"))
                    .map(str::to_string);
            } else if let Some(state) = line.strip_prefix("ActiveState=") {
                active = state;
            } else if let Some(state) = line.strip_prefix("FreezerState=") {
                freezer = state;
            } else if let Some(env) = line.strip_prefix("Environment=") {
                let env = env.trim().trim_matches('"');
                record = env
                    .strip_prefix(&format!("{RECORD_ENV}="))
                    .map(PathBuf::from);
            }
        }
        if let Some(name) = name {
            units.push((name, VmState::of_unit_freezer(active, freezer), record));
        }
    }
    units
}

/// `262` of `systemd 262 (262.1-1.fc45)`.
fn systemd_version(text: &str) -> Option<u32> {
    text.lines()
        .next()?
        .strip_prefix("systemd ")?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// The last line of what a tool wrote that says anything, trimmed.
fn last_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .map(str::to_string)
}

/// Whether `systemd-run` refused because the unit it was to make is there
/// already — made a moment earlier by another bring-up of the same VM.
fn already_loaded(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("already loaded or has a fragment file")
}

/// What a command was asked to do, for its error: the first argument that
/// is not an option, `systemctl show`, never `systemctl --user`.
fn subcommand(args: &[String]) -> &str {
    args.iter()
        .find(|arg| !arg.starts_with('-'))
        .map_or("", String::as_str)
}

/// A tool's stderr as one line. A tool says what failed on its first line
/// and why on the next, and whatever reads the error — the startup page's
/// step, a row's reason — keeps its first line only.
fn one_line(stderr: &str) -> String {
    stderr
        .lines()
        .map(|line| line.trim().trim_start_matches("error: "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(": ")
}

/// Held while room on the host's disk is decided and spent — a new VM's
/// disk made, or marked VMs cleared for a short host — by any window on
/// this host: an advisory `flock` on a file beside the disks, which the
/// kernel drops with the process however it ends. Every window's VMs share
/// the one disk, and two deciding at once each counted the same room.
/// `None` when the lock cannot be had at all, which is no reason to refuse
/// the work.
struct DiskBudget {
    _file: std::fs::File,
}

async fn disk_budget() -> Option<DiskBudget> {
    let path = disks_dir().join(".budget.lock");
    tokio::task::spawn_blocking(move || {
        use std::os::fd::AsRawFd;
        std::fs::create_dir_all(path.parent()?).ok()?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .ok()?;
        // SAFETY: flock on a descriptor this function owns, held open by
        // the returned value for as long as the lock is.
        let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0;
        locked.then_some(DiskBudget { _file: file })
    })
    .await
    .ok()
    .flatten()
}

/// The VMs on a host short of room, already said so
/// ([`VmSession::watch_disk`]): said once, not at every check.
static SHORT_TOLD: tracing_mutex::stdsync::Mutex<std::collections::BTreeMap<String, String>> =
    tracing_mutex::stdsync::Mutex::new(std::collections::BTreeMap::new());

/// The VMs [`VmSession::guard_disk`] froze, and why, for the VM's row
/// ([`paused_reason`]).
static PAUSED_WHY: tracing_mutex::stdsync::Mutex<std::collections::BTreeMap<String, String>> =
    tracing_mutex::stdsync::Mutex::new(std::collections::BTreeMap::new());

/// Each VM unit's last `IOWriteBytes`, and when it was read, for
/// [`VmSession::guard_disk`]'s rates.
static WRITE_READINGS: tracing_mutex::stdsync::Mutex<
    std::collections::BTreeMap<String, (Instant, u64)>,
> = tracing_mutex::stdsync::Mutex::new(std::collections::BTreeMap::new());

/// One bring-up of each VM at a time in this process, by name: two
/// environments woken together, or the Resources row's Start racing the
/// reconcile, each read the VM shut off and each ran `systemd-run`, and the
/// second failed on the unit the first had just made ("Unit … was already
/// loaded or has a fragment file"). An async lock, held across the
/// bring-up's awaits; the map's own lock only while an entry is looked up.
static BRINGING_UP: tracing_mutex::stdsync::Mutex<
    std::collections::BTreeMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>,
> = tracing_mutex::stdsync::Mutex::new(std::collections::BTreeMap::new());

/// `domain`'s entry in [`BRINGING_UP`].
fn bring_up_lock(domain: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    BRINGING_UP
        .lock()
        .unwrap()
        .entry(domain.to_string())
        .or_default()
        .clone()
}

/// Where a VM's use lock is, beside its disk: held by any window's
/// bring-up from the moment it withdraws the VM's disposable marker until
/// its unit has started, and by a disposal while it looks and removes
/// ([`VmSession::dispose`]) — so a VM another window is bringing into use
/// is never removed under it. A file lock, since the windows are
/// processes.
pub fn use_lock_path(domain: &str) -> PathBuf {
    disks_dir().join(format!("{domain}.lock"))
}

/// When each guest was last trimmed by [`VmSession::trim_guests`].
static TRIMMED: tracing_mutex::stdsync::Mutex<std::collections::BTreeMap<String, Instant>> =
    tracing_mutex::stdsync::Mutex::new(std::collections::BTreeMap::new());

/// How long a guest [`VmSession::trim_guests`] trimmed is left before it is
/// trimmed again for a host still short.
pub const TRIM_AGAIN_AFTER: Duration = Duration::from_secs(300);

/// How long one guest's trim is waited for.
const TRIM_TIMEOUT: Duration = Duration::from_secs(120);

/// The oldest reading [`VmSession::guard_disk`] makes a rate of: an older
/// one averages a burst away.
const RATE_FRESH_FOR: Duration = Duration::from_secs(30);

/// The lowest of `sizing::DISK_WARN_GIB` said to the user since the host
/// last had room (`VmSession::guard_disk`, `sizing::disk_warning_due`).
static DISK_TOLD: tracing_mutex::stdsync::Mutex<Option<u64>> =
    tracing_mutex::stdsync::Mutex::new(None);

const GIB: u64 = 1024 * 1024 * 1024;

/// Why `domain` is paused, as its row says it: what the disk guard said
/// when this process froze it, or what it freezes a VM for, when another
/// window did.
pub fn paused_reason(domain: &str) -> String {
    PAUSED_WHY
        .lock()
        .unwrap()
        .get(domain)
        .cloned()
        .unwrap_or_else(|| {
            format!(
                "frozen while this host's disk was under the {} GiB kept for the desktop; it goes \
             on by itself once {} GiB are free",
                taste_core::environment::MIN_FREE_DISK_BYTES / GIB,
                (taste_core::environment::MIN_FREE_DISK_BYTES / GIB) + crate::sizing::DISK_LOW_GIB,
            )
        })
}

/// `systemctl show`'s blocks for the VM units, as `(name, state, bytes
/// written)`, for the disk guard.
fn parse_unit_writes(text: &str) -> Vec<(String, VmState, u64, Option<String>)> {
    let mut units = Vec::new();
    for block in text.split("\n\n") {
        let mut name = None;
        let (mut active, mut freezer, mut written) = ("", "", 0);
        let mut group = None;
        for line in block.lines() {
            if let Some(id) = line.strip_prefix("Id=") {
                name = id
                    .strip_prefix("taste-vm-")
                    .and_then(|rest| rest.strip_suffix(".service"))
                    .map(str::to_string);
            } else if let Some(state) = line.strip_prefix("ActiveState=") {
                active = state;
            } else if let Some(state) = line.strip_prefix("FreezerState=") {
                freezer = state;
            } else if let Some(path) = line.strip_prefix("ControlGroup=") {
                group = Some(path.to_string()).filter(|path| path.starts_with('/'));
            } else if let Some(bytes) = line.strip_prefix("IOWriteBytes=") {
                written = bytes
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|b| *b != u64::MAX)
                    .unwrap_or(0);
            }
        }
        if let Some(name) = name {
            units.push((
                name,
                VmState::of_unit_freezer(active, freezer),
                written,
                group,
            ));
        }
    }
    units
}

/// Why the host was short of room when `domain` was last checked, while it
/// still is: what a build that ran out of space quotes, since "no space
/// left on device" alone sends the reader to the project's Dockerfile.
pub fn disk_short_reason(domain: &str) -> Option<String> {
    SHORT_TOLD.lock().unwrap().get(domain).cloned()
}

/// Bytes a file actually occupies — the sparse answer, which for a qcow2
/// overlay is the only honest one.
fn allocated_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.blocks() * 512)
}

/// A loopback port nothing holds right now, chosen by the kernel and
/// released at once: a cloud host's tunnel end (`crate::cloud`). The gap
/// is small, and a collision fails loudly at the tunnel's start.
pub(crate) fn free_loopback_port() -> Result<u16> {
    let listener =
        std::net::TcpListener::bind(("127.0.0.1", 0)).context("finding a free loopback port")?;
    Ok(listener.local_addr()?.port())
}

/// The part of [`guest_tuning_script`] that grows the guest's root
/// filesystem to fill its disk, run as root: the root's partition grown to
/// the end of the disk, then the filesystem into it. A VM's disk is made at
/// the host's size over a base that is ten gibibytes ([`MachineRecord::disk`]),
/// so its first bring-up grows it once, and every later one finds nothing to
/// do — `growpart` exits 1 for that, which is not a failure. Fedora CoreOS's
/// root is XFS, grown live, through a mount of it that is writable:
/// `/sysroot` is mounted read-only there, and growing through it failed
/// ("Read-only file system") on the first VM this ran on, its partition
/// grown and its filesystem not; `/var` is the same filesystem, writable
/// (2026-10-12). Says `grown` when it grew anything.
pub const GUEST_GROW_SCRIPT: &str = r#"src=$(findmnt -n -o SOURCE /sysroot)
name=$(basename "$src")
disk=$(lsblk -no PKNAME "$src")
part=$(cat "/sys/class/block/$name/partition")
before=$(df -B1 --output=size /var | tail -1)
if growpart "/dev/$disk" "$part" >/dev/null 2>&1 || [ $? -eq 1 ]; then
  xfs_growfs "$(findmnt -rn -S "$src" -O rw -o TARGET | head -1)" >/dev/null
fi
[ "$(df -B1 --output=size /var | tail -1)" = "$before" ] || echo grown
"#;

/// Where a guest is marked as tuned by this IDE's script, by its digest
/// ([`VmSession::tune_guest`]): under `/run`, so a boot clears it, and
/// what a boot loses (the sysctls, the masks' `--now`) is applied again.
const GUEST_TUNED_MARK: &str = "/run/taste-tuned";

/// The script [`VmSession::tune_guest`] runs as root in the guest: the
/// root filesystem grown to fill its disk ([`GUEST_GROW_SCRIPT`]), then
/// every file a new VM's credentials write — the stop timeouts, the idle
/// power-off, the cache reclaim, and the tidy, scripts and units — written
/// where it differs, then systemd reloaded, the timers enabled, and the
/// units a throwaway VM has no use for masked. Each file travels in a
/// quoted heredoc, so its quotes and dollars reach the guest as written.
fn guest_tuning_script() -> String {
    let mut script = String::from(GUEST_GROW_SCRIPT);
    script.push_str(
        "set -e\nchanged=0\nput() { if ! cmp -s \"$1\" \"$2\"; then mkdir -p \"$(dirname \"$2\")\"; \
         cp \"$1\" \"$2\"; chmod \"$3\" \"$2\"; changed=1; fi; rm -f \"$1\"; }\n",
    );
    let mut files: Vec<(String, &str, &str)> = GUEST_STOP_DROPINS
        .into_iter()
        .chain([GUEST_INOTIFY_SYSCTL, GUEST_SSHD_CONF])
        .map(|(path, contents)| (path.to_string(), contents, "644"))
        .collect();
    for (path, contents) in [
        (GUEST_IDLE_OFF_SCRIPT_PATH, GUEST_IDLE_OFF_SCRIPT.as_str()),
        (GUEST_RECLAIM_SCRIPT_PATH, GUEST_RECLAIM_SCRIPT),
        (GUEST_PRUNE_SCRIPT_PATH, GUEST_PRUNE_SCRIPT),
    ] {
        files.push((path.to_string(), contents, "755"));
    }
    for (name, contents) in GUEST_UNITS {
        files.push((format!("/etc/systemd/system/{name}"), contents, "644"));
    }
    for (index, (path, contents, mode)) in files.iter().enumerate() {
        script.push_str(&format!(
            "cat > /tmp/taste-tune-{index} <<'TASTE_EOF'\n{contents}TASTE_EOF\nput /tmp/taste-tune-{index} {path} {mode}\n"
        ));
    }
    // The podman service's score and its keyrings, apart from the rest
    // because applying them means restarting the service, and only when
    // one is new: this runs once podman answers and before the IDE
    // attaches anything, so nothing of the IDE's rides the service it
    // restarts.
    // The init the drop-in names, before the drop-in: the guest's own
    // catatonit, copied when it differs and relabelled when its label is
    // not the containers' ([`GUEST_PODMAN_INIT`]).
    script.push_str(&format!(
        "init={init}\n\
         if ! cmp -s /usr/libexec/podman/catatonit \"$init\"; then \
         mkdir -p \"$(dirname \"$init\")\" && cp /usr/libexec/podman/catatonit \"$init.new\" \
         && chmod 755 \"$init.new\" && mv -f \"$init.new\" \"$init\" \
         || echo \"taste-tune: the init for containers was not copied to $init\" >&2; fi\n\
         if [ -e \"$init\" ] && ! ls -Z \"$init\" | grep -q ':container_file_t:'; then \
         chcon -t container_file_t \"$init\" \
         || echo \"taste-tune: the init for containers at $init was not relabelled\" >&2; fi\n",
        init = GUEST_PODMAN_INIT,
    ));
    script.push_str("podman_new=0\n");
    for (name, (path, contents)) in [
        ("oom", GUEST_PODMAN_OOM),
        ("keyring", GUEST_PODMAN_KEYRING),
        ("init", GUEST_PODMAN_INIT_CONF),
    ] {
        script.push_str(&format!(
            "cat > /tmp/taste-tune-{name} <<'TASTE_EOF'\n{contents}TASTE_EOF\n\
             cmp -s /tmp/taste-tune-{name} {path} || podman_new=1\n\
             put /tmp/taste-tune-{name} {path} 644\n"
        ));
    }
    script.push_str(&format!(
        "if [ \"$podman_new\" = 1 ]; then systemctl --user -M {GUEST_USER}@ daemon-reload \
         >/dev/null 2>&1 && systemctl --user -M {GUEST_USER}@ try-restart podman.service \
         >/dev/null 2>&1 || true; fi\n",
    ));
    // systemd's vsock ssh let through SELinux (`GUEST_VSOCK_SSH_POLICY`),
    // installed once and its socket started again, since it failed to
    // listen at boot without the module.
    script.push_str(&format!(
        "if ! semodule -l | grep -qx {name}; then cat > /tmp/{name}.cil <<'TASTE_EOF'\n{cil}TASTE_EOF\n\
         semodule -i /tmp/{name}.cil && changed=1; rm -f /tmp/{name}.cil; \
         systemctl try-restart sshd-vsock.socket >/dev/null 2>&1 || \
         systemctl start sshd-vsock.socket >/dev/null 2>&1 || true; fi\n",
        name = GUEST_VSOCK_SSH_POLICY.0,
        cil = GUEST_VSOCK_SSH_POLICY.1,
    ));
    // The egress ruleset, current: a VM made before a change to it — from
    // a golden base, whose disk holds the ruleset of the day it was made —
    // is held to today's from this bring-up on, loaded at once (the file
    // replaces its own table, [`egress_ruleset`]) and written for its next
    // boot only once it has loaded. A VM here always denies the private
    // networks, and this runs only here, never on a cloud host.
    script.push_str(&format!(
        "cat > /tmp/taste-tune-nft <<'TASTE_EOF'\n{rules}TASTE_EOF\n\
         if cmp -s /tmp/taste-tune-nft {path}; then rm -f /tmp/taste-tune-nft; \
         elif nft -f /tmp/taste-tune-nft; then put /tmp/taste-tune-nft {path} 644; \
         else rm -f /tmp/taste-tune-nft; fi\n",
        rules = egress_ruleset(false),
        path = GUEST_EGRESS_RULES_PATH,
    ));
    // The limits apply now, not at the next boot: a VM already running
    // is where an agent is hitting them. Idempotent, so every time.
    script.push_str(&format!(
        "sysctl -q -p {} >/dev/null 2>&1 || true\n",
        GUEST_INOTIFY_SYSCTL.0
    ));
    // The journal's cap ([`GUEST_JOURNALD_CONF`]), journald restarted when
    // it is new, since it reads its settings when it starts.
    script.push_str(&format!(
        "journald=0\ncat > /tmp/taste-tune-journald <<'TASTE_EOF'\n{contents}TASTE_EOF\n\
         cmp -s /tmp/taste-tune-journald {path} || journald=1\n\
         put /tmp/taste-tune-journald {path} 644\n\
         if [ \"$journald\" = 1 ]; then systemctl try-restart systemd-journald.service \
         >/dev/null 2>&1 || true; fi\n",
        path = GUEST_JOURNALD_CONF.0,
        contents = GUEST_JOURNALD_CONF.1,
    ));
    // GRUB boots straight through ([`GUEST_GRUB_USER_CFG`]), from the next
    // boot.
    script.push_str(&guest_grub_step(
        GUEST_GRUB_USER_CFG.0,
        GUEST_GRUB_USER_CFG.1,
        "/boot",
    ));
    // A reload keeps the sessions it has, this one included; a config
    // sshd would refuse is not reloaded into, so the old one stays.
    // Masked where it is not yet, and stopped with it.
    for unit in GUEST_MASKED_UNITS {
        script.push_str(&format!(
            "if [ \"$(systemctl is-enabled {unit} 2>/dev/null)\" != masked ]; then \
             systemctl mask --now {unit} >/dev/null 2>&1 && changed=1; fi\n"
        ));
    }
    script.push_str(&format!(
        "if [ \"$changed\" = 1 ]; then systemctl daemon-reload; \
         systemctl enable --now {} >/dev/null 2>&1 || true; \
         sshd -t && systemctl reload sshd.service >/dev/null 2>&1 || true; echo changed; fi\n",
        GUEST_TIMERS.join(" "),
    ));
    script
}

/// The tuning's GRUB step: `cfg` written to `path` on the `boot` mount,
/// only when the file is not already so. `/boot` is mounted read-only, so
/// it is opened for the write and closed again — closed whatever became
/// of the write — and nothing in the step can end the tuning around it,
/// which runs under `set -e`: a failure is said on stderr, prefixed
/// `taste-tune:` for [`VmSession::tune_guest`] to log, and `changed` is
/// set only when the file was written. A `mv` that failed once ended the
/// whole tuning there, every step after it undone, with `/boot` left
/// writable (the review of 2026-12-02).
fn guest_grub_step(path: &str, cfg: &str, boot: &str) -> String {
    format!(
        "if ! printf '%s' '{cfg}' | cmp -s - {path}; then \
         if mount -o remount,rw {boot}; then \
         if printf '%s' '{cfg}' > {path}.new && mv {path}.new {path}; then changed=1; \
         else rm -f {path}.new; echo 'taste-tune: {path} could not be written' >&2; fi; \
         mount -o remount,ro {boot} || echo 'taste-tune: {boot} was left writable' >&2; \
         else echo 'taste-tune: {boot} could not be made writable' >&2; fi; fi\n"
    )
}

/// Empty a VM's serial log, or make it: `0600`, since what a guest says
/// on its console is the guest's business and this machine's user's.
/// Truncated in place rather than replaced, so a unit still appending to
/// it goes on writing to the file the IDE reads.
pub fn empty_serial_log(path: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map(drop)
        .with_context(|| format!("emptying {}", path.display()))
}

/// How much of a serial log's end [`serial_tail`] reads: the lines a
/// failure quotes are the last few, and a guest decides how long the file
/// is.
const SERIAL_TAIL_BYTES: u64 = 64 * 1024;

/// The last `lines` of the serial console, or a note that there is none.
/// Read from the file's last [`SERIAL_TAIL_BYTES`] alone, with the line
/// that read cut into dropped.
fn serial_tail(path: &Path, lines: usize) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let read = || -> std::io::Result<String> {
        let mut file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        let from = len.saturating_sub(SERIAL_TAIL_BYTES);
        file.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        file.take(SERIAL_TAIL_BYTES).read_to_end(&mut bytes)?;
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if from > 0 {
            let cut = text.find('\n').map_or(text.len(), |at| at + 1);
            text.drain(..cut);
        }
        Ok(text)
    };
    match read() {
        Ok(text) => {
            let all: Vec<&str> = text.lines().collect();
            let start = all.len().saturating_sub(lines);
            format!(
                "serial console ({}):\n{}",
                path.display(),
                all[start..].join("\n")
            )
        }
        Err(_) => format!("no serial console at {}", path.display()),
    }
}

/// Written `0600` from the first byte: a credential may carry the guest's
/// private host key.
pub(crate) fn write_private(path: &Path, text: &str) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("writing {}", path.display()))?;
    file.write_all(text.as_bytes())?;
    Ok(())
}

/// `44.20260829.3.1` of a base image's path,
/// `…/fedora-coreos-44.20260829.3.1-qemu.x86_64.qcow2`, or of a golden
/// base's, `…/taste-base-44.20260829.3.1-x86_64-r1.qcow2`.
pub fn release_from_base_name(path: &str) -> Option<String> {
    let name = path.rsplit('/').next()?;
    if let Some(rest) = name.strip_prefix("taste-base-") {
        let (release, _) = rest.split_once('-')?;
        return Some(release.to_string());
    }
    let rest = name.strip_prefix("fedora-coreos-")?;
    let (release, _) = rest.split_once("-qemu.")?;
    Some(release.to_string())
}

/// `podman system connection add` for `vm`, named for it, replacing a
/// stale one of the same name: how a VM of either kind becomes a podman
/// connection — the forwarded socket for one here, ssh with the
/// workspace's identity for a cloud host.
pub(crate) async fn register_connection(vm: &Vm, sandboxed: bool) -> Result<()> {
    let keys = Keys::for_workspace(&vm.workspace_root);
    // A VM made with a key this IDE does not hold answers every podman
    // call with a refused publickey, and the wait for podman then lasts its
    // whole timeout saying nothing (2026-10-06: the Flatpak, on its own
    // state, starting a VM a build had made). Said at once instead.
    if !keys.identity().exists() {
        bail!(
            "{} was made with an ssh key this IDE does not have ({} is missing): \
             another copy of Taste with its own state made it, or this workspace's \
             state was removed since",
            vm.domain,
            keys.identity().display()
        );
    }
    let podman = PodmanTarget::local(sandboxed);
    // A socket here is the user's own, and needs no key; ssh to a cloud
    // host does.
    let identity = match vm.ssh {
        SshAddr::Vsock(_) => None,
        SshAddr::Loopback(_) => Some(keys.identity()),
    };

    // One already as it would be made is left alone. Replaced, it was gone
    // between the remove and the add, and a build started in that moment
    // was refused (`connection … not found`) and the project's config
    // passed over for the baseline, on a VM that had been up for a minute
    // (2026-10-22: a second wait on a running VM re-registering it).
    let (program, args) = podman.argv(["system", "connection", "list", "--format", "json"]);
    if let Ok(listed) = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
    {
        if connection_matches(
            &listed.stdout,
            &vm.domain,
            &vm.podman_uri(),
            identity.as_deref(),
        ) {
            return Ok(());
        }
    }

    let (program, args) = podman.argv(["system", "connection", "remove", &vm.domain]);
    let _ = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await;
    let mut add = vec!["system".to_string(), "connection".into(), "add".into()];
    if let Some(identity) = &identity {
        add.push("--identity".into());
        add.push(identity.display().to_string());
    }
    add.push(vm.domain.clone());
    add.push(vm.podman_uri());
    let (program, args) = podman.argv(add);
    let output = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .context("running podman system connection add")?;
    if !output.status.success() {
        bail!(
            "registering the podman connection {}: {}",
            vm.domain,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Whether `podman system connection list --format json` has `name` at
/// `uri` with `identity`, or with none — the connection
/// [`register_connection`] would make.
fn connection_matches(listed: &[u8], name: &str, uri: &str, identity: Option<&Path>) -> bool {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Connection {
        name: String,
        #[serde(rename = "URI")]
        uri: String,
        #[serde(default)]
        identity: String,
    }
    serde_json::from_slice::<Vec<Connection>>(listed).is_ok_and(|connections| {
        connections.iter().any(|c| {
            c.name == name
                && c.uri == uri
                && match identity {
                    Some(identity) => Path::new(&c.identity) == identity,
                    None => c.identity.is_empty(),
                }
        })
    })
}

#[cfg(test)]
mod tests {
    /// A connection already as it would be made is recognised; one at
    /// another port, or with another key, is not — and a VM's forwarded
    /// socket is one with no key at all.
    #[test]
    fn a_connection_already_right_is_recognised() {
        let listed = br#"[{"Name":"taste-a-b","URI":"ssh://core@127.0.0.1:4000/run/user/1000/podman/podman.sock","Identity":"/k/id","Default":false,"ReadWrite":true},{"Name":"taste-a-v","URI":"unix:///run/user/1000/taste-ide/vm-taste-a-v/podman.sock","Identity":"","Default":false,"ReadWrite":true}]"#;
        let uri = "ssh://core@127.0.0.1:4000/run/user/1000/podman/podman.sock";
        let key = Some(std::path::Path::new("/k/id"));
        assert!(super::connection_matches(listed, "taste-a-b", uri, key));
        assert!(!super::connection_matches(
            listed,
            "taste-a-b",
            "ssh://core@127.0.0.1:4001/run/user/1000/podman/podman.sock",
            key
        ));
        assert!(!super::connection_matches(
            listed,
            "taste-a-b",
            uri,
            Some(std::path::Path::new("/k/other"))
        ));
        assert!(!super::connection_matches(listed, "taste-a-b", uri, None));
        assert!(!super::connection_matches(listed, "taste-a-c", uri, key));
        let socket = "unix:///run/user/1000/taste-ide/vm-taste-a-v/podman.sock";
        assert!(super::connection_matches(listed, "taste-a-v", socket, None));
        assert!(!super::connection_matches(listed, "taste-a-v", socket, key));
        assert!(!super::connection_matches(
            b"not json",
            "taste-a-b",
            uri,
            key
        ));
    }

    #[test]
    fn a_failed_command_says_what_and_why_on_one_line() {
        let args: Vec<String> = [
            "--user",
            "--unit=taste-vm-x.service",
            "--",
            "systemd-vmspawn",
        ]
        .map(String::from)
        .into();
        assert_eq!(super::subcommand(&args), "systemd-vmspawn");
        let args: Vec<String> = ["--user", "show", "--property=Id"].map(String::from).into();
        assert_eq!(super::subcommand(&args), "show");
        assert_eq!(
            super::one_line("Failed to look up machine 'x': io.systemd.Machine.NoSuchMachine\n\n"),
            "Failed to look up machine 'x': io.systemd.Machine.NoSuchMachine"
        );
        assert_eq!(super::one_line("error: a\nerror: b\n"), "a: b");
    }

    #[test]
    fn a_base_image_path_names_its_release() {
        assert_eq!(
            super::release_from_base_name(
                "/home/u/.local/share/taste-ide/guests/fedora-coreos-44.20260829.3.1-qemu.x86_64.qcow2"
            )
            .as_deref(),
            Some("44.20260829.3.1")
        );
        assert_eq!(super::release_from_base_name("/tmp/other.qcow2"), None);
    }

    /// A guest's credentials by name, `tmpfiles.extra` among them.
    fn credentials(
        spec: &super::GuestSpec,
        base: super::GuestBase,
    ) -> std::collections::BTreeMap<String, super::Credential> {
        super::guest_credentials(spec, base)
            .unwrap()
            .into_iter()
            .map(|c| (c.name.clone(), c))
            .collect()
    }

    /// One line of `tmpfiles.extra`, its argument decoded where it is
    /// base64 (`~`).
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Line {
        kind: String,
        mode: String,
        user: String,
        group: String,
        argument: String,
    }

    /// `tmpfiles.extra` as `path → line`. A path said twice would be a
    /// guest told two things, so it fails here.
    fn tmpfiles(
        credentials: &std::collections::BTreeMap<String, super::Credential>,
    ) -> std::collections::BTreeMap<String, Line> {
        use base64::Engine as _;
        let text = &credentials["tmpfiles.extra"].value;
        assert!(text.ends_with('\n'));
        let mut lines = std::collections::BTreeMap::new();
        for line in text.lines() {
            let fields: Vec<&str> = line.splitn(7, ' ').collect();
            assert!(fields.len() >= 6, "{line}");
            let argument = fields.get(6).copied().unwrap_or("");
            let argument = if fields[0].contains('~') {
                String::from_utf8(
                    base64::engine::general_purpose::STANDARD
                        .decode(argument)
                        .unwrap(),
                )
                .unwrap()
            } else {
                argument.to_string()
            };
            let parsed = Line {
                kind: fields[0].into(),
                mode: fields[2].into(),
                user: fields[3].into(),
                group: fields[4].into(),
                argument,
            };
            assert!(
                lines.insert(fields[1].to_string(), parsed).is_none(),
                "{} is said twice",
                fields[1]
            );
        }
        lines
    }

    /// The whole guest, as Fedora CoreOS as it ships is told it.
    fn whole(spec: &super::GuestSpec) -> std::collections::BTreeMap<String, Line> {
        tmpfiles(&credentials(spec, super::GuestBase::AsShipped))
    }

    fn isolated() -> super::GuestSpec {
        super::GuestSpec {
            ssh_public_key: "ssh-ed25519 AAAA test".into(),
            hostname: "taste-x".into(),
            deny_private_networks: true,
            host_key: None,
            metadata_server: false,
        }
    }

    /// What an environment runs is the out-of-memory killer's first
    /// choice, and makes no kernel keyring, in a new VM and in an old one
    /// alike, and an old one's podman service is restarted to take them
    /// only when a drop-in is new.
    /// Every `--init` in the guest is a copy of its catatonit labelled for
    /// containers, which a nesting container's domain may execute: the
    /// drop-in names the copy, a new VM's files carry the drop-in, and the
    /// tuning makes the copy and labels it before the drop-in that may
    /// restart podman's service.
    #[test]
    fn the_guests_init_is_one_a_nesting_container_may_run() {
        let (path, contents) = super::GUEST_PODMAN_INIT_CONF;
        assert_eq!(
            contents,
            format!(
                "[containers]\ninit_path = \"{}\"\n",
                super::GUEST_PODMAN_INIT
            )
        );
        assert_eq!(whole(&isolated())[path].argument, contents);
        let tuning = super::guest_tuning_script();
        let copied = tuning
            .find(&format!("init={}\n", super::GUEST_PODMAN_INIT))
            .unwrap();
        let labelled = tuning.find("chcon -t container_file_t").unwrap();
        let named = tuning
            .find(&format!("|| podman_new=1\nput /tmp/taste-tune-init {path}"))
            .unwrap();
        assert!(copied < labelled && labelled < named, "{tuning}");
    }

    #[test]
    fn the_guests_podman_starts_what_it_runs_at_the_workload_score() {
        let tuning = super::guest_tuning_script();
        let restart = tuning.find("try-restart podman.service").unwrap();
        let (keyring, keyring_contents) = super::GUEST_PODMAN_KEYRING;
        assert_eq!(whole(&isolated())[keyring].argument, keyring_contents);
        let compared = tuning
            .find(&format!(
                "|| podman_new=1\nput /tmp/taste-tune-keyring {keyring}"
            ))
            .unwrap();
        assert!(compared < restart, "{tuning}");
        let (path, contents) = super::GUEST_PODMAN_OOM;
        assert_eq!(
            contents,
            format!(
                "[Service]\nOOMScoreAdjust={}\n",
                taste_core::oom::WORKLOAD_SCORE
            )
        );
        assert_eq!(
            whole(&isolated())[path].argument,
            contents,
            "{path} missing from the credentials"
        );
        let compared = tuning
            .find(&format!("|| podman_new=1\nput /tmp/taste-tune-oom {path}"))
            .unwrap();
        assert!(compared < restart, "{tuning}");
        assert!(tuning.contains("if [ \"$podman_new\" = 1 ]"), "{tuning}");
        // And the whole script is one a shell can read.
        let checked = std::process::Command::new("sh")
            .args(["-n", "-c", &tuning])
            .output()
            .unwrap();
        assert!(
            checked.status.success(),
            "{}",
            String::from_utf8_lossy(&checked.stderr)
        );
    }

    /// The stop timeouts, the dead man's switch, the cache reclaim, and the
    /// tidy: written to the disk, the timers enabled there and in force on
    /// the boot that writes them, and the same in the tuning an older VM
    /// is given.
    #[test]
    fn the_guest_is_told_to_stop_in_seconds() {
        let told = credentials(&isolated(), super::GuestBase::AsShipped);
        let files = tmpfiles(&told);
        for (path, contents) in super::GUEST_STOP_DROPINS {
            assert_eq!(files[path].argument, contents, "{path}");
            assert_eq!(files[path].mode, "0644", "{path}");
        }
        assert!(files["/etc/systemd/system.conf.d/10-taste-stop.conf"]
            .argument
            .contains("DefaultTimeoutStopSec=10s"));
        for path in [
            super::GUEST_IDLE_OFF_SCRIPT_PATH,
            super::GUEST_RECLAIM_SCRIPT_PATH,
            super::GUEST_PRUNE_SCRIPT_PATH,
        ] {
            assert_eq!(files[path].mode, "0755", "{path}");
        }
        assert_eq!(
            files[super::GUEST_IDLE_OFF_SCRIPT_PATH].argument,
            *super::GUEST_IDLE_OFF_SCRIPT
        );
        let wanted = &told["systemd.unit-dropin.multi-user.target~taste"].value;
        for (name, contents) in super::GUEST_UNITS {
            assert_eq!(
                files[&format!("/etc/systemd/system/{name}")].argument,
                contents
            );
            assert_eq!(told[&format!("systemd.extra-unit.{name}")].value, contents);
        }
        for timer in super::GUEST_TIMERS {
            let link = &files[&format!("/etc/systemd/system/timers.target.wants/{timer}")];
            assert_eq!(link.kind, "L+");
            assert_eq!(link.argument, format!("/etc/systemd/system/{timer}"));
            assert!(wanted.contains(timer), "{timer} is not in force: {wanted}");
            assert!(
                files[super::GUEST_PRESET_PATH]
                    .argument
                    .lines()
                    .any(|line| line == format!("enable {timer}")),
                "{timer} is not kept enabled through a first boot's presets"
            );
        }
        let tuning = super::guest_tuning_script();
        assert!(tuning.contains("taste-idle-off.timer"));
        // The IDE's use is a session on port 22 on a cloud host, and a
        // client of podman's socket here, where podman's connections all
        // ride one ssh that lives as long as the VM.
        assert!(tuning.contains("sport = :22"));
        assert!(super::GUEST_IDLE_OFF_SCRIPT.contains(&format!(
            "ss -Hx state connected src {}",
            super::GUEST_PODMAN_SOCKET
        )));
        assert!(tuning.contains("enable --now taste-idle-off.timer"));
        for timer in ["taste-reclaim.timer", "taste-tidy.timer"] {
            assert!(tuning.contains(timer), "{timer} missing from the tuning");
        }
        assert!(tuning.contains("/sys/fs/cgroup/memory.reclaim"));
        assert!(tuning.contains("/proc/sys/vm/compact_memory"));
        assert!(tuning.contains("--apply --dangling"));
    }

    use super::*;

    /// A VM unit's counters as `systemctl show` prints them, the guest's
    /// memory as the cgroup accounts it, and the guest's network; a counter
    /// systemd does not keep, or one that is not a number, counts as
    /// nothing.
    #[test]
    fn a_vms_counters_are_read_off_its_unit_and_its_guest() {
        let shown = "CPUUsageNSec=149020000000\nIOReadBytes=1024\n\
                     ControlGroup=/user.slice/x.service\nOther=garbage\n";
        assert_eq!(
            parse_unit_stats(shown),
            VmStats {
                cpu_time_ns: 149_020_000_000,
                ..VmStats::default()
            }
        );
        assert_eq!(
            parse_unit_stats("CPUUsageNSec=18446744073709551615\n").cpu_time_ns,
            0
        );
        assert!(parse_unit_stats("IOWriteBytes=5\nFreezerState=frozen\n").frozen);
        assert!(!parse_unit_stats("FreezerState=running\n").frozen);
        let stat = "anon 2400952320\nfile 8001536000\nkernel 4096\n";
        assert_eq!(anon_kib(stat), Some(2_344_680));
        assert_eq!(anon_kib("file 1\n"), None);
        let dev = "Inter-|   Receive |  Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes\n\
                   lo: 999 1 0 0 0 0 0 0 999 1 0 0 0 0 0 0\n\
                   enp2s0: 500 23 0 0 0 0 0 0 700 43 0 0 0 0 0 0\n\
                   podman0: 10 1 0 0 0 0 0 0 20 1 0 0 0 0 0 0\n";
        assert_eq!(parse_net_dev(dev), (510, 720));
        // A guest's counters are its own to make up, and summing them
        // past `u64` is no panic.
        let huge = format!(
            "eth0: {max} 1 0 0 0 0 0 0 {max} 1 0 0 0 0 0 0\n\
             eth1: {max} 1 0 0 0 0 0 0 1 1 0 0 0 0 0 0\n\
             eth2: 99999999999999999999999 1 0 0 0 0 0 0 -5 1 0 0 0 0 0 0\n",
            max = u64::MAX
        );
        assert_eq!(parse_net_dev(&huge), (u64::MAX, u64::MAX));
    }

    /// A serial log's tail is read from its end alone, whatever a guest
    /// has made of its length, and empties in place for the next start.
    #[test]
    fn a_serial_logs_tail_is_read_from_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vm.serial.log");
        let mut text = "x".repeat(3 * SERIAL_TAIL_BYTES as usize);
        for n in 0..30 {
            text.push_str(&format!("\nline {n}"));
        }
        text.push('\n');
        std::fs::write(&path, &text).unwrap();
        let tail = serial_tail(&path, 3);
        assert!(tail.ends_with("\nline 27\nline 28\nline 29"), "{tail}");
        assert!(!tail.contains("xxx"), "{}", &tail[..200.min(tail.len())]);
        // A file shorter than what is read is read whole.
        std::fs::write(&path, "one\ntwo\n").unwrap();
        assert!(serial_tail(&path, 20).ends_with(":\none\ntwo"));
        empty_serial_log(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        use std::os::unix::fs::PermissionsExt;
        let fresh = dir.path().join("new.serial.log");
        empty_serial_log(&fresh).unwrap();
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(serial_tail(&dir.path().join("none"), 3).starts_with("no serial console"));
    }

    fn record() -> MachineRecord {
        MachineRecord {
            name: "taste-799fd7acd369bf5c-k7m2qx".into(),
            workspace_root: "/home/dev/Projects/ws".into(),
            vcpus: 8,
            memory_mib: 10240,
            vsock_cid: 2_271_560_481,
            release: "45.20261118.3.1".into(),
            disk: "/home/dev/.local/share/taste-ide/guests/machines/ws.qcow2".into(),
            credentials_dir: "/home/dev/.local/state/taste-ide/workspaces/ws/guest/ws.credentials"
                .into(),
            credentials: vec![
                "system.hostname".into(),
                "tmpfiles.extra".into(),
                GUEST_HOST_KEY_CREDENTIAL.into(),
            ],
            serial_log: "/home/dev/.local/state/taste-ide/workspaces/ws/guest/ws.serial.log".into(),
        }
    }

    fn argv() -> Vec<String> {
        vmspawn_argv(&record(), Path::new("/d/ws.machine.json")).unwrap()
    }

    fn guest() -> GuestSpec {
        GuestSpec {
            ssh_public_key: "ssh-ed25519 AAAAC3Nz taste@host".into(),
            hostname: "taste-sb".into(),
            deny_private_networks: false,
            host_key: None,
            metadata_server: false,
        }
    }

    /// The VM is a user service of its own running vmspawn rootless, on the
    /// record's disk, with the record's size, its pinned CID, and each
    /// credential loaded from its file — and the console on the serial port
    /// where Fedora CoreOS writes, to the log.
    #[test]
    fn a_vm_runs_as_a_user_service_of_vmspawn() {
        let argv = argv();
        let at = argv.iter().position(|a| a == "--").unwrap();
        let (unit, vmspawn) = (&argv[..at], &argv[at + 1..]);
        for want in [
            "--user",
            "--unit=taste-vm-taste-799fd7acd369bf5c-k7m2qx.service",
            "--collect",
            "--expand-environment=no",
            "StandardOutput=append:/home/dev/.local/state/taste-ide/workspaces/ws/guest/ws.serial.log",
            // vmspawn's copies of the credentials, the private host key
            // among them, in memory and gone with the unit.
            "TemporaryFileSystem=/var/tmp:mode=0700",
            "IOAccounting=yes",
            // Yielding to the desktop under contention, never capped.
            "CPUWeight=20",
            "IOWeight=20",
            "Environment=\"TASTE_VM_RECORD=/d/ws.machine.json\"",
        ] {
            assert!(unit.iter().any(|a| a == want), "{want} missing from {unit:?}");
        }
        assert_eq!(vmspawn[0], "systemd-vmspawn");
        for want in [
            "--user",
            "--keep-unit",
            "--machine=taste-799fd7acd369bf5c-k7m2qx",
            "--image=/home/dev/.local/share/taste-ide/guests/machines/ws.qcow2",
            "--image-format=qcow2",
            "--ram=10240M",
            "--cpus=8",
            "--tpm=no",
            "--pass-ssh-key=no",
            "--network-user-mode",
            "--console=read-only",
            "--console-transport=serial",
            "--efi-nvram-state=off",
            "--vsock-cid=2271560481",
            "--load-credential=tmpfiles.ssh-host-key:/home/dev/.local/state/taste-ide/workspaces/ws/guest/ws.credentials/tmpfiles.ssh-host-key",
        ] {
            assert!(vmspawn.iter().any(|a| a == want), "{want} missing from {vmspawn:?}");
        }
        assert_eq!(
            vmspawn
                .iter()
                .filter(|a| a.starts_with("--load-credential="))
                .count(),
            3
        );
        // No value of a credential is on the command line: each is a file.
        assert!(
            !argv.iter().any(|a| a.starts_with("--set-credential")),
            "{argv:?}"
        );
    }

    /// A stop of the VM's unit, whoever asks for it, is a power-off of its
    /// guest, waited for, and never `SIGTERM` to qemu: its `ExecStop=`
    /// asks machined and waits for vmspawn when the power-off was taken,
    /// and succeeds at once when there was none to take — a guest gone by
    /// itself — without failing the unit. Run here as systemd runs it,
    /// `$$` made `$` and `MAINPID` in the environment, with machinectl and
    /// waitpid stood in for.
    #[test]
    fn a_unit_stop_is_the_guests_power_off() {
        let argv = argv();
        let at = argv.iter().position(|a| a == "--").unwrap();
        let unit = &argv[..at];
        for want in ["KillMode=mixed", "TimeoutStopSec=50s"] {
            assert!(
                unit.iter().any(|a| a == want),
                "{want} missing from {unit:?}"
            );
        }
        assert!(VM_UNIT_STOP_WAIT < VM_UNIT_STOP_TIMEOUT);
        assert!(
            VM_UNIT_STOP_TIMEOUT < Duration::from_secs(60),
            "inside the user manager's minute at a logout"
        );
        let stop = unit
            .iter()
            .find_map(|a| a.strip_prefix("ExecStop="))
            .expect("an ExecStop");
        let (script, rest) = stop
            .strip_prefix("sh -c '")
            .and_then(|s| s.split_once("' "))
            .expect("sh -c '…' and its arguments");
        assert_eq!(rest, "taste-vm-stop taste-799fd7acd369bf5c-k7m2qx");
        // systemd expands nothing in it: every `$` is the shell's.
        assert!(!script.replace("$$", "").contains('$'), "{script}");
        let script = script.replace("$$", "$");

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let run = |machinectl_ok: bool| {
            let _ = std::fs::remove_file(&log);
            let stubs = format!(
                "machinectl() {{ echo \"machinectl $*\" >> '{log}'; return {code}; }}\n\
                 waitpid() {{ echo \"waitpid $*\" >> '{log}'; }}\n",
                log = log.display(),
                code = if machinectl_ok { 0 } else { 1 },
            );
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("{stubs}{script}"))
                .args(["taste-vm-stop", "taste-799fd7acd369bf5c-k7m2qx"])
                .env("MAINPID", "4242")
                .output()
                .unwrap();
            (
                output.status.success(),
                std::fs::read_to_string(&log).unwrap_or_default(),
            )
        };
        let (ok, said) = run(true);
        assert!(ok);
        assert_eq!(
            said,
            "machinectl --user poweroff taste-799fd7acd369bf5c-k7m2qx\n\
             waitpid --exited --timeout=40 4242\n"
        );
        let (ok, said) = run(false);
        assert!(ok, "a guest already gone does not fail the unit");
        assert_eq!(
            said,
            "machinectl --user poweroff taste-799fd7acd369bf5c-k7m2qx\n"
        );
    }

    /// Two bring-ups of one VM: the second's `systemd-run` meets the unit
    /// the first made, which is what was wanted, not a failure.
    #[test]
    fn a_unit_made_meanwhile_is_told_apart() {
        let made = anyhow::anyhow!(
            "systemd-run --user: Failed to start transient service unit: Unit \
             taste-vm-taste-a-x.service was already loaded or has a fragment file."
        );
        assert!(already_loaded(&made));
        assert!(already_loaded(&made.context("starting taste-a-x")));
        assert!(!already_loaded(&anyhow::anyhow!(
            "systemd-run --user: Failed to start transient service unit: Access denied"
        )));
        assert_eq!(
            last_line("Warning: x\n\nHost key verification failed.\r\n\n").as_deref(),
            Some("Host key verification failed.")
        );
        assert_eq!(last_line("\n \n"), None);
    }

    /// One bring-up of a VM at a time, and a disposal never goes ahead
    /// while one is under way: it gives the VM up rather than wait, and
    /// before it has asked anything of the host.
    #[tokio::test]
    async fn a_vm_being_brought_up_is_never_disposed_of() {
        let lock = bring_up_lock("taste-held-k7m2qx");
        assert!(std::sync::Arc::ptr_eq(
            &lock,
            &bring_up_lock("taste-held-k7m2qx")
        ));
        assert!(!std::sync::Arc::ptr_eq(
            &lock,
            &bring_up_lock("taste-other-k7m2qx")
        ));
        let _bringing_up = lock.lock().await;
        let vm = Vm {
            domain: "taste-held-k7m2qx".into(),
            ssh: SshAddr::Vsock(4711),
            workspace_root: "/nonexistent/ws".into(),
            state: VmState::ShutOff,
            cloud: None,
        };
        assert!(!VmSession::new().dispose(&vm).await.unwrap());
    }

    /// The last window's shutdown, as its units say: waiting is cancelled,
    /// gone out is waited for, and one that fired and finished — or a
    /// timer left `elapsed` by a release before timers went when they
    /// fired — is nothing to wait for.
    #[test]
    fn a_deferred_shutdown_is_read_as_waiting_gone_out_or_nothing() {
        let (timer, service) = ("taste-shutdown-k.timer", "taste-shutdown-k.service");
        let shown = |timer_state: &str, service_state: &str| {
            format!(
                "Id={timer}\n{timer_state}\n\nId={service}\n{service_state}\n",
                timer = timer,
                service = service
            )
        };
        let of = |text: String| deferred_shutdown_of(&text, timer, service);
        assert_eq!(
            of(shown(
                "ActiveState=active\nSubState=waiting",
                "ActiveState=inactive\nSubState=dead"
            )),
            DeferredShutdown::Cancelled
        );
        assert_eq!(
            of(shown(
                "ActiveState=inactive\nSubState=dead",
                "ActiveState=active\nSubState=running"
            )),
            DeferredShutdown::Fired
        );
        assert_eq!(
            of(shown(
                "ActiveState=active\nSubState=elapsed",
                "ActiveState=active\nSubState=running"
            )),
            DeferredShutdown::Fired
        );
        assert_eq!(
            of(shown(
                "ActiveState=active\nSubState=elapsed",
                "ActiveState=inactive\nSubState=dead"
            )),
            DeferredShutdown::Nothing
        );
        assert_eq!(
            of(shown(
                "ActiveState=inactive\nSubState=dead",
                "ActiveState=inactive\nSubState=dead"
            )),
            DeferredShutdown::Nothing
        );
        assert_eq!(of(String::new()), DeferredShutdown::Nothing);
    }

    /// A disk's bytes are counted once, on the device at the top of its
    /// stack: on this host the LUKS mapping (252:0) over the NVMe disk
    /// (259:0, its partition the mapping's holder) — swap's zram counted
    /// as itself. A part that could not be read is none, not zero.
    #[test]
    fn a_vms_disk_is_counted_once_on_a_stacked_device() {
        let reading = "@@memory\nanon 2400952320\nfile 8001536000\n\
                       @@io\n\
                       251:0 rbytes=0 wbytes=60776448 rios=0 wios=2574 dbytes=0 dios=0\n\
                       259:0 rbytes=199585792 wbytes=4937154560 rios=3788 wios=381033 dbytes=0 dios=0\n\
                       252:0 rbytes=199585792 wbytes=4937154560 rios=3788 wios=381033 dbytes=0 dios=0\n\
                       @@held\n259:0\n";
        assert_eq!(
            parse_cgroup_reading(reading),
            (
                Some(2_344_680),
                Some((199_585_792, 60_776_448 + 4_937_154_560))
            )
        );
        // No I/O yet is a reading of nothing, not an absence of one.
        assert_eq!(
            parse_cgroup_reading("@@memory\nanon 1024\n@@io\n@@held\n"),
            (Some(1), Some((0, 0)))
        );
        assert_eq!(
            parse_cgroup_reading("@@memory\n@@failed\n@@io\n@@failed\n@@held\n"),
            (None, None)
        );
        assert_eq!(parse_cgroup_reading(""), (None, None));
        // Its holders are asked of the device and of its partitions.
        assert!(CGROUP_READING_SCRIPT.contains("/sys/dev/block/$d/holders"));
        assert!(CGROUP_READING_SCRIPT.contains("/sys/dev/block/$d/\"*/holders"));
    }

    /// The script that reads a cgroup, run against a directory made to
    /// look like one: each part in its section, and a part missing said so.
    #[test]
    fn a_cgroup_reading_says_which_parts_it_could_not_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("memory.stat"), "anon 4096\n").unwrap();
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(CGROUP_READING_SCRIPT)
            .args(["sh", &dir.path().display().to_string()])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            parse_cgroup_reading(&String::from_utf8_lossy(&output.stdout)),
            (Some(4), None)
        );
    }

    /// Only a record in this install's own directories is one whose
    /// absence ends its VM: another install's, or one stepped out of ours
    /// with `..`, is not this install's to judge.
    #[test]
    fn the_sweep_judges_only_its_own_records() {
        let ours = [PathBuf::from("/d/machines"), PathBuf::from("/d/builder")];
        let is = |path: &str| record_is_ours(Path::new(path), &ours);
        assert!(is("/d/machines/taste-a-x.machine.json"));
        assert!(is("/d/builder/taste-golden-y.machine.json"));
        assert!(!is("/other/install/machines/taste-a-x.machine.json"));
        assert!(!is("/d/machines/../machines/taste-a-x.machine.json"));
        assert!(!is("/d/machines/sub/taste-a-x.machine.json"));
        assert!(!is("/d/machines/taste-a-x.qcow2"));
        assert!(!is("machines/taste-a-x.machine.json"));
    }

    /// A record that cannot be read is reported, not dropped in silence;
    /// the rest are read.
    #[test]
    fn an_unreadable_record_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        record()
            .write(&dir.path().join("taste-a-x.machine.json"))
            .unwrap();
        std::fs::write(dir.path().join("taste-b-y.machine.json"), "").unwrap();
        std::fs::write(dir.path().join("taste-c-z.qcow2"), "").unwrap();
        let (records, unreadable) = read_records(dir.path(), "taste-");
        assert_eq!(records.len(), 1);
        assert_eq!(unreadable.len(), 1);
        assert!(unreadable[0].0.ends_with("taste-b-y.machine.json"));
        assert!(!unreadable[0].1.is_empty());
    }

    /// Nothing is forwarded into the guest: no port, no host network. The
    /// one door is ssh over vsock, which no argument here opens.
    #[test]
    fn nothing_is_forwarded_into_the_guest() {
        let argv = argv();
        for argument in &argv {
            assert!(
                !argument.contains("hostfwd")
                    && !argument.contains("--port")
                    && !argument.contains("-p=tcp"),
                "{argument}"
            );
        }
        // And no claim about egress, which is the guest's to enforce
        // (`GuestSpec::deny_private_networks`): an argument that appeared
        // to deny anything would be decoration.
        for private in ["10.0.0.0/8", "192.168.0.0/16", "fe80::/10"] {
            assert!(!argv.join(" ").contains(private));
        }
    }

    /// The podman forward reaches the guest's rootless socket over vsock
    /// with the workspace's key, onto a socket only the user can open in a
    /// directory its unit makes, and lives and dies with its VM.
    #[test]
    fn podman_is_forwarded_to_a_socket_of_the_users_own() {
        let keys = Keys::for_workspace(Path::new("/work/ws"));
        let argv = podman_forward_argv(&keys, "taste-a-k7m2qx", 4711);
        let joined = argv.join(" ");
        for want in [
            "--unit=taste-podman-taste-a-k7m2qx.service",
            "BindsTo=taste-vm-taste-a-k7m2qx.service",
            "After=taste-vm-taste-a-k7m2qx.service",
            "Restart=always",
            "RuntimeDirectory=taste-ide/vm-taste-a-k7m2qx",
            "RuntimeDirectoryMode=0700",
            "StreamLocalBindMask=0177",
            "ExitOnForwardFailure=yes",
            "core@vsock%4711",
        ] {
            assert!(joined.contains(want), "{want} missing from {joined}");
        }
        let at = argv.iter().position(|a| a == "-L").unwrap();
        assert_eq!(
            argv[at + 1],
            format!(
                "{}:{GUEST_PODMAN_SOCKET}",
                podman_socket_path("taste-a-k7m2qx").display()
            )
        );
        assert!(podman_socket_path("taste-a-k7m2qx")
            .ends_with("taste-ide/vm-taste-a-k7m2qx/podman.sock"));
        // A unix socket's path has room for 107 bytes.
        assert!(
            podman_socket_path("taste-799fd7acd369bf5c-k7m2qx")
                .as_os_str()
                .len()
                < 100
        );
    }

    /// The record is the VM, and comes back as it was written, with the
    /// awkward paths a real workspace may have.
    #[test]
    fn a_record_is_written_whole_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vm.machine.json");
        let awkward = MachineRecord {
            workspace_root: "/home/dev/a & b/<proj> $x".into(),
            ..record()
        };
        awkward.write(&path).unwrap();
        assert_eq!(MachineRecord::read(&path).unwrap(), awkward);
        assert!(!path.with_extension("json.part").exists());
        assert!(MachineRecord::read(&dir.path().join("missing.json")).is_err());
    }

    #[test]
    fn a_vm_needs_a_name_some_hardware_and_a_cid() {
        let path = Path::new("/d/x.machine.json");
        let bad = MachineRecord {
            name: String::new(),
            ..record()
        };
        assert!(vmspawn_argv(&bad, path).is_err());
        let bad = MachineRecord {
            name: "two words".into(),
            ..record()
        };
        assert!(vmspawn_argv(&bad, path).is_err());
        let bad = MachineRecord {
            vcpus: 0,
            ..record()
        };
        assert!(vmspawn_argv(&bad, path).is_err());
        let bad = MachineRecord {
            vsock_cid: 2,
            ..record()
        };
        assert!(vmspawn_argv(&bad, path).is_err(), "CID 2 is the host's");
        let bad = MachineRecord {
            credentials: vec!["a:b".into()],
            ..record()
        };
        assert!(vmspawn_argv(&bad, path).is_err());
    }

    /// A CID is drawn clear of the reserved and the low numbers, and of
    /// every one taken.
    #[test]
    fn a_vsock_cid_is_drawn_clear_of_those_taken() {
        for _ in 0..200 {
            let cid = mint_vsock_cid(&[]).unwrap();
            assert!(cid >= 0x0100_0000, "{cid}");
        }
        let first = mint_vsock_cid(&[]).unwrap();
        let taken = vec![first];
        assert_ne!(mint_vsock_cid(&taken).unwrap(), first);
    }

    /// Every VM unit `systemctl show` lists, by name, with its state and
    /// the record it names — quoted when the path has a space.
    #[test]
    fn the_units_say_which_vms_run_and_what_they_are() {
        let shown = "Id=taste-vm-taste-a-x.service\nActiveState=active\nFreezerState=running\n\
                     Environment=\"TASTE_VM_RECORD=/d d/taste-a-x.machine.json\"\n\n\
                     Id=taste-vm-taste-golden-y.service\nActiveState=deactivating\n\
                     Environment=TASTE_VM_RECORD=/b/taste-golden-y.machine.json\n\n\
                     Id=taste-vm-taste-b-z.service\nActiveState=inactive\nEnvironment=\n\n\
                     Id=taste-vm-taste-c-w.service\nActiveState=active\nFreezerState=frozen\n\
                     Environment=TASTE_VM_RECORD=/d/taste-c-w.machine.json\n";
        let units = parse_units(shown);
        assert_eq!(
            units,
            vec![
                (
                    "taste-a-x".to_string(),
                    VmState::Running,
                    Some(PathBuf::from("/d d/taste-a-x.machine.json"))
                ),
                (
                    "taste-golden-y".to_string(),
                    VmState::Other("in shutdown".into()),
                    Some(PathBuf::from("/b/taste-golden-y.machine.json"))
                ),
                ("taste-b-z".to_string(), VmState::ShutOff, None),
                (
                    "taste-c-w".to_string(),
                    VmState::Paused,
                    Some(PathBuf::from("/d/taste-c-w.machine.json"))
                ),
            ]
        );
        assert_eq!(parse_units(""), vec![]);
    }

    #[test]
    fn systemds_version_is_read_off_its_first_line() {
        assert_eq!(
            systemd_version("systemd 262 (262.1-1.fc45)\n+PAM +AUDIT\n"),
            Some(262)
        );
        assert_eq!(systemd_version("vmspawn 1.0"), None);
    }

    /// The deferred shutdown is a timer of the user's, named for the
    /// workspace, and its service powers off through machined: nothing of
    /// it is a process of the IDE's.
    /// `sh -c` of `script` with `args`:
    /// `(status, stdout, stderr)`.
    fn sh(script: &str, args: &[&str]) -> (bool, String, String) {
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .args(args)
            .output()
            .expect("sh runs");
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    /// The GRUB step under the tuning's `set -e`: a write that fails, or a
    /// `/boot` that will not open, is said and the tuning goes on; `/boot`
    /// is closed again whenever it was opened; and `changed` is set only by
    /// a write that landed.
    #[test]
    fn the_grub_step_never_ends_the_tuning_and_closes_boot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("user.cfg");
        let log = dir.path().join("mounts");
        let cfg = GUEST_GRUB_USER_CFG.1;
        let step = guest_grub_step(&path.display().to_string(), cfg, "/fake-boot");
        assert!(guest_tuning_script().contains(&guest_grub_step(
            GUEST_GRUB_USER_CFG.0,
            cfg,
            "/boot"
        )));
        let run = |stubs: &str| {
            let _ = std::fs::remove_file(&log);
            let script = format!(
                "set -e\nchanged=0\n\
                 mount() {{ echo \"$*\" >> '{log}'; case \"$*\" in *rw*) return ${{RW:-0}};; esac; }}\n\
                 {stubs}\n{step}echo \"after changed=$changed\"\n",
                log = log.display()
            );
            let (ok, out, err) = sh(&script, &[]);
            let mounts = std::fs::read_to_string(&log).unwrap_or_default();
            (ok, out, err, mounts)
        };

        // Written: opened, written, closed, and changed.
        let (ok, out, err, mounts) = run("");
        assert!(ok, "{err}");
        assert_eq!(out, "after changed=1\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), cfg);
        assert_eq!(
            mounts,
            "-o remount,rw /fake-boot\n-o remount,ro /fake-boot\n"
        );

        // Already so: /boot is not touched.
        let (ok, out, _, mounts) = run("");
        assert!(ok);
        assert_eq!(out, "after changed=0\n");
        assert_eq!(mounts, "");

        // The rename fails: said, closed again, nothing changed, and the
        // tuning goes on past it.
        std::fs::remove_file(&path).unwrap();
        let (ok, out, err, mounts) = run("mv() { return 1; }");
        assert!(ok, "{err}");
        assert_eq!(out, "after changed=0\n");
        assert!(
            err.contains("taste-tune: ") && err.contains("could not be written"),
            "{err}"
        );
        assert!(mounts.ends_with("-o remount,ro /fake-boot\n"), "{mounts}");
        assert!(!path.exists() && !dir.path().join("user.cfg.new").exists());

        // /boot will not open: said, and nothing else tried.
        let (ok, out, err, mounts) = run("RW=1");
        assert!(ok, "{err}");
        assert_eq!(out, "after changed=0\n");
        assert!(err.contains("could not be made writable"), "{err}");
        assert_eq!(mounts, "-o remount,rw /fake-boot\n");

        // /boot will not close: said, and the write still counts.
        let (ok, out, err, _) = run("mount() { case \"$*\" in *ro*) return 1;; esac; }");
        assert!(ok, "{err}");
        assert_eq!(out, "after changed=1\n");
        assert!(err.contains("left writable"), "{err}");
    }

    /// A closed window's watcher powers off only a marked VM whose guest
    /// says it is due, its re-check run first; waits for it, and thaws and
    /// terminates it when it does not go; leaves the rest to their guests;
    /// and stops its own timer once none of the workspace's VMs runs.
    #[test]
    fn the_watcher_powers_off_only_a_marked_guest_that_is_due() {
        let dir = tempfile::tempdir().unwrap();
        let up = dir.path().join("up");
        let log = dir.path().join("log");
        let disks = dir.path().join("disks");
        std::fs::create_dir_all(&disks).unwrap();
        std::fs::write(
            &up,
            "taste-vm-taste-ws-a.service\ntaste-vm-taste-ws-b.service\n\
             taste-vm-taste-ws-c.service\n",
        )
        .unwrap();
        // `a` is due, and ignores the power-off, as a guest qemu paused
        // does; `b` is marked and not due; `c` has no re-check at all.
        std::fs::write(
            disks.join("taste-ws-a.recheck"),
            format!(
                "[ \"${{1:-}}\" = due ] && exit 0\necho 'recheck a' >> '{log}'\nrm -f \"$0\"\n",
                log = log.display()
            ),
        )
        .unwrap();
        std::fs::write(
            disks.join("taste-ws-b.recheck"),
            format!(
                "[ \"${{1:-}}\" = due ] && exit 1\necho 'recheck b' >> '{log}'\n",
                log = log.display()
            ),
        )
        .unwrap();
        let stubs = format!(
            "systemctl() {{ case \"$*\" in *list-units*) cat '{up}';; \
             *is-active*) grep -qx \"$4\" '{up}';; \
             *thaw*) echo \"thaw $3\" >> '{log}';; *) echo \"systemctl $*\" >> '{log}';; esac; }}\n\
             machinectl() {{ echo \"$2 $3\" >> '{log}'; }}\n\
             sleep() {{ echo sleep >> '{log}'; }}\n",
            up = up.display(),
            log = log.display(),
        );
        let disks_arg = disks.display().to_string();
        let args = [
            "taste-shutdown",
            "taste-ws-",
            disks_arg.as_str(),
            "3",
            "taste-shutdown-ws.timer",
        ];
        let (ok, _, err) = sh(&format!("{stubs}{DEFERRED_SHUTDOWN_SCRIPT}"), &args);
        assert!(ok, "{err}");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "recheck a\npoweroff taste-ws-a\nsleep\nsleep\nsleep\n\
             thaw taste-vm-taste-ws-a.service\nterminate taste-ws-a\n"
        );
        assert!(disks.join("taste-ws-b.recheck").exists());

        // Nothing of the workspace's running: the watcher ends itself.
        std::fs::write(&up, "").unwrap();
        std::fs::write(&log, "").unwrap();
        let (ok, _, err) = sh(&format!("{stubs}{DEFERRED_SHUTDOWN_SCRIPT}"), &args);
        assert!(ok, "{err}");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "systemctl --user stop taste-shutdown-ws.timer\n"
        );
        assert!(!DEFERRED_SHUTDOWN_SCRIPT.contains('\n'), "one line");
    }

    /// A guest for the idle power-off to run in: a root of its own for
    /// `/proc/uptime`, the workload's `cpu.stat`, `/run`, and `/etc`, and
    /// stand-ins on `PATH` for `ss` (the IDE is here while `ide-here` is),
    /// `runuser` (the containers' markers, from `container-markers`),
    /// `logger`, `systemctl` (a power-off is written down, not done), and a
    /// `date` far off, which nothing should read.
    struct IdleGuest {
        dir: tempfile::TempDir,
    }

    impl IdleGuest {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let stub = |name: &str, body: &str| {
                let path = bin.join(name);
                std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
                std::fs::set_permissions(
                    &path,
                    std::os::unix::fs::PermissionsExt::from_mode(0o755),
                )
                .unwrap();
            };
            stub(
                "ss",
                "[ -f \"$TASTE_IDLE_ROOT/ide-here\" ] && echo conn; exit 0",
            );
            stub(
                "runuser",
                "cat \"$TASTE_IDLE_ROOT/container-markers\" 2>/dev/null; exit 0",
            );
            stub("logger", "echo \"$*\" >> \"$TASTE_IDLE_ROOT/said\"");
            stub("systemctl", "echo \"$*\" >> \"$TASTE_IDLE_ROOT/powered\"");
            stub("date", "echo 4102444800");
            let guest = Self { dir };
            std::fs::create_dir_all(guest.path(GUEST_WORKLOAD_CGROUP)).unwrap();
            std::fs::create_dir_all(guest.path("/proc")).unwrap();
            guest.cpu(0);
            guest
        }

        fn path(&self, at: &str) -> PathBuf {
            self.dir.path().join(at.trim_start_matches('/'))
        }

        fn ide(&self, here: bool) {
            if here {
                std::fs::write(self.path("ide-here"), "").unwrap();
            } else {
                let _ = std::fs::remove_file(self.path("ide-here"));
            }
        }

        /// A keeper's marker there, as the keeper writes it, or not.
        fn keeper(&self, here: bool) {
            let marker = self.path(GUEST_KEEPER_MARKER);
            if here {
                std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
                std::fs::write(&marker, "4242-1700000000000\n").unwrap();
            } else {
                let _ = std::fs::remove_file(&marker);
            }
        }

        fn cpu(&self, usec: u64) {
            std::fs::write(
                self.path(&format!("{GUEST_WORKLOAD_CGROUP}/cpu.stat")),
                format!("usage_usec {usec}\nuser_usec {usec}\nsystem_usec 0\n"),
            )
            .unwrap();
        }

        fn cloud(&self) {
            std::fs::create_dir_all(self.path("/etc/taste")).unwrap();
            std::fs::write(self.path(GUEST_CLOUD_FLAG), "").unwrap();
        }

        fn marker(&self, name: &str, line: &str) {
            let dir = self.path(taste_core::busy::GUEST_DIR);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(name), line).unwrap();
        }

        fn container_markers(&self, lines: &str) {
            std::fs::write(self.path("container-markers"), lines).unwrap();
        }

        /// One look at `uptime` seconds: what it said, and whether it
        /// powered the guest off.
        fn look(&self, uptime: u64) -> (DetachedStatus, bool) {
            std::fs::write(self.path("/proc/uptime"), format!("{uptime}.42 9.00\n")).unwrap();
            let _ = std::fs::remove_file(self.path("powered"));
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(GUEST_IDLE_OFF_SCRIPT.as_str())
                .env("TASTE_IDLE_ROOT", self.dir.path())
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", self.dir.path().join("bin").display()),
                )
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let state = std::fs::read_to_string(self.path(GUEST_IDLE_STATE)).unwrap();
            let powered = std::fs::read_to_string(self.path("powered"))
                .is_ok_and(|said| said.contains("poweroff"));
            (
                DetachedStatus::parse(&state).unwrap_or_else(|| panic!("{state}")),
                powered,
            )
        }
    }

    const QUIET: u64 = DETACHED_QUIET_OFF.as_secs();
    const CEILING: u64 = DETACHED_CEILING.as_secs();
    const GRACE: u64 = GUEST_DUE_GRACE.as_secs();

    /// While the IDE is here, the guest never goes, however long it has
    /// been quiet; once it leaves, a guest whose containers stay quiet goes
    /// half an hour later, after the grace the host's watcher has.
    #[test]
    fn a_quiet_guest_goes_half_an_hour_after_the_ide() {
        let guest = IdleGuest::new();
        guest.ide(true);
        let (said, off) = guest.look(100);
        assert!(said.ide_here && !said.due && !off, "{said:?}");
        let (said, off) = guest.look(100 + 10 * CEILING);
        assert!(said.ide_here && !said.due && !off, "{said:?}");

        let left = 100 + 10 * CEILING + 60;
        guest.ide(false);
        let (said, off) = guest.look(left);
        assert_eq!(said.left, Some(0));
        assert!(!said.due && !off, "{said:?}");
        assert_eq!(said.off_in, Some(QUIET));
        let (said, off) = guest.look(left + QUIET - 60);
        assert!(!said.due && !off, "{said:?}");
        assert_eq!(said.off_in, Some(60));
        let (said, off) = guest.look(left + QUIET);
        assert!(
            said.due && !off,
            "due, and waiting for the watcher: {said:?}"
        );
        assert_eq!(said.off_in, Some(GRACE));
        let (said, off) = guest.look(left + QUIET + GRACE);
        assert!(said.due && off, "{said:?}");
    }

    /// A busy minute — the containers past a twentieth of a CPU — puts the
    /// half hour back to the start, and a guest that has been quiet all
    /// along still waits its half hour from the IDE leaving.
    #[test]
    fn busy_containers_hold_the_guest_up() {
        let guest = IdleGuest::new();
        guest.look(1000);
        let (said, _) = guest.look(1060);
        assert_eq!(said.cpu, 0);
        assert_eq!(said.left, Some(60), "the IDE left at the first look");
        // Half a CPU for the minute: busy.
        guest.cpu(30_000_000);
        let (said, _) = guest.look(1120);
        assert_eq!(said.cpu, 500);
        assert_eq!(said.idle, 0);
        assert!(said.working(), "{said:?}");
        assert_eq!(said.off_in, Some(QUIET));
        // Quiet since: the half hour from the busy minute, not the IDE.
        let (said, off) = guest.look(1120 + QUIET - 60);
        assert!(!said.due && !off && !said.working(), "{said:?}");
        let (said, _) = guest.look(1120 + QUIET);
        assert!(said.due, "{said:?}");
        // Busy again within the grace: not due any more.
        guest.cpu(30_000_000 + 120_000_000);
        let (said, off) = guest.look(1120 + QUIET + 60);
        assert!(!said.due && !off, "{said:?}");
        // Under the twentieth: not busy.
        guest.cpu(30_000_000 + 120_000_000 + 2_000_000);
        let (said, _) = guest.look(1120 + QUIET + 120);
        assert_eq!(said.cpu, 33);
        assert_eq!(said.idle, 60);
    }

    /// A fresh marker, in the guest or in a container, holds the guest up
    /// however quiet its CPU, and says why; a stale one holds nothing; and
    /// nothing holds it past the eight hours.
    #[test]
    fn markers_hold_the_guest_up_until_the_ceiling() {
        let guest = IdleGuest::new();
        guest.look(500);
        let far = 500 + 2 * CEILING;
        guest.marker("agent", &format!("{far} agent turn in primary\n"));
        guest.container_markers(&format!(
            "{far} task build (agent)\n{} stale task\n{far} bad;$(reboot)\n",
            500 + 10
        ));
        let (said, off) = guest.look(500 + QUIET + GRACE + 60);
        assert!(!said.due && !off, "{said:?}");
        assert_eq!(
            said.markers,
            ["agent turn in primary", "task build (agent)", "bad(reboot)"]
        );
        assert!(said.working());
        assert_eq!(
            sweep_verdict(Some(&said)),
            SweepVerdict::Keep("agent turn in primary; task build (agent); bad(reboot)".into())
        );
        assert_eq!(said.off_in, Some(CEILING - QUIET - GRACE - 60));
        // At the ceiling, markers or not.
        let (said, off) = guest.look(500 + CEILING);
        assert!(said.due && !off, "{said:?}");
        let (said, off) = guest.look(500 + CEILING + GRACE);
        assert!(said.due && off, "{said:?}");
        // A marker gone stale holds nothing.
        let guest = IdleGuest::new();
        guest.look(500);
        guest.marker("agent", "600 agent turn\n");
        let (said, _) = guest.look(550);
        assert_eq!(said.markers, ["agent turn"]);
        // ...counted quiet from the last look that found it fresh.
        let (said, _) = guest.look(550 + QUIET);
        assert!(said.markers.is_empty() && said.due, "{said:?}");
    }

    /// A keeper's attachment is a client of podman's socket, and with its
    /// marker there it is not the IDE: the guest is gone to its idle
    /// power-off from the first look that found the marker, and a quiet
    /// one goes half an hour later.
    #[test]
    fn a_keeper_is_not_the_ide() {
        let guest = IdleGuest::new();
        guest.ide(true);
        let (said, _) = guest.look(100);
        assert!(said.ide_here && !said.keeper, "{said:?}");
        // The keeper attached and wrote its marker; its exec is a client.
        guest.keeper(true);
        let (said, off) = guest.look(160);
        assert!(!said.ide_here && said.keeper, "{said:?}");
        assert_eq!(said.left, Some(0), "the IDE left at the first look");
        assert!(!said.due && !off);
        assert_eq!(said.off_in, Some(QUIET));
        // Quiet: due half an hour on, and off after the grace.
        let (said, off) = guest.look(160 + QUIET - 60);
        assert!(!said.due && !off, "{said:?}");
        let (said, off) = guest.look(160 + QUIET);
        assert!(said.due && !off && said.keeper, "{said:?}");
        let (said, off) = guest.look(160 + QUIET + GRACE);
        assert!(said.due && off, "{said:?}");
        // A link where the marker goes is not one.
        let guest = IdleGuest::new();
        guest.ide(true);
        let marker = guest.path(GUEST_KEEPER_MARKER);
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::create_dir_all(guest.path("/etc")).unwrap();
        std::fs::write(guest.path("/etc/hostname"), "x").unwrap();
        std::os::unix::fs::symlink(guest.path("/etc/hostname"), &marker).unwrap();
        let (said, _) = guest.look(100);
        assert!(said.ide_here && !said.keeper, "{said:?}");
    }

    /// With a keeper's marker there, what holds the guest up is what does
    /// with no client at all: an agent's busy marker, until the eight
    /// hours, which count from the first look that found the keeper.
    #[test]
    fn under_a_keeper_busy_markers_hold_the_guest_up_until_the_ceiling() {
        let guest = IdleGuest::new();
        guest.ide(true);
        guest.look(500);
        guest.keeper(true);
        let far = 500 + 2 * CEILING;
        guest.marker("agent", &format!("{far} agent turn in primary\n"));
        let (said, _) = guest.look(560);
        assert_eq!(said.left, Some(0));
        let (said, off) = guest.look(560 + QUIET + GRACE + 60);
        assert!(!said.due && !off && said.keeper, "{said:?}");
        assert_eq!(said.markers, ["agent turn in primary"]);
        assert_eq!(said.off_in, Some(CEILING - QUIET - GRACE - 60));
        let (said, off) = guest.look(560 + CEILING);
        assert!(said.due && !off, "the ceiling, markers or not: {said:?}");
        let (said, off) = guest.look(560 + CEILING + GRACE);
        assert!(said.due && off, "{said:?}");
    }

    /// With no keeper's marker — none was ever written, or a returning
    /// window removed it — a client is the IDE, as it always was, and what
    /// the keeper's stretch had counted is cleared.
    #[test]
    fn without_a_keeper_marker_a_client_is_the_ide() {
        let guest = IdleGuest::new();
        guest.ide(true);
        let (said, off) = guest.look(100 + 10 * CEILING);
        assert!(
            said.ide_here && !said.keeper && !said.due && !off,
            "{said:?}"
        );
        guest.keeper(true);
        let (said, _) = guest.look(100 + 10 * CEILING + 60);
        assert!(!said.ide_here && said.left == Some(0), "{said:?}");
        let (said, _) = guest.look(100 + 10 * CEILING + 60 + QUIET);
        assert!(said.due, "{said:?}");
        // The window back: the marker gone, its client the IDE again.
        guest.keeper(false);
        let (said, off) = guest.look(100 + 10 * CEILING + 120 + QUIET);
        assert!(
            said.ide_here && said.left.is_none() && !said.due && !off,
            "{said:?}"
        );
        let (said, off) = guest.look(100 + 20 * CEILING);
        assert!(said.ide_here && !said.due && !off, "{said:?}");
    }

    /// The lines the keeper and a returning window send the guest user's
    /// shell, run against a scratch marker: a keeper writes its token,
    /// removes the marker only while it is its own, and a window removes
    /// it whoever wrote it; a token that is not digits and dashes is no
    /// command at all.
    #[test]
    fn the_keeper_marker_commands() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("taste-keeper");
        let path = marker.to_str().unwrap();
        let run = |mark: &KeeperMark| {
            let line = keeper_mark_command(path, mark).unwrap();
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg(&line)
                .status()
                .unwrap();
            assert!(status.success(), "{line}");
        };
        let set = |token: &str| KeeperMark::Set(token.into());
        let clear = |token: &str| KeeperMark::Clear(token.into());
        run(&set("4242-1700000000000"));
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "4242-1700000000000\n"
        );
        assert!(!dir.path().join("taste-keeper.part").exists());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&marker).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Another keeper's exit leaves it; its own removes it.
        run(&clear("4141-1600000000000"));
        assert!(marker.exists(), "not the older keeper's to remove");
        run(&clear("4242-1700000000000"));
        assert!(!marker.exists());
        run(&clear("4242-1700000000000"));
        // A window removes it whoever wrote it, and nothing is fine too.
        run(&set("5151-1800000000000"));
        run(&KeeperMark::ClearAny);
        assert!(!marker.exists());
        run(&KeeperMark::ClearAny);
        // Not a token.
        for bad in ["", "1; reboot", "$(reboot)", "1 2"] {
            assert_eq!(keeper_mark_command(path, &set(bad)), None, "{bad}");
            assert_eq!(keeper_mark_command(path, &clear(bad)), None, "{bad}");
        }
        assert_eq!(
            keeper_mark_command(GUEST_KEEPER_MARKER, &KeeperMark::ClearAny).unwrap(),
            "rm -f /run/user/1000/taste-keeper"
        );
    }

    /// A cloud host's one rule is the week, however quiet it is.
    #[test]
    fn a_cloud_host_runs_a_week_after_the_ide() {
        let guest = IdleGuest::new();
        guest.cloud();
        let (said, _) = guest.look(100);
        assert!(said.cloud && !said.due, "{said:?}");
        let week = CLOUD_DETACHED_CEILING.as_secs();
        let (said, off) = guest.look(100 + 86_400);
        assert!(!said.due && !off, "a quiet day is nothing: {said:?}");
        assert_eq!(said.off_in, Some(week - 86_400));
        let (said, off) = guest.look(100 + week);
        assert!(said.due && !off, "{said:?}");
        let (_, off) = guest.look(100 + week + GRACE);
        assert!(off);
    }

    /// The boot clock is the only clock: a wall clock years ahead moves
    /// nothing, a time in its state this boot has not reached is
    /// forgotten rather than counted, and the IDE coming back clears what
    /// its absence had counted.
    #[test]
    fn only_the_boot_clock_counts() {
        let guest = IdleGuest::new();
        // `date` says 2100 throughout (the stand-in): nothing reads it.
        let (said, _) = guest.look(5000);
        assert_eq!(said.off_in, Some(QUIET));
        // A state from later than now — not this boot's — is forgotten.
        std::fs::write(
            guest.path(&format!("{GUEST_IDLE_STATE_DIR}/left")),
            "999999",
        )
        .unwrap();
        std::fs::write(
            guest.path(&format!("{GUEST_IDLE_STATE_DIR}/busy")),
            "999999",
        )
        .unwrap();
        let (said, off) = guest.look(5060);
        assert_eq!(said.left, Some(0), "{said:?}");
        assert!(!said.due && !off);
        // The IDE back, then gone again: counted from the second leaving.
        guest.look(5000 + QUIET + GRACE);
        guest.ide(true);
        let (said, _) = guest.look(5000 + QUIET + GRACE + 60);
        assert!(said.ide_here && said.left.is_none());
        guest.ide(false);
        let (said, off) = guest.look(5000 + QUIET + GRACE + 120);
        assert_eq!(said.left, Some(0));
        assert!(!said.due && !off);
    }

    /// The sweep's decision: kept while working within its time, stopped
    /// when past it, quiet, or silent.
    #[test]
    fn the_sweep_stops_only_a_guest_that_is_quiet_or_past_its_time() {
        let parse = |text: &str| DetachedStatus::parse(text).unwrap();
        assert!(matches!(sweep_verdict(None), SweepVerdict::Stop(_)));
        assert_eq!(
            DetachedStatus::parse("ok\n"),
            None,
            "not the idle power-off's"
        );
        let busy = parse("where=local\nide=gone\nleft=600\ncpu=800\nidle=0\ndue=no\noff_in=1800\n");
        assert_eq!(
            sweep_verdict(Some(&busy)),
            SweepVerdict::Keep("its containers are using 80% of a CPU".into())
        );
        let lately = parse("where=local\nide=gone\nleft=600\ncpu=3\nidle=60\ndue=no\n");
        assert!(matches!(
            sweep_verdict(Some(&lately)),
            SweepVerdict::Keep(_)
        ));
        let quiet = parse("where=local\nide=gone\nleft=600\ncpu=3\nidle=600\ndue=no\n");
        assert!(matches!(sweep_verdict(Some(&quiet)), SweepVerdict::Stop(_)));
        let past = parse(
            "where=local\nide=gone\nleft=30000\ncpu=900\nidle=0\ndue=yes\nmarker=agent turn\n",
        );
        assert!(matches!(sweep_verdict(Some(&past)), SweepVerdict::Stop(_)));
        let marked = parse("where=local\nide=gone\nleft=600\ncpu=0\nidle=900\ndue=no\nmarker=x\n");
        assert_eq!(sweep_verdict(Some(&marked)), SweepVerdict::Keep("x".into()));
    }

    /// The disk guard's reading of every VM unit: what each has written,
    /// and whether it is frozen.
    #[test]
    fn the_guard_reads_what_each_vm_wrote_and_whether_it_is_frozen() {
        let shown = "Id=taste-vm-taste-a-x.service\nActiveState=active\nFreezerState=running\n\
                     IOWriteBytes=1048576\nControlGroup=/user.slice/a\n\n\
                     Id=taste-vm-taste-b-y.service\nActiveState=active\nFreezerState=frozen\n\
                     IOWriteBytes=18446744073709551615\n\n\
                     Id=other.service\nActiveState=active\n";
        assert_eq!(
            parse_unit_writes(shown),
            vec![
                (
                    "taste-a-x".to_string(),
                    VmState::Running,
                    1_048_576,
                    Some("/user.slice/a".to_string())
                ),
                ("taste-b-y".to_string(), VmState::Paused, 0, None),
            ]
        );
        assert!(paused_reason("taste-nobody-froze").contains("GiB"));
    }

    #[test]
    fn a_workspaces_shutdown_is_a_timer_named_for_it() {
        let root = Path::new("/work/proj");
        let argv = shutdown_timer_argv(root);
        for want in [
            format!("--unit={}", shutdown_unit(root)),
            "--on-active=60".into(),
            // Every minute, until it stops itself.
            "--timer-property=OnUnitActiveSec=60".into(),
            format!("{}.timer", shutdown_unit(root)),
        ] {
            assert!(argv.contains(&want), "{want} missing from {argv:?}");
        }
        let unit = shutdown_unit(root);
        assert!(unit.starts_with("taste-shutdown-"));
        assert_ne!(unit, shutdown_unit(Path::new("/work/other")));
        assert!(
            !unit.starts_with("taste-vm-"),
            "never taken for a VM's unit"
        );
    }

    /// The guest says who may log in, what it is called, and that core
    /// runs podman rootless and reachable — and nothing else that has to
    /// survive a release.
    #[test]
    fn the_whole_guest_is_a_key_a_name_and_a_rootless_podman() {
        let told = credentials(&guest(), GuestBase::AsShipped);
        assert_eq!(told["system.hostname"].value, "taste-sb");
        let files = tmpfiles(&told);
        assert_eq!(files["/etc/hostname"].argument, "taste-sb");
        let key = &files["/var/home/core/.ssh/authorized_keys.d/taste"];
        assert_eq!(key.argument, "ssh-ed25519 AAAAC3Nz taste@host\n");
        assert_eq!((key.mode.as_str(), key.user.as_str()), ("0600", "core"));
        // Rootless as core: linger, and the USER socket, not root's.
        assert_eq!(files["/var/lib/systemd/linger/core"].kind, "f+");
        assert!(
            files.contains_key(GUEST_INOTIFY_SYSCTL.0),
            "the raised inotify limits are in every new guest"
        );
        assert_eq!(told["sysctl.extra"].value, GUEST_INOTIFY_SYSCTL.1);
        assert_eq!(
            files[GUEST_SSHD_CONF.0].argument, GUEST_SSHD_CONF.1,
            "sshd sized for the IDE in every new guest"
        );
        let user_units = "/var/home/core/.config/systemd/user";
        let socket = &files[&format!("{user_units}/sockets.target.wants/podman.socket")];
        assert_eq!(socket.kind, "L+");
        assert_eq!(socket.argument, "/usr/lib/systemd/user/podman.socket");
        assert!(
            !files
                .keys()
                .any(|path| path.ends_with("/podman.socket")
                    && path.starts_with("/etc/systemd/system")),
            "root's podman socket is not the one the IDE talks to"
        );
        // The directories in core's home are core's, not root's, the
        // parents of the socket's link among them.
        for dir in [
            "/var/home/core",
            "/var/home/core/.ssh",
            "/var/home/core/.config",
            "/var/home/core/.config/systemd",
            user_units,
            "/var/home/core/.config/systemd/user/sockets.target.wants",
        ] {
            let line = &files[dir];
            assert_eq!(line.kind, "d", "{dir}");
            assert_eq!(
                (line.user.as_str(), line.group.as_str()),
                ("core", "core"),
                "{dir}"
            );
        }
    }

    /// The guest's identity is decided before it boots, and its private
    /// half is the one secret.
    #[test]
    fn a_minted_host_key_is_installed_for_sshd() {
        let mut spec = guest();
        spec.host_key = Some(HostKey {
            private:
                "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----\n"
                    .into(),
            public: "ssh-ed25519 AAAAhost taste-ide guest host key".into(),
        });
        for base in [GuestBase::Golden, GuestBase::AsShipped] {
            let told = credentials(&spec, base);
            let secret = &told[GUEST_HOST_KEY_CREDENTIAL];
            assert!(secret.secret);
            assert_eq!(&secret.value, &spec.host_key.as_ref().unwrap().private);
            assert_eq!(
                told.values().filter(|c| c.secret).count(),
                1,
                "the private key is the only secret"
            );
            let files = tmpfiles(&told);
            let private = &files["/etc/ssh/ssh_host_ed25519_key"];
            assert_eq!(private.kind, "f+^");
            assert_eq!(private.mode, "0600");
            assert_eq!(private.argument, GUEST_HOST_KEY_CREDENTIAL);
            let public = &files["/etc/ssh/ssh_host_ed25519_key.pub"];
            assert_eq!(public.mode, "0644");
            assert_eq!(
                public.argument,
                "ssh-ed25519 AAAAhost taste-ide guest host key"
            );
            assert!(!told["tmpfiles.extra"].value.contains("PRIVATE KEY"));
        }
        // Placed, every credential is a file of its own, 0600, which
        // vmspawn reads by path — the secret's no different.
        let dir = tempfile::tempdir().unwrap();
        let names = place_credentials(
            guest_credentials(&spec, GuestBase::Golden).unwrap(),
            dir.path(),
        )
        .unwrap();
        assert_eq!(names.len(), 3);
        use std::os::unix::fs::PermissionsExt as _;
        for name in &names {
            assert_eq!(
                std::fs::metadata(dir.path().join(name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600,
                "{name}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join(GUEST_HOST_KEY_CREDENTIAL)).unwrap(),
            spec.host_key.as_ref().unwrap().private
        );
        // Without one, nothing is installed and sshd mints its own.
        let told = credentials(&guest(), GuestBase::AsShipped);
        assert!(!told["tmpfiles.extra"]
            .value
            .contains("ssh_host_ed25519_key"));
        assert!(told.values().all(|c| !c.secret));
    }

    /// The denial the standard needs, in the one place it can be made:
    /// written to the disk and enabled there, and in force on the boot
    /// that writes it, since a VM with no golden base runs a project's code
    /// on its first boot.
    #[test]
    fn a_guest_can_be_kept_off_the_users_network() {
        let mut spec = guest();
        spec.deny_private_networks = true;
        let told = credentials(&spec, GuestBase::AsShipped);
        let files = tmpfiles(&told);
        let rules = &files["/etc/sysconfig/nftables.conf"].argument;
        for private in ["10.0.0.0/8", "192.168.0.0/16", "fe80::/10"] {
            assert!(rules.contains(private), "{private} missing from {rules}");
        }
        // Replies come before the denial, or the IDE's own ssh through
        // passt never completes (the first boot found out).
        let accept = rules
            .find("established,related accept")
            .expect("replies to inbound connections are accepted");
        let reject = rules.find("reject").expect("the denial is there");
        assert!(accept < reject, "the accept must come first: {rules}");
        // ...and so does DNS, which the user-mode network answers at
        // addresses of its own — those addresses, and no others.
        let dns = rules
            .find("dport 53 accept")
            .expect("DNS is allowed through");
        assert!(dns < reject, "DNS must come before the denial: {rules}");
        let to_53: Vec<&str> = rules.lines().filter(|l| l.contains("dport 53")).collect();
        assert_eq!(
            to_53,
            [
                "\t\tip daddr 10.0.2.3 meta l4proto { tcp, udp } th dport 53 accept",
                "\t\tip6 daddr fec0::3 meta l4proto { tcp, udp } th dport 53 accept",
            ],
            "{rules}"
        );
        // The tailnet is the user's network too.
        assert!(rules.contains("100.64.0.0/10"), "{rules}");
        // IPv6's TCP and UDP reach global unicast or nothing: the
        // user-mode network's fec0::2 is this host's `::1`, and neither
        // private range covers it. ICMPv6 is spared, for neighbour
        // discovery; the guest's own loopback is let through ahead of it.
        assert!(
            rules.contains("\t\tip6 daddr != 2000::/3 meta l4proto { tcp, udp } reject\n"),
            "{rules}"
        );
        assert!(
            rules.contains(
                "\t\tip6 daddr { fc00::/7, fe80::/10 } meta l4proto != ipv6-icmp reject\n"
            ),
            "{rules}"
        );
        let lo = rules
            .find("oif lo accept")
            .expect("the loopback is the guest's");
        assert!(lo < reject, "{rules}");
        assert!(!rules.contains("169.254.169.254"), "{rules}");

        // A cloud guest resolves through its metadata server, and only
        // there: 10.0.2.3 is nothing of its own in a cloud network.
        let cloud = egress_ruleset(true);
        let to_53: Vec<&str> = cloud.lines().filter(|l| l.contains("dport 53")).collect();
        assert_eq!(
            to_53,
            ["\t\tip daddr 169.254.169.254 meta l4proto { tcp, udp } th dport 53 accept"],
            "{cloud}"
        );
        assert!(
            cloud.find("dport 53 accept").unwrap() < cloud.find("reject").unwrap(),
            "{cloud}"
        );
        assert!(
            cloud.contains("ip daddr 169.254.169.254 udp dport { 67, 123 } accept"),
            "{cloud}"
        );
        let enabled = &files["/etc/systemd/system/multi-user.target.wants/nftables.service"];
        assert_eq!(enabled.argument, "/usr/lib/systemd/system/nftables.service");
        assert!(told["systemd.unit-dropin.multi-user.target~taste"]
            .value
            .contains("nftables.service"));
        // ...and kept enabled through a golden VM's first boot, which
        // applies the preset policy.
        assert!(files[GUEST_PRESET_PATH]
            .argument
            .lines()
            .any(|line| line == "enable nftables.service"));
    }

    /// The guest never updates itself: an update is a reboot, and a reboot
    /// is every container in it killed. Fresh releases are fresh VMs. So
    /// zincati is masked, with the rest a throwaway VM has no use for, on
    /// the disk, kept from starting on the boot that writes the mask, and
    /// in the tuning an older one is given.
    #[test]
    fn the_guest_has_auto_updates_switched_off() {
        let told = credentials(&guest(), GuestBase::AsShipped);
        let files = tmpfiles(&told);
        let tuning = guest_tuning_script();
        for name in GUEST_MASKED_UNITS {
            let mask = &files[&format!("/etc/systemd/system/{name}")];
            assert_eq!(
                (mask.kind.as_str(), mask.argument.as_str()),
                ("L+", "/dev/null")
            );
            assert_eq!(
                told[&format!("systemd.unit-dropin.{name}~taste")].value,
                format!("[Unit]\nConditionPathIsSymbolicLink=!/etc/systemd/system/{name}\n"),
                "{name}"
            );
            assert!(
                !told.contains_key(&format!("systemd.extra-unit.{name}")),
                "{name}"
            );
            assert!(
                tuning.contains(&format!("systemctl mask --now {name}")),
                "{name} is not masked by the tuning"
            );
        }
        assert!(GUEST_MASKED_UNITS.contains(&"zincati.service"));
    }

    /// What a golden VM is given: its name, statically, the IDE's key for
    /// core, and its host key — and nothing the golden base has already.
    #[test]
    fn a_golden_vms_credentials_carry_its_name_and_keys() {
        let spec = GuestSpec {
            host_key: Some(crate::keys::HostKey {
                private: "-----PRIVATE-----\n".into(),
                public: "ssh-ed25519 HOSTKEY\n".into(),
            }),
            ..guest()
        };
        let list = guest_credentials(&spec, GuestBase::Golden).unwrap();
        let names: Vec<&str> = list.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "system.hostname",
                "tmpfiles.extra",
                GUEST_HOST_KEY_CREDENTIAL
            ]
        );
        let told = credentials(&spec, GuestBase::Golden);
        assert_eq!(told["system.hostname"].value, spec.hostname);
        let files = tmpfiles(&told);
        let paths: Vec<&str> = files.keys().map(String::as_str).collect();
        assert_eq!(
            paths,
            [
                "/etc/hostname",
                "/etc/ssh/ssh_host_ed25519_key",
                "/etc/ssh/ssh_host_ed25519_key.pub",
                "/var/home/core/.ssh",
                "/var/home/core/.ssh/authorized_keys.d",
                "/var/home/core/.ssh/authorized_keys.d/taste",
            ]
        );
        assert!(guest_credentials(
            &GuestSpec {
                ssh_public_key: " ".into(),
                ..guest()
            },
            GuestBase::Golden
        )
        .is_err());
    }

    /// The egress ruleset is the IDE's, not the golden base's: a VM made
    /// from a golden base is told it at every boot, and one made before a
    /// change to it is given it by the tuning, loaded at once into its own
    /// table and written for the next boot only once it has loaded.
    #[test]
    fn the_egress_ruleset_follows_the_ide_not_the_golden_base() {
        let spec = GuestSpec {
            deny_private_networks: true,
            ..guest()
        };
        let told = credentials(&spec, GuestBase::Golden);
        let files = tmpfiles(&told);
        let rules = &files[GUEST_EGRESS_RULES_PATH];
        assert_eq!((rules.kind.as_str(), rules.mode.as_str()), ("f+~", "0644"));
        assert_eq!(rules.argument, egress_ruleset(false));
        // Loading it again replaces it whole, and no other table.
        let ruleset = egress_ruleset(false);
        assert!(
            ruleset.contains(
                "table inet taste_egress\ndelete table inet taste_egress\ntable inet taste_egress {"
            ),
            "{ruleset}"
        );
        assert!(!ruleset.contains("flush ruleset"), "{ruleset}");
        let tuning = guest_tuning_script();
        assert!(tuning.contains(&ruleset), "{tuning}");
        let apply = tuning
            .lines()
            .find(|line| line.contains("nft -f /tmp/taste-tune-nft"))
            .expect("the tuning loads the ruleset");
        let (loads, writes) = (
            apply.find("nft -f").unwrap(),
            apply.find("put /tmp/taste-tune-nft").unwrap(),
        );
        assert!(loads < writes, "written only once it has loaded: {apply}");
    }

    /// The vsock policy's installer runs early, after tmpfiles has written
    /// the policy and before systemd's vsock ssh tries to listen, is
    /// wanted by `sockets.target` on the boot that writes it, and is
    /// skipped in the initrd and where the module is in already.
    #[test]
    fn the_vsock_policy_is_installed_before_sshd_listens() {
        let told = credentials(&guest(), GuestBase::AsShipped);
        let (name, unit) = guest_vsock_policy_unit();
        assert_eq!(told[&format!("systemd.extra-unit.{name}")].value, unit);
        assert_eq!(
            told["systemd.unit-dropin.sockets.target~taste"].value,
            format!("[Unit]\nWants={name}\n")
        );
        let directives: Vec<&str> = unit.lines().collect();
        for line in [
            "DefaultDependencies=no",
            "After=local-fs.target systemd-tmpfiles-setup.service",
            "Before=sshd-vsock.socket",
            "ConditionPathExists=!/etc/initrd-release",
            "Type=oneshot",
            "ExecCondition=/bin/sh -c '! semodule -l | grep -qx taste_vsock_ssh'",
        ] {
            assert!(directives.contains(&line), "{line} missing from\n{unit}");
        }
        let path = guest_vsock_policy_path();
        assert!(directives.contains(&format!("ExecStart=semodule -i {path}").as_str()));
        // semodule names the module for its file.
        assert!(path.ends_with(&format!("/{}.cil", GUEST_VSOCK_SSH_POLICY.0)));
        assert_eq!(tmpfiles(&told)[&path].argument, GUEST_VSOCK_SSH_POLICY.1);
        // The golden base has it installed; a VM made from it is not told.
        assert!(!credentials(&guest(), GuestBase::Golden)
            .keys()
            .any(|name| name.starts_with("systemd.")));
    }

    /// Every name the guest is told under is one systemd takes and that
    /// travels unquoted, and each is a file vmspawn loads.
    #[test]
    fn every_credential_name_is_valid_where_it_travels() {
        let told = GuestSpec {
            deny_private_networks: true,
            host_key: Some(crate::keys::HostKey {
                private: "p\n".into(),
                public: "q\n".into(),
            }),
            ..guest()
        };
        for base in [GuestBase::Golden, GuestBase::AsShipped] {
            let list = guest_credentials(&told, base).unwrap();
            let mut seen = std::collections::BTreeSet::new();
            for credential in &list {
                assert!(
                    credential_name_valid(&credential.name),
                    "{}",
                    credential.name
                );
                assert!(seen.insert(&credential.name), "{} twice", credential.name);
            }
            let dir = tempfile::tempdir().unwrap();
            let credentials = place_credentials(list, dir.path()).unwrap();
            let placed = MachineRecord {
                credentials,
                credentials_dir: dir.path().to_path_buf(),
                ..record()
            };
            assert!(vmspawn_argv(&placed, Path::new("/d/x.machine.json")).is_ok());
        }
        for bad in ["", ".hidden", "a:b", "a=b", "a/b", "a b", &"n".repeat(65)] {
            assert!(!credential_name_valid(bad), "{bad:?}");
        }
    }

    /// No VM on this machine is configured through Ignition's fw_cfg file,
    /// and neither its command nor the code that writes one names it.
    #[test]
    fn nothing_here_is_handed_an_ignition() {
        let ignition = concat!("opt/com.", "coreos/config");
        for base in [GuestBase::Golden, GuestBase::AsShipped] {
            let dir = tempfile::tempdir().unwrap();
            let credentials =
                place_credentials(guest_credentials(&guest(), base).unwrap(), dir.path()).unwrap();
            let argv = vmspawn_argv(
                &MachineRecord {
                    credentials,
                    ..record()
                },
                Path::new("/d/x.machine.json"),
            )
            .unwrap();
            assert!(!argv.join(" ").contains("com.coreos"), "{argv:?}");
            assert!(!argv.join(" ").contains("fw_cfg"), "{argv:?}");
        }
        for (file, source) in [
            ("provision.rs", include_str!("provision.rs")),
            ("golden.rs", include_str!("golden.rs")),
        ] {
            assert!(!source.contains(ignition), "{file} names {ignition}");
        }
    }

    /// systemd-tmpfiles itself, where it is installed, reads the whole
    /// guest's `tmpfiles.extra` without a complaint and writes what was
    /// meant: into a scratch root whose core is this test's own user, with
    /// root's lines made the invoking user's (tmpfiles knows `root` without
    /// asking the root's passwd), so every chown it makes is one it may,
    /// and with the secret in a credentials directory, as
    /// `systemd-tmpfiles-setup` imports it.
    #[test]
    fn systemd_tmpfiles_writes_the_whole_guest() {
        use std::os::unix::fs::MetadataExt as _;
        let Ok(version) = std::process::Command::new("systemd-tmpfiles")
            .arg("--version")
            .output()
        else {
            eprintln!("SKIP: no systemd-tmpfiles here");
            return;
        };
        assert!(version.status.success());
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("root");
        let creds = scratch.path().join("credentials");
        std::fs::create_dir_all(root.join("etc")).unwrap();
        std::fs::create_dir_all(&creds).unwrap();
        let me = std::fs::metadata(scratch.path()).unwrap();
        let (uid, gid) = (me.uid(), me.gid());
        std::fs::write(
            root.join("etc/passwd"),
            format!("core:x:{uid}:{gid}::/var/home/core:/bin/sh\n"),
        )
        .unwrap();
        std::fs::write(root.join("etc/group"), format!("core:x:{gid}:\n")).unwrap();
        let spec = GuestSpec {
            deny_private_networks: true,
            host_key: Some(crate::keys::HostKey {
                private: "-----PRIVATE-----\nkey\n".into(),
                public: "ssh-ed25519 HOSTKEY\n".into(),
            }),
            ..guest()
        };
        let told = credentials(&spec, GuestBase::AsShipped);
        std::fs::write(
            creds.join(GUEST_HOST_KEY_CREDENTIAL),
            &told[GUEST_HOST_KEY_CREDENTIAL].value,
        )
        .unwrap();
        let config = scratch.path().join("taste.conf");
        let lines = &told["tmpfiles.extra"].value;
        assert!(lines.contains(" root root "));
        std::fs::write(&config, lines.replace(" root root ", " - - ")).unwrap();
        let ran = std::process::Command::new("systemd-tmpfiles")
            .arg(format!("--root={}", root.display()))
            .arg("--create")
            .arg(&config)
            .env("CREDENTIALS_DIRECTORY", &creds)
            .output()
            .unwrap();
        assert!(
            ran.status.success(),
            "{}",
            String::from_utf8_lossy(&ran.stderr)
        );
        let at = |path: &str| root.join(path.trim_start_matches('/'));
        assert_eq!(
            std::fs::read_to_string(at("/etc/ssh/ssh_host_ed25519_key")).unwrap(),
            "-----PRIVATE-----\nkey\n"
        );
        assert_eq!(
            std::fs::read_to_string(at("/var/home/core/.ssh/authorized_keys.d/taste")).unwrap(),
            "ssh-ed25519 AAAAC3Nz taste@host\n"
        );
        for (path, mode, contents) in guest_files(&spec) {
            let written = at(&path);
            assert_eq!(
                std::fs::read_to_string(&written).unwrap(),
                contents,
                "{path}"
            );
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&written).unwrap().permissions().mode() & 0o7777,
                mode,
                "{path}"
            );
        }
        assert_eq!(
            std::fs::read_link(at("/etc/systemd/system/zincati.service")).unwrap(),
            std::path::Path::new("/dev/null")
        );
        assert_eq!(
            std::fs::read_link(at(
                "/var/home/core/.config/systemd/user/sockets.target.wants/podman.socket"
            ))
            .unwrap(),
            std::path::Path::new("/usr/lib/systemd/user/podman.socket")
        );
        assert!(at("/var/lib/systemd/linger/core").is_file());
    }

    /// A cloud host is still configured by Ignition — Compute Engine has
    /// no credential channel — and says the same things as a VM's
    /// credentials: every file it writes is written by them, with the same
    /// contents and mode, every unit it enables is enabled, and every unit
    /// it masks is masked.
    #[test]
    fn a_cloud_hosts_ignition_says_what_the_credentials_say() {
        let spec = GuestSpec {
            deny_private_networks: true,
            metadata_server: true,
            host_key: Some(crate::keys::HostKey {
                private: "-----PRIVATE-----\n".into(),
                public: "ssh-ed25519 HOSTKEY\n".into(),
            }),
            ..guest()
        };
        let told = credentials(&spec, GuestBase::AsShipped);
        let files = tmpfiles(&told);
        let config: serde_json::Value =
            serde_json::from_str(&cloud_ignition(&spec).unwrap()).unwrap();
        let decode = |url: &str| {
            let text = url.strip_prefix("data:,").unwrap();
            let bytes = text.as_bytes();
            let mut out = Vec::new();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'%' {
                    out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap());
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            String::from_utf8(out).unwrap()
        };
        for file in config["storage"]["files"].as_array().unwrap() {
            let path = file["path"].as_str().unwrap();
            let contents = decode(file["contents"]["source"].as_str().unwrap());
            // The one thing a cloud host says that a VM here does not: that
            // it is one, for its idle power-off's week.
            if path == GUEST_CLOUD_FLAG {
                assert!(!files.contains_key(path), "a VM here is not a cloud host");
                continue;
            }
            let line = &files[path];
            if line.kind == "f+^" {
                assert_eq!(told[&line.argument].value, contents, "{path}");
            } else {
                // A data URL ends with exactly one newline; a hostname or
                // an empty linger file is said without one here.
                assert_eq!(line.argument.trim_end(), contents.trim_end(), "{path}");
            }
            let mode = file["mode"].as_u64().unwrap();
            assert_eq!(line.mode, format!("{mode:04o}"), "{path}");
        }
        for unit in config["systemd"]["units"].as_array().unwrap() {
            let name = unit["name"].as_str().unwrap();
            if let Some(contents) = unit["contents"].as_str() {
                assert_eq!(
                    files[&format!("/etc/systemd/system/{name}")].argument,
                    contents
                );
            }
            if unit["mask"] == serde_json::json!(true) {
                assert_eq!(
                    files[&format!("/etc/systemd/system/{name}")].argument,
                    "/dev/null"
                );
            }
            if unit["enabled"] == serde_json::json!(true) {
                assert!(
                    files
                        .keys()
                        .any(|path| path.starts_with("/etc/systemd/system/")
                            && path.contains(".wants/")
                            && path.ends_with(&format!("/{name}"))),
                    "{name} is not enabled by the credentials"
                );
            }
        }
        for link in config["storage"]["links"].as_array().unwrap() {
            let path = link["path"].as_str().unwrap();
            assert_eq!(files[path].argument, link["target"].as_str().unwrap());
        }
        for dir in config["storage"]["directories"].as_array().unwrap() {
            assert_eq!(files[dir["path"].as_str().unwrap()].kind, "d");
        }
    }

    /// The guest tuning lets systemd's vsock ssh through SELinux only where
    /// the module is missing, and the module is exactly what a session
    /// needs; and it grows the root filesystem first, idempotently.
    #[test]
    fn a_guest_gets_its_vsock_ssh_and_its_whole_disk() {
        let script = guest_tuning_script();
        let (name, cil) = GUEST_VSOCK_SSH_POLICY;
        assert!(
            script.contains(&format!("if ! semodule -l | grep -qx {name}")),
            "installed only when missing"
        );
        assert!(script.contains(cil));
        for rule in [
            "(allow init_t self (vsock_socket (listen accept)))",
            "(allow sshd_auth_t init_t (vsock_socket (getattr read write)))",
            "(allow sshd_session_t init_t (vsock_socket (getattr read write)))",
        ] {
            assert!(cil.lines().any(|line| line == rule), "{rule}");
        }
        assert_eq!(cil.lines().count(), 3, "exactly what a session needs");
        assert!(script.starts_with(GUEST_GROW_SCRIPT), "{script}");
        assert!(GUEST_GROW_SCRIPT.contains("growpart"));
        assert!(
            GUEST_GROW_SCRIPT.contains("[ $? -eq 1 ]"),
            "nothing to grow is not a failure"
        );
        assert!(GUEST_GROW_SCRIPT.contains("xfs_growfs"));
        // GRUB boots straight through, written only when it is not already
        // so, with /boot opened for the write and closed again.
        let (path, cfg) = GUEST_GRUB_USER_CFG;
        assert_eq!(path, "/boot/grub2/user.cfg");
        assert!(cfg.contains("set timeout=0") && cfg.contains("timeout_style=hidden"));
        assert!(script.contains(&format!("cmp -s - {path}")));
        let opened = script.find("mount -o remount,rw /boot").unwrap();
        let closed = script.find("mount -o remount,ro /boot").unwrap();
        assert!(opened < closed);
    }

    /// A guest not asked to be isolated carries no ruleset at all, rather
    /// than an empty one that reads like a policy.
    #[test]
    fn a_guest_not_asked_to_be_isolated_carries_no_ruleset() {
        let told = guest_credentials(&guest(), GuestBase::AsShipped).unwrap();
        assert!(told.iter().all(|c| !c.value.contains("nftables")));
        assert!(!cloud_ignition(&guest()).unwrap().contains("nftables"));
    }

    #[test]
    fn a_guest_with_no_key_is_refused() {
        let mut spec = guest();
        spec.ssh_public_key = "  ".into();
        for base in [GuestBase::Golden, GuestBase::AsShipped] {
            assert!(
                guest_credentials(&spec, base).is_err(),
                "the IDE could never reach that VM"
            );
        }
        assert!(cloud_ignition(&spec).is_err());
    }

    /// A data URL ends the text with one newline, whether or not the text
    /// brought its own — a key file with two trailing newlines is still a
    /// key file, but a hostname with none is not a hostname.
    #[test]
    fn a_data_url_ends_with_exactly_one_newline() {
        assert!(data_url("host").ends_with("host%0A"));
        assert!(data_url("key\n").ends_with("key%0A"));
        assert!(!data_url("key\n").ends_with("%0A%0A"));
    }

    /// Names are the prefix and six characters of entropy — never a
    /// counter — and two draws differ.
    #[test]
    fn vm_names_carry_the_workspace_and_entropy_not_a_counter() {
        let root = Path::new("/work/proj");
        let prefix = vm_prefix(root);
        assert!(prefix.starts_with("taste-"));
        assert!(prefix.ends_with('-'));
        let a = mint_vm_name(root).unwrap();
        let b = mint_vm_name(root).unwrap();
        assert!(a.starts_with(&prefix) && b.starts_with(&prefix));
        assert_eq!(a.len(), prefix.len() + NAME_ENTROPY);
        assert!(a[prefix.len()..]
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()));
        assert_ne!(a, b);
        // A VM's name is also a valid hostname, unit name, and podman
        // connection name: no whitespace, no dots to confuse a resolver.
        assert!(!a.contains(|c: char| c.is_whitespace() || c == '.'));
    }

    /// A VM's facts are its record's size and what was measured of it.
    #[test]
    fn facts_are_the_record_and_the_measure() {
        let made = MachineRecord {
            vcpus: 12,
            ..record()
        };
        let facts = VmFacts::of_record(&made, true, 64, Some(3 * 1024 * 1024 * 1024));
        assert!(facts.running);
        assert_eq!(facts.cpus, 12);
        assert_eq!(facts.memory_mib, 10240);
        let summary = facts.summary();
        assert!(
            summary.contains("running") && summary.contains("12 vCPU"),
            "{summary}"
        );
        assert!(summary.contains("10.0 GiB committed"), "{summary}");
        assert!(summary.contains("3.0 GiB on disk of 64 GiB"), "{summary}");
        let stopped = VmFacts::of_record(&made, false, 64, None);
        assert!(!stopped.running);
        assert!(stopped.summary().contains("unmeasured"));
    }

    /// Checkouts in a guest are core's, keyed by workspace, and at the same
    /// path in every VM of the pool.
    #[test]
    fn guest_checkouts_are_under_cores_home_and_keyed() {
        let root = Path::new("/work/proj");
        let dir = guest_workspace_dir(root);
        assert!(
            dir.starts_with("/var/home/core/taste/"),
            "{}",
            dir.display()
        );
        let env = taste_core::environment::EnvironmentId::parse("i-0001").unwrap();
        assert_eq!(guest_checkout_path(root, &env), dir.join("i-0001"));
        assert_ne!(guest_workspace_dir(Path::new("/work/other")), dir);
    }

    #[test]
    fn unit_states_are_the_two_the_ide_acts_on_and_the_rest() {
        assert_eq!(VmState::of_unit("active\n"), VmState::Running);
        assert_eq!(VmState::of_unit("activating"), VmState::Running);
        assert_eq!(VmState::of_unit("inactive"), VmState::ShutOff);
        assert_eq!(VmState::of_unit("failed"), VmState::ShutOff);
        assert_eq!(
            VmState::of_unit("deactivating"),
            VmState::Other("in shutdown".into())
        );
        assert_eq!(
            VmState::of_unit("maintenance"),
            VmState::Other("maintenance".into())
        );
        // A frozen unit is up and paused, whatever its freezer says after
        // the dash; a stopped one is stopped, frozen or not.
        assert_eq!(
            VmState::of_unit_freezer("active", "running"),
            VmState::Running
        );
        assert_eq!(VmState::of_unit_freezer("active", ""), VmState::Running);
        assert_eq!(
            VmState::of_unit_freezer("active", "thawing"),
            VmState::Running
        );
        for frozen in ["frozen", "freezing", "frozen-by-parent\n"] {
            assert_eq!(
                VmState::of_unit_freezer("active", frozen),
                VmState::Paused,
                "{frozen}"
            );
        }
        assert_eq!(
            VmState::of_unit_freezer("inactive", "frozen"),
            VmState::ShutOff
        );
        assert!(VmState::Paused.is_up() && VmState::Running.is_up());
        assert!(!VmState::ShutOff.is_up());
    }

    /// The connection is the VM's name, and the URI the socket its forward
    /// keeps here; a cloud host's is ssh through its tunnel, as core, to the
    /// guest's rootless socket. Its record is beside its disk, a builder's
    /// beside the builder's.
    #[test]
    fn a_vm_is_reached_as_core_through_its_forward() {
        let vm = Vm {
            domain: "taste-799f-k7m2qx".into(),
            ssh: SshAddr::Vsock(40022),
            workspace_root: "/work/proj".into(),
            state: VmState::ShutOff,
            cloud: None,
        };
        assert_eq!(vm.connection(), "taste-799f-k7m2qx");
        assert_eq!(
            vm.podman_uri(),
            format!(
                "unix://{}",
                podman_socket_path("taste-799f-k7m2qx").display()
            )
        );
        let tunnelled = Vm {
            ssh: SshAddr::Loopback(40022),
            ..vm.clone()
        };
        assert_eq!(
            tunnelled.podman_uri(),
            "ssh://core@127.0.0.1:40022/run/user/1000/podman/podman.sock"
        );
        assert!(vm
            .disk_path()
            .ends_with("guests/machines/taste-799f-k7m2qx.qcow2"));
        assert_eq!(
            vm.record_path(),
            disks_dir().join("taste-799f-k7m2qx.machine.json")
        );
        assert!(vm
            .credentials_dir()
            .ends_with("guest/taste-799f-k7m2qx.credentials"));
        let builder = Vm {
            domain: format!("{}abc123", crate::golden::BUILDER_PREFIX),
            ..vm
        };
        assert!(builder
            .record_path()
            .starts_with(crate::golden::builder_dir()));
    }
}
