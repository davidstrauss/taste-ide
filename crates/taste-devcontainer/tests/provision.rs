//! The provisioner, against the real systemd-vmspawn.
//!
//! Separately gated from every other live test in this repo, and
//! deliberately so: these need **KVM**, vsock, and the user's own systemd
//! and machined, which the devcontainer the rest of the suite builds in
//! does not have, and they download a gigabyte and boot a VM. `--ignored` alone is the wrong gate —
//! it is the gate for "needs podman", and podman is everywhere these tests
//! are not.
//!
//! ```sh
//! # in the devcontainer: build it, and ask cargo where the binary is
//! cargo test -p taste-devcontainer --test provision --no-run --message-format=json \
//!   | grep -o '"executable":"[^"]*"'
//! # on the host, the path it printed:
//! TASTE_PROVISION_TESTS=1 target/debug/build/taste-devcontainer/<hash>/out/provision-<hash> \
//!   --ignored --nocapture --test-threads=1
//! ```
//!
//! Ask rather than guess: the binary is not under `target/debug/deps/`
//! with this toolchain's cargo (1.100), and where it is carries a hash.
//!
//! **This is the first real boot, and it is run by a person.** It fetches
//! the pinned Fedora CoreOS image if this host has never had it (about a
//! gigabyte), creates a VM sized for this host, boots it, and proves the
//! things the whole design rests on: the VM is a service of the user's
//! that outlives what started it, the guest is a different kernel from the
//! host, podman in the guest answers over the registered connection, and a
//! container in the guest cannot reach the user's own network or this
//! host's loopback. Then it takes the VM down again and checks that nothing
//! is left — the connection, the disk, the record, the units, the socket.
//!
//! What it does not clean up is the base image, which is the point of
//! having one: the next VM on this host boots without a download.

use std::path::Path;
use std::time::Duration;

use std::sync::Arc;

use taste_core::environment::EnvironmentId;
use taste_core::{EventBus, ExecContext};
use taste_devcontainer::provision::{self, Vm, VmSession, VmState};
use taste_devcontainer::sizing::Sizing;
use taste_devcontainer::{DevcontainerConfig, EnvironmentRegistry, Substrate, SupervisorState};

fn enabled() -> bool {
    std::env::var("TASTE_PROVISION_TESTS").is_ok_and(|v| v == "1")
}

macro_rules! require_provision_tests {
    () => {
        if !enabled() {
            eprintln!(
                "SKIP: set TASTE_PROVISION_TESTS=1 to run the provisioner tests \
                 (they need /dev/kvm, systemd-vmspawn --user, and boot a VM)"
            );
            return;
        }
    };
}

/// Takes the VM down however the test ends, so a failed assertion does not
/// leave a guest running and a gigabyte of disk behind.
struct Cleanup {
    session: VmSession,
    vm: Option<Vm>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(vm) = self.vm.take() {
            // A failed run must not destroy its evidence: the guest's
            // serial console is the one record of a boot that did not
            // reach sshd, so it is printed here before anything is removed.
            if std::thread::panicking() {
                // Lossily: the firmware's and GRUB's output is not UTF-8.
                match std::fs::read(vm.serial_log_path()) {
                    Ok(bytes) => {
                        let text = String::from_utf8_lossy(&bytes);
                        let lines: Vec<&str> = text.lines().collect();
                        let start = lines.len().saturating_sub(60);
                        eprintln!(
                            "--- serial console of {} (last {} lines) ---",
                            vm.domain,
                            lines.len() - start
                        );
                        for line in &lines[start..] {
                            eprintln!("{line}");
                        }
                        eprintln!("--- end of serial console ---");
                    }
                    Err(e) => eprintln!("no serial console for {}: {e}", vm.domain),
                }
            }
            // TASTE_PROVISION_KEEP=1 leaves the VM running for a person to
            // inspect: its serial log, `machinectl --user status`, or ssh
            // with the workspace's key. Destroy it by hand afterwards.
            if std::env::var("TASTE_PROVISION_KEEP").is_ok_and(|v| v == "1") {
                eprintln!(
                    "TASTE_PROVISION_KEEP=1: leaving {} (ssh over {}) for inspection",
                    vm.domain, vm.ssh
                );
                return;
            }
            let session = self.session.clone();
            let handle = std::thread::spawn(move || {
                let runtime = tokio::runtime::Runtime::new().unwrap();
                runtime.block_on(async {
                    if let Err(e) = session.destroy(&vm).await {
                        eprintln!("cleanup: destroying {}: {e:#}", vm.domain);
                    }
                });
            });
            let _ = handle.join();
        }
    }
}

/// A host command's output, which this test runs on the host itself.
fn host(argv: &[&str]) -> String {
    let output = std::process::Command::new(argv[0])
        .args(&argv[1..])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}

async fn podman_in(vm: &Vm, args: &[&str]) -> Result<String, String> {
    let mut argv = vec!["-c", vm.connection()];
    argv.extend_from_slice(args);
    let output = tokio::process::Command::new("podman")
        .args(&argv)
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// One argument for a shell, whatever it holds.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// The IDE's end of the channel, as small as the reach probe allows: the
/// MCP `ping`'s id echoed back in a result, and the auth proxy's 401 for a
/// request with no credential — each the answer
/// [`taste_devcontainer::channel::REACH_PROBE`] waits for.
struct ReachServices;

impl taste_devcontainer::ChannelServices for ReachServices {
    fn serves(&self, _: taste_devcontainer::Service) -> bool {
        true
    }

    fn accept(
        &self,
        _: &EnvironmentId,
        service: taste_devcontainer::Service,
        stream: taste_devcontainer::ChannelStream,
    ) {
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let (read, mut write) = tokio::io::split(stream);
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let reply = match service {
                    taste_devcontainer::Service::Mcp => {
                        let id = line
                            .split("\"id\":")
                            .nth(1)
                            .and_then(|rest| rest.split(&[',', '}'][..]).next())
                            .unwrap_or("null")
                            .trim()
                            .to_string();
                        format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}\n")
                    }
                    taste_devcontainer::Service::Auth if line.is_empty() => {
                        "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n".to_string()
                    }
                    _ => continue,
                };
                if write.write_all(reply.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
    }
}

/// The whole lifecycle, once, against the machine this runs on.
#[tokio::test]
#[ignore = "live: needs TASTE_PROVISION_TESTS=1 (KVM, systemd-vmspawn, network, boots a VM)"]
async fn a_vm_is_provisioned_isolates_and_is_taken_down() {
    require_provision_tests!();

    let session = VmSession::new();
    session
        .available()
        .await
        .expect("this host must be able to provision");

    // A workspace of this test's own, so its pool is empty and its keys
    // are fresh, and so nothing here touches a real project's state. It is
    // a repository with one commit, because the second half of this test
    // places an environment of it in the VM.
    let workspace = tempfile::tempdir().unwrap();
    let root: &Path = workspace.path();
    {
        let repo = git2::Repository::init(root).unwrap();
        // The author is the repository's own, as for any project: nothing
        // takes one from the machine (CLAUDE.md → House rules), so a commit
        // made in the VM below has nobody to sign as without it.
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "t").unwrap();
        config.set_str("user.email", "t@t").unwrap();
        std::fs::write(root.join("base.txt"), "base\n").unwrap();
        let mut index = repo.index().unwrap();
        index
            .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("t", "t@t").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
            .unwrap();
    }
    assert!(session.list(root).await.unwrap().is_empty());

    let sizing = Sizing::for_host();
    eprintln!(
        "creating a VM: {} vCPU, {} MiB, a sparse disk of up to {} GiB",
        sizing.vcpus,
        sizing.memory_mib,
        taste_devcontainer::sizing::disk_ceiling_gib(&provision::disks_dir())
    );
    let started = std::time::Instant::now();
    let vm = session
        .create(
            root,
            &sizing,
            Arc::new(|fetch: taste_core::GuestImageFetch| {
                if fetch.total > 0 && fetch.done % (64 * 1024 * 1024) < 1024 * 1024 {
                    eprintln!(
                        "  guest image ({:?}): {} / {} MiB",
                        fetch.phase,
                        fetch.done >> 20,
                        fetch.total >> 20
                    );
                }
            }),
        )
        .await
        .expect("create");
    let mut cleanup = Cleanup {
        session: session.clone(),
        vm: Some(vm.clone()),
    };
    eprintln!("made {} in {:.1?}", vm.domain, started.elapsed());
    assert!(vm.domain.starts_with(&provision::vm_prefix(root)));
    assert_eq!(vm.state, VmState::ShutOff);

    // The pool sees it, with the address and the workspace read back from
    // its record rather than remembered.
    let listed = session.list(root).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].domain, vm.domain);
    assert_eq!(listed[0].ssh, vm.ssh);
    // Sparse: as large as the host's disk, and nothing of it reserved.
    let disk = std::fs::metadata(vm.disk_path()).unwrap();
    {
        use std::os::unix::fs::MetadataExt as _;
        assert!(
            disk.blocks() * 512 < 64 * 1024 * 1024,
            "a new disk takes {} bytes of the host's",
            disk.blocks() * 512
        );
    }
    assert_eq!(
        listed[0].workspace_root.canonicalize().unwrap(),
        root.canonicalize().unwrap()
    );

    // Up, with a connection that answers.
    let booted = std::time::Instant::now();
    let facts = session.ensure_running(&vm).await.expect("boot");
    eprintln!("ready in {:.1?}: {}", booted.elapsed(), facts.summary());
    assert!(facts.running);
    assert_eq!(facts.cpus, u64::from(sizing.vcpus));
    assert_eq!(facts.memory_mib, sizing.memory_mib);
    assert!(facts.host_storage_bytes.is_none_or(|b| b > 0));

    // A service of the user's own, not a child of this process: it outlives
    // whatever started it, as a closed window's VM must for its deferred
    // shutdown.
    let unit = provision::vm_unit(&vm.domain);
    let shown = host(&[
        "systemctl",
        "--user",
        "show",
        "--property=ActiveState,MainPID,ControlGroup",
        &unit,
    ]);
    eprintln!("{unit}: {}", shown.replace('\n', " "));
    assert!(shown.contains("ActiveState=active"), "{shown}");
    assert!(
        shown.contains("/user@"),
        "under the user's manager: {shown}"
    );
    let main_pid: u32 = shown
        .lines()
        .find_map(|l| l.strip_prefix("MainPID="))
        .and_then(|pid| pid.parse().ok())
        .expect("the unit has a main process");
    let mut ancestor = main_pid;
    while ancestor > 1 {
        assert_ne!(
            ancestor,
            std::process::id(),
            "the VM is this process's child"
        );
        ancestor = std::fs::read_to_string(format!("/proc/{ancestor}/stat"))
            .ok()
            .and_then(|stat| {
                stat.rsplit_once(')')?
                    .1
                    .split_whitespace()
                    .nth(1)?
                    .parse()
                    .ok()
            })
            .unwrap_or(1);
    }
    assert!(host(&["machinectl", "--user", "list"]).contains(&vm.domain));

    // The guest was brought up to date as it came up: its root grown to
    // fill its disk, and its dead man's switch the one that knows the
    // podman forward is no sign of life.
    let keys = taste_devcontainer::keys::Keys::for_workspace(root);
    let in_guest = |remote: &[&str]| {
        let (program, argv) = keys.ssh_argv(vm.ssh, remote.iter().copied());
        let output = std::process::Command::new(program)
            .args(argv)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let root_size: u64 = in_guest(&["df", "-B1", "--output=size", "/var"])
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .next_back()
        .expect("the guest says how large its root is");
    eprintln!("guest root: {} GiB", root_size >> 30);
    assert!(
        (root_size >> 30) + 4 >= facts.disk_ceiling_gib,
        "the guest's root is {} GiB of a {} GiB disk",
        root_size >> 30,
        facts.disk_ceiling_gib
    );
    assert!(
        in_guest(&["cat", provision::GUEST_IDLE_OFF_SCRIPT_PATH]).contains("podman.sock"),
        "the guest's idle power-off is not the current one"
    );
    // Its disk is capped, and its journal held to the cap's size.
    assert!(
        facts.disk_ceiling_gib <= taste_devcontainer::sizing::DISK_VIRTUAL_MAX_GIB,
        "a {} GiB disk",
        facts.disk_ceiling_gib
    );
    assert!(
        in_guest(&["cat", provision::GUEST_JOURNALD_CONF.0]).contains("SystemMaxUse=256M"),
        "the guest's journal is not capped"
    );

    // Frozen, as the disk guard freezes a VM writing the host full, through
    // the same calls: paused, as its unit says, with nothing asked of the
    // guest; then thawed, running, and answering ssh as before. This VM
    // only — the guard itself would look at every VM on the host.
    session.freeze(&vm.domain).await.expect("freeze");
    assert_eq!(session.state(&vm).await.unwrap(), VmState::Paused);
    assert!(session.vm_stats(&vm).await.unwrap().frozen);
    assert!(session
        .list(root)
        .await
        .unwrap()
        .iter()
        .any(|listed| listed.domain == vm.domain && listed.state == VmState::Paused));
    session.thaw(&vm.domain).await.expect("thaw");
    assert_eq!(session.state(&vm).await.unwrap(), VmState::Running);
    assert!(
        in_guest(&["echo", "thawed"]).contains("thawed"),
        "the guest answers after a thaw"
    );

    // The guest is a different kernel from the host. That difference IS
    // the isolation the whole design exists to buy.
    let host_kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap()
        .trim()
        .to_string();
    let guest_kernel = podman_in(
        &vm,
        &[
            "run",
            "--rm",
            "registry.fedoraproject.org/fedora-minimal:44",
            "uname",
            "-r",
        ],
    )
    .await
    .expect("a container runs in the guest");
    eprintln!("host kernel {host_kernel}, guest kernel {guest_kernel}");
    assert_ne!(
        guest_kernel, host_kernel,
        "the container must not be on the host kernel"
    );

    // ...and rootless, as core: the container's view of its own uid map
    // says whether podman in the guest is root's or core's.
    let uid_map = podman_in(
        &vm,
        &[
            "run",
            "--rm",
            "registry.fedoraproject.org/fedora-minimal:44",
            "cat",
            "/proc/self/uid_map",
        ],
    )
    .await
    .expect("uid map");
    eprintln!("guest container uid_map: {uid_map}");
    assert!(
        !uid_map
            .split_whitespace()
            .nth(1)
            .is_some_and(|host| host == "0"),
        "container root maps to a real root: podman in the guest is not rootless: {uid_map}"
    );

    // A random VM on the internet cannot reach the user's router; neither
    // may a container in this one. The nftables ruleset rejects the whole
    // of 192.168/16, so the connection is refused at once rather than
    // timing out.
    let lan = podman_in(
        &vm,
        &[
            "run",
            "--rm",
            "registry.fedoraproject.org/fedora-minimal:44",
            "bash",
            "-c",
            "timeout 5 bash -c 'echo > /dev/tcp/192.168.1.1/80' 2>&1; echo exit=$?",
        ],
    )
    .await
    .expect("the probe runs");
    eprintln!("LAN probe: {lan}");
    assert!(
        !lan.contains("exit=0"),
        "a container in the guest reached the user's network: {lan}"
    );
    // ...nor this host's own loopback, which a user-mode network puts at
    // the guest's gateway: a listener here, refused there.
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let loopback = podman_in(
        &vm,
        &[
            "run",
            "--rm",
            "registry.fedoraproject.org/fedora-minimal:44",
            "bash",
            "-c",
            &format!("timeout 5 bash -c 'echo > /dev/tcp/10.0.2.2/{port}' 2>&1; echo exit=$?"),
        ],
    )
    .await
    .expect("the probe runs");
    eprintln!("host loopback probe: {loopback}");
    assert!(
        !loopback.contains("exit=0"),
        "a container in the guest reached this host's loopback: {loopback}"
    );
    drop(listener);
    // ...nor its IPv6 loopback, which the same network gives the guest at
    // fec0::2: where the IDE's port tunnels and relays listen, every
    // project's. Asked from a container and from the guest itself, the
    // answers all printed before any is judged.
    match std::net::TcpListener::bind(("::1", 0)) {
        Ok(listener) => {
            let port = listener.local_addr().unwrap().port();
            let probe =
                format!("timeout 5 bash -c 'echo > /dev/tcp/fec0::2/{port}' 2>&1; echo exit=$?");
            eprintln!(
                "guest IPv6: {}",
                in_guest(&["ip", "-6", "-brief", "addr"]).replace('\n', "; ")
            );
            let from_container = podman_in(
                &vm,
                &[
                    "run",
                    "--rm",
                    "registry.fedoraproject.org/fedora-minimal:44",
                    "bash",
                    "-c",
                    &probe,
                ],
            )
            .await
            .expect("the probe runs");
            // One argument: ssh hands the remote shell its arguments joined.
            let from_guest = in_guest(&[&probe]);
            eprintln!("host IPv6 loopback probe, from a container: {from_container}");
            eprintln!(
                "host IPv6 loopback probe, from the guest: {}",
                from_guest.trim()
            );
            assert!(
                !from_container.contains("exit=0"),
                "a container in the guest reached this host's [::1]: {from_container}"
            );
            assert!(
                !from_guest.contains("exit=0"),
                "the guest reached this host's [::1]: {from_guest}"
            );
            drop(listener);
        }
        Err(e) => eprintln!("SKIP the IPv6 loopback probe: this host has no [::1] ({e})"),
    }
    // ...and with all of that refused, a container still resolves a name
    // and reaches the internet: DNS goes through to the user-mode network's
    // resolver, and no further.
    let internet = podman_in(
        &vm,
        &[
            "run",
            "--rm",
            "registry.fedoraproject.org/fedora-minimal:44",
            "bash",
            "-c",
            "timeout 15 bash -c 'echo > /dev/tcp/registry.fedoraproject.org/443' 2>&1; echo exit=$?",
        ],
    )
    .await
    .expect("the probe runs");
    eprintln!("DNS and internet probe: {internet}");
    assert!(
        internet.contains("exit=0"),
        "a container in the guest could not resolve and reach the internet: {internet}"
    );

    // vmspawn's copies of the credentials — the guest's private host key
    // among them — are in a /var/tmp of the unit's own, a tmpfs, never on
    // this host's /var/tmp, where a crash left them for good.
    let group = shown
        .lines()
        .find_map(|l| l.strip_prefix("ControlGroup="))
        .expect("the unit has a control group");
    let mut smbios = Vec::new();
    let mut dirs = vec![std::path::PathBuf::from(format!("/sys/fs/cgroup{group}"))];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push(entry.path());
            }
        }
        let procs = std::fs::read_to_string(dir.join("cgroup.procs")).unwrap_or_default();
        for pid in procs.lines() {
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            for arg in cmdline.split(|b| *b == 0) {
                let arg = String::from_utf8_lossy(arg);
                if let Some(path) = arg.strip_prefix("type=11,path=") {
                    // Where /var/tmp is for that process, as its mount
                    // table says.
                    let mounts = std::fs::read_to_string(format!("/proc/{pid}/mountinfo"))
                        .unwrap_or_default();
                    let var_tmp = mounts
                        .lines()
                        .rfind(|line| line.split(' ').nth(4) == Some("/var/tmp"))
                        .map(|line| line.split(" - ").nth(1).unwrap_or("").to_string());
                    smbios.push((path.to_string(), var_tmp));
                }
            }
        }
    }
    eprintln!("credentials handed to qemu from: {smbios:?}");
    assert!(!smbios.is_empty(), "qemu was given no credential files");
    for (path, var_tmp) in &smbios {
        assert!(
            var_tmp
                .as_deref()
                .is_some_and(|fs| fs.starts_with("tmpfs ")),
            "{path}: qemu's /var/tmp is {var_tmp:?}, not a tmpfs of its own"
        );
        assert!(
            !Path::new(path).exists(),
            "{path} is on this host's /var/tmp"
        );
    }

    // The keeper: the baseline image built in the guest, its container
    // up with the workspace directory mounted, and a file written and read
    // back through one exec — the files service a checkout in this VM
    // will be reached through.
    let vm_substrate = Substrate::vm(&vm, facts.clone(), false);
    let keeper_started = std::time::Instant::now();
    let keeper_container = tokio::task::spawn_blocking({
        let vm_substrate = vm_substrate.clone();
        let vm = vm.clone();
        let root = root.to_path_buf();
        move || {
            taste_devcontainer::keeper::ensure_container(&vm_substrate, &vm, &root, &|line| {
                println!("keeper build: {line}")
            })
        }
    })
    .await
    .unwrap()
    .expect("the keeper container comes up in the guest");
    eprintln!(
        "keeper container {keeper_container} up in {:.1?}",
        keeper_started.elapsed()
    );
    let keeper = tokio::task::spawn_blocking({
        let vm_substrate = vm_substrate.clone();
        let keeper_container = keeper_container.clone();
        move || {
            taste_devcontainer::Keeper::in_container(
                &vm_substrate,
                &keeper_container,
                "the test VM",
            )
        }
    })
    .await
    .unwrap()
    .expect("the keeper answers over podman exec");
    let guest_dir = taste_devcontainer::provision::guest_workspace_dir(root);
    let files = taste_core::Files::Remote(keeper.clone());
    tokio::task::spawn_blocking(move || {
        let probe = guest_dir.join("probe/hello.txt");
        files.write(&probe, b"from the host\n").unwrap();
        assert_eq!(files.read_to_string(&probe).unwrap(), "from the host\n");
        let listed = files.list(&guest_dir.join("probe")).unwrap();
        assert_eq!(listed.len(), 1);
        // The tools the checkout's git and search will run are there.
        let git = files
            .exec(&guest_dir, &["git".into(), "--version".into()])
            .unwrap();
        assert!(git.success(), "{}", git.stderr_utf8());
        let rg = files
            .exec(&guest_dir, &["rg".into(), "--version".into()])
            .unwrap();
        assert!(rg.success(), "{}", rg.stderr_utf8());
        // ...and the file is core's, so an environment container running
        // as uid 1000 can write beside it.
        let owner = files
            .exec(
                &guest_dir,
                &[
                    "stat".into(),
                    "-c".into(),
                    "%u".into(),
                    "probe/hello.txt".into(),
                ],
            )
            .unwrap();
        assert_eq!(owner.stdout_utf8().trim(), "1000", "written as core");
        files.remove(&guest_dir.join("probe"), true).unwrap();
    })
    .await
    .unwrap();
    drop(keeper);

    // An agent environment whose checkout is IN the VM: the registry clones
    // the peer here, makes the checkout over there by pushing into it,
    // reads its config through the mirror, snapshots it where the files are
    // and fetches the ref home, starts its baseline container in the VM's
    // podman, and takes it all down again.
    let envs_base = tempfile::tempdir().unwrap();
    let registry = EnvironmentRegistry::new_for_tests(
        root,
        EventBus::new(),
        ExecContext::host_unsandboxed_for_tests(),
        envs_base.path(),
    );
    registry.set_substrate(Arc::new(Substrate::vm(&vm, facts.clone(), false)));
    let env_id = EnvironmentId::parse("i-live").unwrap();
    let placed = tokio::task::spawn_blocking({
        let registry = registry.clone();
        let env_id = env_id.clone();
        move || registry.create(env_id)
    })
    .await
    .unwrap()
    .expect("the environment is placed in the VM");
    assert_eq!(placed.checkout().vm(), Some(vm.domain.as_str()));
    let checkout_path = placed.checkout().path().to_path_buf();
    eprintln!("placed {} at {}", env_id, placed.checkout().describe());
    // The peer is refs and objects: no working tree, HEAD unborn.
    assert!(placed.peer().join(".git").is_dir());
    assert!(
        !placed.peer().join("base.txt").exists(),
        "the peer has no files"
    );
    // The checkout over there has what was committed.
    let files = placed.files();
    let snapshot = tokio::task::spawn_blocking({
        let files = files.clone();
        let placed = placed.clone();
        let checkout_path = checkout_path.clone();
        move || {
            assert_eq!(
                files
                    .read_to_string(&checkout_path.join("base.txt"))
                    .unwrap(),
                "base\n"
            );
            // A config written in the VM is read through the mirror.
            files
                .write(
                    &checkout_path.join(".devcontainer/devcontainer.json"),
                    br#"{"image": "registry.fedoraproject.org/fedora-minimal:44"}"#,
                )
                .unwrap();
            placed.recheck().unwrap();
            assert!(
                DevcontainerConfig::discover(&placed.config_root())
                    .unwrap()
                    .is_some(),
                "the mirror carries the config the VM has"
            );
            // Work in progress over there is snapshotted over there, and
            // the ref comes home to the peer.
            files
                .write(&checkout_path.join("work.txt"), b"in progress\n")
                .unwrap();
            placed
                .snapshot_blocking()
                .expect("snapshotting in the VM")
                .expect("a repository")
        }
    })
    .await
    .unwrap();
    assert!(snapshot.wrote);
    let peer = git2::Repository::open(placed.peer()).unwrap();
    let snapshot_ref = peer
        .find_reference(&taste_git::snapshot_ref(env_id.as_str()))
        .expect("the snapshot ref was fetched into the peer");
    let commit = git2::Oid::from_str(snapshot.commit.as_str()).unwrap();
    assert_eq!(snapshot_ref.target().unwrap(), commit);
    let tree = peer.find_commit(commit).unwrap().tree().unwrap();
    assert!(tree.get_path(Path::new("work.txt")).is_ok());
    assert!(tree
        .get_path(Path::new(".devcontainer/devcontainer.json"))
        .is_ok());

    // Its container runs in the VM, with the checkout bound at its own
    // path there — the bind that could never have worked from the host.
    placed
        .reload_baseline()
        .await
        .expect("the baseline comes up in the VM");
    assert!(
        matches!(placed.state(), SupervisorState::Running { .. }),
        "{:?}",
        placed.state()
    );
    assert!(placed.exec().has_exec_target());
    let containers = podman_in(&vm, &["ps", "--format", "{{.Names}}"])
        .await
        .unwrap();
    assert!(
        containers.contains(&format!("-{}", env_id)),
        "the environment's container is in the VM's podman: {containers}"
    );

    // The agent host (docs/spikes/agent-continuity.md, phase 1): started in
    // the environment's container with `podman exec -d`, attached to through
    // a bridge, and carrying an MCP and an auth round trip — the IDE's own
    // reach probe, run in the container as the hosting probe runs it; then
    // the attachment dropped, its exec killed, as a closed IDE's is, and a
    // new one made, the round trips working again, and the host the same
    // process throughout.
    let (deployed, _) = tokio::task::spawn_blocking({
        let root = root.to_path_buf();
        move || taste_devcontainer::agentnode::ensure_in_vm(vm.ssh, &root)
    })
    .await
    .unwrap()
    .expect("the agent's node is in the VM");
    let exec = placed.exec().clone();
    let in_container = |script: String| {
        let exec = exec.clone();
        async move {
            let spec = exec.resolve("sh", &["-c", &script], false);
            let out = tokio::process::Command::new(&spec.program)
                .args(&spec.args)
                .output()
                .await
                .unwrap();
            (
                out.status.success(),
                String::from_utf8_lossy(&out.stdout).trim().to_string(),
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            )
        }
    };
    let (ours, bin, said) = in_container(taste_devcontainer::agentnode::PROBE.to_string()).await;
    assert!(
        ours,
        "the IDE's node ({deployed}) runs in the container: {said}"
    );
    let node = format!("{bin}/node");
    let container = placed.container_name();
    let user = placed.container_user();
    let services = Arc::new(ReachServices);
    let substrate = placed.substrate();
    let attach = || {
        taste_devcontainer::EnvChannel::start(
            env_id.clone(),
            &container,
            user.as_deref(),
            &node,
            &substrate,
            services.clone(),
        )
    };
    let reach = |channel: &taste_devcontainer::EnvChannel| {
        in_container(format!(
            "exec {node} -e {} {} {}",
            shell_quote(taste_devcontainer::channel::REACH_PROBE),
            channel.paths().mcp.display(),
            channel.paths().auth.display()
        ))
    };
    // Who runs in the container that is the IDE's: hosts and bridges, by
    // what their scripts say.
    let census = || async {
        let (_, cmdlines, _) = in_container(
            "for p in /proc/[0-9]*; do tr '\\0' ' ' < $p/cmdline 2>/dev/null; echo; done"
                .to_string(),
        )
        .await;
        let hosts = cmdlines
            .lines()
            .filter(|l| l.contains("const VERSION ="))
            .count();
        let bridges = cmdlines
            .lines()
            .filter(|l| l.contains("process.stdin.pipe(c)"))
            .count();
        (hosts, bridges)
    };
    let attaching = std::time::Instant::now();
    let first = attach().await.expect("the agent host started and attached");
    let host_pid = first.host_pid();
    eprintln!(
        "agent host pid {host_pid} in the container, attached in {:.1?}",
        attaching.elapsed()
    );
    let (reached, said, why) = reach(&first).await;
    assert!(reached, "MCP and auth through the host: {said} {why}");
    assert_eq!(census().await, (1, 1), "one host, one bridge");
    // Dropped: its exec killed. The host stays.
    drop(first);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after_drop = census().await;
    eprintln!("after the attachment was dropped: (hosts, bridges) = {after_drop:?}");
    // The bridge goes with its client (conmon closes its stdin), so the
    // host is not left an attachment nobody reads.
    assert_eq!(
        after_drop,
        (1, 0),
        "the host outlived its attachment, alone"
    );
    let reattaching = std::time::Instant::now();
    let second = attach().await.expect("attached again");
    eprintln!("attached again in {:.1?}", reattaching.elapsed());
    assert_eq!(second.host_pid(), host_pid, "the same host, not a new one");
    let (reached, said, why) = reach(&second).await;
    assert!(reached, "the round trips work again: {said} {why}");
    let (hosts, bridges) = census().await;
    eprintln!("re-attached: {hosts} host(s), {bridges} bridge(s)");
    assert_eq!((hosts, bridges), (1, 1), "one host, one bridge");
    drop(second);

    // The agent under the host (phase 2): the deterministic agent of the
    // host's own tests, run by the host in the VM's container by the path
    // the IDE runs Claude Code by (a real model call needs a project's
    // credential, which no test reads). A turn runs; its attachment is
    // killed mid-turn, as a closed IDE's is; the turn goes on in the
    // container; and a new attachment's session attaches to the agent
    // without initializing it, takes the turn over, and asks for what lies
    // above the record's highest number — so the record afterwards is the
    // same turn lived attached, every update once.
    let hosted_state = tempfile::tempdir().unwrap();
    let archive = taste_core::chatarchive::ChatArchive::at(hosted_state.path().join("chats"));
    let agent = |channel: &Arc<taste_devcontainer::EnvChannel>,
                 restore: Option<taste_acp::Restore>| {
        let spec = taste_acp::AgentSpec::new(
            "fake",
            "Fake",
            &node,
            &["-e", include_str!("fixtures/fake-acp-agent.js")],
            &[],
        );
        taste_acp::AgentClient::spawn(
            spec,
            checkout_path.clone(),
            files.clone(),
            root.to_path_buf(),
            None,
            None,
            taste_acp::AgentHome {
                environment: env_id.to_string(),
                volume: format!("taste-provision-test-{}", std::process::id()),
            },
            Some(taste_acp::Relocation {
                podman: substrate.target().clone(),
                container: container.clone(),
                user: user.clone(),
                mcp_socket: channel.paths().mcp.clone(),
                auth: None,
                node_bin: None,
                task_dir: None,
                task_wrapper: None,
                host: Some(taste_acp::HostAgent {
                    link: channel.link(),
                    name: "chat".into(),
                }),
            }),
            None,
            false,
            restore,
            None,
        )
        .expect("spawning the hosted agent")
    };
    let next = |client: &taste_acp::AgentClient| {
        let events = client.events.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(60), events.recv())
                .await
                .expect("an event within 60s")
                .expect("the session's events")
        }
    };
    let text = |update: &serde_json::Value| update["content"]["text"].as_str().map(str::to_string);
    let first_channel = attach().await.expect("attached for the agent");
    let first = agent(&first_channel, None);
    let taste_acp::SessionEvent::Ready { session_id, .. } = next(&first).await else {
        panic!("ready first");
    };
    first.prompt("/slow 12 10").unwrap();
    let mut lived = Vec::new();
    loop {
        match next(&first).await {
            taste_acp::SessionEvent::Update(update, _) => {
                lived.extend(text(&serde_json::to_value(&update).unwrap()));
            }
            taste_acp::SessionEvent::TurnEnded { .. } => break,
            taste_acp::SessionEvent::Closed(e) => panic!("closed: {e:?}"),
            _ => {}
        }
    }
    first.prompt("/slow 12 300").unwrap();
    let mut said = Vec::new();
    let keep = |update: serde_json::Value, numbered| {
        archive
            .append_all(
                &env_id,
                vec![taste_core::chatarchive::Entry {
                    update,
                    seq: numbered,
                }],
            )
            .unwrap();
    };
    while said.len() < 3 {
        if let taste_acp::SessionEvent::Update(update, numbered) = next(&first).await {
            let update = serde_json::to_value(&update).unwrap();
            said.extend(text(&update));
            keep(update, numbered);
        }
    }
    drop(first);
    drop(first_channel);
    let killed = std::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let journal_path = taste_core::environment::container_channel_dir(&env_id)
        .join("agents/chat.journal")
        .display()
        .to_string();
    let (_, journal, _) = in_container(format!("cat {journal_path}")).await;
    let have = archive
        .recorded_seq(&env_id)
        .expect("numbered updates recorded");
    assert!(
        journal.lines().count() as u64 > have.seq,
        "the turn went on in the container with nothing attached"
    );
    // ...keeping its VM up meanwhile: the turn's busy marker, which the
    // guest's idle power-off reads (`taste_core::busy`).
    let turn_marker = format!(
        "{}/{}chat",
        taste_core::busy::CONTAINER_DIR,
        taste_core::busy::TURN_PREFIX
    );
    let (_, marked, _) = in_container(format!("cat {turn_marker}")).await;
    eprintln!("the turn's marker, nothing attached: {marked}");
    assert!(marked.ends_with(" agent turn: /slow 12 300"), "{marked}");
    let second_channel = attach().await.expect("attached again for the agent");
    assert_eq!(second_channel.host_pid(), host_pid, "the same host");
    let second = agent(
        &second_channel,
        Some(taste_acp::Restore {
            session: session_id.clone(),
            history_here: true,
            have: Some(have.clone()),
            attach_only: false,
        }),
    );
    let taste_acp::SessionEvent::Reattaching { .. } = next(&second).await else {
        panic!("reattaching first");
    };
    let taste_acp::SessionEvent::Ready {
        session_id: attached,
        restored,
        replayed,
        ..
    } = next(&second).await
    else {
        panic!("ready first");
    };
    eprintln!(
        "the agent's session attached again {:.1?} after its attachment was killed",
        killed.elapsed()
    );
    assert_eq!(attached, session_id);
    assert!(restored && !replayed);
    assert!(matches!(
        next(&second).await,
        taste_acp::SessionEvent::TurnRunning { .. }
    ));
    loop {
        match next(&second).await {
            taste_acp::SessionEvent::Update(update, numbered) => {
                assert!(numbered.as_ref().unwrap().seq > have.seq);
                let update = serde_json::to_value(&update).unwrap();
                said.extend(text(&update));
                keep(update, numbered);
            }
            taste_acp::SessionEvent::TurnEnded { .. } => break,
            taste_acp::SessionEvent::Closed(e) => panic!("closed: {e:?}"),
            _ => {}
        }
    }
    assert_eq!(
        said, lived,
        "the turn lived across the loss is the turn lived attached"
    );
    let seqs: Vec<u64> = archive
        .load(&env_id)
        .updates
        .iter()
        .filter_map(|r| r.seq)
        .collect();
    assert_eq!(
        seqs,
        (seqs[0]..seqs[0] + 12).collect::<Vec<_>>(),
        "each update recorded once, none missing"
    );
    let (_, journal, _) = in_container(format!("cat {journal_path}")).await;
    assert_eq!(
        journal
            .lines()
            .filter(|l| l.contains(r#""method":"initialize""#))
            .count(),
        1,
        "the running agent was never initialized again"
    );
    eprintln!(
        "hosted turn: {} updates, recorded once across the detach",
        seqs.len()
    );
    let (still, _, _) = in_container(format!("test -e {turn_marker}")).await;
    assert!(!still, "the turn's marker went with the turn");
    second.stop();
    loop {
        if let taste_acp::SessionEvent::Closed(_) = next(&second).await {
            break;
        }
    }
    let mcp = second_channel.paths().mcp.display().to_string();
    drop(second);
    drop(second_channel);

    // A keep-awake lease with no IDE attached: asked on the agent's MCP
    // socket in the VM's container, answered by the host, its marker
    // written, and gone on its release.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let lease = |tool: &str, args: &str| {
        let script = format!(
            "exec {node} -e {} {mcp} {tool} {}",
            shell_quote(include_str!("fixtures/lease-call.js")),
            shell_quote(args)
        );
        let in_container = &in_container;
        async move {
            let (ok, line, why) = in_container(script).await;
            assert!(ok, "{why}");
            let answer: serde_json::Value = serde_json::from_str(&line).unwrap();
            let text = answer["result"]["content"][0]["text"].as_str().unwrap();
            serde_json::from_str::<serde_json::Value>(text).unwrap()
        }
    };
    let kept = lease(
        taste_core::agent_host::KEEP_AWAKE_TOOL,
        r#"{"reason":"live soak","minutes":20}"#,
    )
    .await;
    eprintln!("keep_awake with nothing attached: {kept}");
    let lease_marker = format!(
        "{}/{}{}",
        taste_core::busy::CONTAINER_DIR,
        taste_core::busy::LEASE_PREFIX,
        kept["lease"].as_str().unwrap()
    );
    let (_, marked, _) = in_container(format!("cat {lease_marker}")).await;
    assert!(marked.ends_with(" keep-awake: live soak"), "{marked}");
    let released = lease(taste_core::agent_host::RELEASE_TOOL, "{}").await;
    assert_eq!(released["released"][0], kept["lease"], "{released}");
    let (still, _, _) = in_container(format!("test -e {lease_marker}")).await;
    assert!(!still, "released, its marker gone");

    // A close brings the environment's work here: a commit made over
    // there is in its peer, and work in progress in a snapshot, within the
    // close's bound — and nothing is stopped by it. Then the VMs are
    // recorded as synced at exit, as the close does next. Both timed: the
    // close's cost for one environment. The record holds an agent
    // environment's checkout to its peer under the real environments'
    // directory, which this test's registry does not use, so here it reads
    // as not synced; that is the record's half of the close, not its verdict.
    let committed = tokio::task::spawn_blocking({
        let files = files.clone();
        let checkout_path = checkout_path.clone();
        move || {
            files
                .write(&checkout_path.join("close.txt"), b"seen before the close\n")
                .unwrap();
            let git = |args: &[&str]| {
                let mut argv = vec![
                    "git".to_string(),
                    "-c".into(),
                    "user.name=t".into(),
                    "-c".into(),
                    "user.email=t@t".into(),
                ];
                argv.extend(args.iter().map(|a| a.to_string()));
                let out = files.exec(&checkout_path, &argv).unwrap();
                assert!(out.success(), "{}", out.stderr_utf8());
                out.stdout_utf8().trim().to_string()
            };
            git(&["add", "close.txt"]);
            git(&["commit", "-q", "-m", "committed before the close"]);
            files
                .write(
                    &checkout_path.join("unsaved.txt"),
                    b"in progress at close\n",
                )
                .unwrap();
            git(&["rev-parse", "HEAD"])
        }
    })
    .await
    .unwrap();
    let closing = std::time::Instant::now();
    let came = registry
        .bring_home_for_close(registry.up_for_close(), Duration::from_secs(20))
        .await;
    let brought = closing.elapsed();
    let recorded = taste_devcontainer::disposable::record_exit_sync(root).await;
    eprintln!(
        "the close's environments step took {brought:.1?} for {came:?}, and the record \
         {:.1?} more: {recorded:?}",
        closing.elapsed() - brought
    );
    assert_eq!(came.len(), 1, "the one environment up: {came:?}");
    assert_eq!(came[0].1, Ok(()), "{came:?}");
    let peer = git2::Repository::open(placed.peer()).unwrap();
    let head = git2::Oid::from_str(&committed).unwrap();
    assert!(peer.find_commit(head).is_ok(), "the commit is in the peer");
    let snapshot = peer
        .find_reference(&taste_git::snapshot_ref(env_id.as_str()))
        .unwrap()
        .peel_to_commit()
        .unwrap();
    assert!(snapshot
        .tree()
        .unwrap()
        .get_path(Path::new("unsaved.txt"))
        .is_ok());
    assert!(
        matches!(placed.state(), SupervisorState::Running { .. }),
        "the close stopped nothing: {:?}",
        placed.state()
    );
    assert_eq!(session.state(&vm).await.unwrap(), VmState::Running);

    // Work outlives the IDE's connection: a command started the way
    // `ide_exec` starts one (an attached `podman exec`, its output piped
    // here), and one the way a task starts (`podman exec -d`), go on in the
    // container once the client that started them is gone, the first
    // printing all the while — what a build does — with nobody reading.
    let exec = placed.exec().clone();
    let alive = |file: &'static str| {
        let exec = exec.clone();
        async move {
            let spec = exec.resolve("sh", &["-c", &format!("wc -l < {file}")], false);
            let out = tokio::process::Command::new(&spec.program)
                .args(&spec.args)
                .output()
                .await
                .unwrap();
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse::<u64>()
                .unwrap_or(0)
        }
    };
    let attached = exec.resolve_for_agent(
        "sh",
        &[
            "-c",
            "while :; do seq 1 2000; date +%s >> /tmp/alive-attached; sleep 0.2; done",
        ],
    );
    let mut client = tokio::process::Command::new(&attached.program)
        .args(&attached.args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .process_group(0)
        .spawn()
        .unwrap();
    // Read, as the job registry reads it, until the client dies.
    for stream in [
        Box::new(client.stdout.take().unwrap()) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        Box::new(client.stderr.take().unwrap()),
    ] {
        tokio::spawn(async move {
            let mut stream = stream;
            let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
        });
    }
    let detached = exec.resolve_detached(
        "sh",
        &[
            "-c",
            "while :; do date +%s >> /tmp/alive-detached; sleep 0.2; done",
        ],
        false,
        &[],
    );
    let started = tokio::process::Command::new(&detached.program)
        .args(&detached.args)
        .output()
        .await
        .unwrap();
    assert!(started.status.success(), "{started:?}");
    tokio::time::sleep(Duration::from_secs(3)).await;
    // The client killed, as a crashed IDE's is.
    client.start_kill().unwrap();
    let _ = client.wait().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let (attached_then, detached_then) = (
        alive("/tmp/alive-attached").await,
        alive("/tmp/alive-detached").await,
    );
    tokio::time::sleep(Duration::from_secs(10)).await;
    let (attached_now, detached_now) = (
        alive("/tmp/alive-attached").await,
        alive("/tmp/alive-detached").await,
    );
    eprintln!(
        "after its client was killed: the attached exec wrote {attached_then} then \
         {attached_now} lines, the detached one {detached_then} then {detached_now}"
    );
    assert!(
        detached_now > detached_then,
        "a detached exec stopped with its client"
    );
    assert!(
        attached_now > attached_then,
        "an attached exec stopped with its client, or stalled on its output"
    );

    // The guest's idle power-off, run by hand with its own timer held, and
    // the IDE taken to be gone (`ss` that finds nobody): busy containers
    // and fresh markers, one in the guest and one in a container, hold it
    // up and are named in its state, which the launch sweep reads and
    // keeps the VM running for; with the markers gone and the containers
    // quiet, it is due. Windows shortened, and a grace no test outlasts,
    // so nothing is powered off.
    in_guest(&["sudo", "systemctl", "stop", "taste-idle-off.timer"]);
    let spin = exec.resolve_detached("sh", &["-c", "while :; do :; done"], false, &[]);
    let spun = tokio::process::Command::new(&spin.program)
        .args(&spin.args)
        .output()
        .await
        .unwrap();
    assert!(spun.status.success(), "{spun:?}");
    let marked = exec.resolve(
        "sh",
        &[
            "-c",
            "mkdir -p /tmp/taste-busy && echo \"$(( $(cut -d. -f1 /proc/uptime) + 600 )) \
             live build\" > /tmp/taste-busy/live",
        ],
        false,
    );
    assert!(tokio::process::Command::new(&marked.program)
        .args(&marked.args)
        .status()
        .await
        .unwrap()
        .success());
    in_guest(&[
        "sudo sh -c 'mkdir -p /run/taste-busy && echo \"$(( $(cut -d. -f1 /proc/uptime) + 600 )) \
         live guest\" > /run/taste-busy/live'",
    ]);
    let idle_off = format!(
        "mkdir -p /tmp/nobody && printf '#!/bin/sh\\nexit 0\\n' > /tmp/nobody/ss && \
         chmod +x /tmp/nobody/ss && sudo env PATH=/tmp/nobody:/usr/sbin:/usr/bin \
         TASTE_IDLE_QUIET=10 TASTE_IDLE_GRACE=100000 {}",
        provision::GUEST_IDLE_OFF_SCRIPT_PATH
    );
    in_guest(&[&idle_off]);
    tokio::time::sleep(Duration::from_secs(20)).await;
    in_guest(&[&idle_off]);
    let busy = session
        .detached_status(&vm)
        .await
        .expect("the guest says how it stands");
    eprintln!("the guest, busy: {busy:?}");
    assert!(!busy.ide_here && !busy.due, "{busy:?}");
    assert!(
        busy.cpu >= provision::GUEST_BUSY_PERMILLE,
        "a spinning container is busy: {busy:?}"
    );
    for want in ["live guest", "live build"] {
        assert!(
            busy.markers.iter().any(|m| m == want),
            "{want} missing: {busy:?}"
        );
    }
    assert!(matches!(
        provision::sweep_verdict(Some(&busy)),
        provision::SweepVerdict::Keep(_)
    ));
    // Quiet: the markers gone, everything started above stopped.
    for spec in [&attached, &detached, &spin] {
        let stop = spec.stopper.as_ref().unwrap().argv("KILL");
        let _ = tokio::process::Command::new(&stop[0])
            .args(&stop[1..])
            .status()
            .await;
    }
    let unmark = exec.resolve("rm", &["-f", "/tmp/taste-busy/live"], false);
    let _ = tokio::process::Command::new(&unmark.program)
        .args(&unmark.args)
        .status()
        .await;
    in_guest(&["sudo", "rm", "-f", "/run/taste-busy/live"]);
    // A look to start the quiet minute from, the spinning just stopped,
    // and the next one twenty seconds of nothing later.
    tokio::time::sleep(Duration::from_secs(2)).await;
    in_guest(&[&idle_off]);
    tokio::time::sleep(Duration::from_secs(20)).await;
    in_guest(&[&idle_off]);
    let quiet = session
        .detached_status(&vm)
        .await
        .expect("the guest says how it stands");
    eprintln!("the guest, quiet: {quiet:?}");
    assert!(quiet.markers.is_empty(), "{quiet:?}");
    assert!(
        quiet.cpu < provision::GUEST_BUSY_PERMILLE,
        "nothing runs: {quiet:?}"
    );
    assert!(quiet.due, "quiet past its (shortened) window: {quiet:?}");
    assert!(matches!(
        provision::sweep_verdict(Some(&quiet)),
        provision::SweepVerdict::Stop(_)
    ));
    assert_eq!(session.state(&vm).await.unwrap(), VmState::Running);
    in_guest(&["sudo", "rm", "-rf", "/run/taste-idle"]);
    in_guest(&["sudo", "systemctl", "start", "taste-idle-off.timer"]);

    let destroyed = registry
        .destroy(&env_id)
        .await
        .expect("destroyed, checkout and container and peer");
    eprintln!("destroy report:{}", destroyed.leftovers_clause());
    assert!(
        destroyed.kept_checkout.is_none(),
        "the checkout in the VM could not be removed:{}",
        destroyed.leftovers_clause()
    );
    let gone = tokio::task::spawn_blocking(move || !files.exists(&checkout_path))
        .await
        .unwrap();
    assert!(gone, "the checkout was removed from the VM");

    // The primary: the folder is placed in the VM too, its uncommitted work
    // with it, and the folder becomes its peer — a commit made over there
    // fast-forwards the folder when it is clean.
    std::fs::write(root.join("wip.txt"), "wip\n").unwrap();
    let first = tokio::task::spawn_blocking({
        let registry = registry.clone();
        let vm = vm.clone();
        move || registry.place_primary(&vm)
    })
    .await
    .unwrap()
    .expect("the primary is placed in the VM");
    assert!(
        first.is_none(),
        "a first placement has no peer sync to report"
    );
    let primary = registry.primary();
    assert_eq!(primary.checkout().vm(), Some(vm.domain.as_str()));
    let primary_path = primary.checkout().path().to_path_buf();
    eprintln!("placed the primary at {}", primary.checkout().describe());
    let (has_base, wip) = tokio::task::spawn_blocking({
        let files = primary.files();
        let path = primary_path.clone();
        move || {
            (
                files.exists(&path.join("base.txt")),
                files.read_to_string(&path.join("wip.txt")).ok(),
            )
        }
    })
    .await
    .unwrap();
    assert!(has_base, "the committed file is over there");
    assert_eq!(
        wip.as_deref(),
        Some("wip\n"),
        "the folder's uncommitted work was restored over there"
    );
    // The folder made clean, a commit made in the VM the way the file tree
    // makes one, and the peer synced: the folder fast-forwards to it, file
    // and all.
    std::fs::remove_file(root.join("wip.txt")).unwrap();
    let committed = tokio::task::spawn_blocking({
        let primary = primary.clone();
        move || {
            let worktree =
                taste_devcontainer::Worktree::for_checkout(&primary.checkout(), primary.files());
            worktree
                .stage(Path::new("wip.txt"))
                .expect("staged over there");
            let id = worktree
                .commit("wip, from the VM")
                .expect("committed over there");
            primary.sync_peer_blocking().expect("the peer synced");
            id
        }
    })
    .await
    .unwrap();
    let folder = git2::Repository::open(root).unwrap();
    assert_eq!(
        folder.head().unwrap().target().unwrap().to_string(),
        committed,
        "the folder fast-forwarded to the commit made in the VM"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("wip.txt")).unwrap(),
        "wip\n",
        "the fast-forward brought the file"
    );
    let again = tokio::task::spawn_blocking({
        let registry = registry.clone();
        let vm = vm.clone();
        move || registry.place_primary(&vm)
    })
    .await
    .unwrap()
    .expect("placing again is a sync");
    let again = again.expect("a checkout that exists is synced, not remade");
    assert!(again.note.is_none(), "{:?}", again.note);

    // The ladder chooses it, by existence, for this workspace.
    let substrate = Substrate::resolve(root).await;
    assert_eq!(
        substrate.connection(),
        Some(vm.domain.as_str()),
        "{:?}",
        substrate.note()
    );
    assert!(substrate.note().is_none(), "{:?}", substrate.note());
    let row = substrate.resource().expect("a VM is worth a row");
    eprintln!("resources row: {} — {}", row.name, row.status);

    // Down: a clean power-off, then gone — from frozen, which the
    // power-off thaws first, since a frozen guest hears nothing.
    session.freeze(&vm.domain).await.expect("freeze");
    assert_eq!(session.state(&vm).await.unwrap(), VmState::Paused);
    session.stop(&vm).await.expect("shutdown");
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        if session.state(&vm).await.unwrap() == VmState::ShutOff {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the guest did not shut down"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    // Up again, by two bring-ups at once — two environments woken
    // together — with its host key's pin lost meanwhile: both succeed, the
    // second waiting on the first rather than meeting the unit it made, and
    // the pin is put back before anything connects rather than every ssh
    // being refused as an unknown host until the timeout.
    keys.forget_host(vm.ssh).expect("unpin");
    let rebooted = std::time::Instant::now();
    let (first, second) = tokio::join!(session.ensure_running(&vm), session.ensure_running(&vm));
    first.expect("the first bring-up");
    second.expect("the second bring-up, at the same time");
    eprintln!("up again, twice at once, in {:.1?}", rebooted.elapsed());
    assert!(
        rebooted.elapsed() < Duration::from_secs(150),
        "a bring-up waited out its timeout"
    );
    assert!(
        std::fs::read_to_string(keys.known_hosts())
            .unwrap()
            .contains(&format!("{} ", vm.ssh.known_hosts_name())),
        "the host key is pinned again"
    );

    // A stop of its unit — what the user's manager does to it at a logout
    // or a host shutdown — is the guest's own clean shutdown, waited for,
    // never qemu halted under it: the console ends on the kernel's power
    // down, and vmspawn never says it halted qemu.
    let stopped = std::time::Instant::now();
    let status = std::process::Command::new("systemctl")
        .args(["--user", "stop", &unit])
        .status()
        .unwrap();
    assert!(status.success(), "systemctl stop {unit}: {status}");
    eprintln!("its unit stopped in {:.1?}", stopped.elapsed());
    assert_eq!(session.state(&vm).await.unwrap(), VmState::ShutOff);
    let console =
        String::from_utf8_lossy(&std::fs::read(vm.serial_log_path()).unwrap()).into_owned();
    let tail = console
        .char_indices()
        .rev()
        .nth(2000)
        .map_or(console.as_str(), |(at, _)| &console[at..]);
    assert!(
        !console.contains("Trying to halt qemu"),
        "the unit's stop halted qemu under the guest"
    );
    assert!(
        console.contains("Reached target") && console.contains("System Power Off"),
        "the guest did not shut down cleanly: {tail}"
    );
    assert!(
        console.contains("reboot: Power down"),
        "the guest's kernel did not power down: {tail}"
    );

    session.destroy(&vm).await.expect("destroy");
    cleanup.vm = None;
    assert!(
        session.list(root).await.unwrap().is_empty(),
        "the VM is gone"
    );
    assert!(!vm.disk_path().exists(), "the disk is gone");
    assert!(!vm.record_path().exists(), "the record is gone");
    for unit in [
        provision::vm_unit(&vm.domain),
        provision::podman_unit(&vm.domain),
    ] {
        let shown = host(&["systemctl", "--user", "show", "--property=LoadState", &unit]);
        assert!(shown.contains("LoadState=not-found"), "{unit}: {shown}");
    }
    assert!(
        !provision::podman_socket_path(&vm.domain).exists(),
        "the podman socket is gone"
    );
    assert!(!vm.credentials_dir().exists(), "the credentials are gone");

    let connections = tokio::process::Command::new("podman")
        .args(["system", "connection", "list", "--format", "{{.Name}}"])
        .output()
        .await
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&connections.stdout).contains(&vm.domain),
        "the connection is gone"
    );
    // The test workspace's own state — its keys — goes with the workspace.
    let _ = std::fs::remove_dir_all(taste_core::state::workspace_state_dir(root));
}
