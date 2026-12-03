//! **The keys a workspace reaches its VMs with.**
//!
//! Two key pairs, both made by the IDE and both the project's:
//!
//! - the **identity** the IDE logs into the guest with (`id_ed25519`). Its
//!   public half goes into the guest's credentials; its private half never
//!   leaves the host, and the guest never holds a credential of the user's.
//!   That is the boundary this whole design defends (CLAUDE.md → "The
//!   boundary is the host, not the agent").
//! - the guest's own **host key** (`host_ed25519`), installed into the
//!   guest by its credentials. Generating it here rather than letting sshd mint one
//!   on first boot means the IDE knows the key before the VM exists, so
//!   `known_hosts` can be written ahead of the first connection and a VM
//!   recreated at the same address is not a "REMOTE HOST IDENTIFICATION
//!   HAS CHANGED" mystery. One host key per workspace serves every VM in
//!   its pool; the line's name — `vsock%CID` for a VM on this machine,
//!   `[127.0.0.1]:PORT` for a cloud host's tunnel — is what tells them
//!   apart ([`SshAddr`]).
//!
//! They live in the workspace's own state directory, beside
//! `anthropic.json` — the provisioner-credential slot docs/ENVIRONMENTS.md
//! → "VM provisioners" names — and so inside the backup's exclusion, for
//! the same reason the Anthropic credential is.
//!
//! `ssh-keygen` does the generating, on the host, through the same wrapper
//! every host program is reached by: the key files must be readable by the
//! host's `ssh` and by podman's ssh client, so they are host paths whatever
//! process wrote them.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

/// systemd's ssh client plugin, on the host: it connects to a vsock CID
/// and passes the connection back to ssh (`ProxyUseFdpass`), so ssh is
/// still end to end and no TCP port is open anywhere (systemd-ssh-proxy(1)).
pub const SSH_PROXY: &str = "/usr/lib/systemd/systemd-ssh-proxy";

/// Where the IDE's ssh reaches a VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SshAddr {
    /// A VM on this machine, by the vsock CID it was pinned to: the guest's
    /// systemd serves sshd on vsock port 22 (`sshd-vsock.socket`, from
    /// `systemd-ssh-generator`), and [`SSH_PROXY`] reaches it.
    Vsock(u32),
    /// A cloud host, through its IAP tunnel's end on this machine's
    /// loopback (`crate::cloud`).
    Loopback(u16),
}

impl SshAddr {
    /// The host ssh is given: `vsock%CID`, the spelling of
    /// systemd-ssh-proxy's that scp, rsync, and git take as well as ssh,
    /// or the loopback address.
    pub fn host(self) -> String {
        match self {
            SshAddr::Vsock(cid) => format!("vsock%{cid}"),
            SshAddr::Loopback(_) => "127.0.0.1".into(),
        }
    }

    /// The name its host key is pinned under in `known_hosts`: what ssh
    /// looks the host up as.
    pub fn known_hosts_name(self) -> String {
        match self {
            SshAddr::Vsock(_) => self.host(),
            SshAddr::Loopback(port) => format!("[127.0.0.1]:{port}"),
        }
    }

    /// `core@<host>`.
    pub fn destination(self) -> String {
        format!("{}@{}", crate::provision::GUEST_USER, self.host())
    }

    /// The options that take ssh there: the proxy for vsock, the port for
    /// loopback.
    pub fn route(self) -> Vec<String> {
        match self {
            SshAddr::Vsock(_) => vec![
                "-o".into(),
                format!("ProxyCommand={SSH_PROXY} %h %p"),
                "-o".into(),
                "ProxyUseFdpass=yes".into(),
                "-o".into(),
                "CheckHostIP=no".into(),
            ],
            SshAddr::Loopback(port) => vec!["-p".into(), port.to_string()],
        }
    }
}

impl std::fmt::Display for SshAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SshAddr::Vsock(cid) => write!(f, "vsock CID {cid}"),
            SshAddr::Loopback(port) => write!(f, "127.0.0.1:{port}"),
        }
    }
}

/// A guest's ssh host key, as the two files sshd wants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKey {
    pub private: String,
    pub public: String,
}

/// The key material for one workspace's VMs.
#[derive(Debug, Clone)]
pub struct Keys {
    dir: PathBuf,
    sandboxed: bool,
    /// The ssh git is given in place of `ssh`: a test's stand-in, which
    /// runs the remote command on this machine.
    ssh: Option<String>,
}

/// How long an ssh to a VM waits, on every connection the IDE makes. A
/// cloud host's tunnel accepts the TCP connection even when the guest's
/// sshd cannot answer, so without a limit an ssh waited for its greeting
/// for ever — holding the folder sync's lock, with every later sync
/// queued silently behind it, and a window's close waiting on a sync that
/// would not end ("did not finish in 20s", 2026-10-09). `ConnectTimeout`
/// bounds the connection and its banner; the keepalives end a session
/// whose far side has gone quiet for 45 seconds, which a transfer that is
/// moving never is.
const LIVENESS: [&str; 3] = [
    "ConnectTimeout=15",
    "ServerAliveInterval=15",
    "ServerAliveCountMax=3",
];

/// What no ssh to a VM passes through: the user's agent, or their X
/// display. With the user's config unread ([`NO_CONFIG`]), these are
/// ssh's defaults already, and said anyway, so that no change to the
/// command line can bring either back by accident.
const NOTHING_PASSED: [&str; 2] = ["ForwardAgent=no", "ForwardX11=no"];

/// What an ssh that forwards nothing is told besides, so that it never
/// does: no `LocalForward` or `RemoteForward` from anywhere. Not the
/// tunnels', whose `-L` is the point of them.
const NO_FORWARDS: &str = "ClearAllForwardings=yes";

/// `-F none`: neither the user's `~/.ssh/config` nor the system's
/// `/etc/ssh/ssh_config` is read by any ssh the IDE runs. A `Host *` there
/// could add a `ProxyJump` through another machine, a `LocalForward`, an
/// agent forward, a `RemoteCommand`, or a `ControlPath` another process
/// owns — the user's configuration of their own ssh, which has no say in
/// how the IDE reaches a VM of the project's. Everything the IDE needs is
/// on its own command line, the vsock proxy included ([`SshAddr::route`]),
/// which Fedora otherwise supplies from `ssh_config.d`.
const NO_CONFIG: [&str; 2] = ["-F", "none"];

impl Keys {
    /// Under the workspace's state directory: `<state>/guest/`.
    pub fn for_workspace(workspace_root: &Path) -> Self {
        Self::at(taste_core::state::workspace_state_dir(workspace_root).join("guest"))
    }

    pub fn at(dir: PathBuf) -> Self {
        Self {
            dir,
            sandboxed: taste_core::podman::sandboxed(),
            ssh: None,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// These keys with `program` as git's ssh: a test's stand-in.
    #[cfg(test)]
    pub(crate) fn with_ssh_for_tests(mut self, program: &Path) -> Self {
        self.ssh = Some(program.display().to_string());
        self
    }

    /// The private identity the IDE logs in with.
    pub fn identity(&self) -> PathBuf {
        self.dir.join("id_ed25519")
    }

    /// Its public half, one line, for the guest's credentials.
    pub fn identity_public(&self) -> Result<String> {
        let path = self.identity().with_extension("pub");
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        Ok(text.trim().to_string())
    }

    fn host_key_path(&self) -> PathBuf {
        self.dir.join("host_ed25519")
    }

    /// The guest's host key, both halves.
    pub fn host_key(&self) -> Result<HostKey> {
        let private_path = self.host_key_path();
        let public_path = private_path.with_extension("pub");
        Ok(HostKey {
            private: std::fs::read_to_string(&private_path)
                .with_context(|| format!("reading {}", private_path.display()))?,
            public: std::fs::read_to_string(&public_path)
                .with_context(|| format!("reading {}", public_path.display()))?
                .trim()
                .to_string(),
        })
    }

    /// The `known_hosts` file naming every VM of this workspace by address.
    pub fn known_hosts(&self) -> PathBuf {
        self.dir.join("known_hosts")
    }

    /// Make both key pairs if they are not there. Idempotent; an existing
    /// key is never regenerated, because every VM in the pool was built to
    /// trust it.
    pub async fn ensure(&self) -> Result<()> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        private_dir(&self.dir)?;
        for (path, comment) in [
            (self.identity(), "taste-ide workspace identity"),
            (self.host_key_path(), "taste-ide guest host key"),
        ] {
            if !path.exists() {
                self.keygen(&path, comment).await?;
            }
        }
        Ok(())
    }

    async fn keygen(&self, path: &Path, comment: &str) -> Result<()> {
        let (program, args) = taste_core::podman::host_argv(
            self.sandboxed,
            "ssh-keygen",
            [
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-C",
                comment,
                "-f",
                &path.display().to_string(),
            ],
        );
        let output = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .context("running ssh-keygen")?;
        if !output.status.success() {
            bail!(
                "ssh-keygen failed for {}: {}",
                path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    /// The `known_hosts` line for a VM at `addr`.
    fn known_hosts_line(&self, addr: SshAddr) -> Result<String> {
        Ok(format!(
            "{} {}",
            addr.known_hosts_name(),
            self.host_key()?.public
        ))
    }

    /// Record that the VM at `addr` presents this workspace's host key.
    /// Appending twice writes once.
    pub fn record_host(&self, addr: SshAddr) -> Result<()> {
        let line = self.known_hosts_line(addr)?;
        self.edit_known_hosts(|existing| {
            if existing.lines().any(|l| l == line) {
                return None;
            }
            let mut text = existing.to_string();
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&line);
            text.push('\n');
            Some(text)
        })
    }

    /// Forget the VM at `addr` — its line goes, nothing else does.
    pub fn forget_host(&self, addr: SshAddr) -> Result<()> {
        let prefix = format!("{} ", addr.known_hosts_name());
        self.edit_known_hosts(|existing| {
            if !existing.lines().any(|l| l.starts_with(&prefix)) {
                return None;
            }
            let kept: Vec<&str> = existing
                .lines()
                .filter(|l| !l.starts_with(&prefix))
                .collect();
            let mut text = kept.join("\n");
            if !text.is_empty() {
                text.push('\n');
            }
            Some(text)
        })
    }

    /// `known_hosts` read, changed by `edit` — `None` for nothing to
    /// change — and written back whole, under an exclusive lock beside it
    /// that every window's IDE takes for the same file. Read-modify-write
    /// without one lost lines: two VMs made or removed together each read
    /// the file, each wrote its own version, and the VM whose line was in
    /// the version that lost had no pinned host key — every ssh to it
    /// refused as an unknown host, and every bring-up waited out its whole
    /// timeout. Written to a part file, synced, and renamed into place, so
    /// a crash leaves the old file or the new one, never half of one.
    fn edit_known_hosts(&self, edit: impl FnOnce(&str) -> Option<String>) -> Result<()> {
        use std::io::Write as _;
        use std::os::fd::AsRawFd as _;
        let path = self.known_hosts();
        let dir = path.parent().context("known_hosts has no directory")?;
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))
            .with_context(|| format!("opening {}'s lock", path.display()))?;
        // SAFETY: flock on a descriptor this function owns, released when
        // `lock` is dropped at the end of it.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("locking {}", path.display()));
        }
        let existing = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let Some(text) = edit(&existing) else {
            return Ok(());
        };
        let part = path.with_extension("part");
        let mut file =
            std::fs::File::create(&part).with_context(|| format!("writing {}", part.display()))?;
        file.write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .with_context(|| format!("writing {}", part.display()))?;
        std::fs::rename(&part, &path).with_context(|| format!("writing {}", path.display()))?;
        if let Ok(dir) = std::fs::File::open(dir) {
            let _ = dir.sync_all();
        }
        drop(lock);
        Ok(())
    }

    /// `ssh` to the VM at `addr`, with this workspace's identity and
    /// `known_hosts` and nothing of the user's: no `~/.ssh/config`, no
    /// agent, no default keys, no `~/.ssh/known_hosts`, and nothing
    /// forwarded either way. The command to run over there follows.
    pub fn ssh_argv<I, S>(&self, addr: SshAddr, remote: I) -> (String, Vec<String>)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        taste_core::podman::host_argv(self.sandboxed, "ssh", self.ssh_args(addr, remote))
    }

    /// [`Self::ssh_argv`]'s arguments to `ssh`, for a script that already
    /// runs on the host — a disposable marker's re-check, which the close's
    /// watcher runs — and so needs no way out of the sandbox.
    pub fn ssh_args<I, S>(&self, addr: SshAddr, remote: I) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut args = self.trust();
        args.push("-o".into());
        args.push(NO_FORWARDS.into());
        args.extend(addr.route());
        args.push(addr.destination());
        args.extend(remote.into_iter().map(Into::into));
        args
    }

    /// The options every ssh to a VM starts with: no configuration but
    /// its own ([`NO_CONFIG`]), this workspace's identity and
    /// `known_hosts` alone, nothing of the user's passed through, never a
    /// question, and a bound on how long it waits ([`LIVENESS`]).
    fn trust(&self) -> Vec<String> {
        let mut args: Vec<String> = NO_CONFIG.iter().map(|arg| arg.to_string()).collect();
        args.extend([
            "-i".into(),
            self.identity().display().to_string(),
            "-o".into(),
            "IdentitiesOnly=yes".into(),
            "-o".into(),
            "IdentityAgent=none".into(),
            "-o".into(),
            format!("UserKnownHostsFile={}", self.known_hosts().display()),
            "-o".into(),
            "StrictHostKeyChecking=yes".into(),
            "-o".into(),
            "BatchMode=yes".into(),
        ]);
        for option in NOTHING_PASSED.iter().chain(&LIVENESS) {
            args.push("-o".into());
            args.push((*option).into());
        }
        args
    }
}

impl Keys {
    /// `ssh -N` to the VM at `addr`, forwarding each of `forwards` from
    /// this host's loopback to the same number on the VM's — how a
    /// container's published port in the guest is reached from here. One
    /// process for all of a container's ports; `ExitOnForwardFailure` so a
    /// port taken on either side is a dead process rather than a silent
    /// gap. What a supervisor runs where it cannot relay the ports itself
    /// ([`Self::ssh_relay_argv`]).
    pub fn ssh_tunnel_argv(&self, addr: SshAddr, forwards: &[u16]) -> (String, Vec<String>) {
        // Both loopbacks, since a port is reached as `localhost`
        // (`PortSpec::url`), which resolves to `::1` first on most hosts —
        // where a forward on 127.0.0.1 alone left `::1` to whatever else
        // held the number. Not on a host with no IPv6 loopback, where the
        // bind would fail the whole tunnel (`ExitOnForwardFailure`).
        let six = taste_core::network::ipv6_loopback();
        let mut specs = Vec::new();
        for forward in forwards {
            specs.push(format!("127.0.0.1:{forward}:127.0.0.1:{forward}"));
            if six {
                specs.push(format!("[::1]:{forward}:127.0.0.1:{forward}"));
            }
        }
        self.tunnel_argv(addr, &specs, &[])
    }

    /// [`Self::ssh_tunnel_argv`], each port forwarded to a unix socket of
    /// the IDE's rather than to this host's loopback: the IDE listens on
    /// the port itself and relays what connects, so it sees the connection
    /// and can start the port's service first (`Supervisor`'s relay). The
    /// sockets are the user's alone, and a stale one is replaced.
    pub fn ssh_relay_argv(
        &self,
        addr: SshAddr,
        sockets: &[(u16, std::path::PathBuf)],
    ) -> (String, Vec<String>) {
        let specs: Vec<String> = sockets
            .iter()
            .map(|(forward, socket)| format!("{}:127.0.0.1:{forward}", socket.display()))
            .collect();
        self.tunnel_argv(
            addr,
            &specs,
            &["StreamLocalBindUnlink=yes", "StreamLocalBindMask=0177"],
        )
    }

    fn tunnel_argv(
        &self,
        addr: SshAddr,
        specs: &[String],
        options: &[&str],
    ) -> (String, Vec<String>) {
        let (program, mut argv) = taste_core::podman::host_argv(
            self.sandboxed,
            "ssh",
            self.forward_args(addr, specs, options),
        );
        // From the sandbox, the tunnel is the host's process, and goes when
        // `flatpak-spawn` does — which is when the sandbox does — rather
        // than holding the ports after the IDE has gone.
        if self.sandboxed {
            argv.insert(0, "--watch-bus".into());
        }
        (program, argv)
    }

    /// `ssh -N`'s arguments forwarding `specs` (each `-L`'s) to the VM at
    /// `addr`, with `options` besides — for a tunnel, and for the user
    /// service that forwards a VM's podman socket
    /// (`provision::podman_forward_argv`), which runs on the host already.
    pub fn forward_args(&self, addr: SshAddr, specs: &[String], options: &[&str]) -> Vec<String> {
        let mut args: Vec<String> =
            vec!["-N".into(), "-o".into(), "ExitOnForwardFailure=yes".into()];
        args.extend(self.trust());
        for option in options {
            args.push("-o".into());
            args.push((*option).into());
        }
        for spec in specs {
            args.push("-L".into());
            args.push(spec.clone());
        }
        args.extend(addr.route());
        args.push(addr.destination());
        args
    }

    /// Tunnels to this workspace's VMs that no living IDE owns: a tunnel's
    /// ssh whose parent is not this process, found by its own arguments
    /// (this workspace's key, `ExitOnForwardFailure`). An IDE that was
    /// killed or crashed left its tunnel holding the ports it forwarded —
    /// the next launch found Personal's 8000, 5173 and 3306 taken and
    /// published its container on 8001, 5174 and 3307, while localhost:8000
    /// went to nothing (2026-10-24). Killed, so the ports are free again.
    /// Outside a sandbox only: from inside one the host's processes are not
    /// visible, and `--watch-bus` keeps the tunnel from outliving it.
    pub fn reap_orphan_tunnels(&self) -> usize {
        if self.sandboxed {
            return 0;
        }
        let me = std::process::id();
        let key = self.identity().display().to_string();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return 0;
        };
        let mut reaped = 0;
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<i32>().ok())
            else {
                continue;
            };
            let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            let argv: Vec<String> = cmdline
                .split(|b| *b == 0)
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect();
            if !is_tunnel_of(&argv, &key) {
                continue;
            }
            let parent = std::fs::read_to_string(entry.path().join("stat"))
                .ok()
                .and_then(|stat| {
                    // `pid (comm) state ppid …`; comm may hold spaces.
                    let after = stat.rsplit_once(')')?.1;
                    after.split_whitespace().nth(1)?.parse::<u32>().ok()
                });
            if parent == Some(me) {
                continue;
            }
            tracing::info!("ending ssh tunnel {pid}, left by an IDE that is gone");
            // SAFETY: a plain kill(2) of a pid read just now from /proc.
            if unsafe { libc::kill(pid, libc::SIGTERM) } == 0 {
                reaped += 1;
            }
        }
        reaped
    }

    /// The `GIT_SSH_COMMAND` for a git talking to the VM at `to`: the same
    /// options as [`Self::ssh_argv`], without the host and port, which git
    /// supplies from the URL (`peer::guest_url`), and with the proxy a
    /// vsock address is reached through. Shell-quoted, because git runs it
    /// through a shell.
    ///
    /// Git transfers share one connection per VM (OpenSSH multiplexing),
    /// kept a minute past the last: a sync runs a fetch or a push per
    /// branch and per submodule, and a fresh handshake for each was a
    /// burst that sshd's handshake limit dropped (2026-10-09), besides
    /// costing each its own key exchange. The socket lives in the runtime
    /// directory, which only the user can enter — never `/tmp`, where
    /// another account could plant one and take the IDE's git traffic.
    /// No runtime directory, no sharing.
    pub fn git_ssh_command(&self, to: SshAddr) -> String {
        let quote = |s: String| format!("'{}'", s.replace('\'', "'\\''"));
        let route = match to {
            SshAddr::Vsock(_) => to.route().into_iter().map(quote).collect(),
            SshAddr::Loopback(_) => Vec::new(),
        };
        let mux = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute() && dir.is_dir())
            .map(|dir| {
                [
                    "-o".to_string(),
                    "ControlMaster=auto".into(),
                    "-o".into(),
                    quote(format!(
                        "ControlPath={}",
                        dir.join("taste-ssh-%C").display()
                    )),
                    "-o".into(),
                    "ControlPersist=60".into(),
                ]
            })
            .into_iter()
            .flatten();
        let trust = self
            .trust()
            .into_iter()
            .chain(["-o".to_string(), NO_FORWARDS.into()])
            .map(quote);
        std::iter::once(self.ssh.clone().unwrap_or_else(|| "ssh".to_string()))
            .chain(trust)
            .chain(route)
            .chain(mux)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// `0700` on the directory that holds private keys.
fn private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("restricting {}", dir.display()))
}

/// Whether `argv` is a port tunnel with `key`: ssh, `ExitOnForwardFailure`,
/// that key, and a forward — what [`Keys::ssh_tunnel_argv`] runs, and
/// nothing a user's own ssh would be. Not a VM's podman forward, which
/// is the same shape run by the user's systemd rather than by an IDE, and
/// lives as long as its VM does (`provision::podman_forward_argv`).
fn is_tunnel_of(argv: &[String], key: &str) -> bool {
    argv.first()
        .is_some_and(|program| program == "ssh" || program.ends_with("/ssh"))
        && argv.iter().any(|arg| arg == "ExitOnForwardFailure=yes")
        && argv.iter().any(|arg| arg == key)
        && argv.iter().any(|arg| arg == "-L")
        && !argv
            .iter()
            .any(|arg| arg.ends_with(&format!(":{}", crate::provision::GUEST_PODMAN_SOCKET)))
}

#[cfg(test)]
mod tests {
    /// A tunnel is told by its own arguments: this workspace's key and a
    /// forward, never a user's ssh, nor another workspace's tunnel.
    #[test]
    fn a_tunnel_is_told_by_its_key_and_forward() {
        let keys = super::Keys::for_workspace(std::path::Path::new("/work/sb"));
        let key = keys.identity().display().to_string();
        let (program, argv) = keys.ssh_tunnel_argv(super::SshAddr::Vsock(4711), &[8000]);
        let mut full = vec![program];
        full.extend(argv);
        if full[0] == "ssh" {
            assert!(super::is_tunnel_of(&full, &key), "{full:?}");
        }
        // A VM's podman forward is the same shape, and is no IDE's to reap.
        let mut forward = vec!["ssh".to_string()];
        forward.extend(keys.forward_args(
            super::SshAddr::Vsock(4711),
            &[format!(
                "/run/user/1000/taste-ide/x.podman.sock:{}",
                crate::provision::GUEST_PODMAN_SOCKET
            )],
            &["StreamLocalBindUnlink=yes"],
        ));
        assert!(!super::is_tunnel_of(&forward, &key), "{forward:?}");
        let other = super::Keys::for_workspace(std::path::Path::new("/work/other"));
        assert!(!super::is_tunnel_of(
            &full,
            &other.identity().display().to_string()
        ));
        let mine: Vec<String> = ["ssh", "-L", "8000:localhost:8000", "host"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(!super::is_tunnel_of(&mine, &key));
    }

    /// A relaying tunnel forwards each port to the IDE's socket, replacing
    /// a stale one, and is still told as this workspace's by the sweep.
    #[test]
    fn a_relaying_tunnel_forwards_to_the_ides_sockets() {
        let keys = super::Keys::for_workspace(std::path::Path::new("/work/sb"));
        let key = keys.identity().display().to_string();
        let socket = std::path::PathBuf::from("/run/user/1000/taste-x-primary-port-8000.sock");
        let (program, argv) = keys.ssh_relay_argv(super::SshAddr::Vsock(4711), &[(8000, socket)]);
        let mut full = vec![program];
        full.extend(argv);
        let at = full.iter().position(|a| a == "-L").unwrap();
        assert_eq!(
            full[at + 1],
            "/run/user/1000/taste-x-primary-port-8000.sock:127.0.0.1:8000"
        );
        assert!(
            full.iter().any(|a| a == "StreamLocalBindUnlink=yes"),
            "{full:?}"
        );
        assert!(
            !full.iter().any(|a| a.starts_with("127.0.0.1:8000:")),
            "{full:?}"
        );
        if full[0] == "ssh" {
            assert!(super::is_tunnel_of(&full, &key), "{full:?}");
        }
    }

    use super::*;

    fn keys_with_host_key(dir: &Path) -> Keys {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("host_ed25519"), "PRIVATE\n").unwrap();
        std::fs::write(
            dir.join("host_ed25519.pub"),
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHostKey taste-ide guest host key\n",
        )
        .unwrap();
        Keys {
            dir: dir.to_path_buf(),
            sandboxed: false,
            ssh: None,
        }
    }

    /// The keys are the workspace's, in its state directory, beside the
    /// Anthropic credential — inside the backup's exclusion.
    #[test]
    fn the_keys_live_in_the_workspaces_state_directory() {
        let root = Path::new("/work/some-project");
        let keys = Keys::for_workspace(root);
        let state = taste_core::state::workspace_state_dir(root);
        assert!(keys.dir().starts_with(&state), "{}", keys.dir().display());
        assert!(keys.dir().ends_with("guest"));
        assert!(keys.identity().ends_with("guest/id_ed25519"));
        assert!(keys.known_hosts().ends_with("guest/known_hosts"));
    }

    /// One line per address, written once however often it is recorded,
    /// and forgotten without touching the others: a VM here by its CID, a
    /// cloud host by its tunnel's port.
    #[test]
    fn known_hosts_is_one_line_per_address_and_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let keys = keys_with_host_key(dir.path());
        keys.record_host(SshAddr::Vsock(40001)).unwrap();
        keys.record_host(SshAddr::Vsock(40001)).unwrap();
        keys.record_host(SshAddr::Vsock(40002)).unwrap();
        keys.record_host(SshAddr::Loopback(40001)).unwrap();
        let text = std::fs::read_to_string(keys.known_hosts()).unwrap();
        assert_eq!(text.lines().count(), 3, "{text}");
        assert!(text.contains("vsock%40001 ssh-ed25519 "), "{text}");
        assert!(text.contains("[127.0.0.1]:40001 ssh-ed25519 "), "{text}");
        keys.forget_host(SshAddr::Vsock(40001)).unwrap();
        let text = std::fs::read_to_string(keys.known_hosts()).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.contains("vsock%40002 "), "{text}");
        assert!(text.contains("[127.0.0.1]:40001 "), "{text}");
        // Forgetting an address that was never there is not an error.
        keys.forget_host(SshAddr::Vsock(1)).unwrap();
    }

    /// Writers at once lose no line: each VM made or removed together
    /// with others keeps or loses its own line and no one else's, and the
    /// file is never seen half written.
    #[test]
    fn known_hosts_writers_at_once_lose_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let keys = keys_with_host_key(dir.path());
        keys.record_host(SshAddr::Vsock(7)).unwrap();
        let threads: Vec<_> = (0..16u32)
            .map(|n| {
                let keys = Keys {
                    dir: keys.dir.clone(),
                    sandboxed: false,
                    ssh: None,
                };
                std::thread::spawn(move || {
                    for round in 0..8u32 {
                        let cid = 1000 + n * 100 + round;
                        keys.record_host(SshAddr::Vsock(cid)).unwrap();
                        if round % 2 == 1 {
                            keys.forget_host(SshAddr::Vsock(cid)).unwrap();
                        }
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let text = std::fs::read_to_string(keys.known_hosts()).unwrap();
        assert_eq!(text.lines().count(), 1 + 16 * 4, "{text}");
        assert!(text.contains("vsock%7 "), "{text}");
        for n in 0..16u32 {
            for round in 0..8u32 {
                let line = format!("vsock%{} ", 1000 + n * 100 + round);
                assert_eq!(text.contains(&line), round % 2 == 0, "{line} in {text}");
            }
        }
        assert!(!keys.known_hosts().with_extension("part").exists());
    }

    /// No ssh the IDE runs reads a configuration but its own command line,
    /// passes the user's agent or display, or forwards what it was not
    /// told to: the commands, the tunnels, the podman forward, and git's.
    #[test]
    fn no_ssh_reads_the_users_config_or_passes_anything_through() {
        let dir = tempfile::tempdir().unwrap();
        let keys = keys_with_host_key(dir.path());
        let addr = SshAddr::Vsock(40001);
        let command = keys.ssh_args(addr, ["true"]);
        let (_, tunnel) = keys.ssh_tunnel_argv(addr, &[8000]);
        let forward = keys.forward_args(addr, &["/run/x.sock:/run/y.sock".into()], &[]);
        for (what, args, forwards) in [
            ("command", &command, false),
            ("tunnel", &tunnel, true),
            ("forward", &forward, true),
        ] {
            assert!(
                args.windows(2).any(|pair| pair == ["-F", "none"]),
                "{what}: {args:?}"
            );
            for option in ["ForwardAgent=no", "ForwardX11=no"] {
                assert!(args.iter().any(|a| a == option), "{what}: {args:?}");
            }
            assert_eq!(
                args.iter().any(|a| a == "ClearAllForwardings=yes"),
                !forwards,
                "{what}: {args:?}"
            );
            // What the user's config gave a vsock address, given here.
            assert!(
                args.iter()
                    .any(|a| a == &format!("ProxyCommand={SSH_PROXY} %h %p")),
                "{what}: {args:?}"
            );
        }
        let git = keys.git_ssh_command(addr);
        for option in [
            "'-F' 'none'",
            "'ForwardAgent=no'",
            "'ForwardX11=no'",
            "'ClearAllForwardings=yes'",
        ] {
            assert!(git.contains(option), "{git}");
        }
    }

    /// Nothing of the user's: not their agent, not their default keys, not
    /// their known_hosts. The VM is the project's, and so is the trust.
    #[test]
    fn ssh_uses_only_the_workspaces_own_material() {
        let dir = tempfile::tempdir().unwrap();
        let keys = keys_with_host_key(dir.path());
        let (program, args) = keys.ssh_argv(SshAddr::Vsock(40001), ["git", "init", "/x"]);
        assert_eq!(program, "ssh");
        let joined = args.join(" ");
        assert!(joined.contains("IdentitiesOnly=yes"), "{joined}");
        assert!(joined.contains("IdentityAgent=none"), "{joined}");
        assert!(
            joined.contains(&format!(
                "UserKnownHostsFile={}",
                keys.known_hosts().display()
            )),
            "{joined}"
        );
        assert!(joined.contains("StrictHostKeyChecking=yes"), "{joined}");
        // Over vsock, through systemd's proxy, which hands ssh the
        // connection: no port anywhere.
        assert!(
            joined.ends_with(&format!(
                "-o ProxyCommand={SSH_PROXY} %h %p -o ProxyUseFdpass=yes -o CheckHostIP=no \
                 core@vsock%40001 git init /x"
            )),
            "{joined}"
        );
        // A cloud host's tunnel is a port on the loopback.
        let (_, args) = keys.ssh_argv(SshAddr::Loopback(40001), ["true"]);
        assert!(
            args.join(" ").ends_with("-p 40001 core@127.0.0.1 true"),
            "{args:?}"
        );

        // A tunnel is the same trust with forwards and no command.
        let (program, args) = keys.ssh_tunnel_argv(SshAddr::Loopback(40001), &[8000, 3000]);
        assert_eq!(program, "ssh");
        let joined = args.join(" ");
        assert!(
            joined.starts_with("-N -o ExitOnForwardFailure=yes"),
            "{joined}"
        );
        assert!(
            joined.contains("-L 127.0.0.1:8000:127.0.0.1:8000"),
            "{joined}"
        );
        assert!(
            joined.contains("-L 127.0.0.1:3000:127.0.0.1:3000"),
            "{joined}"
        );
        assert_eq!(
            joined.contains("-L [::1]:3000:127.0.0.1:3000"),
            taste_core::network::ipv6_loopback(),
            "{joined}"
        );
        assert!(joined.ends_with("-p 40001 core@127.0.0.1"), "{joined}");

        // git gets the same trust, quoted for its shell, and no host or
        // port — those come from the URL — and the proxy a vsock address
        // is reached through.
        let command = keys.git_ssh_command(SshAddr::Loopback(40001));
        assert!(!command.contains("ProxyCommand"), "{command}");
        let vsock = keys.git_ssh_command(SshAddr::Vsock(40001));
        assert!(
            vsock.contains(&format!("'ProxyCommand={SSH_PROXY} %h %p'")),
            "{vsock}"
        );
        assert!(!vsock.contains("vsock%"), "{vsock}");
        assert!(command.starts_with("ssh '-F' 'none' '-i' '"), "{command}");
        assert!(command.contains("IdentitiesOnly=yes"), "{command}");
        assert!(command.contains("'UserKnownHostsFile="), "{command}");
        assert!(command.contains("BatchMode=yes"), "{command}");
        for option in LIVENESS {
            assert!(command.contains(option), "{command}");
            assert!(joined.contains(option), "{joined}");
        }
        assert!(!command.contains("127.0.0.1"), "{command}");
        // Shared, when there is a runtime directory to keep the socket
        // in, and only there.
        match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
            Some(dir) if dir.is_absolute() && dir.is_dir() => {
                assert!(command.contains("ControlMaster=auto"), "{command}");
                assert!(
                    command.contains(&format!("'ControlPath={}/taste-ssh-%C'", dir.display())),
                    "{command}"
                );
            }
            _ => assert!(!command.contains("ControlMaster"), "{command}"),
        }
    }
}
