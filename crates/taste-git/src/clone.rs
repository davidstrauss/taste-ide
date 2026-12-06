//! Local clone plumbing for environments — host-side, through the host's
//! `git` as [`crate::cli`] runs it.
//!
//! Two operations, both between repositories only the IDE can see as a
//! pair: making an environment's clone of the main checkout, and asking
//! what work in a clone has *not* made it back.
//!
//! What runs is constrained, not merely what is asked: no repository's
//! hooks, fsmonitor, or filters run, and nothing of the machine's config is
//! read ([`crate::cli`]), so cloning from or reading a repository whose
//! `.git` a container could write — which every environment's clone is —
//! executes none of its code. libgit2 held that line until 2026-12-06,
//! and read SHA-1 only (docs/spikes/git-cli.md).

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::cli;

/// The repository at exactly `path` — its working tree's top, or a
/// repository directory itself — and never one above it, which is what
/// `git -C` finds from a folder inside one: discovery stops at `path`'s
/// parent (`GIT_CEILING_DIRECTORIES`), and the top git names is checked
/// to be `path`. Refused for anything else, as libgit2's `open` refused it,
/// since the callers delete a working tree's files or read a clone's
/// branches on the strength of the answer.
pub(crate) fn open_exactly(path: &Path) -> Result<cli::Git> {
    let path = path
        .canonicalize()
        .with_context(|| format!("resolving {}", path.display()))?;
    let mut git = cli::Git::exactly(&path, None);
    if let Some(parent) = path.parent() {
        git = git.env("GIT_CEILING_DIRECTORIES", &parent.to_string_lossy());
    }
    let out = git
        .run(&["rev-parse", "--is-bare-repository", "--absolute-git-dir"])
        .with_context(|| format!("{} is not a repository", path.display()))?;
    let text = String::from_utf8_lossy(&out);
    let mut lines = text.lines();
    let bare = lines.next() == Some("true");
    let git_dir = PathBuf::from(lines.next().unwrap_or_default());
    // A working tree's top has its repository beneath it, as `.git` (a
    // directory, or a file naming one elsewhere); a repository directory
    // is its own. Anything else is a folder inside a working tree, which
    // the ceiling already refuses — checked again because a ceiling is a
    // setting and this is a guarantee.
    let top = if bare || git_dir == path {
        git_dir.clone()
    } else {
        let top = git
            .text(&["rev-parse", "--show-toplevel"])
            .with_context(|| format!("{} has no working tree", path.display()))?;
        PathBuf::from(top)
    };
    if top != path {
        bail!(
            "{} is inside the repository at {}, not one of its own",
            path.display(),
            top.display()
        );
    }
    Ok(git)
}

/// How far back to walk a branch before giving up on precision. A clone
/// with more than this many commits ahead of the main checkout is
/// pathological; the report says "at least N" rather than walking forever
/// while a user waits on a confirmation dialog.
const WALK_CAP: usize = 1000;

/// Commits reachable from the main checkout's refs, capped. Large enough
/// for any repository whose history a person is working in, bounded so a
/// monorepo cannot turn "delete this environment" into a minute of CPU.
const PUBLISHED_CAP: usize = 200_000;

/// One branch of an environment's clone holding commits the main checkout
/// has never seen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpublishedBranch {
    pub branch: String,
    /// Short id of the branch tip.
    pub tip: String,
    /// How many commits are unreachable from the main checkout's refs.
    /// Saturates at [`WALK_CAP`] (reported honestly by `truncated`).
    pub commits: usize,
    pub truncated: bool,
    /// Subject line of the newest unpublished commit — enough for a user to
    /// recognise the work in a confirmation dialog.
    pub summary: String,
}

/// Clone a local repository into `dest`.
///
/// `source` is a path, not a URL: the two repositories live on the same
/// host and the clone's `origin` deliberately points at a host path that
/// no container has mounted, so fetch and push from inside an environment
/// simply fail. The IDE is the only thing that can move refs between them.
///
/// **No hardlinks, and this is a boundary requirement rather than a
/// preference.** A local clone's default is to hardlink the whole of
/// `.git/objects` — `git clone --local` does it, as libgit2 did, and it is
/// normally free. Here it is not free, because every environment's clone is
/// bind-mounted into a container with `:Z`, and `:Z` means *relabel this
/// tree with a private SELinux MCS category*. A label is a property of the
/// inode, so relabelling a hardlink relabels the file at the other end of
/// it: one container starting rewrote the security label on the object
/// store of every other clone AND on the user's own checkout under their
/// home directory. Every git command in every other environment then failed
/// with `fatal: bad object HEAD`, because those containers hold a different
/// category pair and SELinux denied them the read.
///
/// Two lines of CLAUDE.md meet in that sentence. "Nothing an agent or a
/// container runs reaches the user's home" — a container's mount option was
/// rewriting metadata on files in `~`, through inodes nobody meant to
/// share. And "the boundary is the host, not the agent": the fix is to stop
/// the sharing, not to drop `:Z`, because the private label is what keeps
/// one environment's checkout out of another container's reach.
///
/// So: `git clone --local --no-hardlinks`, which still bypasses the
/// git-aware transport for the objects (no negotiation, no packing over a
/// path on the same disk) and copies them instead of linking them. The
/// cost is one object store per environment on disk, which is the honest
/// price of an environment being a separate world; the cost of the
/// alternative was every environment but the newest being unable to run
/// git at all.
///
/// [`unshare_inodes`] then holds the postcondition whatever git did, and
/// is what repairs the clones that were made before this was known.
pub fn clone_local(source: &Path, dest: &Path) -> Result<()> {
    if dest.exists() {
        bail!("{} already exists", dest.display());
    }
    let parent = match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    std::fs::create_dir_all(&parent).with_context(|| format!("creating {}", parent.display()))?;
    // Absolute, because the clone runs from the parent rather than from
    // wherever this process happens to be.
    let parent = parent
        .canonicalize()
        .with_context(|| format!("resolving {}", parent.display()))?;
    let dest = parent.join(
        dest.file_name()
            .context("a clone's destination needs a name")?,
    );
    let source = source
        .canonicalize()
        .with_context(|| format!("resolving {}", source.display()))?;
    // A folder the IDE tracks privately is cloned from that repository.
    let in_a_repository = cli::Git::exactly(&source, None)
        .run(&["rev-parse", "--git-dir"])
        .is_ok();
    let source = match in_a_repository {
        true => source,
        false => crate::private::find_private(&source).unwrap_or(source),
    };
    let source_arg = source.to_string_lossy();
    let dest_arg = dest.to_string_lossy();
    cli::Git::exactly(&parent, None)
        .run(&[
            "clone",
            "--quiet",
            "--local",
            "--no-hardlinks",
            "--",
            &source_arg,
            &dest_arg,
        ])
        .with_context(|| format!("cloning {} into {}", source.display(), dest.display()))?;
    // Belt and braces, and cheap: a walk that finds nothing to do costs one
    // `stat` per file in `.git`. The guarantee this function makes is
    // "shares no inode with anything", and a guarantee that rests on one
    // flag of one git version being honoured is not one.
    unshare_inodes(&dest).with_context(|| format!("unsharing {}", dest.display()))?;
    Ok(())
}

/// The branch a peer's HEAD is parked on, unborn: no branch is checked
/// out, so a fetch may update any `refs/heads/*` without git refusing to
/// move the current one.
pub const PEER_HEAD_BRANCH: &str = "taste-peer";

/// Make a repository refs-only: remove its working tree (everything but
/// `.git`) and park HEAD on an unborn branch.
///
/// A **peer** — the host-side repository for a checkout that lives in a
/// VM — holds refs and objects and nothing else. Its working tree would be
/// a stale copy nobody reads that costs a checkout's worth of disk, and a
/// checked-out branch would make `git fetch` refuse to update it. So the
/// tree goes and HEAD points at a branch that does not exist, which git
/// treats as "nothing is checked out". `GitWorkspace::discover` still
/// works — the directory is there and is a repository — and `status` on it
/// is empty, which is the honest answer about a working copy that is
/// somewhere else.
pub fn strip_worktree(repo: &Path) -> Result<()> {
    let git = open_exactly(repo).with_context(|| format!("opening {}", repo.display()))?;
    // Only a working tree's top, whose repository is beneath it: every
    // entry but `.git` is deleted below, so a repository directory — a
    // bare one, or one kept apart from its working tree — must never be
    // taken for one.
    let top = git.text(&["rev-parse", "--show-toplevel"]).ok();
    let repo = repo
        .canonicalize()
        .with_context(|| format!("resolving {}", repo.display()))?;
    if top.as_deref().map(Path::new) != Some(repo.as_path()) {
        bail!(
            "{} is bare, or not the top of a working tree; a peer is a repository with \
             an empty working tree",
            repo.display()
        );
    }
    let repo = repo.as_path();
    for entry in std::fs::read_dir(repo).with_context(|| format!("reading {}", repo.display()))? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        }
        .with_context(|| format!("removing {}", path.display()))?;
    }
    git.run(&[
        "symbolic-ref",
        "HEAD",
        &format!("refs/heads/{PEER_HEAD_BRANCH}"),
    ])
    .context("parking HEAD on the peer's unborn branch")?;
    // The index too: it still lists the files that were just removed, and
    // against an unborn HEAD every one of them would read as a staged
    // addition and a working-tree deletion — a "dirty" peer with nothing
    // in it.
    git.run(&["read-tree", "--empty"])
        .context("emptying the peer's index")?;
    Ok(())
}

/// Give a repository its own copy of every file in `.git` that some other
/// directory entry also points at. Returns how many it had to break.
///
/// The reason is [`clone_local`]'s: a hardlinked object store means one
/// inode, one SELinux label, and a `:Z` bind mount of any one of the
/// sharers relabels it for all of them. This is the repair for the clones
/// that already exist — a fixed `clone_local` does nothing for the five
/// environments already on disk when it ships — and it is idempotent, so it
/// can simply run at startup: after the first pass every `st_nlink` is 1
/// and the walk copies nothing.
///
/// Only `.git`. The working tree is written by the checkout, file by file,
/// and shares nothing; the object store is the only part a local clone
/// links. Git itself never hardlinks within one repository, so `st_nlink >
/// 1` under here means exactly one thing: another repository is holding the
/// same file.
///
/// The copy goes to a temporary name beside the original and is then
/// renamed over it, so the file is never absent and never half-written, and
/// a container that has the old inode mmapped keeps reading identical
/// bytes. Permissions come with it, which matters: a pack file is 0444, and
/// git checks.
pub fn unshare_inodes(repo: &Path) -> Result<usize> {
    let git_dir = repo.join(".git");
    // A bare repository, or a worktree whose `.git` is a file pointing
    // elsewhere: neither is what an environment clone is, and guessing is
    // worse than doing nothing.
    if !git_dir.is_dir() {
        return Ok(0);
    }
    let mut broken = 0;
    let mut stack = vec![git_dir];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            // A directory that vanished under us — git maintenance moving
            // its own temporaries — is not this pass's business.
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // `symlink_metadata`: a symlink's own inode is never shared in
            // the way that matters, and following one could walk out of the
            // repository entirely.
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() && meta.nlink() > 1 {
                unshare_one(&path).with_context(|| format!("unsharing {}", path.display()))?;
                broken += 1;
            }
        }
    }
    Ok(broken)
}

/// Replace one file with a private copy of itself, atomically.
fn unshare_one(path: &Path) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    // In the same directory, so the rename is on one filesystem, and named
    // so a crash leaves something recognisable rather than a mystery.
    let temp: PathBuf = dir.join(format!(".taste-unshare.{name}"));
    std::fs::copy(path, &temp)?;
    std::fs::rename(&temp, path)?;
    Ok(())
}

/// Which branches of `clone` hold commits not reachable from any ref of
/// `main`.
///
/// This is the question that has to be answered before an environment is
/// destroyed: the clone may hold the only copy of an agent's unreviewed
/// work, and `env_remove` deleting it silently would be data loss dressed
/// up as cleanup.
///
/// Reachability is computed against *every* ref of the main checkout —
/// branches, tags, remote-tracking refs, and the `agents/*` branches
/// publish creates — so anything the user could still get at counts as
/// published.
pub fn unpublished_work(clone: &Path, main: &Path) -> Result<Vec<UnpublishedBranch>> {
    let clone_git =
        open_exactly(clone).with_context(|| format!("opening clone {}", clone.display()))?;
    let main_git =
        open_exactly(main).with_context(|| format!("opening main checkout {}", main.display()))?;

    let published = reachable_from_refs(&main_git)?;

    // Each branch's tip and subject line in one listing; a branch that
    // names something other than a commit is no one's work.
    let listing = clone_git.run(&[
        "for-each-ref",
        "--format=%(objectname)%00%(objecttype)%00%(refname)%00%(contents:subject)",
        "refs/heads/",
    ])?;
    let mut out = Vec::new();
    for line in listing.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let fields: Vec<String> = line
            .split(|b| *b == 0)
            .map(|field| String::from_utf8_lossy(field).into_owned())
            .collect();
        let [tip, kind, refname, summary] = fields.as_slice() else {
            continue;
        };
        let Some(name) = refname.strip_prefix("refs/heads/") else {
            continue;
        };
        if kind != "commit" || published.contains(tip.as_str()) {
            continue; // fully published — the common case
        }

        // Children before parents, newest first among the rest: what
        // `--date-order` walks, as libgit2's topological-and-time sort did.
        let cap = format!("--max-count={WALK_CAP}");
        let walk = clone_git.text(&["rev-list", "--date-order", &cap, tip.as_str(), "--"])?;
        let mut commits = 0usize;
        let mut truncated = false;
        for oid in walk.lines() {
            if published.contains(oid) {
                // Topological order: reaching a published commit means the
                // rest of this line is published too.
                break;
            }
            commits += 1;
            if commits >= WALK_CAP {
                truncated = true;
                break;
            }
        }
        if commits == 0 {
            continue;
        }
        out.push(UnpublishedBranch {
            branch: name.to_string(),
            tip: tip.chars().take(8).collect(),
            commits,
            truncated,
            summary: summary.clone(),
        });
    }
    out.sort_by(|a, b| a.branch.cmp(&b.branch));
    Ok(out)
}

/// Every commit reachable from any reference of the repository `git` is
/// aimed at, capped, as the hex git prints. In git's own order, newest
/// first, which streams: a set needs no order, and a topological one would
/// walk the whole history before the cap could stop it.
fn reachable_from_refs(git: &cli::Git) -> Result<HashSet<String>> {
    let cap = format!("--max-count={PUBLISHED_CAP}");
    Ok(git
        .text(&["rev-list", "--all", &cap])?
        .lines()
        .map(str::to_string)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::fixtures::FORMATS;
    use crate::cli::Git;

    /// The command, aimed at `dir`, committing as a test author.
    fn git_in(dir: &Path) -> Git {
        Git::exactly(dir, None).author("Test", "test@example.invalid")
    }

    fn rev(dir: &Path, spec: &str) -> Option<String> {
        git_in(dir)
            .text(&["rev-parse", "--verify", "-q", spec])
            .ok()
    }

    /// `name` written and committed on whatever is checked out.
    fn commit(dir: &Path, name: &str) -> String {
        std::fs::write(dir.join(name), name).unwrap();
        let git = git_in(dir);
        git.run(&["add", name]).unwrap();
        git.run(&["commit", "-q", "-m", name]).unwrap();
        rev(dir, "HEAD").unwrap()
    }

    /// A repository in `format` with one commit of `base`.
    fn main_repo(dir: &Path, format: &str) {
        git_in(dir)
            .run(&["init", "-q", &format!("--object-format={format}")])
            .unwrap();
        commit(dir, "base");
    }

    /// A peer keeps its refs and objects and loses its files; HEAD is
    /// unborn, so a fetch into any branch is allowed and status is empty.
    #[test]
    fn a_stripped_peer_is_refs_and_objects_and_nothing_else() {
        for format in FORMATS {
            let source = tempfile::tempdir().unwrap();
            main_repo(source.path(), format);
            std::fs::create_dir_all(source.path().join("dir")).unwrap();
            std::fs::write(source.path().join("dir/b.txt"), "b\n").unwrap();
            git_in(source.path()).run(&["add", "dir"]).unwrap();
            git_in(source.path())
                .run(&["commit", "-q", "-m", "dir"])
                .unwrap();
            let head = rev(source.path(), "HEAD").unwrap();

            let peer = tempfile::tempdir().unwrap();
            let peer_path = peer.path().join("repo");
            clone_local(source.path(), &peer_path).unwrap();
            strip_worktree(&peer_path).unwrap();

            assert!(!peer_path.join("base").exists(), "{format}");
            assert!(!peer_path.join("dir").exists());
            assert!(peer_path.join(".git").is_dir());
            assert_eq!(
                rev(&peer_path, "refs/heads/main").as_deref(),
                Some(head.as_str()),
                "the branch is still there"
            );
            assert_eq!(rev(&peer_path, "HEAD"), None, "HEAD is unborn");
            assert_eq!(
                git_in(&peer_path).text(&["symbolic-ref", "HEAD"]).unwrap(),
                "refs/heads/taste-peer"
            );
            assert_eq!(
                git_in(&peer_path)
                    .text(&["status", "--porcelain", "--untracked-files=all"])
                    .unwrap(),
                "",
                "nothing to be dirty about"
            );
            assert!(crate::GitWorkspace::discover(&peer_path).is_some());
        }
    }

    /// Stripping deletes every file but `.git`, so it is refused anywhere
    /// but the top of a working tree: a folder inside one, and a
    /// repository directory itself, are left as they are.
    #[test]
    fn stripping_refuses_what_is_not_a_working_trees_top() {
        for format in FORMATS {
            let source = tempfile::tempdir().unwrap();
            main_repo(source.path(), format);
            let inside = source.path().join("inside");
            std::fs::create_dir(&inside).unwrap();
            std::fs::write(inside.join("keep.txt"), "keep\n").unwrap();
            assert!(strip_worktree(&inside).is_err(), "{format}");
            assert!(inside.join("keep.txt").exists());

            let bare = tempfile::tempdir().unwrap();
            git_in(bare.path())
                .run(&["init", "-q", "--bare", &format!("--object-format={format}")])
                .unwrap();
            assert!(strip_worktree(bare.path()).is_err());
            assert!(bare.path().join("HEAD").exists());

            // The repository directory of a working tree, given as itself.
            assert!(strip_worktree(&source.path().join(".git")).is_err());
            assert!(source.path().join(".git/HEAD").exists());
            assert!(source.path().join("base").exists());
        }
    }

    /// Every file in the clone's `.git` is the clone's own.
    ///
    /// The regression this guards is not subtle once it is stated: a
    /// hardlinked object store is one inode with one SELinux label, and a
    /// `:Z` bind mount of any sharer relabels it for all of them — which
    /// left every environment but the most recently started one unable to
    /// read its own objects, and rewrote the label on the user's checkout
    /// in their home directory on the way (`clone_local`).
    #[test]
    fn a_clone_shares_no_inode_with_the_checkout_it_came_from() {
        use std::os::unix::fs::MetadataExt;

        for format in FORMATS {
            let src = tempfile::tempdir().unwrap();
            let dst = tempfile::tempdir().unwrap();
            main_repo(src.path(), format);
            let dest = dst.path().join("env/repo");

            clone_local(src.path(), &dest).unwrap();

            // Asked both ways round, because either alone can pass while
            // the bug is present: link counts catch sharing with anything
            // at all, and the inode set catches sharing with the source
            // specifically.
            let mut source_inodes = HashSet::new();
            for path in walk(&src.path().join(".git")) {
                source_inodes.insert(std::fs::metadata(&path).unwrap().ino());
            }
            let mut checked = 0;
            for path in walk(&dest.join(".git")) {
                let meta = std::fs::metadata(&path).unwrap();
                assert_eq!(
                    meta.nlink(),
                    1,
                    "{} has {} links: the clone shares it",
                    path.display(),
                    meta.nlink()
                );
                assert!(
                    !source_inodes.contains(&meta.ino()),
                    "{} is the same inode as a file in the source",
                    path.display()
                );
                checked += 1;
            }
            // The assertions above are all vacuously true over an empty
            // walk.
            assert!(checked > 5, "only {checked} files walked");
        }
    }

    #[test]
    fn unsharing_breaks_a_link_and_keeps_the_bytes_and_the_mode() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git/objects/pack")).unwrap();
        let pack = repo.join(".git/objects/pack/pack-1.pack");
        std::fs::write(&pack, b"PACK-objects").unwrap();
        // A pack is read-only on disk, which is exactly the mode a
        // copy-and-rename has to carry over.
        std::fs::set_permissions(&pack, std::fs::Permissions::from_mode(0o444)).unwrap();
        // Somebody else's directory entry for the same inode: what a
        // hardlinking local clone leaves behind.
        let elsewhere = dir.path().join("other-pack");
        std::fs::hard_link(&pack, &elsewhere).unwrap();
        assert_eq!(std::fs::metadata(&pack).unwrap().nlink(), 2);

        assert_eq!(unshare_inodes(&repo).unwrap(), 1);

        let meta = std::fs::metadata(&pack).unwrap();
        assert_eq!(meta.nlink(), 1, "the link is broken");
        assert_ne!(
            meta.ino(),
            std::fs::metadata(&elsewhere).unwrap().ino(),
            "and it is a different inode now"
        );
        assert_eq!(std::fs::read(&pack).unwrap(), b"PACK-objects");
        assert_eq!(meta.permissions().mode() & 0o777, 0o444);
        // No temporary left beside it.
        assert!(!repo
            .join(".git/objects/pack/.taste-unshare.pack-1.pack")
            .exists());
    }

    /// Idempotent, which is what lets it run at every startup: the second
    /// pass over a repaired clone copies nothing.
    #[test]
    fn unsharing_twice_copies_nothing_the_second_time() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git/objects")).unwrap();
        let object = repo.join(".git/objects/one");
        std::fs::write(&object, b"one").unwrap();
        std::fs::hard_link(&object, dir.path().join("link")).unwrap();

        assert_eq!(unshare_inodes(&repo).unwrap(), 1);
        assert_eq!(unshare_inodes(&repo).unwrap(), 0);
    }

    /// A path with no `.git` directory — a bare repository, or nothing at
    /// all — is left alone rather than guessed at.
    #[test]
    fn unsharing_a_path_with_no_git_dir_does_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(unshare_inodes(dir.path()).unwrap(), 0);
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                match std::fs::symlink_metadata(&path) {
                    Ok(meta) if meta.is_dir() => stack.push(path),
                    Ok(meta) if meta.is_file() => out.push(path),
                    _ => {}
                }
            }
        }
        out
    }

    #[test]
    fn clone_tracks_the_main_checkout() {
        for format in FORMATS {
            let src = tempfile::tempdir().unwrap();
            let dst = tempfile::tempdir().unwrap();
            main_repo(src.path(), format);
            let dest = dst.path().join("env/repo");

            clone_local(src.path(), &dest).unwrap();
            assert!(dest.join("base").is_file(), "worktree is checked out");
            assert_eq!(
                git_in(&dest)
                    .text(&["rev-parse", "--show-object-format"])
                    .unwrap(),
                format,
                "the clone is in its source's format"
            );
            let origin = git_in(&dest)
                .text(&["remote", "get-url", "origin"])
                .unwrap();
            assert_eq!(
                Path::new(&origin),
                src.path().canonicalize().unwrap(),
                "origin points at the main checkout's path"
            );
            // Nothing unpublished in a fresh clone.
            assert!(unpublished_work(&dest, src.path()).unwrap().is_empty());
        }
    }

    #[test]
    fn cloning_over_an_existing_directory_is_refused() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        main_repo(src.path(), "sha1");
        assert!(clone_local(src.path(), dst.path()).is_err());
    }

    #[test]
    fn commits_only_in_the_clone_are_reported_as_unpublished() {
        for format in FORMATS {
            let src = tempfile::tempdir().unwrap();
            let dst = tempfile::tempdir().unwrap();
            main_repo(src.path(), format);
            let dest = dst.path().join("env/repo");
            clone_local(src.path(), &dest).unwrap();

            commit(&dest, "agent-work-one");
            let tip = commit(&dest, "agent-work-two");

            let found = unpublished_work(&dest, src.path()).unwrap();
            assert_eq!(found.len(), 1, "{format}: {found:?}");
            assert_eq!(found[0].branch, "main");
            assert_eq!(found[0].commits, 2);
            assert_eq!(found[0].tip, tip[..8]);
            assert_eq!(found[0].summary, "agent-work-two");
            assert!(!found[0].truncated);
        }
    }

    /// The whole point of the check: once the work is in the main checkout
    /// — however it got there — destroying the environment loses nothing.
    #[test]
    fn work_fetched_into_the_main_checkout_stops_counting() {
        for format in FORMATS {
            let src = tempfile::tempdir().unwrap();
            let dst = tempfile::tempdir().unwrap();
            main_repo(src.path(), format);
            let dest = dst.path().join("env/repo");
            clone_local(src.path(), &dest).unwrap();

            let tip = commit(&dest, "agent-work");
            assert_eq!(unpublished_work(&dest, src.path()).unwrap().len(), 1);

            // Simulate publish: fetch the clone's branch into main under
            // the ref name the review inbox will use.
            git_in(src.path())
                .run(&[
                    "fetch",
                    "-q",
                    &dest.canonicalize().unwrap().to_string_lossy(),
                    "+refs/heads/*:refs/heads/agents/env/*",
                ])
                .unwrap();
            assert_eq!(
                rev(src.path(), "refs/heads/agents/env/main").as_deref(),
                Some(tip.as_str()),
                "object arrived"
            );

            assert!(
                unpublished_work(&dest, src.path()).unwrap().is_empty(),
                "reachable from a main ref = published"
            );
        }
    }
}
