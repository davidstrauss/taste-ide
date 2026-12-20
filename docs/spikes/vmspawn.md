# Spike: the IDE's VMs under systemd-vmspawn, not libvirt

On 2026-12-01 GNOME Boxes, quitting, saved every running machine in the
user's session libvirt to disk — the IDE's VMs among them, since Boxes
treats `qemu:///session` as its own. tutorial-1's checkout went dark
("Checkout unreachable — its VM is not answering"), and one of hetchy's
VMs sat in the same saved state. David asked that VM management move to
systemd's own tools, and that what Ignition did be done with systemd
credentials, with ssh served over vsock ("Oh, I love that change,
actually").

This note is the spike, done by hand on this host (Fedora 45, systemd
262.1, `systemd-vmspawn` and user-mode `systemd-machined`) against a
throwaway overlay on the existing golden base
(`taste-base-45.20261030.3.1-x86_64-r2`, Fedora CoreOS 45.20261030.3.1,
guest systemd 262-3), and the plan it leads to.

## What was proved

1. **A VM runs rootless as a user service.** `systemd-run --user
   --unit=… -- systemd-vmspawn --user --keep-unit --machine=NAME
   --image=overlay.qcow2 --image-format=qcow2 --ram=2G --cpus=2 --tpm=no
   --network-user-mode --console=headless --load-credential=…` boots the
   golden base's overlay, registers it with the user's machined
   (`machinectl --user list`, class `vm`, `VSockCID=` in `show`), and
   keeps running after the command that started it returns. libvirt does
   not see it — `virsh -c qemu:///session list --all` lists nothing —
   so Boxes cannot save it.
2. **Credentials are the configuration channel.** vmspawn passes each
   `--load-credential` as an SMBIOS type 11 string, and the guest's PID 1
   receives them (`Received regular credentials: … tmpfiles.extra …`).
   That is the transport VMs made from the golden base already use for
   their identity (`provision::guest_credentials`), so it carries over as
   it is; `fw_cfg`'s 55-byte name limit stops mattering. vmspawn adds
   three of its own: `ssh.ephemeral-authorized_keys-all`,
   `systemd.unit-dropin.sshd-vsock@.service`, and `vmm.notify_socket`.
   A one-shot unit passed as `systemd.extra-unit.NAME`, pulled in by a
   `systemd.unit-dropin.multi-user.target` drop-in, ran at boot — which is
   how everything below was seen without a way in.
3. **The devices are the ones the IDE wants.** vmspawn's QEMU config has
   `virtio-balloon` with `free-page-reporting = "on"` (what
   `provision::GUEST_BALLOON` asks libvirt for), `-cpu max` under KVM,
   virtio-rng, a vmgenid, OVMF (the CoreOS qcow2 boots under UEFI), and a
   QMP monitor vmspawn keeps for itself. A TPM (swtpm) is attached unless
   `--tpm=no`, which the IDE's guests do not need.
4. **The machine has a documented control interface.** vmspawn's
   `control` socket (`/run/user/UID/systemd/vmspawn/NAME/control`) serves
   the varlink interface `io.systemd.MachineInstance`: `Terminate`,
   `PowerOff`, `Reboot`, `Pause`, `Resume`, `Describe` (`running`,
   `status`), `SubscribeEvents`, and attaching a storage volume to the
   running machine. `PowerOff` shut the guest down cleanly in a second.
5. **ssh over vsock works — once SELinux lets it.** The guest's
   `systemd-ssh-generator` makes `sshd-vsock.socket` (`ListenStream=
   vsock::22`, `Accept=yes`), and it failed: `Failed to create listening
   socket (vsock::22): Permission denied`. Fedora CoreOS 45 carries
   `selinux-policy-44.6-1.fc44`, older than its systemd 262, and the
   denials are `dontaudit`ed, so nothing says so until `semodule -DB`.
   With dontaudit off, a real session needs exactly:

   ```
   (allow init_t self (vsock_socket (listen accept)))
   (allow sshd_auth_t init_t (vsock_socket (getattr read write)))
   (allow sshd_session_t init_t (vsock_socket (getattr read write)))
   ```

   With that module loaded and SELinux enforcing, the socket listens and
   `ssh -o ProxyCommand="/usr/lib/systemd/systemd-ssh-proxy %h %p" -o
   ProxyUseFdpass=yes root@vsock/CID` gets in. (Not ordering: the vsock
   transport module was loaded before the socket started.) This is a
   policy gap worth reporting to Fedora.
6. **podman goes through ssh's own socket forwarding.** podman's remote
   connection takes `ssh://host:port` or `unix://`, not vsock, and
   `systemd-socket-proxyd` does not take vsock addresses (it tried to
   resolve `vsock:CID:22` as a host name); `systemd-ssh-proxy` only passes
   a connected fd back to ssh. So a user service per VM runs `ssh -N -L
   /run/user/UID/…/podman.sock:<guest podman socket>` over vsock
   (`StreamLocalBindMask=0177`, so the socket is the user's alone), and
   podman connects to `unix://` that. `podman --remote --url unix://…
   run --rm fedora-minimal:45` ran a container in the guest. Every other
   ssh use — the IDE's commands, rsync, git pushing into the guest — goes
   to `vsock/CID` through the proxy directly, with the IDE's own key; ssh
   stays end to end, and no TCP port is open for any of it.

7. **Stock Fedora CoreOS needs no Ignition at all** (checked the next
   day against `fedora-coreos-45.20261030.3.1-qemu.x86_64.qcow2`, verified
   against the stream's sums). Booted with no Ignition config, it came up
   with SELinux enforcing, configured entirely by credentials:
   `tmpfiles.extra` set the hostname, wrote core's key into
   `.ssh/authorized_keys.d/`, made core linger, enabled core's
   `podman.socket` with an `L+` symlink into `sockets.target.wants`
   (directories owned by core), masked zincati with an `L+` to
   `/dev/null`, and wrote the vsock policy's CIL; a
   `systemd.extra-unit.taste-vsock-policy.service` (`DefaultDependencies=
   no`, after `local-fs.target` and the tmpfiles setup, before
   `sshd-vsock.socket`), pulled in by a `systemd.unit-dropin.sockets.
   target`, installed the module, so ssh over vsock worked on the very
   first boot. ssh in as core took 42 s from the start, and a rootless
   container ran as core. So the golden base's builder can drop Ignition
   as VMs already have.

   One thing vmspawn must be told: **`--pass-ssh-key=no`.** Its own
   `systemd.unit-dropin.sshd-vsock@.service`, sent unless told not to,
   runs sshd with `AuthorizedKeysFile=/run/sshd-vsock-%i/authorized_keys
   .ssh/authorized_keys`, which drops the `.ssh/authorized_keys.d/*` that
   CoreOS adds and the IDE writes into. Without it, the guest's own
   drop-in applies, and core's key works.

What was not checked: the vmgenid/clock behaviour after a host suspend.

## What maps to what

| libvirt today | under vmspawn |
|---|---|
| domain XML (`provision::domain_xml`) | the vmspawn argv, built from a typed spec, and a `machine.json` beside the disk holding what the XML held (workspace, size, credentials, CID) |
| `virsh define` / `start` | `systemd-run --user --unit=taste-vm-NAME … systemd-vmspawn --user --keep-unit` |
| `virsh list --all` | the `machine.json` files (defined) and `machinectl --user list` (running) |
| `virsh domstate` | the unit's state, and `MachineInstance.Describe` |
| `virsh shutdown` / `destroy` | `MachineInstance.PowerOff` / `Terminate` |
| managed save (what Boxes did) | does not exist: a stopped VM is stopped |
| passt `<portForward>` to ssh | vsock ssh through `systemd-ssh-proxy`; a pinned `--vsock-cid` per VM |
| podman over `ssh://127.0.0.1:PORT` | podman over a forwarded `unix://` socket, a user service per VM |
| `virsh domstats` | the unit's cgroup (CPU, memory, I/O); network from the guest (`/proc/net/dev`, as the port counters are read) |
| deferred shutdown after the window closes | a transient user timer that calls `PowerOff`, stopped to cancel |
| `virsh blockresize` while running | **no equivalent**: `--grow-image=` at the next start, with the guest's `growpart` after; or a larger sparse virtual size from the start |
| `<sysinfo type='fwcfg'>` Ignition for the golden base's builder | credentials: `tmpfiles.extra`, `sysusers.extra`, `systemd.extra-unit.*`, `systemd.unit-dropin.*` |

## The plan

1. **Guest first, still under libvirt.** The vsock SELinux module goes
   into the golden base, with `REVISION` raised, and libvirt's domains get
   a vsock device, so ssh over vsock is proved in the VMs people use before
   the host side changes.
2. **The host side behind the same surface.** A `provision::Vmspawn`
   session with `LibvirtSession`'s methods (`create`, `start`, `state`,
   `wait_ready`, `stop`, `power_off`, `destroy`, `list`, `facts`,
   `domstats`, `shutdown_deferred`, `grow_disk`), the argv and
   `machine.json` built and tested as values, the podman forward as its
   own user service, and `keys.ssh_argv` aimed at `vsock/CID`. Run on the
   host through `taste_core::podman::host_argv`, as `virsh` is now, so the
   Flatpak path is unchanged. **Done (2026-12-02), as part B, and libvirt
   with it (step 5).** `provision::VmSession` is that session:
   `vmspawn_argv` and `MachineRecord` (`<name>.machine.json` beside the
   disk) are the values; a VM is `taste-vm-<name>.service`, its podman
   forward `taste-podman-<name>.service`, bound to it, onto
   `$XDG_RUNTIME_DIR/taste-ide/vm-<name>/podman.sock` (`RuntimeDirectory=`,
   so it goes with the unit); `keys::SshAddr` is `vsock%CID` for a VM here
   and the tunnel's port for a cloud host, through ssh, git (scp-like
   `core@vsock%CID:/path`, since git decodes a `%` in an `ssh://` URL), the
   tunnels, and `known_hosts`. Powered off and terminated through
   `machinectl --user`, which documents both for vmspawn's VMs, rather
   than vmspawn's control socket, whose path its man page does not give.
   The deferred shutdown is a transient user timer (`systemd-run --user
   --on-active=`), stopped to cancel. The counters are the unit's
   (`CPUUsageNSec`, `IOReadBytes`, `IOWriteBytes`, with `IOAccounting=yes`),
   memory the cgroup's `anon` rather than `MemoryCurrent`, which counts the
   host page cache qemu's writes pass through, and the network the
   guest's `/proc/net/dev`. Disks are made at the host filesystem's size
   (up to 256 GiB since the second review, below), sparse, and the guest's root grown to fill it in the tuning; the host's
   room is watched in growth's place. Running it found four more things:
   vmspawn keeps the firmware's variables in `<disk>.efinvramstate` unless
   told `--efi-nvram-state=off`, which a Fedora CoreOS guest does not need;
   `systemd-run` expands `$` in a command unless given
   `--expand-environment=no`; the guest's dead man's switch counted ssh
   sessions on TCP port 22, and the podman forward is one ssh that lives as
   long as the VM, so it counts clients of podman's socket instead
   (`ss -x`), which the keeper's exec is; and qemu's user-mode network puts
   this host's loopback at the guest's gateway, 10.0.2.2, inside the
   10.0.0.0/8 the egress ruleset already refuses — the live test now
   probes it. The live test passed on the first run: ready in 36 s from
   the golden base, and nothing left after.
3. **The golden base without Ignition.** The builder boots stock CoreOS
   with what `provision::ignition` says turned into credentials, as
   finding 7 did by hand. **Done, ahead of step 2, under libvirt
   (2026-12-01).** `provision::guest_credentials` is the one builder:
   on a golden base only who the VM is, and on CoreOS as it ships — the
   builder, and a VM whose golden base could not be prepared — the whole
   guest, in two layers, because PID 1 has loaded its units before
   tmpfiles runs where Ignition wrote before PID 1 started: everything
   written to the disk by `tmpfiles.extra` (files, units, `systemctl`'s
   links and masks, a preset, core's lingering and podman socket), and what must
   hold on that boot as `systemd.extra-unit.*` (the IDE's units, the
   vsock policy's installer) and `systemd.unit-dropin.*`
   (`multi-user.target~taste` wanting the timers and nftables,
   `sockets.target~taste` the installer, and a drop-in on each masked
   unit skipping it once tmpfiles has written its mask), with
   `sysctl.extra`. An empty `systemd.extra-unit.zincati.service`, which
   systemd-debug-generator(8) documents as a mask, is not one in 262: it
   arrived empty and was written out as a one-byte unit, `bad-setting`
   rather than masked, and first boot's preset-all logged a refusal.
   The preset is load-bearing: a golden base's machine-id is
   `uninitialized`, so every VM made from it applies the preset policy at
   its first boot, and without `20-taste.preset` Fedora's `disable *`
   turned nftables and the IDE's timers off — the first live run's
   container reached 192.168.1.1. Ignition had been writing the same, as
   `20-ignition.preset`. libvirt
   passes them as SMBIOS OEM strings — any name, but on qemu's command
   line — except the private host key, the one secret, which goes as a
   `fw_cfg` file named `tmpfiles.ssh-host-key` and is written by an
   `f+^` line. `golden::REVISION` is 3. A cloud host keeps Ignition
   (`provision::cloud_ignition`), since Compute Engine has no credential
   channel; a test holds it to the credentials' files.
4. **Moving the VMs people have.** Each libvirt domain the IDE made
   (`made_here`) has its disk adopted — its XML read into `machine.json`,
   any managed save discarded, the domain undefined, the disk kept — and
   boots under vmspawn. A cold boot: containers start again, checkouts are
   on the disk. **Not needed:** every libvirt VM of the IDE's on the one
   host it ran on was deleted before part B, so it replaced libvirt
   outright.
5. **libvirt out.** The libvirt code, `30-libvirt-ssh-proxy.conf`'s
   reason for being, and the docs that commit to user-session libvirt
   (CLAUDE.md, ENVIRONMENTS → Phase 2 and the substrate tables) go.
   A host whose systemd has no `vmspawn --user` or no
   `io.systemd.MachineInstance` refuses with the reason, as a host with
   no VM support does now; 262 is what this was proved on. **Done with
   step 2:** `VmSession::available` refuses a vmspawn older than 262
   (`provision::MIN_SYSTEMD`), and a host without the user's systemd and
   machined answering, KVM, vsock, systemd's ssh proxy, qemu, or
   `qemu-img`, each by name. The libvirt packages themselves are the
   host's business.

Disks, settled by David on 2026-12-02: large and auto-growing, but not
reserved on the host up front ("Giving them large disks that auto-grow is
fine. I just don't want it all reserved on my host machine up front") —
so a qcow2 with a large virtual size, sparse, its file growing as the
guest writes. Network counters come from the guest, over the same ssh
the port counters take; they have been enough.

## The review after (2026-12-02)

A security review of part B found five things the move had brought in or
left as they were, fixed the same day:

- **IPv6 reached this host's loopback.** qemu's user-mode network has
  IPv6 on, numbers the guest in site-local `fec0::/64`, and answers at
  `fec0::2` with this host's `::1` — where every project's port tunnels
  and relays listen. The egress ruleset refused only `fc00::/7` and
  `fe80::/10`, so a container reached it. IPv6 TCP and UDP now go to
  global unicast, `2000::/3`, or nowhere (ICMPv6 spared, for neighbour
  discovery); `100.64.0.0/10` joined the refused IPv4 ranges; and DNS is
  let through to the user-mode network's resolvers, `10.0.2.3` and
  `fec0::3` (a cloud host's metadata server on a cloud host), rather than
  to port 53 anywhere. The ruleset is the IDE's rather than the golden
  base's: a VM made from a golden base is told it by its credentials at
  every boot, and the tuning loads it into one made before. The live
  test probes `[fec0::2]` from a container and from the guest.
- **ssh read the user's own config.** Every ssh the IDE runs passes `-F
  none`, `ForwardAgent=no`, and `ForwardX11=no`, and those that forward
  nothing `ClearAllForwardings=yes` (`keys::Keys::trust`).
- **vmspawn copied the credentials, the private host key among them,
  under `/var/tmp`**, which outlives a crash. The path is vmspawn's own
  (`/var/tmp/vmspawn-smbios-XXXXXX` is in the binary; `TMPDIR` was tried
  and ignored), so the unit gets a `/var/tmp` of its own, a tmpfs
  (`TemporaryFileSystem=`, a mount namespace that a user unit takes with
  a user namespace), gone with the unit however it ends.
- **The serial log had no bound**: the unit appends (`append:`, so the
  IDE may cut it short under a running VM), the IDE empties it before
  each start and past 32 MiB, and reads it a chunk at a time, in lines of
  at most 16 KiB.
- **A guest's network counters could overflow** the IDE's sums, a panic
  in a debug build; they saturate.

A second review the same day, of the disks and the guest's tuning, found
five more, fixed the same day:

- **A guest could fill the host.** The host's room was watched only to
  clear shut-off VMs and to say so; nothing stopped the VM that was
  writing, and a build writes sixteen gibibytes in half a minute. vmspawn
  sets no `werror`, so qemu meets ENOSPC by pausing the guest, which no
  documented interface shows (the unit stays `active`) and which then
  ignores the power-off. Now the host is looked at every three seconds,
  and under the desktop's ten-gibibyte floor the VMs writing a mebibyte a
  second or more are frozen, the busiest first, with `systemctl --user
  freeze` on their units (documented since 246, the cgroup freezer, so
  qemu stands still), and thawed once the host is six gibibytes past the
  floor (`sizing::disk_guard`, `VmSession::guard_disk`). A frozen VM is
  `VmState::Paused`, read off the unit's `FreezerState`, and says why on
  its row, amber, and in the app log. A power-off thaws first (systemd
  thaws only for a job of its own, and machined's power-off goes to
  vmspawn, frozen with qemu), and the deferred shutdown waits a minute for
  its guests and then terminates any still up — the qemu-paused one
  included.
- **Freed space came back every six hours.** The guest's tidy trims
  hourly now, and a host short of room trims every running guest over its
  ssh before it clears any VM (`VmSession::trim_guests`).
- **A disk the host's size** — 928 GiB here — grew the golden base's
  12 GiB root some eighty-fold, into some three hundred allocation groups,
  past the 256 GiB qemu's default L2 cache covers, and let journald size
  itself to four gibibytes. Disks are made at most 256 GiB
  (`sizing::DISK_VIRTUAL_MAX_GIB`; a disk made before keeps its size), and
  the guest's journal is held to 256 MiB (`GUEST_JOURNALD_CONF`).
- **A release published mid golden build** pruned the base under the
  builder and the golden base just made: the prune now counts the
  builder's overlay as a user and passes over a base whose lock is held,
  and `VmSession::create` holds its base's lock until its disk is on it.
- **The tuning's GRUB step** ran under `set -e`, so a failing `mv` or
  remount ended the whole tuning and could leave `/boot` writable; it now
  closes `/boot` whatever happened, sets `changed` only for a write that
  landed, and says what failed, which `tune_guest` logs at warn.

A third review the same day, of the VM's lifecycle, found ten more,
fixed the same day:

- **A stop of the VM's unit was a power cut.** systemd-vmspawn meets
  `SIGTERM` by halting qemu — "Trying to halt qemu. Send SIGTERM again to
  trigger vmspawn to immediately terminate.", measured on 262.1 against a
  throwaway overlay of the golden base: the guest's console ends at its
  login prompt, no shutdown — and the unit's default
  `KillMode=control-group` sent `SIGTERM` to qemu itself besides, so
  `KillMode=mixed` alone would not have saved it. Every `systemctl --user
  stop` was one: the IDE's fallbacks, the sweep, and the user's manager at
  every logout and host shutdown. The unit now has an `ExecStop=` that asks
  machined for the power-off and, when it was taken, waits for vmspawn
  with util-linux's `waitpid` (40 s), `KillMode=mixed`, and
  `TimeoutStopSec=50s`, inside the user manager's minute
  (`provision::vm_unit_stop`). A stop of an idle guest's unit took 0.8 s
  and its console ends on `reboot: Power down`; a guest that went down by
  itself has no power-off to wait for, and the line succeeds without
  failing the unit. A frozen unit cannot be stopped at all ("Cannot
  perform operation on frozen unit"), so the IDE's stops thaw first.
- **Two bring-ups of one VM raced**: each read it shut off and ran
  `systemd-run`, and the second failed on the unit the first had made. A
  per-VM async lock holds `ensure_running` one at a time, and "already
  loaded" with the unit up is success, for a bring-up from another window.
- **A VM could lose its pinned host key.** `create` wrote the record before
  the pin, and the pin was a read-modify-write of `known_hosts` with no
  lock, so two VMs made or removed together could drop each other's line —
  and a VM with none waited out the whole ready timeout at every bring-up,
  ssh's "Host key verification failed." going to `/dev/null`. The pin is
  written first and again at every bring-up, `known_hosts` is rewritten
  under a file lock with a synced rename (`Keys::edit_known_hosts`), and a
  failed bring-up says what ssh said last, and the podman forward's state,
  result, and last journal lines.
- **A relaunch as the deferred shutdown fired** took a guest going down for
  one up: transient timers stay `active (elapsed)` after firing, so the
  cancel reported one it could not cancel, and a guest powering off stays
  `active` until qemu exits. The timer goes when it fires
  (`RemainAfterElapse=no`), and a shutdown that has gone out is waited for,
  up to three minutes, before its VMs are started again — at the top of
  every reconcile and in every bring-up (`settle_deferred_shutdown`).
- **Disposal judged a snapshot**: a VM another window brought into use
  between the listing and the removal lost its disk. A removal for room or
  age now goes through `VmSession::dispose`, which re-checks shut-off, the
  marker, and the owner at the moment, under the bring-up's lock in this
  process and the VM's use lock (`<name>.lock`, a `flock`) across windows,
  which a bring-up holds from withdrawing the marker until its unit has
  started; it never terminates.
- **Records** are synced, file and directory, and one that cannot be read
  is said in the app log and by the sweep, which leaves it and its disk.
- **The orphan sweep** terminated any running VM unit whose record it could
  not see — another install's, or one outside the Flatpak's view. It now
  judges only records in this install's disks and builder directories, and
  asks the host whether the record exists.
- **The disk sparkline counted every byte twice** on an encrypted disk:
  systemd's `IOWriteBytes` sums every device in `io.stat`, and the LUKS
  mapping (252:0) and the NVMe under it (259:0) were equal to the byte.
  The meter reads `io.stat` itself and counts only devices with nothing
  stacked on them or their partitions. A part of a reading that failed is
  `None`, not zero, so the next good one is a baseline rather than
  everything since boot in one bucket; a unit not up is an error; and the
  timed-out ssh reads are killed with their future. The disk guard's write
  rates still read `IOWriteBytes`, doubled on such a disk, which makes it
  freeze at half the rate it means to.
- **A stopped VM was never started again** by an environment's Start: the
  Resources Stop put its substrate back, and `wake_vm_of` took any
  substrate for a running VM. It asks the VM's state now. And starting a VM
  that is down — reopening a workspace, a placement choosing it, the
  Resources Start — is refused when the host has no room for its memory,
  as making one is.
- **The paused row**, never looked at until a probe posed it
  (`TASTE_PROBE_VM=paused`): the pause glyph in the kind's place was the
  heaviest glyph on the row, said nothing of a VM, and read as one more of
  the transport buttons at the row's end. The VM's glyph stays, with an
  amber pause on its screen.

## After: the VMs outlive the window (2026-12-02)

David, the same day: "Can we make envs degrade gracefully if the IDE
detaches? … let things continue running while the IDE is detached. For
cloud VMs, I'd like to let them run for at least a week on their own";
and "I explicitly want to allow an agent to continue working and builds
to continue running through an IDE restart." So the deferred shutdown of
the reviews above no longer powers anything off on its own clock, and the
guest decides:

- **The guest's idle power-off is the policy, in one place**, however the
  IDE left (`provision::GUEST_IDLE_OFF_SCRIPT`). Once the IDE has gone (no
  client on podman's socket, or no ssh session on a cloud host), a VM here
  powers off after thirty minutes quiet, counted from the later of the IDE
  leaving and the last busy minute, or eight hours after the IDE left; a
  cloud host a week after, busy or not. Quiet is no fresh busy marker
  (`taste_core::busy`: `<until> <reason>`, until on the boot clock, under
  `/tmp/taste-busy/` in a container or `/run/taste-busy/` in the guest,
  read as `core` through `/proc/<pid>/root`) and, failing one, `core`'s
  user manager's cgroup under a twentieth of a CPU for the minute. Its
  state is `/run/taste-idle/state`, which the launch sweep reads. A
  keeper (`taste-keep`, agent-continuity.md phase 5) is a client of
  podman's socket too, and is not the IDE: it writes
  `/run/user/1000/taste-keeper` once it has attached, the guest counts the
  IDE gone while that is there, and a returning window removes it at its
  reconcile.
- **The deferred shutdown is a watcher.** Its timer fires every minute; its
  service asks each of the workspace's marked guests whether it is due,
  and re-checks and powers off one that is, and the guest gives it three
  minutes before powering itself off. The marker is a record of a fact
  now — `<name>.synced-at-exit`, "this VM's work was all synced back at
  IDE exit", with the time and what was compared — and one whose re-check
  never ran is not believed, nor one whose VM's state moved since, and a VM met running comes back clean only when the
  close's look, taken again, reports the same (`disposable::note_return`).
- **The launch sweep** stops another project's unowned VM only when its
  guest says it is past its time, quiet, or says nothing, and names on
  its startup step the ones it left at work.

Measured on the live test's VM: a command started as `ide_exec` starts one
(an attached `podman exec` through the forwarded socket) and one started
detached, as a task is, both go on once their client is killed, the first
printing throughout without stalling. What stays for the work on agents
that outlive the IDE: the agent's own process (started with its stdin
attached, which ends with its client), the agent host's marker during a
turn and the keep-awake lease, and an `ide_exec` job's output and handle
for the next IDE.

The close also brings every other environment that is up home before it
records anything: its commits fetched into its peer and its uncommitted
work snapshotted, all at once, each held to twenty seconds
(`EnvironmentRegistry::bring_home_for_close`), stopping nothing. The
agent-continuity handover is to come after that and before the record.
