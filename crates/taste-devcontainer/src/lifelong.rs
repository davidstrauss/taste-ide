//! A child process that lives as long as the IDE does, and no longer.
//!
//! A podman client that follows a container — its logs, its events — is a
//! client of the VM's podman socket for as long as it runs, and a guest
//! takes any client of that socket for the IDE being there
//! (`provision::GUEST_IDLE_OFF_TEMPLATE`), so its VM never powers off.
//! tokio's `kill_on_drop` kills a child when its handle is dropped, which
//! a process that quits, crashes, or is killed never does: the followers of
//! windows that had closed were reparented to systemd and went on
//! following, and two closed projects' VMs held 20.8 of a 31.2 GiB host for
//! hours, until a third project's VM was refused the room (2026-12-10).
//!
//! So the child is told to die with its parent (`PR_SET_PDEATHSIG`); it is
//! spawned from a thread that lives as long as the process
//! ([`crate::cloud::spawn_for_life`]), since Linux counts the spawning
//! THREAD as the parent and the runtime retires its pool's threads; and
//! from the Flatpak's sandbox it goes through `flatpak-spawn --watch-bus`
//! ([`crate::Substrate::lifelong_command`]), which ends the host's process
//! when the sandbox's goes.

use std::process::{Child, Command};

/// A child spawned to live no longer than the IDE ([`Lifelong::spawn`]).
/// Dropped, it is killed and reaped — what `kill_on_drop` does, for a task
/// that is aborted.
pub(crate) struct Lifelong {
    child: Option<Child>,
}

impl Lifelong {
    /// `command` spawned to die with this process. Its stdio is the
    /// caller's to set first; a piped stream is read through
    /// [`Self::stdout`] and [`Self::stderr`].
    pub(crate) fn spawn(mut command: Command) -> std::io::Result<Self> {
        // SAFETY: `prctl` is async-signal-safe, and nothing else runs
        // between the fork and the exec.
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        crate::cloud::spawn_for_life(command).map(|child| Self { child: Some(child) })
    }

    /// Its piped stdout, to be read on the runtime.
    pub(crate) fn stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        let stream = self.child.as_mut()?.stdout.take()?;
        tokio::process::ChildStdout::from_std(stream).ok()
    }

    /// Its piped stderr, to be read on the runtime.
    pub(crate) fn stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        let stream = self.child.as_mut()?.stderr.take()?;
        tokio::process::ChildStderr::from_std(stream).ok()
    }

    /// Reaped once its output has ended, off the runtime's threads.
    pub(crate) async fn wait(mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = tokio::task::spawn_blocking(move || child.wait()).await;
        }
    }
}

impl Drop for Lifelong {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            // Reaped on a thread of its own: the kill lands at once, but a
            // wait is a wait, and a drop may be on the runtime's.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

/// Followers an IDE left behind: a podman following one of the IDE's
/// containers — `logs --follow` or `events --stream` over a `taste-`
/// connection — whose parent is gone, so the user's systemd (or init)
/// adopted it. What a build from before [`Lifelong`] left on every quit,
/// each holding its guest's idle power-off off for as long as it ran.
/// Killed; how many. Outside a sandbox only, as the orphan tunnels' reap
/// is (`keys::Keys::reap_orphan_tunnels`): from inside one the host's
/// processes are not visible, and a follower spawned there is ended by
/// `--watch-bus`.
pub(crate) fn reap_orphan_followers() -> usize {
    if taste_core::podman::sandboxed() {
        return 0;
    }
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
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let argv: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|arg| !arg.is_empty())
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect();
        if !is_follower(&argv) || !adopted(pid) {
            continue;
        }
        // SAFETY: a plain signal to a pid just read.
        if unsafe { libc::kill(pid, libc::SIGTERM) } == 0 {
            tracing::info!("ended a container follower an IDE left behind: pid {pid}");
            reaped += 1;
        }
    }
    reaped
}

/// Whether `argv` is a podman following one of the IDE's containers.
fn is_follower(argv: &[String]) -> bool {
    let podman = argv
        .first()
        .is_some_and(|program| program == "podman" || program.ends_with("/podman"));
    let ours = argv
        .windows(2)
        .any(|pair| pair[0] == "-c" && pair[1].starts_with("taste-"));
    let following = (argv.iter().any(|a| a == "logs") && argv.iter().any(|a| a == "--follow"))
        || (argv.iter().any(|a| a == "events") && argv.iter().any(|a| a == "--stream"));
    podman && ours && following
}

/// Whether `pid`'s parent is init or a systemd, which adopts what a dead
/// parent left.
fn adopted(pid: i32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(ppid) = stat
        .rsplit_once(") ")
        .and_then(|(_, rest)| rest.split_whitespace().nth(1))
        .and_then(|p| p.parse::<i32>().ok())
    else {
        return false;
    };
    ppid == 1
        || std::fs::read_to_string(format!("/proc/{ppid}/comm"))
            .is_ok_and(|comm| comm.trim() == "systemd")
}

#[cfg(test)]
mod tests {
    use super::Lifelong;

    /// A follower is told by its arguments: podman, a `taste-`
    /// connection, and a following subcommand — never a user's own podman.
    #[test]
    fn a_follower_is_told_by_its_arguments() {
        let argv = |words: &str| words.split(' ').map(str::to_string).collect::<Vec<_>>();
        assert!(super::is_follower(&argv(
            "podman -c taste-19e56ad997d539c2-fedtyy logs --follow --tail 500 c"
        )));
        assert!(super::is_follower(&argv(
            "/usr/bin/podman -c taste-a-b events --stream --filter container=c --format json"
        )));
        assert!(!super::is_follower(&argv("podman logs --follow c")));
        assert!(!super::is_follower(&argv("podman -c work logs --follow c")));
        assert!(!super::is_follower(&argv("podman -c taste-a-b logs c")));
        assert!(!super::is_follower(&argv("ssh -c taste-a logs --follow")));
    }

    /// Dropped, the child is killed: what an aborted follower's task
    /// leaves behind is nothing.
    #[test]
    fn a_dropped_child_is_killed() {
        let mut command = std::process::Command::new("sleep");
        command.arg("600");
        let lifelong = Lifelong::spawn(command).expect("sleep spawns");
        let pid = lifelong.child.as_ref().unwrap().id();
        drop(lifelong);
        let gone = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            // Reaped, so the pid's /proc entry is gone (or, briefly, a
            // zombie on its way).
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .map_or(true, |stat| stat.contains(") Z "))
        });
        assert!(gone, "the child {pid} outlived its handle");
    }

    /// The child dies with the process that spawned it, however that
    /// process ends: this test's own binary is run again as the parent,
    /// spawns a `sleep` through [`Lifelong`], prints its pid, and exits
    /// without dropping it — as a window that quits or crashes does.
    #[test]
    fn the_child_dies_with_its_parent() {
        let parent = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "lifelong::tests::a_parent_that_leaves_its_child",
                "--ignored",
                "--nocapture",
            ])
            .env(PARENT_ENV, "1")
            .output()
            .expect("the test binary runs again");
        let out = String::from_utf8_lossy(&parent.stdout);
        let pid: u32 = out
            .lines()
            .find_map(|line| line.strip_prefix("child "))
            .and_then(|pid| pid.trim().parse().ok())
            .unwrap_or_else(|| panic!("no child's pid in {out}"));
        let gone = (0..250).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .map_or(true, |stat| stat.contains(") Z "))
        });
        if !gone {
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
        assert!(gone, "the child {pid} outlived the process that spawned it");
    }

    const PARENT_ENV: &str = "TASTE_LIFELONG_TEST_PARENT";

    /// The parent's half of [`the_child_dies_with_its_parent`]; run only
    /// by it.
    #[test]
    #[ignore = "run by the_child_dies_with_its_parent as its parent"]
    fn a_parent_that_leaves_its_child() {
        if std::env::var_os(PARENT_ENV).is_none() {
            return;
        }
        // Its stdio its own, so the test's read of this process's output
        // ends with this process rather than with the sleep.
        let mut command = std::process::Command::new("sleep");
        command
            .arg("600")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let lifelong = Lifelong::spawn(command).expect("sleep spawns");
        println!("child {}", lifelong.child.as_ref().unwrap().id());
        std::mem::forget(lifelong);
        std::process::exit(0);
    }
}
