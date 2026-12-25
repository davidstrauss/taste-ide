//! **A VM, recorded as synced at IDE exit.**
//!
//! A VM is left on disk when its window closes, so the next launch is a
//! warm boot rather than a fresh one. Each of those disks holds whatever
//! its guest wrote, though — a few projects opened once, weeks ago, were
//! enough for a new one to be refused a VM (2026-10-11: 43.9 GiB free, five
//! VMs, four of them idle since September). Deciding which of those disks
//! can go needs knowing what is on them, and only the IDE that owned a VM
//! knows that without booting it.
//!
//! So the owning IDE writes down what it found, on disk, where every other
//! IDE on this host can read it (David, 2026-10-11: "leave an indication on
//! disk for other IDE instances to know if the VM that was owned has no
//! unique data on it"). What it writes is a record of a fact, not a
//! verdict: **this VM's work was all synced back at IDE exit**, at a time,
//! with what was compared (David, 2026-12-02: "rather than VMs being marked
//! safe to delete, perhaps we should just mark them literally 'successfully
//! synced at IDE exit,' which is more literally true about what it shows").
//! That a disk may then be cleared for room follows from the fact, for as
//! long as it stays true.
//!
//! - **Recorded at the window's close**, after the last snapshot and sync
//!   ([`record_exit_sync`]). A VM is synced when every checkout on it, and
//!   every submodule in those, has its HEAD, every ref tip, and its working
//!   tree's tree in the repository the folder holds on this host, or, for
//!   an agent environment's checkout, in its peer here. Ignored files,
//!   volumes, and images are not counted: they are derived, and an
//!   environment IS its refs plus its config (ENVIRONMENTS → "Uncommitted
//!   work, backups, and artifacts"). The record names the time, the
//!   checkouts, and the SHA-256 of the guest's report it was judged on.
//! - **Withdrawn before the VM is used again**, by whichever IDE brings it
//!   up (`VmSession::bring_up`) — the one choke point every local VM
//!   passes on its way back into use.
//! - **Re-checked as the VM goes down** ([`recheck_script`]): agents and
//!   builds keep working after the IDE leaves (since 2026-12-02), so a VM
//!   synced at exit can stop being synced. The close leaves a re-check
//!   beside the record, which the close's watcher runs once the guest says
//!   it is due to power off — its work done, or its hours up
//!   (`provision::GUEST_IDLE_OFF_SCRIPT`): the same look with its containers
//!   stopped, which only costs nothing then, and the record taken back
//!   unless the report is byte for byte the one the close saw. Until that
//!   re-check has run, the record is not believed ([`still_clearable`]): a
//!   VM whose guest powered itself off with no watcher to ask may hold what
//!   its work wrote since, and is never cleared. A relaunch stops the
//!   watcher and finds the containers up.
//! - **Honoured by any IDE short of disk** ([`clear_for_room`],
//!   [`clear_for_floor`]): VMs synced at exit and confirmed since, shut off,
//!   and whose owner is not open go, least recently used first, until a new
//!   VM fits or the host is above its floor again — asked again at the
//!   moment each goes (`VmSession::dispose`). Any other disk is never
//!   touched; the refusal names it instead, with what would record it.
//! - **Retired when idle** ([`retire_idle`]): at any IDE's launch, a VM
//!   that may be cleared and has not run for [`IDLE_RETIREMENT`] goes
//!   whether or not the room is wanted, so disks do not pile up on a host
//!   that never runs short.
//!
//! The record is `<name>.synced-at-exit` beside the disk (`<name>.disposable`
//! before 2026-12-02, still read), and it names the disk's inode, so a disk
//! that was replaced under the same name does not inherit it.
//!
//! **The close looks without stopping anything.** It used to stop every
//! container first, so nothing could write after the look; but a relaunch
//! within the shutdown's grace — the common case — then found every job an
//! agent had left running killed (2026-10-11: a mail restore, twice). The
//! re-check above is what stopping them first bought.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::keys::Keys;
use crate::provision::{disks_dir, Vm, VmSession, VmState};

/// How long the look at one VM may take at close. The close has its own
/// budget, and a VM that does not answer in this is simply not recorded.
pub const MARK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// What a VM synced at IDE exit records. Read back to check it still
/// describes the disk beside it; the rest is for a person reading the
/// file.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Marker {
    domain: String,
    workspace_root: PathBuf,
    /// When the IDE found it synced, at its exit, in seconds since the
    /// epoch.
    #[serde(alias = "marked_at")]
    synced_at: u64,
    /// The disk's inode at the time: a disk made again under the same
    /// name is another disk.
    disk_inode: u64,
    /// The checkouts that were compared, by their place in the VM.
    checkouts: Vec<String>,
    /// What was compared, in words.
    #[serde(default)]
    compared: String,
    /// The SHA-256 of the guest's report it was judged on, which its
    /// re-check holds the guest to.
    #[serde(default)]
    report_sha256: String,
    /// What the look saw of Personal, the primary's checkout: what the
    /// folder's win on its return holds it to.
    #[serde(default)]
    personal: Option<Seen>,
}

/// What a close's look saw of a checkout: its HEAD's commit, and its
/// working tree's tree ([`WORKTREE_TREE_FN`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Seen {
    pub head: String,
    pub tree: String,
}

/// What a record says was compared.
const COMPARED: &str = "each checkout's and submodule's HEAD, every ref tip, and its working \
                        tree, against the folder and the environments' peers on this host";

/// Where a VM's record of being synced at exit lives: beside its disk.
pub fn marker_path(domain: &str) -> PathBuf {
    disks_dir().join(format!("{domain}.synced-at-exit"))
}

/// Where a record written before 2026-12-02 lives, read as one.
pub(crate) fn legacy_marker_path(domain: &str) -> PathBuf {
    disks_dir().join(format!("{domain}.disposable"))
}

/// Where a VM's re-check lives, beside its record: the script the close's
/// watcher runs before it powers the VM off ([`recheck_script`]).
pub fn recheck_path(domain: &str) -> PathBuf {
    disks_dir().join(format!("{domain}.recheck"))
}

/// The VMs this process brought back into use clean ([`note_return`]):
/// their window's close found nothing on them this machine lacked, and
/// nothing has changed on them since. What differs from the folder on such
/// a VM's return was done on this side, and wins
/// (`peer::give_checkout_the_folder`).
/// The record is a synchronization point: the close found Personal holding
/// nothing the folder lacks. Keyed to the power-off, it skipped the common
/// relaunch and kept a re-cloned folder standing as a divergence (David,
/// 2026-10-27: "The local copy is supposed to win when the VM diverges
/// (including no shared history) and the VM was already marked as safe to
/// delete"). But what the close left running — an agent in its turn, a
/// build — goes on writing to Personal after it, so the record says what
/// was true at the close and no later: a VM met still running is held to
/// the close's look taken again, never to a clock. Two minutes of grace
/// once let a relaunch 43 seconds after a close make Personal the folder's
/// over a commit an agent had made in between (2026-12-20). Personal's old
/// tip is kept either way.
/// Each with what its close saw of Personal, which the win is held to at
/// the moment it is made: a look on return is seconds before the win, and
/// an agent committed in those seconds (2026-12-20, 16:52:15, between the
/// bring-up and the win at 16:52:18).
static CLEAN_RETURNS: tracing_mutex::stdsync::Mutex<Vec<(String, Seen)>> =
    tracing_mutex::stdsync::Mutex::new(Vec::new());

/// A VM's record of its exit sync as its return into use found it: read
/// before the bring-up withdraws it ([`exit_record`]).
#[derive(Debug, Clone)]
pub struct ExitRecord {
    /// The SHA-256 of the report its close judged it on; empty in a
    /// record written before reports were kept.
    digest: String,
    /// Its re-check ran as it went down, its containers stopped, and found
    /// that report again.
    confirmed: bool,
    /// What the close saw of Personal; none in a record written before it
    /// was kept, which never comes back clean.
    personal: Option<Seen>,
}

/// `vm`'s record of its exit sync, if it has one, for [`note_return`].
pub fn exit_record(vm: &Vm) -> Option<ExitRecord> {
    let marker = read_marker(vm)?;
    Some(ExitRecord {
        digest: marker.report_sha256,
        confirmed: !recheck_path(&vm.domain).exists(),
        personal: marker.personal,
    })
}

/// The SHA-256 of `bytes`, in hex: what a report is known by.
fn hex_sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Whether a VM comes back clean: from shut off, when its re-check
/// confirmed the record as it went down; met running, when the look taken
/// again now (`looked_again`, the SHA-256 of its report, or none when the
/// guest did not answer) is the close's.
fn clean_return(record: &ExitRecord, was_running: bool, looked_again: Option<&str>) -> bool {
    if was_running {
        !record.digest.is_empty() && looked_again == Some(record.digest.as_str())
    } else {
        record.confirmed
    }
}

/// `vm` is back in use, as `record` (its [`exit_record`]) found it, and
/// `was_running` says whether it was met running — paused counts — or
/// started from shut off: remembered as clean when nothing on it can have
/// changed since its close's look ([`clean_return`]). Met running, that is
/// asked of the guest with the same look, which costs a fraction of a
/// second.
pub async fn note_return(vm: &Vm, record: Option<ExitRecord>, was_running: bool) {
    let Some(record) = record else {
        return;
    };
    let looked_again = if was_running && !record.digest.is_empty() {
        match tokio::time::timeout(MARK_TIMEOUT, look(vm, false)).await {
            Ok(Ok((_, stdout))) => Some(hex_sha256(&stdout)),
            _ => None,
        }
    } else {
        None
    };
    let personal = record.personal.clone();
    if let Some(seen) =
        personal.filter(|_| clean_return(&record, was_running, looked_again.as_deref()))
    {
        came_back_clean(&vm.domain, seen);
    } else {
        tracing::info!(
            "{}: recorded as synced at its window's close, but {}; the sync takes it as it \
             stands, overwriting nothing unasked",
            vm.domain,
            if was_running {
                "what ran on it since has changed it"
            } else {
                "it went down without its re-check confirming that"
            }
        );
    }
}

/// `domain` came back clean, `seen` what its close saw of Personal.
pub(crate) fn came_back_clean(domain: &str, seen: Seen) {
    let mut clean = CLEAN_RETURNS.lock().unwrap();
    clean.retain(|(d, _)| d != domain);
    clean.push((domain.to_string(), seen));
}

/// Whether `domain` came back clean and the folder's win that is owed for
/// it has not been made yet, with what its close saw of Personal, which the
/// win checks Personal against as it is made.
pub fn returned_clean(domain: &str) -> Option<Seen> {
    let clean = CLEAN_RETURNS.lock().unwrap();
    let (_, seen) = clean.iter().find(|(d, _)| d == domain)?;
    Some(seen.clone())
}

/// The win owed to `domain`'s clean return is made, or there was nothing
/// to it. Not said of one that failed: it is owed still, and the next pass
/// makes it before anything else, since a pass that went on without it
/// would bring what the user had replaced back into the folder.
pub fn settle_clean_return(domain: &str) {
    CLEAN_RETURNS.lock().unwrap().retain(|(d, _)| d != domain);
}

/// Take a VM's record of being synced at exit back: it is about to be
/// used, and what it holds is no longer known. Absent is the same as
/// withdrawn.
pub fn withdraw(domain: &str) {
    let _ = std::fs::remove_file(recheck_path(domain));
    let _ = std::fs::remove_file(legacy_marker_path(domain));
    match std::fs::remove_file(marker_path(domain)) {
        Ok(()) => tracing::info!("{domain}: no longer recorded as synced at exit — it is in use"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("{domain}: could not withdraw its record of the exit sync: {e}"),
    }
}

fn disk_inode(vm: &Vm) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(vm.disk_path()).ok().map(|m| m.ino())
}

/// Whether `vm` carries a record of being synced at exit that still
/// describes its disk — not whether it has been confirmed since
/// ([`still_clearable`]).
pub fn synced_at_exit(vm: &Vm) -> bool {
    read_marker(vm).is_some()
}

/// `vm`'s record, when it has one that still describes its disk.
fn read_marker(vm: &Vm) -> Option<Marker> {
    let disk = vm.disk_path();
    read_marker_at(&marker_path(&vm.domain), &vm.domain, &disk)
        .or_else(|| read_marker_at(&legacy_marker_path(&vm.domain), &vm.domain, &disk))
}

/// The record at `path`, when it is `domain`'s and names `disk`'s inode.
fn read_marker_at(path: &Path, domain: &str, disk: &Path) -> Option<Marker> {
    use std::os::unix::fs::MetadataExt;
    let text = std::fs::read_to_string(path).ok()?;
    let marker = serde_json::from_str::<Marker>(&text).ok()?;
    let inode = std::fs::metadata(disk).ok()?.ino();
    (marker.domain == domain && marker.disk_inode == inode).then_some(marker)
}

fn write_marker(
    vm: &Vm,
    checkouts: Vec<String>,
    report_sha256: &str,
    personal: Option<Seen>,
) -> Result<()> {
    write_marker_at(
        &marker_path(&vm.domain),
        vm,
        disk_inode(vm).context("the VM's disk is not there to record")?,
        checkouts,
        report_sha256,
        personal,
    )
}

fn write_marker_at(
    path: &Path,
    vm: &Vm,
    disk_inode: u64,
    checkouts: Vec<String>,
    report_sha256: &str,
    personal: Option<Seen>,
) -> Result<()> {
    let marker = Marker {
        domain: vm.domain.clone(),
        workspace_root: vm.workspace_root.clone(),
        synced_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        disk_inode,
        checkouts,
        compared: COMPARED.to_string(),
        report_sha256: report_sha256.to_string(),
        personal,
    };
    let path = path.to_path_buf();
    let part = path.with_extension("part");
    std::fs::write(&part, serde_json::to_string_pretty(&marker)? + "\n")
        .with_context(|| format!("writing {}", part.display()))?;
    std::fs::rename(&part, &path).with_context(|| format!("writing {}", path.display()))
}

/// The script run in the guest, as the guest user, to report what is on
/// it: per checkout under the workspace's directory and per submodule in
/// each, `CHECKOUT <place>`, then `OBJ <oid>` for HEAD and every ref tip,
/// and `TREE <oid>` for the working tree as `git add -A` would record it
/// — written through a throwaway index, so the checkout's own index and
/// working tree are not touched. `FAIL <what>` where a question could not
/// be answered, and `END` last, so a report cut short is not read as a
/// short one. `NONE` when the VM never had a checkout placed.
///
/// With `stop_containers`, the guest's containers are stopped first, so
/// nothing the project runs writes after the look — with two seconds'
/// grace, not podman's ten: the IDE's own containers run `sleep infinity`,
/// which ignores the polite signal, so every stop waited the whole grace out
/// and the close sat on this step for it.
///
/// Its git runs none of the repository's commands, as the files service's
/// does (`keeper.rs`): attributes from the empty tree, every filter driver a
/// checkout's config defines a passthrough, no fsmonitor, no hooks. And it
/// records the working tree's own bytes, which is how the snapshots this
/// is compared with were taken: under `eol=lf` a CRLF file hashed as its LF
/// form here, a tree no snapshot had, and the VM was kept for content it did
/// not have; a filter the guest could not run (nbstripout's, from
/// `.git/info/attributes`) failed the look outright, and the VM was never
/// marked (2026-10-11).
/// Shell functions the look and the folder's win share: `passthrough DIR`,
/// each filter driver a checkout defines made a passthrough for its git,
/// and `worktree_tree DIR`, the tree of DIR's working tree as `git add -A`
/// would stage it — its own index copied, no attributes in force, so no
/// filter or conversion of the checkout's can make the same files read
/// differently — printed, or nothing and a failure. What the close's look
/// recorded of Personal is what the win holds it to (`peer::give_checkout_the_folder`),
/// so the two compute it with the same text.
///
/// It is run after [`taste_git::snapshot::ADD_ALL_FN`] ([`worktree_tree_fn`]).
const WORKTREE_TREE_FN: &str = r#"passthrough() {
  git -C "$1" config --name-only --get-regexp '^filter\..*\.(clean|smudge|process|required)$' 2>/dev/null \
    | sed 's/\.[^.]*$//' | sort -u \
    | while IFS= read -r f; do printf -- '-c %s.clean=cat -c %s.smudge=cat -c %s.process= -c %s.required=false\n' "$f" "$f" "$f" "$f"; done
}
worktree_tree() {
  # The empty tree in the checkout's own object format, asked with no
  # attribute source in force: a SHA-256 checkout refuses the SHA-1 name.
  GIT_ATTR_SOURCE=$(env -u GIT_ATTR_SOURCE git -C "$1" hash-object -t tree --stdin </dev/null) \
    || GIT_ATTR_SOURCE=4b825dc642cb6eb9a060e54bf8d69288fbee4904
  export GIT_ATTR_SOURCE
  real=$(git -C "$1" rev-parse --git-path index)
  # From the root, since each git below runs in DIR and reads it from there.
  case "$real" in /*) ;; *) real="$(cd "$1" && pwd)/$real" ;; esac
  # Beside the index, never in /tmp: the files service, where the folder's
  # win asks this, cannot write there, so the win took every Personal for
  # one that had changed, and never landed (2026-12-24).
  idx=$(mktemp "$(dirname "$real")/taste-tree-index.XXXXXX") || return 1
  # The checkout's index to start from; none, and the scratch one goes too:
  # an empty file is not an index, and git refuses it.
  # With its times: a git reads a file again whose own time is no older than
  # the index's, and a copy newer than both hid an edit of the same length
  # made in the second the index was written.
  if [ -f "$real" ]; then cp -p "$real" "$idx" || return 1; else rm -f "$idx"; fi
  # Word-split on purpose: one `-c` pair per word; a driver's name with a
  # space in it is not one git would take either.
  git -C "$1" config --name-only --get-regexp '^filter\..*' >/dev/null 2>&1 || [ "$?" = 1 ] || return 1
  safe=$(passthrough "$1")
  # shellcheck disable=SC2086
  if ( export GIT_INDEX_FILE="$idx"; add_all git $safe -C "$1" ) >/dev/null 2>&1 \
     && t=$(GIT_INDEX_FILE="$idx" git $safe -C "$1" write-tree); then
    rm -f "$idx"; echo "$t"
  else
    rm -f "$idx"; return 1
  fi
}
"#;

/// [`WORKTREE_TREE_FN`], with what it calls.
pub(crate) fn worktree_tree_fn() -> String {
    format!("{}{WORKTREE_TREE_FN}", taste_git::snapshot::ADD_ALL_FN)
}

fn report_script(workspace_dir: &Path, stop_containers: bool) -> String {
    let stop = if stop_containers {
        "podman stop --all --time 2 >/dev/null 2>&1 || true\n"
    } else {
        ""
    };
    format!(
        r#"set -u
{stop}cd '{dir}' 2>/dev/null || {{ echo NONE; echo END; exit 0; }}
export GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0=core.fsmonitor GIT_CONFIG_VALUE_0=false
export GIT_CONFIG_KEY_1=core.hooksPath GIT_CONFIG_VALUE_1=/dev/null
{tree_fn}report() {{
  echo "CHECKOUT $2"
  # Exit 1 is a branch with no commit yet; any other failure is one, and
  # a commit HEAD alone holds must not go unreported.
  h=$(git -C "$1" rev-parse -q --verify HEAD) || [ "$?" = 1 ] || echo "FAIL $2: its HEAD could not be read"
  [ -z "$h" ] || {{ echo "OBJ $h"; echo "HEAD $h"; }}
  git -C "$1" for-each-ref --format='OBJ %(objectname)' || echo "FAIL $2: its refs could not be listed"
  if t=$(worktree_tree "$1"); then
    echo "TREE $t"
  else
    echo "FAIL $2: its working tree could not be read"
  fi
}}
# The submodules cloned in one checkout, and in each of those, by the
# index's own record of them: `git submodule foreach` needs a .gitmodules
# that names each, and one it stopped at left the rest unreported, their
# work with them, on a VM then called synced.
below() {{
  if ! subs=$(git -C "$1" -c core.quotePath=false ls-files --stage); then
    echo "FAIL $1: its submodules could not be listed"; return 0
  fi
  printf '%s\n' "$subs" | sed -n 's/^160000 [^	]*	//p' | while IFS= read -r s; do
    [ -e "$1/$s/.git" ] || continue
    report "$1/$s" "$1/$s"
    below "$1/$s"
  done
  # A repository git does not track here, one an agent cloned: listed with
  # a slash after it, and what is in it is in no look at this checkout.
  if ! own=$(git -C "$1" -c core.quotePath=false ls-files -o --exclude-standard); then
    echo "FAIL $1: its own repositories could not be listed"; return 0
  fi
  printf '%s\n' "$own" | sed -n 's,/$,,p' | while IFS= read -r s; do
    [ -e "$1/$s/.git" ] || continue
    report "$1/$s" "$1/$s"
    below "$1/$s"
  done
}}
# The repositories git keeps of submodules taken out, whose commits and
# stashes are there alone: the tips of each that no remote's branch reaches,
# since what one does came from this machine.
taken_out() {{
  gd=$(git -C "$1" rev-parse --absolute-git-dir) || {{ echo "FAIL $1: its git directory could not be read"; return 0; }}
  [ -d "$gd/modules" ] || return 0
  find "$gd/modules" -name HEAD -type f ! -path '*/logs/*' ! -path '*/refs/*' | sort | while IFS= read -r m; do
    m=${{m%/HEAD}}
    [ -d "$m/objects" ] || continue
    at=$(git config -f "$m/config" --get core.worktree) || [ "$?" = 1 ] || {{ echo "FAIL $1: a submodule taken out could not be read"; continue; }}
    case "$at" in ''|/*) ;; *) at="$m/$at" ;; esac
    [ -z "$at" ] || [ ! -e "$at/.git" ] || continue
    if ! tips=$(git --git-dir="$m" --work-tree="$m" for-each-ref --format='%(objectname)' refs/heads refs/stash refs/taste/kept/met-*); then
      echo "FAIL $1: a submodule taken out could not be read"; continue
    fi
    for tip in $tips; do
      only=$(git --git-dir="$m" --work-tree="$m" rev-list -n1 "$tip" --not --remotes) \
        || {{ echo "FAIL $1: a submodule taken out could not be read"; break; }}
      [ -z "$only" ] || echo "OUT $1 $tip ${{m#"$gd/modules/"}}"
    done
  done
}}
for c in */; do
  c=${{c%/}}
  # A checkout being built, or one an unfinished placement left and the
  # next set aside (registry.rs, `staging_path`): neither holds anything
  # its source does not.
  case "$c" in *.placing|*.partial-*) continue ;; esac
  [ -e "$c/.git" ] || continue
  report "$c" "$c"
  below "$c"
  taken_out "$c"
done
echo END
"#,
        dir = workspace_dir.display(),
        tree_fn = worktree_tree_fn(),
    )
}

/// The re-check the close's watcher runs for a VM synced at exit just
/// before it powers it off (`provision::DEFERRED_SHUTDOWN_SCRIPT`): the same
/// look, with the containers stopped now, since the VM is going down; the
/// record taken back unless the report is the one the close's look saw
/// (`digest`, the SHA-256 of its output) — whatever moved on the VM since
/// the exit, it is no longer synced. A guest that does not answer reports
/// nothing, which is not that report either. It removes itself — and until
/// it has, the record is not believed ([`still_clearable`]): a VM that
/// went down without it, its guest powering itself off with no watcher to
/// ask, may have been written to after the close's look, by the work the
/// guest kept running. Run with `due`, it only asks the guest whether it is
/// due to power off (`provision::GUEST_IDLE_STATE`), and says so by its
/// exit.
pub fn recheck_script(vm: &Vm, digest: &str) -> String {
    let keys = Keys::for_workspace(&vm.workspace_root);
    let quote = |arg: &str| format!("'{}'", arg.replace('\'', "'\\''"));
    let ssh: Vec<String> = keys
        .ssh_args(vm.ssh, ["sh", "-s"])
        .iter()
        .map(|arg| quote(arg))
        .collect();
    let look = report_script(
        &crate::provision::guest_workspace_dir(&vm.workspace_root),
        true,
    );
    recheck_text(
        &vm.domain,
        &format!("ssh {}", ssh.join(" ")),
        &look,
        digest,
        &[&marker_path(&vm.domain), &legacy_marker_path(&vm.domain)],
    )
}

/// [`recheck_script`] with what it runs `look` through spelled out:
/// `remote` is a shell command that runs the script on its stdin.
fn recheck_text(domain: &str, remote: &str, look: &str, digest: &str, markers: &[&Path]) -> String {
    let quote = |arg: &str| format!("'{}'", arg.replace('\'', "'\\''"));
    let markers: Vec<String> = markers
        .iter()
        .map(|marker| quote(&marker.display().to_string()))
        .collect();
    format!(
        "# taste-ide: before {domain} goes down, confirm it is still as synced as at IDE exit\n\
         # (with `due`: only whether its guest is due to power off)\n\
         if [ \"${{1:-}}\" = due ]; then\n\
         echo 'cat {state}' | {remote} 2>/dev/null | grep -qx 'due=yes'; exit $?\n\
         fi\n\
         got=$({remote} <<'TASTE_REPORT_EOF' | sha256sum | cut -d' ' -f1\n\
         {look}TASTE_REPORT_EOF\n\
         )\n\
         [ \"$got\" = {digest} ] || rm -f {markers}\n\
         rm -f \"$0\"\n",
        digest = quote(digest),
        markers = markers.join(" "),
        state = crate::provision::GUEST_IDLE_STATE,
    )
}

/// One checkout's part of a report.
#[derive(Debug, Default, PartialEq, Eq)]
struct Checkout {
    place: String,
    /// What its HEAD names, when it names a commit.
    head: Option<String>,
    commits: Vec<String>,
    tree: Option<String>,
}

/// A report read: its checkouts, and what could not be answered.
#[derive(Debug, Default, PartialEq, Eq)]
struct Report {
    checkouts: Vec<Checkout>,
    /// Tips in the repositories git keeps of submodules taken out: the
    /// checkout, the submodule's name, and the commit.
    taken_out: Vec<(String, String, String)>,
    failures: Vec<String>,
}

impl Report {
    /// What it says of Personal, the primary's checkout.
    fn personal(&self) -> Option<Seen> {
        let checkout = self.checkouts.iter().find(|c| c.place == "primary")?;
        Some(Seen {
            head: checkout.head.clone()?,
            tree: checkout.tree.clone()?,
        })
    }
}

/// The close's look at the VM's directory `dir`, on this machine: the
/// digest of its report, what of it `workspace_root` lacks, and Personal.
#[cfg(test)]
pub(crate) fn look_for_tests(
    dir: &Path,
    workspace_root: &Path,
) -> Result<(String, Vec<String>, Option<Seen>)> {
    let out = std::process::Command::new("sh")
        .args(["-c", &report_script(dir, false)])
        .output()?;
    let report = parse_report(&String::from_utf8_lossy(&out.stdout))?;
    Ok((
        hex_sha256(&out.stdout),
        unique_here(&report, workspace_root),
        report.personal(),
    ))
}

fn parse_report(text: &str) -> Result<Report> {
    let mut report = Report::default();
    let mut ended = false;
    for line in text.lines() {
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        match word {
            "CHECKOUT" => report.checkouts.push(Checkout {
                place: rest.to_string(),
                ..Checkout::default()
            }),
            "HEAD" => {
                let Some(checkout) = report.checkouts.last_mut() else {
                    anyhow::bail!("the guest's report named a HEAD before a checkout");
                };
                checkout.head = Some(rest.to_string());
            }
            "OBJ" | "TREE" => {
                let Some(checkout) = report.checkouts.last_mut() else {
                    anyhow::bail!("the guest's report named an object before a checkout");
                };
                if word == "OBJ" {
                    checkout.commits.push(rest.to_string());
                } else {
                    checkout.tree = Some(rest.to_string());
                }
            }
            "OUT" => {
                let mut words = rest.splitn(3, ' ');
                let (Some(place), Some(oid), Some(name)) =
                    (words.next(), words.next(), words.next())
                else {
                    anyhow::bail!("the guest's report of a submodule taken out was cut short");
                };
                report
                    .taken_out
                    .push((place.into(), name.into(), oid.into()));
            }
            "FAIL" => report.failures.push(rest.to_string()),
            "END" => ended = true,
            _ => {}
        }
    }
    if !ended {
        anyhow::bail!("the guest's report was cut short");
    }
    Ok(report)
}

/// What on a VM this host does not have, by checkout, in words; empty
/// when nothing. A checkout's place is `<environment>[/<submodule path>]`,
/// and the repository it is held to is `root`'s — or, for a submodule,
/// the clone at the same path under it.
fn unique_content(report: &Report, root: &Path) -> Vec<String> {
    unique_in(report, |_| vec![root.to_path_buf()])
}

/// [`unique_content`] for a whole workspace's VM: an agent environment's
/// checkout is held to its peer here as well as to the folder, since its
/// commits and snapshots are fetched into the peer and the folder holds
/// only the branches it publishes. Held to the folder alone, no VM with an
/// agent environment on it could be marked unless its branch had been
/// published (2026-10-22: both of a project's VMs kept for "1 commit not
/// on this machine" and uncommitted changes, all of it in the peers, and
/// 43 GiB marked once the peers were asked).
fn unique_here(report: &Report, workspace_root: &Path) -> Vec<String> {
    unique_in(report, |env| {
        let mut roots = Vec::new();
        if let Ok(id) = taste_core::environment::EnvironmentId::parse(env) {
            if !id.is_primary() {
                roots.push(taste_core::environment::env_dir(workspace_root, &id).join("repo"));
            }
        }
        roots.push(workspace_root.to_path_buf());
        roots
    })
}

/// What a repository of this machine's holds: what its refs name and
/// reach, and not each object that happens to be in it. A clone of a folder
/// on the same disk brings objects nothing in it names, and git deletes
/// such an object once it is old enough; a VM was called synced over one
/// (the sync's simulation, seed 2000245).
struct Holdings {
    git: taste_git::cli::Git,
    /// What comes before a command for it to be this repository's.
    from: &'static [&'static str],
    /// The objects its refs name, and their trees.
    named: std::collections::HashSet<String>,
}

impl Holdings {
    fn of(git: taste_git::cli::Git, from: &'static [&'static str]) -> Result<Self> {
        let mut holdings = Self {
            git,
            from,
            named: Default::default(),
        };
        let listed = holdings.run(&["for-each-ref", "--format=%(objectname) %(tree)"])?;
        holdings.named = listed.split_whitespace().map(str::to_string).collect();
        Ok(holdings)
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        self.git.text(&[self.from, args].concat())
    }

    /// Whether `oid` is held here, a ref given to one that is here and that
    /// no ref reaches.
    fn hold(&self, oid: &str) -> Result<bool> {
        if self.named.contains(oid) {
            return Ok(true);
        }
        let there = self
            .git
            .output(&[self.from, &["cat-file", "-e", oid]].concat(), None)?;
        if !there.status.success() {
            return Ok(false);
        }
        let is_commit = self.run(&["cat-file", "-t", oid])? == "commit";
        if is_commit
            && self
                .run(&["rev-list", "-n1", oid, "--not", "--all"])?
                .is_empty()
        {
            return Ok(true);
        }
        let name = format!("refs/taste/kept/held/{oid}");
        self.run(&["update-ref", &name, oid])?;
        Ok(true)
    }
}

/// What on a VM is in none of the repositories `roots` names for a
/// checkout's environment, in words: an object any one of them holds
/// ([`Holdings`]) is on this machine.
fn unique_in(report: &Report, roots: impl Fn(&str) -> Vec<PathBuf>) -> Vec<String> {
    let mut reasons = report.failures.clone();
    for checkout in &report.checkouts {
        let mut parts = checkout.place.split('/');
        let env = parts.next().unwrap_or_default();
        let sub: PathBuf = parts.collect();
        let hosts: Vec<PathBuf> = roots(env).iter().map(|root| root.join(&sub)).collect();
        let repositories: Vec<taste_git::GitWorkspace> = hosts
            .iter()
            .filter_map(|host| {
                taste_git::GitWorkspace::discover(host)
                    .filter(|git| git.workdir().canonicalize().ok() == host.canonicalize().ok())
            })
            .collect();
        if repositories.is_empty() {
            reasons.push(format!(
                "{}: no repository at {} on this machine",
                checkout.place,
                hosts
                    .last()
                    .map_or_else(String::new, |h| h.display().to_string())
            ));
            continue;
        }
        let holdings: Result<Vec<Holdings>> = repositories
            .iter()
            .map(|git| Holdings::of(git.git().clone(), &[]))
            .collect();
        let holdings = match holdings {
            Ok(holdings) => holdings,
            Err(e) => {
                reasons.push(format!(
                    "{}: what this machine has could not be read: {e:#}",
                    checkout.place
                ));
                continue;
            }
        };
        // One that could not be asked about is not one that is here.
        let has = |oid: &str| {
            holdings.iter().any(|here| {
                here.hold(oid).unwrap_or_else(|e| {
                    tracing::warn!("asking whether {oid} is on this machine: {e:#}");
                    false
                })
            })
        };
        let missing = checkout.commits.iter().filter(|oid| !has(oid)).count();
        if missing > 0 {
            reasons.push(format!(
                "{}: {missing} commit{} not on this machine",
                checkout.place,
                if missing == 1 { "" } else { "s" }
            ));
        }
        match &checkout.tree {
            Some(tree) if has(tree) => {}
            Some(_) => reasons.push(format!(
                "{}: uncommitted changes not on this machine",
                checkout.place
            )),
            None => reasons.push(format!("{}: its working tree was not read", checkout.place)),
        }
    }
    // Here as git keeps it once taken out, or still in its place.
    let mut unheld: std::collections::BTreeMap<(&str, &str), usize> = Default::default();
    for (place, name, oid) in &report.taken_out {
        let held = roots(place).iter().any(|root| {
            let kept = root.join(".git/modules").join(name);
            // Its work tree said to be itself: the one its config names is
            // gone, and git goes there before it does anything.
            let asked: [(PathBuf, &'static [&'static str]); 2] = [
                (kept, &["--git-dir=.", "--work-tree=."]),
                (root.join(name), &[]),
            ];
            asked
                .iter()
                .filter(|(dir, _)| dir.join("HEAD").is_file() || dir.join(".git").exists())
                .any(|(dir, from)| {
                    Holdings::of(taste_git::cli::Git::exactly(dir, None), from)
                        .and_then(|here| here.hold(oid))
                        .unwrap_or_else(|e| {
                            tracing::warn!("asking whether {oid} is on this machine: {e:#}");
                            false
                        })
                })
        });
        if !held {
            *unheld.entry((place, name)).or_default() += 1;
        }
    }
    for ((place, name), count) in unheld {
        reasons.push(format!(
            "{place}: {count} commit{} of the submodule {name}, taken out there, not on this \
             machine",
            if count == 1 { "" } else { "s" }
        ));
    }
    reasons
}

/// What a look at a VM came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Synced: everything on it is on this machine, recorded so.
    Synced { checkouts: usize },
    /// Not synced, and what this machine lacks.
    NotSynced { reasons: Vec<String> },
}

/// Look at a running VM — stopping its containers first when asked — and
/// record it as synced when nothing on it is missing here, or take back
/// any record it had when something is. With `recheck`, the re-check is
/// written first and the record after it, so a record is never on disk
/// without the re-check that is to confirm it.
pub async fn look_and_record(vm: &Vm, stop_containers: bool, recheck: bool) -> Result<Verdict> {
    let (report, stdout) = match look(vm, stop_containers).await {
        Ok(look) => look,
        Err(e) => {
            withdraw(&vm.domain);
            return Err(e);
        }
    };
    let reasons = unique_here(&report, &vm.workspace_root);
    if reasons.is_empty() {
        let places: Vec<String> = report.checkouts.iter().map(|c| c.place.clone()).collect();
        let count = places.len();
        let digest = hex_sha256(&stdout);
        let personal = report.personal();
        if recheck {
            let path = recheck_path(&vm.domain);
            std::fs::write(&path, recheck_script(vm, &digest))
                .with_context(|| format!("writing {}", path.display()))?;
        }
        write_marker(vm, places, &digest, personal)?;
        Ok(Verdict::Synced { checkouts: count })
    } else {
        withdraw(&vm.domain);
        Ok(Verdict::NotSynced { reasons })
    }
}

/// What `env`'s checkout on `vm` — and the submodules in it — holds that
/// its peer here, `peer`, lacks, in words; empty when nothing, or when it
/// has no checkout there. The peer, not the folder, because an agent
/// environment's commits and snapshots are fetched into its own (the
/// folder holds only the branches it publishes); the primary's peer is
/// the folder. A submodule of an agent environment's is held to a clone
/// its refs-only peer does not have, so its old checkout is kept: safe,
/// at a VM's cost. A move asks this of the VM it leaves before it deletes
/// the old copy (2026-10-22's audit: deleted unchecked, what was written
/// after the move's snapshot went with it). The VM's containers are left
/// running and no marker is written or taken back: other environments may
/// still be using it.
pub async fn unique_to(vm: &Vm, env: &str, peer: &Path) -> Result<Vec<String>> {
    let (report, _) = look(vm, false).await?;
    let mine = |place: &str| place == env || place.starts_with(&format!("{env}/"));
    let report = Report {
        checkouts: report
            .checkouts
            .into_iter()
            .filter(|checkout| mine(&checkout.place))
            .collect(),
        taken_out: report
            .taken_out
            .into_iter()
            .filter(|(place, ..)| mine(place))
            .collect(),
        failures: report
            .failures
            .into_iter()
            .filter(|failure| mine(failure.split(':').next().unwrap_or_default()))
            .collect(),
    };
    Ok(unique_content(&report, peer))
}

/// The look itself: the report script run in the guest over ssh, its
/// report read, and its output kept for a digest.
async fn look(vm: &Vm, stop_containers: bool) -> Result<(Report, Vec<u8>)> {
    let script = report_script(
        &crate::provision::guest_workspace_dir(&vm.workspace_root),
        stop_containers,
    );
    let keys = Keys::for_workspace(&vm.workspace_root);
    let (program, argv) = keys.ssh_argv(vm.ssh, ["sh", "-s"]);
    let mut child = tokio::process::Command::new(&program)
        .args(&argv)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("running sh in the guest")?;
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        stdin.write_all(script.as_bytes()).await?;
    }
    let output = child.wait_with_output().await?;
    if !output.status.success() {
        anyhow::bail!(
            "the guest did not report: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let report = parse_report(&String::from_utf8_lossy(&output.stdout))?;
    Ok((report, output.stdout))
}

/// The window's close: every running VM of the workspace looked at as it
/// runs, and recorded as synced at exit when nothing on it is missing here
/// — the record to be confirmed, with the containers stopped, as the VM
/// goes down ([`recheck_script`]). A VM that does not answer within
/// [`MARK_TIMEOUT`] is left as it is — unrecorded, since bringing it up
/// withdrew any record it had.
pub async fn record_exit_sync(workspace_root: &Path) -> Vec<(String, Result<Verdict>)> {
    let prefix = crate::provision::vm_prefix(workspace_root);
    let vms = match VmSession::new().list_all().await {
        Ok(vms) => vms,
        Err(e) => return vec![(String::new(), Err(e))],
    };
    // All at once: each VM is its own machine, and the close waits on the
    // slowest of them rather than on their sum.
    let mut looks = tokio::task::JoinSet::new();
    for vm in vms
        .into_iter()
        .filter(|vm| vm.domain.starts_with(&prefix) && vm.state == VmState::Running)
    {
        looks.spawn(async move {
            let verdict =
                match tokio::time::timeout(MARK_TIMEOUT, look_and_record(&vm, false, true)).await {
                    Ok(verdict) => verdict,
                    Err(_) => Err(anyhow::anyhow!(
                        "did not answer within {}s",
                        MARK_TIMEOUT.as_secs()
                    )),
                };
            (vm.domain, verdict)
        });
    }
    let mut verdicts = Vec::new();
    while let Some(done) = looks.join_next().await {
        if let Ok(verdict) = done {
            verdicts.push(verdict);
        }
    }
    verdicts.sort_by(|a, b| a.0.cmp(&b.0));
    verdicts
}

/// A VM on this host that may be removed to make room: shut off, synced
/// at exit and confirmed since by its re-check, and not owned by an IDE
/// that is open — which could bring it up at any moment, and would
/// withdraw the record as it did.
fn may_clear(vm: &Vm) -> bool {
    vm.state == VmState::ShutOff && still_clearable(vm)
}

/// A VM's re-check, run now — before something other than the close's
/// watcher stops it, as a launch's sweep of other projects' VMs does — so
/// its record of the exit sync is confirmed or taken back, as the watcher
/// would have (`recheck_script`). Nothing when it has none. At most a
/// minute.
pub async fn run_recheck(domain: &str) {
    let path = recheck_path(domain);
    if !path.exists() {
        return;
    }
    // On the host, as the watcher runs it: its ssh needs no way out of a
    // sandbox.
    let (program, args) = taste_core::podman::host_argv(
        taste_core::podman::sandboxed(),
        "sh",
        [path.display().to_string()],
    );
    let ran = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await;
    if !matches!(ran, Ok(Ok(status)) if status.success()) {
        tracing::warn!("{domain}: the re-check of its exit sync did not finish");
    }
}

/// Whether `vm` may be cleared, as of now: synced at exit, that confirmed
/// since — its re-check has run, which takes the record back when the
/// VM's state moved after the exit — and no open window owns it. What a
/// disposal asks again at the moment it removes the VM
/// (`VmSession::dispose`), after [`may_clear`] chose it from a listing a
/// while before.
pub(crate) fn still_clearable(vm: &Vm) -> bool {
    let held = !vm.workspace_root.as_os_str().is_empty()
        && taste_core::instance::held_elsewhere(&vm.workspace_root);
    clearable_in(&disks_dir(), &vm.domain, &vm.disk_path(), held)
}

/// [`still_clearable`] for a VM whose files are in `dir`, its disk at
/// `disk`, and whose owner is open when `held`.
fn clearable_in(dir: &Path, domain: &str, disk: &Path, held: bool) -> bool {
    let recorded = read_marker_at(&dir.join(format!("{domain}.synced-at-exit")), domain, disk)
        .or_else(|| read_marker_at(&dir.join(format!("{domain}.disposable")), domain, disk))
        .is_some();
    recorded && !dir.join(format!("{domain}.recheck")).exists() && !held
}

fn allocated(vm: &Vm) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(vm.disk_path()).map_or(0, |m| m.blocks() * 512)
}

/// When a VM was last used: its disk's modification time. A running guest
/// writes its disk throughout, and its shutdown writes it last, so this is
/// when it last ran — whoever recorded it, and however (David, 2026-10-11:
/// "prune using LRU VMs until it has enough space"). A disk whose time
/// cannot be read sorts first.
fn last_used(vm: &Vm) -> std::time::SystemTime {
    std::fs::metadata(vm.disk_path())
        .and_then(|m| m.modified())
        .unwrap_or(std::time::UNIX_EPOCH)
}

/// `vms` in the order they are cleared: least recently used first.
fn oldest_first(vms: &mut [Vm], used: impl Fn(&Vm) -> std::time::SystemTime) {
    vms.sort_by_key(|vm| used(vm));
}

fn gib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0 * 1024.0)
}

/// Room on the host for a new VM ([`crate::sizing::room_for_new_vm`]),
/// made first when there is not enough: the running guests trimmed, which
/// hands back what they have freed (`VmSession::trim_guests`), then VMs
/// synced at exit that may go
/// ([`may_clear`]) are removed, least recently used first ([`last_used`]),
/// until the new one fits — and then the base images no disk is built on
/// any more. Still short, the refusal names the VMs that were kept and
/// what would sync them.
pub async fn clear_for_room(session: &VmSession) -> Result<()> {
    let dir = disks_dir();
    let first = match crate::sizing::room_for_new_vm(&dir) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    // What the running guests have freed first: it costs nobody anything.
    if session.trim_guests().await > 0 && crate::sizing::room_for_new_vm(&dir).is_ok() {
        return Ok(());
    }
    let mut vms = session.list_all().await.unwrap_or_default();
    oldest_first(&mut vms, last_used);
    let mut cleared = false;
    for vm in vms.iter().filter(|vm| may_clear(vm)) {
        let size = allocated(vm);
        match session.dispose(vm).await {
            Ok(false) => kept_in_use(&vm.domain),
            Ok(true) => {
                cleared = true;
                session.say(
                    &vm.domain,
                    format!(
                        "removed to make room: {:.1} GiB, its work all synced here when its IDE \
                         exited and nothing changed on it since ({})",
                        gib(size),
                        folder_name(&vm.workspace_root)
                    ),
                );
            }
            Err(e) => tracing::warn!("{}: could not be removed to make room: {e:#}", vm.domain),
        }
        if crate::sizing::room_for_new_vm(&dir).is_ok() {
            break;
        }
    }
    if cleared {
        let freed = crate::guest::prune_unused_bases();
        if freed > 0 {
            tracing::info!(
                "removed base images no VM is built on: {:.1} GiB",
                gib(freed)
            );
        }
    }
    match crate::sizing::room_for_new_vm(&dir) {
        Ok(()) => Ok(()),
        Err(still) => {
            let kept = kept_summary(&session.list_all().await.unwrap_or_default());
            let error = if cleared { still } else { first };
            Err(match kept {
                Some(kept) => anyhow::anyhow!("{error:#}; {kept}"),
                None => error,
            })
        }
    }
}

/// The host above its floor again while `vm` runs ([`crate::sizing::
/// host_short`]), as [`clear_for_room`] makes room for a new VM: the running
/// guests trimmed first (`VmSession::trim_guests`), then VMs synced at exit
/// that may go ([`may_clear`]) — shut off, held by no open window — removed, least
/// recently used first, until it is. Every VM's disk takes from the
/// host as its guest writes, so a running VM whose build is filling the
/// host is helped by the VMs nobody is using giving their room back
/// (2026-11-13: a Rails project's image build ran out of space while
/// fourteen other disks sat idle). `Err` says why the host is still short:
/// the VMs that were kept, and what would sync them.
pub async fn clear_for_floor(session: &VmSession, vm: &Vm) -> std::result::Result<(), String> {
    let dir = disks_dir();
    if !crate::sizing::host_short(&dir) {
        return Ok(());
    }
    // What the running guests have freed first: it costs nobody anything.
    if session.trim_guests().await > 0 && !crate::sizing::host_short(&dir) {
        return Ok(());
    }
    let mut vms = session.list_all().await.unwrap_or_default();
    oldest_first(&mut vms, last_used);
    let mut cleared = false;
    for other in vms.iter().filter(|o| o.domain != vm.domain && may_clear(o)) {
        let size = allocated(other);
        match session.dispose(other).await {
            Ok(false) => kept_in_use(&other.domain),
            Ok(true) => {
                cleared = true;
                session.say(
                    &other.domain,
                    format!(
                        "removed to make room for {}'s VM to write: {:.1} GiB, its work all \
                         synced here when its IDE exited and nothing changed on it since ({})",
                        folder_name(&vm.workspace_root),
                        gib(size),
                        folder_name(&other.workspace_root)
                    ),
                );
            }
            Err(e) => tracing::warn!("{}: could not be removed to make room: {e:#}", other.domain),
        }
        if !crate::sizing::host_short(&dir) {
            break;
        }
    }
    if cleared {
        crate::guest::prune_unused_bases();
    }
    if !crate::sizing::host_short(&dir) {
        return Ok(());
    }
    let others: Vec<Vm> = session
        .list_all()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|o| o.domain != vm.domain)
        .collect();
    Err(match kept_summary(&others) {
        Some(kept) => format!("other VMs' disks hold room, {kept}"),
        None => "no other VM's room can be given back".to_string(),
    })
}

/// How long a VM synced at exit sits unused before any IDE's launch removes it,
/// room or no room. Room alone never came: a host with a hundred gigabytes
/// free kept every VM it had ever made, and the disk filled with machines
/// nobody had booted in weeks (David, 2026-10-22: "How can we clean up the
/// disk of junk and keep it clean?"). Two weeks keeps the warm boot for a
/// project in use and costs a project picked up after a break one fresh VM.
pub const IDLE_RETIREMENT: std::time::Duration = std::time::Duration::from_secs(14 * 86_400);

/// Whether `vm` has gone unused past [`IDLE_RETIREMENT`] as of `now`.
fn idle_past(
    vm: &Vm,
    now: std::time::SystemTime,
    used: impl Fn(&Vm) -> std::time::SystemTime,
) -> bool {
    now.duration_since(used(vm))
        .is_ok_and(|idle| idle >= IDLE_RETIREMENT)
}

/// A launch's sweep: the VMs that may go ([`may_clear`]) and have sat
/// unused past [`IDLE_RETIREMENT`] are removed, and then the base images
/// no disk is built on any more. `opening` is the workspace this IDE is
/// bringing up, whose VMs it may be about to boot, so none of them goes.
/// The removed VMs, each with what it freed.
pub async fn retire_idle(session: &VmSession, opening: &Path) -> Vec<(String, u64)> {
    let now = std::time::SystemTime::now();
    let mut retired = Vec::new();
    for vm in session.list_all().await.unwrap_or_default() {
        if vm.workspace_root == opening || !may_clear(&vm) || !idle_past(&vm, now, last_used) {
            continue;
        }
        let size = allocated(&vm);
        match session.dispose(&vm).await {
            Ok(false) => kept_in_use(&vm.domain),
            Ok(true) => {
                session.say(
                    &vm.domain,
                    format!(
                        "removed after {} days unused: {:.1} GiB, its work all synced here when \
                         its IDE exited and nothing changed on it since ({})",
                        IDLE_RETIREMENT.as_secs() / 86_400,
                        gib(size),
                        folder_name(&vm.workspace_root)
                    ),
                );
                retired.push((vm.domain, size));
            }
            Err(e) => tracing::warn!("{}: could not be retired: {e:#}", vm.domain),
        }
    }
    if !retired.is_empty() {
        crate::guest::prune_unused_bases();
    }
    retired
}

/// A VM whose workspace folder is gone, kept for the user to decide on:
/// it was not recorded as synced at its IDE's exit, so it may hold work
/// that is nowhere else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stray {
    pub domain: String,
    /// The folder it was made for, which is no longer on this machine.
    pub folder: std::path::PathBuf,
    /// What its disk takes, in bytes.
    pub bytes: u64,
}

impl Stray {
    /// The toast that offers its removal.
    pub fn notice(&self) -> String {
        format!(
            "A VM made for {} is still on this machine, taking {:.1} GiB, and that folder is \
             gone. It may hold work that never reached the folder.",
            self.folder.display(),
            gib(self.bytes)
        )
    }

    /// The question its Remove asks, heading and body.
    pub fn question(&self) -> (String, String) {
        (
            format!("Remove the VM for {}?", folder_name(&self.folder)),
            format!(
                "{} is no longer on this machine. Removing its VM frees {:.1} GiB and deletes \
                 what is only on its disk: changes that never reached the folder, and its \
                 agents' conversations. If you moved the folder, move it back and open it \
                 first: the VM syncs only with the folder it was made for.",
                self.folder.display(),
                gib(self.bytes)
            ),
        )
    }
}

/// The VMs of `strays` — each made for a folder no longer on this
/// machine — whose work was all synced to it at their IDE's last exit, and
/// stayed so (`may_clear`), removed: whether the folder was deleted or moved, what
/// was on the VM was in it. What each freed, by domain and folder. The
/// rest are left, for [`Stray`]'s question, since only the user knows
/// whether what is on them matters (David, 2026-11-13, of a notice that
/// named a stray VM and the command that would remove it: "Not
/// helpful").
pub async fn clear_strays(
    session: &VmSession,
    strays: Vec<Vm>,
) -> (Vec<(String, std::path::PathBuf, u64)>, Vec<Stray>) {
    let mut cleared = Vec::new();
    let mut kept = Vec::new();
    for vm in strays {
        let bytes = allocated(&vm);
        if may_clear(&vm) {
            match session.dispose(&vm).await {
                Ok(false) => kept_in_use(&vm.domain),
                Ok(true) => {
                    session.say(
                        &vm.domain,
                        format!(
                            "removed: {} is no longer on this machine, and this VM's work was \
                             all synced to it at its IDE's last exit ({:.1} GiB)",
                            vm.workspace_root.display(),
                            gib(bytes)
                        ),
                    );
                    cleared.push((vm.domain, vm.workspace_root, bytes));
                    continue;
                }
                Err(e) => tracing::warn!("{}: could not be removed: {e:#}", vm.domain),
            }
        }
        kept.push(Stray {
            domain: vm.domain,
            folder: vm.workspace_root,
            bytes,
        });
    }
    if !cleared.is_empty() {
        crate::guest::prune_unused_bases();
    }
    (cleared, kept)
}

/// A VM chosen for removal that had come into use by the time it was to
/// go, kept: said in the log, since nothing went wrong.
fn kept_in_use(domain: &str) {
    tracing::info!("{domain}: came into use as it was to be removed; kept");
}

fn folder_name(root: &Path) -> String {
    root.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "a workspace no longer on this machine".to_string())
}

/// The shut-off VMs not recorded as synced at exit, grouped by project, in
/// words: what is taking the room, and what would let it go.
fn kept_summary(vms: &[Vm]) -> Option<String> {
    let mut groups: Vec<(String, usize, u64)> = Vec::new();
    for vm in vms
        .iter()
        .filter(|vm| vm.state == VmState::ShutOff && !still_clearable(vm))
    {
        let name = folder_name(&vm.workspace_root);
        let size = allocated(vm);
        match groups.iter_mut().find(|(n, _, _)| *n == name) {
            Some(group) => {
                group.1 += 1;
                group.2 += size;
            }
            None => groups.push((name, 1, size)),
        }
    }
    if groups.is_empty() {
        return None;
    }
    let listed: Vec<String> = groups
        .iter()
        .map(|(name, count, size)| {
            format!(
                "{name} ({count} VM{}, {:.1} GiB)",
                if *count == 1 { "" } else { "s" },
                gib(*size)
            )
        })
        .collect();
    Some(format!(
        "kept, since they were not synced here at their IDE's exit, or changed after it: {}; \
         opening and closing a project syncs its VMs",
        listed.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stray VM's notice names its folder and the room it takes, and its
    /// question what goes with it and the one way back for a moved folder.
    #[test]
    fn a_stray_vm_is_named_by_its_folder_and_its_room() {
        let stray = Stray {
            domain: "taste-abc-x1".into(),
            folder: "/home/u/Projects/gone".into(),
            bytes: 12 * (1 << 30),
        };
        let notice = stray.notice();
        assert!(notice.contains("/home/u/Projects/gone"), "{notice}");
        assert!(notice.contains("12.0 GiB"), "{notice}");
        assert!(!notice.contains("machinectl"), "{notice}");
        let (heading, body) = stray.question();
        assert_eq!(heading, "Remove the VM for gone?");
        assert!(body.contains("move it back and open it first"), "{body}");
    }

    /// The least recently used VM is cleared first, whatever its size.
    #[test]
    fn the_least_recently_used_vm_goes_first() {
        let vm = |domain: &str| Vm {
            domain: domain.into(),
            ssh: crate::provision::SshAddr::Loopback(40001),
            workspace_root: "/work/proj".into(),
            state: VmState::ShutOff,
            cloud: None,
        };
        let day = |n: u64| std::time::UNIX_EPOCH + std::time::Duration::from_secs(n * 86_400);
        let mut vms = vec![vm("taste-a-week"), vm("taste-a-month"), vm("taste-a-day")];
        oldest_first(&mut vms, |vm| match vm.domain.as_str() {
            "taste-a-month" => day(1),
            "taste-a-week" => day(24),
            _ => day(30),
        });
        let order: Vec<&str> = vms.iter().map(|vm| vm.domain.as_str()).collect();
        assert_eq!(order, ["taste-a-month", "taste-a-week", "taste-a-day"]);
    }

    /// Retired at two weeks unused, and not a day before; a disk whose time
    /// is ahead of the clock is not idle at all.
    #[test]
    fn a_vm_is_retired_only_past_its_idle_time() {
        let vm = Vm {
            domain: "taste-a".into(),
            ssh: crate::provision::SshAddr::Loopback(40001),
            workspace_root: "/work/proj".into(),
            state: VmState::ShutOff,
            cloud: None,
        };
        let day = |n: u64| std::time::UNIX_EPOCH + std::time::Duration::from_secs(n * 86_400);
        assert!(!idle_past(&vm, day(20), |_| day(7)));
        assert!(idle_past(&vm, day(21), |_| day(7)));
        assert!(!idle_past(&vm, day(7), |_| day(8)));
    }

    /// A VM comes back clean from shut off only once its re-check confirmed
    /// its record, and met running only when the close's look, taken again,
    /// reports the same — never by how soon it came back.
    #[test]
    fn a_vm_comes_back_clean_only_as_the_close_left_it() {
        let record = |digest: &str, confirmed| ExitRecord {
            digest: digest.into(),
            confirmed,
            personal: None,
        };
        assert!(clean_return(&record("abc", true), false, None), "confirmed");
        assert!(
            !clean_return(&record("abc", false), false, None),
            "went down unconfirmed"
        );
        assert!(
            clean_return(&record("abc", false), true, Some("abc")),
            "unchanged"
        );
        assert!(
            !clean_return(&record("abc", false), true, Some("abd")),
            "an agent committed since the close"
        );
        assert!(
            !clean_return(&record("abc", true), true, None),
            "the guest did not answer"
        );
        assert!(
            !clean_return(&record("", true), true, Some("")),
            "a record with no report to hold it to"
        );
    }

    #[test]
    fn a_report_cut_short_is_not_read_as_a_short_one() {
        assert!(parse_report("CHECKOUT primary\nOBJ abc\n").is_err());
        let report = parse_report("CHECKOUT primary\nOBJ abc\nTREE def\nEND\n").unwrap();
        assert_eq!(report.checkouts.len(), 1);
        assert_eq!(report.checkouts[0].commits, vec!["abc"]);
        assert_eq!(report.checkouts[0].tree.as_deref(), Some("def"));
        assert_eq!(parse_report("NONE\nEND\n").unwrap(), Report::default());
    }

    /// `git` in `dir`, as the IDE runs it, what it printed trimmed; a
    /// commit made here is by `t`.
    fn run_git(dir: &Path, args: &[&str]) -> String {
        taste_git::cli::Git::exactly(dir, None)
            .author("t", "t@example.com")
            .text(args)
            .unwrap()
    }

    /// The judgement against a real repository: what is in it is not
    /// unique, and a commit or a working tree that is not is.
    #[test]
    fn only_what_the_folder_lacks_is_unique() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q"]);
        std::fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        run_git(dir.path(), &["add", "a.txt"]);
        run_git(dir.path(), &["commit", "-q", "-m", "first"]);
        let commit = run_git(dir.path(), &["rev-parse", "HEAD"]);
        let tree_id = run_git(dir.path(), &["rev-parse", "HEAD^{tree}"]);

        let here = Report {
            checkouts: vec![Checkout {
                place: "primary".into(),
                head: None,
                commits: vec![commit.to_string()],
                tree: Some(tree_id.to_string()),
            }],
            taken_out: vec![],
            failures: vec![],
        };
        assert!(unique_content(&here, dir.path()).is_empty());

        let absent = "0123456789abcdef0123456789abcdef01234567".to_string();
        let elsewhere = Report {
            checkouts: vec![Checkout {
                place: "i-0001".into(),
                head: None,
                commits: vec![commit.to_string(), absent.clone()],
                tree: Some(absent),
            }],
            taken_out: vec![],
            failures: vec![],
        };
        let reasons = unique_content(&elsewhere, dir.path());
        assert_eq!(reasons.len(), 2, "{reasons:?}");
        assert!(reasons[0].contains("1 commit not on this machine"));
        assert!(reasons[1].contains("uncommitted changes"));

        let failed = Report {
            failures: vec!["primary: its refs could not be listed".into()],
            ..Report::default()
        };
        assert_eq!(unique_content(&failed, dir.path()).len(), 1);
    }

    /// An agent environment's commit in its peer and not in the folder is
    /// on this machine; one in neither is not.
    #[test]
    fn an_agent_environment_is_held_to_its_peer_too() {
        let folder = tempfile::tempdir().unwrap();
        run_git(folder.path(), &["init", "-q"]);
        let peer = tempfile::tempdir().unwrap();
        run_git(peer.path(), &["init", "-q"]);
        run_git(
            peer.path(),
            &["commit", "-q", "--allow-empty", "-m", "agent's"],
        );
        let commit = run_git(peer.path(), &["rev-parse", "HEAD"]);
        let tree_id = run_git(peer.path(), &["rev-parse", "HEAD^{tree}"]);
        let report = |commit: String| Report {
            checkouts: vec![Checkout {
                place: "i-0001".into(),
                head: None,
                commits: vec![commit],
                tree: Some(tree_id.to_string()),
            }],
            taken_out: vec![],
            failures: vec![],
        };
        let roots = |_: &str| vec![peer.path().to_path_buf(), folder.path().to_path_buf()];
        assert!(unique_in(&report(commit.to_string()), roots).is_empty());
        let absent = "0123456789abcdef0123456789abcdef01234567".to_string();
        assert_eq!(unique_in(&report(absent), roots).len(), 1);
        assert!(!unique_content(&report(commit.to_string()), folder.path()).is_empty());
    }

    /// An object that is here with nothing to keep it is given a ref: git
    /// deletes one in the end that has none, and the VM's copy goes sooner.
    #[test]
    fn what_no_ref_reaches_here_is_kept_before_it_counts() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| run_git(dir.path(), args);
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "first"]);
        std::fs::write(dir.path().join("work"), "work").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "work"]);
        let commit = git(&["rev-parse", "HEAD"]).to_string();
        git(&["reset", "-q", "--hard", "HEAD~"]);
        std::fs::write(dir.path().join("work"), "other work").unwrap();
        git(&["add", "-A"]);
        let tree = git(&["write-tree"]).to_string();
        git(&["reset", "-q", "--hard"]);
        let report = Report {
            checkouts: vec![Checkout {
                place: "primary".into(),
                head: None,
                commits: vec![commit.clone()],
                tree: Some(tree.clone()),
            }],
            taken_out: vec![],
            failures: vec![],
        };
        assert_eq!(unique_content(&report, dir.path()), Vec::<String>::new());
        git(&["reflog", "expire", "--expire=now", "--all"]);
        git(&["gc", "-q", "--prune=now"]);
        git(&["cat-file", "-e", &commit]);
        git(&["cat-file", "-e", &tree]);
        // And what a branch holds is given none.
        let refs = || git(&["for-each-ref", "refs/taste"]).lines().count();
        let before = refs();
        let head = git(&["rev-parse", "HEAD"]).to_string();
        let held = Report {
            checkouts: vec![Checkout {
                place: "primary".into(),
                tree: Some(git(&["rev-parse", "HEAD^{tree}"]).to_string()),
                head: None,
                commits: vec![head],
            }],
            taken_out: vec![],
            failures: vec![],
        };
        assert_eq!(unique_content(&held, dir.path()), Vec::<String>::new());
        assert_eq!(refs(), before);
    }

    /// A submodule is held to the folder's clone at its path, and a path
    /// with no repository of its own there is unique, never the parent's.
    #[test]
    fn a_submodule_is_held_to_its_own_clone() {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q"]);
        std::fs::create_dir_all(dir.path().join("lib")).unwrap();
        let report = Report {
            checkouts: vec![Checkout {
                place: "primary/lib".into(),
                head: None,
                commits: vec![],
                tree: None,
            }],
            taken_out: vec![],
            failures: vec![],
        };
        let reasons = unique_content(&report, dir.path());
        assert!(reasons[0].contains("no repository at"), "{reasons:?}");
    }

    /// The look reads a checkout as the snapshots do: a filter its own
    /// `.git/info/attributes` names, which cannot run here, does not fail it,
    /// and a CRLF file under `eol=lf` is recorded as its bytes.
    #[test]
    fn the_look_runs_none_of_the_checkouts_commands_and_keeps_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("primary");
        std::fs::create_dir_all(&checkout).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&checkout)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        git(&["config", "filter.nb.clean", "/nowhere/python -m nbstripout"]);
        git(&["config", "filter.nb.required", "true"]);
        std::fs::create_dir_all(checkout.join(".git/info")).unwrap();
        std::fs::write(checkout.join(".git/info/attributes"), "*.ipynb filter=nb\n").unwrap();
        std::fs::write(checkout.join(".gitattributes"), "* text=auto eol=lf\n").unwrap();
        std::fs::write(checkout.join("a.ipynb"), "{}\n").unwrap();
        std::fs::write(checkout.join("m.eml"), "To: a\r\n\r\nbody\r\n").unwrap();
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(report_script(dir.path(), false))
            .output()
            .unwrap();
        let report = String::from_utf8_lossy(&out.stdout);
        assert!(!report.contains("FAIL"), "{report}");
        let tree = report
            .lines()
            .find_map(|l| l.strip_prefix("TREE "))
            .expect("a tree")
            .to_string();
        let blob = git(&["rev-parse", &format!("{tree}:m.eml")]);
        let bytes = std::process::Command::new("git")
            .current_dir(&checkout)
            .args(["cat-file", "blob", &blob])
            .output()
            .unwrap()
            .stdout;
        assert_eq!(bytes, b"To: a\r\n\r\nbody\r\n");
    }

    /// The look reads a SHA-256 checkout: its attribute source is the empty
    /// tree in the checkout's own format, which its git asks for, where the
    /// SHA-1 name failed the look outright (2026-12-06).
    #[test]
    fn the_look_reads_a_sha256_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("primary");
        std::fs::create_dir_all(&checkout).unwrap();
        let out = std::process::Command::new("git")
            .current_dir(&checkout)
            .args(["init", "-q", "--object-format=sha256"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::write(checkout.join(".gitattributes"), "* text=auto\n").unwrap();
        std::fs::write(checkout.join("a.txt"), "a\n").unwrap();
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(report_script(dir.path(), false))
            .output()
            .unwrap();
        let report = String::from_utf8_lossy(&out.stdout);
        assert!(!report.contains("FAIL"), "{report}");
        let tree = report
            .lines()
            .find_map(|l| l.strip_prefix("TREE "))
            .expect("a tree");
        assert_eq!(tree.len(), 64, "{report}");
    }

    /// An edit of the same length, made in the second the index was written,
    /// is read a second later. The look starts from a copy of the index, and
    /// a copy with a time of its own told git the file was older than it.
    #[test]
    fn an_edit_in_the_second_of_the_index_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("primary");
        std::fs::create_dir_all(&checkout).unwrap();
        run_git(&checkout, &["init", "-q", "-b", "main"]);
        let file = checkout.join("a.txt");
        let in_second = || {
            let now = std::time::SystemTime::now();
            now.duration_since(std::time::UNIX_EPOCH).unwrap()
        };
        // Early in a second, so all of it falls in one.
        while in_second().subsec_millis() > 300 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        std::fs::write(&file, "one\n").unwrap();
        run_git(&checkout, &["add", "a.txt"]);
        run_git(&checkout, &["commit", "-q", "-m", "first"]);
        std::fs::write(&file, "two\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let seen = look_for_tests(dir.path(), &checkout).unwrap().2.unwrap();
        assert_eq!(
            run_git(&checkout, &["show", &format!("{}:a.txt", seen.tree)]),
            "two"
        );
    }

    /// A commit made in a submodule the agent then took out is there alone,
    /// in the repository git keeps of it, and its VM is not one to clear;
    /// nor is one with a clone of the agent's own in it (the sync's
    /// simulation, seed 1000263).
    #[test]
    fn a_submodule_taken_out_and_a_loose_clone_hold_their_vm() {
        let dir = tempfile::tempdir().unwrap();
        let (vm, folder) = (dir.path().join("vm"), dir.path().join("folder"));
        let personal = vm.join("primary");
        std::fs::create_dir_all(&vm).unwrap();
        let git = |cwd: &Path, args: &[&str]| {
            run_git(cwd, &[&["-c", "protocol.file.allow=always"], args].concat())
        };
        let commit = |cwd: &Path, name: &str| {
            std::fs::write(cwd.join(name), name).unwrap();
            git(cwd, &["add", "-A"]);
            git(cwd, &["commit", "-q", "-m", name]);
        };
        let new = |name: &str| {
            let at = dir.path().join(name);
            std::fs::create_dir_all(&at).unwrap();
            git(&at, &["init", "-q", "-b", "main"]);
            commit(&at, "first");
            at.display().to_string()
        };
        let (lib, _) = (new("lib"), new("folder"));
        git(&folder, &["submodule", "add", "-q", &lib, "tpl"]);
        git(&folder, &["commit", "-q", "-m", "tpl"]);
        let from = folder.display().to_string();
        let to = personal.display().to_string();
        git(&vm, &["clone", "-q", "--recurse-submodules", &from, &to]);
        let lacking = || look_for_tests(&vm, &folder).unwrap().1;
        assert_eq!(lacking(), Vec::<String>::new());

        // Taken out with nothing of its own: the folder has all of it.
        git(&personal, &["rm", "-q", "tpl"]);
        git(&folder, &["rm", "-q", "tpl"]);
        git(&folder, &["commit", "-q", "-m", "tpl out"]);
        assert_eq!(lacking(), Vec::<String>::new());

        // With a commit of its own.
        git(&personal, &["reset", "-q", "--hard"]);
        git(&personal, &["submodule", "update", "-q", "--init"]);
        let tpl = personal.join("tpl");
        git(&tpl, &["switch", "-q", "-c", "work"]);
        commit(&tpl, "only here");
        git(&tpl, &["checkout", "-q", "--detach", "HEAD~"]);
        git(&personal, &["rm", "-q", "-f", "tpl"]);
        let said = lacking();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("1 commit of the submodule tpl, taken out there"),
            "{said:?}"
        );
        // Until the folder's own copy of it has the commit.
        let copied = std::process::Command::new("cp")
            .args(["-r", "--remove-destination"])
            .arg(personal.join(".git/modules/tpl/objects"))
            .arg(folder.join(".git/modules/tpl"))
            .status()
            .unwrap();
        assert!(copied.success());
        assert_eq!(lacking(), Vec::<String>::new());

        // A clone git does not track in Personal is in no snapshot of it.
        git(&personal, &["clone", "-q", &lib, "loose"]);
        assert!(
            lacking().iter().any(|said| said.contains("primary/loose")),
            "{:?}",
            lacking()
        );
    }

    #[test]
    fn the_report_script_looks_in_the_workspace_and_stops_containers_first_when_asked() {
        let script = report_script(Path::new("/var/home/core/taste/abc123"), true);
        assert!(script.contains("cd '/var/home/core/taste/abc123'"));
        let stop = script.find("podman stop --all").unwrap();
        let look = script.find("report \"$c\"").unwrap();
        assert!(stop < look);
        assert!(!report_script(Path::new("/x"), false).contains("podman stop"));
        assert!(script.trim_end().ends_with("echo END"));
    }

    /// The re-check keeps the marker when the look reports what the close's
    /// did, takes it back when the checkout moved since or the guest did not
    /// answer, and removes itself either way.
    #[test]
    fn the_recheck_keeps_the_marker_only_for_the_report_the_close_saw() {
        use sha2::Digest;
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("guest");
        let checkout = workspace.join("primary");
        std::fs::create_dir_all(&checkout).unwrap();
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git")
                .current_dir(&checkout)
                .args(args)
                .status()
                .unwrap()
                .success());
        };
        git(&["init", "-q"]);
        std::fs::write(checkout.join("a.txt"), "one\n").unwrap();
        let look = report_script(&workspace, false);
        let report = std::process::Command::new("sh")
            .arg("-c")
            .arg(&look)
            .output()
            .unwrap()
            .stdout;
        let digest: String = sha2::Sha256::digest(&report)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let marker = dir.path().join("vm.disposable");
        let run = |remote: &str| {
            std::fs::write(&marker, "").unwrap();
            let script = dir.path().join("vm.recheck");
            std::fs::write(
                &script,
                recheck_text("vm", remote, &look, &digest, &[&marker]),
            )
            .unwrap();
            assert!(std::process::Command::new("sh")
                .arg(&script)
                .status()
                .unwrap()
                .success());
            assert!(!script.exists(), "the re-check removes itself");
            marker.exists()
        };
        assert!(run("sh -s"), "nothing moved: the marker stays");
        assert!(!run("false"), "no answer: the marker goes");
        std::fs::write(checkout.join("a.txt"), "two\n").unwrap();
        assert!(!run("sh -s"), "the checkout moved: the marker goes");

        // `due` only asks the guest, by the state its idle power-off wrote,
        // and leaves the marker and itself where they are.
        let due = |remote: &str| {
            std::fs::write(&marker, "").unwrap();
            let script = dir.path().join("vm.recheck");
            std::fs::write(
                &script,
                recheck_text("vm", remote, &look, &digest, &[&marker]),
            )
            .unwrap();
            let said = std::process::Command::new("sh")
                .arg(&script)
                .arg("due")
                .status()
                .unwrap()
                .success();
            assert!(
                script.exists() && marker.exists(),
                "a question changes nothing"
            );
            said
        };
        let state = |lines: &str| format!("sh -c 'cat > /dev/null; printf \"{lines}\"'");
        assert!(due(&state("where=local\\nide=gone\\ndue=yes\\n")));
        assert!(!due(&state("where=local\\nide=gone\\ndue=no\\n")));
        assert!(!due("false"), "no answer: not due");
    }
    /// A VM synced at exit is cleared only once its re-check has confirmed
    /// that nothing moved since: a record whose re-check is still to run is
    /// not believed, and one whose VM's state moved after the exit — the
    /// work it kept running wrote to its checkout — is taken back by the
    /// re-check, and the VM is never cleared. One that did not move is.
    #[test]
    fn a_vm_whose_state_moved_after_exit_is_never_cleared() {
        use sha2::Digest;
        let dir = tempfile::tempdir().unwrap();
        let disks = dir.path().join("disks");
        std::fs::create_dir_all(&disks).unwrap();
        let workspace = dir.path().join("guest");
        let checkout = workspace.join("primary");
        std::fs::create_dir_all(&checkout).unwrap();
        assert!(std::process::Command::new("git")
            .current_dir(&checkout)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success());
        std::fs::write(checkout.join("a.txt"), "at exit\n").unwrap();
        let look = report_script(&workspace, false);
        let digest: String = sha2::Sha256::digest(
            std::process::Command::new("sh")
                .arg("-c")
                .arg(&look)
                .output()
                .unwrap()
                .stdout,
        )
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
        let disk = disks.join("taste-w-x.qcow2");
        std::fs::write(&disk, "").unwrap();
        let inode = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&disk).unwrap().ino()
        };
        let vm = Vm {
            domain: "taste-w-x".into(),
            ssh: crate::provision::SshAddr::Loopback(40001),
            workspace_root: "/work/proj".into(),
            state: VmState::ShutOff,
            cloud: None,
        };
        let marker = disks.join("taste-w-x.synced-at-exit");
        let recheck = disks.join("taste-w-x.recheck");
        let record = || {
            std::fs::write(
                &recheck,
                recheck_text("taste-w-x", "sh -s", &look, &digest, &[&marker]),
            )
            .unwrap();
            write_marker_at(&marker, &vm, inode, vec!["primary".into()], &digest, None).unwrap();
        };
        let clearable = || clearable_in(&disks, "taste-w-x", &disk, false);
        let recheck_runs = || {
            assert!(std::process::Command::new("sh")
                .arg(&recheck)
                .status()
                .unwrap()
                .success())
        };

        // Recorded at exit: not believed until it is re-checked.
        record();
        assert!(
            !clearable(),
            "a record still to be re-checked is not believed"
        );
        // The work went on after the exit, and wrote.
        std::fs::write(checkout.join("a.txt"), "after exit\n").unwrap();
        recheck_runs();
        assert!(!marker.exists(), "the record is taken back");
        assert!(!clearable(), "and the VM is never cleared");

        // Nothing moved after the exit: confirmed, and cleared.
        std::fs::write(checkout.join("a.txt"), "at exit\n").unwrap();
        record();
        recheck_runs();
        assert!(clearable());
        assert!(
            !clearable_in(&disks, "taste-w-x", &disk, true),
            "an open window's VM is never cleared"
        );
        let text = std::fs::read_to_string(&marker).unwrap();
        assert!(
            text.contains("\"synced_at\"") && text.contains(&digest),
            "{text}"
        );
    }
}
