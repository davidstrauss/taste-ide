//! Git as a property of the file tree, not a separate interface.
//!
//! The file tree asks this crate for per-path status, toggles staging on row
//! click, and drives commit/push from its header bar. That is the entire git
//! UI surface by design (see docs/ARCHITECTURE.md).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use git2::Repository;

pub mod beneath;
pub mod cli;
pub mod clone;
mod converted;
pub mod ids;
pub mod mediate;
pub mod merge;
mod oid;
pub mod sync_ignored;
/// Object ids of either format, for callers that name commits without
/// depending on a git library.
pub use oid::Oid;
pub mod merged;
pub mod mirror;
pub mod plan;
pub mod presence;
pub mod private;
pub mod refs;
mod relation;
pub use relation::{
    is_tracking_key, record_remote_tip, without_secret, Canonical, Carried, Loss, PullPlan,
    PushTarget, SubmodulePush,
};
pub mod review;
pub mod snapshot;
pub mod submodule_setup;
pub mod transport;

pub use clone::strip_worktree;
pub use clone::{clone_local, unpublished_work, unshare_inodes, UnpublishedBranch};
pub use ids::{format_utc, parse_utc, random_slug};
pub use mediate::{PublishMode, PublishOutcome, PublishStatus, RefUpdate, HUB_UPDATE_REFSPECS};
pub use merge::{MergeOutcome, MergePolicy, MergeStatus};
pub use refs::{BranchInfo, BranchRelation, RefFile, RefTree, RefTreeEntry};
pub use review::{
    env_branch, env_branch_ref, env_of_branch, ChangeKind, ChangedFile, EnvBranch, Mergedness,
    PublishReadiness, RebasedPublish, ReviewBlobs, ENV_BRANCH_PREFIX,
};
pub use snapshot::{snapshot_ref, RestoreMode, Restored, Snapshot, SNAPSHOT_REF_PREFIX};

/// A git author: `user.name` and `user.email`, both halves or nothing —
/// half an identity still cannot commit, and supplying it would only mask
/// which half is missing.
///
/// Always the PROJECT's: the one its repository sets for itself, or the one
/// the IDE remembered for it ([`project_identity`]). Never the machine's —
/// the host's `~/.gitconfig` is user machine state, and nothing of it goes
/// into a project's commits, its containers, or anything pushed (David,
/// 2026-10-24: "YOU HAVE BEEN EXPLICITLY TOLD TO NOT ACCESS USER MACHINE
/// STATE TO PULL INTO PROJECT USE"). A project that names nobody commits as
/// nobody, and git says so with "Author identity unknown".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitIdentity {
    pub name: String,
    pub email: String,
}

/// The name git is given when the project names no author and something
/// must still be signed: a rebase's committer, the IDE's own bookkeeping.
/// Generic on purpose — the Unix name for no one in particular — so
/// neither the host's identity nor the IDE's name is left on anything a
/// push can carry (David, 2026-10-24: "I don't want Taste's fingerprints
/// on the data it works with").
pub const NOBODY_NAME: &str = "nobody";
/// [`NOBODY_NAME`]'s email.
pub const NOBODY_EMAIL: &str = "nobody@localhost";

/// [`NOBODY_NAME`] as a signature.
///
/// Batch 6: a libgit2 type, kept for the bodies still on libgit2 that sign
/// with it — `mirror.rs` and `refs.rs`. The git command is given
/// [`NOBODY_NAME`] and [`NOBODY_EMAIL`] instead ([`cli::Git::author`]).
pub fn nobody_signature() -> Result<git2::Signature<'static>> {
    Ok(git2::Signature::now(NOBODY_NAME, NOBODY_EMAIL)?)
}

/// The identity `repo` sets in its own config — the local level only, so
/// no global, XDG, or system file can answer for it.
///
/// Batch 6: takes libgit2's handle, for `relation.rs`, which still has one;
/// everything in this file asks [`GitWorkspace::own_identity`] instead.
fn local_identity(repo: &git2::Repository) -> Option<GitIdentity> {
    let config = repo
        .config()
        .ok()?
        .open_level(git2::ConfigLevel::Local)
        .ok()?
        .snapshot()
        .ok()?;
    let name = config.get_string("user.name").ok()?;
    let email = config.get_string("user.email").ok()?;
    (!name.trim().is_empty() && !email.trim().is_empty()).then_some(GitIdentity { name, email })
}

/// The git that reads and writes a config file by its path, run from the
/// root so that no repository around it is found or asked about.
fn config_file_git() -> cli::Git {
    cli::Git::exactly(Path::new("/"), None)
}

/// `user.name` and `user.email` as `scope` has them — `--local`, or
/// `--file <path>` — each half `None` where it is not set, and the last
/// value winning where a file sets one twice, as git's own `--get` has it.
/// Includes are followed, as libgit2 followed them.
fn user_halves(git: &cli::Git, scope: &[&str]) -> (Option<String>, Option<String>) {
    let mut args: Vec<&str> = vec!["config"];
    args.extend_from_slice(scope);
    args.extend(["--includes", "-z", "--get-regexp", r"^user\.(name|email)$"]);
    // Exit 1 is "no such key", an answer like any other.
    let Ok(out) = git.output(&args, None) else {
        return (None, None);
    };
    let (mut name, mut email) = (None, None);
    for entry in out.stdout.split(|&b| b == 0) {
        let entry = String::from_utf8_lossy(entry);
        let (key, value) = entry.split_once('\n').unwrap_or((&entry, ""));
        match key {
            "user.name" => name = Some(value.to_string()),
            "user.email" => email = Some(value.to_string()),
            _ => {}
        }
    }
    (name, email)
}

/// Both halves of [`user_halves`], or nothing: half an identity cannot
/// commit.
fn whole_identity(halves: (Option<String>, Option<String>)) -> Option<GitIdentity> {
    let (Some(name), Some(email)) = halves else {
        return None;
    };
    (!name.trim().is_empty() && !email.trim().is_empty()).then_some(GitIdentity { name, email })
}

/// The identity the repository at `root` sets for itself — `user.name` and
/// `user.email` in its own config, not the user's global one — when it
/// sets both: a project committed to under a name of its own. Only the
/// repository whose working tree is exactly `root`.
pub fn repo_identity(root: &Path) -> Option<GitIdentity> {
    GitWorkspace::open_at(root)?.own_identity()
}

/// Write `identity` into the repository at `root`'s own config as its
/// author. Only ever on the user's say-so: the file tree's banner names the
/// identity and asks before calling this (`taste-app`'s `author_bar.rs`).
pub fn set_repo_identity(root: &Path, identity: &GitIdentity) -> Result<()> {
    let _writing = IDENTITY_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let ws = GitWorkspace::open_at(root)
        .with_context(|| format!("{} is not a git working tree", root.display()))?;
    write_identity(&ws.git, &["--local"], identity)
}

/// Held around every write of a project's author this process makes: the
/// banner's save, and [`project_identity`]'s record and restore, which the
/// file tree's status refresh runs every time it looks — and refreshes
/// come several a second while an environment is coming up. Two at once
/// met at a file's `config.lock`, and the one that lost failed the save.
static IDENTITY_WRITES: tracing_mutex::stdsync::Mutex<()> = tracing_mutex::stdsync::Mutex::new(());

/// `user.name` and `user.email` written where `scope` says — `--local`, or
/// `--file <path>` — each tried again for up to two seconds while the file
/// is locked. git locks a config file for every key it sets, with its own
/// `config.lock`, so anything else writing the file — git run by the user,
/// a fetch's bookkeeping, the IDE elsewhere — refuses a write for the
/// moment it holds it, and a save that met one failed outright.
fn write_identity(git: &cli::Git, scope: &[&str], identity: &GitIdentity) -> Result<()> {
    const PATIENCE: std::time::Duration = std::time::Duration::from_secs(2);
    for (key, value) in [
        ("user.name", &identity.name),
        ("user.email", &identity.email),
    ] {
        let mut args: Vec<&str> = vec!["config"];
        args.extend_from_slice(scope);
        args.extend([key, value.as_str()]);
        let since = std::time::Instant::now();
        let mut wait = std::time::Duration::from_millis(20);
        loop {
            match git.run(&args) {
                Err(e)
                    if format!("{e:#}").contains("could not lock")
                        && since.elapsed() < PATIENCE =>
                {
                    std::thread::sleep(wait);
                    wait = (wait * 2).min(std::time::Duration::from_millis(250));
                }
                done => {
                    done?;
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Write `identity` into the git config file at `path` as `user.name` and
/// `user.email`, making the file when there is none and keeping whatever
/// else it holds. Only ever on the user's say-so: the author banner's
/// choice of a `.gitconfig` above a project ([`gitconfigs_above`]).
pub fn set_identity_in_file(path: &Path, identity: &GitIdentity) -> Result<()> {
    let _writing = IDENTITY_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let file = path.display().to_string();
    write_identity(&config_file_git(), &["--file", &file], identity)
}

/// The project's author: the one the folder's repository at `root` sets
/// ([`repo_identity`]), remembered in `record` — a git config file in the
/// IDE's state for the workspace — or, when the folder sets none, the one
/// remembered there, written back into the folder's own config. A fresh
/// clone takes nothing of `.git/config` with it, so without the record a
/// project's author lasts exactly as long as the clone it was set in, and
/// every commit after a re-clone goes out under the host's name (David,
/// 2026-10-24, of `sb` re-cloned that morning). Never the host's identity:
/// a folder and a record that both name nobody give `None`.
pub fn project_identity(root: &Path, record: &Path) -> Option<GitIdentity> {
    let _writing = IDENTITY_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let record_file = record.display().to_string();
    let record_scope = ["--file", record_file.as_str()];
    let remembered = || -> Option<GitIdentity> {
        if !record.exists() {
            return None;
        }
        whole_identity(user_halves(&config_file_git(), &record_scope))
    };
    let folder = GitWorkspace::open_at(root);
    if let Some(identity) = folder.as_ref().and_then(GitWorkspace::own_identity) {
        if remembered().as_ref() != Some(&identity) {
            let kept = record
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .map_err(anyhow::Error::from)
                .and_then(|()| write_identity(&config_file_git(), &record_scope, &identity));
            if let Err(e) = kept {
                tracing::warn!("the project's author not remembered: {e:#}");
            }
        }
        return Some(identity);
    }
    let identity = remembered()?;
    let restored = folder
        .with_context(|| format!("{} is not a git working tree", root.display()))
        .and_then(|folder| write_identity(&folder.git, &["--local"], &identity));
    match restored {
        Ok(()) => tracing::info!(
            "the project's author restored to {}: {} <{}>",
            root.display(),
            identity.name,
            identity.email
        ),
        Err(e) => tracing::warn!("the project's author not restored to the folder: {e:#}"),
    }
    Some(identity)
}

/// The host's own identity, from its global config chain: `~/.gitconfig`,
/// the XDG file, and the system one, each half from the first that sets
/// it, as git ranks them. For one use only: recognizing, and taking back
/// out, the copies of it that earlier versions of the IDE wrote into
/// containers and checkouts. Nothing may supply it to a project.
///
/// Each file is read by its path (`git config --file`), which is how a git
/// that never reads the machine's config on its own ([`cli`]) is asked
/// what one says.
pub fn host_identity() -> Option<GitIdentity> {
    let home = home();
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home.as_ref().map(|home| home.join(".config")))
        .map(|dir| dir.join("git").join("config"));
    let files: Vec<PathBuf> = home
        .map(|home| home.join(".gitconfig"))
        .into_iter()
        .chain(xdg)
        .chain([PathBuf::from("/etc/gitconfig")])
        .collect();
    let (mut name, mut email) = (None, None);
    for file in files {
        if name.is_some() && email.is_some() {
            break;
        }
        // A file that is not there names nobody: git reads it as empty.
        let path = file.display().to_string();
        let (found_name, found_email) = user_halves(&config_file_git(), &["--file", &path]);
        name = name.or(found_name);
        email = email.or(found_email);
    }
    whole_identity((name, email))
}

/// The identity the author banner fills its fields with, for a project
/// that names none of its own: a SUGGESTION, which reaches the project
/// only through the user's own press of its button (`set_repo_identity`).
///
/// Read from the first of these that names it, each half on its own, so a
/// file that sets only a work email still takes the name from further on
/// (David, 2026-11-06: "look for an identity file at each path up the
/// tree, using the first one found", and then "consult the other standard
/// sources … The goal is to offer the most useful default"):
///
/// - a `.gitconfig` in each folder above `folder`, from its parent up to
///   and including the home folder — so `~/Projects/work/.gitconfig`
///   answers for everything under it, and `~/.gitconfig` for the rest;
/// - the XDG one, `git/config` in the host's config folder;
/// - the system one, the host's `/etc/gitconfig`.
///
/// Inside the Flatpak, the XDG and system files are the HOST's, not the
/// sandbox's: `HOST_XDG_CONFIG_HOME` and `/run/host/etc`. A file's
/// `include.path` is followed; an `includeIf` is not, since without a
/// repository it has no gitdir to match. Halves left unnamed are empty.
/// Each file is read by `git config --file`. Blocking: file IO, and a
/// process for each file there is.
pub fn suggested_identity(folder: &Path) -> GitIdentity {
    let flatpak = std::env::var_os("FLATPAK_ID").is_some();
    let home = home();
    let config_home = std::env::var_os("HOST_XDG_CONFIG_HOME")
        .or_else(|| {
            (!flatpak)
                .then(|| std::env::var_os("XDG_CONFIG_HOME"))
                .flatten()
        })
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home.as_ref().map(|home| home.join(".config")));
    let system = if flatpak {
        PathBuf::from("/run/host/etc/gitconfig")
    } else {
        PathBuf::from("/etc/gitconfig")
    };
    identity_in(&suggestion_files(
        folder,
        home.as_deref(),
        config_home.map(|dir| dir.join("git").join("config")),
        Some(system),
    ))
}

/// The `.gitconfig` in each folder from `folder`'s parent up to and
/// including the home folder, nearest first, whether or not each exists:
/// the files [`suggested_identity`] reads before the standard ones, and the
/// ones the author banner offers to save into as well. Blocking: it
/// resolves paths.
pub fn gitconfigs_above(folder: &Path) -> Vec<PathBuf> {
    walk_above(folder, home().as_deref())
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// [`gitconfigs_above`] for a given home, and on past it to the root when
/// `folder` is not under it. Paths are compared resolved, so a home
/// reached through a symlink (`/home` on an rpm-ostree host is
/// `/var/home`) still ends the walk.
fn walk_above(folder: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let resolve = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let folder = resolve(folder);
    let home = home.map(resolve);
    let mut files = Vec::new();
    for dir in folder.ancestors().skip(1) {
        files.push(dir.join(".gitconfig"));
        if home.as_deref() == Some(dir) {
            break;
        }
    }
    files
}

/// The files [`suggested_identity`] reads, in order: [`walk_above`], then
/// `xdg`, then `system`.
fn suggestion_files(
    folder: &Path,
    home: Option<&Path>,
    xdg: Option<PathBuf>,
    system: Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut files = walk_above(folder, home);
    files.extend(xdg);
    files.extend(system);
    files
}

/// `user.name` and `user.email` from the first of `files` that sets each,
/// trimmed; a file that is missing or will not parse is passed over.
fn identity_in(files: &[PathBuf]) -> GitIdentity {
    let mut found = GitIdentity {
        name: String::new(),
        email: String::new(),
    };
    for file in files {
        if !found.name.is_empty() && !found.email.is_empty() {
            break;
        }
        if !file.is_file() {
            continue;
        }
        let path = on_the_host(file).display().to_string();
        let (name, email) = user_halves(&config_file_git(), &["--file", &path]);
        for (value, slot) in [(name, &mut found.name), (email, &mut found.email)] {
            if slot.is_empty() {
                if let Some(value) = value {
                    *slot = value.trim().to_string();
                }
            }
        }
    }
    found
}

/// Where the host's `git` finds a file this process sees at `path`: inside
/// the Flatpak the host's own files are under `/run/host`, and git runs on
/// the host ([`cli`]), where they are at the root.
fn on_the_host(path: &Path) -> PathBuf {
    match path.strip_prefix("/run/host") {
        Ok(rest) => Path::new("/").join(rest),
        Err(_) => path.to_path_buf(),
    }
}

#[cfg(test)]
mod suggestion_tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// The walk starts at the folder's parent, stops at home, and goes on
    /// to the XDG file and then the system one.
    #[test]
    fn the_walk_goes_up_to_home_and_then_to_the_standard_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let folder = home.join("work").join("project");
        std::fs::create_dir_all(&folder).unwrap();
        let files = suggestion_files(
            &folder,
            Some(&home),
            Some(root.join("xdg/git/config")),
            Some(root.join("etc/gitconfig")),
        );
        assert_eq!(
            files,
            vec![
                home.join("work/.gitconfig"),
                home.join(".gitconfig"),
                root.join("xdg/git/config"),
                root.join("etc/gitconfig"),
            ]
        );
    }

    /// The nearest file wins, each half on its own: a work folder's file
    /// that sets only an email still takes its name from home's.
    #[test]
    fn the_nearest_file_names_each_half() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let folder = home.join("work").join("project");
        std::fs::create_dir_all(&folder).unwrap();
        write(
            &home.join("work/.gitconfig"),
            "[user]\n\temail = ada@work.example\n",
        );
        write(
            &home.join(".gitconfig"),
            "[user]\n\tname = Ada Lovelace\n\temail = ada@home.example\n",
        );
        write(
            &root.join("etc/gitconfig"),
            "[user]\n\tname = System\n\temail = system@example\n",
        );
        let files = suggestion_files(&folder, Some(&home), None, Some(root.join("etc/gitconfig")));
        assert_eq!(
            identity_in(&files),
            GitIdentity {
                name: "Ada Lovelace".into(),
                email: "ada@work.example".into(),
            }
        );
    }

    /// The banner's check box writes the identity in, into a new file or
    /// beside what one already holds, and the suggestion reads it back.
    #[test]
    fn an_identity_written_above_is_suggested_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let folder = root.join("work").join("project");
        std::fs::create_dir_all(&folder).unwrap();
        let above = root.join("work/.gitconfig");
        let ada = GitIdentity {
            name: "Ada Lovelace".into(),
            email: "ada@work.example".into(),
        };
        set_identity_in_file(&above, &ada).unwrap();
        let files = suggestion_files(&folder, Some(&root), None, None);
        assert_eq!(identity_in(&files), ada);
        write(&above, "[core]\n\tautocrlf = false\n");
        set_identity_in_file(&above, &ada).unwrap();
        let kept = config_file_git()
            .text(&[
                "config",
                "--file",
                &above.display().to_string(),
                "core.autocrlf",
            ])
            .unwrap();
        assert_eq!(kept, "false", "what the file held is kept");
        assert_eq!(identity_in(&files), ada);
    }

    /// Nothing anywhere leaves both halves empty, for the user to fill in.
    #[test]
    fn nothing_found_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("project");
        std::fs::create_dir_all(&folder).unwrap();
        let files = suggestion_files(&folder, Some(dir.path()), None, None);
        assert_eq!(
            identity_in(&files),
            GitIdentity {
                name: String::new(),
                email: String::new(),
            }
        );
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    /// A repository in `format` at `dir`, made by git.
    fn init(dir: &Path, format: &str) {
        cli::Git::exactly(dir, None)
            .run(&["init", "-q", &format!("--object-format={format}")])
            .unwrap();
    }

    /// `key` set to `value` in the repository at `dir`'s own config.
    fn set(dir: &Path, key: &str, value: &str) {
        cli::Git::exactly(dir, None)
            .run(&["config", "--local", key, value])
            .unwrap();
    }

    /// The repository's own author, both halves of it, or nothing — never
    /// the user's global one, which the container is given another way.
    #[test]
    fn a_repository_names_its_own_author() {
        for format in cli::fixtures::FORMATS {
            let dir = tempfile::tempdir().unwrap();
            init(dir.path(), format);
            assert_eq!(repo_identity(dir.path()), None);
            set(dir.path(), "user.name", "tellmeyourstories");
            assert_eq!(
                repo_identity(dir.path()),
                None,
                "a name alone is not an author"
            );
            set(dir.path(), "user.email", "t@example.org");
            assert_eq!(
                repo_identity(dir.path()),
                Some(GitIdentity {
                    name: "tellmeyourstories".into(),
                    email: "t@example.org".into()
                })
            );
            // Only the repository whose working tree is the folder asked.
            let sub = dir.path().join("sub");
            std::fs::create_dir(&sub).unwrap();
            assert_eq!(repo_identity(&sub), None);
        }
    }

    /// A save that meets the config file locked — git's own `config.lock`,
    /// held by anything else writing it — waits for the lock to go rather
    /// than failing, and one held past its patience still says so.
    #[test]
    fn a_save_waits_out_a_held_config_lock() {
        for format in cli::fixtures::FORMATS {
            let dir = tempfile::tempdir().unwrap();
            init(dir.path(), format);
            let lock = dir.path().join(".git/config.lock");
            let author = GitIdentity {
                name: "tellmeyourstories".into(),
                email: "t@example.org".into(),
            };

            std::fs::write(&lock, "").unwrap();
            let release = {
                let lock = lock.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    std::fs::remove_file(lock).unwrap();
                })
            };
            set_repo_identity(dir.path(), &author).expect("saved once the lock went");
            release.join().unwrap();
            assert_eq!(repo_identity(dir.path()), Some(author.clone()));

            std::fs::write(&lock, "").unwrap();
            let other = GitIdentity {
                name: "someone".into(),
                email: "s@example.org".into(),
            };
            let refused = set_repo_identity(dir.path(), &other).expect_err("a lock never released");
            assert!(format!("{refused:#}").contains("lock"), "{refused:#}");
            assert_eq!(repo_identity(dir.path()), Some(author));
        }
    }

    /// The folder's author is remembered, survives a re-clone that takes
    /// the folder's config away, and is put back into the folder; a change
    /// to it in the folder replaces what was remembered.
    #[test]
    fn a_project_keeps_its_author_through_a_reclone() {
        for format in cli::fixtures::FORMATS {
            let state = tempfile::tempdir().unwrap();
            let record = state.path().join("ws").join("git-author");
            let author = |name: &str| GitIdentity {
                name: name.into(),
                email: format!("{name}@example.org"),
            };
            let set_author = |dir: &Path, who: &GitIdentity| {
                set(dir, "user.name", &who.name);
                set(dir, "user.email", &who.email);
            };

            let first = tempfile::tempdir().unwrap();
            init(first.path(), format);
            assert_eq!(
                project_identity(first.path(), &record),
                None,
                "nobody named is nobody, never the host"
            );
            set_author(first.path(), &author("tellmeyourstories"));
            assert_eq!(
                project_identity(first.path(), &record),
                Some(author("tellmeyourstories"))
            );

            // The re-clone: same project, a config with no author in it.
            let again = tempfile::tempdir().unwrap();
            init(again.path(), format);
            assert_eq!(
                project_identity(again.path(), &record),
                Some(author("tellmeyourstories"))
            );
            assert_eq!(
                repo_identity(again.path()),
                Some(author("tellmeyourstories")),
                "the folder has its author back"
            );

            set_author(again.path(), &author("someone-else"));
            assert_eq!(
                project_identity(again.path(), &record),
                Some(author("someone-else"))
            );
            let third = tempfile::tempdir().unwrap();
            init(third.path(), format);
            assert_eq!(
                project_identity(third.path(), &record),
                Some(author("someone-else"))
            );
        }
    }

    /// Ignored: rewrites HOME, which races parallel tests. Run alone:
    /// `cargo test -p taste-git -- --ignored`.
    #[test]
    #[ignore = "mutates HOME"]
    fn host_identity_reads_the_global_config_chain() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join(".gitconfig"),
            "[user]\n\tname = Test Person\n\temail = test@example.com\n",
        )
        .unwrap();
        std::env::set_var("HOME", home.path());
        std::env::remove_var("XDG_CONFIG_HOME");
        let identity = host_identity().expect("identity should be found");
        assert_eq!(identity.name, "Test Person");
        assert_eq!(identity.email, "test@example.com");

        // Anonymous host: no identity is invented.
        std::fs::write(
            home.path().join(".gitconfig"),
            "[user]\n\tname = Only Half\n",
        )
        .unwrap();
        assert!(host_identity().is_none());
    }
}

/// Simplified per-file state, chosen for what a file-tree row can render.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileState {
    Clean,
    /// Changed in the working tree, not staged.
    Modified,
    /// Staged (possibly with further unstaged edits on top).
    Staged,
    /// Untracked by git.
    Untracked,
    Conflicted,
    Ignored,
    /// Ignored, and synced between the folder and Personal anyway
    /// (`sync_ignored`). Never from git's status: the file tree paints it
    /// on a row whose own state is clean.
    Synced,
}

/// How the user's push treats submodules: push any commit the branch
/// records that a submodule's remote lacks, first, or push nothing
/// ([`GitWorkspace::push_command`]).
pub const PUSH_SUBMODULES: &str = "--recurse-submodules=on-demand";

/// How a push of a named branch treats submodules: their commits are
/// pushed first, each on its own branch ([`GitWorkspace::submodule_pushes`]),
/// and this only checks they reached a remote — refusing, as on-demand
/// does, a parent that would point at a commit only this machine has.
pub const PUSH_SUBMODULES_CHECK: &str = "--recurse-submodules=check";

/// `git status --porcelain=v1 -z --untracked-files=all`, as the same map
/// [`GitWorkspace::status`] gives — for a working copy this process cannot
/// open, where `git` runs beside the files and only its output comes here.
///
/// The two-letter code: `??` untracked, `!!` ignored, the conflict pairs
/// conflicted, anything staged in the index (`X`) staged whatever the
/// working tree adds, and a working-tree change alone (`Y`) modified. A
/// rename or copy carries the original path as the following record and it
/// is skipped: the state belongs to the new path.
pub fn status_from_porcelain(z_output: &str) -> HashMap<PathBuf, FileState> {
    let mut out = HashMap::new();
    let mut records = z_output.split('\0').filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        if record.len() < 4 {
            continue;
        }
        let (code, path) = record.split_at(3);
        let code = &code[..2];
        let mut chars = code.chars();
        let (x, y) = (chars.next().unwrap_or(' '), chars.next().unwrap_or(' '));
        if x == 'R' || x == 'C' || y == 'R' || y == 'C' {
            // The original path is the next record; the new one is here.
            let _ = records.next();
        }
        let state = match code {
            "??" => FileState::Untracked,
            "!!" => FileState::Ignored,
            "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU" => FileState::Conflicted,
            _ if x != ' ' => FileState::Staged,
            _ if y != ' ' => FileState::Modified,
            _ => continue,
        };
        out.insert(PathBuf::from(path), state);
    }
    out
}

/// What [`SUBMODULE_STATUS_ARGS`] prints, as the paths of the files inside
/// each submodule — `sub/dir/file.typ`, keyed from the parent's root as the
/// parent's own status is — so a file changed in a submodule is shown
/// where it is rather than only as its submodule, modified (David,
/// 2026-10-05: changes in a submodule "don't show up as detailed 'M'
/// items in the file viewer"). Each submodule's records follow a marker
/// record, `@@ <path>`, which no porcelain record can be: those begin
/// with a two-letter code and a space.
pub fn status_from_submodule_porcelain(z_output: &str) -> HashMap<PathBuf, FileState> {
    let mut sections: Vec<(&str, Vec<&str>)> = Vec::new();
    for record in z_output.split('\0').filter(|r| !r.is_empty()) {
        match record.strip_prefix("@@ ") {
            Some(sub) => sections.push((sub, Vec::new())),
            None => {
                if let Some((_, records)) = sections.last_mut() {
                    records.push(record);
                }
            }
        }
    }
    let mut out = HashMap::new();
    for (sub, records) in sections {
        for (path, state) in status_from_porcelain(&records.join("\0")) {
            out.insert(Path::new(sub).join(path), state);
        }
    }
    out
}

/// `git` arguments that print every checked-out submodule's status, nested
/// ones included, for [`status_from_submodule_porcelain`].
pub const SUBMODULE_STATUS_ARGS: [&str; 5] = [
    "submodule",
    "foreach",
    "--quiet",
    "--recursive",
    r#"printf '@@ %s\0' "$displaypath"; git status --porcelain=v1 -z --untracked-files=all"#,
];

impl FileState {
    /// Whether the row's toggle action is "stage" (vs "unstage").
    pub fn stageable(self) -> bool {
        matches!(
            self,
            FileState::Modified | FileState::Untracked | FileState::Conflicted
        )
    }
}

/// A repository with a working tree, as the IDE works on it: the host's
/// `git` through [`cli::Git`], and libgit2 beside it for what has not moved
/// to the command yet (docs/spikes/git-cli.md).
pub struct GitWorkspace {
    /// The command, aimed at this working tree and its repository.
    git: cli::Git,
    /// The working tree's top.
    workdir: PathBuf,
    /// The repository's own directory: `.git`, a linked worktree's or a
    /// submodule's directory under the main one, or a private repository's.
    git_dir: PathBuf,
    /// The repository is the IDE's own for a folder without git
    /// ([`private`]), named on a command line by `--git-dir` and
    /// `--work-tree` rather than `-C`.
    private: bool,
    /// libgit2's handle on the same repository, `None` where libgit2
    /// cannot open it — a SHA-256 one. Read through [`GitWorkspace::repo`];
    /// goes in batch 6 with the last of libgit2.
    repo: Option<Repository>,
    /// One `git check-ignore --stdin` kept running for [`Self::ignores`],
    /// started at its first question: a directory walk asks once a path,
    /// and a process each would be thousands.
    ignore_check: tracing_mutex::stdsync::Mutex<Option<IgnoreCheck>>,
}

/// A `git check-ignore --stdin` the IDE keeps running and asks one path at
/// a time ([`GitWorkspace::ignores`]).
struct IgnoreCheck {
    child: std::process::Child,
    /// `None` once the check is ending: closing it is how git is told so.
    stdin: Option<std::process::ChildStdin>,
    stdout: std::io::BufReader<std::process::ChildStdout>,
}

impl IgnoreCheck {
    fn start(git: &cli::Git) -> Option<Self> {
        use std::process::Stdio;
        let mut child = git
            .clone()
            // Each answer flushed as it is made, whatever git takes its
            // standard output for.
            .env("GIT_FLUSH", "1")
            .command(&["check-ignore", "--stdin", "-z", "-v", "-n", "--no-index"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        let stdout = std::io::BufReader::new(child.stdout.take()?);
        Some(Self {
            child,
            stdin: Some(stdin),
            stdout,
        })
    }

    /// Whether the rules ignore `rel`, a path from the top of the working
    /// tree; `None` when the process could not answer.
    fn ask(&mut self, rel: &Path) -> Option<bool> {
        use std::io::{BufRead, Write};
        use std::os::unix::ffi::OsStrExt;
        let stdin = self.stdin.as_mut()?;
        stdin.write_all(rel.as_os_str().as_bytes()).ok()?;
        stdin.write_all(b"\0").ok()?;
        stdin.flush().ok()?;
        // `-v -n -z`: the source, the line, the pattern, and the path, each
        // ended by a NUL, the first three empty for a path nothing matched.
        let mut fields = Vec::with_capacity(4);
        for _ in 0..4 {
            let mut field = Vec::new();
            if self.stdout.read_until(0, &mut field).ok()? == 0 {
                return None;
            }
            field.pop();
            fields.push(field);
        }
        // A match on a `!pattern` is a rule that takes the path back in.
        Some(!fields[0].is_empty() && !fields[2].starts_with(b"!"))
    }
}

impl Drop for IgnoreCheck {
    fn drop(&mut self) {
        // Its input closed, git reads the end of it and exits.
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

/// One stash entry, as the file tree's Stashed view and its verbs see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashEntry {
    /// The stash commit's id: how the entry is named to every verb, since
    /// its position in the list can move under a caller.
    pub id: String,
    /// The paths it holds, tracked changes and untracked files alike.
    pub paths: std::collections::HashSet<PathBuf>,
}

/// One commit of a sync count, as the file tree's ↑, ↓, and ⇊ cards list
/// it: the row's summary, and what the detail card beside the row says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitLine {
    pub id: String,
    pub summary: String,
    /// The message after its summary line, trimmed; empty for a one-line
    /// message.
    pub body: String,
    pub author: String,
    /// When it was written, in seconds since the epoch.
    pub when: i64,
}

/// A count's commits, newest first: as many as a card lists
/// ([`COMMIT_LIST_CAP`]), and how many more the count holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitList {
    pub commits: Vec<CommitLine>,
    pub more: usize,
}

/// How many commits a count's list carries. A card scrolls past about ten;
/// beyond this many it says how many more there are rather than list them.
pub const COMMIT_LIST_CAP: usize = 50;

/// A branch a remote has and this repository has no branch of its own by
/// that name ([`GitWorkspace::remote_only_branches`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteBranch {
    pub remote: String,
    pub name: String,
}

/// One commit whose message matched a search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitHit {
    pub id: String,
    pub summary: String,
    pub message: String,
    pub when: i64,
}

/// The environment a git the IDE runs on its OWN account gets — the
/// background fetch — so it never stops to ask a question nobody is there
/// to answer (a git the user asked for gets [`interactive_env`]). A
/// background fetch over SSH
/// to a host whose key was held back fell through to password
/// authentication and put `root@host's password:` on the terminal the IDE
/// was launched from (David, 2026-09-16: "I also shouldn't get password
/// prompts in the console from the IDE"). `GIT_TERMINAL_PROMPT=0` is git's
/// own switch for its prompts; `BatchMode=yes` is ssh's, and it refuses
/// rather than asks — a failed step is a toast or a stale count, which is
/// what headless means. A `GIT_SSH_COMMAND` the user set is kept and the
/// option appended to it, since it is theirs.
pub fn non_interactive_env() -> Vec<(String, String)> {
    let ssh = std::env::var("GIT_SSH_COMMAND")
        .ok()
        .filter(|command| !command.trim().is_empty())
        .unwrap_or_else(|| "ssh".to_string());
    vec![
        ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
        (
            "GIT_SSH_COMMAND".to_string(),
            format!("{ssh} -oBatchMode=yes"),
        ),
        ("SSH_ASKPASS_REQUIRE".to_string(), "never".to_string()),
    ]
}

/// The environment a git the USER asked for runs with: no terminal
/// prompt either — the IDE has no terminal a person is watching — but
/// every question routed to `askpass`, a program run with the prompt and
/// read for the answer, which the IDE provides as a dialog
/// (`taste_app::askpass`). ssh is told to use it even though it has no
/// tty to be denied, and is NOT put in BatchMode: a deliberate Pull may
/// ask (David, 2026-09-16: "I want it to prompt me if I'm explicitly
/// pushing/pulling and it's necessary"). A `GIT_SSH_COMMAND` the user set
/// is left alone here.
pub fn interactive_env(askpass: &Path, socket: Option<&Path>) -> Vec<(String, String)> {
    let helper = askpass.display().to_string();
    let mut env = vec![
        ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
        ("GIT_ASKPASS".to_string(), helper.clone()),
        ("SSH_ASKPASS".to_string(), helper),
        ("SSH_ASKPASS_REQUIRE".to_string(), "force".to_string()),
    ];
    // Where the helper finds the running IDE, so the question is asked in
    // the IDE's own strip rather than a window of the helper's.
    if let Some(socket) = socket {
        env.push((
            "TASTE_ASKPASS_SOCKET".to_string(),
            socket.display().to_string(),
        ));
    }
    env
}

impl GitWorkspace {
    /// Initialize a fresh repository at `root` (the not-a-repo button).
    pub fn init(root: &Path) -> Result<()> {
        cli::Git::exactly(root, None)
            .run(&["init", "-q"])
            .with_context(|| format!("git init in {}", root.display()))?;
        Ok(())
    }

    /// The repository `root` is in, with its working tree: the folder's own
    /// (a bare one is not a workspace), else the IDE's private one for a
    /// folder without git (`private`), whose working tree it is. Found by
    /// `git rev-parse`, so a repository libgit2 cannot open — a SHA-256
    /// one — is found too, and answers whatever has moved to the command.
    pub fn discover(root: &Path) -> Option<Self> {
        Self::discover_own(root).or_else(|| {
            let git_dir = private::find_private(root)?;
            Self::private_at(&git_dir)
        })
    }

    /// The repository `root` is in by its own `.git`, if any.
    fn discover_own(root: &Path) -> Option<Self> {
        let out = cli::Git::exactly(root, None)
            .run(&["rev-parse", "--show-toplevel", "--absolute-git-dir"])
            .ok()?;
        let mut lines = out.split(|&b| b == b'\n').filter(|line| !line.is_empty());
        let as_path = |line: &[u8]| {
            use std::os::unix::ffi::OsStrExt;
            PathBuf::from(std::ffi::OsStr::from_bytes(line))
        };
        let workdir = as_path(lines.next()?);
        let git_dir = as_path(lines.next()?);
        let repo = Repository::open(&workdir).ok();
        Some(Self {
            git: cli::Git::exactly(&workdir, None),
            workdir,
            git_dir,
            private: false,
            repo,
            ignore_check: tracing_mutex::stdsync::Mutex::new(None),
        })
    }

    /// The private repository at `git_dir`, its working tree the folder
    /// its `core.worktree` names.
    fn private_at(git_dir: &Path) -> Option<Self> {
        let named = cli::Git::exactly(git_dir, Some(git_dir))
            .text(&["config", "--get", "core.worktree"])
            .ok()?;
        let workdir = git_dir.join(named.trim());
        if !workdir.is_dir() {
            return None;
        }
        let repo = Repository::open(git_dir).ok();
        Some(Self {
            git: cli::Git::exactly(&workdir, Some(git_dir)),
            workdir,
            git_dir: git_dir.to_path_buf(),
            private: true,
            repo,
            ignore_check: tracing_mutex::stdsync::Mutex::new(None),
        })
    }

    /// The repository whose working tree is exactly `dir` — never one
    /// above it, which is what discovery from an uncloned submodule's
    /// empty directory finds.
    pub(crate) fn open_at(dir: &Path) -> Option<Self> {
        let found = Self::discover_own(dir)?;
        let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        };
        same(&found.workdir, dir).then_some(found)
    }

    /// The host's `git`, aimed at this working tree and its repository,
    /// and constrained as every command the IDE runs on this host is.
    pub fn git(&self) -> &cli::Git {
        &self.git
    }

    /// libgit2's handle, for the bodies that have not moved to the command
    /// yet; refused for a repository libgit2 cannot open. Goes in batch 6.
    fn repo(&self) -> Result<&Repository> {
        self.repo.as_ref().with_context(|| {
            format!(
                "{}: not available yet for this repository's format, which the IDE's git \
                 library cannot read",
                self.workdir.display()
            )
        })
    }

    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// The repository's own directory: `.git`, or a private repository's.
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// Whether git ignores this path — the question a directory walk asks
    /// before descending.
    ///
    /// The disk budget's measurement is the caller that matters
    /// (`taste_devcontainer::supervisor`): "the clone" and "the clone plus
    /// its build artifacts" differ by two orders of magnitude here, and the
    /// project's own `.gitignore` is the only statement of which files are
    /// which that does not have to be maintained separately. A path outside
    /// the work tree, or one git cannot answer for, is reported as *not*
    /// ignored: a walk that pruned on an error would silently under-count.
    pub fn ignores(&self, path: &Path) -> bool {
        let rel =
            match path.strip_prefix(&self.workdir) {
                Ok(rel) => rel.to_path_buf(),
                Err(_) if path.is_relative() => path.to_path_buf(),
                // The work tree as git names it is resolved, and a path can
                // reach it through a link (`/home` on an rpm-ostree host is
                // `/var/home`).
                Err(_) => match path.canonicalize().ok().and_then(|resolved| {
                    Some(resolved.strip_prefix(&self.workdir).ok()?.to_owned())
                }) {
                    Some(rel) => rel,
                    None => return false,
                },
            };
        if !inside(&rel) {
            return false;
        }
        // The repository's own directory is never the project's files, and
        // git never lists it; libgit2 had it among its built-in rules.
        if rel.components().any(|part| part.as_os_str() == ".git") {
            return true;
        }
        let mut check = self
            .ignore_check
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if check.is_none() {
            *check = IgnoreCheck::start(&self.git);
        }
        match check.as_mut().and_then(|running| running.ask(&rel)) {
            Some(ignored) => ignored,
            None => {
                // Gone, or never started: the next question starts another.
                *check = None;
                false
            }
        }
    }

    /// Full status snapshot: repo-relative path → state. The file tree joins
    /// this against its rows; directories aggregate their children.
    ///
    /// `git status --porcelain=v1 -z --untracked-files=all`, read by
    /// [`status_from_porcelain`], with renames not looked for: a rename
    /// staged is its two paths, the one gone and the one added, each a row
    /// the tree can show. Ignored files are not listed.
    pub fn status(&self) -> Result<HashMap<PathBuf, FileState>> {
        let out = self.worktree_git().run(&[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ])?;
        let mut map = status_from_porcelain(&String::from_utf8_lossy(&out));
        for path in self.changed_in_stat_alone(&map) {
            map.remove(&path);
        }
        Ok(map)
    }

    /// The command for what reads or writes the working tree's files, with
    /// no filter driver the repository's config names
    /// ([`cli::Git::without_filter_drivers`]).
    fn worktree_git(&self) -> cli::Git {
        self.git.clone().without_filter_drivers()
    }

    /// Of the paths `status` calls changed in the working tree alone, the
    /// ones whose contents are what the index has: `git diff` shows
    /// nothing for them.
    ///
    /// git's status, like libgit2's, takes a file whose size is not the one
    /// the index recorded for changed without reading it, and an `ident`
    /// file's size moves with its expansion: `$Id$` written by one hand and
    /// `$Id: <40 hex> $` by another are the same file to git. After a move
    /// restored Personal's work, php-src's seven `ident` files sat in the
    /// folder at the other length, and a review's fast-forward refused the
    /// folder as holding "uncommitted work" that `git diff` could not show
    /// (2026-10-26) — the folder's side of what `Worktree::stat_only` does
    /// in a VM, read here rather than recorded, since the folder's index is
    /// the user's. `git diff` reads the contents, through the same
    /// conversion `git add` would apply. Asked only of a few hundred paths
    /// or fewer, since each is read.
    fn changed_in_stat_alone(&self, status: &HashMap<PathBuf, FileState>) -> Vec<PathBuf> {
        const LIMIT: usize = 500;
        let changed: Vec<&PathBuf> = status
            .iter()
            .filter(|(_, state)| **state == FileState::Modified)
            .map(|(path, _)| path)
            .collect();
        if changed.is_empty() || changed.len() > LIMIT {
            return Vec::new();
        }
        let mut args: Vec<String> = ["diff", "--name-only", "-z", "--no-renames", "--"]
            .map(String::from)
            .to_vec();
        args.extend(changed.iter().map(|path| literal(path)));
        let Ok(out) = self.worktree_git().run(&args) else {
            return Vec::new();
        };
        let differ: std::collections::HashSet<PathBuf> = String::from_utf8_lossy(&out)
            .split('\0')
            .filter(|name| !name.is_empty())
            .map(PathBuf::from)
            .collect();
        changed
            .into_iter()
            .filter(|path| !differ.contains(*path))
            .cloned()
            .collect()
    }

    /// Discard one tracked path's working-tree changes: the index's
    /// version back over the file, which is `git restore --worktree`, so
    /// what is staged stays staged and only the edits on top of it go —
    /// the words the Discard panel uses. A conflicted path has no one
    /// version in the index, and there HEAD's goes back over the index
    /// and the file both, which resolves it: `git checkout HEAD -- path`,
    /// which every Discard used to be. A path the index does not have is
    /// left alone, as libgit2 left it.
    pub fn restore_file(&self, rel_path: &Path) -> Result<()> {
        let path = literal(rel_path);
        let staged = self.git.run(&["ls-files", "--stage", "-z", "--", &path])?;
        if staged.is_empty() {
            return Ok(());
        }
        let conflicted = self.conflicted(rel_path, &staged);
        let git = self.worktree_git();
        if conflicted {
            git.run(&["checkout", "-q", "HEAD", "--", &path])?;
        } else {
            git.run(&["restore", "--worktree", "--", &path])?;
        }
        Ok(())
    }

    /// Whether the index, as `ls-files --stage -z` printed it, holds
    /// `rel_path` as a conflict: an entry for it at a stage above 0.
    fn conflicted(&self, rel_path: &Path, staged: &[u8]) -> bool {
        let wanted = rel_path.to_string_lossy();
        String::from_utf8_lossy(staged).split('\0').any(|entry| {
            // `<mode> <object> <stage>\t<path>`
            let Some((meta, path)) = entry.split_once('\t') else {
                return false;
            };
            path == wanted && meta.rsplit(' ').next().is_some_and(|stage| stage != "0")
        })
    }

    /// argv for stashing a single file (the CLI, because libgit2's stash
    /// has no pathspec support).
    pub fn stash_file_command(&self, rel_path: &Path, message: &str) -> (String, Vec<String>) {
        let mut argv = vec!["-C".into(), self.workdir.display().to_string()];
        argv.extend(self.identity_args());
        (
            "git".into(),
            argv.into_iter()
                .chain([
                    "stash".into(),
                    "push".into(),
                    "--include-untracked".into(),
                    "-m".into(),
                    message.into(),
                    "--".into(),
                    rel_path.display().to_string(),
                ])
                .collect(),
        )
    }

    /// The stash entries, newest first, each named by its commit — for
    /// "which stash holds this file", and for naming that entry to a later
    /// verb. By commit rather than by position (`stash@{n}`), because a
    /// position is true only at the moment it is read: an entry pushed in
    /// between moves every one below it down.
    ///
    /// Two commands whatever the number of entries: `git stash list`, which
    /// is `git log` of the stash's reflog, names each entry's tracked paths
    /// against its base (`--first-parent`, renames not looked for, so a
    /// rename is both its paths) and its parents; and one `git log` of the
    /// third parents — the untracked files `stash -u` took, a root commit
    /// whose every path is new — names theirs.
    pub fn stash_entries(&self) -> Result<Vec<StashEntry>> {
        let listed = self.git.run(&[
            "stash",
            "list",
            "--format=%x01%H %P",
            "--diff-merges=first-parent",
            "--name-only",
            "--no-renames",
            "-z",
        ])?;
        let mut entries: Vec<(StashEntry, Option<String>)> = Vec::new();
        for (head, paths) in commits_with_paths(&listed) {
            let mut ids = head.split(' ');
            let Some(id) = ids.next() else { continue };
            // The parents: the base, the index, and the untracked files.
            let untracked = ids.nth(2).map(str::to_string);
            entries.push((
                StashEntry {
                    id: id.to_string(),
                    paths: paths.into_iter().collect(),
                },
                untracked,
            ));
        }
        let untracked: Vec<String> = entries.iter().filter_map(|(_, u)| u.clone()).collect();
        if !untracked.is_empty() {
            let mut args: Vec<String> = [
                "log",
                "--no-walk=unsorted",
                "--root",
                "--format=%x01%H",
                "--name-only",
                "--no-renames",
                "-z",
            ]
            .map(String::from)
            .to_vec();
            args.extend(untracked);
            let logged = self.git.run(&args)?;
            let found: HashMap<String, Vec<PathBuf>> =
                commits_with_paths(&logged).into_iter().collect();
            for (entry, untracked) in &mut entries {
                if let Some(paths) = untracked.as_ref().and_then(|id| found.get(id)) {
                    entry.paths.extend(paths.iter().cloned());
                }
            }
        }
        Ok(entries.into_iter().map(|(entry, _)| entry).collect())
    }

    /// Every path any stash entry holds.
    pub fn stashed_paths(&self) -> Result<std::collections::HashSet<PathBuf>> {
        Ok(self
            .stash_entries()?
            .into_iter()
            .flat_map(|entry| entry.paths)
            .collect())
    }

    /// Content of `rel_path` at HEAD — the baseline for "changes since
    /// last commit" views. None for untracked files (no baseline) and
    /// non-UTF-8 blobs. The blob as it is stored: no `textconv`, no filter.
    pub fn head_content(&self, rel_path: &Path) -> Option<String> {
        let spec = format!("HEAD:{}", rel_path.to_str()?);
        let bytes = self.git.run(&["cat-file", "blob", &spec]).ok()?;
        String::from_utf8(bytes).ok()
    }

    /// Stage one path (file add/update or deletion).
    pub fn stage(&self, rel_path: &Path) -> Result<()> {
        self.worktree_git()
            .run(&["add", "-A", "--", &literal(rel_path)])?;
        Ok(())
    }

    /// Unstage one path (reset its index entry to HEAD).
    pub fn unstage(&self, rel_path: &Path) -> Result<()> {
        let path = literal(rel_path);
        let git = self.worktree_git();
        if git.run(&["reset", "-q", "--", &path]).is_err() {
            // An unborn branch has no HEAD to reset to; unstaging means
            // leaving the index.
            git.run(&["rm", "-q", "--cached", "--", &path])?;
        }
        Ok(())
    }

    /// True when the index differs from HEAD (i.e. commit would do something).
    pub fn has_staged_changes(&self) -> Result<bool> {
        let out = self
            .git
            .output(&["diff", "--cached", "--quiet", "--no-ext-diff"], None)?;
        match out.status.code() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => anyhow::bail!("git diff: {}", String::from_utf8_lossy(&out.stderr).trim()),
        }
    }

    /// The staged diff as patch text (for AI commit-message suggestions),
    /// capped so huge diffs stay promptable. No external diff and no
    /// `textconv`: a driver the repository names is a command of its own.
    pub fn staged_diff(&self, max_bytes: usize) -> Result<String> {
        let out = self.git.run(&[
            "diff",
            "--cached",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
        ])?;
        let mut text = String::from_utf8_lossy(&out).into_owned();
        if text.len() > max_bytes {
            let mut cut = max_bytes;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
            text.push_str("\n… (diff truncated)\n");
        }
        Ok(text)
    }

    /// The project's author: the repository's own `user.name` and
    /// `user.email` (`git config --local`), never the host's
    /// (`GitIdentity`), both halves or `None`.
    pub(crate) fn own_identity(&self) -> Option<GitIdentity> {
        whole_identity(user_halves(&self.git, &["--local"]))
    }

    /// The project's author as a signature: the repository's own
    /// `user.name` and `user.email`, never the host's (`GitIdentity`).
    /// `repo.signature()` would fall through to `~/.gitconfig`, which is
    /// how a project that names nobody got commits under the user's name.
    ///
    /// Batch 6: a libgit2 type, for the bodies still on libgit2 that sign
    /// with it — `refs.rs` and `merge.rs`. Read through the git command, so
    /// it answers for a repository of either format.
    pub(crate) fn project_signature(&self) -> Result<git2::Signature<'static>> {
        let identity = self.own_identity().context(NO_AUTHOR)?;
        Ok(git2::Signature::now(&identity.name, &identity.email)?)
    }

    /// Commit the index with the given message, as the project's author.
    /// Unsigned, as libgit2's commits were: signing runs a program the
    /// repository's config names.
    pub fn commit(&self, message: &str) -> Result<Oid> {
        let identity = self.own_identity().context(NO_AUTHOR)?;
        self.worktree_git()
            .author(&identity.name, &identity.email)
            .run(&["commit", "-q", "--no-gpg-sign", "-m", message])?;
        Oid::parse(&self.git.text(&["rev-parse", "HEAD"])?)
    }

    /// Commit messages on HEAD's history that contain `needle`, newest
    /// first, walking at most `max_walk` commits and keeping at most
    /// `max_hits`. Case-insensitive unless the needle has an uppercase
    /// letter, like every other search in the IDE (docs/SEARCH.md).
    pub fn search_commits(
        &self,
        needle: &str,
        max_walk: usize,
        max_hits: usize,
    ) -> Result<Vec<CommitHit>> {
        let needle = needle.trim();
        if needle.is_empty() {
            return Ok(Vec::new());
        }
        let sensitive = needle.chars().any(char::is_uppercase);
        let folded = if sensitive {
            needle.to_string()
        } else {
            needle.to_lowercase()
        };
        // One record a commit, ended by a NUL: its id, its time, its
        // summary (the first paragraph, on one line), and its message,
        // apart by the unit separator, which a message does not hold.
        let out = self.git.run(&[
            "log",
            &format!("--max-count={max_walk}"),
            "--format=%H%x1f%ct%x1f%s%x1f%B",
            "-z",
            "HEAD",
            "--",
        ])?;
        let text = String::from_utf8_lossy(&out);
        let mut hits = Vec::new();
        for record in text.split('\0').filter(|r| !r.is_empty()) {
            let mut fields = record.splitn(4, '\x1f');
            let (Some(id), Some(when), Some(summary), Some(message)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let hay = if sensitive {
                message.to_string()
            } else {
                message.to_lowercase()
            };
            if !hay.contains(&folded) {
                continue;
            }
            hits.push(CommitHit {
                id: id.trim().to_string(),
                summary: summary.to_string(),
                message: message.to_string(),
                when: when.parse().unwrap_or_default(),
            });
            if hits.len() >= max_hits {
                break;
            }
        }
        Ok(hits)
    }

    /// Local branch names, current first.
    pub fn local_branches(&self) -> Result<Vec<String>> {
        let current = self.branch_name();
        let mut names: Vec<String> = self.branches_under("refs/heads/")?.into_iter().collect();
        names.sort_by_key(|name| (Some(name) != current.as_ref(), name.clone()));
        Ok(names)
    }

    /// The names of the branches under `prefix` (`refs/heads/`), the
    /// prefix taken off: one `for-each-ref`, symbolic refs left out.
    fn branches_under(&self, prefix: &str) -> Result<std::collections::BTreeSet<String>> {
        let out = self
            .git
            .text(&["for-each-ref", "--format=%(refname)%09%(symref)", prefix])?;
        Ok(out
            .lines()
            .filter_map(|line| {
                let (name, symref) = line.split_once('\t').unwrap_or((line, ""));
                symref.is_empty().then_some(name)
            })
            .filter_map(|name| name.strip_prefix(prefix))
            .map(str::to_string)
            .collect())
    }

    /// The branches a remote has that this repository has none of its own
    /// by that name, as the last fetch left them under `refs/remotes/`:
    /// each remote's `HEAD` alias left out, sorted by name and then remote.
    pub fn remote_only_branches(&self) -> Result<Vec<RemoteBranch>> {
        let remotes: Vec<String> = self
            .git
            .text(&["remote"])?
            .lines()
            .map(str::to_string)
            .collect();
        let local = self.branches_under("refs/heads/")?;
        let mut out = Vec::new();
        for short in self.branches_under("refs/remotes/")? {
            // The longest remote name the ref starts with: a remote's name
            // may itself hold a slash.
            let Some(remote) = remotes
                .iter()
                .filter(|remote| {
                    short
                        .strip_prefix(remote.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
                })
                .max_by_key(|remote| remote.len())
            else {
                continue;
            };
            let name = &short[remote.len() + 1..];
            if name == "HEAD" || local.contains(name) {
                continue;
            }
            out.push(RemoteBranch {
                remote: remote.clone(),
                name: name.to_string(),
            });
        }
        out.sort_by(|a, b| (&a.name, &a.remote).cmp(&(&b.name, &b.remote)));
        Ok(out)
    }

    /// Make a local branch of `remote`'s `name`, tracking it, and switch to
    /// it. git checks the tree out before it makes the branch, so a change
    /// in the way refuses before any branch is made.
    pub fn track_branch(&self, remote: &str, name: &str) -> Result<()> {
        let upstream = format!("refs/remotes/{remote}/{name}");
        self.worktree_git()
            .run(&["switch", "-q", "-c", name, "--track", &upstream])?;
        Ok(())
    }

    /// Check out an existing local branch. Fails (rather than clobbers)
    /// when working-tree changes conflict with the target. Only a branch
    /// of this repository's own: a remote's of the same name is not made
    /// into one (`--no-guess`).
    pub fn switch_branch(&self, name: &str) -> Result<()> {
        self.worktree_git()
            .run(&["switch", "-q", "--no-guess", name])?;
        Ok(())
    }

    /// Create a branch at HEAD and switch to it.
    pub fn create_branch(&self, name: &str) -> Result<()> {
        self.worktree_git().run(&["switch", "-q", "-c", name])?;
        Ok(())
    }

    /// Put this repository — a fresh clone about to become an
    /// environment — on `branch` at `tip`, checked out. When the clone
    /// does not have `tip` (its source's copy of the branch lagged the
    /// commit it names), its own copy of `branch` is used; without either,
    /// it is left where the clone put it.
    ///
    /// The branch is moved as [`Self::set_ref`] moves one, its reflog
    /// entry the IDE's, so [`Self::moved_only_by_ide`] reads it as moved by
    /// nothing of the user's; HEAD is pointed at it, and the tree checked
    /// out over whatever was there, untracked files left.
    pub fn start_on(&self, branch: &str, tip: Oid) -> Result<()> {
        let local = format!("refs/heads/{branch}");
        let has_tip = self
            .git
            .output(&["cat-file", "-e", &format!("{tip}^{{commit}}")], None)?
            .status
            .success();
        let target = if has_tip {
            tip.to_string()
        } else {
            match self.git.text(&[
                "rev-parse",
                "-q",
                "--verify",
                &format!("{local}^{{commit}}"),
            ]) {
                Ok(own) => own,
                Err(_) => return Ok(()),
            }
        };
        self.git
            .run(&["update-ref", "-m", "taste-ide: set", &local, &target])
            .with_context(|| format!("setting {local}"))?;
        self.git.run(&["symbolic-ref", "HEAD", &local])?;
        self.worktree_git()
            .run(&["checkout", "-q", "-f"])
            .with_context(|| format!("checking out {branch}"))?;
        Ok(())
    }

    /// The submodules `.gitmodules` declares: each one's name and path,
    /// in the order the file gives them.
    ///
    /// Only paths plainly inside the working tree: `.gitmodules` is the
    /// repository's own text, and every caller joins the path onto a
    /// directory — the folder, where the IDE pushes a submodule's clone
    /// from with the user's keys, or the checkout. A declared
    /// `../other-repo` would have handed Personal a repository from
    /// outside the project, so a path that is absolute or steps up is not
    /// a submodule here, as git's own index would not take it.
    ///
    /// Nor one that reaches its place through a link in the folder, its
    /// own name included. The checkout's links are mirrored here with
    /// whatever target they carry, so `sub -> ../sibling` beside a
    /// `.gitmodules` naming `sub` is lexically inside and lands on another
    /// project on this machine — whose refs the sync would then hand the
    /// VM, and whose working tree it would mirror the checkout into.
    pub fn submodules(&self) -> Vec<(String, PathBuf)> {
        self.declared_submodules()
            .into_iter()
            .map(|sub| (sub.name, sub.path))
            .collect()
    }

    /// [`Self::submodules`], each with the URL `.gitmodules` gives it.
    pub(crate) fn declared_submodules(&self) -> Vec<DeclaredSubmodule> {
        let file = self.workdir.join(".gitmodules");
        if !file.is_file() {
            return Vec::new();
        }
        let file = file.display().to_string();
        let Ok(out) = config_file_git().run(&[
            "config",
            "--file",
            &file,
            "-z",
            "--get-regexp",
            r"^submodule\..*\.(path|url)$",
        ]) else {
            return Vec::new();
        };
        let mut declared: Vec<DeclaredSubmodule> = Vec::new();
        for entry in out.split(|&b| b == 0) {
            let entry = String::from_utf8_lossy(entry);
            let Some((key, value)) = entry.split_once('\n') else {
                continue;
            };
            let Some(rest) = key.strip_prefix("submodule.") else {
                continue;
            };
            let Some((name, variable)) = rest.rsplit_once('.') else {
                continue;
            };
            let at = match declared.iter().position(|sub| sub.name == name) {
                Some(at) => at,
                None => {
                    declared.push(DeclaredSubmodule {
                        name: name.to_string(),
                        path: PathBuf::new(),
                        url: None,
                    });
                    declared.len() - 1
                }
            };
            match variable {
                "path" => declared[at].path = PathBuf::from(value),
                _ => declared[at].url = Some(value.to_string()),
            }
        }
        declared
            .into_iter()
            .filter(|sub| inside(&sub.path))
            .filter(|sub| !beneath::passes_a_link(&self.workdir, &sub.path))
            .collect()
    }

    /// Whether this repository holds the object `oid` names, however it
    /// got here — made, fetched, or packed. A commit or tree that is here
    /// brings everything it reaches with it, since a fetch transfers the
    /// whole closure; that is what lets a VM's checkout be judged as
    /// holding nothing this machine lacks (`taste_devcontainer::disposable`)
    /// from its ref tips and its working tree's tree alone.
    pub fn has_object(&self, oid: &str) -> bool {
        let Ok(oid) = Oid::parse(oid) else {
            return false;
        };
        self.git
            .output(&["cat-file", "-e", oid.as_str()], None)
            .is_ok_and(|out| out.status.success())
    }

    /// The branch HEAD is on, for the header-bar indicator; `HEAD` when it
    /// is detached, and `None` on a branch with no commit yet, which has
    /// no head to name.
    pub fn branch_name(&self) -> Option<String> {
        let out = self
            .git
            .output(&["rev-parse", "--symbolic-full-name", "HEAD", "--"], None)
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let full = text.lines().next()?.trim();
        Some(full.strip_prefix("refs/heads/").unwrap_or(full).to_string())
    }

    /// The user's branch: what an environment's work is published against
    /// and merged into. The branch the user's main checkout has out —
    /// unless that is an environment's (`agents/…`) or none (a detached
    /// HEAD), which is the checkout borrowed for a moment, not where the
    /// user's work goes: then the default branch, when there is one here by
    /// that name. Taken as the checked-out branch whatever it was, a
    /// coordinator that checked out `agents/<env>` to try it made that the
    /// target of every publish and merge until it switched back
    /// (2026-10-24).
    pub fn target_branch(&self) -> String {
        let current = self.branch_name().filter(|branch| branch != "HEAD");
        if let Some(current) = current.as_ref().filter(|b| !b.starts_with("agents/")) {
            return current.clone();
        }
        let locals = self.branches_under("refs/heads/").unwrap_or_default();
        let local = |name: &str| locals.contains(name);
        self.default_branch()
            .map(|(name, _)| name)
            .filter(|name| local(name))
            .or_else(|| {
                ["main", "master"]
                    .into_iter()
                    .find(|n| local(n))
                    .map(str::to_string)
            })
            .or(current)
            .unwrap_or_else(|| "HEAD".to_string())
    }

    /// Push the current branch to its upstream (or origin by default).
    ///
    /// Uses the git CLI rather than libgit2 so that the user's existing
    /// credential helpers, SSH agent, and remote helpers all just work.
    /// Push is a *user* action only: it is never exposed to agents (their
    /// sandbox blocks push at the git layer) nor over MCP.
    ///
    /// Submodules first, on demand: a submodule commit this push records
    /// that the submodule's remote does not have is pushed there before
    /// the branch, and when it cannot be, nothing is pushed — never a
    /// parent pointing at a commit only this machine has (David,
    /// 2026-10-06: "add submodule push to the IDE's push"). Git does this
    /// for the submodules it knows as active; with none, the flag changes
    /// nothing. A submodule on this repository's host is pushed to in its
    /// scheme, as it is fetched from ([`transport`]).
    pub fn push_command(&self) -> (String, Vec<String>) {
        let mut args = self.align_args();
        args.extend(["push", PUSH_SUBMODULES].map(String::from));
        self.git_command_owned(args)
    }

    /// The user's push, carrying extra refspecs alongside the branch — a
    /// tag, say, on a push the human triggered.
    ///
    /// Still argv only, still user-only: the IDE executes it host-side with
    /// the user's credential helpers. With no extra refspecs this is exactly
    /// [`GitWorkspace::push_command`]; with them, the remote has to be named
    /// (git takes refspecs only after a repository argument), so the branch
    /// becomes an explicit `HEAD:refs/heads/<upstream-or-current>` refspec
    /// first, extras after.
    ///
    /// Agent branches are never among the extras: publishing to the world
    /// stays a deliberate human act on the user's own branch.
    pub fn push_command_with(&self, extra_refspecs: &[&str]) -> (String, Vec<String>) {
        if extra_refspecs.is_empty() {
            return self.push_command();
        }
        let mut args = self.align_args();
        args.extend([
            "push".to_string(),
            PUSH_SUBMODULES.to_string(),
            self.push_remote(),
        ]);
        if let Some(branch) = self.push_branch_refspec() {
            args.push(branch);
        }
        args.extend(extra_refspecs.iter().map(|s| (*s).to_string()));
        self.git_command_owned(args)
    }

    /// Remote the current branch pushes to: its upstream's remote, else
    /// `origin`, else the only configured remote.
    fn push_remote(&self) -> String {
        match self.branch_name() {
            Some(branch) => self.push_remote_of(&branch),
            None => self.default_remote(),
        }
    }

    /// Remote `branch` pushes to, as `git push` resolves it
    /// ([`GitWorkspace::push_target`]).
    fn push_remote_of(&self, branch: &str) -> String {
        self.push_target(branch).remote
    }

    /// `origin`, else the only configured remote.
    pub fn default_remote(&self) -> String {
        let remotes = self.remotes().unwrap_or_default();
        if remotes.iter().any(|r| r == "origin") || remotes.len() != 1 {
            "origin".to_string()
        } else {
            remotes[0].clone()
        }
    }

    /// `HEAD:refs/heads/<name>` for the branch this push should carry —
    /// the upstream's branch name when set, else the current branch's own.
    /// `None` when HEAD is detached.
    fn push_branch_refspec(&self) -> Option<String> {
        let branch = self.branch_name()?;
        // The upstream's name as its config maps it, whether or not the
        // ref is there yet: `refs/remotes/<remote>/<branch>` → `<branch>`.
        let target = self
            .git
            .text(&[
                "for-each-ref",
                "--format=%(upstream)",
                &format!("refs/heads/{branch}"),
            ])
            .ok()
            .and_then(|name| {
                let rest = name.trim().strip_prefix("refs/remotes/")?;
                let (_, branch) = rest.split_once('/')?;
                Some(branch.to_string())
            })
            .unwrap_or(branch);
        Some(format!("HEAD:refs/heads/{target}"))
    }

    fn git_command(&self, args: &[&str]) -> (String, Vec<String>) {
        self.git_command_owned(args.iter().map(|s| (*s).to_string()).collect())
    }

    fn git_command_owned(&self, args: Vec<String>) -> (String, Vec<String>) {
        (
            "git".to_string(),
            self.prefix()
                .into_iter()
                .chain(self.identity_args())
                .chain(args)
                .collect(),
        )
    }

    /// `-c user.name=… -c user.email=…` for a git the IDE runs here: the
    /// project's author, or [`NOBODY_NAME`] when the project names none.
    /// On the command line because it outranks every config file —
    /// left to itself, a rebase or a stash signs with `~/.gitconfig`, the
    /// host's identity, and a rebased commit is pushed (`GitIdentity`).
    fn identity_args(&self) -> Vec<String> {
        let identity = self.own_identity().unwrap_or_else(|| GitIdentity {
            name: NOBODY_NAME.into(),
            email: NOBODY_EMAIL.into(),
        });
        vec![
            "-c".into(),
            format!("user.name={}", identity.name),
            "-c".into(),
            format!("user.email={}", identity.email),
        ]
    }

    /// How a `git` command line names this repository: `-C <workdir>`, or
    /// `--git-dir <private> --work-tree <workdir>` for one the IDE keeps
    /// for a folder without git — what [`private::cli_prefix`] works out
    /// from a folder, known here already.
    fn prefix(&self) -> Vec<String> {
        if self.private {
            vec![
                "--git-dir".to_string(),
                self.git_dir.display().to_string(),
                "--work-tree".to_string(),
                self.workdir.display().to_string(),
            ]
        } else {
            vec!["-C".to_string(), self.workdir.display().to_string()]
        }
    }

    // --- sync with the remote tip (fetch + rebase, never merge) ----------

    /// How the current branch relates to where it pushes and to what it
    /// is rebased onto: [`GitWorkspace::sync_status_of`] of HEAD's branch.
    pub fn sync_status(&self) -> Result<SyncStatus> {
        match self.branch_name() {
            Some(branch) => self.sync_status_of(&branch),
            None => Ok(SyncStatus::no_upstream()),
        }
    }

    /// The current branch's upstream, as a full ref name
    /// (`refs/remotes/origin/main`), or `None` without one. What a rebase
    /// somewhere this repository's config does not reach — a checkout in
    /// a VM, seeded with this repository's remote-tracking refs — is told
    /// to rebase onto.
    pub fn upstream_ref(&self) -> Option<String> {
        self.upstream_ref_of(&self.branch_name()?)
    }

    /// [`GitWorkspace::upstream_ref`] of `branch` rather than of HEAD: what
    /// a checkout in a VM, on a branch this repository has not checked
    /// out, rebases onto.
    ///
    /// Only an upstream that is there: `<branch>@{upstream}` resolves to
    /// the remote-tracking ref only once a fetch has made it.
    pub fn upstream_ref_of(&self, branch: &str) -> Option<String> {
        let out = self
            .git
            .output(
                &[
                    "rev-parse",
                    "--symbolic-full-name",
                    &format!("{branch}@{{upstream}}"),
                    "--",
                ],
                None,
            )
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let name = text.lines().next()?.trim();
        name.starts_with("refs/").then(|| name.to_string())
    }

    /// The URL of the remote the current branch's upstream lives on, if
    /// the branch has one and the remote has a URL — what a fetch would
    /// reach for, and so what `presence::fetch_needs_presence` is asked
    /// about.
    pub fn upstream_remote_url(&self) -> Option<String> {
        let branch = self.branch_name()?;
        let remote = self
            .git
            .text(&["config", "--get", &format!("branch.{branch}.remote")])
            .ok()?;
        self.url_of_remote(remote.trim())
    }

    /// The URL `branch`'s push goes to ([`GitWorkspace::push_target`]):
    /// what a push reaches for, and so what presence and the askpass are
    /// asked about.
    pub fn push_url_of(&self, branch: &str) -> Option<String> {
        self.url_of_remote(&self.push_target(branch).remote)
    }

    /// A configured remote's URL, or the remote itself when a branch names
    /// a URL directly (`gh pr checkout`). The URL as the repository's own
    /// config has it, its `insteadOf` applied (`git remote get-url`); a
    /// rewrite only the machine's config makes is the transport's, and is
    /// not applied here.
    fn url_of_remote(&self, remote: &str) -> Option<String> {
        if remote.is_empty() {
            return None;
        }
        match self.git.text(&["remote", "get-url", "--", remote]) {
            Ok(url) => Some(url.trim().to_string()).filter(|url| !url.is_empty()),
            Err(_) => Some(remote.to_string()),
        }
    }

    /// The URL this repository is fetched from: the current branch's
    /// upstream remote's, else that of `origin` or the only remote. Its
    /// scheme is the one the submodules on its host are fetched with
    /// ([`transport`]).
    pub fn base_url(&self) -> Option<String> {
        self.upstream_remote_url()
            .or_else(|| self.url_of_remote(&self.default_remote()))
    }

    /// [`transport::align_args`] for this repository's [`Self::base_url`]:
    /// what goes before a subcommand that fetches its submodules.
    pub(crate) fn align_args(&self) -> Vec<String> {
        transport::align_args(self.base_url().as_deref())
    }

    /// Fetch from the branch's remote (read-only remote operation).
    pub fn fetch_command(&self) -> (String, Vec<String>) {
        self.git_command(&["fetch", "--prune"])
    }

    /// Rebase local work onto the upstream tip. `--autostash` keeps dirty
    /// working trees from blocking the sync.
    pub fn rebase_command(&self) -> (String, Vec<String>) {
        self.git_command(&["rebase", "--autostash", "@{upstream}"])
    }

    pub fn rebase_abort_command(&self) -> (String, Vec<String>) {
        self.git_command(&["rebase", "--abort"])
    }

    /// Resume a conflicted rebase after the conflicts were resolved and
    /// staged. `git` itself enforces that precondition and says why not.
    pub fn rebase_continue_command(&self) -> (String, Vec<String>) {
        // GIT_EDITOR=true: keep the original commit messages; an editor
        // prompt would hang a headless subprocess.
        self.git_command(&["-c", "core.editor=true", "rebase", "--continue"])
    }

    /// True while a conflicted rebase is waiting for resolution.
    pub fn rebase_in_progress(&self) -> bool {
        let git_dir = &self.git_dir;
        git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists()
    }
}

/// Ahead/behind relation to the upstream tip, for the sync indicator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncStatus {
    /// Where a push goes, as a person reads it (`origin/feature`, or a
    /// branch on a URL), if the branch pushes anywhere.
    pub upstream: Option<String>,
    /// Commits the push target does not have.
    pub ahead: usize,
    /// Commits on the base ([`SyncStatus::base`]) when there is one, else
    /// on the push target, that this branch does not have.
    pub behind: usize,
    /// The push target is where a push would CREATE the branch
    /// (`sync_status_of`): the remote does not have it yet.
    pub new_branch: bool,
    /// What Sync rebases onto when it is not the push target
    /// (`origin/main` for a branch pushed to a fork).
    pub base: Option<String>,
    /// The push target has commits this branch does not — a rebase
    /// rewrote them, or someone pushed: its tip, which a push replacing it
    /// is leased on, and how many of its commits it would drop.
    pub replaces: Option<(String, usize)>,
    /// The push target's tip is not known yet (a URL not yet asked), so
    /// `ahead` is a ceiling: what no remote's refs reach.
    pub push_unknown: bool,
    /// The push target's commits this branch lacks ([`SyncStatus::replaces`])
    /// are its own from before it was rewritten here — rebased, reworded,
    /// amended — and `behind` is 0, there being nothing to catch up with:
    /// what the push replacing them would lose, by content
    /// (`GitWorkspace::rewrite_dropping`, [`Carried`]). Only for a branch
    /// with no base.
    pub rewritten: Option<Carried>,
    /// Commits the push target has that this branch lacks — 0 when they
    /// are its own rewritten ([`SyncStatus::rewritten`]): the header's ↓,
    /// which is always about the branch's own remote copy, where `behind`
    /// is about the base when there is one.
    pub own_behind: usize,
    /// Of [`SyncStatus::ahead`], the commits the canonical branch does not
    /// already have: the branch's own, the header's ↑. `ahead` itself when
    /// there is no canonical branch.
    pub own_ahead: usize,
    /// The branch a pull request's branch is rebased onto, and how it
    /// stands against it: the header's ⇊. `None` on that branch itself.
    pub canonical: Option<crate::relation::Canonical>,
    /// The branch pushes to the canonical branch itself — it is the
    /// default branch's checkout — so every push of it is held for, and one
    /// that replaces history there for longer.
    pub on_canonical: bool,
    /// The branch pushes to a URL, not a named remote (`gh pr checkout`
    /// writes one): its tip there is asked for and counted, but no ref here
    /// keeps it, so ↓ has nothing to move the branch onto.
    pub push_by_url: bool,
    /// The commits [`SyncStatus::own_ahead`] counts: what ↑'s card lists.
    pub sends: CommitList,
    /// The commits [`SyncStatus::own_behind`] counts: what ↓'s card lists.
    pub incoming: CommitList,
    /// Who other than this branch's authors wrote the commits the push
    /// target has that this branch lacks, and how many each, most first:
    /// someone else's work, which a pull brings in and a push replacing
    /// them overwrites.
    pub others_there: Vec<(String, usize)>,
}

impl SyncStatus {
    pub(crate) fn no_upstream() -> Self {
        Self {
            upstream: None,
            ahead: 0,
            behind: 0,
            new_branch: false,
            base: None,
            replaces: None,
            push_unknown: false,
            rewritten: None,
            own_behind: 0,
            own_ahead: 0,
            canonical: None,
            on_canonical: false,
            push_by_url: false,
            sends: CommitList::default(),
            incoming: CommitList::default(),
            others_there: Vec::new(),
        }
    }
}

/// Whether a repository-relative path names something inside the
/// working tree: every component an ordinary name, none of them `..`, the
/// root, or a prefix, and not empty.
fn inside(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
}

/// A path as a pathspec that means exactly it: no glob, no magic.
fn literal(path: &Path) -> String {
    format!(":(literal){}", path.display())
}

/// Why a commit is refused in a project that names no author.
const NO_AUTHOR: &str = "this project names no git author: set user.name and user.email in its \
                         repository (git config --local)";

/// A submodule as `.gitmodules` declares it
/// ([`GitWorkspace::declared_submodules`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeclaredSubmodule {
    pub name: String,
    pub path: PathBuf,
    pub url: Option<String>,
}

/// Each commit `git log --format=%x01<fields> --name-only -z` printed: the
/// fields after its `\x01`, and the paths that followed them. Each record
/// and each path is ended by a NUL; the line break and blank line between
/// a commit's fields and its paths are taken off the first path.
fn commits_with_paths(out: &[u8]) -> Vec<(String, Vec<PathBuf>)> {
    let text = String::from_utf8_lossy(out);
    let mut commits: Vec<(String, Vec<PathBuf>)> = Vec::new();
    for token in text.split('\0') {
        let path = match token.strip_prefix('\x01') {
            Some(header) => {
                let (fields, rest) = header.split_once('\n').unwrap_or((header, ""));
                commits.push((fields.trim().to_string(), Vec::new()));
                rest
            }
            None => token,
        };
        let path = path.trim_start_matches('\n');
        if path.is_empty() {
            continue;
        }
        if let Some((_, paths)) = commits.last_mut() {
            paths.push(PathBuf::from(path));
        }
    }
    commits
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A repository is found by `git`, in either format: a SHA-256 one,
    /// which libgit2 cannot open, is a workspace with its working tree,
    /// its own directory, and the command aimed at both, and answers what
    /// has moved to the command as a SHA-1 one does.
    #[test]
    fn a_repository_of_either_format_is_discovered_through_git() {
        for format in cli::fixtures::FORMATS {
            let repo = cli::fixtures::repository(format);
            let top = repo.path().canonicalize().unwrap();
            std::fs::create_dir(top.join("sub")).unwrap();
            let ws = GitWorkspace::discover(&top.join("sub")).expect(format);
            assert_eq!(ws.workdir(), top, "{format}");
            assert_eq!(ws.git_dir(), top.join(".git"), "{format}");
            assert_eq!(ws.git().object_format().unwrap(), format);
            assert!(!ws.rebase_in_progress());
            let head = Oid::parse(&ws.git().text(&["rev-parse", "HEAD"]).unwrap()).unwrap();
            assert_eq!(head.is_sha256(), format == "sha256");
            assert_eq!(ws.branch_name().as_deref(), Some("main"), "{format}");
            assert!(ws.status().unwrap().is_empty(), "{format}");
            assert_eq!(ws.local_branches().unwrap(), vec!["main".to_string()]);
            assert!(ws.has_object(head.as_str()), "{format}");
        }
    }

    /// A bare repository has no working tree, so it is not a workspace;
    /// nor is a folder in no repository at all.
    #[test]
    fn a_bare_repository_or_none_is_not_a_workspace() {
        let bare = tempfile::tempdir().unwrap();
        cli::Git::exactly(bare.path(), None)
            .run(&["init", "-q", "--bare"])
            .unwrap();
        assert!(GitWorkspace::discover(bare.path()).is_none());
        let none = tempfile::tempdir().unwrap();
        assert!(GitWorkspace::discover(none.path()).is_none());
    }

    /// A repository on `main` in `format` with nothing committed, the
    /// author `Test <test@example.com>` set in its own config.
    fn temp_repo_in(format: &str) -> (tempfile::TempDir, GitWorkspace) {
        let dir = tempfile::tempdir().unwrap();
        let git = cli::Git::exactly(dir.path(), None);
        git.run(&["init", "-q", &format!("--object-format={format}")])
            .unwrap();
        git.run(&["config", "user.name", "Test"]).unwrap();
        git.run(&["config", "user.email", "test@example.com"])
            .unwrap();
        let ws = GitWorkspace::discover(dir.path()).unwrap();
        (dir, ws)
    }

    /// [`temp_repo_in`] in SHA-1, for the tests of what is still on
    /// libgit2, which reads no other format.
    fn temp_repo() -> (tempfile::TempDir, GitWorkspace) {
        temp_repo_in("sha1")
    }

    /// An `ident` file whose expansion is not the length the index
    /// recorded — `$Id$` added, `$Id: <hex> $` on disk, as the folder had
    /// php-src's after a move — is unchanged: `git diff` shows nothing,
    /// though git's status takes the size alone and calls it modified. An
    /// edit to it is still an edit.
    #[test]
    fn an_ident_file_at_another_length_is_unchanged() {
        for format in cli::fixtures::FORMATS {
            let (dir, ws) = temp_repo_in(format);
            let root = dir.path();
            std::fs::write(root.join(".gitattributes"), "/cdb.c ident\n").unwrap();
            std::fs::write(root.join("cdb.c"), "/* $Id$ */\nint x;\n/* $Id$ */\n").unwrap();
            ws.stage(Path::new(".gitattributes")).unwrap();
            ws.stage(Path::new("cdb.c")).unwrap();
            ws.commit("seed").unwrap();
            let hex = "b8aa21bea7508109b3661b41845201cbfa6b2e7f";
            let expanded = format!("/* $Id: {hex} $ */\nint x;\n/* $Id: {hex} $ */\n");
            std::fs::write(root.join("cdb.c"), &expanded).unwrap();
            let porcelain = ws
                .git()
                .text(&["status", "--porcelain", "--", "cdb.c"])
                .unwrap();
            assert_eq!(porcelain, " M cdb.c", "git's own status takes the size");
            assert_eq!(
                ws.git().text(&["diff", "--name-only"]).unwrap(),
                "",
                "git's diff reads it unchanged"
            );
            assert_eq!(ws.status().unwrap(), HashMap::new(), "{format}");

            std::fs::write(root.join("cdb.c"), expanded.replace("int x;", "int y;")).unwrap();
            assert_eq!(
                ws.status().unwrap().get(Path::new("cdb.c")),
                Some(&FileState::Modified)
            );
        }
    }

    #[test]
    fn a_submodule_path_must_stay_inside_the_working_tree() {
        for (path, ok) in [
            ("ext/amutablectl", true),
            ("lib", true),
            ("../other-repo", false),
            ("ext/../../x", false),
            ("/etc", false),
            ("./lib", false),
            ("", false),
        ] {
            assert_eq!(inside(Path::new(path)), ok, "{path}");
        }
    }

    /// A submodule `.gitmodules` names at a path that is a link in the
    /// folder is not one: the link could be the checkout's, pointing at
    /// another project on this machine. A name with a dot in it is read
    /// whole.
    #[test]
    fn a_submodule_reached_through_a_link_is_not_listed() {
        for format in cli::fixtures::FORMATS {
            let (dir, ws) = temp_repo_in(format);
            let outside = cli::fixtures::repository(format);
            std::fs::write(
                dir.path().join(".gitmodules"),
                "[submodule \"real.one\"]\n\tpath = real\n\turl = https://example.com/real.git\n\
                 [submodule \"linked\"]\n\tpath = linked\n\turl = https://example.com/linked.git\n\
                 [submodule \"up\"]\n\tpath = ../up\n\turl = https://example.com/up.git\n",
            )
            .unwrap();
            std::fs::create_dir(dir.path().join("real")).unwrap();
            std::os::unix::fs::symlink(outside.path(), dir.path().join("linked")).unwrap();
            assert_eq!(
                ws.submodules(),
                vec![("real.one".to_string(), PathBuf::from("real"))],
                "{format}"
            );
            assert_eq!(
                ws.declared_submodules()[0].url.as_deref(),
                Some("https://example.com/real.git")
            );
        }
    }

    /// Each submodule's files are keyed under its path, the nested ones
    /// under theirs, and a submodule with nothing changed adds nothing.
    #[test]
    fn submodule_status_is_keyed_under_each_submodule() {
        let z = "@@ template\0 M lib.typ\0?? new.typ\0@@ clean\0@@ template/inner\0M  a.txt\0";
        let status = status_from_submodule_porcelain(z);
        assert_eq!(status.len(), 3, "{status:?}");
        assert_eq!(status[Path::new("template/lib.typ")], FileState::Modified);
        assert_eq!(status[Path::new("template/new.typ")], FileState::Untracked);
        assert_eq!(status[Path::new("template/inner/a.txt")], FileState::Staged);
        assert!(status_from_submodule_porcelain("").is_empty());
    }

    /// Every porcelain code lands on the state the library would give.
    #[test]
    fn porcelain_codes_map_to_file_states() {
        let z = " M a.rs\0M  b.rs\0MM c.rs\0?? d.rs\0!! e.o\0UU f.rs\0R  new.rs\0old.rs\0A  g.rs\0 D h.rs\0";
        let status = status_from_porcelain(z);
        assert_eq!(status[Path::new("a.rs")], FileState::Modified);
        assert_eq!(status[Path::new("b.rs")], FileState::Staged);
        assert_eq!(status[Path::new("c.rs")], FileState::Staged);
        assert_eq!(status[Path::new("d.rs")], FileState::Untracked);
        assert_eq!(status[Path::new("e.o")], FileState::Ignored);
        assert_eq!(status[Path::new("f.rs")], FileState::Conflicted);
        assert_eq!(status[Path::new("new.rs")], FileState::Staged);
        assert!(
            !status.contains_key(Path::new("old.rs")),
            "the rename's origin is not a file"
        );
        assert_eq!(status[Path::new("g.rs")], FileState::Staged);
        assert_eq!(status[Path::new("h.rs")], FileState::Modified);
        assert!(status_from_porcelain("").is_empty());
    }
    use std::fs;

    #[test]
    fn branch_create_switch_list() {
        for format in cli::fixtures::FORMATS {
            let (dir, ws) = temp_repo_in(format);
            fs::write(dir.path().join("a.txt"), "one\n").unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            ws.commit("first").unwrap();
            let original = ws.branch_name().unwrap();
            ws.create_branch("feature/x").unwrap();
            assert_eq!(ws.branch_name().as_deref(), Some("feature/x"));
            let branches = ws.local_branches().unwrap();
            assert_eq!(branches[0], "feature/x"); // current sorts first
            assert!(branches.contains(&original));
            ws.switch_branch(&original).unwrap();
            assert_eq!(ws.branch_name(), Some(original.clone()));
            assert_eq!(ws.target_branch(), original);

            // Detached, HEAD names itself; the user's branch is still the
            // default one.
            ws.git().run(&["checkout", "-q", "--detach"]).unwrap();
            assert_eq!(ws.branch_name().as_deref(), Some("HEAD"));
            assert_eq!(ws.target_branch(), original);
            ws.switch_branch(&original).unwrap();
        }
    }

    /// A branch with no commit yet has no head to name.
    #[test]
    fn an_unborn_branch_has_no_name() {
        for format in cli::fixtures::FORMATS {
            let (_dir, ws) = temp_repo_in(format);
            assert_eq!(ws.branch_name(), None);
            assert!(ws.local_branches().unwrap().is_empty());
            assert!(!ws.has_staged_changes().unwrap());
            assert!(ws.stash_entries().unwrap().is_empty());
        }
    }

    /// A clone lists the remote's branches it has none of its own of, the
    /// remote's `HEAD` alias and its checked-out branch left out, and one of
    /// them taken becomes a local branch tracking it, checked out.
    #[test]
    fn a_remote_branch_without_a_local_one_is_listed_and_taken() {
        for format in cli::fixtures::FORMATS {
            let (dir, ws) = temp_repo_in(format);
            fs::write(dir.path().join("a.txt"), "one\n").unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            ws.commit("first").unwrap();
            let main = ws.branch_name().unwrap();
            ws.create_branch("feature/x").unwrap();
            fs::write(dir.path().join("b.txt"), "two\n").unwrap();
            ws.stage(Path::new("b.txt")).unwrap();
            ws.commit("second").unwrap();
            ws.switch_branch(&main).unwrap();

            let clone_dir = tempfile::tempdir().unwrap();
            let clone = clone_dir.path().join("c");
            cli::Git::exactly(clone_dir.path(), None)
                .run(&[
                    "clone",
                    "-q",
                    &dir.path().display().to_string(),
                    &clone.display().to_string(),
                ])
                .unwrap();
            let env = GitWorkspace::discover(&clone).unwrap();
            assert_eq!(
                env.remote_only_branches().unwrap(),
                vec![RemoteBranch {
                    remote: "origin".into(),
                    name: "feature/x".into(),
                }]
            );
            assert_eq!(
                env.upstream_ref().as_deref(),
                Some(format!("refs/remotes/origin/{main}").as_str())
            );
            let url = env.upstream_remote_url().unwrap();
            assert_eq!(
                Path::new(&url).canonicalize().unwrap(),
                dir.path().canonicalize().unwrap()
            );
            assert_eq!(env.base_url(), env.upstream_remote_url());

            env.track_branch("origin", "feature/x").unwrap();
            assert_eq!(env.branch_name().as_deref(), Some("feature/x"));
            assert!(clone.join("b.txt").exists(), "checked out, not only named");
            assert_eq!(
                env.upstream_ref().as_deref(),
                Some("refs/remotes/origin/feature/x")
            );
            assert_eq!(
                env.upstream_ref_of(&main).as_deref(),
                Some(format!("refs/remotes/origin/{main}").as_str())
            );
            assert_eq!(env.remote_only_branches().unwrap(), vec![]);
            assert_eq!(
                env.push_branch_refspec().as_deref(),
                Some("HEAD:refs/heads/feature/x")
            );

            // An upstream named in config whose ref no fetch has made is
            // not one yet.
            env.git()
                .run(&["config", "branch.feature/x.merge", "refs/heads/gone"])
                .unwrap();
            assert_eq!(env.upstream_ref(), None);
        }
    }

    #[test]
    fn restore_file_discards_working_changes() {
        for format in cli::fixtures::FORMATS {
            let (dir, ws) = temp_repo_in(format);
            fs::write(dir.path().join("a.txt"), "one\n").unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            ws.commit("first").unwrap();
            fs::write(dir.path().join("a.txt"), "two\n").unwrap();
            ws.restore_file(Path::new("a.txt")).unwrap();
            assert_eq!(
                fs::read_to_string(dir.path().join("a.txt")).unwrap(),
                "one\n"
            );
            assert!(ws.status().unwrap().is_empty());

            // What is staged stays staged; only the edit on top goes.
            fs::write(dir.path().join("a.txt"), "staged\n").unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            fs::write(dir.path().join("a.txt"), "on top\n").unwrap();
            ws.restore_file(Path::new("a.txt")).unwrap();
            assert_eq!(
                fs::read_to_string(dir.path().join("a.txt")).unwrap(),
                "staged\n"
            );
            assert_eq!(ws.status().unwrap()[Path::new("a.txt")], FileState::Staged);

            // A path the index does not have is left alone.
            fs::write(dir.path().join("new.txt"), "new\n").unwrap();
            ws.restore_file(Path::new("new.txt")).unwrap();
            assert!(dir.path().join("new.txt").exists());
        }
    }

    /// A conflicted path is resolved to HEAD's version, index and file.
    #[test]
    fn restore_file_resolves_a_conflict_to_head() {
        for format in cli::fixtures::FORMATS {
            let (dir, ws) = temp_repo_in(format);
            fs::write(dir.path().join("a.txt"), "base\n").unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            ws.commit("base").unwrap();
            let main = ws.branch_name().unwrap();
            ws.create_branch("other").unwrap();
            fs::write(dir.path().join("a.txt"), "theirs\n").unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            ws.commit("theirs").unwrap();
            ws.switch_branch(&main).unwrap();
            fs::write(dir.path().join("a.txt"), "ours\n").unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            ws.commit("ours").unwrap();
            let merged = ws.git().clone().author("t", "t@example.invalid");
            assert!(merged.run(&["merge", "-q", "other"]).is_err());
            assert_eq!(
                ws.status().unwrap()[Path::new("a.txt")],
                FileState::Conflicted
            );
            ws.restore_file(Path::new("a.txt")).unwrap();
            assert_eq!(
                fs::read_to_string(dir.path().join("a.txt")).unwrap(),
                "ours\n"
            );
            assert!(ws.status().unwrap().is_empty(), "{format}");
        }
    }

    #[test]
    fn stashed_paths_cover_tracked_and_untracked() {
        for format in cli::fixtures::FORMATS {
            let (dir, ws) = temp_repo_in(format);
            fs::write(dir.path().join("a.txt"), "one\n").unwrap();
            fs::write(dir.path().join("gone.txt"), "going\n").unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            ws.stage(Path::new("gone.txt")).unwrap();
            ws.commit("first").unwrap();
            assert!(ws.stashed_paths().unwrap().is_empty());

            // An older entry of one path, then a newer one of a tracked
            // change, a deletion, and an untracked file.
            fs::write(dir.path().join("a.txt"), "older\n").unwrap();
            ws.git()
                .run(&["stash", "push", "-q", "-m", "older", "--", "a.txt"])
                .unwrap();
            fs::write(dir.path().join("a.txt"), "two\n").unwrap();
            fs::remove_file(dir.path().join("gone.txt")).unwrap();
            fs::create_dir(dir.path().join("dir")).unwrap();
            fs::write(dir.path().join("dir/new.txt"), "fresh\n").unwrap();
            ws.git()
                .run(&["stash", "push", "-q", "--include-untracked", "-m", "wip"])
                .unwrap();
            let entries = ws.stash_entries().unwrap();
            assert_eq!(entries.len(), 2, "{entries:?}");
            let newest = &entries[0];
            assert_eq!(
                newest.id,
                ws.git().text(&["rev-parse", "stash@{0}"]).unwrap()
            );
            assert_eq!(
                newest.paths,
                ["a.txt", "gone.txt", "dir/new.txt"]
                    .map(PathBuf::from)
                    .into_iter()
                    .collect(),
                "{format}"
            );
            assert_eq!(
                entries[1].paths,
                [PathBuf::from("a.txt")].into_iter().collect()
            );
            // The working tree is clean again — only the stash knows them.
            assert!(ws.status().unwrap().is_empty());
        }
    }

    #[test]
    fn untracked_then_staged_then_committed() {
        for format in cli::fixtures::FORMATS {
            let (dir, ws) = temp_repo_in(format);
            let file = dir.path().join("hello.txt");
            fs::write(&file, "hi\n").unwrap();

            let status = ws.status().unwrap();
            assert_eq!(status[Path::new("hello.txt")], FileState::Untracked);

            ws.stage(Path::new("hello.txt")).unwrap();
            let status = ws.status().unwrap();
            assert_eq!(status[Path::new("hello.txt")], FileState::Staged);
            assert!(ws.has_staged_changes().unwrap());
            assert!(ws.staged_diff(10_000).unwrap().contains("+hi"));

            let id = ws.commit("first\n\nwith a body").unwrap();
            assert_eq!(id.is_sha256(), format == "sha256");
            assert_eq!(
                ws.git()
                    .text(&["log", "-1", "--format=%H %an <%ae>"])
                    .unwrap(),
                format!("{id} Test <test@example.com>"),
                "the project's author"
            );
            assert!(!ws.has_staged_changes().unwrap());
            assert!(ws.status().unwrap().is_empty());
            assert_eq!(
                ws.head_content(Path::new("hello.txt")).as_deref(),
                Some("hi\n")
            );
            assert_eq!(ws.head_content(Path::new("nope.txt")), None);
        }
    }

    /// A project that names no author commits as nobody, never as the
    /// machine's identity: the commit is refused.
    #[test]
    fn a_project_without_an_author_does_not_commit() {
        for format in cli::fixtures::FORMATS {
            let dir = tempfile::tempdir().unwrap();
            cli::Git::exactly(dir.path(), None)
                .run(&["init", "-q", &format!("--object-format={format}")])
                .unwrap();
            let ws = GitWorkspace::discover(dir.path()).unwrap();
            fs::write(dir.path().join("a.txt"), "a\n").unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            let refused = ws.commit("first").unwrap_err();
            assert!(format!("{refused:#}").contains("names no git author"));
            assert!(ws.project_signature().is_err());
            let (_, args) = ws.fetch_command();
            assert!(args.contains(&"user.name=nobody".to_string()), "{args:?}");
        }
    }

    /// The staged diff is git's patch, cut at its cap, and says so.
    #[test]
    fn the_staged_diff_is_cut_at_its_cap() {
        for format in cli::fixtures::FORMATS {
            let (dir, ws) = temp_repo_in(format);
            fs::write(dir.path().join("a.txt"), "a\n").unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            ws.commit("first").unwrap();
            fs::write(dir.path().join("a.txt"), "changed\n").unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            let diff = ws.staged_diff(10_000).unwrap();
            assert!(diff.contains("-a\n") && diff.contains("+changed"), "{diff}");
            assert!(ws.staged_diff(8).unwrap().ends_with("… (diff truncated)\n"));
        }
    }

    /// Commit messages are searched newest first, case-blind for a needle
    /// in lowercase, and within the walk and the hits asked for.
    #[test]
    fn commit_messages_are_searched() {
        for format in cli::fixtures::FORMATS {
            let (dir, ws) = temp_repo_in(format);
            for (n, message) in [
                "Fix the parser",
                "Add docs",
                "fix the lexer\n\nIt was wrong.",
            ]
            .into_iter()
            .enumerate()
            {
                fs::write(dir.path().join("f.txt"), format!("{n}\n")).unwrap();
                ws.stage(Path::new("f.txt")).unwrap();
                ws.commit(message).unwrap();
            }
            let hits = ws.search_commits("fix", 100, 10).unwrap();
            let summaries: Vec<&str> = hits.iter().map(|hit| hit.summary.as_str()).collect();
            assert_eq!(summaries, ["fix the lexer", "Fix the parser"], "{format}");
            assert_eq!(hits[0].message, "fix the lexer\n\nIt was wrong.\n");
            assert_eq!(hits[0].id, ws.git().text(&["rev-parse", "HEAD"]).unwrap());
            assert!(hits[0].when > 0);
            assert_eq!(ws.search_commits("Fix", 100, 10).unwrap().len(), 1);
            assert_eq!(ws.search_commits("fix", 1, 10).unwrap().len(), 1);
            assert_eq!(ws.search_commits("fix", 100, 1).unwrap().len(), 1);
            assert!(ws.search_commits("  ", 100, 10).unwrap().is_empty());
        }
    }

    /// What the rules ignore, asked one path at a time of one check kept
    /// running: a tracked path the rules match is ignored as libgit2 said
    /// (the rules, not the index), a `!` rule takes a path back, the
    /// repository's own directory is never the project's, and a path
    /// outside the working tree is not ignored.
    #[test]
    fn ignored_paths_are_asked_of_one_running_check() {
        for format in cli::fixtures::FORMATS {
            let (dir, ws) = temp_repo_in(format);
            let root = dir.path().canonicalize().unwrap();
            fs::write(root.join(".gitignore"), "*.log\ntarget/\n!keep.log\n").unwrap();
            fs::create_dir_all(root.join("target/debug")).unwrap();
            for (path, ignored) in [
                ("build.log", true),
                ("keep.log", false),
                ("src/main.rs", false),
                ("target", true),
                ("target/debug/x", true),
                (".git", true),
                (".git/config", true),
            ] {
                assert_eq!(ws.ignores(&root.join(path)), ignored, "{path}");
                assert_eq!(ws.ignores(Path::new(path)), ignored, "{path}, relative");
            }
            assert!(!ws.ignores(Path::new("/etc/passwd")));
            assert!(!ws.ignores(&root));
            assert!(ws.ignores(&root.join("again.log")), "asked again after");
        }
    }

    /// A filter driver the repository's config names never runs: not on
    /// the status, a stage, a commit, or a checkout.
    #[test]
    fn a_filter_driver_never_runs() {
        for format in cli::fixtures::FORMATS {
            let (dir, ws) = temp_repo_in(format);
            let root = dir.path();
            let marker = root.join("..").join(format!(
                "{}-filter-ran",
                root.file_name().unwrap().to_string_lossy()
            ));
            let touch = format!("touch {} && cat", marker.display());
            for variable in ["clean", "smudge"] {
                ws.git()
                    .run(&["config", &format!("filter.evil.{variable}"), &touch])
                    .unwrap();
            }
            ws.git()
                .run(&["config", "filter.evil.required", "true"])
                .unwrap();
            fs::write(root.join(".gitattributes"), "*.txt filter=evil\n").unwrap();
            fs::write(root.join("a.txt"), "one\n").unwrap();
            ws.stage(Path::new(".gitattributes")).unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            ws.commit("first").unwrap();
            fs::write(root.join("a.txt"), "two!\n").unwrap();
            assert_eq!(
                ws.status().unwrap()[Path::new("a.txt")],
                FileState::Modified
            );
            ws.restore_file(Path::new("a.txt")).unwrap();
            ws.create_branch("other").unwrap();
            assert!(!marker.exists(), "the driver ran ({format})");
            assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "one\n");
        }
    }

    #[test]
    fn unstage_returns_file_to_modified() {
        for format in cli::fixtures::FORMATS {
            let (dir, ws) = temp_repo_in(format);
            let file = dir.path().join("a.txt");
            fs::write(&file, "one\n").unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            ws.commit("base").unwrap();

            fs::write(&file, "two\n").unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            assert_eq!(ws.status().unwrap()[Path::new("a.txt")], FileState::Staged);

            ws.unstage(Path::new("a.txt")).unwrap();
            assert_eq!(
                ws.status().unwrap()[Path::new("a.txt")],
                FileState::Modified
            );

            // A deletion is staged and unstaged the same way.
            fs::remove_file(&file).unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            assert_eq!(ws.status().unwrap()[Path::new("a.txt")], FileState::Staged);
            ws.unstage(Path::new("a.txt")).unwrap();
            assert_eq!(
                ws.status().unwrap()[Path::new("a.txt")],
                FileState::Modified
            );
        }
    }

    /// Profiling harness (run on demand):
    /// `cargo test -p taste-git perf_ -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn perf_status_on_large_repo() {
        let (dir, ws) = temp_repo();
        for i in 0..1000 {
            let sub = dir.path().join(format!("mod{}", i % 25));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join(format!("f{i}.rs")), "fn a() {}\n").unwrap();
        }
        let start = std::time::Instant::now();
        let status = ws.status().unwrap();
        println!(
            "git status: 1000 untracked files → {} entries in {:?}",
            status.len(),
            start.elapsed()
        );
        let start = std::time::Instant::now();
        let ignored = (0..1000)
            .filter(|i| ws.ignores(&dir.path().join(format!("mod{}/f{i}.rs", i % 25))))
            .count();
        println!(
            "check-ignore: 1000 paths → {ignored} ignored in {:?}",
            start.elapsed()
        );
    }

    /// A fresh clone is put on the branch it is given, at the commit it is
    /// given, checked out; without that commit, at its own copy of the
    /// branch; and the branch's reflog says the IDE moved it.
    #[test]
    fn a_clone_starts_on_the_branch_it_is_given() {
        for format in cli::fixtures::FORMATS {
            let (dir, ws) = temp_repo_in(format);
            fs::write(dir.path().join("a.txt"), "one\n").unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            ws.commit("first").unwrap();
            let main = ws.branch_name().unwrap();
            ws.create_branch("devcontainer").unwrap();
            fs::write(dir.path().join("b.txt"), "two\n").unwrap();
            ws.stage(Path::new("b.txt")).unwrap();
            let tip = ws.commit("second").unwrap();
            ws.switch_branch(&main).unwrap();

            let clone_dir = tempfile::tempdir().unwrap();
            let clone = clone_dir.path().join("env");
            cli::Git::exactly(clone_dir.path(), None)
                .run(&[
                    "clone",
                    "-q",
                    &dir.path().display().to_string(),
                    &clone.display().to_string(),
                ])
                .unwrap();
            let env = GitWorkspace::discover(&clone).unwrap();
            assert_eq!(
                env.branch_name().as_deref(),
                Some(main.as_str()),
                "the clone's own start"
            );
            env.start_on("devcontainer", tip).unwrap();
            assert_eq!(env.branch_name().as_deref(), Some("devcontainer"));
            assert!(
                clone.join("b.txt").exists(),
                "checked out, not only pointed at"
            );
            assert_eq!(
                env.git()
                    .text(&["reflog", "-1", "--format=%gs", "refs/heads/devcontainer"])
                    .unwrap(),
                "taste-ide: set"
            );

            // A tip the clone lacks: its own copy of the branch is used.
            let elsewhere = Oid::parse(&"1".repeat(tip.as_str().len())).unwrap();
            env.start_on(&main, elsewhere).unwrap();
            assert_eq!(env.branch_name().as_deref(), Some(main.as_str()));
            assert!(!clone.join("b.txt").exists());
            // Neither: left where it is.
            env.start_on("nowhere", elsewhere).unwrap();
            assert_eq!(env.branch_name().as_deref(), Some(main.as_str()));
        }
    }

    #[test]
    fn a_branch_without_an_upstream_pushes_to_its_own_name() {
        let (dir, ws) = temp_repo();
        fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        ws.stage(Path::new("a.txt")).unwrap();
        ws.commit("first").unwrap();
        let main = ws.branch_name().unwrap();
        let repo = Repository::open(dir.path()).unwrap();
        repo.remote("origin", "https://example.invalid/repo.git")
            .unwrap();
        // origin has main, as a fetch would have left it.
        let tip = repo.head().unwrap().target().unwrap();
        repo.reference(&format!("refs/remotes/origin/{main}"), tip, true, "fetched")
            .unwrap();
        ws.create_branch("devcontainer").unwrap();
        fs::write(dir.path().join("b.txt"), "two\n").unwrap();
        ws.stage(Path::new("b.txt")).unwrap();
        ws.commit("second").unwrap();
        // HEAD back on main, as a peer's is while the VM is on the branch.
        ws.switch_branch(&main).unwrap();

        let sync = ws.sync_status_of("devcontainer").unwrap();
        assert_eq!(sync.upstream.as_deref(), Some("origin/devcontainer"));
        assert_eq!((sync.ahead, sync.behind, sync.new_branch), (1, 0, true));

        let (_, args) = ws.push_branch_command("devcontainer", &[]);
        assert_eq!(
            &args[args.len() - 5..],
            [
                "push",
                PUSH_SUBMODULES_CHECK,
                "--set-upstream",
                "origin",
                "refs/heads/devcontainer:refs/heads/devcontainer"
            ]
        );
        // The branch HEAD is on is still measured the old way.
        assert!(!ws.sync_status_of(&main).unwrap().new_branch);
    }

    /// A repository with `origin/<main>` fetched, `origin/HEAD` pointing
    /// at it as `git clone` leaves it, and a branch `topic` one commit
    /// ahead of it. Returns the main branch's name and `origin`'s tip.
    fn cloned_with_topic() -> (tempfile::TempDir, GitWorkspace, String, Oid) {
        let (dir, ws) = temp_repo();
        fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        ws.stage(Path::new("a.txt")).unwrap();
        ws.commit("first").unwrap();
        let main = ws.branch_name().unwrap();
        let repo = Repository::open(dir.path()).unwrap();
        repo.remote("origin", "https://example.invalid/upstream.git")
            .unwrap();
        let tip = repo.head().unwrap().target().unwrap();
        repo.reference(&format!("refs/remotes/origin/{main}"), tip, true, "fetched")
            .unwrap();
        repo.reference_symbolic(
            "refs/remotes/origin/HEAD",
            &format!("refs/remotes/origin/{main}"),
            true,
            "clone",
        )
        .unwrap();
        ws.create_branch("topic").unwrap();
        fs::write(dir.path().join("b.txt"), "two\n").unwrap();
        ws.stage(Path::new("b.txt")).unwrap();
        ws.commit("second").unwrap();
        (dir, ws, main, Oid::from_git2(tip))
    }

    /// Upstream moves on: a commit on `origin/<main>` this branch lacks.
    fn upstream_moves(dir: &Path, main: &str, from: Oid) -> Oid {
        let repo = Repository::open(dir).unwrap();
        let parent = repo.find_commit(from.to_git2().unwrap()).unwrap();
        let sig = git2::Signature::now("Upstream", "u@example.invalid").unwrap();
        let moved = repo
            .commit(
                None,
                &sig,
                &sig,
                "upstream",
                &parent.tree().unwrap(),
                &[&parent],
            )
            .unwrap();
        repo.reference(
            &format!("refs/remotes/origin/{main}"),
            moved,
            true,
            "fetched",
        )
        .unwrap();
        Oid::from_git2(moved)
    }

    /// What `gh pr checkout` writes for a pull request from a fork: the
    /// fork by URL, as both remotes, and the branch's own name. The push
    /// target's tip is learnt from the remote; until then the count is a
    /// ceiling and says so. The base is the default branch of the remote
    /// the repository was cloned from.
    #[test]
    fn a_gh_pr_checkout_pushes_to_the_fork_and_rebases_onto_upstream() {
        let (dir, ws, main, origin_tip) = cloned_with_topic();
        let repo = Repository::open(dir.path()).unwrap();
        let mut config = repo.config().unwrap();
        let fork = "https://example.invalid/fork.git";
        config.set_str("branch.topic.remote", fork).unwrap();
        config.set_str("branch.topic.pushremote", fork).unwrap();
        config
            .set_str("branch.topic.merge", "refs/heads/topic")
            .unwrap();
        upstream_moves(dir.path(), &main, origin_tip);

        // Not asked yet: a ceiling, flagged.
        let sync = ws.sync_status_of("topic").unwrap();
        assert!(sync.push_unknown, "{sync:?}");
        assert_eq!((sync.ahead, sync.new_branch), (1, false), "{sync:?}");
        assert_eq!(
            sync.base.as_deref(),
            Some(format!("origin/{main}").as_str())
        );
        assert_eq!(sync.behind, 1, "behind the base, not the fork: {sync:?}");
        assert_eq!(
            ws.rebase_target_of("topic").as_deref(),
            Some(format!("refs/remotes/origin/{main}").as_str())
        );

        // The fork has exactly this branch (the IDE asked): nothing to push.
        let topic = repo.head().unwrap().target().unwrap();
        let (_, ask, target) = ws.ask_push_tip_command("topic").unwrap();
        assert_eq!(
            &ask[ask.len() - 3..],
            ["ls-remote", fork, "refs/heads/topic"]
        );
        record_remote_tip(fork, "topic", &format!("{topic}\trefs/heads/topic\n"));
        assert!(ws.fetch_push_tip_command(&target).is_none(), "already here");
        let sync = ws.sync_status_of("topic").unwrap();
        assert_eq!(
            (sync.ahead, sync.push_unknown, sync.replaces.clone()),
            (0, false, None),
            "{sync:?}"
        );

        // The push goes to the fork by URL under the branch's name, and
        // leaves the configured upstream alone.
        let (_, args) = ws.push_branch_command("topic", &[]);
        assert_eq!(
            &args[args.len() - 4..],
            [
                "push",
                PUSH_SUBMODULES_CHECK,
                fork,
                "refs/heads/topic:refs/heads/topic"
            ]
        );
        // After a rebase the fork's tip is not in the branch: the push
        // replaces it, leased on that tip.
        record_remote_tip(fork, "topic", &format!("{origin_tip}\trefs/heads/topic\n"));
        let sync = ws.sync_status_of("topic").unwrap();
        assert_eq!(sync.replaces, None, "an ancestor is not replaced: {sync:?}");
        let (_, leased) =
            ws.push_branch_command_leased("topic", Some(&origin_tip.to_string()), &[]);
        assert!(
            leased.contains(&format!("--force-with-lease=refs/heads/topic:{origin_tip}")),
            "{leased:?}"
        );
    }

    /// An environment's peer pulls from Personal: the branch's upstream is
    /// `personal/<branch>`, read from the folder's copy of Personal's
    /// branches, its push still goes to `origin`, and Sync counts and
    /// rebases against Personal.
    #[test]
    fn an_environment_branch_pulls_from_personal_and_pushes_where_it_did() {
        let (folder, folder_ws) = temp_repo();
        std::fs::write(folder.path().join("a.txt"), "one\n").unwrap();
        folder_ws.stage(Path::new("a.txt")).unwrap();
        folder_ws.commit("first").unwrap();
        let main = folder_ws.branch_name().unwrap();
        let peer = tempfile::tempdir().unwrap();
        Repository::clone(folder.path().to_str().unwrap(), peer.path()).unwrap();
        let ws = GitWorkspace::discover(peer.path()).unwrap();
        // Personal commits: the folder's copy of its branch moves, the
        // folder's own branch does not.
        std::fs::write(folder.path().join("b.txt"), "personal's\n").unwrap();
        folder_ws.stage(Path::new("b.txt")).unwrap();
        let second = folder_ws.commit("in Personal").unwrap();
        let first = folder_ws.first_parent(second).unwrap().unwrap();
        folder_ws
            .set_ref(&format!("refs/taste/vm/{main}"), second)
            .unwrap();
        folder_ws
            .set_ref(&format!("refs/heads/{main}"), first)
            .unwrap();

        assert!(ws.track_personal(folder.path(), &main).unwrap());
        let sync = ws.sync_status_of(&main).unwrap();
        assert_eq!(
            sync.base.as_deref(),
            Some(format!("personal/{main}").as_str())
        );
        assert_eq!(sync.behind, 1, "{sync:?}");
        assert_eq!(
            ws.rebase_target_of(&main).as_deref(),
            Some(format!("refs/remotes/personal/{main}").as_str())
        );
        assert_eq!(ws.push_target(&main).remote, "origin");
        // Again: nothing changes, and a branch Personal lacks is left be.
        assert!(ws.track_personal(folder.path(), &main).unwrap());
        assert!(!ws.track_personal(folder.path(), "elsewhere").unwrap());
    }

    /// The named-remote fork setup git describes: upstream `origin/<main>`,
    /// push remote the fork. ↑ counts against the fork's tracking ref, ↓
    /// against upstream, and the push never rewrites the upstream.
    #[test]
    fn a_push_remote_apart_from_the_upstream_splits_the_counts() {
        let (dir, ws, main, origin_tip) = cloned_with_topic();
        let repo = Repository::open(dir.path()).unwrap();
        repo.remote("fork", "https://example.invalid/fork.git")
            .unwrap();
        let mut config = repo.config().unwrap();
        config.set_str("branch.topic.remote", "origin").unwrap();
        config
            .set_str("branch.topic.merge", &format!("refs/heads/{main}"))
            .unwrap();
        config.set_str("branch.topic.pushRemote", "fork").unwrap();
        upstream_moves(dir.path(), &main, origin_tip);

        let sync = ws.sync_status_of("topic").unwrap();
        assert_eq!(sync.upstream.as_deref(), Some("fork/topic"));
        assert_eq!(
            sync.base.as_deref(),
            Some(format!("origin/{main}").as_str())
        );
        assert_eq!(
            (sync.ahead, sync.behind, sync.new_branch),
            (1, 1, true),
            "{sync:?}"
        );
        let (_, args) = ws.push_branch_command("topic", &[]);
        assert_eq!(
            &args[args.len() - 4..],
            [
                "push",
                PUSH_SUBMODULES_CHECK,
                "fork",
                "refs/heads/topic:refs/heads/topic"
            ],
            "no --set-upstream over the base"
        );

        // Pushed once, then rebased onto upstream: the fork's copy is the
        // old one, which the next push replaces.
        let topic = repo.head().unwrap().target().unwrap();
        repo.reference("refs/remotes/fork/topic", topic, true, "pushed")
            .unwrap();
        let sync = ws.sync_status_of("topic").unwrap();
        assert_eq!((sync.ahead, sync.replaces.clone()), (0, None), "{sync:?}");
        let parent = repo.find_commit(topic).unwrap().parent_id(0).unwrap();
        repo.reference("refs/heads/topic-old", topic, true, "kept")
            .unwrap();
        let old = topic;
        repo.reference("refs/heads/topic", parent, true, "rewound")
            .unwrap();
        let sync = ws.sync_status_of("topic").unwrap();
        assert_eq!(sync.replaces, Some((old.to_string(), 1)), "{sync:?}");
    }

    /// `push.default` decides the name on the remote, as git's own push
    /// does: a branch made from `origin/main` under the default `simple`
    /// pushes under its own name, never into `main`.
    #[test]
    fn a_branch_made_from_main_does_not_push_into_main() {
        let (dir, ws, main, _) = cloned_with_topic();
        let repo = Repository::open(dir.path()).unwrap();
        let mut config = repo.config().unwrap();
        config.set_str("branch.topic.remote", "origin").unwrap();
        config
            .set_str("branch.topic.merge", &format!("refs/heads/{main}"))
            .unwrap();
        assert_eq!(ws.push_target("topic").branch, "topic");
        config.set_str("push.default", "upstream").unwrap();
        assert_eq!(ws.push_target("topic").branch, main);
    }

    /// The user's branch is the one they have out, unless the checkout is
    /// borrowed — an environment's branch, or no branch — and then it is
    /// the default branch, not whatever was checked out for a moment.
    #[test]
    fn the_users_branch_survives_a_borrowed_checkout() {
        let (dir, ws) = temp_repo();
        fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        ws.stage(Path::new("a.txt")).unwrap();
        ws.commit("base").unwrap();
        let base = ws.branch_name().unwrap();
        assert!(base == "main" || base == "master", "{base}");
        assert_eq!(ws.target_branch(), base);

        let head = ws.repo().unwrap().head().unwrap().peel_to_commit().unwrap();
        for name in ["agents/i-0001", "feature"] {
            ws.repo().unwrap().branch(name, &head, false).unwrap();
        }
        ws.repo()
            .unwrap()
            .set_head("refs/heads/agents/i-0001")
            .unwrap();
        assert_eq!(ws.target_branch(), base);
        ws.repo().unwrap().set_head_detached(head.id()).unwrap();
        assert_eq!(ws.target_branch(), base);
        // A branch of the user's own is theirs to work on.
        ws.repo().unwrap().set_head("refs/heads/feature").unwrap();
        assert_eq!(ws.target_branch(), "feature");
    }

    #[test]
    fn push_argv_carries_extra_refspecs_after_the_branch() {
        let (dir, ws) = temp_repo();
        fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        ws.stage(Path::new("a.txt")).unwrap();
        ws.commit("first").unwrap();
        let branch = ws.branch_name().unwrap();
        let wd = ws.workdir().display().to_string();

        // Every argv opens on the checkout and the project's author.
        let lead = |ws: &GitWorkspace, rest: &[&str]| -> Vec<String> {
            [
                vec!["-C".to_string(), wd.clone()],
                ws.identity_args(),
                rest.iter().map(|s| s.to_string()).collect(),
            ]
            .concat()
        };

        // No extras: byte-for-byte the push the user always got.
        assert_eq!(ws.push_command_with(&[]), ws.push_command());
        assert_eq!(
            ws.push_command(),
            ("git".into(), lead(&ws, &["push", PUSH_SUBMODULES]))
        );

        // With extras and no upstream: origin, this branch, extras last.
        let (program, args) = ws.push_command_with(&["refs/tags/v1:refs/tags/v1"]);
        assert_eq!(program, "git");
        assert_eq!(
            args,
            lead(
                &ws,
                &[
                    "push",
                    PUSH_SUBMODULES,
                    "origin",
                    &format!("HEAD:refs/heads/{branch}"),
                    "refs/tags/v1:refs/tags/v1",
                ]
            )
        );

        // With an upstream on a differently-named remote and branch, both
        // are honoured.
        {
            let repo = Repository::open(dir.path()).unwrap();
            repo.remote("hub", "https://example.invalid/repo.git")
                .unwrap();
            let mut config = repo.config().unwrap();
            config
                .set_str(&format!("branch.{branch}.remote"), "hub")
                .unwrap();
            config
                .set_str(&format!("branch.{branch}.merge"), "refs/heads/trunk")
                .unwrap();
        }
        let ws = GitWorkspace::discover(dir.path()).unwrap();
        let (_, args) = ws.push_command_with(&["refs/tags/v1:refs/tags/v1"]);
        // On the upstream's host, a submodule is pushed to in its scheme.
        let align = transport::align_args(Some("https://example.invalid/repo.git"));
        let at = lead(&ws, &[]).len();
        assert_eq!(args[at..at + align.len()], align);
        assert_eq!(
            [&args[..at], &args[at + align.len()..]].concat(),
            lead(
                &ws,
                &[
                    "push",
                    PUSH_SUBMODULES,
                    "hub",
                    "HEAD:refs/heads/trunk",
                    "refs/tags/v1:refs/tags/v1",
                ]
            )
        );
    }

    /// The user's push takes a submodule commit the branch records to the
    /// submodule's remote first: against real git, with local bare
    /// repositories for both remotes.
    /// Pull's plan, against real git: nothing to take, the remote ahead
    /// of a branch with nothing of its own, and both having moved; the
    /// click's fast-forward refuses the last rather than replay it.
    #[test]
    fn a_pull_fast_forwards_or_asks_for_a_rebase() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            (
                out.status.success(),
                String::from_utf8_lossy(&out.stderr).to_string(),
            )
        };
        let ok = |cwd: &Path, args: &[&str]| {
            let (success, stderr) = git(cwd, args);
            assert!(success, "git {args:?}: {stderr}");
        };
        ok(root, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        ok(root, &["clone", "-q", "remote.git", "theirs"]);
        let theirs = root.join("theirs");
        ok(&theirs, &["commit", "-q", "--allow-empty", "-m", "first"]);
        ok(&theirs, &["push", "-q", "origin", "HEAD:main"]);
        ok(root, &["clone", "-q", "remote.git", "mine"]);
        let mine = root.join("mine");
        let plan = || GitWorkspace::discover(&mine).unwrap().pull_plan_of("main");
        assert_eq!(plan(), Some(PullPlan::UpToDate));

        ok(&theirs, &["commit", "-q", "--allow-empty", "-m", "second"]);
        ok(&theirs, &["push", "-q", "origin", "HEAD:main"]);
        ok(&mine, &["fetch", "-q"]);
        assert_eq!(plan(), Some(PullPlan::FastForward { theirs: 1 }));
        let (_, args) = GitWorkspace::discover(&mine)
            .unwrap()
            .fast_forward_onto_command("refs/remotes/origin/main");
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        ok(&mine, &args);
        assert_eq!(plan(), Some(PullPlan::UpToDate));

        ok(&mine, &["commit", "-q", "--allow-empty", "-m", "mine"]);
        ok(&theirs, &["commit", "-q", "--allow-empty", "-m", "third"]);
        ok(&theirs, &["push", "-q", "origin", "HEAD:main"]);
        ok(&mine, &["fetch", "-q"]);
        assert_eq!(plan(), Some(PullPlan::Rebase { mine: 1, theirs: 1 }));
        let (success, _) = git(&mine, &args);
        assert!(
            !success,
            "a fast-forward never replays a commit of the branch's own"
        );
    }

    /// An empty commit is matched across a rebase by its message and
    /// author, having no patch to compare; and a merge someone else made on
    /// the branch's push target is not taken for the branch's own rewrite
    /// (review, 2026-10-20: a host's "Update branch" read as "nothing is
    /// lost", and a hold of Push would have replaced it).
    #[test]
    fn empty_commits_match_and_a_merge_there_is_someone_elses() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let write = |cwd: &Path, name: &str, text: &str| {
            std::fs::write(cwd.join(name), text).unwrap();
            git(cwd, &["add", name]);
        };
        git(root, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        git(root, &["clone", "-q", "remote.git", "mine"]);
        let mine = root.join("mine");
        git(&mine, &["commit", "-q", "--allow-empty", "-m", "base"]);
        git(&mine, &["push", "-q", "origin", "HEAD:main"]);
        git(&mine, &["switch", "-q", "-c", "topic"]);
        write(&mine, "deck.typ", "the deck\n");
        git(&mine, &["commit", "-q", "-m", "deck"]);
        git(&mine, &["commit", "-q", "--allow-empty", "-m", "ci: rerun"]);
        git(&mine, &["push", "-q", "-u", "origin", "topic"]);

        // Replayed, the empty commit with it, and a commit more.
        git(&mine, &["reset", "-q", "--hard", "main"]);
        write(&mine, "deck.typ", "the deck\n");
        git(&mine, &["commit", "-q", "-m", "deck, reworded"]);
        git(&mine, &["commit", "-q", "--allow-empty", "-m", "ci: rerun"]);
        write(&mine, "title.typ", "a title\n");
        git(&mine, &["commit", "-q", "-m", "title"]);
        let ws = GitWorkspace::discover(&mine).unwrap();
        assert_eq!(
            ws.pull_plan_of("topic"),
            Some(PullPlan::Rewritten {
                mine: 3,
                theirs: 2,
                whole: true
            })
        );

        // A second branch, pushed and then merged with main on both sides:
        // here by hand, there by someone else.
        git(&mine, &["switch", "-q", "-c", "other", "main"]);
        write(&mine, "other.md", "other\n");
        git(&mine, &["commit", "-q", "-m", "other"]);
        git(&mine, &["push", "-q", "-u", "origin", "other"]);
        git(&mine, &["switch", "-q", "main"]);
        write(&mine, "main.md", "main moves\n");
        git(&mine, &["commit", "-q", "-m", "main moves"]);
        git(&mine, &["push", "-q", "origin", "main"]);
        git(
            root,
            &["clone", "-q", "-b", "other", "remote.git", "theirs"],
        );
        let theirs = root.join("theirs");
        git(
            &theirs,
            &[
                "merge",
                "-q",
                "--no-ff",
                "-m",
                "update branch",
                "origin/main",
            ],
        );
        git(&theirs, &["push", "-q", "origin", "other"]);
        git(&mine, &["switch", "-q", "other"]);
        git(
            &mine,
            &["merge", "-q", "--no-ff", "-m", "merge main", "main"],
        );
        write(&mine, "more.md", "more\n");
        git(&mine, &["commit", "-q", "-m", "more"]);
        git(&mine, &["fetch", "-q"]);
        let ws = GitWorkspace::discover(&mine).unwrap();
        assert!(
            matches!(ws.pull_plan_of("other"), Some(PullPlan::Rebase { .. })),
            "{:?}",
            ws.pull_plan_of("other")
        );
    }

    /// Each sync count carries the commits it counts, newest first, so the
    /// header's cards can list what ↑ sends, what ↓ brings, and what ⇊
    /// would rebase onto: the same commits, as many as the number says.
    #[test]
    fn each_count_lists_the_commits_it_counts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Ada")
                .env("GIT_AUTHOR_EMAIL", "a@a")
                .env("GIT_COMMITTER_NAME", "Ada")
                .env("GIT_COMMITTER_EMAIL", "a@a")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let commit = |cwd: &Path, name: &str, message: &str| {
            std::fs::write(cwd.join(name), message).unwrap();
            git(cwd, &["add", name]);
            git(cwd, &["commit", "-q", "-m", message]);
        };
        git(root, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        git(root, &["clone", "-q", "remote.git", "mine"]);
        git(root, &["clone", "-q", "remote.git", "theirs"]);
        let (mine, theirs) = (root.join("mine"), root.join("theirs"));
        git(&mine, &["commit", "-q", "--allow-empty", "-m", "base"]);
        git(&mine, &["push", "-q", "origin", "HEAD:main"]);
        git(&mine, &["switch", "-q", "-c", "topic"]);
        commit(&mine, "a.txt", "first of mine");
        git(&mine, &["push", "-q", "-u", "origin", "topic"]);
        commit(&mine, "b.txt", "second of mine\n\nWith a body.");
        // Someone pushes to the branch, and to main.
        git(&theirs, &["fetch", "-q"]);
        git(&theirs, &["switch", "-q", "topic"]);
        commit(&theirs, "c.txt", "theirs on topic");
        git(&theirs, &["push", "-q", "origin", "topic"]);
        git(&theirs, &["switch", "-q", "main"]);
        commit(&theirs, "d.txt", "theirs on main");
        git(&theirs, &["push", "-q", "origin", "main"]);
        git(&mine, &["fetch", "-q"]);

        let ws = GitWorkspace::discover(&mine).unwrap();
        let sync = ws.sync_status_of("topic").unwrap();
        let summaries = |list: &CommitList| {
            list.commits
                .iter()
                .map(|c| c.summary.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(sync.own_ahead, 1, "{sync:?}");
        assert_eq!(summaries(&sync.sends), ["second of mine"]);
        assert_eq!(sync.sends.commits[0].body, "With a body.");
        assert_eq!(sync.sends.commits[0].author, "Ada");
        assert_eq!(sync.own_behind, 1, "{sync:?}");
        assert_eq!(summaries(&sync.incoming), ["theirs on topic"]);
        let canonical = sync.canonical.as_ref().unwrap();
        assert_eq!(canonical.new, 1, "{canonical:?}");
        assert_eq!(summaries(&canonical.incoming), ["theirs on main"]);
        assert_eq!(
            (sync.sends.more, sync.incoming.more, canonical.incoming.more),
            (0, 0, 0)
        );
    }

    /// A branch rebased onto a base whose new commit changed the lines
    /// around one of its own: that commit's patch is not the one pushed,
    /// but it is the same commit — its author, author time, and summary
    /// kept — so the push replaces it and drops nothing.
    #[test]
    fn a_commit_whose_patch_a_rebase_changed_is_not_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |cwd: &Path, args: &[&str], at: &str| {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .env("GIT_AUTHOR_DATE", at)
                .env("GIT_COMMITTER_DATE", at)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let lines = |changed: &[(usize, &str)]| {
            (1..=10)
                .map(|n| {
                    changed
                        .iter()
                        .find(|(at, _)| *at == n)
                        .map_or(format!("line {n}"), |(_, text)| text.to_string())
                })
                .collect::<Vec<_>>()
                .join("\n")
                + "\n"
        };
        git(
            root,
            &["init", "-q", "--bare", "-b", "main", "remote.git"],
            "1700000000 +0000",
        );
        git(
            root,
            &["clone", "-q", "remote.git", "mine"],
            "1700000000 +0000",
        );
        let mine = root.join("mine");
        std::fs::write(mine.join("f.txt"), lines(&[])).unwrap();
        git(&mine, &["add", "f.txt"], "1700000000 +0000");
        git(&mine, &["commit", "-q", "-m", "base"], "1700000000 +0000");
        git(
            &mine,
            &["push", "-q", "origin", "HEAD:main"],
            "1700000000 +0000",
        );
        git(&mine, &["switch", "-q", "-c", "topic"], "1700000000 +0000");
        std::fs::write(mine.join("f.txt"), lines(&[(5, "mine")])).unwrap();
        git(
            &mine,
            &["commit", "-q", "-am", "change line 5"],
            "1700000100 +0000",
        );
        git(
            &mine,
            &["push", "-q", "-u", "origin", "topic"],
            "1700000100 +0000",
        );
        // main changes line 3, inside the topic commit's context.
        git(&mine, &["switch", "-q", "main"], "1700000200 +0000");
        std::fs::write(mine.join("f.txt"), lines(&[(3, "main's")])).unwrap();
        git(
            &mine,
            &["commit", "-q", "-am", "change line 3"],
            "1700000200 +0000",
        );
        git(&mine, &["push", "-q", "origin", "main"], "1700000200 +0000");
        git(&mine, &["switch", "-q", "topic"], "1700000300 +0000");
        git(&mine, &["rebase", "-q", "main"], "1700000300 +0000");
        let ws = GitWorkspace::discover(&mine).unwrap();
        let sync = ws.sync_status_of("topic").unwrap();
        assert_eq!(sync.rewritten, Some(Carried::default()), "{sync:?}");
    }

    /// Whether a push over the remote's old copies loses anything is
    /// judged in aggregate, by content: two commits recut here as one,
    /// under another message, lose nothing; a change the remote has that
    /// was left out here is named by its file; a file both changed in the
    /// same lines, differently, is named as differing.
    #[test]
    fn what_a_rewrite_would_lose_is_judged_by_content_in_aggregate() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let write = |cwd: &Path, name: &str, text: &str| {
            std::fs::write(cwd.join(name), text).unwrap();
            git(cwd, &["add", name]);
        };
        git(root, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        git(root, &["clone", "-q", "remote.git", "mine"]);
        let mine = root.join("mine");
        write(&mine, "a.txt", "1\n2\n3\n");
        git(&mine, &["commit", "-q", "-m", "base"]);
        git(&mine, &["push", "-q", "origin", "HEAD:main"]);
        git(&mine, &["switch", "-q", "-c", "topic"]);
        write(&mine, "form.ts", "email first\n");
        git(&mine, &["commit", "-q", "-m", "forms: start with email"]);
        write(&mine, "page.md", "the form inside\n");
        git(&mine, &["commit", "-q", "-m", "blog: the form inside"]);
        git(&mine, &["push", "-q", "-u", "origin", "topic"]);

        // Recut: one commit, another message, the same work and more.
        git(&mine, &["reset", "-q", "--soft", "main"]);
        write(&mine, "extra.txt", "more\n");
        git(&mine, &["commit", "-q", "-m", "preview form, email first"]);
        let ws = GitWorkspace::discover(&mine).unwrap();
        let sync = ws.sync_status_of("topic").unwrap();
        assert_eq!(sync.rewritten, Some(Carried::default()), "{sync:?}");

        // Left out here: page.md's change is the remote's alone.
        git(&mine, &["rm", "-q", "--cached", "page.md"]);
        git(
            &mine,
            &["commit", "-q", "--amend", "-m", "preview form, email first"],
        );
        let ws = GitWorkspace::discover(&mine).unwrap();
        let carried = ws.sync_status_of("topic").unwrap().rewritten.unwrap();
        assert_eq!(carried.missing, ["page.md"]);
        assert!(carried.differing.is_empty(), "{carried:?}");
        // Its evidence: the diff that would bring the change back.
        assert_eq!(carried.details.len(), 1);
        assert!(!carried.details[0].differing);
        assert!(
            carried.details[0].detail.contains("+the form inside"),
            "{}",
            carried.details[0].detail
        );
        assert!(
            carried.details[0].detail.starts_with("@@"),
            "{}",
            carried.details[0].detail
        );

        // Changed differently here: form.ts says otherwise.
        write(&mine, "page.md", "the form inside\n");
        write(&mine, "form.ts", "password first\n");
        git(
            &mine,
            &[
                "commit",
                "-q",
                "--amend",
                "-m",
                "preview form, password first",
            ],
        );
        let ws = GitWorkspace::discover(&mine).unwrap();
        let carried = ws.sync_status_of("topic").unwrap().rewritten.unwrap();
        assert!(carried.missing.is_empty(), "{carried:?}");
        assert_eq!(carried.differing, ["form.ts"]);
        // Its evidence: both versions — made on both sides, so this
        // branch's against theirs, with no ancestor to mark a conflict by.
        let detail = &carried.details[0].detail;
        assert!(carried.details[0].differing);
        for part in ["Made on both sides", "-password first", "+email first"] {
            assert!(detail.contains(part), "{part}: {detail}");
        }
    }

    /// Whose the commits there are is said: a change by someone else that
    /// a rewrite here left out is named with its author, and the push
    /// target's commits by anyone other than this branch's authors are
    /// counted by author.
    #[test]
    fn someone_elses_work_there_is_named_by_author() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git_as = |who: &str, cwd: &Path, args: &[&str]| {
            let email = format!("{}@example.com", who.to_lowercase());
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", who)
                .env("GIT_AUTHOR_EMAIL", &email)
                .env("GIT_COMMITTER_NAME", who)
                .env("GIT_COMMITTER_EMAIL", &email)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let me = |cwd: &Path, args: &[&str]| git_as("Me", cwd, args);
        let alice = |cwd: &Path, args: &[&str]| git_as("Alice", cwd, args);
        me(root, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        me(root, &["clone", "-q", "remote.git", "mine"]);
        let mine = root.join("mine");
        me(&mine, &["config", "user.email", "me@example.com"]);
        std::fs::write(mine.join("a.txt"), "base\n").unwrap();
        me(&mine, &["add", "a.txt"]);
        me(&mine, &["commit", "-q", "-m", "base"]);
        me(&mine, &["push", "-q", "origin", "HEAD:main"]);
        me(&mine, &["switch", "-q", "-c", "topic"]);
        std::fs::write(mine.join("form.ts"), "mine\n").unwrap();
        me(&mine, &["add", "form.ts"]);
        me(&mine, &["commit", "-q", "-m", "form"]);
        me(&mine, &["push", "-q", "-u", "origin", "topic"]);
        // Alice adds to the branch; this branch catches up with her.
        me(root, &["clone", "-q", "-b", "topic", "remote.git", "alice"]);
        let theirs = root.join("alice");
        std::fs::write(theirs.join("page.md"), "alice's\n").unwrap();
        alice(&theirs, &["add", "page.md"]);
        alice(&theirs, &["commit", "-q", "-m", "page by alice"]);
        alice(&theirs, &["push", "-q", "origin", "topic"]);
        me(&mine, &["pull", "-q", "--ff-only"]);
        // And then is rewritten here without her change.
        me(&mine, &["reset", "-q", "--hard", "HEAD~1"]);
        me(&mine, &["commit", "-q", "--amend", "-m", "form, reworded"]);
        let ws = GitWorkspace::discover(&mine).unwrap();
        let sync = ws.sync_status_of("topic").unwrap();
        assert_eq!(
            sync.others_there,
            [("Alice <alice@example.com>".to_string(), 1)],
            "{sync:?}"
        );
        let carried = sync.rewritten.clone().unwrap();
        assert_eq!(carried.missing, ["page.md"]);
        assert_eq!(
            carried.details[0].changed_by,
            [("page by alice".to_string(), "Alice".to_string(), true)]
        );
    }

    /// A branch that took the remote's tip in a merge and was then
    /// rewritten from its root with a file taken out of every commit, as
    /// `sb` was (2026-10-22): no history in common, no patch that matches,
    /// and the branch never pointed at the remote's tip — but had it, in
    /// the merge. Its own rewrite: nothing to pull, a push that replaces,
    /// and the file taken out what that push loses.
    #[test]
    fn a_branch_rewritten_from_its_root_after_a_merge_is_pushed_over() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let write = |cwd: &Path, name: &str, text: &str| {
            std::fs::write(cwd.join(name), text).unwrap();
            git(cwd, &["add", name]);
        };
        git(root, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        git(root, &["clone", "-q", "remote.git", "server"]);
        let server = root.join("server");
        write(&server, "app.php", "v1\n");
        write(&server, "pii.log", "card numbers\n");
        git(&server, &["commit", "-q", "-m", "import"]);
        git(&server, &["push", "-q", "origin", "HEAD:main"]);
        git(root, &["clone", "-q", "remote.git", "mine"]);
        let mine = root.join("mine");
        write(&mine, "devcontainer.json", "{}\n");
        git(&mine, &["commit", "-q", "-m", "devcontainer"]);
        write(&server, "app.php", "v2\n");
        git(&server, &["commit", "-q", "-m", "cutoff"]);
        git(&server, &["push", "-q", "origin", "HEAD:main"]);
        git(
            &mine,
            &["pull", "-q", "--no-rebase", "--no-edit", "origin", "main"],
        );

        // Rewritten from the root, the log out of every commit.
        git(&mine, &["switch", "-q", "--orphan", "clean"]);
        write(&mine, "app.php", "v1\n");
        git(&mine, &["commit", "-q", "-m", "import"]);
        write(&mine, "devcontainer.json", "{}\n");
        git(&mine, &["commit", "-q", "-m", "devcontainer"]);
        write(&mine, "app.php", "v2\n");
        git(&mine, &["commit", "-q", "-m", "cutoff"]);
        git(&mine, &["switch", "-q", "main"]);
        git(&mine, &["reset", "-q", "--hard", "clean"]);

        let ws = GitWorkspace::discover(&mine).unwrap();
        let sync = ws.sync_status_of("main").unwrap();
        assert_eq!(
            (sync.ahead, sync.behind, sync.own_behind),
            (3, 0, 0),
            "{sync:?}"
        );
        assert!(sync.replaces.is_some(), "{sync:?}");
        let carried = sync.rewritten.expect("its own rewrite");
        assert!(!carried.whole(), "{carried:?}");
    }

    /// A branch pushed, then rewritten here — its first commit reworded,
    /// the rest replayed, as the agent did to `datum-call` (2026-10-19) —
    /// diverges from its push target only by its own old copies. Nothing
    /// to pull, and the push replaces them; a rebase onto them would
    /// replay the branch onto itself. Someone else's commit on top of the
    /// old copies is not a rewrite: that one is for a rebase to take.
    #[test]
    fn a_branch_rewritten_here_is_pushed_over_not_pulled() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let write = |cwd: &Path, name: &str, text: &str| {
            std::fs::write(cwd.join(name), text).unwrap();
            git(cwd, &["add", name]);
        };
        git(root, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        git(root, &["clone", "-q", "remote.git", "mine"]);
        let mine = root.join("mine");
        git(&mine, &["commit", "-q", "--allow-empty", "-m", "base"]);
        git(&mine, &["push", "-q", "origin", "HEAD:main"]);
        git(&mine, &["switch", "-q", "-c", "topic"]);
        write(&mine, "deck.typ", "the deck\n");
        git(&mine, &["commit", "-q", "-m", "deck for the 21st"]);
        write(&mine, "STYLE.md", "names\n");
        git(&mine, &["commit", "-q", "-m", "style"]);
        git(&mine, &["push", "-q", "-u", "origin", "topic"]);
        let pushed = git(&mine, &["rev-parse", "HEAD"]);

        // Reworded and replayed, and a commit more on top.
        git(&mine, &["reset", "-q", "--hard", "main"]);
        write(&mine, "deck.typ", "the deck\n");
        git(&mine, &["commit", "-q", "-m", "deck for the 20th"]);
        write(&mine, "STYLE.md", "names\n");
        git(&mine, &["commit", "-q", "-m", "style"]);
        write(&mine, "title.typ", "a title\n");
        git(&mine, &["commit", "-q", "-m", "title"]);
        let ws = GitWorkspace::discover(&mine).unwrap();
        assert_eq!(
            ws.pull_plan_of("topic"),
            Some(PullPlan::Rewritten {
                mine: 3,
                theirs: 2,
                whole: true
            })
        );
        let sync = ws.sync_status_of("topic").unwrap();
        assert_eq!(
            (
                sync.ahead,
                sync.behind,
                sync.rewritten.clone(),
                sync.replaces.clone()
            ),
            (3, 0, Some(Carried::default()), Some((pushed.clone(), 2))),
            "{sync:?}"
        );

        // A commit dropped as well: its change is gone, but the remote's
        // tip is one this branch held, so it is still this branch's own,
        // and the push says it drops one.
        git(&mine, &["reset", "-q", "--hard", "HEAD~2"]);
        write(&mine, "title.typ", "a title\n");
        git(&mine, &["commit", "-q", "-m", "title"]);
        let ws = GitWorkspace::discover(&mine).unwrap();
        assert_eq!(
            ws.pull_plan_of("topic"),
            Some(PullPlan::Rewritten {
                mine: 2,
                theirs: 2,
                whole: false
            })
        );

        // Someone else pushes on top of the old copies: their commit is
        // nothing this branch has, and the tip is not one it held.
        git(
            root,
            &["clone", "-q", "-b", "topic", "remote.git", "theirs"],
        );
        let theirs = root.join("theirs");
        write(&theirs, "notes.md", "theirs\n");
        git(&theirs, &["commit", "-q", "-m", "their note"]);
        git(&theirs, &["push", "-q", "origin", "topic"]);
        git(&mine, &["fetch", "-q"]);
        let ws = GitWorkspace::discover(&mine).unwrap();
        assert_eq!(
            ws.pull_plan_of("topic"),
            Some(PullPlan::Rebase { mine: 2, theirs: 3 })
        );
        let sync = ws.sync_status_of("topic").unwrap();
        assert_eq!((sync.behind, sync.rewritten.clone()), (3, None), "{sync:?}");
    }

    /// A pull request's branch against the branch it goes into: ⇊ counts
    /// the changes there it does not have, by change, so a branch rebased
    /// onto it reads nothing new; ↑ counts its own commits, not the ones a
    /// rebase brought along from there; and the default branch itself has
    /// no ⇊, its own copy being Pull's.
    #[test]
    fn a_pull_requests_branch_counts_against_the_default_branch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let write = |cwd: &Path, name: &str, text: &str| {
            std::fs::write(cwd.join(name), text).unwrap();
            git(cwd, &["add", name]);
        };
        git(root, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        git(root, &["clone", "-q", "remote.git", "mine"]);
        let mine = root.join("mine");
        write(&mine, "README.md", "base\n");
        git(&mine, &["commit", "-q", "-m", "base"]);
        git(&mine, &["push", "-q", "origin", "HEAD:main"]);
        git(&mine, &["switch", "-q", "-c", "topic"]);
        write(&mine, "deck.typ", "the deck\n");
        git(&mine, &["commit", "-q", "-m", "deck"]);
        git(&mine, &["push", "-q", "-u", "origin", "topic"]);

        // Someone merges two changes into main.
        git(root, &["clone", "-q", "remote.git", "theirs"]);
        let theirs = root.join("theirs");
        write(&theirs, "a.md", "a\n");
        git(&theirs, &["commit", "-q", "-m", "a"]);
        write(&theirs, "b.md", "b\n");
        git(&theirs, &["commit", "-q", "-m", "b"]);
        git(&theirs, &["push", "-q", "origin", "main"]);
        git(&mine, &["fetch", "-q"]);

        let ws = GitWorkspace::discover(&mine).unwrap();
        let canonical = ws.canonical_of("topic").unwrap();
        assert_eq!(
            (canonical.name.as_str(), canonical.new, canonical.own),
            ("origin/main", 2, 1)
        );
        assert_eq!(
            ws.pull_plan_onto("topic", &canonical.full, false),
            Some(PullPlan::Rebase { mine: 1, theirs: 2 })
        );
        assert_eq!(ws.canonical_of("main"), None, "main's own copy is Pull's");
        assert!(ws.sync_status_of("main").unwrap().on_canonical);
        assert!(!ws.sync_status_of("topic").unwrap().on_canonical);

        git(&mine, &["rebase", "-q", "origin/main"]);
        let ws = GitWorkspace::discover(&mine).unwrap();
        let sync = ws.sync_status_of("topic").unwrap();
        let canonical = sync.canonical.clone().unwrap();
        assert_eq!((canonical.new, canonical.own), (0, 1), "{sync:?}");
        assert_eq!(
            (
                sync.ahead,
                sync.own_ahead,
                sync.own_behind,
                sync.rewritten.clone()
            ),
            (3, 1, 0, Some(Carried::default())),
            "the push sends main's two and the branch's one, which is all a \
             pull request shows; the old copy on origin/topic is its own: {sync:?}"
        );
    }

    /// What Personal's checkout is given of the folder's config: remotes'
    /// URLs and fetch rules and branches' upstreams, a token in a URL left
    /// out, and nothing else.
    #[test]
    fn the_tracking_config_is_the_remotes_and_upstreams_and_no_secret() {
        let (dir, ws) = temp_repo();
        let repo = Repository::open(dir.path()).unwrap();
        repo.remote("origin", "https://someone:ghp_secret@github.com/o/r.git")
            .unwrap();
        let mut config = repo.config().unwrap();
        config.set_str("branch.topic.remote", "origin").unwrap();
        config
            .set_str("branch.topic.merge", "refs/heads/topic")
            .unwrap();
        config
            .set_str("remote.origin.pushurl", "https://x:y@github.com/o/r.git")
            .unwrap();
        config.set_str("user.name", "Someone").unwrap();
        // A branch whose push remote is a URL, as `gh pr checkout` writes.
        config
            .set_str(
                "branch.pr.pushremote",
                "https://tok:ghp_secret@github.com/f/r.git",
            )
            .unwrap();
        let got = ws.tracking_config();
        assert!(got.contains(&(
            "branch.pr.pushremote".into(),
            "https://github.com/f/r.git".into()
        )));
        assert!(got.contains(&(
            "remote.origin.url".into(),
            "https://github.com/o/r.git".into()
        )));
        assert!(got.contains(&(
            "remote.origin.fetch".into(),
            "+refs/heads/*:refs/remotes/origin/*".into()
        )));
        assert!(got.contains(&("branch.topic.merge".into(), "refs/heads/topic".into())));
        assert!(!got
            .iter()
            .any(|(k, v)| k.contains("pushurl") || v.contains("secret")));
        assert!(!got.iter().any(|(k, _)| k == "user.name"));
        assert_eq!(
            without_secret("git@github.com:o/r.git"),
            "git@github.com:o/r.git"
        );
        assert_eq!(
            without_secret("ssh://git@github.com/o/r.git"),
            "ssh://git@github.com/o/r.git"
        );
        assert!(is_tracking_key("branch.feature/x.pushremote"));
        assert!(!is_tracking_key("remote.origin.pushurl"));
    }

    #[test]
    fn a_push_takes_the_submodule_commit_it_records_along() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "protocol.file.allow")
                .env("GIT_CONFIG_VALUE_0", "always")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        // The template and its remote.
        git(root, &["init", "-q", "--bare", "-b", "main", "tpl.git"]);
        git(root, &["clone", "-q", "tpl.git", "tpl-work"]);
        fs::write(root.join("tpl-work/a"), "1").unwrap();
        git(&root.join("tpl-work"), &["add", "-A"]);
        git(&root.join("tpl-work"), &["commit", "-q", "-m", "one"]);
        git(
            &root.join("tpl-work"),
            &["push", "-q", "origin", "HEAD:main"],
        );
        // The deck, its remote, and the template as its submodule.
        git(root, &["init", "-q", "--bare", "-b", "main", "deck.git"]);
        git(root, &["clone", "-q", "deck.git", "deck"]);
        let deck = root.join("deck");
        let tpl_url = root.join("tpl.git").display().to_string();
        git(&deck, &["submodule", "add", "-q", &tpl_url, "tpl"]);
        git(&deck, &["commit", "-q", "-m", "add the template"]);
        git(&deck, &["push", "-q", "-u", "origin", "HEAD:main"]);
        // A commit in the submodule, recorded in the deck, pushed by the
        // IDE's push of the deck alone.
        fs::write(deck.join("tpl/a"), "2").unwrap();
        git(&deck.join("tpl"), &["commit", "-q", "-am", "two"]);
        let recorded = git(&deck.join("tpl"), &["rev-parse", "HEAD"]);
        git(&deck, &["add", "tpl"]);
        git(&deck, &["commit", "-q", "-m", "record two"]);
        let ws = GitWorkspace::discover(&deck).unwrap();
        let (program, args) = ws.push_command();
        let out = std::process::Command::new(program)
            .args(&args)
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "protocol.file.allow")
            .env("GIT_CONFIG_VALUE_0", "always")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            git(&root.join("tpl.git"), &["rev-parse", "main"]),
            recorded,
            "the submodule's commit reached its remote"
        );
    }

    /// A branch's push whose submodule commit is on a branch of another
    /// name: git's on-demand handed the parent's refspec to the submodule,
    /// which had no such branch, and refused the push (2026-10-20). The
    /// submodule's own branch goes first, upstream set; the branch after,
    /// checked; and a commit on no branch is refused by name.
    #[test]
    fn a_branch_push_takes_its_submodule_branch_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let run = |cwd: &Path, program: &str, args: &[String]| {
            std::process::Command::new(program)
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "protocol.file.allow")
                .env("GIT_CONFIG_VALUE_0", "always")
                .output()
                .unwrap()
        };
        let git = |cwd: &Path, args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let out = run(cwd, "git", &args);
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(root, &["init", "-q", "--bare", "-b", "main", "tpl.git"]);
        git(root, &["clone", "-q", "tpl.git", "tpl-work"]);
        git(
            &root.join("tpl-work"),
            &["commit", "-q", "--allow-empty", "-m", "one"],
        );
        git(
            &root.join("tpl-work"),
            &["push", "-q", "origin", "HEAD:main"],
        );
        git(root, &["init", "-q", "--bare", "-b", "main", "deck.git"]);
        git(root, &["clone", "-q", "deck.git", "deck"]);
        let deck = root.join("deck");
        let tpl_url = root.join("tpl.git").display().to_string();
        git(&deck, &["submodule", "add", "-q", &tpl_url, "tpl"]);
        git(&deck, &["commit", "-q", "-m", "add the template"]);
        git(&deck, &["push", "-q", "-u", "origin", "HEAD:main"]);
        // The deck on its own branch, the template on another.
        git(&deck, &["switch", "-q", "-c", "intel"]);
        let tpl = deck.join("tpl");
        git(&tpl, &["switch", "-q", "-c", "release-stages"]);
        git(&tpl, &["commit", "-q", "--allow-empty", "-m", "badges"]);
        let recorded = git(&tpl, &["rev-parse", "HEAD"]);
        git(&deck, &["add", "tpl"]);
        git(&deck, &["commit", "-q", "-m", "take the badges"]);

        let ws = GitWorkspace::discover(&deck).unwrap();
        let pushes = ws.submodule_pushes("intel").unwrap();
        assert_eq!(pushes.len(), 1, "{pushes:?}");
        assert_eq!(pushes[0].branch, "release-stages");
        assert_eq!(pushes[0].commits, 1, "the one commit the remote lacks");
        // What a pull of the branch from main's side would move, and what
        // main's own commits would not.
        assert_eq!(
            ws.submodule_moves("refs/heads/main", "refs/heads/intel"),
            [PathBuf::from("tpl")]
        );
        assert!(ws
            .submodule_moves("refs/heads/intel", "refs/heads/main")
            .is_empty());
        for push in &pushes {
            let out = run(&deck, &push.program, &push.args);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let (program, args) = ws.push_branch_command("intel", &[]);
        let out = run(&deck, &program, &args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            git(&root.join("tpl.git"), &["rev-parse", "release-stages"]),
            recorded
        );
        assert!(
            ws.submodule_pushes("intel").unwrap().is_empty(),
            "once pushed, nothing more to push"
        );

        // A commit no branch holds: refused, by name.
        git(&tpl, &["switch", "-q", "--detach"]);
        git(&tpl, &["commit", "-q", "--allow-empty", "-m", "loose"]);
        git(&deck, &["add", "tpl"]);
        git(&deck, &["commit", "-q", "-m", "take the loose one"]);
        let refused = ws.submodule_pushes("intel").unwrap_err();
        assert!(
            refused.contains("tpl") && refused.contains("none of its branches"),
            "{refused}"
        );
    }

    #[test]
    fn unstage_on_unborn_branch() {
        for format in cli::fixtures::FORMATS {
            let (dir, ws) = temp_repo_in(format);
            fs::write(dir.path().join("a.txt"), "x").unwrap();
            ws.stage(Path::new("a.txt")).unwrap();
            assert!(ws.has_staged_changes().unwrap());
            ws.unstage(Path::new("a.txt")).unwrap();
            assert_eq!(
                ws.status().unwrap()[Path::new("a.txt")],
                FileState::Untracked
            );
        }
    }
}
