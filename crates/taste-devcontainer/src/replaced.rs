//! **A folder whose repository was replaced gives Personal the new one.**
//!
//! A project's `.git` can be made again in git's other object format: the
//! history started over with `git init --object-format=sha256`, or cloned
//! afresh from a remote that was converted. git carries nothing between a
//! SHA-1 and a SHA-256 repository — no push, no fetch — so Personal's
//! checkout, still the old repository, could take nothing from the folder,
//! and every pass failed the same way and always would (2026-12-24: hetchy's
//! folder made again in SHA-256 a minute after its window closed; the
//! folder's win was tried on the relaunch, and its push refused).
//!
//! The folder wins, as it does everywhere the two cannot be reconciled
//! (docs/SYNC.md → "A repository replaced"): Personal's repository is
//! exchanged for the folder's, its files made the folder's, and what is
//! ignored left where it is. Nothing is lost to it (P1): Personal's old
//! repository, its uncommitted work and its stashes in it as refs, is
//! copied to this machine first, and the exchange is made only over
//! Personal as that copy has it.
//!
//! Which of the two was replaced is not guessed. A folder that has synced
//! holds the archive the two agreed on ([`taste_git::mirror::MIRROR_REF`]),
//! and a new repository does not; so with the archive there, it was
//! Personal's that was made again, by an agent, and that is said and left
//! ([`Which::Personal`]).

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use taste_core::environment::{self, EnvironmentId};
use taste_core::files::Files;
use taste_git::mirror::Head;

use crate::keys::Keys;
use crate::peer::{self, GitProgress, ProgressPace, Say};
use crate::provision::Vm;

/// The two repositories, with nothing git can carry between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Apart {
    pub folder: String,
    pub personal: String,
    pub which: Which,
}

/// Whose repository is the new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Which {
    Folder,
    Personal,
}

/// A repository of Personal's made again in another format, which is not
/// the sync's to undo: the context its failure carries, said in the title
/// bar as it stands.
#[derive(Debug)]
pub struct PersonalReplaced {
    folder: String,
    personal: String,
}

impl From<&Apart> for PersonalReplaced {
    fn from(apart: &Apart) -> Self {
        Self {
            folder: format_name(&apart.folder).to_string(),
            personal: format_name(&apart.personal).to_string(),
        }
    }
}

impl std::fmt::Display for PersonalReplaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Personal's repository was made again as {}, and your folder's is {}. git cannot \
             sync the two, so neither was changed; make them the same format to go on",
            self.personal, self.folder
        )
    }
}

impl std::error::Error for PersonalReplaced {}

/// An object format as people write it.
fn format_name(format: &str) -> &str {
    match format {
        "sha1" => "SHA-1",
        "sha256" => "SHA-256",
        other => other,
    }
}

/// Whether the folder's repository at `peer` and Personal's at `path` are
/// in different object formats. Asked of each git, never read from what a
/// push or a fetch said, and only when one has failed: a pass that works
/// pays nothing for it.
pub(crate) fn apart(peer: &Path, files: &Files, path: &Path) -> Result<Option<Apart>> {
    if let Some(apart) = formats_apart(peer, files, path)? {
        return Ok(Some(apart));
    }
    let git = taste_git::GitWorkspace::discover(peer)
        .with_context(|| format!("{} is not a git working tree", peer.display()))?;
    if !files
        .there(&path.join(".git"))
        .context("looking for Personal's repository")?
        || !made_again(&git, files, path)?
    {
        return Ok(None);
    }
    let format = git.git().object_format()?;
    Ok(Some(Apart {
        folder: format.clone(),
        personal: format,
        which: Which::Folder,
    }))
}

/// Whether the folder's repository `git` has a history with nothing of
/// Personal's in it: `.git` deleted and `git init` run again, on either
/// side. No merge brings two such together — git refuses one outright —
/// so left as a divergence it stood as one for good, and the folder's is
/// the one kept.
///
/// Not where the folder has made nothing of its own since the two agreed:
/// it was Personal's that was made again, and the folder follows, as it
/// follows any rewrite there. Nor a folder cloned again, which shares its
/// history: the ordinary pass takes it, and the branches and work Personal
/// has beside it. A shallow one shares what it has of it: a first commit it
/// has is one Personal holds, or the other way about, and one that is
/// neither has nothing to merge Personal's with.
pub(crate) fn made_again(
    git: &taste_git::GitWorkspace,
    files: &Files,
    path: &Path,
) -> Result<bool> {
    let tips = git.refs_under("refs/heads/")?;
    let archived = git.read_ref(taste_git::mirror::MIRROR_REF)?.is_some();
    if tips.is_empty() {
        // Nothing committed yet. It has agreed with Personal, or never
        // has: a project placed before its first commit, which Personal
        // may make.
        if archived
            || !files
                .there(&peer::checkout_git_dir(files, path)?.join(peer::AGREED_MARK))
                .context("asking whether Personal has synced before")?
        {
            return Ok(false);
        }
    } else if let Some(Head::Branch(branch)) = git.standing()?.head {
        if git.unmoved_since_mirror(&branch)?
            || (archived && git.moved_only_by_ide(&format!("refs/heads/{branch}"))?)
        {
            return Ok(false);
        }
    }
    let mine = git
        .git()
        .text(&["rev-list", "--max-parents=0", "--branches"])?;
    // Personal's first commits, and whether a branch of its holds one of
    // the folder's tips or first commits.
    const SHARED: &str = r#"set -eu
git rev-list --max-parents=0 --branches
# Looked for in the list of what the branches reach: `--contains` fails of
# a commit whose own parent is not here, which a shallow clone's first is.
reached="$(git rev-parse --absolute-git-dir)/taste-reached.$$"
trap 'rm -f "$reached"' EXIT
for tip; do
  git cat-file -e "$tip" 2>/dev/null || continue
  [ -e "$reached" ] || git rev-list --branches >"$reached"
  ! grep -qxF -- "$tip" "$reached" || echo shared
done
"#;
    let args: Vec<String> = tips.iter().map(|(_, oid)| oid.to_string()).collect();
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(mine.lines())
        .collect();
    let Ran::Done(said) = run(
        files,
        path,
        "comparing Personal's history with the folder's",
        SHARED,
        &args,
    )?
    else {
        bail!("Personal's history could not be read");
    };
    // A Personal with no commit yet has no history to share.
    if said.is_empty() {
        return Ok(false);
    }
    if said
        .lines()
        .any(|root| root == "shared" || mine.lines().any(|line| line == root))
    {
        return Ok(false);
    }
    // Personal's first commit partway through the folder's history, where
    // Personal is the shallow one.
    if said.lines().any(|root| git.has_object(root)) {
        let reached = git.git().text(&["rev-list", "--branches"])?;
        return Ok(!reached
            .lines()
            .any(|commit| said.lines().any(|root| root == commit)));
    }
    Ok(true)
}

/// [`apart`] by object format alone: the two between which git carries
/// nothing.
pub(crate) fn formats_apart(peer: &Path, files: &Files, path: &Path) -> Result<Option<Apart>> {
    let git = taste_git::GitWorkspace::discover(peer)
        .with_context(|| format!("{} is not a git working tree", peer.display()))?;
    if !files
        .there(&path.join(".git"))
        .context("looking for Personal's repository")?
    {
        return Ok(None);
    }
    let folder = git.git().object_format()?;
    let out = files.exec(path, &words(&["git", "rev-parse", "--show-object-format"]))?;
    let personal = out.stdout_utf8().trim().to_string();
    if !out.success() || personal.is_empty() {
        bail!(
            "reading Personal's object format: {}",
            out.stderr_utf8().trim()
        );
    }
    if personal == folder {
        return Ok(None);
    }
    let which = match git.read_ref(taste_git::mirror::MIRROR_REF)? {
        Some(_) => Which::Personal,
        None => Which::Folder,
    };
    Ok(Some(Apart {
        folder,
        personal,
        which,
    }))
}

/// What the two scripts below share. `$new` is the repository being given,
/// and `$theirs` what of it the working copy will be: a commit or a
/// snapshot, empty for a folder with neither. `mine` and `theirs` in
/// `$lists` become the files of each, sorted and NUL-ended, submodules left
/// out.
const LISTS_FN: &str = r#"set -eu
export LC_ALL=C
new="$1"; theirs="$2"; mine="$3"; snapshot="$4"
# Beside the new repository: the files service these run in cannot write
# in /tmp, nor can sort spill there, and the git directory itself is moved.
lists=$(mktemp -d "$new.XXXXXX")
export TMPDIR="$lists"
trap 'rm -rf "$lists"' EXIT
new() { env -u GIT_ATTR_SOURCE git --git-dir="$new" "$@"; }
files() { sed -z -n '/^160000 /!s/^[^\t]*\t//p' | sort -z; }
list() {
  git ls-tree -r -z "$mine" >"$lists/raw"
  files <"$lists/raw" >"$lists/mine"
  : >"$lists/raw"
  [ -z "$theirs" ] || new ls-tree -r -z "$theirs" >"$lists/raw"
  files <"$lists/raw" >"$lists/theirs"
}
# Everything Personal's repository holds that only it may, made refs, so one
# fetch of its refs is a copy of it: its working copy, as the snapshot; its
# HEAD; each of its stashes; and each file it ignores that the folder has,
# which the folder's is about to be written over. What it prints is one id
# for all of them, the same while nothing moves.
pin() {
  sh -c "$snapshot" >/dev/null
  # Git's "there is none" is exit 1; any other failure ends this, since
  # what is not pinned here is not copied, and goes with the repository.
  head=$(git rev-parse -q --verify 'HEAD^{commit}') || [ "$?" = 1 ]
  [ -z "$head" ] || git update-ref refs/taste/kept/head "$head"
  git stash list >"$lists/stashes"
  n=$(wc -l <"$lists/stashes")
  i=0
  while [ "$i" -lt "$n" ]; do
    git update-ref "refs/taste/stashes/$(printf %04d "$i")" "stash@{$i}"
    i=$((i+1))
  done
  list
  comm -z -13 "$lists/mine" "$lists/theirs" >"$lists/new"
  xargs -0 -r sh -c 'for f; do if [ -f "$f" ] || [ -L "$f" ]; then printf "%s\0" "$f"; fi; done' sh \
    <"$lists/new" >"$lists/over"
  if [ -s "$lists/over" ]; then
    GIT_INDEX_FILE="$lists/index" git update-index --add -z --stdin <"$lists/over"
    git update-ref refs/taste/kept/ignored "$(GIT_INDEX_FILE="$lists/index" git write-tree)"
    rm -f "$lists/index"
  else
    git update-ref -d refs/taste/kept/ignored
  fi
  { git symbolic-ref -q HEAD || true; git for-each-ref --format='%(objectname) %(refname)'; } \
    >"$lists/refs"
  git hash-object --stdin <"$lists/refs"
}
"#;

/// The repositories inside Personal's that the folder has none of, each
/// one's own before it: a submodule the folder's new repository does not
/// record, and a clone git took for one. Asked once Personal is pinned,
/// whose snapshot says what is there.
const DROPPED_SCRIPT: &str = r#": >"$lists/raw"
[ -z "$theirs" ] || new -c core.quotePath=false ls-tree -r "$theirs" >"$lists/raw"
sed -n 's/^160000 [^	]*	//p' <"$lists/raw" >"$lists/given"
git -c core.quotePath=false ls-files -o --directory --exclude-standard >"$lists/loose"
within() {
  known=$(git -C "$1" -c core.quotePath=false ls-files --stage) || return 1
  printf '%s\n' "$known" | sed -n 's/^160000 [^	]*	//p' | while IFS= read -r s; do
    [ -e "$1/$s/.git" ] || continue
    within "$1/$s" || exit 1
    echo "$1/$s"
  done
}
git -c core.quotePath=false ls-tree -r "$mine" >"$lists/raw"
sed -n 's/^160000 [^	]*	//p' <"$lists/raw" >"$lists/held"
sed 's,/$,,' <"$lists/loose" >>"$lists/held"
sort -u <"$lists/held" >"$lists/tops"
while IFS= read -r s; do
  [ -e "$s/.git" ] || continue
  if grep -qxF -- "$s" "$lists/given"; then continue; fi
  within "$s"
  echo "$s"
done <"$lists/tops"
"#;

/// Pin Personal's work, and say the id of it all (`pin` in [`LISTS_FN`]).
const PIN_SCRIPT: &str = "pin\n";

/// Exchange Personal's repository for the one at `$1`, which holds the
/// folder's history, and make Personal's files the folder's. `$5` is the
/// folder's branch, empty when it is detached at `$6`, and `$7` what
/// [`PIN_SCRIPT`] said when Personal was copied; after it, in pairs, each
/// repository in Personal the folder has none of ([`DROPPED_SCRIPT`]) and
/// what the script said there. Exit 3, nothing touched, when any of them
/// says otherwise now.
///
/// Those repositories go, copied as they are: a SHA-256 repository cannot
/// so much as look at a SHA-1 submodule, and every snapshot after failed on
/// one left there. What they ignore stays, as plain files.
///
/// The files removed are those Personal's snapshot has and the folder does
/// not: named one by one, so nothing Personal ignored, which no copy
/// holds, goes with them. The checkout's own config, excludes, and
/// submodules' repositories go over to the new repository. A file the two
/// have alike is not written again, so a build does not start over.
const EXCHANGE_SCRIPT: &str = r#"branch="$5"; tip="$6"; seen="$7"; shift 7
now=$(pin)
[ "$now" = "$seen" ] || exit 3
for word; do
  if [ -z "${sub:-}" ]; then sub=$word; continue; fi
  now=$(cd "$sub" && theirs= && pin)
  [ "$now" = "$word" ] || exit 3
  printf '%s\n' "$sub" >>"$lists/dropped"
  sub=
done
old=$(git rev-parse --absolute-git-dir)
if [ -n "$branch" ]; then new symbolic-ref HEAD "refs/heads/$branch"
else new update-ref --no-deref HEAD "$tip"; fi
list
comm -z -23 "$lists/mine" "$lists/theirs" >"$lists/gone"

# The config is the checkout's own; the format and the ref storage are
# the new repository's.
format=$(new config --get extensions.objectformat) || [ "$?" = 1 ]
refs=$(new config --get extensions.refstorage) || [ "$?" = 1 ]
cp "$old/config" "$new/config"
new_config() { env -u GIT_ATTR_SOURCE git config -f "$new/config" "$@"; }
new_config --unset-all extensions.objectformat || true
new_config --unset-all extensions.refstorage || true
[ -z "$format" ] || new_config extensions.objectformat "$format"
[ -z "$refs" ] || new_config extensions.refstorage "$refs"
new_config core.repositoryformatversion 1
mkdir -p "$new/info"
for f in exclude attributes sparse-checkout; do
  [ ! -f "$old/info/$f" ] || cp "$old/info/$f" "$new/info/$f"
done

if [ -s "$lists/dropped" ]; then
  while IFS= read -r sub; do
    git -C "$sub" ls-tree -r -z "$mine" >"$lists/raw"
    files <"$lists/raw" >"$lists/files"
    (cd "$sub" && xargs -0 -r rm -f -- && rm -rf .git) <"$lists/files"
    find "$sub" -depth -type d -empty -exec rmdir {} +
  done <"$lists/dropped"
fi
xargs -0 -r rm -f -- <"$lists/gone"
xargs -0 -r dirname -z -- <"$lists/gone" | sort -zu >"$lists/dirs"
xargs -0 -r rmdir -p --ignore-fail-on-non-empty -- <"$lists/dirs" 2>/dev/null || true

# The files, through the new repository and an index of its own: those
# already as they should be are not written. Then HEAD's index, so what the
# folder has not committed is uncommitted here. The attributes are read
# from the empty tree the caller has git read them from, in this format: a
# repository of one refuses the other's name for it.
[ -z "${GIT_ATTR_SOURCE:-}" ] || GIT_ATTR_SOURCE=$(new hash-object -t tree --stdin </dev/null)
work() { git --git-dir="$new" --work-tree=. "$@"; }
if [ -n "$theirs" ]; then
  export GIT_INDEX_FILE="$lists/index"
  work read-tree "$theirs"
  work update-index -q --refresh >/dev/null 2>&1 || true
  work checkout-index -q -f -a
  unset GIT_INDEX_FILE
fi
first=$(new rev-parse -q --verify 'HEAD^{commit}') || [ "$?" = 1 ]
if [ -n "$first" ]; then
  work read-tree HEAD
  work update-index -q --refresh >/dev/null 2>&1 || true
fi

# The exchange last, and in one step where this mv can, so there is never
# no repository. Stopped anywhere before it, Personal's own is still in
# place, the two still differ in format, and the next pass begins again;
# stopped after it, all is done. The submodules' repositories are linked
# into the new one, not moved: a script stopped between left them in the
# staging the next attempt starts by removing.
if [ -d "$old/modules" ]; then
  rm -rf "$new/modules"
  cp -al "$old/modules" "$new/modules" 2>/dev/null \
    || { rm -rf "$new/modules"; cp -a "$old/modules" "$new/modules"; }
fi
if ! mv --exchange -T "$new" "$old" 2>/dev/null; then
  mv -T "$old" "$new.old"
  mv -T "$new" "$old"
  mv -T "$new.old" "$new"
fi
rm -rf "$new"
"#;

fn words(argv: &[&str]) -> Vec<String> {
    argv.iter().map(|word| word.to_string()).collect()
}

/// Run `script` in Personal's checkout with `args`; what it printed.
fn run(files: &Files, path: &Path, doing: &str, script: &str, args: &[&str]) -> Result<Ran> {
    let mut argv = words(&["sh", "-c", script, "taste-replaced"]);
    argv.extend(args.iter().map(|arg| arg.to_string()));
    let out = files.exec(path, &argv).with_context(|| doing.to_string())?;
    match out.status {
        0 => Ok(Ran::Done(out.stdout_utf8().trim().to_string())),
        3 => Ok(Ran::Moved),
        _ => bail!("{doing}: {}", out.stderr_utf8().trim()),
    }
}

enum Ran {
    Done(String),
    /// Exit 3: Personal changed, and nothing was touched.
    Moved,
}

/// Where the new repository is built in the VM: beside the checkout, or
/// beside a submodule's own repository in its parent's `.git/modules`, and
/// so on one filesystem with the one it replaces. `*.placing` is a name
/// the close's look passes over (`disposable`).
fn staging_beside(path: &Path, git_dir: &Path) -> PathBuf {
    let beside = if git_dir.file_name().is_some_and(|name| name == ".git") {
        format!("{}.git", path.display())
    } else {
        git_dir.display().to_string()
    };
    PathBuf::from(format!("{beside}.placing"))
}

/// Personal's old repository, every ref it has, in a bare one of its own
/// on this machine.
fn copy_here(
    vm: &Vm,
    keys: &Keys,
    files: &Files,
    path: &Path,
    format: &str,
    into: &Path,
) -> Result<()> {
    let parent = into.parent().context("a place to keep it")?;
    std::fs::create_dir_all(parent).with_context(|| format!("making {}", parent.display()))?;
    let branch = files
        .read_to_string(&peer::checkout_git_dir(files, path)?.join("HEAD"))
        .ok()
        .and_then(|head| match Head::parse(&head) {
            Some(Head::Branch(branch)) => Some(branch),
            _ => None,
        })
        .unwrap_or_else(|| "main".to_string());
    if !into.exists() {
        taste_git::cli::Git::exactly(parent, None).run(&[
            "init",
            "-q",
            "--bare",
            "-b",
            &branch,
            &format!("--object-format={format}"),
            &into.display().to_string(),
        ])?;
    }
    let refs = |out: &str| -> Vec<String> { out.lines().map(str::to_string).collect() };
    let there = files.exec(
        path,
        &words(&["git", "for-each-ref", "--format=%(refname)"]),
    )?;
    if !there.success() {
        bail!("listing its refs: {}", there.stderr_utf8().trim());
    }
    peer::copy_from_guest(into, vm, keys, path)?;
    // The original goes once this returns, so what it holds is looked at,
    // and not only that git was content with it.
    let here = refs(
        &taste_git::cli::Git::exactly(into, None).text(&["for-each-ref", "--format=%(refname)"])?,
    );
    let missing: Vec<String> = refs(&there.stdout_utf8())
        .into_iter()
        .filter(|name| !here.contains(name))
        .collect();
    if !missing.is_empty() {
        bail!(
            "the copy at {} lacks {}; nothing was replaced",
            into.display(),
            missing.join(", ")
        );
    }
    Ok(())
}

/// Personal's repository made the folder's, whole: `apart` says the two
/// are in different formats. What was done, in a sentence that names where
/// the old one is kept.
pub(crate) fn take_the_folders(
    peer: &Path,
    vm: &Vm,
    keys: &Keys,
    files: &Files,
    path: &Path,
    apart: &Apart,
    say: Say,
) -> Result<String> {
    let git = taste_git::GitWorkspace::discover(peer)
        .with_context(|| format!("{} is not a git working tree", peer.display()))?;
    say("your folder has a new repository; keeping Personal's old one before it takes it");

    let snapshot_ref = taste_git::snapshot_ref(EnvironmentId::primary().as_str());
    let snapshot = taste_git::snapshot::script(&snapshot_ref)?;
    let secs = peer::kept_stamp();
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "checkout".to_string());
    let kept = environment::env_dir(&vm.workspace_root, &EnvironmentId::primary())
        .join("replaced")
        .join(format!("{name}-{secs}.git"));

    // The new repository, in the folder's format, with the folder's
    // history in it.
    let there = run(
        files,
        path,
        "finding Personal's repository",
        "git rev-parse --absolute-git-dir",
        &[],
    )?;
    let Ran::Done(there) = there else {
        bail!("Personal's repository could not be found");
    };
    let staging = staging_beside(path, Path::new(&there));
    let at = staging.display().to_string();
    let standing = git.standing()?;
    let given_at = standing.head.clone();
    let (branch, tip) = match standing.head {
        Some(Head::Commit(oid)) => (String::new(), oid.to_string()),
        Some(Head::Branch(branch)) => {
            let tip = git.read_ref(&format!("refs/heads/{branch}"))?;
            (branch, tip.map(|oid| oid.to_string()).unwrap_or_default())
        }
        None => (
            standing
                .unborn
                .context("the folder's HEAD names neither a branch nor a commit")?,
            String::new(),
        ),
    };
    run(
        files,
        path,
        "making Personal's new repository",
        "rm -rf \"$1\" \"$1\".* && git init -q --bare --object-format=\"$2\" \"$1\"",
        &[&at, &apart.folder],
    )?;
    // The folder's uncommitted work travels as a snapshot, as a fresh
    // placement's does; the snapshot it replaces is pinned first.
    let dirty = !git.status()?.is_empty();
    if dirty {
        peer::keep_last_snapshot(&git)?;
        git.snapshot_worktree(&snapshot_ref)?;
    }
    let detached = format!("+{tip}:refs/taste/head");
    let mut refspecs: Vec<&str> = peer::PRIMARY_SEED_REFSPECS.to_vec();
    if branch.is_empty() {
        refspecs.push(&detached);
    }
    say("giving Personal your folder's new repository");
    let mut pace = ProgressPace::default();
    peer::push_to_guest_with_progress(
        peer,
        vm,
        keys,
        &staging,
        &refspecs,
        &mut |p: &GitProgress| {
            if pace.due(p) {
                say(&format!(
                    "giving Personal your folder's new repository: {}",
                    p.words()
                ));
            }
        },
    )?;

    // Copied, then exchanged only if it is still what was copied: an
    // agent at work in it moves it between the two, and it is copied
    // again.
    let theirs = if dirty { &snapshot_ref } else { &tip };
    let pin = format!("{LISTS_FN}{PIN_SCRIPT}");
    let exchange = format!("{LISTS_FN}{EXCHANGE_SCRIPT}");
    let dropped = format!("{LISTS_FN}{DROPPED_SCRIPT}");
    let mut exchanged = false;
    for _ in 0..5 {
        let pinned = run(
            files,
            path,
            "pinning Personal's work",
            &pin,
            &[&at, theirs, &snapshot_ref, &snapshot],
        )?;
        let Ran::Done(seen) = pinned else {
            bail!("Personal's work could not be pinned");
        };
        copy_here(vm, keys, files, path, &apart.personal, &kept)
            .context("keeping Personal's old repository on this machine")?;
        // And each repository inside it that the folder's has no place for.
        let dropped = run(
            files,
            path,
            "listing Personal's submodules",
            &dropped,
            &[&at, theirs, &snapshot_ref, &snapshot],
        )?;
        let Ran::Done(dropped) = dropped else {
            bail!("Personal's submodules could not be listed");
        };
        let mut words: Vec<String> = Vec::new();
        for sub in dropped.lines() {
            let there = path.join(sub);
            let pinned = run(
                files,
                &there,
                "pinning the work in one of Personal's submodules",
                &pin,
                &[&at, "", &snapshot_ref, &snapshot],
            )?;
            let Ran::Done(seen) = pinned else {
                bail!("the work in Personal's {sub} could not be pinned");
            };
            let format = files.exec(
                &there,
                &self::words(&["git", "rev-parse", "--show-object-format"]),
            )?;
            if !format.success() {
                bail!(
                    "reading the object format of Personal's {sub}: {}",
                    format.stderr_utf8().trim()
                );
            }
            let into = kept.with_extension("submodules").join(sub);
            copy_here(
                vm,
                keys,
                files,
                &there,
                format.stdout_utf8().trim(),
                &into.with_extension("git"),
            )
            .with_context(|| format!("keeping Personal's {sub} on this machine"))?;
            words.push(sub.to_string());
            words.push(seen);
        }
        let swapped = run(
            files,
            path,
            "giving Personal the folder's repository",
            &exchange,
            &[&at, theirs, &snapshot_ref, &snapshot, &branch, &tip, &seen]
                .into_iter()
                .chain(words.iter())
                .map(|word| word.as_str())
                .collect::<Vec<&str>>(),
        )?;
        if matches!(swapped, Ran::Done(_)) {
            exchanged = true;
            break;
        }
    }
    if !exchanged {
        bail!(
            "Personal kept changing while its old repository was being kept; the sync tries \
             again on the next change"
        );
    }
    // Personal has the folder as it was given, which is what the two agree
    // on: with nothing recorded, a branch Personal's agent switched to next
    // read as where the two began, and the folder was taken there off
    // commits of its own (the sync's simulation, seed 2000241).
    let given = if dirty {
        git.read_ref(&snapshot_ref)?
    } else {
        taste_git::Oid::parse(&tip).ok()
    };
    match (given, &given_at) {
        (Some(given), Some(head)) => git.record_given(given, head),
        _ => git.forget_agreement(),
    }
    .context("recording what Personal was given")?;
    // What the folder's side remembers of the repository that is gone.
    peer::forget_checkout(peer, &git)?;
    let formats = if apart.folder == apart.personal {
        String::new()
    } else {
        format!(
            " ({}, where Personal's was {})",
            format_name(&apart.folder),
            format_name(&apart.personal)
        )
    };
    let done = format!(
        "Your folder's repository was replaced with a new one{formats}, so Personal took yours. \
         Personal's old repository is kept at {}",
        kept.display()
    );
    tracing::info!("{}: {done}", vm.domain);
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_new_repository_is_built_beside_the_one_it_replaces() {
        assert_eq!(
            staging_beside(Path::new("/w/primary"), Path::new("/w/primary/.git")),
            Path::new("/w/primary.git.placing")
        );
        assert_eq!(
            staging_beside(
                Path::new("/w/primary/lib/x"),
                Path::new("/w/primary/.git/modules/x")
            ),
            Path::new("/w/primary/.git/modules/x.placing")
        );
    }
}
