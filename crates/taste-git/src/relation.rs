//! Where a branch comes from and where it goes: the two relations the
//! header's ↓ and ↑ count.
//!
//! In the ordinary case they are one ref — `feature` tracks
//! `origin/feature` and pushes there — and that is how this used to be
//! modelled. They come apart in a fork's workflow, which is the common way
//! to contribute to someone else's project:
//!
//! - **The named-remote setup** git itself describes (`git help config`,
//!   `branch.<name>.pushRemote`): the upstream is `origin/main`, the push
//!   remote is the fork. Sync rebases onto `origin/main`; Push goes to
//!   `<fork>/<branch>`.
//! - **What `gh pr checkout` writes** for a pull request from a fork:
//!   `branch.<name>.remote` and `pushRemote` are the fork's URL, not a
//!   named remote, so git keeps no tracking ref for it and `@{upstream}`
//!   does not resolve. The push target is still known — that URL and the
//!   branch's name — and its tip is learnt by asking the remote
//!   (`git ls-remote`, [`record_remote_tip`]), never by writing a ref into
//!   the user's repository. The base is what the pull request is against,
//!   which git does not record; the default branch of the repository's own
//!   remote (`refs/remotes/<remote>/HEAD`, which `git clone` sets) is the
//!   answer git can give.
//!
//! Every input is git's own documented configuration: `branch.<name>.
//! remote`, `.merge`, `.pushRemote`, `remote.pushDefault`, and
//! `push.default`, read as git reads them.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tracing_mutex::stdsync::Mutex;

use crate::Oid;
use anyhow::{Context, Result};

use crate::cli::Git;
use crate::{GitWorkspace, SyncStatus};

/// The most commits either side of a divergence is walked for to compare
/// them change by change ([`GitWorkspace::diverged`]).
const DIVERGENCE_LIMIT: usize = 1000;

/// How far back a branch's reflog is read for a commit it held
/// (`GitWorkspace::has_held`): a branch's last hundred moves.
const HELD_LOOKBACK: usize = 100;

/// What Pull would do ([`GitWorkspace::pull_plan_of`]). A click does the
/// first two; the third is a rebase, which replays the branch's own
/// commits, and so is held for (David, 2026-10-15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullPlan {
    /// The target has nothing the branch does not.
    UpToDate,
    /// The target is ahead by `theirs`, and the branch has nothing of its
    /// own: it moves there.
    FastForward { theirs: usize },
    /// Both moved: the branch's `mine` commits replayed onto the target's
    /// `theirs`.
    Rebase { mine: usize, theirs: usize },
    /// Both moved, but the target's `theirs` are this branch's own from
    /// before it was rewritten here — rebased, reworded, amended
    /// ([`GitWorkspace::rewrite_dropping`]). Nothing to pull: a rebase onto
    /// them replays the branch onto its own old copy, which is how a
    /// rebase the agent had done was undone (2026-10-19). The push
    /// replaces them; `whole` says everything they change is in the branch
    /// ([`Carried`]).
    Rewritten {
        mine: usize,
        theirs: usize,
        whole: bool,
    },
}

/// What a push replacing what the remote has with this branch would lose,
/// judged in aggregate, by content: the remote's whole change since the
/// two parted, merged into this branch's tip
/// ([`GitWorkspace::rewrite_dropping`]). Where that merge changes nothing,
/// this branch has every change the remote made — the same, or more —
/// however its commits were cut, reworded, or reordered (David,
/// 2026-10-22: "analyze whether the changes are the same (or a superset)
/// in aggregate, not just match up commits"). Files by path, sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Carried {
    /// Files where the remote's change is not in this branch: merging it
    /// in would change them, cleanly. The push drops those changes.
    pub missing: Vec<String>,
    /// Files both sides changed in the same places, differently: merging
    /// conflicts, so whether the remote's change is in this branch cannot
    /// be said. The push replaces the remote's version with this one.
    pub differing: Vec<String>,
    /// Each of those files with its evidence, for the push card's section
    /// on them: missing ones first, then differing, each by path; at most
    /// [`LOSS_DETAILS`] of them.
    pub details: Vec<Loss>,
}

/// One file a push would not keep, with what shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loss {
    pub path: String,
    /// Changed differently here and there (a conflict), rather than a
    /// change this branch lacks.
    pub differing: bool,
    /// For a missing change, the unified diff merging it into this branch
    /// would apply to the file; for a differing one, the conflicting
    /// regions as git marks them, "this branch" against "there". At most
    /// [`LOSS_LINES`] lines.
    pub detail: String,
    /// The commits there that changed this file, newest first, each as its
    /// summary and its author's name, and whether that author is someone
    /// other than this branch's (`SyncStatus::others_there`).
    pub changed_by: Vec<(String, String, bool)>,
}

/// How many files a [`Carried`] carries the evidence of.
pub const LOSS_DETAILS: usize = 40;

/// How many of the replaced commits are read for which files they changed
/// ([`Loss::changed_by`]).
pub const ATTRIBUTED: usize = 200;

/// How many lines of evidence a [`Loss`] carries.
pub const LOSS_LINES: usize = 400;

impl Carried {
    /// Everything the remote changed is in this branch: nothing is lost.
    pub fn whole(&self) -> bool {
        self.missing.is_empty() && self.differing.is_empty()
    }
}

/// The branch a branch is rebased onto to bring a pull request up to date
/// ([`GitWorkspace::canonical_of`]): the header's ⇊.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Canonical {
    /// The full ref, `refs/remotes/origin/main`.
    pub full: String,
    /// As a person reads it, `origin/main`.
    pub name: String,
    /// Commits there whose change the branch does not have yet: what a
    /// rebase onto it brings in. Merges, and commits the branch already has
    /// a copy of, are not counted.
    pub new: usize,
    /// The branch's own commits: those whose change is not there. What a
    /// pull request from it shows.
    pub own: usize,
    /// The commits [`Canonical::new`] counts: what ⇊'s card lists.
    pub incoming: crate::CommitList,
}

/// Where a branch's push goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushTarget {
    /// A configured remote's name, or a URL when the branch names one
    /// directly (`gh pr checkout`).
    pub remote: String,
    /// The branch name on that remote.
    pub branch: String,
    /// `remote` is a configured remote, with tracking refs under
    /// `refs/remotes/<remote>/`.
    pub named: bool,
}

impl PushTarget {
    /// How a person reads it: `origin/feature`, or the branch on a URL.
    pub fn display(&self) -> String {
        if self.named {
            format!("{}/{}", self.remote, self.branch)
        } else {
            format!("{} on {}", self.branch, self.remote)
        }
    }

    /// Where the push target's tip is kept here, for a named remote:
    /// `refs/remotes/<remote>/<branch>`.
    pub fn tracking_ref(&self) -> Option<String> {
        self.named
            .then(|| format!("refs/remotes/{}/{}", self.remote, self.branch))
    }
}

/// What a URL remote's branches were last seen to point at: `Some(None)`
/// for a branch asked about and absent. Process-wide, because the
/// workspace handles that read it are made per refresh; lost with the
/// process, and asked again by the first fetch of the next.
type RemoteTips = Mutex<HashMap<(String, String), Option<Oid>>>;

fn remote_tips() -> &'static RemoteTips {
    static TIPS: OnceLock<RemoteTips> = OnceLock::new();
    TIPS.get_or_init(Default::default)
}

/// Record what `git ls-remote <url> refs/heads/<branch>` printed: the
/// branch's tip there, or nothing when the remote has no such branch.
pub fn record_remote_tip(url: &str, branch: &str, ls_remote_stdout: &str) {
    let wanted = format!("refs/heads/{branch}");
    let tip = ls_remote_stdout.lines().find_map(|line| {
        let (oid, name) = line.split_once('\t')?;
        (name.trim() == wanted).then(|| Oid::parse(oid.trim()).ok())?
    });
    remote_tips()
        .lock()
        .unwrap()
        .insert((url.to_string(), branch.to_string()), tip);
}

fn remote_tip(url: &str, branch: &str) -> Option<Option<Oid>> {
    remote_tips()
        .lock()
        .unwrap()
        .get(&(url.to_string(), branch.to_string()))
        .copied()
}

/// A repository's own config, read in one command: `git config --local`
/// and nothing of the machine's, which is also what the runner enforces
/// for every command (docs/spikes/git-cli.md). A question about several
/// keys is asked of one of these, not of a process each.
#[derive(Debug, Default)]
struct LocalConfig {
    /// Every entry in the file's order, its key in git's canonical form
    /// (section and variable lower-cased, subsection as written).
    entries: Vec<(String, String)>,
}

/// `key` as `git config --list` prints it: the section and the variable
/// lower-cased, whatever sits between them as written.
fn canonical_key(key: &str) -> String {
    match (key.find('.'), key.rfind('.')) {
        (Some(first), Some(last)) if first != last => format!(
            "{}{}{}",
            key[..first].to_lowercase(),
            &key[first..=last],
            key[last + 1..].to_lowercase()
        ),
        _ => key.to_lowercase(),
    }
}

impl LocalConfig {
    fn read(git: &Git) -> Self {
        // A repository with no config file of its own answers with an
        // error, and has nothing to say.
        let Ok(out) = git.output(&["config", "--local", "-z", "--list"], None) else {
            return Self::default();
        };
        if !out.status.success() {
            return Self::default();
        }
        let entries = out
            .stdout
            .split(|b| *b == 0)
            .filter(|record| !record.is_empty())
            .filter_map(|record| {
                let text = String::from_utf8_lossy(record);
                let (key, value) = text.split_once('\n')?;
                Some((key.to_string(), value.to_string()))
            })
            .collect();
        Self { entries }
    }

    /// The value git would give `key`: the last one set.
    fn get(&self, key: &str) -> Option<&str> {
        let key = canonical_key(key);
        self.entries
            .iter()
            .rev()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value.as_str())
    }

    /// A remote with a URL of that name is configured.
    fn is_named_remote(&self, remote: &str) -> bool {
        let key = format!("remote.{remote}.url");
        self.entries.iter().any(|(name, _)| *name == key)
    }

    /// The configured remotes' names, each once, in the file's order.
    fn remote_names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for (key, _) in &self.entries {
            let name = key
                .strip_prefix("remote.")
                .and_then(|rest| rest.strip_suffix(".url"));
            if let Some(name) = name.filter(|name| !name.is_empty()) {
                if !names.iter().any(|seen| seen == name) {
                    names.push(name.to_string());
                }
            }
        }
        names
    }

    /// `origin`, else the only configured remote
    /// ([`GitWorkspace::default_remote`], from this snapshot).
    fn default_remote(&self) -> String {
        let remotes = self.remote_names();
        if remotes.iter().any(|r| r == "origin") || remotes.len() != 1 {
            "origin".to_string()
        } else {
            remotes[0].clone()
        }
    }

    /// The identity the repository sets for itself, when it sets both name
    /// and email: never the machine's.
    fn identity(&self) -> Option<crate::GitIdentity> {
        let name = self.get("user.name")?;
        let email = self.get("user.email")?;
        (!name.trim().is_empty() && !email.trim().is_empty()).then(|| crate::GitIdentity {
            name: name.to_string(),
            email: email.to_string(),
        })
    }
}

/// The branches and remote-tracking refs, read in one command, with the
/// upstream each local branch is configured to have. What the questions
/// below ask of refs are answered from one of these.
#[derive(Debug, Default)]
struct Refs {
    oids: HashMap<String, Oid>,
    /// A symbolic ref's target, as `refs/remotes/origin/HEAD` has one.
    symref: HashMap<String, String>,
    /// A local branch's configured upstream, by full names, whether or not
    /// the upstream ref exists.
    upstream: HashMap<String, String>,
}

impl Refs {
    fn read(git: &Git) -> Result<Self> {
        let out = git.text(&[
            "for-each-ref",
            "--format=%(refname)%09%(objectname)%09%(symref)%09%(upstream)",
            "refs/heads",
            "refs/remotes",
        ])?;
        let mut refs = Self::default();
        for line in out.lines() {
            let mut fields = line.split('\t');
            let (Some(name), Some(oid), Some(symref), Some(upstream)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let Ok(oid) = Oid::parse(oid) else { continue };
            refs.oids.insert(name.to_string(), oid);
            if !symref.is_empty() {
                refs.symref.insert(name.to_string(), symref.to_string());
            }
            if !upstream.is_empty() {
                refs.upstream.insert(name.to_string(), upstream.to_string());
            }
        }
        Ok(refs)
    }

    fn get(&self, name: &str) -> Option<Oid> {
        self.oids.get(name).copied()
    }
}

/// Config and refs together: what one refresh of the sync counts asks
/// its questions of, so it costs two commands however many it asks.
struct Snap {
    cfg: LocalConfig,
    refs: Refs,
}

/// What a commit says about itself, read in batches (`GitWorkspace::facts`).
#[derive(Debug, Clone)]
struct Facts {
    parents: usize,
    /// The author's email as written.
    email: String,
    name: String,
    /// When it was written, seconds since the epoch.
    when: i64,
    /// The subject line.
    summary: String,
    /// The whole message.
    message: String,
}

/// What a commit changes, for matching it across a rewrite
/// ([`GitWorkspace::changes`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Change {
    /// The commit's patch id, git's own (`git patch-id --stable`).
    Patch(String),
    /// A commit that changes nothing: its message and author's email.
    Empty(String, String),
}

/// The commit `rev` names, as a full object name. Fails with the reason
/// when it names nothing, or nothing a commit.
pub(crate) fn commit_oid(git: &Git, rev: &str) -> Result<Oid> {
    let spec = format!("{rev}^{{commit}}");
    let out = git.output(&["rev-parse", "--verify", "--quiet", &spec], None)?;
    if !out.status.success() {
        anyhow::bail!("{rev} does not name a commit");
    }
    Oid::parse(&String::from_utf8_lossy(&out.stdout))
}

/// Where the ref `name` points, as a commit, or `None` when there is no
/// such ref.
pub(crate) fn ref_oid(git: &Git, name: &str) -> Option<Oid> {
    commit_oid(git, name).ok()
}

/// Whether `ancestor` is `descendant` or in its history. An error where
/// either is not an object here.
pub(crate) fn is_ancestor(git: &Git, ancestor: Oid, descendant: Oid) -> Result<bool> {
    let out = git.output(
        &[
            "merge-base",
            "--is-ancestor",
            ancestor.as_str(),
            descendant.as_str(),
        ],
        None,
    )?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => anyhow::bail!(
            "git merge-base: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// The best common ancestor of two revisions, `None` when their histories
/// are unrelated.
pub(crate) fn merge_base_oid(git: &Git, a: &str, b: &str) -> Result<Option<Oid>> {
    let out = git.output(&["merge-base", a, b], None)?;
    match out.status.code() {
        Some(0) => Ok(Some(Oid::parse(&String::from_utf8_lossy(&out.stdout))?)),
        Some(1) => Ok(None),
        _ => anyhow::bail!(
            "git merge-base: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// How many commits `a` has that `b` does not, and the other way about.
pub(crate) fn ahead_behind_of(git: &Git, a: &str, b: &str) -> Result<(usize, usize)> {
    let range = format!("{a}...{b}");
    let out = git.text(&["rev-list", "--left-right", "--count", &range])?;
    let (ahead, behind) = out
        .split_once(char::is_whitespace)
        .context("git rev-list --count printed no counts")?;
    Ok((ahead.trim().parse()?, behind.trim().parse()?))
}

/// The empty tree's name in this repository's object format.
pub(crate) fn empty_tree(git: &Git) -> Result<String> {
    Ok(
        String::from_utf8(git.run_with_input(&["hash-object", "-t", "tree", "--stdin"], b"")?)?
            .trim()
            .to_string(),
    )
}

/// What is read of one entry of `git diff-tree -r -z --raw`.
#[derive(Debug, Clone)]
pub(crate) struct RawChange {
    pub new_mode: String,
    /// `A`, `D`, `M`, `T`, ...
    pub status: char,
    pub path: String,
}

/// The entries of `git diff-tree -r -z --raw --no-renames`' output.
pub(crate) fn raw_changes(out: &[u8]) -> Vec<RawChange> {
    let mut tokens = out.split(|b| *b == 0).filter(|t| !t.is_empty());
    let mut changes = Vec::new();
    while let Some(meta) = tokens.next() {
        let Some(path) = tokens.next() else { break };
        let meta = String::from_utf8_lossy(meta);
        let fields: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        let [_old_mode, new_mode, _old_oid, _new_oid, status] = fields[..] else {
            continue;
        };
        changes.push(RawChange {
            new_mode: new_mode.to_string(),
            status: status.chars().next().unwrap_or('M'),
            path: String::from_utf8_lossy(path).to_string(),
        });
    }
    changes
}

/// Each of `specs` (`<rev>:<path>`) as the blob it names, read by one
/// `git cat-file --batch`: `None` for one that names nothing, or names
/// something that is not a blob (a directory, a submodule). The bytes
/// are the object's own: no filter, no conversion.
pub(crate) fn read_blobs(git: &Git, specs: &[String]) -> Result<Vec<Option<Vec<u8>>>> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(spec) = specs.iter().find(|spec| spec.contains('\n')) {
        anyhow::bail!("{spec:?} has a newline in it, which a batch read cannot ask for");
    }
    let mut input = specs.join("\n");
    input.push('\n');
    let out = git.run_with_input(&["cat-file", "--batch"], input.as_bytes())?;
    let mut at = 0;
    let mut blobs = Vec::with_capacity(specs.len());
    for _ in specs {
        let end = out[at..]
            .iter()
            .position(|b| *b == b'\n')
            .context("git cat-file ended before every answer")?
            + at;
        let header = String::from_utf8_lossy(&out[at..end]).to_string();
        at = end + 1;
        if header.ends_with(" missing") || header.ends_with(" ambiguous") {
            blobs.push(None);
            continue;
        }
        let mut fields = header.rsplitn(3, ' ');
        let size: usize = fields
            .next()
            .and_then(|size| size.parse().ok())
            .with_context(|| format!("git cat-file said {header:?}"))?;
        let kind = fields.next().unwrap_or_default();
        let content = out
            .get(at..at + size)
            .context("git cat-file ended inside an object")?;
        at += size + 1;
        blobs.push((kind == "blob").then(|| content.to_vec()));
    }
    Ok(blobs)
}

impl GitWorkspace {
    /// The repository's own config and refs, in two commands.
    fn snap(&self) -> Result<Snap> {
        Ok(Snap {
            cfg: LocalConfig::read(self.git()),
            refs: Refs::read(self.git())?,
        })
    }

    pub(crate) fn config_string(&self, key: &str) -> Option<String> {
        LocalConfig::read(self.git()).get(key).map(str::to_string)
    }

    /// Read whole by its callers now (`LocalConfig`); the tests ask it
    /// one remote at a time.
    #[cfg(test)]
    pub(crate) fn is_named_remote(&self, remote: &str) -> bool {
        LocalConfig::read(self.git()).is_named_remote(remote)
    }

    /// Where `branch` pushes, as `git push` with no arguments would send
    /// it: the remote from `branch.<name>.pushRemote`, `remote.pushDefault`,
    /// `branch.<name>.remote`, or the default remote, in that order; the
    /// name on it from `push.default` — the upstream's branch only under
    /// `upstream` (or `tracking`) and only to the upstream's own remote,
    /// the branch's own name otherwise, which is what the default `simple`
    /// pushes or refuses to.
    pub fn push_target(&self, branch: &str) -> PushTarget {
        push_target_in(&LocalConfig::read(self.git()), branch)
    }

    /// What Sync rebases `branch` onto when that is not its push target:
    /// the upstream when it is another ref (the named-remote fork setup, or
    /// a branch made from `origin/main`), and the repository remote's
    /// default branch when the upstream is a URL with no tracking ref
    /// (`gh pr checkout`). `None` when the push target is the base too —
    /// the ordinary case — or when there is nothing to rebase onto.
    /// A full ref name.
    pub fn base_ref_of(&self, branch: &str) -> Option<String> {
        base_ref_in(&self.snap().ok()?, branch)
    }

    /// Make Personal's `branch` what an environment's `branch` pulls from,
    /// in that environment's peer: a remote `personal` reading the folder's
    /// copy of Personal's branches (`refs/taste/vm/*` in `folder`), fetched
    /// now, and — as git's fork setup has it — that remote as the branch's
    /// upstream with its push remote kept where it was. The file tree's
    /// Pull then counts and rebases against `personal/<branch>`, and its
    /// Push goes where it went. A branch whose upstream someone chose — any
    /// remote but the clone's own `origin`, or one with a push remote of
    /// its own — is left alone, as is one Personal does not have. Says
    /// whether the branch now pulls from Personal.
    pub fn track_personal(&self, folder: &Path, branch: &str) -> Result<bool> {
        const REMOTE: &str = "personal";
        const FETCH: &str = "+refs/taste/vm/*:refs/remotes/personal/*";
        let git = self.git();
        let url = folder.to_string_lossy().to_string();
        let config = LocalConfig::read(git);
        let url_key = format!("remote.{REMOTE}.url");
        let fetch_key = format!("remote.{REMOTE}.fetch");
        if config.get(&url_key) != Some(url.as_str()) {
            git.run(&["config", "--local", &url_key, &url])?;
        }
        if config.get(&fetch_key) != Some(FETCH) {
            git.run(&["config", "--local", "--replace-all", &fetch_key, FETCH])?;
        }
        self.update_refs_from(folder, &[FETCH])?;
        if ref_oid(git, &format!("refs/remotes/{REMOTE}/{branch}")).is_none()
            || ref_oid(git, &format!("refs/heads/{branch}")).is_none()
        {
            return Ok(false);
        }
        let config = LocalConfig::read(git);
        let remote = config
            .get(&format!("branch.{branch}.remote"))
            .map(str::to_string);
        let push_remote = config.get(&format!("branch.{branch}.pushRemote"));
        match (remote.as_deref(), push_remote) {
            (Some(REMOTE), _) => return Ok(true),
            (None, _) | (Some("origin"), None) => {}
            _ => return Ok(false),
        }
        if let Some(remote) = &remote {
            git.run(&[
                "config",
                "--local",
                &format!("branch.{branch}.pushRemote"),
                remote,
            ])?;
        }
        git.run(&[
            "config",
            "--local",
            &format!("branch.{branch}.remote"),
            REMOTE,
        ])?;
        git.run(&[
            "config",
            "--local",
            &format!("branch.{branch}.merge"),
            &format!("refs/taste/vm/{branch}"),
        ])?;
        Ok(true)
    }

    /// The ref Sync rebases `branch` onto: its base when it has one, its
    /// upstream otherwise. A full ref name, or `None` with neither.
    pub fn rebase_target_of(&self, branch: &str) -> Option<String> {
        self.base_ref_of(branch)
            .or_else(|| self.upstream_ref_of(branch))
    }

    /// `git rebase --autostash <target>`: Sync's rebase, onto
    /// [`GitWorkspace::rebase_target_of`].
    pub fn rebase_onto_command(&self, target: &str) -> (String, Vec<String>) {
        self.git_command(&["rebase", "--autostash", target])
    }

    /// `git merge --ff-only --autostash <target>`: Pull's click, which
    /// moves the branch only where nothing of its own has to be replayed,
    /// and refuses rather than rewrite should a commit have landed since
    /// [`GitWorkspace::pull_plan_of`] looked.
    pub fn fast_forward_onto_command(&self, target: &str) -> (String, Vec<String>) {
        self.git_command(&["merge", "--ff-only", "--autostash", target])
    }

    /// What Pull would do to `branch` against its rebase target
    /// ([`GitWorkspace::rebase_target_of`]), as the refs here stand: so
    /// asked after the fetch. `None` with no target, or a branch or target
    /// that does not resolve.
    pub fn pull_plan_of(&self, branch: &str) -> Option<PullPlan> {
        let target = self.rebase_target_of(branch)?;
        // Against its own push target, a branch that diverged may only
        // have been rewritten here; against a base — a fork's `origin/main`
        // — divergence is what Sync is for.
        let own = self.base_ref_of(branch).is_none();
        self.pull_plan_onto(branch, &target, own)
    }

    /// The folder's remotes and branch upstreams, as Personal's checkout
    /// in a VM is given them (`taste_devcontainer::peer::share_tracking`):
    /// each remote's URL and fetch rules, and each branch's `remote`,
    /// `merge`, and `pushRemote` — from this repository's own config, in
    /// git's lower-cased key form. A URL's userinfo is left out where it
    /// can be a secret (an `https://token@host` remote), and push URLs and
    /// URL rewrites are not given at all: the checkout cannot reach a
    /// remote, and the user's credentials never go where an agent works.
    /// So `git status` there counts against the same upstream the user's
    /// does, and nothing there sets one (David, 2026-10-20: "I don't even
    /// want the agent to be able to set it; I just want it to be correct").
    pub fn tracking_config(&self) -> Vec<(String, String)> {
        // Every value, not only a remote's url: a branch's `remote` and
        // `pushremote` can be URLs too (`gh pr checkout` writes them), and
        // a token in one is as much a secret (review, 2026-10-20). A name
        // is left as it is.
        LocalConfig::read(self.git())
            .entries
            .into_iter()
            .filter(|(name, _)| is_tracking_key(name))
            .map(|(name, value)| (name, without_secret(&value)))
            .collect()
    }

    /// What the header's ↓ pulls `branch` from: its push target's tip as
    /// it is kept here (`refs/remotes/<remote>/<branch>`), when the push
    /// target is a named remote that has the branch. A full ref name.
    pub fn own_target_of(&self, branch: &str) -> Option<String> {
        let tracking = self.push_target(branch).tracking_ref()?;
        ref_oid(self.git(), &tracking)?;
        Some(tracking)
    }

    /// What a pull request's branch is rebased onto: the branch's base when
    /// it has one (a fork's `upstream/main`), otherwise the default remote's
    /// default branch — `refs/remotes/<remote>/HEAD`, which `git clone`
    /// sets, else its `main` or `master`. Never a local branch, which is
    /// only as fresh as its last pull. `None` when that is where `branch`
    /// itself pushes — the default branch has nothing to rebase onto but
    /// its own copy, which is Pull's — or when there is no such ref. A full
    /// ref name, resolved past `HEAD`.
    pub fn canonical_ref_of(&self, branch: &str) -> Option<String> {
        canonical_ref_in(&self.snap().ok()?, branch)
    }

    /// Whether `branch` pushes to the canonical branch itself — it is the
    /// default branch's checkout — so a push of it moves what every other
    /// branch is rebased onto, and is held for even as a fast-forward
    /// (David, 2026-10-19).
    pub fn pushes_to_canonical(&self, branch: &str) -> bool {
        self.snap()
            .is_ok_and(|snap| pushes_to_canonical_in(&snap, branch))
    }

    /// `branch` against [`GitWorkspace::canonical_ref_of`], counted by
    /// change rather than by commit, as `git cherry` counts: a branch
    /// already rebased onto it reads nothing new, whatever the hashes.
    pub fn canonical_of(&self, branch: &str) -> Option<Canonical> {
        self.canonical_in(&self.snap().ok()?, branch)
    }

    fn canonical_in(&self, snap: &Snap, branch: &str) -> Option<Canonical> {
        let full = canonical_ref_in(snap, branch)?;
        let there = snap.refs.get(&full)?;
        let tip = snap.refs.get(&format!("refs/heads/{branch}"))?;
        let (incoming, own) = match self.diverged(tip, there) {
            Some((theirs, mine)) => {
                let new = self.unmatched_of(&theirs, &mine);
                (
                    self.commit_list(&new, new.len()),
                    self.unmatched_of(&mine, &theirs).len(),
                )
            }
            // Too far apart to compare change by change: by commit.
            None => {
                let (own, new) = ahead_behind_of(self.git(), tip.as_str(), there.as_str()).ok()?;
                (self.commits_between(there, &[tip], new), own)
            }
        };
        Some(Canonical {
            name: short_ref(&full),
            full,
            new: incoming.commits.len() + incoming.more,
            own,
            incoming,
        })
    }

    /// The commits `from` has that none of `hide` do, newest first, as a
    /// card lists them; `count` is how many there are, already counted.
    fn commits_between(&self, from: Oid, hide: &[Oid], count: usize) -> crate::CommitList {
        let hide: Vec<&str> = hide.iter().map(Oid::as_str).collect();
        self.commits_listed(from, "--not", &hide, count)
    }

    /// The first [`crate::COMMIT_LIST_CAP`] commits of `from` less what
    /// `hide` reaches (`hide_flag` first: `--not`, so each of `hide` is a
    /// revision to hide), as a card lists them out of `count`.
    fn commits_listed(
        &self,
        from: Oid,
        hide_flag: &str,
        hide: &[&str],
        count: usize,
    ) -> crate::CommitList {
        let max = format!("--max-count={}", crate::COMMIT_LIST_CAP);
        let mut args = vec!["rev-list", &max, from.as_str(), hide_flag];
        args.extend(hide);
        if hide.is_empty() {
            args.pop();
        }
        let Ok(out) = self.git().text(&args) else {
            return crate::CommitList::default();
        };
        let listed: Vec<Oid> = out
            .lines()
            .filter_map(|line| Oid::parse(line).ok())
            .collect();
        self.commit_list(&listed, count)
    }

    /// `oids`, up to [`crate::COMMIT_LIST_CAP`] of them, as a card lists
    /// them, out of `count`.
    fn commit_list(&self, oids: &[Oid], count: usize) -> crate::CommitList {
        let oids = &oids[..oids.len().min(crate::COMMIT_LIST_CAP)];
        let facts = self.facts(oids);
        let commits: Vec<crate::CommitLine> = oids
            .iter()
            .filter_map(|oid| {
                let facts = facts.get(oid)?;
                let (summary, body) = match facts.message.split_once('\n') {
                    Some((summary, body)) => (summary.trim().to_string(), body.trim().to_string()),
                    None => (facts.message.trim().to_string(), String::new()),
                };
                Some(crate::CommitLine {
                    id: oid.to_string(),
                    summary,
                    body,
                    author: facts.name.clone(),
                    when: facts.when,
                })
            })
            .collect();
        crate::CommitList {
            more: count.saturating_sub(commits.len()),
            commits,
        }
    }

    /// What a pull of `branch` from `target` (a full ref) would do, as the
    /// refs here stand. `own` says `target` is where the branch pushes, so
    /// a divergence may be its own rewrite ([`PullPlan::Rewritten`]).
    /// `None` for a branch or target that does not resolve.
    pub fn pull_plan_onto(&self, branch: &str, target: &str, own: bool) -> Option<PullPlan> {
        let git = self.git();
        let theirs_tip = ref_oid(git, target)?;
        let mine_tip = ref_oid(git, &format!("refs/heads/{branch}"))?;
        let (mine, theirs) = ahead_behind_of(git, mine_tip.as_str(), theirs_tip.as_str()).ok()?;
        Some(match (mine, theirs) {
            (_, 0) => PullPlan::UpToDate,
            (0, theirs) => PullPlan::FastForward { theirs },
            (mine, theirs) => match own
                .then(|| self.rewrite_dropping(branch, mine_tip, theirs_tip))
                .flatten()
            {
                Some(carried) => PullPlan::Rewritten {
                    mine,
                    theirs,
                    whole: carried.whole(),
                },
                None => PullPlan::Rebase { mine, theirs },
            },
        })
    }

    /// The commits each of `a` and `b` has that the other lacks: `(only
    /// b's, only a's)`, newest first, from one `git rev-list
    /// --left-right`. `None` when either side is past
    /// [`DIVERGENCE_LIMIT`], which is no comparison anyone should be told
    /// the answer to by change.
    fn diverged(&self, a: Oid, b: Oid) -> Option<(Vec<Oid>, Vec<Oid>)> {
        // Enough that one side is past the limit if the list is cut short:
        // two limits and one more cannot all be on one side's other.
        let max = format!("--max-count={}", 2 * DIVERGENCE_LIMIT + 2);
        let out = self
            .git()
            .text(&["rev-list", "--left-right", &max, &format!("{a}...{b}")])
            .ok()?;
        let (mut only_a, mut only_b) = (Vec::new(), Vec::new());
        for line in out.lines() {
            if let Some(oid) = line.strip_prefix('<') {
                only_a.push(Oid::parse(oid).ok()?);
            } else if let Some(oid) = line.strip_prefix('>') {
                only_b.push(Oid::parse(oid).ok()?);
            }
        }
        (only_a.len() <= DIVERGENCE_LIMIT && only_b.len() <= DIVERGENCE_LIMIT)
            .then_some((only_b, only_a))
    }

    /// What each of `oids` says about itself, from one `git log
    /// --no-walk`. A commit that is not here is not in the answer. Kept
    /// by object name, which fixes a commit's content: the same hundreds
    /// of commits are compared at every refresh of a branch far from its
    /// base.
    fn facts(&self, oids: &[Oid]) -> HashMap<Oid, Facts> {
        thread_local! {
            static FACTS: std::cell::RefCell<HashMap<Oid, Facts>> =
                std::cell::RefCell::new(HashMap::new());
        }
        let mut known = HashMap::new();
        let mut missing: Vec<Oid> = Vec::new();
        FACTS.with(|cache| {
            let cache = cache.borrow();
            for oid in oids {
                match cache.get(oid) {
                    Some(facts) => {
                        known.insert(*oid, facts.clone());
                    }
                    None if !missing.contains(oid) => missing.push(*oid),
                    None => {}
                }
            }
        });
        for chunk in missing.chunks(500) {
            let input: String = chunk.iter().map(|oid| format!("{oid}\n")).collect();
            let Ok(out) = self.git().run_with_input(
                &[
                    "log",
                    "--no-walk=unsorted",
                    "--stdin",
                    "--no-show-signature",
                    "-z",
                    "--format=%H%x1f%P%x1f%ae%x1f%an%x1f%at%x1f%s%x1f%B",
                ],
                input.as_bytes(),
            ) else {
                continue;
            };
            for record in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
                let text = String::from_utf8_lossy(record);
                let mut fields = text.splitn(7, '\x1f');
                let (Some(oid), Some(parents), Some(email), Some(name), Some(when)) = (
                    fields.next(),
                    fields.next(),
                    fields.next(),
                    fields.next(),
                    fields.next(),
                ) else {
                    continue;
                };
                let (summary, message) = (fields.next(), fields.next());
                let Ok(oid) = Oid::parse(oid.trim_start_matches('\n')) else {
                    continue;
                };
                let facts = Facts {
                    parents: parents.split_whitespace().count(),
                    email: email.to_string(),
                    name: name.to_string(),
                    when: when.parse().unwrap_or(0),
                    summary: summary.unwrap_or_default().to_string(),
                    message: message.unwrap_or_default().to_string(),
                };
                FACTS.with(|cache| {
                    let mut cache = cache.borrow_mut();
                    if cache.len() >= 20_000 {
                        cache.clear();
                    }
                    cache.insert(oid, facts.clone());
                });
                known.insert(oid, facts);
            }
        }
        known
    }

    /// The change each of `oids` makes, to be found again after a rebase:
    /// its patch id, git's own, or for a commit that changes nothing its
    /// message and author, which a rebase keeps (`--allow-empty`'s
    /// markers). `None` for a merge, which has no change of its own. Read
    /// a hundred commits to a `git diff-tree --stdin -p | git patch-id`,
    /// and kept by object name, which fixes a commit's content: a branch
    /// far behind its base compares the same thousand commits at every
    /// refresh. A commit the commands could not read is not in the answer.
    fn changes(&self, oids: &[Oid]) -> HashMap<Oid, Option<Change>> {
        thread_local! {
            static CHANGES: std::cell::RefCell<HashMap<Oid, Option<Change>>> =
                std::cell::RefCell::new(HashMap::new());
        }
        let mut known = HashMap::new();
        let mut todo: Vec<Oid> = Vec::new();
        CHANGES.with(|cache| {
            let cache = cache.borrow();
            for oid in oids {
                match cache.get(oid) {
                    Some(change) => {
                        known.insert(*oid, change.clone());
                    }
                    None if !todo.contains(oid) => todo.push(*oid),
                    None => {}
                }
            }
        });
        if todo.is_empty() {
            return known;
        }
        let facts = self.facts(&todo);
        for chunk in todo.chunks(100) {
            let input: String = chunk.iter().map(|oid| format!("{oid}\n")).collect();
            let git = self.git();
            // A merge prints nothing here, and so does a commit that
            // changes nothing: neither has a patch id.
            let ids = git
                .run_with_input(
                    &[
                        "diff-tree",
                        "--stdin",
                        "-p",
                        "--root",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--no-renames",
                        "--src-prefix=a/",
                        "--dst-prefix=b/",
                    ],
                    input.as_bytes(),
                )
                .and_then(|patches| git.run_with_input(&["patch-id", "--stable"], &patches));
            let Ok(ids) = ids else { continue };
            let mut patch_ids: HashMap<Oid, String> = HashMap::new();
            for line in String::from_utf8_lossy(&ids).lines() {
                let Some((id, commit)) = line.split_once(' ') else {
                    continue;
                };
                if let Ok(commit) = Oid::parse(commit) {
                    patch_ids.insert(commit, id.to_string());
                }
            }
            for oid in chunk {
                let change = match patch_ids.remove(oid) {
                    Some(id) => Some(Change::Patch(id)),
                    None => facts
                        .get(oid)
                        .filter(|facts| facts.parents <= 1)
                        .map(|facts| Change::Empty(facts.message.clone(), facts.email.clone())),
                };
                CHANGES.with(|cache| {
                    let mut cache = cache.borrow_mut();
                    if cache.len() >= 50_000 {
                        cache.clear();
                    }
                    cache.insert(*oid, change.clone());
                });
                known.insert(*oid, change);
            }
        }
        known
    }

    /// The commits of `commits` that make a change none of `against` does,
    /// in the order given: merges passed over, having no change of their
    /// own to compare.
    fn unmatched_of(&self, commits: &[Oid], against: &[Oid]) -> Vec<Oid> {
        let everything: Vec<Oid> = commits.iter().chain(against).copied().collect();
        let changes = self.changes(&everything);
        let facts = self.facts(commits);
        let theirs: HashSet<Change> = against
            .iter()
            .filter_map(|oid| changes.get(oid).cloned().flatten())
            .collect();
        commits
            .iter()
            .copied()
            .filter(|oid| facts.get(oid).is_none_or(|facts| facts.parents <= 1))
            .filter(|oid| {
                changes
                    .get(oid)
                    .cloned()
                    .flatten()
                    .is_none_or(|change| !theirs.contains(&change))
            })
            .collect()
    }

    /// Whether the commits `there` has that `tip` lacks are `branch`'s own
    /// from before it was rewritten here, and if so what a push replacing
    /// them would lose ([`Carried`]). Its own when either holds:
    ///
    /// - every one of them makes the same change as a commit `tip` has
    ///   that `there` lacks (git's patch-id, as `git cherry` compares) —
    ///   a rebase, a reword, an amend that kept the change; merges are
    ///   passed over, having no change of their own to compare;
    /// - `there` is a commit `branch` itself has held — pointed at, or had
    ///   in its history (its reflog): everything there was in this branch,
    ///   whatever was done to it since. Pointed at alone missed a branch
    ///   that took the remote's tip in a merge and was then rewritten from
    ///   its root, with files taken out of every commit: no patch matched,
    ///   it never pointed at the tip, and the push replacing the remote's
    ///   history was offered as an ordinary one, with a pull beside it
    ///   (2026-10-22: "Why doesn't push show as a forced one, given the
    ///   lack of common ancestry?").
    ///
    /// `None` when neither holds: someone else's commits, which are for a
    /// rebase to take. A rewrite the agent made in a checkout in a VM
    /// reaches the folder's reflog as the IDE moving the branch, so it
    /// reads the same here.
    pub fn rewrite_dropping(&self, branch: &str, tip: Oid, there: Oid) -> Option<Carried> {
        let (theirs, mine) = self.diverged(tip, there)?;
        if theirs.is_empty() || mine.is_empty() {
            return None;
        }
        let held = self.has_held(branch, there);
        // A merge there is someone's — a host's "Update branch", a
        // maintainer's — and has no change of its own to find here, so
        // only the branch having held it makes it this branch's
        // (review, 2026-10-20: a merge alone read as "nothing is lost").
        if !held {
            let facts = self.facts(&theirs);
            if theirs
                .iter()
                .any(|oid| facts.get(oid).is_some_and(|facts| facts.parents > 1))
            {
                return None;
            }
        }
        // Whose they are is one question, what a push loses another. Its
        // own when it pointed there, or when each of them makes a change
        // one of its own commits makes; content alone cannot say whose —
        // someone's empty commit changes nothing, and so is "here". What
        // replacing them loses is judged by content, in aggregate.
        let own = held || self.unmatched_of(&theirs, &mine).is_empty();
        own.then(|| self.carried(tip, there, &theirs, &mine))
    }

    /// Whether `branch` has ever held `there`: pointed at it, or at a
    /// commit with it in its history, by the branch's reflog. Its newest
    /// [`HELD_LOOKBACK`] entries, since this is asked at every refresh of
    /// the sync counts; and a yes is kept, a reflog only gaining entries
    /// until it is expired.
    fn has_held(&self, branch: &str, there: Oid) -> bool {
        thread_local! {
            static HELD: std::cell::RefCell<HashSet<(PathBuf, String, Oid)>> =
                std::cell::RefCell::new(HashSet::new());
        }
        let key = (self.git_dir.clone(), branch.to_string(), there);
        if HELD.with(|held| held.borrow().contains(&key)) {
            return true;
        }
        let git = self.git();
        let max = format!("--max-count={HELD_LOOKBACK}");
        let log = git.output(
            &[
                "log",
                "-g",
                "--no-show-signature",
                "--format=%H",
                &max,
                &format!("refs/heads/{branch}"),
            ],
            None,
        );
        let entries: Vec<Oid> = log
            .ok()
            .filter(|out| out.status.success())
            .map(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .filter_map(|line| Oid::parse(line).ok())
                    .filter(|oid| !oid.is_zero())
                    .collect()
            })
            .unwrap_or_default();
        // `there` is in the history of some entry when nothing of its own
        // history is outside every entry's: one walk for them all.
        let held = entries.contains(&there)
            || (!entries.is_empty() && {
                let mut args = vec![
                    "rev-list",
                    "--ignore-missing",
                    "-n1",
                    there.as_str(),
                    "--not",
                ];
                args.extend(entries.iter().map(Oid::as_str));
                git.text(&args).is_ok_and(|out| out.is_empty())
            });
        if held {
            HELD.with(|cache| cache.borrow_mut().insert(key));
        }
        held
    }

    /// What a push of `tip` over `there` would lose ([`Carried`]): `there`
    /// merged into `tip` from where they parted, and each file the merge
    /// would leave other than `tip` has it named — `missing` where the
    /// merge is clean, `differing` where it conflicts. A file the remote
    /// deleted that `tip` keeps is missing too: its deletion is a change.
    /// With no common ancestor, or a merge that cannot be made, every file
    /// the remote has that `tip` does not have alike is differing.
    fn carried(&self, tip: Oid, there: Oid, theirs: &[Oid], mine: &[Oid]) -> Carried {
        // Asked at every refresh of the sync counts, several a second on a
        // checkout in a VM, about the same two tips: a merge and its diffs
        // once per pair.
        thread_local! {
            static KNOWN: std::cell::RefCell<HashMap<(Oid, Oid), Carried>> =
                std::cell::RefCell::new(HashMap::new());
        }
        if let Some(known) = KNOWN.with(|known| known.borrow().get(&(tip, there)).cloned()) {
            return known;
        }
        let mut carried = self.carried_now(tip, there);
        self.attribute(&mut carried, theirs, mine);
        KNOWN.with(|known| {
            let mut known = known.borrow_mut();
            if known.len() >= 16 {
                known.clear();
            }
            known.insert((tip, there), carried.clone());
        });
        carried
    }

    /// This branch's authors: who wrote `mine`, and the project's author
    /// here — the repository's own `user.email`, never the host's.
    fn our_authors(&self, mine: &[Oid]) -> HashSet<String> {
        let facts = self.facts(mine);
        let mut ours: HashSet<String> = mine
            .iter()
            .filter_map(|oid| facts.get(oid))
            .map(|facts| facts.email.to_lowercase())
            .collect();
        if let Some(identity) = LocalConfig::read(self.git()).identity() {
            ours.insert(identity.email.to_lowercase());
        }
        ours
    }

    /// Who other than this branch's authors wrote the commits `there` has
    /// that `tip` lacks, and how many each, most first: what a pull brings
    /// from someone else, or a push replacing them overwrites (David,
    /// 2026-10-22: "consider if new remote commits or content appears to
    /// be from a different author"). Empty past [`DIVERGENCE_LIMIT`].
    pub(crate) fn others_there(&self, tip: Oid, there: Oid) -> Vec<(String, usize)> {
        let Some((theirs, mine)) = self.diverged(tip, there) else {
            return Vec::new();
        };
        let ours = self.our_authors(&mine);
        let facts = self.facts(&theirs);
        let mut others: std::collections::BTreeMap<String, usize> = Default::default();
        for oid in &theirs {
            if let Some(facts) = facts.get(oid) {
                let email = facts.email.to_lowercase();
                if !ours.contains(&email) {
                    *others
                        .entry(format!("{} <{email}>", facts.name))
                        .or_default() += 1;
                }
            }
        }
        let mut others: Vec<(String, usize)> = others.into_iter().collect();
        others.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        others
    }

    /// For each file `carried` names, the commits of `theirs` that changed
    /// it, and whether each is by someone other than this branch's authors
    /// (`mine`'s, and `user.email`). At most [`ATTRIBUTED`] of `theirs`
    /// are read, by one `git diff-tree --stdin`.
    fn attribute(&self, carried: &mut Carried, theirs: &[Oid], mine: &[Oid]) {
        if carried.details.is_empty() {
            return;
        }
        let ours = self.our_authors(mine);
        let read: Vec<Oid> = theirs.iter().take(ATTRIBUTED).copied().collect();
        let facts = self.facts(&read);
        let wanted: HashSet<&str> = carried
            .details
            .iter()
            .map(|loss| loss.path.as_str())
            .collect();
        let input: String = read.iter().map(|oid| format!("{oid}\n")).collect();
        // A merge has no paths here (no `-m`): it is passed over, as it is
        // not a change of anyone's to attribute.
        let Ok(out) = self.git().run_with_input(
            &[
                "diff-tree",
                "--stdin",
                "-r",
                "--root",
                "--no-renames",
                "--name-only",
                "-z",
            ],
            input.as_bytes(),
        ) else {
            return;
        };
        // `<commit>` then its paths, each NUL-ended, the next commit
        // following the last path directly: a token that is one of the
        // commits asked about is the next commit's.
        let asked: HashSet<Oid> = read.iter().copied().collect();
        let mut by_path: HashMap<String, Vec<(String, String, bool)>> = HashMap::new();
        let mut current: Option<Oid> = None;
        for token in out.split(|b| *b == 0).filter(|t| !t.is_empty()) {
            let text = String::from_utf8_lossy(token);
            if let Some(oid) = Oid::parse(&text).ok().filter(|oid| asked.contains(oid)) {
                current = Some(oid);
                continue;
            }
            let (Some(oid), true) = (current, wanted.contains(text.as_ref())) else {
                continue;
            };
            let Some(facts) = facts.get(&oid).filter(|facts| facts.parents <= 1) else {
                continue;
            };
            by_path.entry(text.to_string()).or_default().push((
                facts.summary.clone(),
                facts.name.clone(),
                !ours.contains(&facts.email.to_lowercase()),
            ));
        }
        for loss in &mut carried.details {
            loss.changed_by = by_path.remove(&loss.path).unwrap_or_default();
        }
    }

    /// Files whose content `there` has and `tip` does not have alike, by
    /// path, sorted: what a push of `tip` over `there` replaces, where no
    /// merge could say more.
    fn differing_files(&self, tip: Oid, there: Oid) -> Vec<String> {
        let Ok(out) = self.git().run(&[
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            tip.as_str(),
            there.as_str(),
        ]) else {
            return Vec::new();
        };
        out.split(|b| *b == 0)
            .filter(|path| !path.is_empty())
            .map(|path| String::from_utf8_lossy(path).to_string())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// [`Self::carried`], worked out: `git merge-tree --write-tree` of the
    /// two, which touches no working tree and no index, and whose objects
    /// go into a scratch directory that is gone once the answer is read
    /// ([`crate::cli::Git::with_scratch_objects`]): a question about a
    /// push leaves the repository with no object it did not have.
    fn carried_now(&self, tip: Oid, there: Oid) -> Carried {
        let unrelated = || Carried {
            differing: self.differing_files(tip, there),
            ..Carried::default()
        };
        if !matches!(
            merge_base_oid(self.git(), tip.as_str(), there.as_str()),
            Ok(Some(_))
        ) {
            return unrelated();
        }
        self.git()
            .with_scratch_objects(|git| self.carried_merged(git, tip, there))
            .flatten()
            .unwrap_or_else(unrelated)
    }

    /// [`Self::carried_now`] of two related commits, on `git`, whose
    /// object directory is the scratch one the merge writes into; `None`
    /// for a merge that could not be made.
    fn carried_merged(&self, git: &crate::cli::Git, tip: Oid, there: Oid) -> Option<Carried> {
        // Exit 1 is a merge with conflicts, which is the answer; anything
        // else is a merge that could not be made. Conflict markers are in
        // git's own style whatever the repository's config says, and the
        // messages are not read.
        let merged = git.output(
            &[
                "-c",
                "merge.conflictStyle=merge",
                "merge-tree",
                "--write-tree",
                "-z",
                "--no-messages",
                tip.as_str(),
                there.as_str(),
            ],
            None,
        );
        let out = merged
            .ok()
            .filter(|out| matches!(out.status.code(), Some(0 | 1)))?;
        let mut tokens = out.stdout.split(|b| *b == 0);
        let tree = tokens
            .next()
            .and_then(|token| Oid::parse(&String::from_utf8_lossy(token)).ok())?;
        // The conflicted paths and their sides: `<mode> <oid> <stage>\t<path>`
        // until the empty token, stage 1 the ancestor's, 2 ours, 3 theirs.
        let mut conflicts: std::collections::BTreeMap<String, [Option<Oid>; 3]> =
            Default::default();
        for token in tokens {
            if token.is_empty() {
                break;
            }
            let text = String::from_utf8_lossy(token);
            let Some((meta, path)) = text.split_once('\t') else {
                continue;
            };
            let mut fields = meta.split(' ');
            let (_mode, oid, stage) = (fields.next(), fields.next(), fields.next());
            let (Some(oid), Some(stage)) = (
                oid.and_then(|oid| Oid::parse(oid).ok()),
                stage.and_then(|stage| stage.parse::<usize>().ok()),
            ) else {
                continue;
            };
            if (1..=3).contains(&stage) {
                conflicts.entry(path.to_string()).or_default()[stage - 1] = Some(oid);
            }
        }

        let mut carried = Carried::default();
        // Every file the merge leaves other than `tip` has it, except the
        // conflicted ones, whose merged side is markers: changed, added,
        // or — a file of `tip`'s the merge no longer has — deleted there.
        let changed = git.run(&[
            "diff-tree",
            "-r",
            "-z",
            "--raw",
            "--no-renames",
            tip.as_str(),
            tree.as_str(),
        ]);
        let mut missing: Vec<String> = changed
            .map(|out| raw_changes(&out))
            .unwrap_or_default()
            .into_iter()
            .map(|change| change.path)
            .filter(|path| !conflicts.contains_key(path))
            .collect();
        missing.sort();
        missing.dedup();
        carried.missing = missing;
        carried.differing = conflicts.keys().cloned().collect();

        let missing_shown: Vec<&String> = carried.missing.iter().take(LOSS_DETAILS).collect();
        let mut details = self.missing_details(git, tip, tree, &missing_shown);
        for path in &missing_shown {
            carried.details.push(Loss {
                detail: details.remove(*path).unwrap_or_default(),
                path: (*path).clone(),
                differing: false,
                changed_by: Vec::new(),
            });
        }
        let room = LOSS_DETAILS.saturating_sub(carried.details.len());
        let shown: Vec<(&String, &[Option<Oid>; 3])> = conflicts.iter().take(room).collect();
        let merged_blobs = read_blobs(
            git,
            &shown
                .iter()
                .map(|(path, _)| format!("{tree}:{path}"))
                .collect::<Vec<_>>(),
        )
        .unwrap_or_else(|_| vec![None; shown.len()]);
        for ((path, sides), merged) in shown.into_iter().zip(merged_blobs) {
            carried.details.push(Loss {
                detail: self.conflict_detail(sides, merged.as_deref()),
                path: path.clone(),
                differing: true,
                changed_by: Vec::new(),
            });
        }
        Some(carried)
    }

    /// The diff merging the remote's change into `tip` would apply to each
    /// of `paths`, whose merged side is in `merged`'s tree, which `git`'s
    /// objects hold: from each one's first hunk, capped. One `git diff-tree
    /// -p` for them all, cut at its file headers; a path whose header is
    /// quoted (it has a character git quotes) is asked for alone.
    fn missing_details(
        &self,
        git: &crate::cli::Git,
        tip: Oid,
        merged: Oid,
        paths: &[&String],
    ) -> HashMap<String, String> {
        let diff = |paths: &[&String]| -> String {
            let mut args = vec![
                "--literal-pathspecs",
                "diff-tree",
                "-p",
                "-U3",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                tip.as_str(),
                merged.as_str(),
                "--",
            ];
            args.extend(paths.iter().map(|path| path.as_str()));
            git.run(&args)
                .map(|out| String::from_utf8_lossy(&out).to_string())
                .unwrap_or_default()
        };
        let mut sections: HashMap<String, String> = HashMap::new();
        let all = diff(paths);
        let mut starts: Vec<usize> = all.match_indices("diff --git ").map(|(at, _)| at).collect();
        starts.push(all.len());
        for window in starts.windows(2) {
            let section = &all[window[0]..window[1]];
            let header = section.lines().next().unwrap_or_default();
            for path in paths {
                if header == format!("diff --git a/{path} b/{path}") {
                    sections.insert((*path).clone(), section.to_string());
                }
            }
        }
        let mut details = HashMap::new();
        for path in paths {
            let section = match sections.remove(*path) {
                Some(section) => section,
                None => diff(&[*path]),
            };
            details.insert((*path).clone(), patch_body(&section));
        }
        details
    }

    /// What a file both sides changed looks like, from its three sides in
    /// the conflict (ancestor, ours, theirs) and what the merge left at
    /// its path: the conflicting regions as git marks them, two lines
    /// either side, "this branch" against "there".
    fn conflict_detail(&self, sides: &[Option<Oid>; 3], merged: Option<&[u8]>) -> String {
        let [ancestor, ours, theirs] = *sides;
        let (Some(ours), Some(theirs)) = (ours, theirs) else {
            return match ours {
                None => "Deleted in this branch, changed there.".to_string(),
                Some(_) => "Changed in this branch, deleted there.".to_string(),
            };
        };
        // Made on both sides, with nothing to merge from: this branch's
        // version against theirs.
        if ancestor.is_none() {
            return format!(
                "Made on both sides; this branch's version against theirs:\n{}",
                self.blob_pair_diff(ours, theirs)
            );
        }
        let text = String::from_utf8_lossy(merged.unwrap_or_default())
            .lines()
            .map(|line| {
                if line.starts_with("<<<<<<<") {
                    "<<<<<<< this branch".to_string()
                } else if line.starts_with(">>>>>>>") {
                    ">>>>>>> there".to_string()
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let lines: Vec<&str> = text.lines().collect();
        let mut keep = vec![false; lines.len()];
        let mut inside = false;
        for (at, line) in lines.iter().enumerate() {
            if line.starts_with("<<<<<<<") {
                inside = true;
            }
            if inside {
                let end = (at + 3).min(lines.len());
                for near in &mut keep[at.saturating_sub(2)..end] {
                    *near = true;
                }
            }
            if line.starts_with(">>>>>>>") {
                inside = false;
            }
        }
        let mut out = String::new();
        let mut gap = false;
        for (line, keep) in lines.iter().zip(keep) {
            if keep {
                if gap && !out.is_empty() {
                    out.push_str("…\n");
                }
                out.push_str(line);
                out.push('\n');
                gap = false;
            } else {
                gap = true;
            }
        }
        if out.is_empty() {
            return "Changed differently here and there.".to_string();
        }
        capped_lines(&out)
    }

    /// The unified diff from blob `old` to blob `new`, from its first hunk,
    /// capped.
    fn blob_pair_diff(&self, old: Oid, new: Oid) -> String {
        self.git()
            .run(&[
                "diff",
                "-U3",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                old.as_str(),
                new.as_str(),
            ])
            .map(|out| patch_body(&String::from_utf8_lossy(&out)))
            .unwrap_or_default()
    }

    /// Fetch every configured remote: the base and a named push remote
    /// both, which in a fork's setup are two. The fetch reaches into the
    /// submodules whose commits it brings, so it carries the rewrites that
    /// fetch those on this repository's host by its scheme
    /// ([`crate::transport`]).
    pub fn fetch_all_command(&self) -> (String, Vec<String>) {
        let mut args = self.align_args();
        args.extend(["fetch", "--all", "--prune"].map(String::from));
        self.git_command_owned(args)
    }

    /// For a push target that is a URL: the ask for its tip there, whose
    /// output goes to [`record_remote_tip`]. `None` for a named remote,
    /// whose fetch keeps a tracking ref instead.
    pub fn ask_push_tip_command(&self, branch: &str) -> Option<(String, Vec<String>, PushTarget)> {
        let target = self.push_target(branch);
        if target.named {
            return None;
        }
        let (program, args) = self.git_command_owned(vec![
            "ls-remote".into(),
            target.remote.clone(),
            format!("refs/heads/{}", target.branch),
        ]);
        Some((program, args, target))
    }

    /// The fetch that brings a URL push target's tip here when it is not
    /// yet, so it can be counted against. Objects only: no ref is written,
    /// and no FETCH_HEAD.
    pub fn fetch_push_tip_command(&self, target: &PushTarget) -> Option<(String, Vec<String>)> {
        let tip = remote_tip(&target.remote, &target.branch)??;
        if self.have_commit(tip) {
            return None;
        }
        Some(self.git_command_owned(vec![
            "fetch".into(),
            "--no-tags".into(),
            "--no-write-fetch-head".into(),
            target.remote.clone(),
            format!("refs/heads/{}", target.branch),
        ]))
    }

    /// Whether this repository has the commit `oid`.
    fn have_commit(&self, oid: Oid) -> bool {
        self.git()
            .output(&["cat-file", "-e", &format!("{oid}^{{commit}}")], None)
            .is_ok_and(|out| out.status.success())
    }

    /// How `branch` — any local branch, not only the one checked out here —
    /// relates to where it pushes and to what it is rebased onto.
    ///
    /// `ahead` is against the push target: commits it does not have. With
    /// no tip known there — a branch it does not have, or a URL not yet
    /// asked — it is what no remote's refs reach. `behind` is against the
    /// base when there is one, and the push target otherwise.
    pub fn sync_status_of(&self, branch: &str) -> Result<SyncStatus> {
        let git = self.git();
        let snap = self.snap()?;
        let Some(tip) = snap.refs.get(&format!("refs/heads/{branch}")) else {
            return Ok(SyncStatus::no_upstream());
        };
        let has_upstream = snap.cfg.get(&format!("branch.{branch}.remote")).is_some();
        if !has_upstream && snap.cfg.remote_names().is_empty() {
            return Ok(SyncStatus::no_upstream());
        }
        let target = push_target_in(&snap.cfg, branch);
        // The push target's tip: a tracking ref, or what the URL said —
        // `None` there for a URL not asked yet, `Some(None)` for a branch
        // it does not have.
        let observed = (!target.named)
            .then(|| remote_tip(&target.remote, &target.branch))
            .flatten();
        let there = match target.tracking_ref() {
            Some(name) => snap.refs.get(&name),
            None => observed.flatten(),
        };
        // A tip named but not here — a URL whose fetch has not landed —
        // cannot be counted against.
        let there = there.filter(|oid| target.named || self.have_commit(*oid));
        let base = base_ref_in(&snap, branch);
        let base_tip = base.as_deref().and_then(|name| snap.refs.get(name));

        let mut status = SyncStatus {
            upstream: Some(target.display()),
            base: base.as_deref().map(short_ref),
            push_by_url: !target.named,
            ..SyncStatus::no_upstream()
        };
        match there {
            Some(there) => {
                let (ahead, behind_target) = ahead_behind_of(git, tip.as_str(), there.as_str())?;
                status.ahead = ahead;
                status.behind = behind_target;
                status.own_behind = behind_target;
                if behind_target > 0 {
                    status.replaces = Some((there.to_string(), behind_target));
                    // The push target's commits are this branch's own,
                    // rewritten here: nothing to catch up with, and the
                    // push is what replaces them.
                    if ahead > 0 {
                        status.rewritten = self.rewrite_dropping(branch, tip, there);
                        if status.rewritten.is_some() {
                            status.own_behind = 0;
                            if base.is_none() {
                                status.behind = 0;
                            }
                        }
                    }
                }
            }
            None => {
                // What ANY remote's refs reach is hidden, not only the push
                // remote's: a fork shares its parent's history, and a URL
                // push remote has no tracking refs at all.
                let count =
                    git.text(&["rev-list", "--count", tip.as_str(), "--not", "--remotes"])?;
                status.ahead = count.trim().parse()?;
                // No tip to count against. A named remote without the
                // branch, or a URL that said it has none, is a branch the
                // push creates; a URL not asked yet, or whose tip has not
                // been fetched, is unknown, and the count is a ceiling.
                if target.named || observed == Some(None) {
                    status.new_branch = true;
                } else {
                    status.push_unknown = true;
                }
            }
        }
        if let Some(base_tip) = base_tip {
            status.behind = ahead_behind_of(git, tip.as_str(), base_tip.as_str())?.1;
        }
        // The pull request's own count: what the push sends that the
        // canonical branch does not already have — a branch just rebased
        // onto main sends main's new commits too, and they are not its own.
        status.canonical = self.canonical_in(&snap, branch);
        status.on_canonical = pushes_to_canonical_in(&snap, branch);
        // ↑'s commits, walked as `ahead` was counted — less the canonical
        // branch's, when there is one, which makes the count `own_ahead`.
        let canonical_tip = status
            .canonical
            .as_ref()
            .and_then(|canonical| snap.refs.get(&canonical.full));
        let mut hide: Vec<&str> = Vec::new();
        match &there {
            Some(there) => hide.push(there.as_str()),
            None => hide.push("--remotes"),
        }
        if let Some(canonical_tip) = &canonical_tip {
            hide.push(canonical_tip.as_str());
        }
        status.own_ahead = if status.canonical.is_some() {
            let mut args = vec!["rev-list", "--count", tip.as_str(), "--not"];
            args.extend(&hide);
            git.text(&args)?.trim().parse()?
        } else {
            status.ahead
        };
        status.sends = self.commits_listed(tip, "--not", &hide, status.own_ahead);
        // ↓'s: what the push target has that the branch lacks, unless
        // those are the branch's own rewritten, which `own_behind` is then
        // 0 for.
        if let Some(there) = there.filter(|_| status.own_behind > 0) {
            status.incoming = self.commits_between(there, &[tip], status.own_behind);
        }
        // Whose the commits there are, whether a pull would bring them or a
        // push replace them.
        if let Some(there) = there.filter(|_| status.replaces.is_some()) {
            status.others_there = self.others_there(tip, there);
        }
        Ok(status)
    }

    /// The push of `branch` by name, as [`GitWorkspace::push_target`]
    /// resolves it: `<remote> refs/heads/<branch>:refs/heads/<name>`, with
    /// `--set-upstream` only for a branch that tracks nothing yet — never
    /// over an upstream that is the base (a fork's `origin/main`), which
    /// it would replace with the push target. `extra_refspecs` ride along
    /// after it.
    pub fn push_branch_command(
        &self,
        branch: &str,
        extra_refspecs: &[&str],
    ) -> (String, Vec<String>) {
        self.push_branch_command_leased(branch, None, extra_refspecs)
    }

    /// [`GitWorkspace::push_branch_command`] replacing what the push target
    /// has — a rebased branch's push — leased on `expected`, the tip the
    /// IDE last saw there: a push that finds anything else there refuses,
    /// so commits someone pushed since are never overwritten unseen.
    pub fn push_branch_command_leased(
        &self,
        branch: &str,
        expected: Option<&str>,
        extra_refspecs: &[&str],
    ) -> (String, Vec<String>) {
        let target = self.push_target(branch);
        // The submodule commits the branch records are pushed first, each
        // on its own branch ([`GitWorkspace::submodule_pushes`]); this one
        // only checks they are there. git's `on-demand` hands the parent's
        // refspec to each submodule's push, and a submodule without a
        // branch of that name refused the whole push (2026-10-20:
        // "src refspec 'refs/heads/intel-2026-10' must name a ref").
        let mut args = self.align_args();
        args.extend(["push", crate::PUSH_SUBMODULES_CHECK].map(String::from));
        if self
            .config_string(&format!("branch.{branch}.merge"))
            .is_none()
        {
            args.push("--set-upstream".to_string());
        }
        if let Some(expected) = expected {
            args.push(format!(
                "--force-with-lease=refs/heads/{}:{expected}",
                target.branch
            ));
        }
        args.push(target.remote.clone());
        args.push(format!("refs/heads/{branch}:refs/heads/{}", target.branch));
        args.extend(extra_refspecs.iter().map(|s| (*s).to_string()));
        self.git_command_owned(args)
    }
}

/// [`GitWorkspace::push_target`], from a config already read.
fn push_target_in(cfg: &LocalConfig, branch: &str) -> PushTarget {
    let get = |key: &str| cfg.get(key).map(str::to_string);
    let upstream_remote = get(&format!("branch.{branch}.remote"));
    let remote = get(&format!("branch.{branch}.pushRemote"))
        .or_else(|| get("remote.pushDefault"))
        .or_else(|| upstream_remote.clone())
        .unwrap_or_else(|| cfg.default_remote());
    let merge = get(&format!("branch.{branch}.merge"))
        .and_then(|merge| merge.strip_prefix("refs/heads/").map(str::to_string));
    let push_default = get("push.default").unwrap_or_else(|| "simple".into());
    let to_upstream_name = matches!(push_default.as_str(), "upstream" | "tracking")
        && upstream_remote.as_deref() == Some(remote.as_str());
    let name = match merge {
        Some(merge) if to_upstream_name => merge,
        _ => branch.to_string(),
    };
    PushTarget {
        named: cfg.is_named_remote(&remote),
        remote,
        branch: name,
    }
}

/// [`GitWorkspace::base_ref_of`], from the config and refs already read.
fn base_ref_in(snap: &Snap, branch: &str) -> Option<String> {
    let target = push_target_in(&snap.cfg, branch);
    let local = format!("refs/heads/{branch}");
    snap.refs.get(&local)?;
    // The configured upstream, when its ref is here.
    if let Some(upstream) = snap
        .refs
        .upstream
        .get(&local)
        .filter(|upstream| snap.refs.oids.contains_key(*upstream))
    {
        return (Some(upstream) != target.tracking_ref().as_ref()).then(|| upstream.clone());
    }
    let upstream_remote = snap.cfg.get(&format!("branch.{branch}.remote"))?;
    if snap.cfg.is_named_remote(upstream_remote) {
        return None;
    }
    // The upstream names a URL: the remote this repository was cloned
    // from has the default branch it is a contribution to.
    snap.refs
        .symref
        .get(&format!("refs/remotes/{}/HEAD", snap.cfg.default_remote()))
        .cloned()
}

/// [`GitWorkspace::canonical_ref_of`] before the branch's own push target
/// is ruled out.
fn canonical_candidate_in(snap: &Snap, branch: &str) -> Option<String> {
    let candidate = base_ref_in(snap, branch).or_else(|| {
        let remote = snap.cfg.default_remote();
        snap.refs
            .symref
            .get(&format!("refs/remotes/{remote}/HEAD"))
            .cloned()
            .or_else(|| {
                ["main", "master"]
                    .iter()
                    .map(|name| format!("refs/remotes/{remote}/{name}"))
                    .find(|name| snap.refs.oids.contains_key(name))
            })
    })?;
    snap.refs.oids.contains_key(&candidate).then_some(candidate)
}

fn canonical_ref_in(snap: &Snap, branch: &str) -> Option<String> {
    let candidate = canonical_candidate_in(snap, branch)?;
    let own = push_target_in(&snap.cfg, branch).tracking_ref();
    (own.as_deref() != Some(candidate.as_str())).then_some(candidate)
}

fn pushes_to_canonical_in(snap: &Snap, branch: &str) -> bool {
    let own = push_target_in(&snap.cfg, branch).tracking_ref();
    own.is_some() && canonical_candidate_in(snap, branch) == own
}

/// A submodule's push that the parent's push needs first: its commit the
/// parent records, on the submodule's branch that holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmodulePush {
    /// The submodule's path in the parent.
    pub path: PathBuf,
    /// The branch pushed.
    pub branch: String,
    /// Where it goes, for the keys and the askpass.
    pub url: Option<String>,
    /// The commits it sends that no remote-tracking ref of the submodule
    /// has — what the Push card says it takes along.
    pub commits: usize,
    pub program: String,
    pub args: Vec<String>,
}

impl GitWorkspace {
    /// The pushes of submodule commits that `branch` records and no
    /// remote-tracking ref of the submodule has: each on the submodule's
    /// branch that holds it — the one checked out when it does, else any —
    /// to the same name on its push target, its upstream set when it has
    /// none. An error names a submodule whose commit no branch holds, which
    /// nothing can push: the parent is not pushed pointing at a commit
    /// only this machine has (David, 2026-10-06). A submodule not cloned
    /// here is passed over; the parent's `--recurse-submodules=check`
    /// refuses then, in git's words. The submodules are the ones the
    /// branch's own `.gitmodules` names, read as git config from the commit.
    pub fn submodule_pushes(
        &self,
        branch: &str,
    ) -> std::result::Result<Vec<SubmodulePush>, String> {
        let git = self.git();
        let Some(tip) = ref_oid(git, &format!("refs/heads/{branch}")) else {
            return Ok(Vec::new());
        };
        // The parent's URL, whose scheme every push below is rewritten to
        // on its host: asked once, since each asks the user's git.
        let base = self.base_url();
        let paths: Vec<String> = git
            .output(
                &[
                    "config",
                    "-z",
                    "--blob",
                    &format!("{tip}:.gitmodules"),
                    "--get-regexp",
                    r"^submodule\..*\.path$",
                ],
                None,
            )
            .ok()
            .filter(|out| out.status.success())
            .map(|out| {
                out.stdout
                    .split(|b| *b == 0)
                    .filter_map(|record| {
                        let text = String::from_utf8_lossy(record);
                        let (_, path) = text.split_once('\n')?;
                        Some(path.trim().to_string())
                    })
                    .collect()
            })
            .unwrap_or_default();
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        // What the commit records at each: a gitlink is the only one that
        // is a submodule.
        let mut args = vec!["ls-tree", "-z", tip.as_str(), "--"];
        args.extend(paths.iter().map(String::as_str));
        let Ok(listing) = git.run(&args) else {
            return Ok(Vec::new());
        };
        let mut recorded_at: Vec<(String, Oid)> = Vec::new();
        for record in listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let text = String::from_utf8_lossy(record);
            let Some((meta, path)) = text.split_once('\t') else {
                continue;
            };
            let mut fields = meta.split(' ');
            let (mode, kind, oid) = (fields.next(), fields.next(), fields.next());
            if let (Some("160000"), Some("commit"), Some(oid)) = (mode, kind, oid) {
                if let Ok(oid) = Oid::parse(oid) {
                    recorded_at.push((path.to_string(), oid));
                }
            }
        }

        let mut pushes = Vec::new();
        for (path, recorded) in recorded_at {
            let Some(within) = GitWorkspace::open_at(&self.workdir().join(&path)) else {
                continue;
            };
            let sub = within.git();
            // The refs under `prefix` that have `recorded` in their
            // history, by name; none where the commit is not there at all.
            let holding = |prefix: &str| -> Vec<String> {
                sub.text(&[
                    "for-each-ref",
                    "--contains",
                    recorded.as_str(),
                    "--format=%(refname)",
                    prefix,
                ])
                .map(|out| out.lines().map(str::to_string).collect())
                .unwrap_or_default()
            };
            if !holding("refs/remotes/").is_empty() {
                continue;
            }
            let held_by = holding("refs/heads/");
            let head = sub
                .text(&["symbolic-ref", "-q", "HEAD"])
                .ok()
                .filter(|head| held_by.contains(head));
            let chosen = head
                .or_else(|| held_by.first().cloned())
                .and_then(|name| name.strip_prefix("refs/heads/").map(str::to_string));
            let Some(name) = chosen else {
                return Err(format!(
                    "the submodule {path} records {}, which is on none of its branches: check \
                     out a branch at it there, then push again",
                    recorded.short(7)
                ));
            };
            let target = within.push_target(&name);
            // On the parent's host, in the parent's scheme, as its fetch.
            let mut args = crate::transport::align_args(base.as_deref());
            args.push("push".to_string());
            if within
                .config_string(&format!("branch.{name}.merge"))
                .is_none()
            {
                args.push("--set-upstream".to_string());
            }
            args.push(target.remote.clone());
            args.push(format!("refs/heads/{name}:refs/heads/{}", target.branch));
            let (program, args) = within.git_command_owned(args);
            let commits = sub
                .text(&[
                    "rev-list",
                    "--count",
                    "--max-count=1000",
                    recorded.as_str(),
                    "--not",
                    "--remotes",
                ])
                .ok()
                .and_then(|count| count.trim().parse().ok())
                .unwrap_or(0);
            pushes.push(SubmodulePush {
                // Where `args` sends it: the rewrite above applies to a
                // push as to a fetch, so the keys asked for are the
                // parent's scheme's, not `.gitmodules`'s.
                url: within
                    .push_url_of(&name)
                    .map(|url| crate::transport::aligned(base.as_deref(), &url)),
                path: PathBuf::from(path),
                branch: name,
                commits,
                program,
                args,
            });
        }
        Ok(pushes)
    }

    /// The submodules whose recorded commit `target`'s new commits move:
    /// what a pull of them changes beyond the branch's own files, read from
    /// the merge base with `branch` to `target`. Both are full ref names.
    pub fn submodule_moves(&self, branch: &str, target: &str) -> Vec<PathBuf> {
        let git = self.git();
        let (Some(mine), Some(theirs)) = (ref_oid(git, branch), ref_oid(git, target)) else {
            return Vec::new();
        };
        let Ok(Some(base)) = merge_base_oid(git, mine.as_str(), theirs.as_str()) else {
            return Vec::new();
        };
        if base == theirs {
            return Vec::new();
        }
        let Ok(out) = git.run(&[
            "diff-tree",
            "-r",
            "-z",
            "--raw",
            "--no-renames",
            base.as_str(),
            theirs.as_str(),
        ]) else {
            return Vec::new();
        };
        raw_changes(&out)
            .into_iter()
            .filter(|change| change.new_mode == "160000")
            .map(|change| PathBuf::from(change.path))
            .collect()
    }
}

/// Whether a config key is one [`GitWorkspace::tracking_config`] gives:
/// `remote.<name>.url` or `.fetch`, or `branch.<name>.remote`, `.merge`,
/// or `.pushremote`, as git names them (lower-cased first and last parts).
pub fn is_tracking_key(key: &str) -> bool {
    let Some((section, rest)) = key.split_once('.') else {
        return false;
    };
    let Some((name, field)) = rest.rsplit_once('.') else {
        return false;
    };
    if name.is_empty() {
        return false;
    }
    match section {
        "remote" => matches!(field, "url" | "fetch"),
        "branch" => matches!(field, "remote" | "merge" | "pushremote"),
        _ => false,
    }
}

/// `url` without userinfo that can be a secret: `https://user:token@host/x`
/// is `https://host/x`. An ssh URL's user (`ssh://git@host`, `git@host:x`)
/// is a login name, not a credential, and stays.
pub fn without_secret(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    if matches!(scheme, "ssh" | "git+ssh" | "ssh+git") {
        return url.to_string();
    }
    let (authority, path) = match rest.find('/') {
        Some(at) => rest.split_at(at),
        None => (rest, ""),
    };
    match authority.rsplit_once('@') {
        Some((_, host)) => format!("{scheme}://{host}{path}"),
        None => url.to_string(),
    }
}

/// `refs/remotes/origin/main` → `origin/main`.
fn short_ref(name: &str) -> String {
    name.strip_prefix("refs/remotes/")
        .or_else(|| name.strip_prefix("refs/heads/"))
        .unwrap_or(name)
        .to_string()
}

/// A file's patch as it is printed, from its first hunk — the headers
/// repeat the path the row names — and capped; a binary file's is said in
/// a line. A change with no hunk (a mode change) is its header lines.
fn patch_body(text: &str) -> String {
    if text.lines().any(|line| line.starts_with("Binary files ")) {
        return "A binary file: its content differs.".to_string();
    }
    match text.find("\n@@") {
        Some(at) => capped_lines(&text[at + 1..]),
        None => capped_lines(
            &text
                .lines()
                .filter(|line| !line.starts_with("diff --git ") && !line.starts_with("index "))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
    }
}

/// `text` cut to [`LOSS_LINES`] lines, saying how many more there were.
fn capped_lines(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= LOSS_LINES {
        return text.trim_end().to_string();
    }
    format!(
        "{}\n… {} more lines",
        lines[..LOSS_LINES].join("\n"),
        lines.len() - LOSS_LINES
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::fixtures::{repository, FORMATS};

    fn git(dir: &Path) -> Git {
        Git::at(dir).author("Test", "test@example.invalid")
    }

    fn run(dir: &Path, args: &[&str]) -> String {
        git(dir).text(args).unwrap()
    }

    fn head(dir: &Path) -> Oid {
        Oid::parse(&run(dir, &["rev-parse", "HEAD"])).unwrap()
    }

    /// Write `name` and commit it on the checked-out branch, its message
    /// `name`.
    fn commit(dir: &Path, name: &str, content: &str) -> Oid {
        std::fs::write(dir.join(name), content).unwrap();
        run(dir, &["add", name]);
        run(dir, &["commit", "-q", "-m", name]);
        head(dir)
    }

    fn workspace(dir: &Path) -> GitWorkspace {
        GitWorkspace::discover(dir).unwrap()
    }

    /// A repository on `main` with a remote `origin` whose tracking ref
    /// for `main` is at the first commit, as a fetch leaves it, and
    /// `main` set to track it.
    fn with_origin(format: &str) -> tempfile::TempDir {
        let repo = repository(format);
        let dir = repo.path();
        run(
            dir,
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/repo.git",
            ],
        );
        run(dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        run(dir, &["config", "branch.main.remote", "origin"]);
        run(dir, &["config", "branch.main.merge", "refs/heads/main"]);
        repo
    }

    /// Where a branch pushes is read from the repository's own config, as
    /// git reads it, and a URL is told from a named remote.
    #[test]
    fn a_branch_pushes_where_git_would_send_it() {
        for format in FORMATS {
            let repo = with_origin(format);
            let dir = repo.path();
            let ws = workspace(dir);
            let target = ws.push_target("main");
            assert_eq!(target.display(), "origin/main", "{format}");
            assert_eq!(
                target.tracking_ref().as_deref(),
                Some("refs/remotes/origin/main")
            );

            // A fork's setup: the upstream stays `origin/main`, the push
            // goes to the fork, which is then the one with a tracking ref.
            run(
                dir,
                &["config", "remote.fork.url", "https://example.invalid/f.git"],
            );
            run(dir, &["config", "branch.main.pushRemote", "fork"]);
            let target = ws.push_target("main");
            assert_eq!(target.display(), "fork/main", "{format}");
            assert_eq!(
                ws.base_ref_of("main").as_deref(),
                Some("refs/remotes/origin/main"),
                "{format}"
            );

            // `gh pr checkout`'s: a URL where a remote's name goes.
            run(
                dir,
                &[
                    "config",
                    "branch.main.pushRemote",
                    "https://example.invalid/x.git",
                ],
            );
            let target = ws.push_target("main");
            assert!(!target.named);
            assert_eq!(target.display(), "main on https://example.invalid/x.git");
            assert!(ws.is_named_remote("origin"));
            assert!(!ws.is_named_remote("https://example.invalid/x.git"));
            // A key is found however it is cased, as git finds it.
            assert_eq!(
                ws.config_string("branch.main.pushremote").as_deref(),
                Some("https://example.invalid/x.git")
            );
        }
    }

    /// The tracking config a peer is given: remotes' and branches' own
    /// keys, with a token left out of a URL.
    #[test]
    fn tracking_config_is_the_repositorys_own_without_secrets() {
        for format in FORMATS {
            let repo = with_origin(format);
            let dir = repo.path();
            run(
                dir,
                &[
                    "config",
                    "remote.origin.url",
                    "https://user:token@example.invalid/repo.git",
                ],
            );
            run(dir, &["config", "user.name", "Someone"]);
            let config = workspace(dir).tracking_config();
            assert!(
                config.contains(&(
                    "remote.origin.url".to_string(),
                    "https://example.invalid/repo.git".to_string()
                )),
                "{format}: {config:?}"
            );
            assert!(config.contains(&("branch.main.remote".to_string(), "origin".to_string())));
            assert!(config.iter().all(|(key, _)| key != "user.name"));
        }
    }

    /// Ahead and behind against the tracking ref, the commits each count
    /// lists, and the plan a pull would follow.
    #[test]
    fn a_branch_is_counted_against_its_tracking_ref() {
        for format in FORMATS {
            let repo = with_origin(format);
            let dir = repo.path();
            let ws = workspace(dir);
            let first = head(dir);
            commit(dir, "b.txt", "two\n");
            let second = commit(dir, "c.txt", "three\n");

            let sync = ws.sync_status_of("main").unwrap();
            assert_eq!(sync.upstream.as_deref(), Some("origin/main"), "{format}");
            assert_eq!((sync.ahead, sync.behind), (2, 0), "{format}: {sync:?}");
            assert_eq!(sync.own_ahead, 2);
            assert!(!sync.new_branch && sync.canonical.is_none());
            let sent: Vec<&str> = sync
                .sends
                .commits
                .iter()
                .map(|c| c.summary.as_str())
                .collect();
            assert_eq!(sent, ["c.txt", "b.txt"], "newest first");
            assert_eq!(sync.sends.commits[0].author, "Test");
            assert_eq!(sync.sends.commits[0].id, second.to_string());

            // The remote moves on and the branch goes back: behind.
            run(
                dir,
                &["update-ref", "refs/remotes/origin/main", second.as_str()],
            );
            run(dir, &["reset", "-q", "--hard", first.as_str()]);
            let sync = ws.sync_status_of("main").unwrap();
            assert_eq!((sync.ahead, sync.behind), (0, 2), "{format}: {sync:?}");
            assert_eq!(sync.incoming.commits.len(), 2);
            assert_eq!(
                ws.pull_plan_onto("main", "refs/remotes/origin/main", true),
                Some(PullPlan::FastForward { theirs: 2 })
            );
            assert_eq!(
                ws.own_target_of("main").as_deref(),
                Some("refs/remotes/origin/main")
            );

            // A branch the remote has not got is one the push creates, and
            // counts what no remote's refs reach.
            run(dir, &["branch", "topic"]);
            let sync = ws.sync_status_of("topic").unwrap();
            assert!(sync.new_branch, "{format}: {sync:?}");
            assert_eq!(sync.upstream.as_deref(), Some("origin/topic"));
            assert_eq!(sync.ahead, 0);
            // And a branch that is not there has nothing to say.
            assert_eq!(
                ws.sync_status_of("nowhere").unwrap().upstream,
                None,
                "{format}"
            );
        }
    }

    /// A branch rewritten here — reworded, with the same change — is told
    /// from one that someone else added to, by git's own patch id.
    #[test]
    fn a_reworded_branch_is_its_own_rewrite_and_someone_elses_commit_is_not() {
        for format in FORMATS {
            let repo = with_origin(format);
            let dir = repo.path();
            let ws = workspace(dir);
            run(dir, &["checkout", "-q", "-b", "topic"]);
            let one = commit(dir, "t.txt", "one\n");
            run(
                dir,
                &["update-ref", "refs/remotes/origin/topic", one.as_str()],
            );
            run(dir, &["config", "branch.topic.remote", "origin"]);
            run(dir, &["config", "branch.topic.merge", "refs/heads/topic"]);
            run(dir, &["commit", "-q", "--amend", "-m", "reworded"]);

            assert_eq!(
                ws.pull_plan_onto("topic", "refs/remotes/origin/topic", true),
                Some(PullPlan::Rewritten {
                    mine: 1,
                    theirs: 1,
                    whole: true
                }),
                "{format}"
            );
            let sync = ws.sync_status_of("topic").unwrap();
            assert!(
                sync.rewritten.as_ref().is_some_and(Carried::whole),
                "{sync:?}"
            );
            assert_eq!((sync.ahead, sync.behind, sync.own_behind), (1, 0, 0));
            assert_eq!(sync.replaces.as_ref().map(|r| r.1), Some(1));

            // Someone else's commit there instead: for a rebase to take.
            run(dir, &["checkout", "-q", "-b", "theirs", "main"]);
            std::fs::write(dir.join("o.txt"), "other\n").unwrap();
            run(dir, &["add", "o.txt"]);
            Git::at(dir)
                .author("Other", "other@example.invalid")
                .run(&["commit", "-q", "-m", "o.txt"])
                .unwrap();
            let theirs = head(dir);
            run(
                dir,
                &["update-ref", "refs/remotes/origin/topic", theirs.as_str()],
            );
            run(dir, &["checkout", "-q", "topic"]);
            assert_eq!(
                ws.pull_plan_onto("topic", "refs/remotes/origin/topic", true),
                Some(PullPlan::Rebase { mine: 1, theirs: 1 }),
                "{format}"
            );
            let sync = ws.sync_status_of("topic").unwrap();
            assert!(sync.rewritten.is_none());
            assert_eq!(
                sync.others_there,
                [("Other <other@example.invalid>".to_string(), 1)],
                "{format}"
            );
        }
    }

    /// What a push over the remote's commits would lose, by content: the
    /// files it lacks, and the ones it changed differently, each with its
    /// evidence. The branch once held the remote's tip, so they are its
    /// own — read from its reflog.
    #[test]
    fn a_push_over_what_the_branch_once_held_names_what_it_would_lose() {
        for format in FORMATS {
            let repo = with_origin(format);
            let dir = repo.path();
            let ws = workspace(dir);
            run(dir, &["checkout", "-q", "-b", "topic"]);
            commit(dir, "README.md", "remote's\n");
            let there = commit(dir, "c.txt", "two\n");
            run(
                dir,
                &["update-ref", "refs/remotes/origin/topic", there.as_str()],
            );
            run(dir, &["config", "branch.topic.remote", "origin"]);
            run(dir, &["config", "branch.topic.merge", "refs/heads/topic"]);
            // Rewritten from the root: the file the remote changed is
            // changed here differently, and its other file is not here.
            run(dir, &["reset", "-q", "--hard", "main"]);
            commit(dir, "README.md", "mine\n");
            commit(dir, "d.txt", "three\n");

            let sync = ws.sync_status_of("topic").unwrap();
            let carried = sync.rewritten.expect("its own rewrite");
            assert_eq!(carried.missing, ["c.txt"], "{format}: {carried:?}");
            assert_eq!(carried.differing, ["README.md"], "{format}");
            let missing = &carried.details[0];
            assert_eq!(missing.path, "c.txt");
            assert!(missing.detail.contains("+two"), "{}", missing.detail);
            // Who changed it there: this branch's own author.
            assert_eq!(
                missing.changed_by,
                [("c.txt".to_string(), "Test".to_string(), false)],
                "{format}"
            );
            let differing = &carried.details[1];
            assert!(differing.differing);
            assert!(
                differing.detail.contains("<<<<<<< this branch")
                    && differing.detail.contains(">>>>>>> there"),
                "{}",
                differing.detail
            );
        }
    }

    /// A file both sides added is no conflict git can mark: its two
    /// versions are shown against each other.
    #[test]
    fn a_file_made_on_both_sides_shows_its_two_versions() {
        for format in FORMATS {
            let repo = with_origin(format);
            let dir = repo.path();
            let ws = workspace(dir);
            run(dir, &["checkout", "-q", "-b", "topic"]);
            let there = commit(dir, "b.txt", "theirs\n");
            run(
                dir,
                &["update-ref", "refs/remotes/origin/topic", there.as_str()],
            );
            run(dir, &["config", "branch.topic.remote", "origin"]);
            run(dir, &["config", "branch.topic.merge", "refs/heads/topic"]);
            run(dir, &["reset", "-q", "--hard", "main"]);
            commit(dir, "b.txt", "mine\n");

            let carried = ws
                .sync_status_of("topic")
                .unwrap()
                .rewritten
                .expect("its own rewrite");
            assert_eq!(carried.differing, ["b.txt"], "{format}: {carried:?}");
            let detail = &carried.details[0].detail;
            assert!(detail.starts_with("Made on both sides"), "{detail}");
            assert!(
                detail.contains("-mine") && detail.contains("+theirs"),
                "{detail}"
            );
        }
    }

    /// The branch pull requests are rebased onto, counted by change: a
    /// commit the branch has a copy of is not new, whatever its name.
    #[test]
    fn the_canonical_branch_is_counted_by_change_not_by_commit() {
        for format in FORMATS {
            let repo = with_origin(format);
            let dir = repo.path();
            let ws = workspace(dir);
            run(
                dir,
                &[
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/main",
                ],
            );
            assert!(ws.pushes_to_canonical("main"), "{format}");
            assert_eq!(ws.canonical_ref_of("main"), None);

            run(dir, &["checkout", "-q", "-b", "topic"]);
            commit(dir, "own.txt", "mine\n");
            run(dir, &["checkout", "-q", "-b", "scratch", "main"]);
            let moved = commit(dir, "up.txt", "theirs\n");
            run(
                dir,
                &["update-ref", "refs/remotes/origin/main", moved.as_str()],
            );
            run(dir, &["checkout", "-q", "topic"]);

            assert_eq!(
                ws.canonical_ref_of("topic").as_deref(),
                Some("refs/remotes/origin/main"),
                "{format}"
            );
            let canonical = ws.canonical_of("topic").unwrap();
            assert_eq!((canonical.new, canonical.own), (1, 1), "{format}");
            assert_eq!(canonical.name, "origin/main");
            assert_eq!(canonical.incoming.commits[0].summary, "up.txt");

            // The branch takes a copy of that commit: no longer new.
            run(dir, &["cherry-pick", moved.as_str()]);
            let canonical = ws.canonical_of("topic").unwrap();
            assert_eq!((canonical.new, canonical.own), (0, 1), "{format}");
            // What a pull request shows is the change, not the commit: the
            // copy is not the branch's own, though no ref has it yet.
            let sync = ws.sync_status_of("topic").unwrap();
            assert_eq!(sync.canonical.map(|c| c.own), Some(1), "{format}");
        }
    }

    /// A URL push target's tip is what was asked of it, counted once the
    /// commit is here, and fetched for when it is not.
    #[test]
    fn a_url_push_target_is_counted_from_what_it_said() {
        for format in FORMATS {
            let repo = repository(format);
            let dir = repo.path();
            let ws = workspace(dir);
            let url = format!("https://example.invalid/{format}/fork.git");
            run(dir, &["config", "branch.main.remote", &url]);
            run(dir, &["config", "branch.main.merge", "refs/heads/main"]);

            let target = ws.push_target("main");
            assert!(!target.named, "{format}");
            assert_eq!(ws.base_ref_of("main"), None);
            let (_, _, asked) = ws.ask_push_tip_command("main").unwrap();
            assert_eq!(asked, target);
            // Not asked yet: unknown, and a ceiling.
            let sync = ws.sync_status_of("main").unwrap();
            assert!(sync.push_by_url && sync.push_unknown, "{sync:?}");

            // It has the branch, and the commit is here.
            let tip = head(dir);
            record_remote_tip(&url, "main", &format!("{tip}\trefs/heads/main\n"));
            let sync = ws.sync_status_of("main").unwrap();
            assert_eq!((sync.ahead, sync.behind), (0, 0), "{format}: {sync:?}");
            assert!(ws.fetch_push_tip_command(&target).is_none());

            // It has one the repository does not: fetched for, uncounted.
            let unseen = Oid::parse(&"b".repeat(tip.as_str().len())).unwrap();
            record_remote_tip(&url, "main", &format!("{unseen}\trefs/heads/main\n"));
            let (_, args) = ws.fetch_push_tip_command(&target).unwrap();
            assert!(args.contains(&"--no-write-fetch-head".to_string()));
            assert!(ws.sync_status_of("main").unwrap().push_unknown);

            // It has no such branch: the push creates it.
            record_remote_tip(&url, "main", "");
            assert!(ws.sync_status_of("main").unwrap().new_branch, "{format}");
        }
    }

    /// The submodules a pull moves are the gitlinks the new commits change.
    #[test]
    fn the_submodules_a_pull_moves_are_the_gitlinks_it_changes() {
        for format in FORMATS {
            let repo = with_origin(format);
            let dir = repo.path();
            let ws = workspace(dir);
            let first = head(dir);
            let gitlink = |oid: Oid| {
                run(
                    dir,
                    &[
                        "update-index",
                        "--add",
                        "--cacheinfo",
                        &format!("160000,{oid},ext"),
                    ],
                );
                run(dir, &["commit", "-q", "-m", "ext"]);
                head(dir)
            };
            let base = gitlink(first);
            run(
                dir,
                &["update-ref", "refs/remotes/origin/main", base.as_str()],
            );
            let other = commit(dir, "x.txt", "x\n");
            run(dir, &["reset", "-q", "--hard", base.as_str()]);
            run(dir, &["checkout", "-q", "-b", "scratch"]);
            let moved = gitlink(other);
            run(
                dir,
                &["update-ref", "refs/remotes/origin/main", moved.as_str()],
            );
            run(dir, &["checkout", "-q", "main"]);
            commit(dir, "own.txt", "own\n");

            assert_eq!(
                ws.submodule_moves("refs/heads/main", "refs/remotes/origin/main"),
                [PathBuf::from("ext")],
                "{format}"
            );
            // Nothing new there, nothing moved.
            assert!(ws
                .submodule_moves("refs/heads/main", "refs/heads/main")
                .is_empty());
        }
    }

    /// A submodule's recorded commit is pushed first, on the branch that
    /// holds it; one a remote already has is not, and one no branch holds
    /// is refused in words.
    #[test]
    fn a_submodule_commit_is_pushed_on_the_branch_that_holds_it() {
        for format in FORMATS {
            let repo = repository(format);
            let dir = repo.path();
            let ws = workspace(dir);
            let sub = dir.join("ext");
            std::fs::create_dir(&sub).unwrap();
            git(&sub)
                .run(&["init", "-q", &format!("--object-format={format}")])
                .unwrap();
            commit(&sub, "lib.txt", "lib\n");
            std::fs::write(
                dir.join(".gitmodules"),
                "[submodule \"ext\"]\n\tpath = ext\n\turl = https://example.invalid/ext.git\n",
            )
            .unwrap();
            run(dir, &["add", ".gitmodules", "ext"]);
            run(dir, &["commit", "-q", "-m", "ext"]);

            let pushes = ws.submodule_pushes("main").unwrap();
            assert_eq!(pushes.len(), 1, "{format}");
            assert_eq!(pushes[0].path, PathBuf::from("ext"));
            assert_eq!(pushes[0].branch, "main");
            assert_eq!(pushes[0].commits, 1);
            assert!(pushes[0].args.contains(&"push".to_string()));
            assert_eq!(ws.submodule_pushes("nowhere").unwrap(), []);

            // A remote has it already.
            run(&sub, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
            assert_eq!(ws.submodule_pushes("main").unwrap(), [], "{format}");
            run(&sub, &["update-ref", "-d", "refs/remotes/origin/main"]);

            // Recorded at a commit no branch holds.
            run(&sub, &["checkout", "-q", "--detach"]);
            commit(&sub, "lib.txt", "detached\n");
            run(dir, &["add", "ext"]);
            run(dir, &["commit", "-q", "-m", "ext again"]);
            run(&sub, &["checkout", "-q", "main"]);
            let refused = ws.submodule_pushes("main").unwrap_err();
            assert!(
                refused.contains("ext") && refused.contains("none of its branches"),
                "{refused}"
            );
        }
    }

    /// An environment's peer pulls from Personal: the branch's upstream
    /// becomes `personal/<branch>`, its push remote stays where it was.
    #[test]
    fn a_peer_branch_pulls_from_personal_and_pushes_where_it_did() {
        for format in FORMATS {
            let folder = repository(format);
            let main = "main";
            run(folder.path(), &["update-ref", "refs/taste/vm/main", "HEAD"]);
            let peer_parent = tempfile::tempdir().unwrap();
            let peer = peer_parent.path().join("peer");
            git(peer_parent.path())
                .run(&[
                    "clone",
                    "-q",
                    &folder.path().to_string_lossy(),
                    &peer.to_string_lossy(),
                ])
                .unwrap();
            let ws = workspace(&peer);
            assert!(ws.track_personal(folder.path(), main).unwrap(), "{format}");
            let sync = ws.sync_status_of(main).unwrap();
            assert_eq!(sync.base.as_deref(), Some("personal/main"), "{format}");
            assert_eq!(ws.push_target(main).remote, "origin");
            // Again: nothing changes, and a branch Personal lacks is left be.
            assert!(ws.track_personal(folder.path(), main).unwrap());
            assert!(!ws.track_personal(folder.path(), "elsewhere").unwrap());
        }
    }
}

#[cfg(test)]
mod scratch_tests {
    use crate::cli::fixtures::{diverged, object_count, FORMATS};
    use crate::{GitWorkspace, Oid};

    /// What a push would lose is worked out by a merge whose objects never
    /// reach the repository: its count is what it was, on both formats.
    #[test]
    fn asking_what_a_push_loses_writes_no_object() {
        for format in FORMATS {
            let (repo, main, other) = diverged(format);
            let ws = GitWorkspace::discover(repo.path()).unwrap();
            let before = object_count(repo.path());
            let carried = ws.carried_now(Oid::parse(&main).unwrap(), Oid::parse(&other).unwrap());
            assert_eq!(carried.missing, ["theirs.txt"], "{format}");
            assert_eq!(carried.differing, ["both.txt"], "{format}");
            assert!(
                carried.details.iter().all(|loss| !loss.detail.is_empty()),
                "{:?}",
                carried.details
            );
            assert_eq!(object_count(repo.path()), before, "{format}");
        }
    }
}
