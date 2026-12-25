//! Whether each submodule is there at all, decided as the sync decides a
//! file (docs/SYNC.md → "A submodule's presence").
//!
//! The mirror carries files and leaves a submodule's pointer alone, and a
//! submodule's contents are a pair of their own (`taste_devcontainer::peer`).
//! Neither said whether the submodule should be there at all, so a removal
//! never crossed: a submodule taken out with `git rm` in the folder stayed
//! in Personal, its pointer in Personal's index and its clone on disk; one
//! the agent took out stayed in the folder; and a commit that took one out
//! reached the other side with the submodule's directory left behind as a
//! stray repository (David, 2026-12-07: "How do we handle removal
//! better?").
//!
//! So presence gets an archive of its own, [`SUBMODULES_REF`] — every
//! submodule both sides last agreed on, at the commit they agreed on — and
//! the same decision a file gets (`crate::plan`): a side that took a
//! submodule out while the other left it as agreed has it taken out on the
//! other side too; a side that took one out while the other changed it (a
//! commit inside it) is a conflict, said, and nothing is removed. The
//! pointer moving on one side is the submodule's own pair's business, as
//! it always was, and so is a submodule added (the folder's is shared,
//! `peer::share_submodules`; nothing in the VM can fetch one).
//!
//! **What a side holds.** A submodule is there on a side while a
//! repository stands at its path, or a directory stands where the side's
//! commit records its pointer — one not cloned, which git leaves as an
//! empty directory. Its pointer is the commit its clone is at, or, not
//! cloned, the one the commit records. That is git's own reading (`git add
//! -A` keeps a pointer under an empty directory and drops it where none
//! stands), and so it is Personal's snapshot's, which reads HEAD in and
//! runs exactly that; the folder is read from its disk by the same rule. A
//! `.gitmodules` entry alone is not a submodule, as it is not to git: a
//! directory deleted by hand and committed with `-a` leaves one naming a
//! submodule that neither side holds (seed 1019). A checkout placed afresh,
//! whose submodules are not cloned yet, has their empty directories, and
//! is never read as having removed them; a clone deleted by hand is read
//! as removed, which is what `git status` says of it too.
//!
//! **Taking one out loses nothing a branch or a stash held.** The clone's
//! history goes where git keeps a removed submodule's
//! (`.git/modules/<name>`), and only then does its directory go; one with
//! edits of its own, or at another commit than the pass observed, is left
//! where it is and said.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::plan::{plan, Observed};
use crate::{cli, GitWorkspace, Oid};

/// Where the folder keeps the submodules both sides last agreed on.
/// Beside the mirror's archive, and like it never sent to the checkout
/// (`peer::PRIMARY_SEED_REFSPECS` leaves `refs/taste/mirror/*` out).
pub const SUBMODULES_REF: &str = "refs/taste/mirror/submodules";

/// The first line of the archive's record.
const RECORD_HEAD: &str = "taste submodules agreed";

/// A submodule both sides last agreed on: the commit its pointer named
/// (`None`, a repository with no commit yet), and its name in
/// `.gitmodules`, which is where git keeps its history once it is taken
/// out (`.git/modules/<name>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agreed {
    pub pointer: Option<Oid>,
    pub name: String,
}

/// The archive: every submodule both sides last agreed on, by path.
pub type Archive = BTreeMap<PathBuf, Agreed>;

/// What one side holds: each submodule there, by path, and its pointer.
pub type Seen = BTreeMap<PathBuf, Option<Oid>>;

/// What a pass does about presence.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Decision {
    /// Taken out in the folder and left as agreed in Personal: taken out
    /// there, if Personal's is still at this pointer.
    pub remove_in_checkout: Vec<(PathBuf, Option<Oid>)>,
    /// Taken out in Personal and left as agreed in the folder.
    pub remove_in_folder: Vec<(PathBuf, Option<Oid>)>,
    /// Taken out on one side and changed on the other since they agreed:
    /// left on both, and said.
    pub conflicts: Vec<(PathBuf, crate::plan::Side)>,
}

impl Decision {
    /// The paths a share into Personal must leave alone this pass: the
    /// ones Personal took out, which the folder's clone would otherwise put
    /// back, and the ones in conflict.
    pub fn held_from_share(&self) -> BTreeSet<PathBuf> {
        self.remove_in_folder
            .iter()
            .map(|(path, _)| path.clone())
            .chain(self.conflicts.iter().map(|(path, _)| path.clone()))
            .collect()
    }
}

/// Decide every submodule's presence from the archive and what each side
/// holds. No archive yet — a folder synced before this was here — decides
/// nothing: [`next_archive`] records what the two agree on, and the passes
/// after decide from that, so the first pass on a new release removes
/// nothing.
pub fn decide(archive: Option<&Archive>, folder: &Seen, checkout: &Seen) -> Decision {
    let Some(archive) = archive else {
        return Decision::default();
    };
    let agreed: Seen = archive
        .iter()
        .map(|(path, agreed)| (path.clone(), agreed.pointer))
        .collect();
    let unseen = BTreeSet::new();
    let decided = plan(
        &Observed {
            archive: &agreed,
            folder,
            checkout,
            folder_unseen: &unseen,
        },
        |_| true,
        None,
    );
    let mut decision = Decision::default();
    // A write of `None` is a removal; a write of a pointer is the folder's
    // addition (shared) or a pointer that moved (the pair's), neither of
    // them this decision's.
    for write in decided.to_checkout {
        if write.entry.is_none() {
            decision
                .remove_in_checkout
                .push((write.path, write.expect.flatten()));
        }
    }
    for write in decided.to_folder {
        if write.entry.is_none() {
            decision
                .remove_in_folder
                .push((write.path, write.expect.flatten()));
        }
    }
    // Only a conflict of presence is one: both sides holding the submodule
    // at different commits is the pair's to settle.
    for path in decided.conflicts {
        match (folder.contains_key(&path), checkout.contains_key(&path)) {
            (false, true) => decision.conflicts.push((path, crate::plan::Side::Folder)),
            (true, false) => decision.conflicts.push((path, crate::plan::Side::Checkout)),
            _ => {}
        }
    }
    decision
}

/// The archive after a pass: every submodule the two sides now agree on —
/// held by both at one pointer, or by neither — and the rest as the archive
/// had it. `removed` are the removals that landed, after which neither
/// side holds them; `names` are the folder's `.gitmodules` names.
pub fn next_archive(
    archive: Option<&Archive>,
    folder: &Seen,
    checkout: &Seen,
    names: &BTreeMap<PathBuf, String>,
    removed: &[PathBuf],
) -> Archive {
    let mut next = archive.cloned().unwrap_or_default();
    let paths: BTreeSet<&PathBuf> = folder.keys().chain(checkout.keys()).collect();
    let name_of = |path: &Path, next: &Archive| -> String {
        names
            .get(path)
            .cloned()
            .or_else(|| next.get(path).map(|a| a.name.clone()))
            .unwrap_or_else(|| path.display().to_string())
    };
    for path in paths {
        if let (Some(f), Some(c)) = (folder.get(path), checkout.get(path)) {
            if f == c {
                let name = name_of(path, &next);
                next.insert(path.clone(), Agreed { pointer: *f, name });
            }
        }
    }
    if archive.is_some() {
        next.retain(|path, _| folder.contains_key(path) || checkout.contains_key(path));
    }
    for path in removed {
        next.remove(path);
    }
    next
}

/// Whether `path` is one this module will take out: relative, every part
/// a plain name.
fn plain(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.components().all(|c| matches!(c, Component::Normal(_)))
}

/// The entry `path` names in a `-z` listing of `ls-files --stage` or
/// `ls-tree`, when it is a submodule's pointer: its commit. Only the entry
/// at `path` itself, never one beneath it, which a pathspec naming a folder
/// matches too.
fn pointer_in(out: &[u8], path: &Path) -> Option<Oid> {
    let want = path.to_str()?;
    let out = std::str::from_utf8(out).ok()?;
    out.split('\0').find_map(|record| {
        let (meta, at) = record.split_once('\t')?;
        let mut words = meta.split(' ');
        (at == want && words.next()? == "160000").then_some(())?;
        // `ls-files --stage` prints "mode oid stage", `ls-tree`
        // "mode commit oid": the object name is whichever word is one.
        words.find_map(|w| Oid::parse(w).ok())
    })
}

/// Each submodule `listing` (`config -z --get-regexp ^submodule\..*\.path$`)
/// declares: its path, and its name.
fn declared_in(listing: &[u8]) -> BTreeMap<PathBuf, String> {
    let mut out = BTreeMap::new();
    for entry in listing.split(|&b| b == 0) {
        let entry = String::from_utf8_lossy(entry);
        let Some((key, value)) = entry.split_once('\n') else {
            continue;
        };
        let Some(name) = key
            .strip_prefix("submodule.")
            .and_then(|rest| rest.strip_suffix(".path"))
        else {
            continue;
        };
        let path = PathBuf::from(value);
        if plain(&path) {
            out.insert(path, name.to_string());
        }
    }
    out
}

/// A pathspec that names `path` and nothing a glob would add.
fn literal(path: &Path) -> String {
    format!(":(literal){}", path.display())
}

/// The commit a repository's HEAD is at: `None` on a branch with none yet.
fn head_of(git: &cli::Git) -> Result<Option<Oid>> {
    git.ask(&["rev-parse", "--verify", "-q", "HEAD"])?
        .map(|id| Oid::parse(&String::from_utf8_lossy(&id)))
        .transpose()
}

/// How a removal came out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removed {
    /// Taken out: its history kept, its directory and its pointer gone.
    Done,
    /// Left: it has edits of its own.
    Edited,
    /// Left: its clone is at another commit than the pass observed.
    Moved,
    /// Left, for the reason given.
    Kept(String),
}

impl GitWorkspace {
    /// The archive, as the last pass recorded it; `None` before any has.
    pub fn submodule_archive(&self) -> Result<Option<Archive>> {
        let Some(record) = self.read_ref(SUBMODULES_REF)? else {
            return Ok(None);
        };
        let message = self
            .git()
            .run(&["log", "-1", "--format=%B", record.as_str()])
            .context("reading the submodules' archive")?;
        let message = String::from_utf8_lossy(&message);
        let mut lines = message.lines();
        if lines.next() != Some(RECORD_HEAD) {
            return Ok(None);
        }
        let mut archive = Archive::new();
        for line in lines {
            let mut fields = line.splitn(3, '\t');
            let (Some(pointer), Some(name), Some(path)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let pointer = match pointer {
                "-" => None,
                id => Some(Oid::parse(id)?),
            };
            let path = PathBuf::from(path);
            if plain(&path) {
                archive.insert(
                    path,
                    Agreed {
                        pointer,
                        name: name.to_string(),
                    },
                );
            }
        }
        Ok(Some(archive))
    }

    /// Record `archive` as what the two sides agree on. A path or a name
    /// with a tab or a line break in it is left out: never recorded, it is
    /// never taken out either.
    pub fn record_submodule_archive(&self, archive: &Archive) -> Result<()> {
        let mut message = format!("{RECORD_HEAD}\n");
        for (path, agreed) in archive {
            let (Some(path), name) = (path.to_str(), agreed.name.as_str()) else {
                continue;
            };
            if [path, name].iter().any(|s| s.contains(['\t', '\n'])) {
                continue;
            }
            let pointer = agreed
                .pointer
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".into());
            message.push_str(&format!("\n{pointer}\t{name}\t{path}"));
        }
        if let Some(last) = self.submodule_archive()? {
            if &last == archive {
                return Ok(());
            }
        }
        let empty = crate::relation::empty_tree(self.git())?;
        let out = self
            .git()
            .clone()
            .author(crate::NOBODY_NAME, crate::NOBODY_EMAIL)
            .run_with_input(
                &["commit-tree", "--no-gpg-sign", empty.trim()],
                message.as_bytes(),
            )
            .context("recording the submodules' archive")?;
        let commit = Oid::parse(&String::from_utf8_lossy(&out))?;
        self.set_ref(SUBMODULES_REF, commit)
    }

    /// The submodules this folder holds, and the names its `.gitmodules`
    /// gives them. A submodule is there while a repository stands at its
    /// path, or a directory stands where HEAD records a pointer — a
    /// submodule not cloned, which git leaves as an empty directory — and
    /// its pointer is its clone's HEAD, or, not cloned, the one HEAD
    /// records. That is what Personal's snapshot (HEAD read in, then
    /// `git add -A`) records, so the two sides are read by one rule; and
    /// a declaration alone is not a submodule, since git's `.gitmodules`
    /// only names what an index entry or a clone makes one (seed 1019: a
    /// directory deleted by hand and committed with `-a` left
    /// `.gitmodules` naming a submodule neither side held any longer).
    /// The paths looked at are the ones `.gitmodules` declares, and the
    /// ones `archive` holds.
    pub fn submodules_seen(
        &self,
        archive: Option<&Archive>,
    ) -> Result<(Seen, BTreeMap<PathBuf, String>)> {
        let names: BTreeMap<PathBuf, String> = self
            .read_declared_submodules()?
            .into_iter()
            .filter(|sub| plain(&sub.path))
            .map(|sub| (sub.path, sub.name))
            .collect();
        let candidates: BTreeSet<PathBuf> = names
            .keys()
            .cloned()
            .chain(archive.into_iter().flat_map(|a| a.keys().cloned()))
            .collect();
        let recorded = self.recorded_pointers(&candidates)?;
        let mut seen = Seen::new();
        for path in candidates {
            let clone = self.workdir().join(&path);
            let head = if clone.join(".git").exists() {
                head_of(&cli::Git::exactly(&clone, None))
                    .with_context(|| format!("reading {}'s HEAD", path.display()))?
            } else {
                None
            };
            let repository = clone.join(".git").exists();
            if repository || (clone.is_dir() && recorded.contains_key(&path)) {
                seen.insert(path.clone(), head.or_else(|| recorded.get(&path).copied()));
            }
        }
        Ok((seen, names))
    }

    /// The submodules HEAD records and the index does not: taken out here
    /// (`git rm`), and not yet committed.
    pub fn submodules_taken_out(&self) -> Result<Archive> {
        let mut out = Archive::new();
        if head_of(self.git())?.is_none() {
            return Ok(out);
        }
        let args = ["diff-index", "--cached", "--raw", "-z", "--no-abbrev"];
        let listed = self
            .git()
            .run(&[&args[..], &["--no-renames", "--diff-filter=D", "HEAD"]].concat())
            .context("listing what was taken out here")?;
        let listed = String::from_utf8_lossy(&listed);
        let mut records = listed.split('\0');
        let mut taken = Vec::new();
        while let (Some(meta), Some(path)) = (records.next(), records.next()) {
            let words: Vec<&str> = meta.split(' ').collect();
            if words.first() == Some(&":160000") && words.len() > 2 && plain(Path::new(path)) {
                taken.push((PathBuf::from(path), Oid::parse(words[2])?));
            }
        }
        if taken.is_empty() {
            return Ok(out);
        }
        // The names, which `git rm` took out of `.gitmodules` with them.
        let names = self
            .git()
            .text(&["rev-parse", "HEAD^{tree}"])
            .and_then(|tree| self.declared_in_tree(Oid::parse(&tree)?))?;
        for (path, pointer) in taken {
            let name = names
                .get(&path)
                .cloned()
                .unwrap_or_else(|| path.display().to_string());
            out.insert(
                path,
                Agreed {
                    pointer: Some(pointer),
                    name,
                },
            );
        }
        Ok(out)
    }

    /// The pointers HEAD records at `paths`.
    fn recorded_pointers(&self, paths: &BTreeSet<PathBuf>) -> Result<BTreeMap<PathBuf, Oid>> {
        let mut out = BTreeMap::new();
        if paths.is_empty() {
            return Ok(out);
        }
        let mut args: Vec<String> = ["ls-tree", "-z", "HEAD", "--"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        args.extend(paths.iter().map(|p| literal(p)));
        // A branch with no commit yet records nothing. Any other failure
        // is not that: read as it, a submodule not cloned here was one the
        // user had taken out, to be taken out of Personal too.
        if head_of(self.git())?.is_none() {
            return Ok(out);
        }
        let listed = self
            .git()
            .run(&args)
            .context("listing the submodules HEAD records")?;
        for path in paths {
            if let Some(pointer) = pointer_in(&listed, path) {
                out.insert(path.clone(), pointer);
            }
        }
        Ok(out)
    }

    /// The submodules `tree`'s `.gitmodules` declares, each path's name.
    fn declared_in_tree(&self, tree: Oid) -> Result<BTreeMap<PathBuf, String>> {
        let file = self
            .git()
            .run(&["ls-tree", "-z", tree.as_str(), "--", ".gitmodules"])
            .context("looking for the tree's .gitmodules")?;
        Ok(if file.starts_with(b"100") {
            self.git()
                .ask(&[
                    "config",
                    "--blob",
                    &format!("{tree}:.gitmodules"),
                    "-z",
                    "--get-regexp",
                    r"^submodule\..*\.path$",
                ])
                .context("reading the tree's .gitmodules")?
                .map(|out| declared_in(&out))
                .unwrap_or_default()
        } else {
            BTreeMap::new()
        })
    }

    /// The submodules Personal holds, read from its snapshot's `tree`: a
    /// pointer the snapshot recorded at a path its `.gitmodules` declares
    /// or `archive` holds — the same rule as [`Self::submodules_seen`],
    /// since the snapshot's `git add -A` records a clone's HEAD, keeps
    /// HEAD's pointer under an empty directory, and drops it where no
    /// directory stands.
    pub fn submodules_in_snapshot(&self, tree: Oid, archive: Option<&Archive>) -> Result<Seen> {
        let declared = self.declared_in_tree(tree)?;
        let candidates: BTreeSet<PathBuf> = declared
            .keys()
            .cloned()
            .chain(archive.into_iter().flat_map(|a| a.keys().cloned()))
            .collect();
        let mut seen = Seen::new();
        if candidates.is_empty() {
            return Ok(seen);
        }
        let mut args: Vec<String> = ["ls-tree", "-z", tree.as_str(), "--"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        args.extend(candidates.iter().map(|p| literal(p)));
        let listed = self
            .git()
            .run(&args)
            .context("listing the snapshot's submodules")?;
        for path in candidates {
            let pointer = pointer_in(&listed, &path);
            if pointer.is_some() {
                seen.insert(path, pointer);
            }
        }
        Ok(seen)
    }

    /// Take the submodule at `path` out of this folder, as `git rm` does:
    /// its clone's history to `.git/modules/<name>`, where git keeps a
    /// removed submodule's, then its directory, and its pointer from the
    /// index when only the index had it (one HEAD records is left there, a
    /// deletion for the user to commit, as a directory removed by hand
    /// is). Left as it is when its clone has edits of its own or is not at
    /// `expect`, the commit the pass observed.
    pub fn remove_submodule(
        &self,
        path: &Path,
        name: &str,
        expect: Option<Oid>,
    ) -> Result<Removed> {
        if !plain(path) || crate::beneath::passes_a_link(self.workdir(), path) {
            bail!("{} is not a submodule path", path.display());
        }
        // What the index and HEAD record there, read before anything goes.
        let staged = self
            .git()
            .run(&["ls-files", "--stage", "-z", "--", &literal(path)])
            .map(|out| pointer_in(&out, path))?;
        let committed = self
            .recorded_pointers(&BTreeSet::from([path.to_path_buf()]))?
            .remove(path);
        let clone = self.workdir().join(path);
        let dot_git = clone.join(".git");
        if dot_git.exists() {
            let inner = cli::Git::exactly(&clone, None);
            let head =
                head_of(&inner).with_context(|| format!("reading {}'s HEAD", path.display()))?;
            if head != expect {
                return Ok(Removed::Moved);
            }
            let status = inner
                .text(&["status", "--porcelain"])
                .with_context(|| format!("reading {}'s status", path.display()))?;
            if !status.trim().is_empty() {
                return Ok(Removed::Edited);
            }
            if dot_git.is_dir() {
                // A clone with its repository inside it: moved to where
                // git keeps a submodule's, unless something is there.
                if name.is_empty() || !plain(Path::new(name)) {
                    return Ok(Removed::Kept(format!(
                        "its repository is inside it, and its name {name:?} is not one to keep \
                         it under"
                    )));
                }
                let kept = self.git_dir().join("modules").join(name);
                if kept.exists() {
                    return Ok(Removed::Kept(format!(
                        "its repository is inside it, and {} is taken",
                        kept.display()
                    )));
                }
                if let Some(parent) = kept.parent() {
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("making {}", parent.display()))?;
                }
                std::fs::rename(&dot_git, &kept).with_context(|| {
                    format!("keeping {}'s history at {}", path.display(), kept.display())
                })?;
            }
            std::fs::remove_dir_all(&clone)
                .with_context(|| format!("removing {}", clone.display()))?;
        } else if clone.is_dir() {
            // Declared and never cloned: an empty directory, if anything.
            let _ = std::fs::remove_dir(&clone);
        }
        if staged.is_some() && committed.is_none() {
            self.git()
                .run(&["update-index", "--force-remove", "--", &literal(path)])
                .with_context(|| format!("taking {}'s pointer out of the index", path.display()))?;
        }
        Ok(Removed::Done)
    }
}

/// Run in Personal's checkout: take the submodule at `$2` (named `$1` in
/// `.gitmodules`) out, as [`GitWorkspace::remove_submodule`] takes one out
/// of the folder, and its staging repository (`$4`) and URL with it once
/// `.gitmodules` no longer names it. `$3` is the commit the pass observed
/// its clone at, empty for none. Exit 5: at another commit; 4: edits of
/// its own; 3: its repository is inside it and the place to keep it is
/// taken.
pub const REMOVE_SCRIPT: &str = r#"set -e
name="$1"; path="$2"; expect="$3"; staging="$4"
if [ -e "$path/.git" ]; then
  head=$(git -C "$path" rev-parse -q --verify HEAD) || [ "$?" = 1 ]
  [ "$head" = "$expect" ] || exit 5
  # On its own line, so a status that fails ends this: read inside the
  # test, it was an empty answer, and the edits went with the directory.
  edits=$(git -C "$path" status --porcelain)
  [ -z "$edits" ] || exit 4
  if [ -d "$path/.git" ]; then
    gd=$(git rev-parse --git-dir)
    [ -e "$gd/modules/$name" ] && exit 3
    mkdir -p "$gd/modules/$name"
    rmdir "$gd/modules/$name"
    mv "$path/.git" "$gd/modules/$name"
  fi
  rm -rf -- "./$path"
else
  rmdir -- "./$path" 2>/dev/null || true
fi
if git ls-files --stage -- ":(literal)$path" | grep -q '^160000 ' \
   && ! git ls-tree HEAD -- ":(literal)$path" 2>/dev/null | grep -q '^160000 '; then
  git update-index --force-remove -- ":(literal)$path"
fi
if ! git config -f .gitmodules --get "submodule.$name.path" >/dev/null 2>&1; then
  git config --remove-section "submodule.$name" 2>/dev/null || true
  [ -z "$staging" ] || rm -rf -- "$staging"
fi
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::Side;

    fn oid(n: u8) -> Option<Oid> {
        Some(Oid::parse(&format!("{n:02x}").repeat(20)).unwrap())
    }

    fn seen(entries: &[(&str, Option<Oid>)]) -> Seen {
        entries
            .iter()
            .map(|(p, o)| (PathBuf::from(p), *o))
            .collect()
    }

    fn archive(entries: &[(&str, Option<Oid>)]) -> Archive {
        entries
            .iter()
            .map(|(p, o)| {
                (
                    PathBuf::from(p),
                    Agreed {
                        pointer: *o,
                        name: p.to_string(),
                    },
                )
            })
            .collect()
    }

    #[test]
    fn a_removal_crosses_only_to_a_side_that_left_it_as_agreed() {
        let a = archive(&[("x", oid(1)), ("y", oid(1)), ("z", oid(1))]);
        // x: the folder took it out, Personal left it. y: the folder took
        // it out, Personal committed in it. z: Personal took it out, the
        // folder left it.
        let folder = seen(&[("z", oid(1))]);
        let checkout = seen(&[("x", oid(1)), ("y", oid(2))]);
        let d = decide(Some(&a), &folder, &checkout);
        assert_eq!(d.remove_in_checkout, vec![(PathBuf::from("x"), oid(1))]);
        assert_eq!(d.remove_in_folder, vec![(PathBuf::from("z"), oid(1))]);
        assert_eq!(d.conflicts, vec![(PathBuf::from("y"), Side::Folder)]);
        assert_eq!(
            d.held_from_share(),
            [PathBuf::from("y"), PathBuf::from("z")]
                .into_iter()
                .collect()
        );
    }

    #[test]
    fn additions_and_moved_pointers_are_not_this_decisions() {
        let a = archive(&[("moved", oid(1)), ("both", oid(1))]);
        let folder = seen(&[("new", oid(3)), ("moved", oid(2)), ("both", oid(4))]);
        let checkout = seen(&[("theirs", oid(3)), ("moved", oid(1)), ("both", oid(5))]);
        assert_eq!(
            decide(Some(&a), &folder, &checkout),
            Decision::default(),
            "a share, the pair, and the pair again"
        );
    }

    #[test]
    fn with_no_archive_yet_nothing_is_removed_and_agreement_is_recorded() {
        let folder = seen(&[("x", oid(1)), ("y", oid(1))]);
        let checkout = seen(&[("x", oid(1)), ("y", oid(2)), ("z", oid(1))]);
        assert_eq!(decide(None, &folder, &checkout), Decision::default());
        let next = next_archive(None, &folder, &checkout, &BTreeMap::new(), &[]);
        assert_eq!(next, archive(&[("x", oid(1))]));
    }

    #[test]
    fn the_archive_follows_agreement_and_the_removals_that_landed() {
        let a = archive(&[("x", oid(1)), ("y", oid(1)), ("gone", oid(1))]);
        // x moved on both to one commit; y is the folder's removal, which
        // landed; gone is gone on both.
        let folder = seen(&[("x", oid(2))]);
        let checkout = seen(&[("x", oid(2)), ("y", oid(1))]);
        let names = [(PathBuf::from("x"), "the-x".to_string())]
            .into_iter()
            .collect();
        let next = next_archive(Some(&a), &folder, &checkout, &names, &[PathBuf::from("y")]);
        assert_eq!(
            next,
            [(
                PathBuf::from("x"),
                Agreed {
                    pointer: oid(2),
                    name: "the-x".into()
                }
            )]
            .into_iter()
            .collect()
        );
        // Not landed: y stays agreed, to be decided again.
        let next = next_archive(Some(&a), &folder, &checkout, &names, &[]);
        assert!(next.contains_key(Path::new("y")));
    }

    #[test]
    fn a_listing_names_only_the_entry_at_the_path() {
        let id = "ab".repeat(20);
        let listing = format!("160000 {id} 0\text/tpl\0100644 {id} 0\text/readme\0");
        assert_eq!(
            pointer_in(listing.as_bytes(), Path::new("ext/tpl")),
            Some(Oid::parse(&id).unwrap())
        );
        assert_eq!(pointer_in(listing.as_bytes(), Path::new("ext")), None);
        assert_eq!(
            pointer_in(listing.as_bytes(), Path::new("ext/readme")),
            None
        );
        let tree = format!("160000 commit {id}\text/tpl\0");
        assert!(pointer_in(tree.as_bytes(), Path::new("ext/tpl")).is_some());
        let declared = declared_in(
            b"submodule.ext/tpl.path\next/tpl\0submodule.bad.path\n../out\0submodule.x.url\nu\0",
        );
        assert_eq!(
            declared,
            [(PathBuf::from("ext/tpl"), "ext/tpl".to_string())]
                .into_iter()
                .collect()
        );
    }
}
