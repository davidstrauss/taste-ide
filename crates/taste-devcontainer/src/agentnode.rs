//! **The agent's own node, deployed beside the project's container.**
//!
//! Every ACP adapter here is a node program, and so are the MCP bridge and
//! the auth forwarder that ride with it — so an agent could only move into
//! a project's container whose image happened to carry node, and one that
//! did not (a plain Rust or Python image) left the agent outside, where on
//! a bare host there is nothing to run it at all. VS Code has the same
//! problem with its server and answers it by bringing its own node into
//! the container. This is that answer (David, 2026-09-23: "set up the
//! ability to inject our own node runtime as part of deploying the agent
//! into the container").
//!
//! - **Fetched once per VM**, into the workspace's directory there
//!   ([`guest_dir`]), from nodejs.org's official Linux build — pinned by
//!   version and checked against the SHA-256 recorded here, the way the
//!   IDE's other downloads are, so what runs is what was reviewed. The
//!   fetch runs in the VM over the workspace's ssh identity
//!   ([`ensure_in_vm`]), right after the files service is up and before any
//!   environment's container starts.
//! - **Mounted read-only** into every environment's container at
//!   [`IN_CONTAINER`] ([`mount_arg`]), so the project's image is not
//!   modified and the agent cannot modify the runtime.
//! - **Preferred when it runs**: the container's probe asks our node for
//!   its version ([`PROBE`]), which is also what tells a C library it
//!   cannot run on — the official build is glibc's, and an Alpine (musl)
//!   image falls back to its own node or, lacking one, keeps the agent
//!   out, saying why. Alpine is not supported yet, by decision.
//! - **Task rides along** (`taste_core::tasks::IDE_TASK_VERSION`): one
//!   static binary, pinned and summed the same way, fetched in the same
//!   pass, so the Tasks section lists and runs a project's Taskfile whatever
//!   its image carries — the image's own Task first, this one otherwise
//!   (David, 2026-10-04: "Can I have tasks always work in devcontainers,
//!   similarly to how agents always work by the IDE loading in the
//!   support?").
//! - **The adapter rides along too** (`taste_core::agent_runtime`):
//!   Claude Code's pinned ACP adapter (`taste_core::orchestration::
//!   CLAUDE_CODE_ADAPTER`) installed once, with this node's own `npm`, into
//!   `agents/<package>-<version>`, and run from there by every container on
//!   the VM in place of `npx` (`taste_acp::relocate`). Each environment had
//!   fetched its own through `npx` into its home volume — 745 MiB of
//!   `~/.npm` in one, a superseded version's included — and run it under
//!   an `npm exec` that sat idle beside it for the whole session, 75 MiB;
//!   and since every copy was a file of its own, nothing of the `claude`
//!   binary or the adapter's code was shared between two agents
//!   (2026-10-26). Installed once, it is one file every container maps.
//!   Pinned as `npx` pinned it, and checked as `npx` checked it: npm
//!   verifies each package against the registry's integrity hash. An
//!   install that does not arrive says so and leaves the containers on
//!   `npx`.
//! - **One per VM, not per workspace** ([`guest_dir`]): a VM serves one
//!   workspace, and a directory that names none is one the golden base can
//!   carry (`crate::golden`), so a VM made from it has everything here
//!   before its first container starts.
//! - **Versions accumulate.** A bump fetches the new build beside the old
//!   one rather than replacing it, because an agent already running holds
//!   the old path; a VM is disposable, so the old ones go with it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

/// The node the agent runs on: the current LTS when pinned. Bump it with
/// both sums below, from `https://nodejs.org/dist/v<version>/SHASUMS256.txt`.
/// Whatever shared libraries the build asks for beyond the base a system
/// can be counted on for ride along with it ([`SELF_CONTAIN`]), so a bump
/// that brings a new one needs nothing from the VM or the image.
pub const NODE_VERSION: &str = "26.14.0";
/// `node-v26.14.0-linux-x64.tar.gz`.
const NODE_SHA256_X64: &str = "a7fa9204c3f21869de0e3e6658ad8fbd119ade99de373d5791c3b72a7f34341c";
/// `node-v26.14.0-linux-arm64.tar.gz`.
const NODE_SHA256_ARM64: &str = "206121672327663b8b41d73a3a72bd412f4e5d336aad55cbdb3abe4af06787c7";

/// What makes a node build carry its own libraries, run as root in a
/// throwaway container of the files service's image with the build's
/// directory at `/n`: every library `bin/node` asks for outside glibc's
/// own and the C++ runtime's is copied from the image into `shlib/`, and
/// the binary's RUNPATH pointed there (`$ORIGIN/../shlib`), which is
/// searched before the system's directories and is not inherited by
/// anything the node runs — unlike `LD_LIBRARY_PATH`, which would have put
/// these libraries in front of every program an agent starts.
///
/// Why: Node 26's official x64 build links `libatomic.so.1`, which Fedora
/// CoreOS does not ship and neither do slim container bases — Fedora's own
/// among them, where a desktop Fedora has it installed by something else.
/// So in the VM, where `npm` installs the adapter, node would not start
/// and no adapter was installed; and in a container from `fedora:44` the
/// agent had no node to move in with, and started nowhere (2026-11-17).
///
/// glibc and the C++ runtime stay the system's. A newer glibc cannot be
/// carried this way at all, and a libstdc++ from the files service's
/// Fedora asks for a glibc as new as that Fedora's, which would refuse
/// older images that run the official build today; the official build
/// asks only for what its stated minimum (glibc 2.28) provides. What does
/// ride along is checked for the same reason: `libatomic` asks for
/// GLIBC_2.14.
///
/// The binary is patched as a copy and renamed into place, so a node
/// already running (a container that had the library) keeps the file it
/// has. `patchelf` and the libraries come from the files service's image
/// (data/baseline-environment/Containerfile), which the IDE pins the same
/// way it pins the rest. A VM builds it before this deploy runs, except
/// one whose keeper outlived a change to it: there the deploy runs first,
/// on whatever node runs, and again once the current image is built
/// (`EnvironmentRegistry::catch_up_service_image`).
pub const SELF_CONTAIN: &str = r#"set -eu
cd /n
mkdir -p shlib
for so in $(patchelf --print-needed bin/node); do
  case "$so" in
    libc.so.*|libm.so.*|libdl.so.*|libpthread.so.*|librt.so.*|ld-linux*|libstdc++.so.*|libgcc_s.so.*) continue ;;
  esac
  src=""
  for p in /usr/lib64 /usr/lib /lib64 /lib; do
    if [ -e "$p/$so" ]; then src="$p/$so"; break; fi
  done
  if [ -z "$src" ]; then
    echo "node needs $so, and the files service image does not carry it" >&2
    exit 1
  fi
  cp -L "$src" "shlib/$so"
done
if [ -n "$(ls shlib)" ] && [ "$(patchelf --print-rpath bin/node)" != '$ORIGIN/../shlib' ]; then
  cp -p bin/node bin/.node.new
  patchelf --set-rpath '$ORIGIN/../shlib' bin/.node.new
  mv bin/.node.new bin/node
fi"#;

/// Where the runtime directory is mounted in an environment's container.
pub const IN_CONTAINER: &str = taste_core::agent_runtime::IN_CONTAINER;

/// The runtime directory in the VM: `taste/.agent-runtime` under core's
/// home, beside every workspace directory there. One per VM, since a VM
/// serves one workspace, and so one the golden base can carry. VMs made
/// before it keep a `.taste-agent-runtime` in their workspace's directory
/// that their running containers still mount; it goes with the VM.
pub fn guest_dir() -> PathBuf {
    PathBuf::from(format!(
        "/var/home/{}/taste/.agent-runtime",
        crate::provision::GUEST_USER
    ))
}

/// The `-v` value that mounts [`guest_dir`] at [`IN_CONTAINER`], read-only,
/// with the shared SELinux label every container of the VM may read.
pub fn mount_arg() -> String {
    format!("{}:{IN_CONTAINER}:ro,z", guest_dir().display())
}

/// The fetch, as it runs in the VM (`sh -s`, fed on stdin). Its arguments
/// are the directory, the version, and the two sums, all fixed tokens; it
/// prints the build's directory name. The directory is made first and
/// whatever happens after, because an environment's container mounts it
/// and podman refuses a bind whose source is missing.
///
/// Task comes with it (`taste_core::tasks::IDE_TASK_VERSION`, arguments five
/// to seven), into `task-v<version>-linux-<arch>/task` beside the node, so
/// the project's tasks list and run whatever its image carries. A Task that
/// does not arrive says so on stderr and leaves the node's deploy alone.
///
/// And the adapter (arguments eight and nine, its package spec and its
/// `taste_core::agent_runtime::agent_key`), installed with this node's
/// own `npm` into a scratch directory and moved into `agents/<key>` once whole, with `run` linked to
/// the command `npx` would have run: the package's own bin, or its only
/// one. Its npm cache is the scratch directory's, gone with it. One that
/// does not arrive says so on stderr, as Task's does.
///
/// And Compose (`crate::compose::VERSION`, arguments ten to twelve), into
/// `compose-v<version>/docker-compose`: not for containers, which never
/// see it, but for the IDE, which brings a Compose environment up with it
/// over ssh. One that does not arrive says so on stderr, as Task's does.
const FETCH: &str = r#"set -eu
dir="$1"; ver="$2"; tver="$5"; pkg="${8:-}"; key="${9:-}"; cver="${10:-}"; img="${13:-}"
mkdir -p "$dir"
runs() { "$1/bin/node" --version >/dev/null 2>&1; }
contain() {
  [ -n "$img" ] || { echo "no files service image to give node $ver its libraries from" >&2; return 1; }
  podman run --rm --pull=never --network=none --user 0 -v "$1:/n:z" --entrypoint sh "$img" -c "$selfcontain"
}
case "$(uname -m)" in
  x86_64) arch=x64; sum="$3"; tarch=amd64; tsum="$6"; carch=x86_64; csum="${11:-}" ;;
  aarch64) arch=arm64; sum="$4"; tarch=arm64; tsum="$7"; carch=aarch64; csum="${12:-}" ;;
  *) echo "no node build for $(uname -m)" >&2; exit 3 ;;
esac
name="node-v$ver-linux-$arch"
tname="task-v$tver-linux-$tarch"
cname="compose-v$cver"
if runs "$dir/$name" && [ -x "$dir/$tname/task" ] &&
  { [ -z "$key" ] || [ -x "$dir/agents/$key/run" ]; } &&
  { [ -z "$cver" ] || [ -x "$dir/$cname/docker-compose" ]; }; then echo "$name"; exit 0; fi
tmp=$(mktemp -d "$dir/.fetch.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
if [ ! -x "$dir/$name/bin/node" ]; then
  curl -fsSL --retry 3 -o "$tmp/node.tar.gz" "https://nodejs.org/dist/v$ver/$name.tar.gz"
  echo "$sum  $tmp/node.tar.gz" | sha256sum -c --quiet -
  tar -xzf "$tmp/node.tar.gz" -C "$tmp"
  runs "$tmp/$name" || contain "$tmp/$name" || true
  mv "$tmp/$name" "$dir/$name" || [ -x "$dir/$name/bin/node" ]
elif ! runs "$dir/$name"; then
  # Deployed before it carried its libraries: given them where it is.
  contain "$dir/$name" || true
fi
nodesaid=$("$dir/$name/bin/node" --version 2>&1) ||
  echo "node $ver does not run in the VM: $nodesaid" >&2
if [ ! -x "$dir/$tname/task" ]; then
  mkdir -p "$tmp/$tname" &&
    curl -fsSL --retry 3 -o "$tmp/task.tar.gz" \
      "https://github.com/go-task/task/releases/download/v$tver/task_linux_$tarch.tar.gz" &&
    echo "$tsum  $tmp/task.tar.gz" | sha256sum -c --quiet - &&
    tar -xzf "$tmp/task.tar.gz" -C "$tmp/$tname" task &&
    { mv "$tmp/$tname" "$dir/$tname" || [ -x "$dir/$tname/task" ]; } ||
    echo "task $tver was not deployed" >&2
fi
if [ -n "$cver" ] && [ ! -x "$dir/$cname/docker-compose" ]; then
  mkdir -p "$tmp/$cname" &&
    curl -fsSL --retry 3 -o "$tmp/$cname/docker-compose" \
      "https://github.com/docker/compose/releases/download/v$cver/docker-compose-linux-$carch" &&
    echo "$csum  $tmp/$cname/docker-compose" | sha256sum -c --quiet - &&
    chmod +x "$tmp/$cname/docker-compose" &&
    { mv "$tmp/$cname" "$dir/$cname" || [ -x "$dir/$cname/docker-compose" ]; } ||
    echo "compose $cver was not deployed" >&2
fi
if [ -n "$key" ] && [ ! -x "$dir/agents/$key/run" ] && runs "$dir/$name"; then
  mkdir -p "$dir/agents" "$tmp/agent" &&
    PATH="$dir/$name/bin:$PATH" npm install --prefix "$tmp/agent" --cache "$tmp/npm-cache" \
      --no-audit --no-fund --omit=dev --loglevel=error "$pkg" >&2 &&
    bin=$(PATH="$dir/$name/bin:$PATH" node -e '
      const name=process.argv[1], p=require(process.argv[2]+"/node_modules/"+name+"/package.json");
      const b=typeof p.bin==="string" ? p.bin : (p.bin[name.split("/").pop()] || Object.values(p.bin)[0]);
      process.stdout.write("node_modules/"+name+"/"+b)' "${pkg%@*}" "$tmp/agent") &&
    [ -f "$tmp/agent/$bin" ] && chmod +x "$tmp/agent/$bin" && ln -s "$bin" "$tmp/agent/run" &&
    { mv "$tmp/agent" "$dir/agents/$key" || [ -x "$dir/agents/$key/run" ]; } ||
    echo "the agent's adapter $pkg was not installed for the VM" >&2
fi
echo "$name"
"#;

/// What the VM's shell is fed: [`SELF_CONTAIN`] as `$selfcontain`, by a
/// quoted heredoc, since a script cannot ride in ssh's one-line arguments,
/// and then [`FETCH`].
fn fetch_script() -> String {
    format!("selfcontain=$(cat <<'SELF_CONTAIN'\n{SELF_CONTAIN}\nSELF_CONTAIN\n)\n{FETCH}")
}

/// The files service's image in the VM, by the tag a VM builds it under:
/// where [`SELF_CONTAIN`] finds `patchelf` and the libraries.
fn service_image() -> Result<String> {
    let config = crate::baseline::ensure_baseline_config()?;
    let hash = crate::hash::build_hash(&config)?;
    Ok(taste_core::environment::env_image_tag(&hash))
}

/// Make sure the VM at `ssh` has the pinned node and Task in
/// [`guest_dir`], fetching them the first time. Blocking; the node build's
/// directory name back, and what the fetch said on its way — Task,
/// Compose, or the adapter not arriving, which the node's deploy goes on
/// without.
pub fn ensure_in_vm(
    ssh: crate::keys::SshAddr,
    workspace_root: &Path,
) -> Result<(String, Option<String>)> {
    let keys = crate::keys::Keys::for_workspace(workspace_root);
    let dir = guest_dir().display().to_string();
    let adapter = taste_core::orchestration::CLAUDE_CODE_ADAPTER;
    let key = taste_core::agent_runtime::agent_key(adapter)
        .context("the pinned adapter names no version")?;
    let image = service_image().context("naming the files service's image")?;
    // ssh joins its arguments into one line for the guest's shell, so each
    // must be a token that shell leaves alone; all of them are ours.
    use taste_core::tasks::{IDE_TASK_SHA256_AMD64, IDE_TASK_SHA256_ARM64, IDE_TASK_VERSION};
    for token in [
        &dir,
        NODE_VERSION,
        NODE_SHA256_X64,
        NODE_SHA256_ARM64,
        IDE_TASK_VERSION,
        IDE_TASK_SHA256_AMD64,
        IDE_TASK_SHA256_ARM64,
        adapter,
        &key,
        crate::compose::VERSION,
        crate::compose::SHA256_X86_64,
        crate::compose::SHA256_AARCH64,
        &image,
    ] {
        if !token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '-' | '_' | '@'))
        {
            bail!("{token} is not a token the guest's shell can be handed as it is");
        }
    }
    let (program, args) = keys.ssh_argv(
        ssh,
        [
            "sh".to_string(),
            "-s".into(),
            "--".into(),
            dir,
            NODE_VERSION.into(),
            NODE_SHA256_X64.into(),
            NODE_SHA256_ARM64.into(),
            IDE_TASK_VERSION.into(),
            IDE_TASK_SHA256_AMD64.into(),
            IDE_TASK_SHA256_ARM64.into(),
            adapter.into(),
            key,
            crate::compose::VERSION.into(),
            crate::compose::SHA256_X86_64.into(),
            crate::compose::SHA256_AARCH64.into(),
            image,
        ],
    );
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running ssh to deploy the agent's node into the guest")?;
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().context("ssh took no stdin")?;
        stdin.write_all(fetch_script().as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "deploying node {NODE_VERSION} for the agent: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Ok((name, (!said.is_empty()).then_some(said)))
}

/// Run in an environment's container: the `bin` directory of the pinned
/// node, when it is mounted and actually runs there, printed; exit 1
/// otherwise, with what the node said on stderr when it is there and would
/// not run. Running it is the test, because a build this C library cannot
/// load is present and useless — and what it said is the reason, which a
/// guess at one (an Alpine image's C library) once stood in for while the
/// real one was a library the image did not carry (2026-11-17).
pub const PROBE: &str = r#"for d in /opt/taste-agent/node-v26.14.0-linux-*; do
  if [ -x "$d/bin/node" ]; then
    if said=$("$d/bin/node" --version 2>&1); then echo "$d/bin"; exit 0; fi
    printf '%s\n' "$said" >&2
  fi
done
exit 1"#;

/// Run in an environment's container: the directory of the IDE's pinned
/// Task, when it is mounted and runs there, printed; exit 1 otherwise.
/// What goes last on an agent's `PATH` (`taste_acp::Relocation::task_dir`)
/// and an agent's `ide_exec` shell lines'.
pub fn task_probe() -> String {
    format!(
        r#"for d in {IN_CONTAINER}/task-v{}-linux-*; do
  if [ -x "$d/task" ] && "$d/task" --version >/dev/null 2>&1; then echo "$d"; exit 0; fi
done
exit 1"#,
        taste_core::tasks::IDE_TASK_VERSION
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_task_probe_looks_for_the_pinned_task() {
        assert!(task_probe().contains(&format!(
            "{IN_CONTAINER}/task-v{}-linux-",
            taste_core::tasks::IDE_TASK_VERSION
        )));
    }

    /// The probe looks for the version that is pinned, not a stale copy of
    /// its number.
    #[test]
    fn the_probe_looks_for_the_pinned_version() {
        assert!(PROBE.contains(&format!("{IN_CONTAINER}/node-v{NODE_VERSION}-linux-")));
    }

    #[test]
    fn the_sums_are_sha256_hex() {
        for sum in [NODE_SHA256_X64, NODE_SHA256_ARM64] {
            assert_eq!(sum.len(), 64);
            assert!(sum.chars().all(|c| c.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn the_runtime_is_mounted_read_only_beside_the_checkouts() {
        let root = Path::new("/home/u/project");
        let mount = mount_arg();
        assert!(mount.ends_with(&format!(":{IN_CONTAINER}:ro,z")), "{mount}");
        // Beside every workspace's directory, and in none of them.
        let workspace = crate::provision::guest_workspace_dir(root);
        assert_eq!(guest_dir().parent(), workspace.parent());
        assert!(!guest_dir().starts_with(&workspace));
    }

    /// A package spec is installed under one token that keeps its version,
    /// and a spec without one is never shared.
    #[test]
    fn an_adapter_is_installed_under_its_name_and_version() {
        assert_eq!(
            taste_core::agent_runtime::agent_key("@agentclientprotocol/claude-agent-acp@0.81.0")
                .as_deref(),
            Some("agentclientprotocol-claude-agent-acp-0.81.0")
        );
        assert_eq!(
            taste_core::agent_runtime::agent_key("left-pad@1.3.0").as_deref(),
            Some("left-pad-1.3.0")
        );
        for unpinned in ["@scope/name", "name", "@scope/name@", "a b@1"] {
            assert_eq!(
                taste_core::agent_runtime::agent_key(unpinned),
                None,
                "{unpinned}"
            );
        }
        assert_eq!(
            taste_core::agent_runtime::preinstalled_run(
                taste_core::orchestration::CLAUDE_CODE_ADAPTER
            )
            .unwrap(),
            format!(
                "{IN_CONTAINER}/agents/{}/run",
                taste_core::agent_runtime::agent_key(
                    taste_core::orchestration::CLAUDE_CODE_ADAPTER
                )
                .unwrap()
            )
        );
    }

    /// The fetch script, run for real against a directory that already
    /// holds the node and the Task: it answers with the name and fetches
    /// nothing.
    #[test]
    fn a_vm_that_has_the_build_is_not_fetched_again() {
        let dir = tempfile::tempdir().unwrap();
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            _ => return,
        };
        use taste_core::tasks::{IDE_TASK_SHA256_AMD64, IDE_TASK_SHA256_ARM64, IDE_TASK_VERSION};
        let tarch = if arch == "x64" { "amd64" } else { "arm64" };
        let name = format!("node-v{NODE_VERSION}-linux-{arch}");
        let bin = dir.path().join(&name).join("bin");
        let task_dir = dir
            .path()
            .join(format!("task-v{IDE_TASK_VERSION}-linux-{tarch}"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&task_dir).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let key = "pkg-1.0.0";
        let run = dir.path().join("agents").join(key);
        std::fs::create_dir_all(&run).unwrap();
        let compose = dir
            .path()
            .join(format!("compose-v{}", crate::compose::VERSION));
        std::fs::create_dir_all(&compose).unwrap();
        for exe in [
            bin.join("node"),
            task_dir.join("task"),
            run.join("run"),
            compose.join("docker-compose"),
        ] {
            std::fs::write(&exe, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = Command::new("sh")
            .args(["-c", &fetch_script(), "fetch"])
            .args([
                dir.path().to_str().unwrap(),
                NODE_VERSION,
                NODE_SHA256_X64,
                NODE_SHA256_ARM64,
                IDE_TASK_VERSION,
                IDE_TASK_SHA256_AMD64,
                IDE_TASK_SHA256_ARM64,
                "pkg@1.0.0",
                key,
                crate::compose::VERSION,
                crate::compose::SHA256_X86_64,
                crate::compose::SHA256_AARCH64,
            ])
            // No network in this test: a fetch would fail, which is the
            // point — none is made.
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), name);
    }
}
