//! The tracked files git converts between their bytes and their blobs, for
//! the folder's snapshot (`snapshot::worktree_tree`).
//!
//! A snapshot is HEAD's tree with what `git status` shows changed laid
//! over it. Status undoes git's own conversions before it compares — an
//! `ident` file's `$Id: <blob> $` back to `$Id$`, a `text` file's CRLF
//! back to LF, a `working-tree-encoding` file back to UTF-8 — so it calls
//! such a file unchanged, and the snapshot took HEAD's blob for it. The
//! checkout's snapshot, in the VM, hashes the bytes on disk. The two never
//! agreed on those files, so every pass of the folder's sync planned a
//! write for each and missed it: php-src's seven `ident` files, on every
//! pass (David, 2026-10-26: "The $Id$ issue is probably related to the
//! gitattributes work earlier today").
//!
//! So the snapshot is also given each converted file whose size on disk
//! is not its blob's — an expansion, a line ending, and an encoding each
//! change a file's length — and hashes its bytes as it does a changed
//! file's. Which files are converted is worked out once per working tree
//! and kept: not at all when no attributes file names a converting
//! attribute, which is most repositories; else by asking `git check-attr`
//! about every file once, and after that, when HEAD moves, about only the
//! paths the tree's diff names. Any attributes file that changes starts it
//! over.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tracing_mutex::stdsync::Mutex;

use anyhow::{Context, Result};

use crate::cli::Git;
use crate::refs::run_fed;
use crate::Oid;

/// The attributes that make a file's bytes differ from its blob.
const CONVERTING: [&str; 5] = ["ident", "text", "eol", "crlf", "working-tree-encoding"];

/// When an attributes file was last seen: its modification time and size,
/// or `None` while it is absent.
type Stamp = Option<(i64, u32, u64)>;

fn stamp(path: &Path) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.mtime(), meta.mtime_nsec() as u32, meta.len()))
}

fn is_rules(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == ".gitattributes")
}

/// One working tree's converted files, as of `tree`.
struct Known {
    /// The attributes files that applied, each as it was seen.
    rules: Vec<(PathBuf, Stamp)>,
    /// The converting attributes those files name; none, and nothing is
    /// asked of git at all.
    named: Vec<&'static str>,
    tree: Oid,
    /// Each converted file, by its path from the root, with its blob's size.
    files: HashMap<PathBuf, u64>,
}

fn known() -> &'static Mutex<HashMap<PathBuf, Known>> {
    static KNOWN: OnceLock<Mutex<HashMap<PathBuf, Known>>> = OnceLock::new();
    KNOWN.get_or_init(Default::default)
}

/// Which of `paths` are converted, by the attributes `named`: one
/// `check-attr` over all of them. An attribute that is set, or set to a
/// value, converts; one that is unset or unspecified does not.
fn converting(git: &Git, paths: &[PathBuf], named: &[&'static str]) -> Result<HashSet<PathBuf>> {
    use std::os::unix::ffi::OsStrExt;
    let mut found = HashSet::new();
    if paths.is_empty() || named.is_empty() {
        return Ok(found);
    }
    let mut args: Vec<&str> = vec!["check-attr", "-z", "--stdin"];
    args.extend(named.iter().copied());
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(path.as_os_str().as_bytes());
        input.push(0);
    }
    let out = run_fed(git, &args, input).context("asking git which files it converts")?;
    // `<path> NUL <attribute> NUL <value> NUL`, once for each attribute.
    let mut fields = out.split(|b| *b == 0);
    while let (Some(path), Some(_attr), Some(value)) = (fields.next(), fields.next(), fields.next())
    {
        if value != b"unset" && value != b"unspecified" {
            found.insert(PathBuf::from(std::ffi::OsStr::from_bytes(path)));
        }
    }
    Ok(found)
}

/// Every blob in `tree`, as `(path, id, size)`: one `ls-tree`.
fn blobs(git: &Git, tree: Oid) -> Result<Vec<(PathBuf, Oid, u64)>> {
    use std::os::unix::ffi::OsStrExt;
    let out = git
        .run(&["ls-tree", "-r", "-z", "-l", tree.as_str()])
        .context("listing HEAD's tree")?;
    let mut blobs = Vec::new();
    for record in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let Some(tab) = record.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let meta = String::from_utf8_lossy(&record[..tab]);
        let mut fields = meta.split_whitespace();
        let (_mode, kind, id, size) = (fields.next(), fields.next(), fields.next(), fields.next());
        if kind != Some("blob") {
            continue;
        }
        let (Some(id), Some(size)) = (id, size.and_then(|n| n.parse().ok())) else {
            continue;
        };
        blobs.push((
            PathBuf::from(std::ffi::OsStr::from_bytes(&record[tab + 1..])),
            Oid::parse(id)?,
            size,
        ));
    }
    Ok(blobs)
}

/// Worked out from nothing, against the tree `head`.
fn whole(git: &Git, workdir: &Path, git_dir: &Path, head: Oid) -> Result<Known> {
    let blobs = blobs(git, head)?;
    let mut rules: Vec<PathBuf> = blobs
        .iter()
        .filter(|(path, _, _)| is_rules(path))
        .map(|(path, _, _)| workdir.join(path))
        .collect();
    rules.push(git_dir.join("info/attributes"));
    // The repository's own setting only: the machine's config is not read.
    if let Ok(out) = git.output(
        &[
            "config",
            "--local",
            "--type=path",
            "--get",
            "core.attributesFile",
        ],
        None,
    ) {
        if out.status.success() {
            let global = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !global.is_empty() {
                rules.push(PathBuf::from(global));
            }
        }
    }
    let text: String = rules
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect();
    // A macro could set any of them under another name, so one means every
    // file is asked about every converting attribute.
    let named: Vec<&'static str> = if text.contains("[attr]") {
        CONVERTING.to_vec()
    } else {
        CONVERTING
            .iter()
            .copied()
            .filter(|name| text.contains(name))
            .collect()
    };
    let mut files = HashMap::new();
    if !named.is_empty() {
        let paths: Vec<PathBuf> = blobs.iter().map(|(path, _, _)| path.clone()).collect();
        let converted = converting(git, &paths, &named)?;
        for (path, _, size) in blobs {
            if converted.contains(&path) {
                files.insert(path, size);
            }
        }
    }
    Ok(Known {
        rules: rules
            .into_iter()
            .map(|path| {
                let seen = stamp(&path);
                (path, seen)
            })
            .collect(),
        named,
        tree: head,
        files,
    })
}

/// `known`, brought to the tree `head` from the tree it was worked out
/// against: only what the commits between touched is asked about. `None`
/// when that cannot be said — an attributes file moved, or git could not
/// answer — and the whole must be worked out again.
fn moved(git: &Git, known: &mut Known, head: Oid) -> Option<()> {
    use std::os::unix::ffi::OsStrExt;
    let out = git
        .run(&[
            "diff-tree",
            "-r",
            "-z",
            "--raw",
            "--no-renames",
            "--no-abbrev",
            known.tree.as_str(),
            head.as_str(),
        ])
        .ok()?;
    // `:<old mode> <new mode> <old id> <new id> <status> NUL <path> NUL`.
    let mut deltas: Vec<(PathBuf, Option<Oid>)> = Vec::new();
    let mut records = out.split(|b| *b == 0).filter(|r| !r.is_empty());
    while let Some(meta) = records.next() {
        let path = records.next()?;
        let meta = String::from_utf8_lossy(meta);
        let mut fields = meta.trim_start_matches(':').split_whitespace();
        let (_old_mode, new_mode, _old, new, status) = (
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
        );
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(path));
        if is_rules(&path) {
            return None;
        }
        // A deletion has no new file; so does a change to a submodule.
        let exists = !status.starts_with('D') && new_mode != "160000";
        deltas.push((path, exists.then(|| Oid::parse(new).ok()).flatten()));
    }
    let mut asked: Vec<PathBuf> = Vec::new();
    let mut ids: HashMap<PathBuf, Oid> = HashMap::new();
    for (path, new) in deltas {
        known.files.remove(&path);
        if let (Some(new), false) = (new, known.named.is_empty()) {
            ids.insert(path.clone(), new);
            asked.push(path);
        }
    }
    if !asked.is_empty() {
        let converted = converting(git, &asked, &known.named).ok()?;
        let wanted: Vec<(PathBuf, Oid)> = asked
            .into_iter()
            .filter(|path| converted.contains(path))
            .map(|path| {
                let id = ids[&path];
                (path, id)
            })
            .collect();
        let mut input = Vec::new();
        for (_, id) in &wanted {
            input.extend_from_slice(id.as_str().as_bytes());
            input.push(b'\n');
        }
        if !wanted.is_empty() {
            let sizes = run_fed(git, &["cat-file", "--batch-check=%(objectsize)"], input).ok()?;
            let sizes = String::from_utf8_lossy(&sizes);
            for ((path, _), size) in wanted.into_iter().zip(sizes.lines()) {
                if let Ok(size) = size.trim().parse::<u64>() {
                    known.files.insert(path, size);
                }
            }
        }
    }
    known.tree = head;
    Some(())
}

/// The converted files whose size on disk is not their blob's, as paths
/// from the root: what the snapshot hashes besides what status names.
/// `head` is HEAD's tree (none on an unborn branch, which has nothing
/// converted), and `listed` is what status named, which tells of an
/// attributes file not yet committed.
pub(crate) fn changed(
    git: &Git,
    workdir: &Path,
    git_dir: &Path,
    head: Option<Oid>,
    listed: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    let Some(head) = head else {
        return Ok(Vec::new());
    };
    let mut all = known().lock().unwrap_or_else(|e| e.into_inner());
    let current = all.get_mut(workdir).and_then(|known| {
        let unseen_rules = listed
            .iter()
            .any(|p| is_rules(p) && !known.rules.iter().any(|(r, _)| *r == workdir.join(p)));
        let rules_hold =
            !unseen_rules && known.rules.iter().all(|(path, seen)| stamp(path) == *seen);
        if !rules_hold {
            return None;
        }
        if known.tree == head {
            return Some(());
        }
        moved(git, known, head)
    });
    if current.is_none() {
        all.insert(workdir.to_path_buf(), whole(git, workdir, git_dir, head)?);
    }
    let known = &all[workdir];
    Ok(known
        .files
        .iter()
        .filter(|(path, size)| {
            std::fs::symlink_metadata(workdir.join(path))
                .is_ok_and(|meta| meta.is_file() && meta.len() != **size)
        })
        .map(|(path, _)| path.clone())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::fixtures::{repository, FORMATS};

    fn git(root: &Path, args: &[&str]) -> String {
        Git::at(root)
            .author("t", "t@t")
            .text(args)
            .unwrap_or_else(|e| panic!("{args:?}: {e:#}"))
    }

    fn head(root: &Path) -> Option<Oid> {
        Some(Oid::parse(&git(root, &["rev-parse", "HEAD^{tree}"])).unwrap())
    }

    /// An `ident` file checked out expanded is changed by size; a file no
    /// attribute converts is not asked about; and a file a later commit
    /// adds under the same rule is found by the diff, not a new walk.
    #[test]
    fn an_expanded_ident_file_is_found_and_a_commit_adds_to_the_set() {
        for format in FORMATS {
            let dir = repository(format);
            let root = dir.path();
            let runner = Git::at(root);
            let git_dir = root.join(".git");
            std::fs::write(root.join(".gitattributes"), "*.c ident\n").unwrap();
            std::fs::write(root.join("cdb.c"), "/* $Id$ */\n").unwrap();
            std::fs::write(root.join("plain.txt"), "nothing\n").unwrap();
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "init"]);
            std::fs::remove_file(root.join("cdb.c")).unwrap();
            git(root, &["checkout", "--", "cdb.c"]);
            assert!(std::fs::read_to_string(root.join("cdb.c"))
                .unwrap()
                .contains("$Id: "));

            let found = changed(&runner, root, &git_dir, head(root), &[]).unwrap();
            assert_eq!(found, vec![PathBuf::from("cdb.c")], "{format}");

            std::fs::write(root.join("more.c"), "/* $Id$ */ int x;\n").unwrap();
            git(root, &["add", "more.c"]);
            git(root, &["commit", "-qm", "more"]);
            std::fs::remove_file(root.join("more.c")).unwrap();
            git(root, &["checkout", "--", "more.c"]);
            let mut found = changed(&runner, root, &git_dir, head(root), &[]).unwrap();
            found.sort();
            assert_eq!(found, vec![PathBuf::from("cdb.c"), PathBuf::from("more.c")]);
        }
    }

    /// A repository whose attributes name nothing that converts asks git
    /// about no file.
    #[test]
    fn attributes_that_convert_nothing_cost_nothing() {
        for format in FORMATS {
            let dir = repository(format);
            let root = dir.path();
            std::fs::write(root.join(".gitattributes"), "*.c diff=cpp\n").unwrap();
            std::fs::write(root.join("a.c"), "int a;\n").unwrap();
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "init"]);
            assert!(
                changed(&Git::at(root), root, &root.join(".git"), head(root), &[])
                    .unwrap()
                    .is_empty()
            );
            let all = known().lock().unwrap();
            assert!(all[root].named.is_empty());
        }
    }

    /// A line-ending conversion is found too, and an unborn branch has
    /// nothing converted.
    #[test]
    fn a_crlf_file_checked_out_converted_is_found() {
        for format in FORMATS {
            let dir = repository(format);
            let root = dir.path();
            std::fs::write(root.join(".gitattributes"), "*.txt text eol=crlf\n").unwrap();
            std::fs::write(root.join("dos.txt"), "one\ntwo\n").unwrap();
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "dos"]);
            std::fs::remove_file(root.join("dos.txt")).unwrap();
            git(root, &["checkout", "--", "dos.txt"]);
            assert_eq!(
                std::fs::read(root.join("dos.txt")).unwrap(),
                b"one\r\ntwo\r\n"
            );
            let found = changed(&Git::at(root), root, &root.join(".git"), head(root), &[]).unwrap();
            assert!(found.contains(&PathBuf::from("dos.txt")), "{found:?}");
            assert!(changed(&Git::at(root), root, &root.join(".git"), None, &[])
                .unwrap()
                .is_empty());
        }
    }
}
