//! A keeper tells the guests it serves that it is not the IDE
//! (`taste_serve::keeper`, "It tells the guests it is not the IDE"): once
//! it holds the folder's lock and has attached it writes its marker, before
//! anything can let the lock go, and it removes its own marker as it exits,
//! whether it drained for a returning IDE or went idle.
//!
//! In this process, serving nothing, in scratch state under
//! `CARGO_TARGET_TMPDIR`; the marks are recorded rather than sent to a VM
//! (the lines a VM is sent are `provision::keeper_mark_command`'s, tested
//! beside it). The only test in this binary, since it sets
//! `XDG_STATE_HOME`, which is process-wide.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use taste_serve::keep::{Ending, Timing};
use taste_serve::keeper::{self, Exit, GuestMarks, MarkFuture};
use tracing_mutex::stdsync::Mutex;

/// Marks written down, with whether the folder's lock was still held when
/// the marker was written. `ask` asks the keeper to stand down from inside
/// the write and waits past its quarter-second poll first, as a returning
/// IDE asking mid-write would.
struct Recorded {
    root: PathBuf,
    ask: bool,
    said: Arc<Mutex<Vec<String>>>,
}

impl GuestMarks for Recorded {
    fn mark<'a>(&'a self, token: &'a str) -> MarkFuture<'a> {
        Box::pin(async move {
            if self.ask {
                keeper::ask_to_stand_down(&self.root).unwrap();
                tokio::time::sleep(Duration::from_millis(800)).await;
            }
            let held = taste_core::instance::held_elsewhere(&self.root);
            self.said
                .lock()
                .unwrap()
                .push(format!("mark {token} held={held}"));
        })
    }

    fn unmark<'a>(&'a self, token: &'a str) -> MarkFuture<'a> {
        Box::pin(async move {
            self.said.lock().unwrap().push(format!("unmark {token}"));
        })
    }
}

fn server(root: &Path) -> Arc<taste_mcp::McpServer> {
    let workspace = taste_core::Workspace::open(root.to_path_buf());
    let registry = taste_devcontainer::EnvironmentRegistry::new_for_tests(
        root.to_path_buf(),
        workspace.events.clone(),
        workspace.exec.clone(),
        root.parent().unwrap_or(root).join("registry"),
    );
    let packager = taste_flatpak::Packager::new(root.to_path_buf(), workspace.events.clone());
    taste_mcp::McpServer::new(registry, packager, workspace)
}

async fn keeper_run(root: &Path, timing: Timing, ask: bool) -> (Exit, Vec<String>) {
    let said = Arc::new(Mutex::new(Vec::new()));
    let marks = Arc::new(Recorded {
        root: root.to_path_buf(),
        ask,
        said: said.clone(),
    });
    let prepared = root.to_path_buf();
    let exit = keeper::run_marked(root.to_path_buf(), timing, marks, async move {
        (server(&prepared), Vec::new())
    })
    .await;
    let said = said.lock().unwrap().clone();
    (exit, said)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_keeper_marks_the_guests_with_the_lock_held_and_unmarks_them_as_it_goes() {
    let scratch = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("guest-marks-{}", std::process::id()));
    let root = scratch.join("project");
    let state = scratch.join("state");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let root = root.canonicalize().unwrap();
    std::env::set_var("XDG_STATE_HOME", &state);
    let pid = std::process::id();

    // Asked to stand down while it writes: the lock is still its own when
    // the write is done, so a returning IDE, which removes the marker
    // only once it holds the lock, removes it after. Then it drains, with
    // nothing to drain, and removes its own.
    let timing = Timing {
        hold: Duration::from_secs(10),
        idle: Duration::from_secs(120),
        drain: Duration::from_secs(10),
    };
    let (exit, said) = keeper_run(&root, timing, true).await;
    assert_eq!(exit, Exit::Served(Ending::Drained));
    assert_eq!(said.len(), 2, "{said:?}");
    let token = said[0]
        .strip_prefix("mark ")
        .and_then(|rest| rest.strip_suffix(" held=true"))
        .unwrap_or_else(|| panic!("written with the lock held: {said:?}"));
    assert!(token.starts_with(&format!("{pid}-")), "{token}");
    assert_eq!(said[1], format!("unmark {token}"), "its own token");
    assert!(
        !taste_core::instance::held_elsewhere(&root),
        "the lock let go"
    );

    // Started after that ask, so not asked by it: with nothing attached it
    // goes idle, and removes its own marker as it goes.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let timing = Timing {
        hold: Duration::from_secs(10),
        idle: Duration::from_millis(500),
        drain: Duration::from_secs(10),
    };
    let (exit, said) = keeper_run(&root, timing, false).await;
    assert_eq!(exit, Exit::Served(Ending::Idle));
    assert_eq!(said.len(), 2, "{said:?}");
    let second = said[0]
        .strip_prefix("mark ")
        .and_then(|rest| rest.strip_suffix(" held=true"))
        .unwrap_or_else(|| panic!("{said:?}"));
    assert_ne!(second, token, "each keeper its own token");
    assert_eq!(said[1], format!("unmark {second}"));

    let _ = std::fs::remove_dir_all(&scratch);
}
