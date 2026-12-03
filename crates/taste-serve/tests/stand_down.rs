//! A keeper stands down when a returning IDE asks through its request
//! file, with no signal sent (docs/spikes/agent-continuity.md, phase 5's
//! hardening): under the Flatpak a SIGTERM to the unit reaches `flatpak
//! run`, and nothing says bwrap passes it on.
//!
//! The keeper is this test binary under a role, a process of its own as a
//! unit's is, serving nothing (no agents to attach to), in scratch state
//! under `CARGO_TARGET_TMPDIR`. No podman and no systemd: the request file
//! and the folder's lock are all the stand-down uses.

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use taste_serve::keep::Timing;
use taste_serve::keeper::{self, Exit};

const ROLE: &str = "TASTE_STAND_DOWN_ROLE";
const TEST: &str = "a_keeper_stands_down_when_asked_with_no_signal";

fn keeper_process(root: &Path, state: &Path, report: &Path) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args([TEST, "--exact", "--nocapture", "--test-threads=1"])
        .env(ROLE, "keeper")
        .env("TASTE_STAND_DOWN_ROOT", root)
        .env("TASTE_STAND_DOWN_REPORT", report)
        .env("XDG_STATE_HOME", state)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

/// Wait for the keeper's hello to say `phase`.
fn hello_says(root: &Path, phase: &str) {
    let began = Instant::now();
    while keeper::hello(root).is_none_or(|h| h.phase != phase) {
        assert!(
            began.elapsed() < Duration::from_secs(30),
            "the keeper said {phase}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Wait for `child` to exit, at most `bound`: how long it took.
fn exits_within(child: &mut Child, bound: Duration) -> Duration {
    let began = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            return began.elapsed();
        }
        if began.elapsed() >= bound {
            let _ = child.kill();
            panic!("the keeper did not exit within {bound:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_keeper_stands_down_when_asked_with_no_signal() {
    if std::env::var(ROLE).is_ok() {
        return role();
    }
    let scratch = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("stand-down-{}", std::process::id()));
    let root = scratch.join("project");
    let state = scratch.join("state");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let root = root.canonicalize().unwrap();
    // This process reads the hello and takes the lock as an IDE does, in
    // the same scratch state; it is the only test in this binary.
    std::env::set_var("XDG_STATE_HOME", &state);
    let report = |name: &str| scratch.join(format!("{name}.report"));
    let exit_of = |name: &str| std::fs::read_to_string(report(name)).unwrap();

    // Serving: asked, it lets the folder go and, with nothing to drain,
    // exits by itself.
    let mut serving = keeper_process(&root, &state, &report("serving"));
    hello_says(&root, keeper::SERVING);
    let asked = Instant::now();
    keeper::ask_to_stand_down(&root).unwrap();
    assert!(
        keeper::wait_free(&root, Duration::from_secs(5)),
        "the lock was let go"
    );
    let freed = asked.elapsed();
    let taste_core::instance::Supervision::Granted(lock) = taste_core::instance::claim(&root)
    else {
        panic!("the folder is this process's once the keeper let it go");
    };
    let gone = exits_within(&mut serving, Duration::from_secs(10));
    assert_eq!(
        exit_of("serving"),
        format!("{:?}", Exit::Served(taste_serve::keep::Ending::Drained))
    );
    println!(
        "serving: the lock free {freed:.1?} after the ask, the keeper gone {gone:.1?} after that"
    );

    // Waiting on the lock, which this process holds: asked, it never
    // serves.
    let mut waiting = keeper_process(&root, &state, &report("waiting"));
    hello_says(&root, keeper::WAITING);
    keeper::ask_to_stand_down(&root).unwrap();
    let gone = exits_within(&mut waiting, Duration::from_secs(10));
    assert_eq!(exit_of("waiting"), format!("{:?}", Exit::StoodDown));
    println!("waiting: gone {gone:.1?} after the ask");

    // Started after the last ask — a returning IDE's own standby — it is
    // not asked by it, and serves once the lock is free, until asked.
    drop(lock);
    let mut later = keeper_process(&root, &state, &report("later"));
    hello_says(&root, keeper::SERVING);
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        later.try_wait().unwrap().is_none(),
        "an older ask is not this keeper's"
    );
    assert!(
        taste_core::instance::held_elsewhere(&root),
        "it holds the folder"
    );
    keeper::ask_to_stand_down(&root).unwrap();
    assert!(keeper::wait_free(&root, Duration::from_secs(5)));
    exits_within(&mut later, Duration::from_secs(10));
    assert_eq!(
        exit_of("later"),
        format!("{:?}", Exit::Served(taste_serve::keep::Ending::Drained))
    );

    let _ = std::fs::remove_dir_all(&scratch);
}

/// The keeper's role: serve nothing until asked, its idle time too long
/// to end it first.
fn role() {
    let root = PathBuf::from(std::env::var("TASTE_STAND_DOWN_ROOT").unwrap());
    let report = PathBuf::from(std::env::var("TASTE_STAND_DOWN_REPORT").unwrap());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let timing = Timing {
        hold: Duration::from_secs(10),
        idle: Duration::from_secs(120),
        drain: Duration::from_secs(10),
    };
    let exit = runtime.block_on(keeper::run_with_targets(root.clone(), timing, async move {
        let workspace = taste_core::Workspace::open(root.clone());
        let registry = taste_devcontainer::EnvironmentRegistry::new_for_tests(
            root.clone(),
            workspace.events.clone(),
            workspace.exec.clone(),
            root.parent().unwrap_or(&root).join("registry"),
        );
        let packager = taste_flatpak::Packager::new(root.clone(), workspace.events.clone());
        (
            taste_mcp::McpServer::new(registry, packager, workspace),
            Vec::new(),
        )
    }));
    std::fs::write(report, format!("{exit:?}")).unwrap();
}
