//! The placeholders a workspace's proxy has issued, kept in its state so
//! they outlive the process that minted them
//! (docs/spikes/agent-continuity.md, phase 4).
//!
//! An agent runs under its container's agent host and outlives the IDE
//! that started it, with the placeholder it was started with in its
//! environment. Held only in memory, that placeholder meant nothing to the
//! next IDE's proxy, which then had to replace the agent rather than attach
//! to it; kept here, the next proxy honours it, and so will the headless
//! keeper's.
//!
//! **What the file is.** `placeholders.json` in the workspace's state
//! directory beside `anthropic.json`, mode 0600, on the host side only: no
//! container mounts it and no agent can name it. It holds placeholders and
//! nothing else — the token, the environment it was minted for, and its
//! route — and never the credential, which stays in `anthropic.json` and
//! in the proxy's memory. A placeholder grants exactly what it granted in
//! memory: spending through this project's proxy as its environment, on
//! its route, reachable only at the proxy's loopback port or through its
//! environment's channel.
//!
//! **What is kept**: the newest [`KEPT_PER_ENVIRONMENT`] per environment,
//! by the order they were minted in. An agent spends with the placeholder
//! of its last start; older ones belong to agents that a later start
//! replaced. A start that attaches to an agent already running mints none
//! that stays: it withdraws the one it minted
//! (`Handle::withdraw_placeholder`). A placeholder revoked is dropped from
//! the file with it. The window's proxy and the keeper's share the file,
//! so each write takes in what the other wrote first.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::proxy::Route;

/// How many of an environment's placeholders the file keeps.
/// Generous, since what a placeholder costs to keep is a line of a file,
/// and what one dropped too soon costs is a running agent refused.
pub const KEPT_PER_ENVIRONMENT: usize = 64;

const VERSION: u32 = 1;

/// The file's name in the workspace's state directory.
pub fn path_for(workspace_root: &Path) -> PathBuf {
    crate::credentials::credential_path(workspace_root).with_file_name("placeholders.json")
}

/// One placeholder as the file keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
    pub token: String,
    pub env: String,
    #[serde(default)]
    pub route: Route,
    /// Its place in the order of minting, across processes.
    pub n: u64,
}

#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    placeholders: Vec<Kept>,
}

/// What the file holds; nothing for a file that is missing, unreadable, or
/// of another version, which only costs the next start an attach.
pub fn load(path: &Path) -> Vec<Kept> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    match serde_json::from_slice::<File>(&bytes) {
        Ok(file) if file.version == VERSION => file.placeholders,
        Ok(_) => Vec::new(),
        Err(e) => {
            tracing::warn!("{} is not a placeholder list: {e}", path.display());
            Vec::new()
        }
    }
}

/// The newest [`KEPT_PER_ENVIRONMENT`] of each environment's, oldest first.
pub fn pruned(mut all: Vec<Kept>) -> Vec<Kept> {
    all.sort_by_key(|kept| std::cmp::Reverse(kept.n));
    let mut count: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    all.retain(|kept| {
        let seen = count.entry(kept.env.clone()).or_default();
        *seen += 1;
        *seen <= KEPT_PER_ENVIRONMENT
    });
    all.reverse();
    all
}

/// Write `kept` to `path`, mode 0600 from its first byte, replacing what
/// was there in one rename.
pub fn store(path: &Path, kept: Vec<Kept>) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let text = serde_json::to_vec_pretty(&File {
        version: VERSION,
        placeholders: kept,
    })?;
    let part = path.with_extension("json.part");
    {
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&part)
            .with_context(|| format!("writing {}", part.display()))?;
        out.write_all(&text)?;
        out.sync_all()?;
    }
    std::fs::rename(&part, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(env: &str, n: u64) -> Kept {
        Kept {
            token: format!("t-{env}-{n}"),
            env: env.into(),
            route: Route::Anthropic,
            n,
        }
    }

    /// The newest of each environment's are kept, in the order minted, and
    /// the file is its owner's alone and read back as written.
    #[test]
    fn the_newest_are_kept_privately() {
        let minted = KEPT_PER_ENVIRONMENT as u64 + 4;
        let mut all: Vec<Kept> = (0..minted).map(|n| kept("a", n)).collect();
        all.push(kept("b", 3));
        let kept_now = pruned(all);
        assert_eq!(kept_now.len(), KEPT_PER_ENVIRONMENT + 1);
        assert_eq!(kept_now[0].n, 3);
        assert_eq!(kept_now.last().unwrap().n, minted - 1);
        assert!(kept_now.iter().any(|k| k.env == "b"));
        assert!(!kept_now.iter().any(|k| k.env == "a" && k.n < 4));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/placeholders.json");
        store(&path, kept_now.clone()).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(load(&path), kept_now);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("sk-"), "placeholders only");
        std::fs::write(&path, "not json").unwrap();
        assert!(load(&path).is_empty());
        assert!(load(&dir.path().join("none.json")).is_empty());
    }
}
