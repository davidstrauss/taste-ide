//! **VM provisioners: where virtual machines come from.**
//!
//! A provisioner makes a VM and hands back a podman connection; everything
//! downstream — lifecycle, builds, the environment channel, `ide_exec`,
//! relocation — takes that connection and is otherwise unchanged
//! (docs/ENVIRONMENTS.md → "VM provisioners"). This module is the first
//! implementation, a **user-session libvirt** on the machine the IDE is
//! running on: the two documents every provisioner has to produce whatever
//! it provisions into — what the machine IS ([`domain_xml`]) and what the
//! guest is told when it boots ([`guest_credentials`]) — and the lifecycle
//! that turns them into a running guest with a registered connection
//! ([`LibvirtSession`]).
//!
//! # A pool per workspace, named with entropy
//!
//! A workspace does not have *a* VM; it has as many as its environments
//! need, placed by capacity, because a few small VMs are easier to obtain
//! than one large one and some capacity does not scale linearly (David,
//! 2026-09-20). What keeps them a pool rather than a crowd is the name:
//! every domain is `taste-<workspace-key>-<slug>`, so [`domain_prefix`]
//! enumerates a workspace's VMs from libvirt itself and nothing has to be
//! remembered about them. The slug is six random characters from the same
//! draw as environment ids — never a counter, which would promise an ordering and
//! a reuse that nothing here keeps.
//!
//! One VM serves one workspace. That is clause 5 of the standard — other
//! projects the user has open — and it is why the pool is per workspace
//! rather than per user.
//!
//! # Through `virsh`, not a native binding
//!
//! The same choice podman gets, for the same reasons. `virsh` is a
//! documented public CLI, which is what this project's rules say to use;
//! linking `libvirt` would be a native dependency for the Flatpak to carry
//! into a sandbox that already reaches host tools through
//! `flatpak-spawn --host`; and the shelling-out pattern is the one every
//! other host command here already follows.
//!
//! # `qemu:///session`, never `qemu:///system`
//!
//! Rootless throughout. The session connection needs no root anywhere,
//! `/dev/kvm` is world-accessible on the hosts this targets, and the things
//! the system connection would add — a NAT bridge, PCI passthrough,
//! macvtap — are all things a VM full of untrusted project code should not
//! have. What the session gives up is privileged networking, which is not a
//! loss here: user-mode networking (passt) is what the IDE wants, and the
//! one door through it is the inbound ssh forward the IDE itself asks for.
//!
//! # Rootless podman in the guest, as `core`
//!
//! The guest runs podman rootless as its `core` user (uid 1000) — the shape
//! the substrate spike measured and the one `podman machine` uses — so the
//! supervisor's `--userns=keep-id` mapping and everything else it does with
//! a checkout's ownership are unchanged when the checkout is over there.
//! Its credentials arrange it: `core` lingers, and the user `podman.socket`
//! is enabled, which is the socket `podman --connection` over ssh talks to.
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
//! The ssh port a VM listens on is in the domain XML, as the passt
//! `<portForward>`, and it is read back from `virsh dumpxml` rather than
//! kept in a second file that could disagree. The workspace a VM belongs to
//! is in its `<metadata>`, for the same reason: a domain that libvirt has
//! and the IDE has forgotten is still attributable.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use taste_core::podman::{host_argv, PodmanTarget};

use crate::keys::{HostKey, Keys};
use crate::sizing::Sizing;

/// The libvirt connection this project provisions into.
pub const SESSION_URI: &str = "qemu:///session";

/// The guest's user: Fedora CoreOS's default, uid 1000, and the one that
/// owns every checkout in the VM.
pub const GUEST_USER: &str = "core";
/// Where rootless podman's API socket is for that user, which is the far
/// end of every `podman --connection` the IDE makes.
pub const GUEST_PODMAN_SOCKET: &str = "/run/user/1000/podman/podman.sock";
/// The XML namespace the IDE's own metadata rides under in a domain.
pub const METADATA_NS: &str = "https://taste-ide.dev/xmlns/vm/1";
/// Characters of entropy in a domain name's slug.
pub const NAME_ENTROPY: usize = 6;
/// How long a VM found "in shutdown" is given to finish stopping before
/// the ladder gives up on it.
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(90);

/// How long a guest gets from `start` to a podman that answers over ssh.
/// A first boot grows its root filesystem before sshd is up, and podman's
/// user socket comes after login.
pub const READY_TIMEOUT: Duration = Duration::from_secs(240);

/// `taste-<workspace-key>-` — what every VM of a workspace is named under.
pub fn domain_prefix(workspace_root: &Path) -> String {
    format!(
        "taste-{}-",
        taste_core::environment::workspace_key(workspace_root)
    )
}

/// A fresh domain name for a workspace: its prefix and [`NAME_ENTROPY`]
/// random characters.
pub fn mint_domain_name(workspace_root: &Path) -> Result<String> {
    Ok(format!(
        "{}{}",
        domain_prefix(workspace_root),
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

/// The size a VM's disk stays under until the VM first boots: a qcow2
/// overlay as `qemu-img create` makes it is a few hundred KiB, and a first
/// boot writes hundreds of MiB.
const NEVER_BOOTED: u64 = 16 * 1024 * 1024;

/// Where the VMs' disks live: `$XDG_DATA_HOME/taste-ide/guests/machines`,
/// beside the base images they overlay. Data, not state: a disk is derived
/// and disposable, the way every VM is.
pub fn disks_dir() -> PathBuf {
    crate::guest::images_dir().join("machines")
}

/// Everything a domain needs to be defined. Sizing is the caller's
/// ([`crate::sizing`]): this module builds what it is told to build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainSpec {
    /// libvirt domain name; see [`mint_domain_name`].
    pub name: String,
    pub vcpus: u32,
    pub memory_mib: u64,
    /// The qcow2 this boots — an overlay on the pinned guest image
    /// (`crate::guest`), never the pinned file itself, which is a base
    /// shared by every machine.
    pub disk: String,
    /// What the guest is told at boot, and how ([`GuestBoot`]).
    pub boot: GuestBoot,
    /// The loopback port on the host that passt forwards to the guest's
    /// sshd. The one inbound door.
    pub ssh_port: u16,
    /// The workspace this VM serves, recorded in the domain's metadata.
    pub workspace_root: String,
    /// Where the guest's serial console is written. A guest that fails to
    /// come up is read here rather than guessed at.
    pub serial_log: String,
}

/// What a guest is told when it boots: systemd system credentials
/// ([`guest_credentials`]), placed for libvirt by whether they are secret
/// ([`GuestBoot::place`]).
///
/// libvirt has two ways in, and each is right for half of them. **SMBIOS
/// type 11 OEM strings** take any credential name, which the drop-ins and
/// extra units need — `fw_cfg` names are 55 bytes, 28 of them left after
/// `opt/io.systemd.credentials/`, and `systemd.unit-dropin.multi-user.
/// target~taste` is 43 — but libvirt has them only inline, so they go on
/// qemu's command line, and a value there is readable by every user of
/// this host in `/proc`. **`fw_cfg` files** are read from a file `0600`,
/// so the one secret, the guest's private host key, goes there under a
/// short name. Neither is Ignition, which no VM on this machine is given.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuestBoot {
    /// `(name, value)`, each an OEM string
    /// `io.systemd.credential.binary:<name>=<base64 of value>`, which
    /// systemd imports at boot with no unit of ours.
    pub strings: Vec<(String, String)>,
    /// `(name, file)`, each read as `opt/io.systemd.credentials/<name>`.
    pub files: Vec<(String, String)>,
}

impl GuestBoot {
    /// `credentials` placed: the secret ones written `0600` into `dir`, a
    /// file each, and the rest kept as strings.
    pub fn place(credentials: Vec<Credential>, dir: &Path) -> Result<Self> {
        let mut boot = GuestBoot::default();
        for credential in credentials {
            if credential.secret {
                let file = dir.join(&credential.name);
                write_private(&file, &credential.value)?;
                boot.files
                    .push((credential.name, file.display().to_string()));
            } else {
                boot.strings.push((credential.name, credential.value));
            }
        }
        Ok(boot)
    }
}

/// The longest credential name `fw_cfg` carries: its names are 55 bytes,
/// and `opt/io.systemd.credentials/` takes 27 of them.
const FW_CFG_CREDENTIAL_NAME_MAX: usize = 55 - "opt/io.systemd.credentials/".len();

/// Whether `name` is one a credential can have: systemd's own rule (a file
/// name, printable, no `:`) narrowed to what needs no quoting anywhere it
/// travels — an XML attribute, an OEM string, a tmpfiles line — and kept
/// to a length a person can read.
pub fn credential_name_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-~@".contains(&b))
}

/// The guest's balloon, there to give memory back rather than to take
/// it: never inflated, it carries **free page reporting**, the guest
/// telling qemu which of its pages are free so qemu drops them from its
/// resident set. Without it a VM's RSS climbed to its configured memory
/// and stayed there — a guest using 1.2 GiB held 6.3 GiB of the host's
/// (2026-10-26) — because nothing the guest frees ever reached the host.
/// Page cache is not free, so the guest also reclaims what of it has gone
/// cold ([`GUEST_RECLAIM_SCRIPT`]); between the two a throwaway guest
/// holding 2.6 GiB after a large read went to 764 MiB, under the 829 it
/// booted at (2026-10-26). The configured memory stays the ceiling, and
/// placement still counts it whole (`crate::sizing`): a guest can grow
/// back into it at any moment. Written into a VM made before it at its
/// next boot ([`LibvirtSession::start`]).
pub const GUEST_BALLOON: &str = "<memballoon model='virtio' freePageReporting='on'/>";

/// The libvirt domain XML for a spec.
///
/// Three things in here are load-bearing and easy to lose:
///
/// - **`<sysinfo>`** is how Fedora CoreOS is configured: systemd system
///   credentials, as SMBIOS OEM strings and, for the secret, a `fw_cfg`
///   file ([`GuestBoot`]). There is no cloud-init, no Ignition, and no
///   image customisation step.
/// - **`<interface type='user'>` with the passt backend** puts the network
///   stack in a host process rather than in the guest.
/// - **`<portForward>`** is the only way in: host loopback to the guest's
///   port 22. It is inbound forwarding and says nothing about egress —
///   see [`GuestSpec::deny_private_networks`] for where that lives.
pub fn domain_xml(spec: &DomainSpec) -> Result<String> {
    use base64::Engine as _;
    if spec.name.is_empty() || spec.name.contains(|c: char| c.is_whitespace()) {
        bail!(
            "a domain name may not be empty or contain whitespace: {:?}",
            spec.name
        );
    }
    if spec.vcpus == 0 || spec.memory_mib == 0 {
        bail!("a domain needs at least one vcpu and some memory");
    }
    if spec.ssh_port < 1024 {
        bail!(
            "the ssh forward must be an unprivileged port, not {}",
            spec.ssh_port
        );
    }
    for (name, _) in &spec.boot.strings {
        if !credential_name_valid(name) {
            bail!("{name:?} cannot be a credential's name");
        }
    }
    for (name, _) in &spec.boot.files {
        if !credential_name_valid(name) || name.len() > FW_CFG_CREDENTIAL_NAME_MAX {
            bail!("{name:?} cannot be a credential's name in fw_cfg");
        }
    }
    let mut xml = String::new();
    let name = escape(&spec.name);
    let disk = escape(&spec.disk);
    let workspace = escape(&spec.workspace_root);
    let serial_log = escape(&spec.serial_log);
    writeln!(xml, "<domain type='kvm'>")?;
    writeln!(xml, "  <name>{name}</name>")?;
    writeln!(xml, "  <title>taste-ide: {workspace}</title>")?;
    // Whose VM this is, in the domain itself, so a VM libvirt has and the
    // IDE has forgotten is still attributable to a workspace.
    writeln!(xml, "  <metadata>")?;
    writeln!(xml, "    <taste:vm xmlns:taste='{METADATA_NS}'>")?;
    writeln!(xml, "      <taste:workspace>{workspace}</taste:workspace>")?;
    writeln!(xml, "    </taste:vm>")?;
    writeln!(xml, "  </metadata>")?;
    writeln!(xml, "  <memory unit='MiB'>{}</memory>", spec.memory_mib)?;
    // No ballooning down: qemu never returns page cache it has grown into,
    // so the configured memory IS the commitment. Saying so here rather
    // than discovering it as a ratchet later.
    writeln!(
        xml,
        "  <currentMemory unit='MiB'>{}</currentMemory>",
        spec.memory_mib
    )?;
    writeln!(xml, "  <vcpu placement='static'>{}</vcpu>", spec.vcpus)?;
    writeln!(xml, "  <os>")?;
    writeln!(
        xml,
        "    <type arch='{}' machine='q35'>hvm</type>",
        std::env::consts::ARCH
    )?;
    writeln!(xml, "    <boot dev='hd'/>")?;
    // The SMBIOS tables from the <sysinfo> below, which is what puts its
    // OEM strings in front of the guest; libvirt passes none otherwise.
    if !spec.boot.strings.is_empty() {
        writeln!(xml, "    <smbios mode='sysinfo'/>")?;
    }
    writeln!(xml, "  </os>")?;
    // What the guest is told: its credentials, each base64 so nothing in a
    // value needs quoting in XML or on qemu's command line (whose OEM
    // strings split at a comma). libvirt puts them all in one argument.
    if !spec.boot.strings.is_empty() {
        writeln!(xml, "  <sysinfo type='smbios'>")?;
        writeln!(xml, "    <oemStrings>")?;
        for (name, value) in &spec.boot.strings {
            writeln!(
                xml,
                "      <entry>io.systemd.credential.binary:{name}={}</entry>",
                base64::engine::general_purpose::STANDARD.encode(value)
            )?;
        }
        writeln!(xml, "    </oemStrings>")?;
        writeln!(xml, "  </sysinfo>")?;
    }
    if !spec.boot.files.is_empty() {
        writeln!(xml, "  <sysinfo type='fwcfg'>")?;
        for (name, file) in &spec.boot.files {
            writeln!(
                xml,
                "    <entry name='opt/io.systemd.credentials/{name}' file='{}'/>",
                escape(file)
            )?;
        }
        writeln!(xml, "  </sysinfo>")?;
    }
    writeln!(xml, "  <features>")?;
    writeln!(xml, "    <acpi/>")?;
    writeln!(xml, "    <apic/>")?;
    writeln!(xml, "  </features>")?;
    // Host CPU passthrough, which is also what makes nested virtualisation
    // available inside the guest — the per-build microVM tier wants it.
    writeln!(xml, "  <cpu mode='host-passthrough' check='none'/>")?;
    writeln!(xml, "  <devices>")?;
    writeln!(xml, "    <disk type='file' device='disk'>")?;
    writeln!(
        xml,
        "      <driver name='qemu' type='qcow2' discard='unmap'/>"
    )?;
    writeln!(xml, "      <source file='{disk}'/>")?;
    writeln!(xml, "      <target dev='vda' bus='virtio'/>")?;
    writeln!(xml, "    </disk>")?;
    writeln!(xml, "    <interface type='user'>")?;
    writeln!(xml, "      <backend type='passt'/>")?;
    writeln!(xml, "      <model type='virtio'/>")?;
    // The one inbound door: host loopback → guest sshd. Loopback only, so
    // nothing else on the user's network can reach the VM.
    writeln!(xml, "      <portForward proto='tcp' address='127.0.0.1'>")?;
    writeln!(xml, "        <range start='{}' to='22'/>", spec.ssh_port)?;
    writeln!(xml, "      </portForward>")?;
    writeln!(xml, "    </interface>")?;
    // The serial console to a file, so a guest that fails to come up can be
    // read after the fact. Fedora CoreOS puts its console on ttyS0.
    writeln!(xml, "    <serial type='file'>")?;
    writeln!(xml, "      <source path='{serial_log}' append='off'/>")?;
    writeln!(xml, "      <target port='0'/>")?;
    writeln!(xml, "    </serial>")?;
    writeln!(
        xml,
        "    <rng model='virtio'><backend model='random'>/dev/urandom</backend></rng>"
    )?;
    writeln!(xml, "    {GUEST_BALLOON}")?;
    writeln!(xml, "    {GUEST_VSOCK}")?;
    writeln!(xml, "  </devices>")?;
    writeln!(xml, "</domain>")?;
    Ok(xml)
}

/// The networks a guest may not reach: RFC1918 and link-local.
///
/// A random VM on the internet cannot reach the user's router, NAS or
/// printer. A VM on their laptop can, and that is the one place the
/// standard this design is held to leaks (docs/ENVIRONMENTS.md →
/// "Isolation").
pub const PRIVATE_NETWORKS: [&str; 4] = [
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
];
/// The IPv6 half of the same.
pub const PRIVATE_NETWORKS_V6: [&str; 2] = ["fc00::/7", "fe80::/10"];

/// What the guest is, on first boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestSpec {
    /// The public half of the key the IDE will reach this VM with. The
    /// private half never leaves the host, and the VM never holds a
    /// credential of the user's — that is the boundary this whole design
    /// defends.
    pub ssh_public_key: String,
    /// The guest's hostname, which is the domain name.
    pub hostname: String,
    /// Refuse traffic to the user's own network.
    ///
    /// **Enforced in the guest, and that limit is worth stating plainly.**
    /// The right place is the host, outside the VM, where a compromised
    /// guest cannot reach it — and there is no way to say it there:
    /// libvirt's passt `<backend>` accepts `type`, `tap`, `vhost`,
    /// `logFile`, `hostname` and `fqdn`, and nothing about egress (read off
    /// libvirt 12.0.0's own schema, not assumed), passt has no CIDR filter,
    /// and a host firewall rule would need root, which this design has
    /// nowhere.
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
/// [`LibvirtSession::tune_guest_shutdown`] into one that predates them.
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
/// [`LibvirtSession::tune_guest_shutdown`] — and applied at once — into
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
/// bring-up ([`LibvirtSession::tune_guest_shutdown`]), sshd reloaded.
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
/// ([`LibvirtSession::tune_guest_shutdown`]), the service restarted then
/// — before the IDE has anything attached to it — since it reads the
/// score once, when it starts.
pub const GUEST_PODMAN_OOM: (&str, &str) = (
    "/etc/systemd/user/podman.service.d/10-taste-oom.conf",
    "[Service]\nOOMScoreAdjust=1000\n",
);

/// The guest's dead man's switch: a timer that powers the VM off once no
/// ssh session has been established for a while. The IDE holds one for
/// as long as it lives — the keeper's `podman exec` rides it — so the
/// connection is the liveness signal, and a window that ended without
/// running its close handler (a crash, a kill, a logout) still costs the
/// host its VM's memory for minutes rather than for good (David,
/// 2026-09-22: "How can we ensure the VMs shut down when closing the
/// IDE"). Written by a new VM's credentials, and into one that predates it
/// at bring-up ([`LibvirtSession::tune_guest_shutdown`]).
pub const GUEST_IDLE_OFF_SCRIPT_PATH: &str = "/usr/local/bin/taste-idle-off";
pub const GUEST_IDLE_OFF_SCRIPT: &str = r#"#!/bin/sh
# Power off when no ssh session has been established for a while: the IDE
# that made this VM keeps one open for as long as it runs. Written by the
# IDE (taste_devcontainer::provision); a change here is a change there.
state=/run/taste-idle-since
if ss -Htn state established '( sport = :22 )' | grep -q .; then
    rm -f "$state"
    exit 0
fi
now=$(date +%s)
if [ ! -f "$state" ]; then
    echo "$now" > "$state"
    exit 0
fi
since=$(cat "$state")
if [ $((now - since)) -ge 300 ]; then
    logger -t taste-idle-off "no ssh session for five minutes; powering off"
    systemctl poweroff
fi
"#;
pub const GUEST_IDLE_OFF_SERVICE: &str = "[Unit]\nDescription=Power off when the IDE has been gone a while\n\n[Service]\nType=oneshot\nExecStart=/usr/local/bin/taste-idle-off\n";
pub const GUEST_IDLE_OFF_TIMER: &str = "[Unit]\nDescription=Check every minute whether the IDE is still here\n\n[Timer]\nOnBootSec=5min\nOnUnitActiveSec=1min\n\n[Install]\nWantedBy=timers.target\n";

/// The other half of [`GUEST_BALLOON`]: page cache the guest has not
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
/// bring-up ([`LibvirtSession::tune_guest_shutdown`]).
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
/// the host only when it is trimmed — the disk passes discards through
/// (`discard='unmap'`), but Fedora's own `fstrim.timer` is weekly, and a
/// VM that had written 53 GiB still held 51 of them (2026-10-26). The
/// collecting is `build-aux/prune-images.sh`, the same file, run as
/// `core` — one policy, by reachability, for the host's podman and a
/// VM's — with its untagged images older than an hour, which no build
/// still running can want. The trim waits half a minute after the collect:
/// XFS will not discard an extent freed since its last log checkpoint, and
/// a trim straight after a delete handed back 121 MiB of a gibibyte where
/// one ten seconds later handed back all of it (2026-10-26); thirty is the
/// interval XFS checkpoints on. Every six hours, and ten minutes after
/// boot.
pub const GUEST_PRUNE_SCRIPT_PATH: &str = "/usr/local/bin/taste-prune-images";
pub const GUEST_PRUNE_SCRIPT: &str = include_str!("../../../build-aux/prune-images.sh");
pub const GUEST_TIDY_SERVICE: &str = "[Unit]\nDescription=Collect stale images and hand freed disk back to the host\n\n[Service]\nType=oneshot\nNice=19\nIOSchedulingClass=idle\nExecStart=-runuser -u core -- env XDG_RUNTIME_DIR=/run/user/1000 /usr/local/bin/taste-prune-images --apply --dangling\nExecStart=sync\nExecStart=sleep 30\nExecStart=fstrim --all --quiet-unsupported\n";
pub const GUEST_TIDY_TIMER: &str = "[Unit]\nDescription=Tidy the guest's images and disk every six hours\n\n[Timer]\nOnBootSec=10min\nOnUnitActiveSec=6h\n\n[Install]\nWantedBy=timers.target\n";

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

/// How long a closed window's VM keeps running before its shutdown is
/// sent: a relaunch inside this cancels it and finds the VM up
/// (`LibvirtSession::shutdown_deferred`, `cancel_deferred_shutdown`),
/// where before it found the VM half-way down and waited for the whole
/// shutdown and the boot after it.
pub const CLOSE_SHUTDOWN_GRACE: Duration = Duration::from_secs(120);

/// A cloud host's Ignition config, handed to Compute Engine as the
/// instance's `user-data` (`crate::cloud`). The one guest still configured
/// by Ignition, because a cloud instance has no credential channel this
/// release of Fedora CoreOS reads: no SMBIOS strings a project can set, and
/// no `fw_cfg`. It says what [`guest_credentials`] says to a VM on this
/// machine, and a test holds the two to the same files.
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
            "path": "/etc/sysconfig/nftables.conf",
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
    ]) {
        files.push(serde_json::json!({
            "path": path,
            "mode": 420,
            "overwrite": true,
            "contents": { "source": data_url(contents) },
        }));
    }
    // ...and stops on its own when the IDE is gone (`GUEST_IDLE_OFF_*`).
    files.push(serde_json::json!({
        "path": GUEST_IDLE_OFF_SCRIPT_PATH,
        "mode": 493,
        "overwrite": true,
        "contents": { "source": data_url(GUEST_IDLE_OFF_SCRIPT) },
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
    /// credentials say.
    Golden,
    /// Fedora CoreOS as it ships: the VM a golden base is prepared in, and
    /// a VM whose release has no golden base. Told everything.
    AsShipped,
}

/// A systemd system credential: a name one of systemd's own units reads,
/// and its value. A `secret` one is kept off every command line
/// ([`GuestBoot`]).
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
/// rest because it is the one secret, named short enough for `fw_cfg`, and
/// in the `tmpfiles.` namespace `systemd-tmpfiles-setup.service` imports,
/// so a `^` line in `tmpfiles.extra` writes it where sshd reads it.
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
/// podman's out-of-memory score, the egress ruleset when asked for, the
/// scripts, the IDE's units, the preset that keeps them enabled, and the
/// vsock policy.
fn guest_files(spec: &GuestSpec) -> Vec<(String, u32, String)> {
    let mut files: Vec<(String, u32, String)> = GUEST_STOP_DROPINS
        .into_iter()
        .chain([GUEST_INOTIFY_SYSCTL, GUEST_SSHD_CONF, GUEST_PODMAN_OOM])
        .map(|(path, contents)| (path.to_string(), 0o644, contents.to_string()))
        .collect();
    if spec.deny_private_networks {
        files.push((
            "/etc/sysconfig/nftables.conf".into(),
            0o644,
            egress_ruleset(spec.metadata_server),
        ));
    }
    for (path, contents) in [
        (GUEST_IDLE_OFF_SCRIPT_PATH, GUEST_IDLE_OFF_SCRIPT),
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
/// travel through libvirt ([`GuestBoot`]); under systemd-vmspawn they are
/// its `--load-credential`s (docs/spikes/vmspawn.md); and systemd's IMDS
/// support (`systemd-imds-import.service`, systemd 261) imports a cloud
/// instance's userdata `systemd.credentials` the same way. Who the VM is:
///
/// - `system.hostname`: PID 1 sets the hostname from it at the earliest
///   point. A transient name alone lost to DHCP a minute in, and DHCP
///   through passt carries the host's own hostname, so the same name is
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
/// container in it, and written as one set per family so a reader can see
/// at a glance that nothing is missing.
fn egress_ruleset(metadata_server: bool) -> String {
    let v4 = PRIVATE_NETWORKS.join(", ");
    let v6 = PRIVATE_NETWORKS_V6.join(", ");
    // `ct state established,related accept` first, and it is load-bearing:
    // passt gives the guest the host's own LAN address and sources every
    // connection it forwards in — the IDE's ssh among them — from the
    // LAN-side gateway. Without it the guest's replies to the IDE's own
    // connection were rejected by the rule below, the TCP handshake
    // completed on the host side and the SSH banner never came, and the
    // first real boot sat at "defined" until the deadline (2026-09-21).
    // What the rule then denies is exactly what it should: connections the
    // guest INITIATES to the user's network — with one exception, DNS.
    // passt maps the host's loopback resolver to the guest's LAN gateway
    // address and intercepts what the guest sends there on port 53, so
    // the guest's every lookup is a new connection to a 192.168 address
    // that never actually reaches the LAN. Without the exception nothing
    // in the guest resolved a name, and `podman pull` failed on the first
    // real boot (2026-09-21, confirmed by inserting the rule live). What
    // it lets through to a LAN host that is not the gateway is a DNS
    // query, and no more.
    // A cloud guest leases its address from the metadata server and keeps
    // its clock by it; a lease that cannot be renewed is a guest that
    // drops off its network a day later.
    let metadata = if metadata_server {
        "\t\tip daddr 169.254.169.254 udp dport { 67, 123 } accept\n"
    } else {
        ""
    };
    format!(
        "#!/usr/sbin/nft -f\n\
         # Written by taste-ide. The internet is allowed; the machine this\n\
         # VM runs on, and everything else on its network, is not — except\n\
         # in reply to a connection the machine opened to this VM, and for\n\
         # DNS, which passt answers from the host's resolver at the gateway\n\
         # address.\n\
         table inet taste_egress {{\n\
         \tchain output {{\n\
         \t\ttype filter hook output priority 0; policy accept;\n\
         \t\tct state established,related accept\n\
         \t\tmeta l4proto {{ tcp, udp }} th dport 53 accept\n\
         {metadata}\
         \t\tip daddr {{ {v4} }} reject\n\
         \t\tip6 daddr {{ {v6} }} reject\n\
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

/// XML text escaping. Small and explicit: a domain name or a path with an
/// ampersand in it would otherwise produce XML libvirt rejects, and the
/// failure would be a parse error about a file nobody wrote by hand.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\'' => out.push_str("&apos;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
    out
}

/// A domain's XML with [`GUEST_BALLOON`] in place of the no-balloon a VM
/// was made with before it, or `None` when there is nothing to swap —
/// it has the balloon already, or a device the IDE did not write.
/// The guest's vsock device, a CID chosen by libvirt: the guest's systemd
/// serves ssh on it (`sshd-vsock.socket`, from `systemd-ssh-generator`),
/// which is the way in once VMs run under systemd-vmspawn rather than
/// libvirt (docs/spikes/vmspawn.md). Given to libvirt's domains first, so
/// that door is proved in the VMs people use before the host side moves.
pub const GUEST_VSOCK: &str = "<vsock model='virtio'><cid auto='yes'/></vsock>";

/// What Fedora CoreOS 45's SELinux policy (`selinux-policy-44.6`, older
/// than its systemd 262) refuses, silently, to systemd's vsock ssh: PID 1
/// listening on and accepting from its vsock socket, and sshd's two
/// processes using the connection handed to them. Exactly what a real
/// session needed with dontaudit off and nothing more
/// (docs/spikes/vmspawn.md, finding 5). Installed at a new VM's first boot
/// by its credentials ([`guest_vsock_policy_unit`]), so the golden base has
/// it, and into a VM that predates them by the guest tuning.
pub const GUEST_VSOCK_SSH_POLICY: (&str, &str) = (
    "taste_vsock_ssh",
    "(allow init_t self (vsock_socket (listen accept)))\n\
     (allow sshd_auth_t init_t (vsock_socket (getattr read write)))\n\
     (allow sshd_session_t init_t (vsock_socket (getattr read write)))\n",
);

/// A domain's XML with [`GUEST_VSOCK`] added, for one made before it;
/// `None` when it has a vsock device already.
pub fn with_vsock(xml: &str) -> Option<String> {
    if xml.contains("<vsock") {
        return None;
    }
    let at = xml.rfind("</devices>")?;
    Some(format!("{}  {GUEST_VSOCK}\n  {}", &xml[..at], &xml[at..]))
}

pub fn with_balloon(xml: &str) -> Option<String> {
    const NONE: &str = "<memballoon model='none'/>";
    xml.contains(NONE).then(|| xml.replace(NONE, GUEST_BALLOON))
}

/// The inverse, for what comes back out of `virsh dumpxml`.
fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&apos;", "'")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

// --- reading a domain back -------------------------------------------------

/// The ssh forward's host port, read off a domain's XML. The XML is the
/// record; there is no second copy of the port anywhere.
pub fn ssh_port_from_xml(xml: &str) -> Result<u16> {
    let forward = xml
        .find("<portForward")
        .context("the domain has no <portForward>; it is not one the IDE made")?;
    let range = xml[forward..]
        .find("<range")
        .map(|i| forward + i)
        .context("the <portForward> has no <range>")?;
    let start = attr(&xml[range..], "start").context("the <range> has no start")?;
    start
        .parse()
        .with_context(|| format!("the ssh forward's port is not a number: {start:?}"))
}

/// The disk a domain boots, from its `<disk>`'s `<source file=…>`.
pub fn disk_from_xml(xml: &str) -> Option<PathBuf> {
    let disk = xml.find("<disk")?;
    let source = disk + xml[disk..].find("<source")?;
    attr(&xml[source..], "file").map(|file| PathBuf::from(unescape(file)))
}

/// Whether a domain is THIS install's: its disk is in this install's
/// [`disks_dir`]. Every install of the IDE on a machine — the Flatpak, a
/// build run from a checkout — talks to the one user-session libvirt, and
/// the domains are named for the workspace's folder, so the name alone
/// cannot say whose a VM is; its ssh key, its credentials, and its
/// supervision lock are in the state of whichever install made it, and
/// another's cannot reach it. The disk is in that install's data
/// directory, and the domain records where (2026-10-06: the Flatpak, on
/// its first launch on a folder, started a build's VM for it and waited on
/// a key it did not have).
pub fn made_here(xml: &str) -> bool {
    disk_from_xml(xml).is_some_and(|disk| disk.starts_with(disks_dir()))
}

/// Which domains a listing covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Made {
    /// This install's, the only ones it may start, stop, or adopt.
    Here,
    /// Every install's, for what the host's memory is committed to.
    Anywhere,
}

/// The workspace a domain serves, from its metadata. `None` for a domain
/// without one — which is a domain the IDE did not make.
pub fn workspace_from_xml(xml: &str) -> Option<PathBuf> {
    // Tolerant of the prefix libvirt hands back: it may keep `taste:` or
    // rewrite it, and the element's local name is what matters.
    let open = xml.find("workspace>")?;
    let text_start = open + "workspace>".len();
    let text_end = text_start + xml[text_start..].find("</")?;
    let text = unescape(xml[text_start..text_end].trim());
    (!text.is_empty()).then(|| PathBuf::from(text))
}

/// `name='value'` or `name="value"` in an XML fragment.
fn attr<'a>(fragment: &'a str, name: &str) -> Option<&'a str> {
    let key = format!("{name}=");
    let at = fragment.find(&key)? + key.len();
    let quote = fragment[at..].chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let value_start = at + 1;
    let value_end = value_start + fragment[value_start..].find(quote)?;
    Some(&fragment[value_start..value_end])
}

/// What `virsh domstate` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainState {
    Running,
    ShutOff,
    /// paused, crashed, in shutdown, pmsuspended — states the IDE does not
    /// bring a VM up from by itself.
    Other(String),
}

impl DomainState {
    pub fn parse(text: &str) -> Self {
        match text.trim() {
            "running" => Self::Running,
            "shut off" => Self::ShutOff,
            other => Self::Other(other.to_string()),
        }
    }
}

/// What `virsh domstats` says about one VM, summed across its disks and
/// interfaces. `cpu_time_ns` is guest CPU time since boot; the byte
/// counts are cumulative; `rss_kib` is the resident set now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DomainStats {
    pub cpu_time_ns: u64,
    pub rss_kib: u64,
    pub read_bytes: u64,
    pub written_bytes: u64,
    pub received_bytes: u64,
    pub sent_bytes: u64,
}

/// `virsh domstats` output — `key=value` lines under a `Domain:` header —
/// as [`DomainStats`]. Keys this does not know are skipped, and a value
/// that does not parse counts as zero; a missing interface (passt reports
/// none) leaves the network at zero rather than failing the read.
pub fn parse_domstats(text: &str) -> DomainStats {
    let mut stats = DomainStats::default();
    for line in text.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        let value: u64 = value.trim().parse().unwrap_or(0);
        let parts: Vec<&str> = key.split('.').collect();
        match parts.as_slice() {
            ["cpu", "time"] => stats.cpu_time_ns = value,
            ["balloon", "rss"] => stats.rss_kib = value,
            ["block", _, "rd", "bytes"] => stats.read_bytes += value,
            ["block", _, "wr", "bytes"] => stats.written_bytes += value,
            ["net", _, "rx", "bytes"] => stats.received_bytes += value,
            ["net", _, "tx", "bytes"] => stats.sent_bytes += value,
            _ => {}
        }
    }
    stats
}

/// One VM the IDE made: under libvirt on this host, or in the project's
/// cloud ([`crate::cloud`]). Either is reached the same way — ssh on a
/// loopback port, which for a cloud host is the IAP tunnel's end — so
/// nothing above the pool has to know which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vm {
    /// The libvirt domain or the GCE instance — and the podman
    /// connection, one name for both.
    pub domain: String,
    pub ssh_port: u16,
    pub workspace_root: PathBuf,
    pub state: DomainState,
    /// Where a cloud host is; `None` for a VM on this host.
    pub cloud: Option<crate::cloud::CloudPlace>,
}

impl Vm {
    /// The podman connection this VM is reached through. It is the domain
    /// name: the substrate wants one word for a VM, and there is no reason
    /// to have two.
    pub fn connection(&self) -> &str {
        &self.domain
    }

    /// Whether this VM is a cloud host rather than one on this machine.
    pub fn is_cloud(&self) -> bool {
        self.cloud.is_some()
    }

    /// The URI `podman system connection add` is given.
    pub fn podman_uri(&self) -> String {
        format!(
            "ssh://{GUEST_USER}@127.0.0.1:{}{GUEST_PODMAN_SOCKET}",
            self.ssh_port
        )
    }

    pub fn disk_path(&self) -> PathBuf {
        disks_dir().join(format!("{}.qcow2", self.domain))
    }

    /// Where the guest release this VM was built from is recorded, beside
    /// its disk: a VM keeps that release for its whole life, and one
    /// behind the stream is flagged for its environments to migrate.
    pub fn release_path(&self) -> PathBuf {
        disks_dir().join(format!("{}.release", self.domain))
    }

    fn guest_dir(&self) -> PathBuf {
        Keys::for_workspace(&self.workspace_root)
            .dir()
            .to_path_buf()
    }

    /// Where a VM keeps the secret credentials it boots with
    /// ([`GuestBoot::place`]), one file each, as `fw_cfg` reads them.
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
/// Two of these are configuration read back from libvirt and one is the
/// disk's allocation on the host, and they are kept apart on purpose: the
/// memory number is what the host must be able to *give* (the guest hands
/// back what it frees, [`GUEST_BALLOON`], and can take it again at any
/// moment), while the disk number is what the VM has *taken so far* of a
/// sparse ceiling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmFacts {
    pub running: bool,
    pub cpus: u64,
    /// Configured memory. Per the spike this is also the host RSS ceiling,
    /// which is why it is reported as a commitment.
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
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

/// `virsh dominfo`, parsed. The fields are libvirt's documented output,
/// and a field that is missing falls back to the sizing that would have
/// been asked for, so a VM that cannot be described is still a row and not
/// a panic.
pub fn facts_from_dominfo(
    info: &str,
    disk_ceiling_gib: u64,
    host_storage_bytes: Option<u64>,
) -> VmFacts {
    let field = |name: &str| -> Option<String> {
        info.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == name).then(|| value.trim().to_string())
        })
    };
    let number = |name: &str| -> Option<u64> {
        field(name).and_then(|v| v.split_whitespace().next()?.parse().ok())
    };
    let sizing = Sizing::for_host();
    VmFacts {
        running: field("State").is_some_and(|s| s == "running"),
        cpus: number("CPU(s)").unwrap_or(u64::from(sizing.vcpus)),
        memory_mib: number("Max memory")
            .map(|kib| kib / 1024)
            .unwrap_or(sizing.memory_mib),
        disk_ceiling_gib,
        host_storage_bytes,
    }
}

// --- the provisioner --------------------------------------------------------

/// Where a provisioner's steps are told, by domain: the registry's VM
/// log, which the Logs section's Virtual Machine row shows.
pub type StepSink = std::sync::Arc<dyn Fn(&str, String) + Send + Sync>;

/// User-session libvirt on this host. The default provisioner, and the one
/// with no credential: it is the user.
#[derive(Clone)]
pub struct LibvirtSession {
    pub(crate) sandboxed: bool,
    /// The VM log, when the caller keeps one. Every step here is also a
    /// tracing line, so the IDE log has the story either way.
    sink: Option<StepSink>,
}

impl std::fmt::Debug for LibvirtSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LibvirtSession")
            .field("sandboxed", &self.sandboxed)
            .field("sink", &self.sink.is_some())
            .finish()
    }
}

impl Default for LibvirtSession {
    fn default() -> Self {
        Self::new()
    }
}

impl LibvirtSession {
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
        "local libvirt (qemu:///session)"
    }

    /// The guest release `vm` was built from: its record beside the disk,
    /// or — for a VM made before the record — the release its disk's
    /// backing file is named for, as `qemu-img` reads it, recorded then.
    pub async fn release_of(&self, vm: &Vm) -> Option<String> {
        if let Ok(text) = std::fs::read_to_string(vm.release_path()) {
            let release = text.trim();
            if !release.is_empty() {
                return Some(release.to_string());
            }
        }
        let info = self
            .run(
                "qemu-img",
                vec![
                    "info".into(),
                    "--force-share".into(),
                    "--output=json".into(),
                    vm.disk_path().display().to_string(),
                ],
            )
            .await
            .ok()?;
        let info: serde_json::Value = serde_json::from_str(&info).ok()?;
        let backing = info.get("backing-filename")?.as_str()?;
        let release = release_from_base_name(backing)?;
        let _ = std::fs::write(vm.release_path(), format!("{release}\n"));
        Some(release)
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

    pub(crate) async fn virsh(&self, args: &[&str]) -> Result<String> {
        let mut argv = vec!["-c".to_string(), SESSION_URI.to_string()];
        argv.extend(args.iter().map(|s| s.to_string()));
        self.run("virsh", argv).await
    }

    /// Can this host provision at all? Each refusal names what is missing,
    /// because on a stock Silverblue or standard Bluefin the answer is no
    /// and the user's way forward is to layer libvirt and qemu or to point
    /// a cloud provisioner at an account (docs/ENVIRONMENTS.md → "Host
    /// packaging, settled").
    pub async fn available(&self) -> Result<()> {
        self.virsh(&["uri"])
            .await
            .context("libvirt's session daemon did not answer; is libvirt installed?")?;
        // Asked of libvirt rather than of /dev/kvm, since libvirt is what
        // will be refused, and it is the host's view either way — a
        // sandboxed IDE may not see the device at all. Without this the
        // first sign is `virsh define` failing after the guest image's
        // gigabyte has been fetched for nothing.
        self.virsh(&["domcapabilities", "--virttype", "kvm"])
            .await
            .context(
                "KVM is not available on this host: hardware virtualization (VT-x or \
                 AMD-V) is off in the firmware, or the kvm module is not loaded",
            )?;
        self.run("qemu-img", vec!["--version".into()])
            .await
            .context("qemu-img is not installed; the VM's disk needs it")?;
        self.run("passt", vec!["--version".into()])
            .await
            .context("passt is not installed; the VM's network backend needs it")?;
        Ok(())
    }

    /// Every VM whose name starts with `prefix`, sorted by name: this
    /// install's, or every install's (see [`made_here`]).
    async fn list_prefixed(&self, prefix: &str, made: Made) -> Result<Vec<Vm>> {
        let names = self.virsh(&["list", "--all", "--name"]).await?;
        let mut vms = Vec::new();
        for name in names
            .lines()
            .map(str::trim)
            .filter(|n| n.starts_with(prefix))
        {
            let xml = self.virsh(&["dumpxml", name]).await?;
            if made == Made::Here && !made_here(&xml) {
                continue;
            }
            let state = self.virsh(&["domstate", name]).await?;
            vms.push(Vm {
                domain: name.to_string(),
                ssh_port: ssh_port_from_xml(&xml)
                    .with_context(|| format!("reading {name}'s ssh forward"))?,
                workspace_root: workspace_from_xml(&xml).unwrap_or_default(),
                state: DomainState::parse(&state),
                cloud: None,
            });
        }
        vms.sort_by(|a, b| a.domain.cmp(&b.domain));
        Ok(vms)
    }

    /// This workspace's pool, as libvirt has it: this install's VMs for it.
    pub async fn list(&self, workspace_root: &Path) -> Result<Vec<Vm>> {
        self.list_prefixed(&domain_prefix(workspace_root), Made::Here)
            .await
    }

    /// Every VM this install made, for any workspace — the startup sweep's
    /// view, which stops and reports only what is its own.
    pub async fn list_all(&self) -> Result<Vec<Vm>> {
        self.list_prefixed("taste-", Made::Here).await
    }

    /// Disks and release files in [`disks_dir`] of domains libvirt does not
    /// have, an hour or more old: what a VM's making left when it was cut
    /// off between its disk and its definition (2026-10-22's audit). Only a
    /// disk too small to have been booted — under [`NEVER_BOOTED`] — is
    /// removed: one that was is a VM undefined some other way, and may be
    /// the only copy of what was in it. The hour keeps another IDE's making
    /// of a VM, between the two, out of reach. What was removed.
    pub async fn sweep_orphan_disks(&self) -> Result<Vec<PathBuf>> {
        let names = self.virsh(&["list", "--all", "--name"]).await?;
        let defined: std::collections::HashSet<&str> = names
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .collect();
        let Ok(entries) = std::fs::read_dir(disks_dir()) else {
            return Ok(Vec::new());
        };
        let settled = std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 60);
        let mut removed = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let (domain, disk) = match name.strip_suffix(".qcow2") {
                Some(domain) => (domain, true),
                None => match name.strip_suffix(".release") {
                    Some(domain) => (domain, false),
                    None => continue,
                },
            };
            if !domain.starts_with("taste-") || defined.contains(domain) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let recent = meta.modified().map_or(true, |at| at > settled);
            if recent || (disk && meta.len() >= NEVER_BOOTED) {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                removed.push(path);
            }
        }
        Ok(removed)
    }

    /// Every Taste VM on this host, whichever install made it: the memory
    /// they commit is the host's either way.
    pub async fn list_all_installs(&self) -> Result<Vec<Vm>> {
        self.list_prefixed("taste-", Made::Anywhere).await
    }

    /// Make a VM for a workspace: the disk, the credentials, the definition.
    /// Defined and shut off; [`Self::start`] and [`Self::wait_ready`] bring
    /// it up.
    ///
    /// `report` hears the base image's phases and the download's progress,
    /// when this host has never had it — about a gigabyte, once.
    /// `retiring` is the VM this one replaces, when a move makes it.
    pub async fn create(
        &self,
        workspace_root: &Path,
        sizing: &Sizing,
        retiring: Option<&str>,
        report: std::sync::Arc<dyn Fn(taste_core::GuestImageFetch) + Send + Sync>,
    ) -> Result<Vm> {
        // The base first: a first launch downloads it, and the room the
        // new disk is judged against is what is left after it. A release's
        // first VM prepares its golden base from it; one that cannot be
        // prepared leaves this VM on the base image as Fedora ships it,
        // told the whole guest by its credentials.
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
        // Made only when the host has room for its start beside what the
        // other disks could still grow into, so the VMs together cannot
        // take the desktop's disk under the floor — decided and the disk
        // made under the host's disk budget lock, so no other window's
        // growth or creation spends the same room meanwhile.
        let _budget = disk_budget().await;
        let sizing = &Sizing {
            disk_gib: crate::disposable::clear_for_room(self, retiring).await?,
            ..*sizing
        };

        let keys = Keys::for_workspace(workspace_root);
        keys.ensure().await?;

        let domain = mint_domain_name(workspace_root)?;
        let ssh_port = free_loopback_port()?;
        let vm = Vm {
            domain: domain.clone(),
            ssh_port,
            workspace_root: workspace_root.to_path_buf(),
            state: DomainState::ShutOff,
            cloud: None,
        };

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
        let boot = GuestBoot::place(guest_credentials(&guest, made_from)?, &vm.credentials_dir())?;

        let disk = vm.disk_path();
        std::fs::create_dir_all(disks_dir())
            .with_context(|| format!("creating {}", disks_dir().display()))?;
        self.run(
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
                format!("{}G", sizing.disk_gib),
            ],
        )
        .await
        .context("creating the VM's disk")?;
        std::fs::write(vm.release_path(), format!("{}\n", image.release))
            .with_context(|| format!("writing {}", vm.release_path().display()))?;

        let xml = domain_xml(&DomainSpec {
            name: domain.clone(),
            vcpus: sizing.vcpus,
            memory_mib: sizing.memory_mib,
            disk: disk.display().to_string(),
            boot,
            ssh_port,
            workspace_root: workspace_root.display().to_string(),
            serial_log: vm.serial_log_path().display().to_string(),
        })?;
        let xml_path = keys.dir().join(format!("{domain}.xml"));
        std::fs::write(&xml_path, xml)
            .with_context(|| format!("writing {}", xml_path.display()))?;
        let defined = self
            .virsh(&["define", &xml_path.display().to_string()])
            .await
            .context("defining the domain");
        let _ = std::fs::remove_file(&xml_path);
        if let Err(e) = defined {
            let _ = std::fs::remove_file(&disk);
            let _ = std::fs::remove_dir_all(vm.credentials_dir());
            return Err(e);
        }
        keys.record_host(ssh_port)?;
        self.say(
            &domain,
            format!(
                "defined for {} — {} vCPU, {} MiB, a {} GiB disk on the {}, ssh forwarded on 127.0.0.1:{ssh_port}",
                workspace_root.display(),
                sizing.vcpus,
                sizing.memory_mib,
                sizing.disk_gib,
                if golden {
                    "golden base"
                } else {
                    "pinned image"
                }
            ),
        );
        Ok(vm)
    }

    pub async fn state(&self, vm: &Vm) -> Result<DomainState> {
        Ok(DomainState::parse(
            &self.virsh(&["domstate", &vm.domain]).await?,
        ))
    }

    pub async fn start(&self, vm: &Vm) -> Result<()> {
        if let Err(e) = self.grow_vcpus(vm).await {
            self.say(&vm.domain, format!("its vCPUs could not be raised: {e:#}"));
        }
        if let Err(e) = self.give_balloon(vm).await {
            self.say(&vm.domain, format!("its balloon could not be added: {e:#}"));
        }
        if let Err(e) = self.give_vsock(vm).await {
            self.say(
                &vm.domain,
                format!("its vsock device could not be added: {e:#}"),
            );
        }
        self.say(&vm.domain, "starting the domain");
        self.virsh(&["start", &vm.domain])
            .await
            .with_context(|| format!("starting {}", vm.domain))?;
        Ok(())
    }

    /// Wait for the guest to be usable: sshd answering on the forward, the
    /// podman connection registered, and podman in the guest answering
    /// through it. A deadline missed comes back with the serial console's
    /// last lines, which is where a guest that did not boot says why.
    pub async fn wait_ready(&self, vm: &Vm, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        self.say(
            &vm.domain,
            format!(
                "waiting for the guest's sshd on 127.0.0.1:{} (up to {}s)",
                vm.ssh_port,
                timeout.as_secs()
            ),
        );
        loop {
            if tokio::net::TcpStream::connect(("127.0.0.1", vm.ssh_port))
                .await
                .is_ok()
            {
                break;
            }
            // A guest that is going down while we wait for it to come up —
            // the last window's shutdown landing — is not going to answer;
            // say so at once rather than at the deadline, and let the
            // caller bring it back (`ensure_running`).
            if let Ok(state) = self.state(vm).await {
                if state != DomainState::Running {
                    self.say(
                        &vm.domain,
                        format!("the guest went down while we waited for sshd (it is {state:?})"),
                    );
                    bail!("{} went down while coming up", vm.domain);
                }
            }
            if Instant::now() > deadline {
                bail!(
                    "{} did not open ssh on 127.0.0.1:{} within {}s\n{}",
                    vm.domain,
                    vm.ssh_port,
                    timeout.as_secs(),
                    serial_tail(&vm.serial_log_path(), 20)
                );
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        // The disk before podman: a guest whose disk filled cannot start
        // podman at all (its socket hits systemd's trigger limit within a
        // minute), so a growth that waited for podman to answer never came,
        // and a full VM could not be brought up again (2026-11-15). Growing
        // needs only ssh and the host.
        if let Err(e) = self.grow_disk(vm).await {
            self.say(&vm.domain, format!("its disk could not be grown: {e:#}"));
        }
        self.say(
            &vm.domain,
            "sshd answers; registering the podman connection and waiting for podman in the guest",
        );
        self.register_connection(vm).await?;
        let target = PodmanTarget::connection(&vm.domain, self.sandboxed);
        loop {
            match crate::substrate::probe(&target).await {
                Ok(()) => {
                    self.say(&vm.domain, "podman in the guest answers; the VM is ready");
                    if let Err(e) = self.tune_guest_shutdown(vm).await {
                        tracing::debug!("{}: guest stop timeouts not set: {e:#}", vm.domain);
                    }
                    return Ok(());
                }
                Err(_)
                    if self
                        .state(vm)
                        .await
                        .is_ok_and(|state| state != DomainState::Running) =>
                {
                    self.say(&vm.domain, "the guest went down while we waited for podman");
                    bail!("{} went down while coming up", vm.domain);
                }
                Err(e) if Instant::now() > deadline => bail!(
                    "podman in {} did not answer over connection {} within {}s ({e})\n{}",
                    vm.domain,
                    vm.domain,
                    timeout.as_secs(),
                    serial_tail(&vm.serial_log_path(), 20)
                ),
                Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
            }
        }
    }

    /// `podman system connection add`, named for the domain, with the
    /// workspace's identity. Replaces a stale one of the same name.
    async fn register_connection(&self, vm: &Vm) -> Result<()> {
        register_connection(vm, self.sandboxed).await
    }

    /// Bring a VM up if it is not, and report what it costs.
    pub async fn ensure_running(&self, vm: &Vm) -> Result<VmFacts> {
        self.bring_up(vm).await?;
        if let Err(first) = self.wait_ready(vm, READY_TIMEOUT).await {
            // A window closed a moment before this one opened sent the VM
            // an ACPI shutdown that landed after our `domstate` read
            // "running": the guest went down while we waited for it
            // (2026-09-21: a relaunch thirty seconds after a close, and a
            // ladder that gave up). Once more from the top, then the
            // failure is real.
            match self.state(vm).await? {
                DomainState::Running => return Err(first),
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
    /// previous window's ACPI signal in flight — is waited out first,
    /// because "in shutdown" is a state a VM leaves on its own within
    /// seconds, and a launch that met it used to give up on the whole
    /// workspace.
    async fn bring_up(&self, vm: &Vm) -> Result<()> {
        // Whether it returns marked — down or still up — is read before
        // the marker goes.
        crate::disposable::note_return(vm);
        // In use from here on, so what it holds is no longer known: the
        // marker its last window left goes before anything can write.
        crate::disposable::withdraw(&vm.domain);
        if self.cancel_deferred_shutdown(&vm.workspace_root) {
            self.say(
                &vm.domain,
                "a shutdown was pending from the last window; cancelled, the VM stays up",
            );
        }
        let deadline = Instant::now() + SHUTDOWN_WAIT;
        let mut said_waiting = false;
        loop {
            match self.state(vm).await? {
                DomainState::Running => {
                    self.say(&vm.domain, "the domain is already running");
                    return Ok(());
                }
                DomainState::ShutOff => return self.start(vm).await,
                DomainState::Other(state) if state == "in shutdown" => {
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
                DomainState::Other(state) => bail!(
                    "{} is {state}, which is not a state the IDE brings a VM up from",
                    vm.domain
                ),
            }
        }
    }

    /// The counters `virsh domstats` keeps for a running VM: CPU time,
    /// resident memory, and bytes through its disks and its interfaces.
    /// Cumulative where they are counters; the meter takes differences.
    pub async fn domstats(&self, vm: &Vm) -> Result<DomainStats> {
        let text = self
            .virsh(&[
                "domstats",
                "--cpu-total",
                "--balloon",
                "--block",
                "--interface",
                &vm.domain,
            ])
            .await?;
        Ok(parse_domstats(&text))
    }

    /// ACPI shutdown, **spawned and not waited for** — for the window's
    /// close handler, which runs on the GTK thread and is followed at once
    /// by the process's exit. `virsh shutdown` returns as soon as the
    /// signal is sent; a detached child outlives this process, so the
    /// guest gets its signal whether or not the IDE is still there to hear
    /// the answer.
    /// Send every VM of this workspace its ACPI shutdown after `grace`,
    /// from a process that outlives this one — the window is closing —
    /// and remember that process, so a relaunch inside the grace can
    /// cancel it ([`Self::cancel_deferred_shutdown`]) and find the VMs up.
    /// A VM's memory is committed while it runs, so they do stop; a
    /// relaunch within two minutes, the common case while working on the
    /// IDE itself, no longer costs a whole shutdown and a whole boot.
    ///
    /// The sleeper lists the workspace's domains itself when it fires,
    /// rather than being handed a list at close: a VM the registry never
    /// registered this session, or one made after the close began, is
    /// stopped all the same (David, 2026-09-22). One sleeper per
    /// workspace, and it writes its own pid, so the pid is the host
    /// process's even when the IDE reached it through `flatpak-spawn`.
    pub fn shutdown_deferred(&self, workspace_root: &Path, grace: Duration) -> std::io::Result<()> {
        // One sleeper per workspace by construction, not only by the
        // caller's care: one already pending is cancelled first, because
        // the pin names only the newest, and a relaunch's cancel cannot
        // reach a sleeper the pin no longer names — it fires, and stops
        // the VM under the window that cancelled "it" (2026-10-02).
        self.cancel_deferred_shutdown(workspace_root);
        let pin = deferred_shutdown_pin(workspace_root);
        if let Some(dir) = pin.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // `setsid`, so the sleeper is in its own session and a terminal
        // the IDE was launched from closing does not take it along.
        // Before each VM goes down, its disposable marker's re-check, when
        // the close left one (`disposable::recheck_script`): the look again
        // with the containers stopped, which only now costs nothing.
        let script = format!(
            "echo $$ > \"$2\"; sleep {}; for d in $(virsh -c {SESSION_URI} list --name); do \
             case \"$d\" in \"$1\"*) r=\"$3/$d.recheck\"; [ -f \"$r\" ] && timeout 60 sh \"$r\"; \
             virsh -c {SESSION_URI} shutdown \"$d\" >/dev/null 2>&1;; esac; \
             done; rm -f \"$2\"",
            grace.as_secs()
        );
        let prefix = domain_prefix(workspace_root);
        let pin_text = pin.display().to_string();
        let disks = disks_dir().display().to_string();
        let (program, args) = host_argv(
            self.sandboxed,
            "setsid",
            [
                "sh",
                "-c",
                &script,
                "taste-shutdown",
                &prefix,
                &pin_text,
                &disks,
            ],
        );
        std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
    }

    /// Cancel a shutdown [`Self::shutdown_deferred`] left pending for this
    /// workspace, if one is: kill its sleeper and forget it. `true` when
    /// one was pending.
    pub fn cancel_deferred_shutdown(&self, workspace_root: &Path) -> bool {
        let pin = deferred_shutdown_pin(workspace_root);
        let Ok(text) = std::fs::read_to_string(&pin) else {
            return false;
        };
        let _ = std::fs::remove_file(&pin);
        let Ok(pid) = text.trim().parse::<u32>() else {
            return false;
        };
        // Alive and ours: the sleeper is a `sh` we started, with the
        // workspace's prefix among its arguments. A pid that has been
        // reused by now belongs to something else, so check the command
        // before the signal.
        let prefix = domain_prefix(workspace_root);
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let ours = cmdline
            .split(|b| *b == 0)
            .any(|arg| arg == prefix.as_bytes())
            && cmdline.windows(14).any(|w| w == b"taste-shutdown");
        if !ours {
            return false;
        }
        // Its whole process group, which `setsid` made its own: a re-check
        // it is running (`disposable::recheck_script`) stops containers,
        // and must not go on doing that under the window that cancelled it.
        let (program, args) = host_argv(self.sandboxed, "kill", ["--".into(), format!("-{pid}")]);
        std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// Write the guest's stop timeouts ([`GUEST_STOP_DROPINS`]) into a
    /// running VM that predates them, and reload systemd when anything
    /// changed. Idempotent, and run at every bring-up.
    pub async fn tune_guest_shutdown(&self, vm: &Vm) -> Result<()> {
        let script = guest_tuning_script();
        let keys = Keys::for_workspace(&vm.workspace_root);
        let (program, argv) = keys.ssh_argv(vm.ssh_port, ["sudo", "-n", "sh", "-s"]);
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
        if String::from_utf8_lossy(&output.stdout).contains("changed") {
            self.say(
                &vm.domain,
                "guest tuned: stop timeouts of 10s per unit and 15s for the user manager, a \
                 power-off five minutes after the last ssh session, sshd's connection \
                 limits sized for the IDE, what containers run first in the out-of-memory \
                 killer's way, cold page cache handed back and memory compacted every \
                 minute, stale \
                 images collected and the disk trimmed every six hours, zincati and \
                 Fedora's countme, firmware, and RAID timers masked, and systemd's vsock \
                 ssh let through SELinux",
            );
        }
        Ok(())
    }

    /// Raise a shut-off VM's vCPUs to what this host's sizing gives now,
    /// for the next boot: a VM made when a VM was half the host keeps
    /// that until it is told otherwise. Never lowered — a vCPU idle costs
    /// nothing — and a VM on a cloud host is sized there.
    async fn grow_vcpus(&self, vm: &Vm) -> Result<()> {
        if vm.cloud.is_some() {
            return Ok(());
        }
        let want = Sizing::for_host().vcpus;
        let info = self.virsh(&["dominfo", &vm.domain]).await?;
        let facts = facts_from_dominfo(&info, 0, None);
        if facts.running || facts.cpus >= u64::from(want) {
            return Ok(());
        }
        let count = want.to_string();
        // The maximum first: the count cannot exceed it.
        self.virsh(&["setvcpus", &vm.domain, &count, "--config", "--maximum"])
            .await?;
        self.virsh(&["setvcpus", &vm.domain, &count, "--config"])
            .await?;
        self.say(
            &vm.domain,
            format!(
                "raised its vCPUs from {} to {want} for this boot",
                facts.cpus
            ),
        );
        Ok(())
    }

    /// Give a VM made before [`GUEST_BALLOON`] its balloon, for the next
    /// boot: its XML read back, the `model='none'` it was made with
    /// swapped for the balloon ([`with_balloon`]), and defined again. A VM
    /// on a cloud host has no domain here.
    async fn give_balloon(&self, vm: &Vm) -> Result<()> {
        if vm.cloud.is_some() {
            return Ok(());
        }
        let xml = self.virsh(&["dumpxml", "--inactive", &vm.domain]).await?;
        let Some(xml) = with_balloon(&xml) else {
            return Ok(());
        };
        let xml_path = Keys::for_workspace(&vm.workspace_root)
            .dir()
            .join(format!("{}.xml", vm.domain));
        std::fs::write(&xml_path, xml)
            .with_context(|| format!("writing {}", xml_path.display()))?;
        let defined = self
            .virsh(&["define", &xml_path.display().to_string()])
            .await;
        let _ = std::fs::remove_file(&xml_path);
        defined?;
        self.say(
            &vm.domain,
            "given the balloon that hands the host back what its guest frees, from this boot",
        );
        Ok(())
    }

    /// Give a VM made before [`GUEST_VSOCK`] its vsock device, for the next
    /// boot, as [`Self::give_balloon`] gives its balloon.
    async fn give_vsock(&self, vm: &Vm) -> Result<()> {
        if vm.cloud.is_some() {
            return Ok(());
        }
        let xml = self.virsh(&["dumpxml", "--inactive", &vm.domain]).await?;
        let Some(xml) = with_vsock(&xml) else {
            return Ok(());
        };
        let xml_path = Keys::for_workspace(&vm.workspace_root)
            .dir()
            .join(format!("{}.xml", vm.domain));
        std::fs::write(&xml_path, xml)
            .with_context(|| format!("writing {}", xml_path.display()))?;
        let defined = self
            .virsh(&["define", &xml_path.display().to_string()])
            .await;
        let _ = std::fs::remove_file(&xml_path);
        defined?;
        self.say(&vm.domain, "given a vsock device, from this boot");
        Ok(())
    }

    /// Grow a running VM's disk by a step when its guest is short of space
    /// and the host has the room ([`crate::sizing::grown_disk_gib`]) — the
    /// qcow2 by libvirt, then the guest's root partition and filesystem. A
    /// disk starts small and gets its room as it fills
    /// (`crate::sizing`'s "Why a disk starts small"), so this runs at boot
    /// and every [`crate::sizing::DISK_CHECK_EVERY`] while the VM runs:
    /// a stat of the qcow2 first, and the guest asked only when that cannot
    /// rule a shortage out. A guest short with no room to grow into is said
    /// once, until it has room again. A VM on a cloud host is sized there.
    pub async fn grow_disk(&self, vm: &Vm) -> Result<()> {
        if vm.cloud.is_some() {
            return Ok(());
        }
        let disk = vm.disk_path();
        let Some(current) = crate::sizing::qcow2_virtual_size(&disk) else {
            return Ok(());
        };
        let Some(allocated) = allocated_bytes(&disk) else {
            return Ok(());
        };
        if !crate::sizing::may_be_short(current, allocated) {
            return Ok(());
        }
        let guest_free = self.guest_free_bytes(vm).await?;
        let dir = disks_dir();
        // Decided and set under the host's disk budget lock: two windows
        // growing disks at once each counted the same room (review,
        // 2026-10-20). Held to the resize, which is what moves a disk's
        // claim; the guest's own growing of its filesystem comes after.
        let budget = disk_budget().await;
        let Some(free) = taste_core::environment::free_bytes(&dir) else {
            return Ok(());
        };
        let unclaimed = crate::sizing::unclaimed_bytes(&dir, None);
        const GIB: u64 = 1024 * 1024 * 1024;
        let short = guest_free < crate::sizing::DISK_LOW_GIB * GIB;
        let grown = if short {
            crate::disposable::clear_for_growth(self, vm, current, guest_free).await
        } else {
            Err(String::new())
        };
        let target = match grown {
            Ok(target) => target,
            Err(why) => {
                let mut told = SHORT_TOLD.lock().unwrap();
                if !short {
                    told.remove(&vm.domain);
                } else if !told.contains_key(&vm.domain) {
                    let said = format!(
                        "its guest has {:.1} GiB free and its disk cannot grow: this host has \
                         {:.1} GiB free, the VMs' disks could still grow into {:.1} GiB of it, \
                         and {} GiB is kept free for the desktop; {why}",
                        guest_free as f64 / GIB as f64,
                        free as f64 / GIB as f64,
                        unclaimed as f64 / GIB as f64,
                        taste_core::environment::MIN_FREE_DISK_BYTES / GIB,
                    );
                    self.say(&vm.domain, said.clone());
                    told.insert(vm.domain.clone(), said);
                }
                return Ok(());
            }
        };
        SHORT_TOLD.lock().unwrap().remove(&vm.domain);
        self.say(
            &vm.domain,
            format!(
                "growing its disk from {} GiB to {target} GiB: its guest had {:.1} GiB free",
                current / GIB,
                guest_free as f64 / GIB as f64
            ),
        );
        self.virsh(&["blockresize", &vm.domain, "vda", &format!("{target}G")])
            .await
            .context("resizing the disk")?;
        drop(budget);
        let want = (target * 1024 * 1024 * 1024).to_string();
        let keys = Keys::for_workspace(&vm.workspace_root);
        let (program, argv) =
            keys.ssh_argv(vm.ssh_port, ["sudo", "-n", "sh", "-s", "--", want.as_str()]);
        let mut child = tokio::process::Command::new(&program)
            .args(&argv)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .context("running sh in the guest")?;
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            stdin.write_all(GUEST_GROW_SCRIPT.as_bytes()).await?;
        }
        let output = child.wait_with_output().await?;
        if !output.status.success() {
            bail!(
                "growing the guest's filesystem: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        self.say(
            &vm.domain,
            format!("its disk is {target} GiB, and the guest's filesystem with it"),
        );
        let (program, argv) = keys.ssh_argv(vm.ssh_port, [GUEST_PODMAN_RESTART]);
        let restarted = tokio::process::Command::new(&program)
            .args(&argv)
            .stdin(std::process::Stdio::null())
            .output()
            .await;
        if let Err(e) = restarted.as_ref().map_err(|e| e.to_string()).and_then(|o| {
            o.status
                .success()
                .then_some(())
                .ok_or_else(|| String::from_utf8_lossy(&o.stderr).trim().to_string())
        }) {
            self.say(
                &vm.domain,
                format!("its podman socket could not be started again: {e}"),
            );
        }
        Ok(())
    }

    /// What the guest's root filesystem has free, in bytes — `/var`, which
    /// is that filesystem and where everything a project writes lands.
    async fn guest_free_bytes(&self, vm: &Vm) -> Result<u64> {
        let keys = Keys::for_workspace(&vm.workspace_root);
        let (program, argv) = keys.ssh_argv(vm.ssh_port, ["df", "-B1", "--output=avail", "/var"]);
        let output = tokio::process::Command::new(&program)
            .args(&argv)
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .context("running df in the guest")?;
        if !output.status.success() {
            bail!(
                "asking the guest how full its disk is: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<u64>().ok())
            .next_back()
            .context("the guest's df said no size")
    }

    /// ACPI shutdown. The guest stops cleanly and keeps its disk; the next
    /// `start` is a warm boot.
    pub async fn stop(&self, vm: &Vm) -> Result<()> {
        self.say(&vm.domain, "asked the guest to shut down (ACPI)");
        match self.virsh(&["shutdown", &vm.domain]).await {
            Ok(_) => Ok(()),
            Err(e) if format!("{e:#}").contains("not running") => Ok(()),
            Err(e) => Err(e).with_context(|| format!("shutting down {}", vm.domain)),
        }
    }

    /// Shut `vm` down and wait until it is off: an ACPI shutdown, and a
    /// hard stop when the guest has not gone in `grace`. For a VM whose
    /// memory is wanted now — a move's old VM, its last environment's work
    /// already carried out of it (`Pool::place`).
    pub async fn power_off(&self, vm: &Vm, grace: Duration) -> Result<()> {
        self.stop(vm).await?;
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if self.state(vm).await? == DomainState::ShutOff {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        self.say(
            &vm.domain,
            format!(
                "still up {}s after the shutdown; stopped hard",
                grace.as_secs()
            ),
        );
        match self.virsh(&["destroy", &vm.domain]).await {
            Ok(_) => Ok(()),
            Err(e) if format!("{e:#}").contains("not running") => Ok(()),
            Err(e) => Err(e).with_context(|| format!("stopping {}", vm.domain)),
        }
    }

    /// Remove a VM entirely: the domain, its disk, its credentials, its
    /// log, its connection, and its `known_hosts` line. The base image stays.
    pub async fn destroy(&self, vm: &Vm) -> Result<()> {
        if self.state(vm).await? == DomainState::Running {
            let _ = self.virsh(&["destroy", &vm.domain]).await;
        }
        self.virsh(&["undefine", &vm.domain])
            .await
            .with_context(|| format!("undefining {}", vm.domain))?;
        for path in [
            vm.disk_path(),
            vm.release_path(),
            crate::disposable::marker_path(&vm.domain),
            crate::disposable::recheck_path(&vm.domain),
            vm.serial_log_path(),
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
        Keys::for_workspace(&vm.workspace_root).forget_host(vm.ssh_port)?;
        self.say(
            &vm.domain,
            "destroyed — the domain, its disk, its credentials, its console log, and its connection are gone",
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
        let info = self.virsh(&["dominfo", &vm.domain]).await?;
        let disk = vm.disk_path();
        let ceiling = match self
            .run(
                "qemu-img",
                vec![
                    "info".into(),
                    "--output=json".into(),
                    disk.display().to_string(),
                ],
            )
            .await
        {
            Ok(json) => serde_json::from_str::<serde_json::Value>(&json)
                .ok()
                .and_then(|v| v.get("virtual-size")?.as_u64())
                .map(|bytes| bytes / (1024 * 1024 * 1024))
                .unwrap_or(crate::sizing::DISK_START_GIB),
            Err(_) => crate::sizing::DISK_START_GIB,
        };
        Ok(facts_from_dominfo(&info, ceiling, allocated_bytes(&disk)))
    }
}

/// What a command was asked to do, for its error: the first argument that
/// is not an option, with `-c`'s URI skipped — `virsh define`, never
/// `virsh -c`.
fn subcommand(args: &[String]) -> &str {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "-c" {
            args.next();
        } else if !arg.starts_with('-') {
            return arg;
        }
    }
    ""
}

/// A tool's stderr as one line. libvirt says what failed on its first
/// line and why on the next, and whatever reads the error — the startup
/// page's step, a row's reason — keeps its first line only.
fn one_line(stderr: &str) -> String {
    stderr
        .lines()
        .map(|line| line.trim().trim_start_matches("error: "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(": ")
}

/// Held while a VM disk's size is decided and set — a new disk made, or one
/// grown — by any window on this host: an advisory `flock` on a file beside
/// the disks, which the kernel drops with the process however it ends.
/// Every window's VMs share the one disk, and two deciding at once each
/// counted the same room. `None` when the lock cannot be had at all, which
/// is no reason to refuse the work.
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

/// The VMs whose guest is short with no room to grow, already said so
/// ([`LibvirtSession::grow_disk`]): said once, not at every check.
static SHORT_TOLD: tracing_mutex::stdsync::Mutex<std::collections::BTreeMap<String, String>> =
    tracing_mutex::stdsync::Mutex::new(std::collections::BTreeMap::new());

/// Why `domain`'s disk could not grow when its guest last ran short, while
/// it still is: what a build that ran out of space quotes, since "no space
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
/// released at once. passt binds it when the VM starts; the gap is small
/// and a collision fails loudly at `virsh start`.
pub(crate) fn free_loopback_port() -> Result<u16> {
    let listener =
        std::net::TcpListener::bind(("127.0.0.1", 0)).context("finding a free loopback port")?;
    Ok(listener.local_addr()?.port())
}

/// Where a deferred shutdown's sleeper pid is kept: beside the guest's
/// keys, one per workspace.
fn deferred_shutdown_pin(workspace_root: &Path) -> PathBuf {
    Keys::for_workspace(workspace_root)
        .dir()
        .join("shutdown.pid")
}

/// The script [`LibvirtSession::grow_disk`] runs as root in the guest,
/// `$1` the disk's new size in bytes: the root filesystem's partition grown
/// to the end of its disk, once the guest sees the disk's new capacity, and
/// the filesystem grown into it. Fedora CoreOS's root is XFS, grown live,
/// through a mount of it that is writable: `/sysroot` is mounted read-only
/// there, and growing through it failed ("Read-only file system") on the
/// first VM this ran on, its partition grown and its filesystem not; `/var`
/// is the same filesystem, writable (2026-10-12). `growpart` exits 1 when
/// there is nothing to grow, which is not a failure: a resize the guest had
/// already taken.
const GUEST_GROW_SCRIPT: &str = r#"set -eu
want="$1"
src=$(findmnt -n -o SOURCE /sysroot)
name=$(basename "$src")
disk=$(lsblk -no PKNAME "$src")
part=$(cat "/sys/class/block/$name/partition")
i=0
while [ $(( $(cat "/sys/block/$disk/size") * 512 )) -lt "$want" ] && [ "$i" -lt 40 ]; do
  sleep 0.25; i=$((i + 1))
done
growpart "/dev/$disk" "$part" >/dev/null 2>&1 || [ $? -eq 1 ]
xfs_growfs "$(findmnt -rn -S "$src" -O rw -o TARGET | head -1)" >/dev/null
"#;

/// What [`LibvirtSession::grow_disk`] runs as the guest's user once the
/// room is there: its podman socket started again. A disk that filled left
/// podman unable to start, and the socket, activated by probes that got
/// nothing, hit systemd's trigger limit and stayed down with the room back
/// (2026-11-15). A socket already listening is left as it is.
const GUEST_PODMAN_RESTART: &str =
    "systemctl --user reset-failed podman.socket podman.service; systemctl --user start podman.socket";

/// The script `tune_guest_shutdown` runs as root in the guest: every
/// file a new VM's credentials write — the stop timeouts, the idle
/// power-off, the cache reclaim, and the tidy, scripts and units — written
/// where it differs, then systemd reloaded, the timers enabled, and the
/// units a throwaway VM has no use for masked. Each file travels in a
/// quoted heredoc, so its quotes and dollars reach the guest as written.
fn guest_tuning_script() -> String {
    let mut script = String::from(
        "set -e\nchanged=0\nput() { if ! cmp -s \"$1\" \"$2\"; then mkdir -p \"$(dirname \"$2\")\"; \
         cp \"$1\" \"$2\"; chmod \"$3\" \"$2\"; changed=1; fi; rm -f \"$1\"; }\n",
    );
    let mut files: Vec<(String, &str, &str)> = GUEST_STOP_DROPINS
        .into_iter()
        .chain([GUEST_INOTIFY_SYSCTL, GUEST_SSHD_CONF])
        .map(|(path, contents)| (path.to_string(), contents, "644"))
        .collect();
    for (path, contents) in [
        (GUEST_IDLE_OFF_SCRIPT_PATH, GUEST_IDLE_OFF_SCRIPT),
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
    // The podman service's score, apart from the rest because applying it
    // means restarting the service, and only when it is new: this runs
    // once podman answers and before the IDE attaches anything, so nothing
    // of the IDE's rides the service it restarts.
    script.push_str(&format!(
        "podman_oom=0\ncat > /tmp/taste-tune-oom <<'TASTE_EOF'\n{contents}TASTE_EOF\n\
         cmp -s /tmp/taste-tune-oom {path} || podman_oom=1\nput /tmp/taste-tune-oom {path} 644\n\
         if [ \"$podman_oom\" = 1 ]; then systemctl --user -M {GUEST_USER}@ daemon-reload \
         >/dev/null 2>&1 && systemctl --user -M {GUEST_USER}@ try-restart podman.service \
         >/dev/null 2>&1 || true; fi\n",
        path = GUEST_PODMAN_OOM.0,
        contents = GUEST_PODMAN_OOM.1,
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
    // The limits apply now, not at the next boot: a VM already running
    // is where an agent is hitting them. Idempotent, so every time.
    script.push_str(&format!(
        "sysctl -q -p {} >/dev/null 2>&1 || true\n",
        GUEST_INOTIFY_SYSCTL.0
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

/// The last `lines` of the serial console, or a note that there is none.
fn serial_tail(path: &Path, lines: usize) -> String {
    match std::fs::read_to_string(path) {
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

/// `podman system connection add` for `vm`, named for its domain, with
/// the workspace's identity, replacing a stale one of the same name: how
/// a VM of either kind becomes a podman connection.
pub(crate) async fn register_connection(vm: &Vm, sandboxed: bool) -> Result<()> {
    let keys = Keys::for_workspace(&vm.workspace_root);
    // A domain made with a key this IDE does not hold answers every podman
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
            &keys.identity(),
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
    let (program, args) = podman.argv([
        "system".to_string(),
        "connection".into(),
        "add".into(),
        "--identity".into(),
        keys.identity().display().to_string(),
        vm.domain.clone(),
        vm.podman_uri(),
    ]);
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
/// `uri` with `identity` — the connection [`register_connection`] would
/// make.
fn connection_matches(listed: &[u8], name: &str, uri: &str, identity: &Path) -> bool {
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
        connections
            .iter()
            .any(|c| c.name == name && c.uri == uri && Path::new(&c.identity) == identity)
    })
}

#[cfg(test)]
mod tests {
    /// A connection already as it would be made is recognised; one at
    /// another port, or with another key, is not.
    #[test]
    fn a_connection_already_right_is_recognised() {
        let listed = br#"[{"Name":"taste-a-b","URI":"ssh://core@127.0.0.1:4000/run/user/1000/podman/podman.sock","Identity":"/k/id","Default":false,"ReadWrite":true}]"#;
        let uri = "ssh://core@127.0.0.1:4000/run/user/1000/podman/podman.sock";
        let key = std::path::Path::new("/k/id");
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
            std::path::Path::new("/k/other")
        ));
        assert!(!super::connection_matches(listed, "taste-a-c", uri, key));
        assert!(!super::connection_matches(
            b"not json",
            "taste-a-b",
            uri,
            key
        ));
    }

    #[test]
    fn a_failed_command_says_what_and_why_on_one_line() {
        let args: Vec<String> = ["-c", "qemu:///session", "define", "/x.xml"]
            .map(String::from)
            .into();
        assert_eq!(super::subcommand(&args), "define");
        // libvirt's own words, from a host with VT-x off in the firmware.
        assert_eq!(
            super::one_line(
                "error: Failed to define domain from /x.xml\n\
                 error: unsupported configuration: Emulator '/usr/bin/qemu-system-x86_64' \
                 does not support virt type 'kvm'\n\n"
            ),
            "Failed to define domain from /x.xml: unsupported configuration: Emulator \
             '/usr/bin/qemu-system-x86_64' does not support virt type 'kvm'"
        );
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
    /// choice in a new VM and in an old one alike, and an old one's podman
    /// service is restarted to take it only when the drop-in is new.
    #[test]
    fn the_guests_podman_starts_what_it_runs_at_the_workload_score() {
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
        let tuning = super::guest_tuning_script();
        let restart = tuning.find("try-restart podman.service").unwrap();
        let compared = tuning
            .find(&format!("|| podman_oom=1\nput /tmp/taste-tune-oom {path}"))
            .unwrap();
        assert!(compared < restart, "{tuning}");
        assert!(tuning.contains("if [ \"$podman_oom\" = 1 ]"), "{tuning}");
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
            super::GUEST_IDLE_OFF_SCRIPT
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
        assert!(tuning.contains("sport = :22"));
        assert!(tuning.contains("enable --now taste-idle-off.timer"));
        for timer in ["taste-reclaim.timer", "taste-tidy.timer"] {
            assert!(tuning.contains(timer), "{timer} missing from the tuning");
        }
        assert!(tuning.contains("/sys/fs/cgroup/memory.reclaim"));
        assert!(tuning.contains("/proc/sys/vm/compact_memory"));
        assert!(tuning.contains("--apply --dangling"));
    }

    use super::*;

    /// `domstats` as libvirt prints it, summed across two disks and an
    /// interface; a value that is not a number counts as nothing.
    #[test]
    fn domstats_are_read_off_virshs_key_value_lines() {
        let text = "Domain: 'taste-a-x'\n  cpu.time=149020000000\n  balloon.rss=2344680\n  \
                    block.count=2\n  block.0.rd.bytes=1000\n  block.0.wr.bytes=10\n  \
                    block.1.rd.bytes=24\n  block.1.wr.bytes=6\n  net.0.rx.bytes=500\n  \
                    net.0.tx.bytes=700\n  block.0.allocation=garbage\n";
        assert_eq!(
            parse_domstats(text),
            DomainStats {
                cpu_time_ns: 149_020_000_000,
                rss_kib: 2_344_680,
                read_bytes: 1024,
                written_bytes: 16,
                received_bytes: 500,
                sent_bytes: 700,
            }
        );
    }

    fn spec() -> DomainSpec {
        DomainSpec {
            name: "taste-799fd7acd369bf5c-k7m2qx".into(),
            vcpus: 8,
            memory_mib: 10240,
            disk: "/home/dev/.local/share/taste-ide/guests/machines/ws.qcow2".into(),
            boot: GuestBoot {
                strings: vec![
                    ("system.hostname".into(), "taste-sb".into()),
                    (
                        "tmpfiles.extra".into(),
                        "f+ /etc/hostname 0644 root root - taste-sb\n".into(),
                    ),
                ],
                files: vec![(
                    "tmpfiles.ssh-host-key".into(),
                    "/home/dev/.local/state/taste-ide/workspaces/ws/guest/ws.credentials/tmpfiles.ssh-host-key"
                        .into(),
                )],
            },
            ssh_port: 40022,
            workspace_root: "/home/dev/Projects/ws".into(),
            serial_log: "/home/dev/.local/state/taste-ide/workspaces/ws/guest/ws.serial.log".into(),
        }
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

    /// Prints the generated XML so real libvirt can validate it, which is
    /// the only way to know this module is right — a hand-written
    /// expectation only proves the writer and the test agree. The recipe:
    ///
    /// ```sh
    /// cargo test -p taste-devcontainer --lib provision::tests::dump_xml \
    ///   -- --nocapture | sed -n '/---XML-BEGIN---/,/---XML-END---/p' \
    ///   | sed '1d;$d' > /tmp/domain.xml
    /// virsh -c qemu:///session define /tmp/domain.xml   # then undefine
    /// ```
    ///
    /// libvirt 12.0.0 accepts it and keeps the passt backend, the CPU
    /// mode, the port forward, and the metadata through its own
    /// normalisation, which is what their being load-bearing means in
    /// practice. The credentials printed are a whole guest's, the largest
    /// a VM is told: libvirt 12.6.0 keeps both tables, and `virsh
    /// domxml-to-native qemu-argv` shows the OEM strings as `-smbios
    /// type=11,value=io.systemd.credential.binary:…` and the secret as a
    /// `-fw_cfg name=…,file=…` (2026-12-01).
    #[test]
    fn dump_xml_for_validation() {
        let told = GuestSpec {
            deny_private_networks: true,
            host_key: Some(HostKey {
                private: "-----PRIVATE-----\n".into(),
                public: "ssh-ed25519 HOSTKEY\n".into(),
            }),
            ..guest()
        };
        let mut boot = GuestBoot::default();
        for credential in guest_credentials(&told, GuestBase::AsShipped).unwrap() {
            if credential.secret {
                let file = format!("/tmp/{}", credential.name);
                boot.files.push((credential.name, file));
            } else {
                boot.strings.push((credential.name, credential.value));
            }
        }
        println!("---XML-BEGIN---");
        print!("{}", domain_xml(&DomainSpec { boot, ..spec() }).unwrap());
        println!("---XML-END---");
    }

    /// The two things a CoreOS guest will not come up without.
    #[test]
    fn the_domain_carries_its_credentials_and_a_user_mode_network() {
        let xml = domain_xml(&spec()).unwrap();
        assert!(
            xml.contains("<sysinfo type='smbios'>")
                && xml.contains("<smbios mode='sysinfo'/>")
                && xml.contains("io.systemd.credential.binary:tmpfiles.extra="),
            "the credentials are delivered as SMBIOS strings:\n{xml}"
        );
        assert!(
            xml.contains("<interface type='user'>") && xml.contains("<backend type='passt'/>"),
            "the network stack belongs outside the guest:\n{xml}"
        );
        assert!(
            xml.contains("host-passthrough"),
            "nested virt wants it:\n{xml}"
        );
        assert!(
            xml.contains("<memballoon model='virtio' freePageReporting='on'/>"),
            "the balloon that hands freed memory back:\n{xml}"
        );
        assert!(xml.contains("<name>taste-799fd7acd369bf5c-k7m2qx</name>"));
        assert!(xml.contains("<memory unit='MiB'>10240</memory>"));
        assert!(xml.contains("<vcpu placement='static'>8</vcpu>"));
    }

    /// The one inbound door, on loopback, to sshd — and nothing else is
    /// forwarded.
    #[test]
    fn the_only_forward_is_inbound_ssh_on_loopback() {
        let xml = domain_xml(&spec()).unwrap();
        assert_eq!(xml.matches("<portForward").count(), 1, "{xml}");
        assert!(
            xml.contains("<portForward proto='tcp' address='127.0.0.1'>"),
            "loopback only:\n{xml}"
        );
        assert!(xml.contains("<range start='40022' to='22'/>"), "{xml}");
        assert_eq!(ssh_port_from_xml(&xml).unwrap(), 40022);
        // A privileged port would need root passt does not have.
        let mut bad = spec();
        bad.ssh_port = 22;
        assert!(domain_xml(&bad).is_err());
    }

    /// The workspace rides in the domain and comes back out of it, with
    /// the escaping a real path may need.
    #[test]
    fn the_domain_names_its_workspace_and_gives_it_back() {
        let mut awkward = spec();
        awkward.workspace_root = "/home/dev/a & b/<proj>".into();
        let xml = domain_xml(&awkward).unwrap();
        assert!(
            xml.contains(&format!("xmlns:taste='{METADATA_NS}'")),
            "{xml}"
        );
        assert_eq!(
            workspace_from_xml(&xml),
            Some(PathBuf::from("/home/dev/a & b/<proj>"))
        );
        assert!(xml.contains("<title>taste-ide: /home/dev/a &amp; b/&lt;proj&gt;</title>"));
        // A domain the IDE did not make has neither.
        assert_eq!(workspace_from_xml("<domain><name>x</name></domain>"), None);
        assert!(ssh_port_from_xml("<domain><name>x</name></domain>").is_err());
    }

    /// The LAN denial is NOT in the domain XML, and this test exists so
    /// nobody puts it back. libvirt's passt backend has no egress
    /// vocabulary — checked against its own schema, which allows `type`,
    /// `tap`, `vhost`, `logFile`, `hostname` and `fqdn` and nothing else —
    /// so XML that appeared to deny anything would be decoration.
    #[test]
    fn the_domain_xml_makes_no_claim_about_egress() {
        let xml = domain_xml(&spec()).unwrap();
        for private in ["10.0.0.0/8", "192.168.0.0/16", "fe80::/10"] {
            assert!(
                !xml.contains(private),
                "the domain XML cannot enforce this and must not imply it:\n{xml}"
            );
        }
    }

    #[test]
    fn a_path_with_xml_in_it_does_not_break_the_document() {
        let mut awkward = spec();
        awkward.disk = "/home/dev/a & b/<disk>.qcow2".into();
        let xml = domain_xml(&awkward).unwrap();
        assert!(xml.contains("a &amp; b/&lt;disk&gt;.qcow2"), "{xml}");
        assert!(!xml.contains("<disk>.qcow2"));
    }

    #[test]
    fn a_domain_is_this_installs_when_its_disk_is_in_this_installs_data() {
        let here = DomainSpec {
            disk: disks_dir()
                .join("taste-799fd7acd369bf5c-k7m2qx.qcow2")
                .display()
                .to_string(),
            ..spec()
        };
        let xml = domain_xml(&here).unwrap();
        assert_eq!(
            disk_from_xml(&xml),
            Some(disks_dir().join("taste-799fd7acd369bf5c-k7m2qx.qcow2"))
        );
        assert!(made_here(&xml));
        let elsewhere = DomainSpec {
            disk:
                "/home/dev/.var/app/net.davidstrauss.Taste/data/taste-ide/guests/machines/ws.qcow2"
                    .into(),
            ..spec()
        };
        assert!(!made_here(&domain_xml(&elsewhere).unwrap()));
        assert!(!made_here("<domain><name>x</name></domain>"));
    }

    #[test]
    fn a_domain_needs_a_name_and_some_hardware() {
        let mut bad = spec();
        bad.name = String::new();
        assert!(domain_xml(&bad).is_err());
        let mut bad = spec();
        bad.name = "two words".into();
        assert!(domain_xml(&bad).is_err());
        let mut bad = spec();
        bad.vcpus = 0;
        assert!(domain_xml(&bad).is_err());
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
    /// half is the one credential kept off qemu's command line.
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
        // Placed, it is a file of its own, 0600, and every other credential
        // is a string.
        let dir = tempfile::tempdir().unwrap();
        let boot = GuestBoot::place(
            guest_credentials(&spec, GuestBase::Golden).unwrap(),
            dir.path(),
        )
        .unwrap();
        assert_eq!(boot.files.len(), 1);
        let file = std::path::Path::new(&boot.files[0].1);
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(boot
            .strings
            .iter()
            .all(|(name, _)| name != GUEST_HOST_KEY_CREDENTIAL));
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
        // ...and so does DNS, which passt answers at the gateway address.
        let dns = rules
            .find("dport 53 accept")
            .expect("DNS is allowed through");
        assert!(dns < reject, "DNS must come before the denial: {rules}");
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

    /// The credentials go in as SMBIOS strings, base64 so nothing in them
    /// needs quoting, and the secret as a fw_cfg file under systemd's
    /// credential name.
    #[test]
    fn a_vm_boots_with_its_credentials_in_smbios_and_its_secret_in_fw_cfg() {
        use base64::Engine as _;
        let value = "line one, with a comma\n<and> 'quotes' & \"more\"\n";
        let xml = domain_xml(&DomainSpec {
            boot: GuestBoot {
                strings: vec![("tmpfiles.extra".into(), value.into())],
                files: vec![(
                    "tmpfiles.ssh-host-key".into(),
                    "/s/x.credentials/tmpfiles.ssh-host-key".into(),
                )],
            },
            ..spec()
        })
        .unwrap();
        assert!(
            xml.contains(&format!(
                "<entry>io.systemd.credential.binary:tmpfiles.extra={}</entry>",
                base64::engine::general_purpose::STANDARD.encode(value)
            )),
            "{xml}"
        );
        assert!(xml.contains(
            "<entry name='opt/io.systemd.credentials/tmpfiles.ssh-host-key' file='/s/x.credentials/tmpfiles.ssh-host-key'/>"
        ), "{xml}");
        assert!(!xml.contains("with a comma"), "{xml}");
        // fw_cfg names are 55 bytes, and a name could otherwise inject.
        for bad in ["", "a'/><x", &"n".repeat(29)] {
            let spec = DomainSpec {
                boot: GuestBoot {
                    strings: vec![],
                    files: vec![(bad.to_string(), "/f".into())],
                },
                ..spec()
            };
            assert!(domain_xml(&spec).is_err(), "{bad:?}");
        }
        for bad in ["", "a=b", "a:b", "a b", "</entry>"] {
            let spec = DomainSpec {
                boot: GuestBoot {
                    strings: vec![(bad.to_string(), "v".into())],
                    files: vec![],
                },
                ..spec()
            };
            assert!(domain_xml(&spec).is_err(), "{bad:?}");
        }
        // A VM told nothing has neither table.
        let bare = domain_xml(&DomainSpec {
            boot: GuestBoot::default(),
            ..spec()
        })
        .unwrap();
        assert!(
            !bare.contains("<sysinfo") && !bare.contains("<smbios"),
            "{bare}"
        );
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
    /// travels unquoted, the secret's short enough for fw_cfg.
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
                if credential.secret {
                    assert!(credential.name.len() <= FW_CFG_CREDENTIAL_NAME_MAX);
                }
            }
            let dir = tempfile::tempdir().unwrap();
            let boot = GuestBoot::place(list, dir.path()).unwrap();
            assert!(domain_xml(&DomainSpec { boot, ..spec() }).is_ok());
        }
        for bad in ["", ".hidden", "a:b", "a=b", "a/b", "a b", &"n".repeat(65)] {
            assert!(!credential_name_valid(bad), "{bad:?}");
        }
    }

    /// libvirt hands qemu every OEM string in ONE argument (`-smbios
    /// type=11,value=…,value=…`), and the kernel refuses an argument past
    /// 128 KiB — qemu would not start. A whole guest's is about 27 KiB;
    /// this fails well before it could matter.
    #[test]
    fn a_whole_guests_strings_fit_in_one_argument() {
        use base64::Engine as _;
        let told = GuestSpec {
            deny_private_networks: true,
            ..guest()
        };
        let argument: usize = guest_credentials(&told, GuestBase::AsShipped)
            .unwrap()
            .iter()
            .filter(|c| !c.secret)
            .map(|c| {
                ",value=io.systemd.credential.binary:=".len()
                    + c.name.len()
                    + base64::engine::general_purpose::STANDARD
                        .encode(&c.value)
                        .len()
            })
            .sum();
        assert!(argument < 64 * 1024, "{argument} bytes in one argument");
    }

    /// No VM on this machine is configured through Ignition's fw_cfg file,
    /// and neither the domain nor the code that writes one names it.
    #[test]
    fn nothing_here_is_handed_an_ignition() {
        let ignition = concat!("opt/com.", "coreos/config");
        for base in [GuestBase::Golden, GuestBase::AsShipped] {
            let dir = tempfile::tempdir().unwrap();
            let boot =
                GuestBoot::place(guest_credentials(&guest(), base).unwrap(), dir.path()).unwrap();
            let xml = domain_xml(&DomainSpec { boot, ..spec() }).unwrap();
            assert!(!xml.contains("com.coreos"), "{xml}");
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

    /// A VM made before the balloon gets it in place of the no-balloon it
    /// was made with, and one that has it is left alone.
    #[test]
    fn an_older_domain_is_given_the_balloon() {
        let old = "<devices>\n    <memballoon model='none'/>\n  </devices>";
        let new = with_balloon(old).expect("swapped");
        assert!(new.contains(GUEST_BALLOON), "{new}");
        assert!(!new.contains("model='none'"), "{new}");
        assert_eq!(with_balloon(&new), None);
        assert_eq!(with_balloon(&domain_xml(&spec()).unwrap()), None);
    }

    /// A new domain has the vsock device, a VM made before it gets it once
    /// and inside its devices, and the guest tuning lets systemd's vsock
    /// ssh through SELinux only where the module is missing.
    #[test]
    fn a_guest_gets_its_vsock_ssh() {
        let new = domain_xml(&spec()).unwrap();
        assert!(new.contains(GUEST_VSOCK), "{new}");
        assert_eq!(with_vsock(&new), None);
        let old = "<domain>\n  <devices>\n    <rng/>\n  </devices>\n</domain>";
        let given = with_vsock(old).expect("added");
        let device = given.find(GUEST_VSOCK).unwrap();
        assert!(device < given.find("</devices>").unwrap(), "{given}");
        assert_eq!(with_vsock(&given), None);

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
    fn domain_names_carry_the_workspace_and_entropy_not_a_counter() {
        let root = Path::new("/work/proj");
        let prefix = domain_prefix(root);
        assert!(prefix.starts_with("taste-"));
        assert!(prefix.ends_with('-'));
        let a = mint_domain_name(root).unwrap();
        let b = mint_domain_name(root).unwrap();
        assert!(a.starts_with(&prefix) && b.starts_with(&prefix));
        assert_eq!(a.len(), prefix.len() + NAME_ENTROPY);
        assert!(a[prefix.len()..]
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()));
        assert_ne!(a, b);
        // A domain name is also a valid hostname and a valid podman
        // connection name: no whitespace, no dots to confuse a resolver.
        assert!(!a.contains(|c: char| c.is_whitespace() || c == '.'));
    }

    /// `virsh dominfo` as libvirt prints it, into the row's numbers.
    #[test]
    fn dominfo_is_read_as_libvirt_prints_it() {
        let info = "Id:             3\n\
                    Name:           taste-799f-k7m2qx\n\
                    UUID:           8f4e6e18-ab9e-42a4-bbf7-112d2d83f4a4\n\
                    OS Type:        hvm\n\
                    State:          running\n\
                    CPU(s):         12\n\
                    CPU time:       55.3s\n\
                    Max memory:     10485760 KiB\n\
                    Used memory:    10485760 KiB\n\
                    Persistent:     yes\n\
                    Autostart:      disable\n";
        let facts = facts_from_dominfo(info, 64, Some(3 * 1024 * 1024 * 1024));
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
        let stopped = facts_from_dominfo(&info.replace("running", "shut off"), 64, None);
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
    fn domain_states_are_the_two_the_ide_acts_on_and_the_rest() {
        assert_eq!(DomainState::parse("running\n"), DomainState::Running);
        assert_eq!(DomainState::parse("shut off"), DomainState::ShutOff);
        assert_eq!(
            DomainState::parse("paused"),
            DomainState::Other("paused".into())
        );
    }

    /// The connection is the domain, and the URI names the rootless
    /// socket of the guest's user through the ssh forward.
    #[test]
    fn a_vm_is_reached_as_core_through_its_forward() {
        let vm = Vm {
            domain: "taste-799f-k7m2qx".into(),
            ssh_port: 40022,
            workspace_root: "/work/proj".into(),
            state: DomainState::ShutOff,
            cloud: None,
        };
        assert_eq!(vm.connection(), "taste-799f-k7m2qx");
        assert_eq!(
            vm.podman_uri(),
            "ssh://core@127.0.0.1:40022/run/user/1000/podman/podman.sock"
        );
        assert!(vm
            .disk_path()
            .ends_with("guests/machines/taste-799f-k7m2qx.qcow2"));
        assert!(vm
            .credentials_dir()
            .ends_with("guest/taste-799f-k7m2qx.credentials"));
    }
}
