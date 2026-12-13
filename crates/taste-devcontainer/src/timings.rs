//! How long a workspace's slow steps took the last time, kept so the next
//! start can say how long is left: the VM's boot, and each image's build
//! by its tag, which is content-addressed on the config's bytes, so the
//! same tag is the same build (David, 2026-12-13: "I want progress and a
//! countdown, not just elapsed time. Apply this to other steps as much as
//! reasonable"). A step with no last time says no time left; one that
//! runs past its last time says so rather than counting below nothing
//! (`taste_core::eta::against_last`).
//!
//! One small file per workspace beside its environments' records
//! (`environments_base()/<key>/timings.json`), written whole through a
//! temporary and a rename, and read on the thread that is about to start
//! the step, never on the GTK one. Losing it costs an estimate and nothing
//! else, so every failure to read or write it is quiet.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The builds kept, newest last: a project's config is edited often, and
/// every edit is a tag of its own.
const BUILDS_KEPT: usize = 16;

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
struct Timings {
    /// The workspace VM's last boot, in seconds.
    #[serde(default)]
    boot_secs: Option<f64>,
    /// Each image's last build, in seconds, by tag, with the order they
    /// were recorded in for the trim.
    #[serde(default)]
    builds: BTreeMap<String, (u64, f64)>,
}

fn file(workspace_root: &Path) -> PathBuf {
    taste_core::environment::environments_base()
        .join(taste_core::environment::workspace_key(workspace_root))
        .join("timings.json")
}

fn read(path: &Path) -> Timings {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write(path: &Path, timings: &Timings) {
    let Some(dir) = path.parent() else { return };
    let tmp = path.with_extension("json.tmp");
    let written = std::fs::create_dir_all(dir)
        .and_then(|()| {
            std::fs::write(
                &tmp,
                serde_json::to_vec(timings).map_err(std::io::Error::other)?,
            )
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = written {
        tracing::debug!("keeping how long the workspace's steps took: {e}");
    }
}

/// How long the workspace's VM took to boot the last time it was booted.
pub fn last_boot(workspace_root: &Path) -> Option<Duration> {
    boot_in(&file(workspace_root))
}

/// The workspace's VM booted in `took`.
pub fn record_boot(workspace_root: &Path, took: Duration) {
    record_boot_in(&file(workspace_root), took);
}

/// How long the image `tag` took to build the last time it was built.
pub fn last_build(workspace_root: &Path, tag: &str) -> Option<Duration> {
    build_in(&file(workspace_root), tag)
}

/// The image `tag` was built in `took`.
pub fn record_build(workspace_root: &Path, tag: &str, took: Duration) {
    record_build_in(&file(workspace_root), tag, took);
}

fn boot_in(path: &Path) -> Option<Duration> {
    read(path)
        .boot_secs
        .filter(|secs| *secs > 0.0)
        .map(Duration::from_secs_f64)
}

fn record_boot_in(path: &Path, took: Duration) {
    let mut timings = read(path);
    timings.boot_secs = Some(took.as_secs_f64());
    write(path, &timings);
}

fn build_in(path: &Path, tag: &str) -> Option<Duration> {
    read(path)
        .builds
        .get(tag)
        .map(|(_, secs)| *secs)
        .filter(|secs| *secs > 0.0)
        .map(Duration::from_secs_f64)
}

fn record_build_in(path: &Path, tag: &str, took: Duration) {
    let mut timings = read(path);
    let next = timings
        .builds
        .values()
        .map(|(order, _)| *order + 1)
        .max()
        .unwrap_or(0);
    timings
        .builds
        .insert(tag.to_string(), (next, took.as_secs_f64()));
    while timings.builds.len() > BUILDS_KEPT {
        let Some(oldest) = timings
            .builds
            .iter()
            .min_by_key(|(_, (order, _))| *order)
            .map(|(tag, _)| tag.clone())
        else {
            break;
        };
        timings.builds.remove(&oldest);
    }
    write(path, &timings);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What was recorded comes back, by tag, and the oldest builds go
    /// once there are more than are kept.
    #[test]
    fn the_last_times_come_back() {
        let state = tempfile::tempdir().unwrap();
        let path = state.path().join("key/timings.json");
        assert_eq!(boot_in(&path), None);
        record_boot_in(&path, Duration::from_secs(41));
        assert_eq!(boot_in(&path), Some(Duration::from_secs(41)));
        record_build_in(&path, "taste-img-a", Duration::from_secs(183));
        assert_eq!(
            build_in(&path, "taste-img-a"),
            Some(Duration::from_secs(183))
        );
        assert_eq!(build_in(&path, "taste-img-b"), None);
        for i in 0..BUILDS_KEPT {
            record_build_in(&path, &format!("taste-img-{i}"), Duration::from_secs(1));
        }
        assert_eq!(build_in(&path, "taste-img-a"), None, "the oldest went");
        assert_eq!(boot_in(&path), Some(Duration::from_secs(41)));
    }
}
