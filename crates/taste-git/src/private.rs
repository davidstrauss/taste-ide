//! A repository for a folder that has none of its own.
//!
//! Everything the IDE does with a checkout — placing it in a VM, the
//! snapshots, the mirror that keeps the folder and the checkout in step
//! (`crate::mirror`) — travels as git, so a folder without git could not
//! be opened at all (David, 2026-09-23: "I should be able to just open up
//! Taste, edit and save some files, and close it … and maybe even if git
//! isn't set up?"). Such a folder gets a repository of the IDE's own, kept
//! in the IDE's state directory with the folder as its working tree
//! (`core.worktree`): the folder never gains a `.git`, and every git path
//! the IDE has works on it unchanged — [`crate::GitWorkspace::discover`]
//! finds it, and [`cli_prefix`] is how a `git` command line names it.
//!
//! **Cleaned up** (David: "be sure there's cleanup of junk ones"):
//! [`sweep`] removes a private repository whose folder is gone, or has
//! since been given a `.git` of its own, which then speaks for it.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

/// The most files a folder may have for the IDE to start tracking it: a
/// home directory opened by mistake must not be walked into a repository.
pub const MAX_TRACKED_FILES: usize = 50_000;

/// What a private repository leaves out from the start, as `info/exclude`
/// — build output and caches a folder without a `.gitignore` still has.
const DEFAULT_EXCLUDES: &str = "\
# The IDE's defaults for a folder it tracks privately (taste-git::private).
node_modules/
target/
.cache/
__pycache__/
.venv/
dist/
build/
.DS_Store
*.swp
";

/// Where private repositories live.
fn root() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
        })?;
    Some(state.join("taste-ide/folders"))
}

/// The private repository for `folder`, whether or not it exists: named for
/// the folder, with a hash of its canonical path so two folders of one
/// name do not meet.
pub fn private_dir(folder: &Path) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};
    let canonical = folder.canonicalize().ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    canonical.hash(&mut hasher);
    let name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "root".to_string());
    Some(root()?.join(format!("{name}-{:016x}.git", hasher.finish())))
}

/// The private repository that tracks `path` or a folder above it, if one
/// does — never for a folder inside a repository of its own the IDE cannot
/// read ([`unreadable_repository`]), whose history is the user's and not a
/// stand-in's.
pub fn find_private(path: &Path) -> Option<PathBuf> {
    if unreadable_repository(path).is_some() {
        return None;
    }
    path.ancestors()
        .filter_map(private_dir)
        .find(|dir| dir.join("HEAD").exists())
}

/// Why `path`'s repository cannot be read by the IDE's git library, when
/// it is in one that `git` itself reads and libgit2 does not: SHA-256
/// object IDs, refs kept in reftable, or whatever else libgit2 said. `None`
/// when there is no `.git` at or above `path`, or libgit2 opens it.
///
/// This is what tells such a folder apart from one without git, which is
/// all libgit2's failure says on its own. A folder without git is given a
/// private repository ([`ensure_repository`]); this one must never be, or
/// the IDE works on a one-commit history of its own making beside the
/// user's real one — which is what a SHA-256 clone got (2026-12-06).
pub fn unreadable_repository(path: &Path) -> Option<String> {
    let dot_git = path
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|git| git.exists())?;
    let refused = match git2::Repository::discover(path) {
        Ok(_) => return None,
        Err(e) => e,
    };
    let config = repository_config(&dot_git);
    let setting = |key: &str| {
        config
            .as_ref()
            .and_then(|config| config.get_string(key).ok())
            .map(|value| value.to_ascii_lowercase())
    };
    Some(
        if setting("extensions.objectformat").as_deref() == Some("sha256") {
            "uses SHA-256 object IDs".to_string()
        } else if setting("extensions.refstorage").as_deref() == Some("reftable") {
            "keeps its refs in reftable".to_string()
        } else {
            format!(
                "will not open in the IDE's git library ({})",
                refused.message()
            )
        },
    )
}

/// The config of the repository a `.git` names: its own directory's, or,
/// for a `.git` file (a linked worktree, a submodule), the directory it
/// points at and the common directory that one shares.
fn repository_config(dot_git: &Path) -> Option<git2::Config> {
    let dir = if dot_git.is_dir() {
        dot_git.to_path_buf()
    } else {
        let text = std::fs::read_to_string(dot_git).ok()?;
        let named = text
            .lines()
            .find_map(|line| line.strip_prefix("gitdir:"))?
            .trim();
        let named = Path::new(named);
        let base = dot_git.parent().unwrap_or(Path::new("."));
        if named.is_absolute() {
            named.to_path_buf()
        } else {
            base.join(named)
        }
    };
    let common = std::fs::read_to_string(dir.join("commondir"))
        .ok()
        .map(|common| dir.join(common.trim()))
        .unwrap_or(dir);
    git2::Config::open(&common.join("config")).ok()
}

/// Whether `folder` is in a repository of its own — at it or above it, a
/// working tree's or a bare one's — as `git` finds one: in whatever object
/// format, since git reads them all.
fn has_own_repository(folder: &Path) -> bool {
    crate::cli::Git::exactly(folder, None)
        .output(&["rev-parse", "--git-dir"], None)
        .is_ok_and(|out| out.status.success())
}

/// How a `git` command line names the repository for `folder`: `-C
/// <folder>` for a folder with its own, `--git-dir <private> --work-tree
/// <folder>` for one tracked privately.
pub fn cli_prefix(folder: &Path) -> Vec<String> {
    match (has_own_repository(folder), find_private(folder)) {
        (false, Some(dir)) => vec![
            "--git-dir".to_string(),
            dir.display().to_string(),
            "--work-tree".to_string(),
            folder.display().to_string(),
        ],
        _ => vec!["-C".to_string(), folder.display().to_string()],
    }
}

/// Make sure `folder` has a repository the IDE can work with: its own, or
/// a private one made now, its first commit the folder as it is. `Ok(true)`
/// when one was made. Refused for a folder with more than
/// [`MAX_TRACKED_FILES`] files outside the default excludes.
pub fn ensure_repository(folder: &Path) -> Result<bool> {
    if let Some(why) = unreadable_repository(folder) {
        bail!(
            "{} is in a git repository that {why}, which the IDE cannot read yet; it is not \
             given a repository of the IDE's own",
            folder.display()
        );
    }
    if has_own_repository(folder) || find_private(folder).is_some() {
        return Ok(false);
    }
    let dir = private_dir(folder).context("no state directory to keep a repository in")?;
    let folder = folder
        .canonicalize()
        .with_context(|| format!("resolving {}", folder.display()))?;
    let parent = dir.parent().unwrap_or(&dir).to_path_buf();
    std::fs::create_dir_all(&parent)?;
    let made = (|| -> Result<()> {
        // Made bare and then given the folder as its working tree by
        // config, so that the folder never gains a `.git` — the one thing
        // this exists to avoid, and what `--separate-git-dir` would leave.
        crate::cli::Git::exactly(&parent, None)
            .run(&["init", "-q", "--bare", &dir.display().to_string()])
            .with_context(|| format!("making a repository for {}", folder.display()))?;
        let git = crate::cli::Git::exactly(&folder, Some(&dir))
            .author(crate::NOBODY_NAME, crate::NOBODY_EMAIL);
        git.run(&["config", "core.bare", "false"])?;
        git.run(&["config", "core.worktree", &folder.display().to_string()])?;
        let top = git.text(&["rev-parse", "--show-toplevel"]).ok();
        if top.as_deref().map(Path::new) != Some(folder.as_path()) {
            bail!(
                "the repository for {} has no working tree",
                folder.display()
            );
        }
        std::fs::create_dir_all(dir.join("info"))?;
        std::fs::write(dir.join("info/exclude"), DEFAULT_EXCLUDES)?;
        let untracked = git.run(&["ls-files", "--others", "--exclude-standard", "-z"])?;
        let files = untracked
            .split(|&b| b == 0)
            .filter(|f| !f.is_empty())
            .count();
        if files > MAX_TRACKED_FILES {
            bail!(
                "{} has {} files outside the usual build output; the IDE tracks at most {} in \
                 a folder without git of its own. Run git init there with a .gitignore to \
                 open it",
                folder.display(),
                files,
                MAX_TRACKED_FILES
            );
        }
        git.run(&["add", "-A"])?;
        // Unsigned and allowed empty: the IDE's own record of the folder,
        // which an empty folder has too.
        git.run(&[
            "commit",
            "-q",
            "--allow-empty",
            "--no-gpg-sign",
            "-m",
            "The folder as it was when Taste first opened it",
        ])?;
        Ok(())
    })();
    if let Err(e) = made {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    Ok(true)
}

/// Remove the private repositories nothing needs: their folder is gone
/// from a parent that is still there, or has a `.git` of its own now. What
/// was removed, for the log.
pub fn sweep() -> Vec<PathBuf> {
    let Some(root) = root() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if dir.extension().is_none_or(|e| e != "git") {
            continue;
        }
        // Read from its config file alone, not through the repository,
        // whose working tree may be gone — the very case being looked for.
        let config = dir.join("config").display().to_string();
        let folder = crate::cli::Git::exactly(&root, None)
            .text(&[
                "config",
                "--file",
                &config,
                "--type=path",
                "--get",
                "core.worktree",
            ])
            .ok()
            .map(PathBuf::from);
        // Only a verdict the disk can give for certain removes a history:
        // a folder on a drive that is not mounted right now has lost its
        // parent too, and a repository whose config will not read this
        // moment (a lock, a partly written file) is not thereby nobody's.
        // Both are left for a sweep that can tell.
        let junk = match &folder {
            None => false,
            Some(folder) => {
                folder.join(".git").exists()
                    || (!folder.exists() && folder.parent().is_some_and(Path::exists))
            }
        };
        if junk && std::fs::remove_dir_all(&dir).is_ok() {
            removed.push(dir);
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_mutex::stdsync::Mutex;

    /// XDG_STATE_HOME is process-wide: the tests that set it take turns.
    static STATE: Mutex<()> = Mutex::new(());

    #[test]
    fn a_folder_without_git_is_tracked_privately_and_swept_when_gone() {
        let _turn = STATE.lock().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_STATE_HOME", state.path());
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("notes.txt"), "hello\n").unwrap();
        std::fs::create_dir_all(folder.path().join("node_modules/x")).unwrap();
        std::fs::write(folder.path().join("node_modules/x/i.js"), "//\n").unwrap();

        assert!(ensure_repository(folder.path()).unwrap());
        assert!(
            !folder.path().join(".git").exists(),
            "the folder gains no .git"
        );
        assert!(!ensure_repository(folder.path()).unwrap(), "made once");
        let ws = crate::GitWorkspace::discover(folder.path()).expect("discovered privately");
        assert_eq!(
            ws.workdir().canonicalize().unwrap(),
            folder.path().canonicalize().unwrap()
        );
        assert!(
            ws.status().unwrap().is_empty(),
            "the first commit is the folder as it was"
        );
        assert_eq!(ws.git_dir(), private_dir(folder.path()).unwrap());
        assert_eq!(
            Path::new(&ws.git().text(&["rev-parse", "--show-toplevel"]).unwrap()),
            folder.path().canonicalize().unwrap(),
            "the runner is aimed at the folder through the private repository"
        );
        let tree = ws
            .git()
            .text(&["ls-tree", "-r", "--name-only", "HEAD"])
            .unwrap();
        assert!(tree.lines().any(|path| path == "notes.txt"), "{tree}");
        assert!(
            !tree.lines().any(|path| path.starts_with("node_modules")),
            "default excludes: {tree}"
        );
        assert_eq!(
            ws.git().text(&["log", "-1", "--format=%an <%ae>"]).unwrap(),
            "nobody <nobody@localhost>",
            "the IDE's own record is nobody's"
        );
        let prefix = cli_prefix(folder.path());
        assert_eq!(prefix[0], "--git-dir");

        let dir = private_dir(folder.path()).unwrap();
        drop(folder);
        assert_eq!(sweep(), vec![dir.clone()]);
        assert!(!dir.exists());
        std::env::remove_var("XDG_STATE_HOME");
    }

    /// A folder with nothing in it yet is tracked all the same: its first
    /// commit is the empty tree.
    #[test]
    fn an_empty_folder_is_tracked_privately() {
        let _turn = STATE.lock().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_STATE_HOME", state.path());
        let folder = tempfile::tempdir().unwrap();
        assert!(ensure_repository(folder.path()).unwrap());
        let ws = crate::GitWorkspace::discover(folder.path()).expect("discovered privately");
        assert_eq!(ws.branch_name().as_deref(), Some("main"));
        assert!(ws.status().unwrap().is_empty());
        std::env::remove_var("XDG_STATE_HOME");
    }

    #[test]
    fn a_folder_that_gets_its_own_git_frees_the_private_one() {
        let _turn = STATE.lock().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_STATE_HOME", state.path());
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("a"), "a\n").unwrap();
        ensure_repository(folder.path()).unwrap();
        let dir = private_dir(folder.path()).unwrap();
        crate::cli::Git::exactly(folder.path(), None)
            .run(&["init", "-q"])
            .unwrap();
        assert_eq!(sweep(), vec![dir]);
        assert_eq!(cli_prefix(folder.path())[0], "-C");
        std::env::remove_var("XDG_STATE_HOME");
    }

    /// A clone in SHA-256 is the user's repository, not a folder without
    /// git: it is never given a private one, a stand-in made before is not
    /// found, and a `git` command line names the folder itself. Made by
    /// `git` itself, since the format is the point.
    #[test]
    fn a_repository_libgit2_cannot_read_is_never_given_a_private_one() {
        let _turn = STATE.lock().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_STATE_HOME", state.path());
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("README.md"), "zanjero\n").unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(folder.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q", "--object-format=sha256"]);
        git(&["add", "README.md"]);
        git(&["commit", "-q", "-m", "Initial commit"]);

        let nested = folder.path().join("docs");
        std::fs::create_dir_all(&nested).unwrap();
        for path in [folder.path(), nested.as_path()] {
            assert_eq!(
                unreadable_repository(path).as_deref(),
                Some("uses SHA-256 object IDs"),
                "{}",
                path.display()
            );
        }
        let refused = ensure_repository(folder.path()).unwrap_err();
        assert!(format!("{refused:#}").contains("SHA-256"), "{refused:#}");
        assert!(!private_dir(folder.path()).unwrap().exists());
        // Found as the user's own repository, through `git`, never as a
        // stand-in of the IDE's.
        let ws = crate::GitWorkspace::discover(folder.path()).expect("found by git");
        assert_eq!(
            ws.git_dir(),
            folder.path().canonicalize().unwrap().join(".git")
        );
        assert_eq!(cli_prefix(folder.path())[0], "-C");

        // A stand-in left from before this check is not taken for the
        // folder's repository, and the sweep collects it.
        let stand_in = private_dir(folder.path()).unwrap();
        let bare = crate::cli::Git::exactly(state.path(), None);
        bare.run(&["init", "-q", "--bare", &stand_in.display().to_string()])
            .unwrap();
        crate::cli::Git::exactly(&stand_in, Some(&stand_in))
            .run(&[
                "config",
                "core.worktree",
                &folder.path().display().to_string(),
            ])
            .unwrap();
        assert!(find_private(folder.path()).is_none());
        assert_eq!(sweep(), vec![stand_in]);

        // And the folders this is not about: none at all, and SHA-1.
        let plain = tempfile::tempdir().unwrap();
        assert_eq!(unreadable_repository(plain.path()), None);
        crate::cli::Git::exactly(plain.path(), None)
            .run(&["init", "-q"])
            .unwrap();
        assert_eq!(unreadable_repository(plain.path()), None);
        std::env::remove_var("XDG_STATE_HOME");
    }
}
