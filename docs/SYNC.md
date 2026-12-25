# The folder and Personal: what the sync must do

The primary environment's checkout lives in a VM, and the folder the user
opened is its peer: each mirrors the other's working copy, both ways
(ENVIRONMENTS → "The topology", `taste_git::mirror`,
`taste_devcontainer::peer`). This document is the sync's specification: the
model it works in, the properties it must hold under every interleaving of
edits on both sides, and the design measured against them. A change to the
sync is checked against it, and a test of the sync tests one of its
properties by name.

It follows the formal specification of Unison (Balasubramaniam and Pierce,
*What is a File Synchronizer?*, 1998; Pierce and Vouillon, *What's in
Unison?*, 2004), whose state-based design — two replicas and an archive of
what they last agreed on — is the one this sync already had, and which says
precisely what "never loses work" means for it. Written 2026-10-12, after a
day of sync bugs that were each a property below being broken in a way
nobody had written down (David: "Is there any comprehensive/rigorous test
suite or set of theoretical models we could consider to make sync truly
robust for all scenarios?").

## The model

**Two replicas.** F is the folder on this host; C is the checkout in the VM.
Each replica's *working copy* is a map from paths to entries, where an entry
is a file (its bytes and its executable bit) or a symbolic link (its
target). A path absent from the map is absent. Directories are not entries:
a directory exists because something is beneath it, as git has it.

**Scope.** A path is *in scope* on a side unless that side's rules ignore it
and do not sync it (`.gitignore`, and the `taste-sync` attribute that brings
an ignored path back, `taste_git::sync_ignored`). Out of scope is out of the
sync entirely: never read as a change, never written, never removed.

**The archive.** A records, per path, the entry both sides last agreed on
(absent included), and the position — branch and commit — they last agreed
on. It is the base each side's changes are measured from, and the only
memory the sync has.

**Observation.** A pass *observes* both replicas: it reads each one's
working copy as it stands. F is read directly. C is read in the VM, as a
snapshot (`taste_git::snapshot`), which is C at the instant it was taken.

**Changes.** For a path p, a side X has *changed* p when X(p) ≠ A(p).

**The decision.** For each path in scope:

| F changed | C changed | F(p) = C(p) | The pass                                     |
|-----------|-----------|-------------|----------------------------------------------|
| no        | no        | —           | nothing                                      |
| yes       | no        | —           | C takes F(p)                                 |
| no        | yes       | —           | F takes C(p)                                 |
| yes       | yes       | yes         | nothing written; A takes the agreed entry    |
| yes       | yes       | no          | **conflict**: nothing written; the user asked |

"Takes" covers removal: a side that deleted p, against an unchanged other
side, deletes it there. The answer to a conflict is a side, and once
answered the path is decided as if only that side had changed it.

**The position.** Branch and HEAD follow the same table, with the position
as the one value compared: the side that moved since A is followed by the
other, and both having moved, differently, is a conflict, said rather than
settled (`peer::sync_primary_peer_with`). Working copies are synced only in
a pass that finds the positions agreeing.

**A pass** observes, decides every path, applies the decisions, and records
in A what each side now agrees on. Passes run when either side changes, and
again after a pass that wrote, until one writes nothing.

**Concurrency.** Either side may change at any moment — the user saving,
the agent editing, a program writing — including in the middle of a pass.
The sync is correct only if every property below holds for every
interleaving of those changes with every step of every pass.

## The properties

**P1 — Safety: the sync destroys no version that exists nowhere else.** It
writes or removes p on a side only while that side holds A(p) there, and it
checks that at the moment of the write, not at the moment of the decision. A
side that changed p after the pass observed it keeps its change, which the
next pass finds. This is the property every other one serves; Unison calls
it "never overwrites a change". "Nowhere else" counts the two working
copies, every commit either repository holds, and one more place: when a
commit reaches the checkout over uncommitted work that does not apply on
top of it, that work is kept in the checkout's `taste-ide-sync` stash, said
in the sync's note and offered by the file tree's Unstash
(`peer::push_ahead_into_checkout`). A commit made over a pending conflict
is the committer's choice, as git has it: they committed their working
copy over what HEAD held there, and what HEAD held is in history.

**P2 — Conflicts are asked, never guessed.** A path both sides changed,
differently, is written on neither side until the user answers, and the
answer writes only the paths it was about. An answer decides its paths
whichever side changed them — a file one side made where the other holds a
directory is a conflict of kinds, and answered as surely — with one
exception: an answer whose write would meet a file the folder ignores is
held, since the sync never removes an ignored file (P7), and the user moves
it.

**P3 — Propagation.** A path changed on exactly one side reaches the other
within a bounded number of passes once both sides are quiet, unless a
conflict over that path is pending. Unison calls it maximality: everything
that can propagate does.

**P4 — Convergence and quiescence.** With both sides quiet and no conflict
pending, passes reach a fixed point: F and C agree on every path in scope,
A records that, and a further pass writes nothing and starts no other. The
sync's own writes never start an endless round of passes.

**P5 — No resurrection.** A path one side removed, which the other side has
not changed since A, never comes back on either side. (P1 and P3 imply it;
it is named because it is the failure a person sees, and because one
happened: a file renamed in the folder while it was on its way to the
checkout came back under its old name, f0ae3a2.)

**P6 — No echo.** A side's copy of what the sync itself wrote there is never
taken for that side's change. What the folder sent the checkout, observed
in the checkout, is agreement.

**P7 — Scope.** Nothing out of scope on a side is read as a change, written,
or removed there. Each side's scope is its own rules — what it ignores, and
what syncs anyway — and a path is synced only where both sides have it in
scope; while their rules disagree, a path one side leaves out is left as it
is on both. A path entering scope — an ignore rule removed, sync set on an
ignored path, on both sides — is decided by the table with A(p) absent: the
same content on both sides is agreement, different content a conflict, one
side only propagated. A rule's change reaches its paths a pass after the
rule itself has reached the other side.

**P8 — Containment.** Every write lands beneath its working tree: never
through a link, never into `.git`, never at a path that escapes the root
(`taste_git::beneath`).

**P9 — Whole files.** A file is replaced whole — written beside itself and
renamed into place — so no reader sees part of one, and an interrupted
write leaves the old file or the new one.

**P10 — Crash tolerance.** A pass stopped at any step — the process killed,
the VM gone, a write failing — leaves a state from which later passes hold
P1 through P9. A records an agreement only for a path whose write
completed.

**P11 — Directories.** A directory the sync emptied, on either side, is
removed, up to the working tree's root; a directory holding anything, in or
out of scope, is never removed.

**P12 — Types.** A path changing kind — file, link, directory of files —
is an ordinary change, and a file and a directory never meet at one path
during a write.

**P13 — Nothing apart unsaid.** Once both sides are quiet, a pass ends with
the two in step, or with the one reason they are not, in words that say what
settles it. A state the sync can neither settle nor explain is a bug,
whichever side made it ("The states two repositories can be in", below).

## The design as built, against the model

**Where it fell short (2026-10-12, before the planner).** The archive was
two refs — `refs/taste/mirror/primary`, recorded whole when a pass wrote
the folder, and `refs/taste/mirror/sent`, what the folder had sent since —
and the rename resurrection (P5) was the gap between them. A pass planned
against the checkout's newest snapshot, taken by whatever last asked —
the VM's watcher two seconds after a change, a chat turn's end, a commit
— so an agent's edit since was not in the decision, and the folder's
change to the same path was sent over it (P1). Neither side's writes were
checked at the write: `write_tree_over` wrote the checkout's tree over the
folder as the pass had read it, and `send_change` wrote the folder's entry
over whatever the checkout held by then (P1). Directories the folder's
removals emptied stayed in the checkout until 096b680 (P11).

**How it is now.**

- **One archive, per path.** `refs/taste/mirror/primary` is A: its tree is
  the agreed working copy, its message the agreed position. A pass records
  it per path — each write that landed, each agreement, each path let go
  out of scope — and nothing for a write that did not land (P10). The
  second ref is retired, and deleted where found.
- **The pass observes the checkout itself.** Every pass begins by
  snapshotting the checkout, so it decides on C as it stands, not as it
  stood when something last asked (`peer::sync_primary_peer_with`). This is
  a safety requirement, not a convenience: a snapshot from before a pass's
  own writes reads them as the checkout changing the paths back, and the
  write carrying that "change" into the folder passes its check, since the
  folder holds exactly what the pass expected — so the folder's edit is
  gone from both sides a pass later. The check at the write guards the
  side written; only a fresh look guards the side read from. The archive
  records the snapshot each pass decided on and whether it wrote into the
  checkout, and a pass offered that same snapshot again is `Stale`.
  (The model checker found this; see below.) The next snapshot is told
  that one and is never it (`snapshot::script_avoiding`): an unchanged
  working copy otherwise keeps its old snapshot commit, and a checkout put
  back exactly as it was before the pass wrote — the file sent there moved
  away again — was that commit, refused on every pass after.
- **Every write is a compare-and-swap.** Each carries the entry its side
  held when the pass observed it, and lands only if that is still there —
  checked once before anything is done and again after the new content is
  staged beside its place, just before the rename. In the folder,
  `beneath::write_file_if` and `write_link_if`; in the checkout,
  `peer::APPLY_SCRIPT`, which also refuses a path a link on the way would
  carry out of the checkout. A write that does not land is counted
  (`Pass::missed`) and another pass runs at once to decide it again.
- **The decision is `taste_git::plan`**, a pure function over A, F, and C,
  with the table above, the user's answer to a conflict limited to the
  paths they were asked about, and a write that would leave a file and a
  directory at one path made a conflict instead (P12).
- **Both directions in one pass.** The folder's changes no longer go out
  first in a pass of their own, with the checkout's waiting for the next.
- **A pass reads what changed.** "Decides every path" is what a pass
  computes, not what it has to read: a path the archive, the folder, and
  the checkout hold alike, in scope by the rules it was recorded under, is
  "nothing" in the table and nothing to let go of, and no write can meet it
  as file against directory, since neither side's tree holds both. So while
  the rules hold — no `.gitignore` or `.gitattributes` changed in either
  tree since the last pass in this process, the folder's `info/exclude` and
  `info/attributes` as they were, and the archive the one that pass
  recorded — the planner is given only the paths git's tree diff finds
  changed against the archive, and the archive is updated at those paths
  in place (`mirror::RulesSeen`). Anything else decides every path, as
  before. The checkout's snapshot keeps its index between runs for the
  same reason (`snapshot::script`): what a pass reads on php-src's 28,601
  files went from every one of them, several times over, to the ones that
  changed (2026-10-26). The one input not watched is the user's global
  excludes file: a path it newly ignores that both sides hold unchanged
  stays in the archive until either side changes it. The writes come out
  the same but in one case: a side that edits such a path in the very pass
  it comes back into scope has its edit propagated, where P7's "decided
  with A(p) absent" would ask about it as a conflict.
- **After a clean close, the folder wins.** A VM brought back into use
  still recorded as synced at IDE exit — its window's close found nothing on it this
  machine lacked (`disposable`) — is taken as unchanged since the two last
  agreed, so whatever differs was done on the folder's side: a
  history rewritten, a fresh clone, a branch switched, files edited. Before
  the first pass, Personal takes the folder whole — its branches (the
  IDE's `agents/*` aside, and a branch the folder lacks deleted), HEAD and
  its commit, and the working copy less what is ignored — with its old tip
  kept at `refs/taste/kept/before-folder-*`
  (`peer::give_checkout_the_folder`). The first pass then finds the two in
  step. Without it, a folder cloned afresh had no archive to measure from,
  and its rewritten history stood as a divergence for the person to settle
  (David, 2026-10-22: "any changes since the VM's clean shutdown should
  clearly win"). Why it wins is what the record is: a synchronization
  point. The close that writes it has found Personal holding nothing the
  folder lacks, and from then until the IDE is back, the folder is the
  only side anyone works on. That is true from the moment the IDE closes,
  not from when the VM powers off, so the VM's state on return does not
  enter into it: one shut down and one met still running (the common
  relaunch) are the same case. Since
  2026-12-02 a VM runs on after its close while anything in it works,
  so "nobody works on Personal" holds only until something the close left
  running could have written there: a VM comes back clean when its
  re-check confirmed the record as it went down, with its containers
  stopped, or, met still running, when the close's look taken again on
  its return reports the same, byte for byte (`disposable::note_return`),
  and otherwise keeps the ordinary rules, where nothing is overwritten
  unasked. And the win itself is made only over Personal as the close
  saw it: the record keeps Personal's HEAD and its working tree's tree,
  and the script that makes the win checks both first, as it runs
  (`peer::give_checkout_the_folder`, `disposable::WORKTREE_TREE_FN`),
  since a look at the bring-up is seconds before the win. A clock decided
  this until 2026-12-20, when a relaunch 43 seconds after a close, inside
  its two minutes of grace, made Personal the folder's over a commit an
  agent made at 16:52:15 — after the new window's bring-up, three seconds
  before the win. Keyed
  to the power-off, the rule once skipped that relaunch, and a re-cloned
  folder stood as a divergence, with a commit made in Personal on the old
  history and uncounted by ↑ (2026-10-27; David: "The local copy is
  supposed to win when the VM diverges (including no shared history) and
  the VM was already marked as safe to delete"). A VM whose record was
  taken back (the re-check before the shutdown found something moved)
  keeps the rules above.
  Personal's old state is all kept, under
  `refs/taste/kept/before-folder-<time>/` in its repository: `HEAD`, its
  working copy (`files`), each branch that moved or went (`heads/*`), the
  ignored files the folder's went over (`ignored`), and those only its own
  rules had ignored (`untracked`). The folder's rules decide what goes, the
  uncommitted ones among them, and Personal's own rules files go first, so
  none hides what it covered.
- **A win is owed until it is made.** One that failed once — a lock, a VM
  out of reach — was not tried again, and the pass that followed brought
  Personal's old state back into the folder. It is owed now until it lands,
  and every pass asks for it before anything else. The script marks what it
  is about to do (`taste-folder-wins`) and takes the mark away last: a pass
  that finds one reads nothing off Personal, and makes the win again. A tree
  the win had checked out, and not yet put the folder's uncommitted work
  over, said the agent had undone that work.
- **The archive is of one Personal.** A VM cleared for room comes back with
  a checkout placed anew from the folder, and what the last Personal had
  agreed to says nothing of the new one. Kept, everything it named that the
  new one was not given read as deleted there, and the first pass deleted it
  from the user's folder: a submodule's uncommitted files, and ignored files
  that sync anyway (the simulation, 2026-12-24). A placement begins the
  archive again (`mirror::record_placed`), a submodule given anew begins its
  own, and what only the last Personal had — commits the folder never took,
  its last snapshot — is kept in the folder's repository under
  `refs/taste/kept/placed-<time>/` and `refs/taste/kept/snapshot/`.
- **What is kept with a cleared VM, and what goes.** A VM is recorded as
  synced only where this machine has every commit, stash, and working copy
  on it, a submodule's among them, and those in the repository git keeps of
  one taken out. Has it means a ref here reaches it: an object git happens
  to hold and nothing names is one its cleanup deletes, so it is given a ref
  (`refs/taste/kept/held/`) before it counts (`disposable::Holdings`). What
  Personal's own rules ignore is derived, and goes.
- **What the VM's scripts may assume.** The sync's scripts run in the files
  service's container, whose label refuses it any write in `/tmp`. A bare
  `mktemp` there fails, and `mktemp -d` makes a directory nothing can be
  written in. So a scratch file goes in the git directory, or beside it.
  Two scripts did otherwise. The folder's win asks for Personal's tree
  (`disposable::WORKTREE_TREE_FN`), got nothing, and read that as "Personal
  changed", so from 2026-12-20 the win never landed; the exchange below
  failed at its first step (2026-12-24). The keeper the tests start is held
  to the same, so such a script fails in an ordinary `cargo test` (below,
  "Tested where it runs").
- **Set aside, and put back.** Personal's uncommitted changes go into a
  stash while the folder's commits move its branch, and come back out. A
  script stopped between the two left them there, the files reverted, and
  the next pass read that as Personal reverting them and reverted the
  folder's to match. So the script says what it is about to do first
  (`taste-set-aside` in the git directory), and the next look at Personal
  puts them back before it takes anything for how Personal stands. Only a
  stash the script made is put back: git makes none, and exits 0, where the
  only change is inside a submodule, and the pop then took out whatever
  stash the agent had last made (2026-12-24).
- **Nothing is made in a repository that has gone.** An agent takes a
  submodule out in the middle of a pass. What the pass writes in its git
  directory is written from within that directory, never by a path that
  would make it again: a `.git` holding an excludes file and nothing else
  is a broken repository to git, and every snapshot of Personal failed on
  it from then on (seed 1287, and the open note of 2026-12-11).
- **A repository replaced.** The folder's `.git` made again in git's other
  object format — a history started over with `git init
  --object-format=sha256` — can push nothing into Personal's checkout, nor
  fetch from it, so neither the folder's win nor any pass could ever land
  (2026-12-24: every pass on hetchy failed, the title bar naming a path in
  the VM). The folder wins here too, after a clean close or not: Personal's
  repository is exchanged for the folder's, and its files made the
  folder's, less what is ignored (`taste_devcontainer::replaced`). For P1,
  Personal's old repository is first copied to this machine
  (`replaced/<checkout>-<time>.git` in the environment's state), its
  uncommitted work, stashes, and any ignored file about to be written over
  pinned in it as refs; the exchange checks that Personal is still what was
  copied, and copies it again when it is not. The question is asked only of
  a pass that failed, so one that works pays nothing. Which side was
  replaced is read from the archive: a folder that has it is the one the
  two agreed on, so it was Personal's repository an agent made again, and
  that is said, with both left as they are. The copy is looked at before
  the original goes: every ref Personal has must be in it, since a fetch
  from a shallow repository leaves branches out with a warning and an exit
  of 0. A history made again in the *same* format is this case too, where
  the two share no commit (`replaced::made_again`): git refuses to merge
  them, so as a divergence it stood for good. A folder cloned again shares
  its history, a shallow one what it has of it, and takes the ordinary pass.
- **Before the first commit, too.** A branch with no commit on either
  side — a folder fresh from `git init`, placed in the VM as "a fresh
  repository on main" — has no tip for a pass to stand on, and the sync
  used to return there without a pass or a word: a file dropped into the
  folder never reached Personal, and the agent's `.devcontainer/` never
  reached the folder (David, 2026-11-10). Now the two working copies are
  mirrored as any are, the archive empty the first time, with HEAD left
  on the branch and the snapshot required to say it was taken against an
  unborn branch, since one that names a commit is of a later state
  (`mirror::mirror_unborn_within`). The first commit then crosses whole,
  whichever side makes it: the checkout's into the folder by
  `adopt_first_commit`, and the folder's into the checkout by
  `peer::SYNC_SCRIPT`, which sets the index to it and writes each of its
  files the checkout lacks, overwriting none. Moving only the branch
  would read every file the commit has and the other side lacks as
  deleted. Both sides on no commit but on different branches is said in
  the note, not settled.
- **Never partway through an operation.** A pass stands down while
  either side is in the middle of a rebase, a merge, a cherry-pick, a
  revert, or a bisect, as git's own files in the git directory say
  (`peer::operation_in_progress`): each moves HEAD through states it does
  not end on. A pass that followed an agent's rebase halfway took
  Personal's detached HEAD at the rebase's base and recorded the two as
  agreeing there; when the rebase finished, the folder stayed detached,
  its branch at the pre-rebase commit and the rebased files over it as
  uncommitted work, since the rule that follows a rewrite asks for
  agreement on the branch (2026-10-27). The next pass, once the operation
  is over, sees only where it ended.

**What remains.** Between the second check and the rename is a window of
a system call or two; a write landing in it is lost. Unison has the same
window, and closing it needs a filesystem that can rename only if a file
is unchanged, which neither side has. The checkout's side hashes each path
it writes with `git hash-object`, twice, which is a process per write: fine
for what people and agents change by hand, slow for a pass that writes
thousands of files at once (a first sync of a large synced directory).

## Making it hold: four layers

In order, each building on the one before.

1. **This specification.**
2. **A planner that is a pure function, tested exhaustively.** The decision
   moves out of `GitWorkspace::mirror_at` into a function of three maps —
   A, F, and C — returning per-path actions, with no I/O. Over a small
   universe — a few paths, each absent, a file of one of two contents, or a
   directory, in each of A, F, and C — every combination is enumerated and
   the plan checked against P1 to P7, P11, and P12. Most synchronizer bugs
   need only two or three paths to show, which is what makes a small
   universe enough (the small-scope hypothesis Alloy is built on). Around
   it, the design changes the gaps above call for: one archive, updated per
   path as each write lands; C observed by the pass itself, at its start;
   and every write a compare-and-swap against what the pass observed, on
   both sides.
3. **Seeded simulation of whole passes.** (Built: `taste_devcontainer`'s
   `sync_sim`, described below.) The real sync, both ways, over
   local repositories with a stand-in for the VM, driven by a random
   schedule of edits on both sides — writes, removals, renames of files and
   directories, kind changes, rule changes — interleaved at every step of a
   pass, with faults injected: a write failing, a file changing while it is
   read, a pass stopped between steps. After every step P1 is checked
   against a ledger of every version each side has held, and after the
   schedule ends the sides are left quiet and P4 is checked. A failure
   prints its seed, and the seed replays it. This is Dropbox's practice for
   its sync engine (*Testing sync at Dropbox*, 2020: CanopyCheck for the
   planner, Trinity for the whole engine).
4. **A model of the protocol, model-checked.** (Built: `docs/models`,
   described below.) A TLA+ specification of the
   pass — observations, decisions, writes, archive updates — with
   concurrent edits on both sides at every step, checked with TLC for every
   interleaving over a small universe rather than a sample of them. It
   proves the design rather than the code; the simulation ties the code to
   it.

## The states two repositories can be in

Each has one outcome (P13). Where it is said, the title bar's sync says it,
and the simulation's user does what it says and must end in step. "Waits"
is a pass that writes nothing on either side.

| The state | The outcome |
|---|---|
| **History** | |
| one side ahead | the other follows; Personal's uncommitted work goes along, or, where it does not apply, is kept in its `taste-ide-sync` stash, and said |
| one side rewrote its branch, the other unmoved since they agreed | the other follows the rewrite |
| both moved | said, and waits for a merge on either side |
| the same, on a VM that came back clean | the folder wins |
| nothing in common: the folder's `.git` made again, in either format | the folder wins; Personal's repository is copied to this machine first, and said |
| nothing in common: Personal's made again in the same format, the folder unmoved since they agreed | the folder follows, as any rewrite there |
| Personal's made again in the other format | said, and waits; git carries nothing between them |
| the folder is a shallow clone | synced as any; the commits it begins at go first, one push each |
| Personal's history is shallow, the folder's is not | said, naming `git fetch --unshallow` |
| **Where HEAD is** | |
| one side switched branch, or detached | the other follows; its uncommitted work goes along, or, where it does not apply, is kept in its stash, and said. Not over commits that would lose; that is said, and waits |
| Personal detached at a commit the folder's HEAD has | behind it, and follows |
| the folder detached at a commit of its own that no branch, tag, or remote has, and it is to move | said, naming `git switch -c`, and waits: moving would leave the commit to git's cleanup |
| both switched, differently | said, and waits |
| no commit on either side, one branch | the working copies are synced |
| no commit on either side, two branches | Personal takes the folder's branch, or it is said |
| no commit on one side | the first commit arrives whole, around any file already there |
| Personal never at a commit, on another branch than the folder's | put on the folder's, whether or not it was given a copy of that branch already |
| Personal on a branch begun with no history on purpose (`git switch --orphan`) | said, and waits |
| **Partway** | |
| a merge, rebase, pick, revert, or bisect under way on either side | said, and waits for it to end |
| the folder's win stopped partway | made again before anything is read |
| Personal's changes set aside by a sync that was stopped | put back before anything is read |
| a lock in Personal older than its last start | removed: no git holds it |
| a newer lock | git's own message, and tried again |
| the VM placed anew | the folder's archive begins again |
| **Submodules** | |
| taken out on one side, unchanged on the other | taken out there too; its history stays where git keeps it. With no record yet of what the two agreed on, the folder's commit is it |
| taken out on one side, changed on the other | said, and waits for it to be taken out or put back |
| in the folder's index or commit, not in Personal | given to Personal, its commits with it |
| made plain files of the project in Personal, and committed | plain files in the folder too |
| the same in the folder | Personal's clone is in the way of them: said, naming the files |
| staged in Personal, in no commit | Personal's, until one is made; a commit arriving from the folder leaves it staged |
| in a commit, not cloned in the folder | an empty directory, as git leaves one, and the file tree's offer to clone it |
| named in `.gitmodules`, in no index | said, naming the `git add` |
| given to Personal anew | an archive of its own, begun again |
| **Files** | |
| ignored on either side | that side's own, never read, written, or removed |
| ignored in Personal alone, as the folder wins | kept under `refs/taste/kept`, and gone from the files |
| in the way of a commit that is arriving, and git does not track it | said, naming the file |
| a clone git cannot take for a submodule: no commit yet, or the other format | its own, and not synced; the rest is |

## A question that fails is not an answer

Most of what the sync does it decides by asking: is there a commit, is the
tree clean, does the other side have this file. A question has three
outcomes — yes, no, and could not tell — and shell and Rust alike make it
easy to write only two. `[ -z "$(git status --porcelain)" ]` is true when
git fails. So is every loop over the output of a git that printed nothing,
and `.unwrap_or_default()` on a read. Each of these was in the sync until
2026-12-24, and what the third outcome was read as:

| The question | Failing, it was read as | And so |
|---|---|---|
| Personal's tree, at the folder's win | "Personal changed" | the win never landed |
| the pointers the folder's commit records | none | a submodule could be taken out of Personal |
| the files a stash holds | none | the stash, "in history already", was dropped |
| whether HEAD has a path | no | the file was removed |
| a submodule's uncommitted changes | none | its directory was removed |
| the ignored files that sync | none | each was one that side had deleted |
| the objects a tidy keeps | those read so far | the packs of the rest were deleted |
| the submodules on a VM being closed | none | the VM was called synced, and disposable |

The rule: **could not tell is an error.** It ends the pass, or the part of
it that asked, and says why; the next pass asks again. In practice:

- git's "no" is exit 1, and nothing else is. `cli::Git::ask` gives it as
  `None` and any other failure as an error; the scripts' `named` prints
  `none` for it, and `x=$(git …) || [ "$?" = 1 ]` does the same where the
  answer is empty.
- A script never puts git in a pipe or inside a test. The answer goes in a
  variable or a file, on a line of its own, where a failure ends the script.
- A file that is not there is `NotFound`, and any other failure to read one
  is not (`Files::there`, `peer::read_or_absent`).
- A list that would be cut short is refused, never shortened.

Three tests hold it. `the_sync_script_stopped_at_any_of_its_gits_loses_nothing`
runs the script that moves Personal's branch once for each git it makes,
in nine situations, with that git failing and again with the script killed
there: nothing Personal held may be lost, and the next look and pass must
end where an undisturbed one does. Killed a third time, the agent edits
files before anything looks, and those edits are held to the same.
`the_folders_win_stopped_at_any_of_its_gits_is_finished_later` does the same
to the folder's win. And the simulation makes 40% of its
disturbed passes meet one fault (below).

## A submodule's presence

The mirror carries files, and a submodule is no file: its pointer is an
index entry, and its contents a pair of their own, pushed across and
placed by `peer::share_submodules`. Neither said whether a submodule
should be there at all, so a removal never crossed. One taken out with
`git rm` in the folder stayed in Personal, its pointer in the index and
its clone on disk; one the agent took out stayed in the folder; and a
commit that took one out reached the other side with the clone left
behind as a stray repository (David, 2026-12-07: "How do we handle
removal better?").

So presence is decided as a file is, with an archive of its own:
`refs/taste/mirror/submodules`, every submodule both sides last agreed on,
by path, with the commit its pointer named and its name in `.gitmodules`
(`taste_git::submodule_presence`). Like the mirror's archive it is a
commit, on the empty tree, its record in the message, and it is never
sent to the checkout.

- **What a side holds** is git's own reading: a repository standing at the
  path, or a directory standing where the side's commit records a pointer
  (one not cloned, which git leaves as an empty directory). That is what
  `git add -A` over HEAD records, which is Personal's snapshot, and the
  folder is read from its disk by the same rule. A `.gitmodules` entry
  alone is not a submodule, as it is not to git: seed 1019 deleted a clone
  by hand and committed with `-a`, which left `.gitmodules` naming a
  submodule that neither side's commit held and only the folder's disk
  still did, and the sync waited for a pointer nobody would make.
- **The decision** is `plan`'s, over each submodule's pointer: a side that
  took one out while the other left it as agreed has it taken out on the
  other side too; a side that took one out while the other moved it (a
  commit inside it) is a conflict, said, and nothing is removed until the
  user takes it out on that side too or puts it back on the first. A
  submodule added, and a pointer moved, are not this decision's: an
  addition is the share's (nothing in the VM can fetch one), and a pointer
  the submodule's pair's. With no archive yet nothing is decided, and what
  the two agree on is recorded.
- **Taking one out loses nothing.** The clone's history goes where git
  keeps a removed submodule's, `.git/modules/<name>` (a gitfile's is there
  already), and only then does its directory go; its pointer leaves the
  index only where HEAD does not record it, so a removal committed on one
  side arrives on the other as the same deletion, for the user to commit.
  A clone with edits of its own, or at another commit than the pass
  observed, is left where it is and said. In Personal, the staging
  repository the share pushes into and the `submodule.<name>` config go
  with it once `.gitmodules` no longer names it.
- **Putting one back** finds that kept history: the share places a
  submodule whose history `.git/modules` holds by fetching into it, rather
  than cloning beside it, which `git submodule add` refused.
- **When.** Removals are applied, and agreement recorded, only after a pass
  whose mirror came back done, so the decision is made over the files both
  sides ended that pass with. Before the share, a submodule Personal took
  out, or one in conflict, is held back, so a removal is never undone by
  the share placing the clone again.

A question answered from a stale copy is the same fault. The close's look at
Personal starts from a copy of its index, to leave the index alone; a copy
has a time of its own, newer than the files, and git then trusts what the
index says of each. An edit of the same length made in the second the index
was written was not seen, and the VM was called synced over it (`cp -p`
since 2026-12-24).

## The simulation, as built

`crates/taste-devcontainer/src/sync_sim.rs` runs the real sync, both ways,
between two repositories on one machine — the VM's end stood in for by an
ssh that runs git's far end locally, and the files service by the keeper's
own server, held to what its container may do (below, "Tested where it
runs") — under a seeded schedule. The actors
write, remove, and rename files; rename a directory whole; make a file a
directory and back; make and replace symbolic links; flip the executable
bit; write and commit inside a submodule (a pair of its own), take it out
with `git rm` on either side, and put it back in the folder; change the
rules — `.gitignore` taking a path in and out, and `taste-sync` bringing an
ignored directory back — on either side, so the two disagree for a while;
switch among three branches on either side, so each can move somewhere the
other did not; and commit on either side, both at once included. They act
at every step a pass reports — before it observes the checkout, during the
fetch, while it moves Personal's branch, before each write it sends — and a
pass may be stopped at any of those steps, or have a directory in the
folder refuse its writes.

Two disturbed passes in five also meet one fault, at an operation the seed
picks: a git of the host's or a request of the files service fails; the VM
goes out of reach for the rest of the pass; a request is done and the word
of it lost; a script is killed at one of its gits, with all it started; or
one git inside a script fails and the script goes on. The schedule's log
says which, and whether the pass said anything of it. Half the seeds'
projects name no git author.

**The IDE closes and opens too**, in the seeds from 1,000,000 up
(`LIFECYCLES`); those from 2,000,000 up (`RARITIES`) also stop it partway
through the folder's win, leave a merge under way in Personal, and take the
submodule out of the folder's index alone, which the others almost never
come to. It closes at any
point of the schedule. The close's last pass and its look at the VM run as
they do in the IDE. Then an agent may work on; the VM
may stay up, come back clean, or be cleared for room and placed anew by
`registry::seed_primary`; and the user may edit the folder, make its `.git`
again in either format, clone it again, whole or shallow, or detach its
HEAD. A merge may be left under way, a lock left by a git that is gone, and
the pass that opens it again meets faults as any does, so a win or a
placement may be stopped partway. A VM recorded as synced and then cleared
is held to P1 at that moment.

Then the two sides are left quiet, and the simulation's user does what a
person reading the sync's notes would: answers every conflict (a side the
seed picks); where the two have diverged or stand on different branches,
commits their own work, moves to Personal's branch, and merges Personal's
commits, keeping their own side where the two clash — in the submodule
first, then the parent; and where Personal will not take the folder's
commits because a file of its own that git does not track is in the way,
moves that file aside. Then the specification is checked against what the
actors did:

- **P1 by a ledger.** Every version an actor writes records what it
  replaced on its side, and every version ever written must be held — in a
  working copy, in a commit a branch reaches on either side or in either
  submodule, or in a stash — or replaced, through that chain, by one that
  is. Only commits a branch reaches: the sync's own snapshots and archive
  are commits too, and a version only they hold is one the user cannot
  find. The ledger knows a version by its bytes, which are unique to each
  write, wherever they are: git merges one side's new bytes with the
  other's new mode cleanly, and carries a change along a rename (a
  modification of `d/x` stashed over a commit that renamed `d` comes back
  at `d2/x`), into versions no actor wrote whole or at that path. The mode
  is held by P4.
- **Nothing the actors did not write** is in either working copy.
- **P4**: on one branch at one commit, the submodule at one commit (or on
  neither side, where the folder's `.gitmodules` no longer declares it), the same
  files, modes, and links at every path in scope under the rules both sides
  end with, and a further pass that writes nothing.
- **P7**: an always-ignored file on each side is that side's own.
- **P13**: each time the two come to rest, before the user does anything,
  they are in step or the last pass says why not.

**`build-aux/sync-gate.sh [FROM [COUNT]]` is the gate for any change to the
sync**, and no such change is committed over a seed that fails, however old
the seed or the bug: a known failure left open hid two others behind it
for two weeks. It runs COUNT seeds of each kind, from FROM and from
2,000,000 + FROM. CI runs it on every push, over 60 of each that no run has
had before, and the ones that once failed.

`cargo test -p taste-devcontainer sync_sim` runs three seeds;
`cargo test -p taste-devcontainer sim_ -- --ignored` runs
`TASTE_SYNC_SIM_SEEDS` (default 50) from `TASTE_SYNC_SIM_FROM` (default
1000) and prints how often each case came up; `TASTE_SYNC_SIM_SEED=<n>`
replays one, printing its schedule on failure; `TASTE_SYNC_SIM_KEEP=1`
leaves its repositories behind to be looked at, and
`TASTE_SYNC_SIM_WATCH=<path>` follows one path through the schedule, what
each side holds there and how many stashes each has, after every line.

What it found, and what was fixed (each with a test of its own):

- The folder's snapshot failed every pass once the checkout made a file a
  directory (`snapshot::worktree_tree` cleared only the other direction).
- An answered conflict of kinds was asked about again forever (`plan`
  applied an answer only where both sides had changed the path).
- The checkout's snapshot failed every pass while a `taste-sync` rule
  matched no file (its kept index was never written, then moved).
- Scope was one pooled set of rules. A path one side ignores and the
  other does not was taken by the side that ignores it for removed, and the
  write that would have carried that over was refused at the checkout
  forever; and a sync rule only the folder had took a path the checkout
  ignores for in scope, which the checkout's snapshot, by its own rules,
  left out — so the stale-snapshot guard stood the sync still (P4). Each
  side's scope is now its own rules, the checkout's read from its
  snapshot, and a path is synced where both have it in scope (P7).
- Git counts an ignored file expendable: a fast-forward of the folder's
  commits into Personal overwrote, a rewrite's `reset --hard` would have
  deleted, and a switch of Personal's branch would have overwritten, an
  ignored file of Personal's own where the commit tracks one — and a stash
  never holds an ignored file, so the version was gone (P1). Each now
  refuses (`--no-overwrite-ignore`), naming the file, and the user moves it. The folder's own merge and fast-forward refused
  likewise, before anything moves (`GitWorkspace::merge_with`).
- After a stash would not apply, `git clean` deleted every untracked file,
  among them one the stash never held: ignored when the stash was made, and
  no longer once the commits it moved to changed the rules (P1). Only what
  the failed pop itself put back, byte for byte, is removed now.
- A directory left empty on one side — by that cleanup, or by anyone's
  removal — is nothing to git and so to the plan, which sent the other
  side's file of that name as onto an empty path; the write found a
  directory and missed, on every pass (P4). An empty directory now reads
  as nothing at the write and gives way to it, and the cleanup takes the
  directories it empties with it.
- The stale-snapshot guard refused a fresh snapshot with the stale one's
  very commit, above, on every pass (P4).
- A pass that pushes the folder's commits in mirrors nothing, and leaves
  the working copies to the next pass; a submodule's push was not reported
  up, so its working copy waited for something else to start one (P4).
  It is reported now, and the IDE runs that pass at once, as it does for a
  write that missed.

- A submodule taken out on either side stayed on the other, and one the
  folder put back failed to clone beside the history git kept for it
  (above, "A submodule's presence"). The simulation's user, told a
  submodule was taken out on one side and kept on the other, takes it out
  there as well.
- A note a share's failure left was cleared by the mirror's settling, so a
  share that failed on every pass said nothing (P4). And a pass carries one
  note, the first said: a submodule kept on one side, which waits on the
  user, was hidden behind a note that stands on every pass (a branch the
  folder is not on, left ahead). Presence's notes now come first, the
  other kept after them.
- A submodule taken out in Personal with `git rm`, the removal carried to
  the folder, and then put back in the folder never reached Personal again:
  the share waited for a commit that adds it, and Personal's commit had it
  all along; only Personal's index did not (P4). Where Personal's commit
  records it, the folder's pointer goes into Personal's index now.
- And one put back in the folder while Personal's commit that had taken it
  out came in lost its pointer: moving the folder's branch sets its index
  to the tip's tree, which drops what was staged — nothing, for a file,
  whose bytes stay in the working tree, but a submodule's pointer is
  nowhere else. The clone stood as a repository nothing recorded, and the
  share had no pointer to give (P4). A pointer the index held, whose clone
  still stands, is put back over the tip's index now
  (`mirror::restage_submodules`); one the tip's commit took out while the
  folder left it alone is then taken out by the presence decision, as
  before.

Not in its schedule: a link where a directory is (an
actor's later write would travel through it, which is the actor's doing,
not the sync's), and `info/exclude` or a global excludes file differing
between the sides.

### Tested where it runs

What the sync runs in the VM runs in the files service's container: uid
1000, able to write beneath the workspace's directory and nowhere else,
`/tmp` included, with none of the IDE's environment, no git identity, and
the baseline image's tools. Tests that ran those scripts in an ordinary
process passed for as long as the scripts failed in the VM (2026-12-24). So:

- In every `cargo test`, the keeper and the scripts run under Landlock,
  held to write only beneath a directory standing in for that mount, with
  the environment cleared (`keeper::in_a_vm_for_tests`,
  `taste_confine::writes_only_beneath`). A kernel that cannot do it fails
  the test. `Files::Local` is left to the tests of what is not the VM's.
- `sync-gate.sh` runs the same tests in the real image, under the real
  SELinux label where the machine has one.

## The model, as built

`docs/models/Sync.tla` is the pass as a protocol: two working copies, the
archive, a pass that observes both, decides every path by the table,
writes each decision to its side, and records what landed — with the
actors editing either side at every step, a snapshot of the checkout taken
whenever something asks, and a pass that may stop partway. Kinds and scope
are left to the planner's exhaustive test; here a path holds a value, every
value an actor writes is new, and a removal is one more new value. It
checks, for every interleaving over three paths, four edits, and two
stopped passes (672,714 distinct states, under a minute):

- **Safety (P1)**: every value an actor wrote is held by a side, or was
  replaced by an actor with one that is.
- **QuietIsQuiet (P4, P6)**: a pass over settled copies plans no write.
- **Converges (P4)**: once the actors are done, the sync reaches a state
  where the two agree on every path that is not a conflict — given that it
  keeps running.

Two switches put the sync as it was into the same model: `CAS`, whether a
write checks its side at the write, and `Fresh`, whether a pass observes
the checkout itself. `build-aux/check-models.sh` runs TLC (the
release's jar, digest checked, in a JRE image pinned by digest, neither
installed on the host) on all four combinations and holds each to its
outcome: the sync as it is holds every property; each of the other three
loses an edit, which is the model showing it can see the bug rather than
passing because it sees nothing.

It found one thing the simulation had not, because the simulation never
runs a pass on an old snapshot: checked writes alone are not safe. The
configuration with them and a lagging snapshot was expected to hold, and
TLC returned an eleven-step trace in which it loses an edit — the case
under "The pass observes the checkout itself" above, which the sync now
guards against as well as avoiding.

### The model with git in it

`docs/models/SyncGit.tla` puts the pass inside what the sync asks of git.
Each side has branches, a HEAD, and a working tree in which a path is
tracked, untracked, or ignored by that side's own rules; commits are
shared, each a tree and a parent. The actors edit, commit, switch branches
as git does — overwriting an ignored file in the way, which is theirs to
do — and change what their side ignores. The sync's protocol runs a step at
a time, the actors free to act between any two steps: the folder behind
follows Personal's commits; the folder ahead carries Personal onto its
commits, moving the branch alone where the two trees already agree, and
otherwise stashing Personal's uncommitted work, fast-forwarding, and
popping it back, with a pop that will not apply cleaned up; either side
follows the other's switch, Personal refusing over a change of its own
(an edit inside a submodule is the submodule's pair's, not the parent's,
and does not hold the switch);
divergence and both sides moving are said and left; and then the mirror of
`Sync.tla`. Git's rules are modelled as git has them: a fast-forward or a
switch refuses over a local change to a path it changes and over an
untracked file in the way, and overwrites an ignored one unless told not
to; a stash takes tracked changes and untracked files but never an ignored
one; a pop refuses over a local change to a path it touches, and conflicts
where both changed it.

TLC checks safety — every value an actor wrote held by a working tree, a
commit, or a listed stash entry, or knowingly replaced — that no conflict's
markers are left in either tree, and that once the actors stop the sync
comes to rest agreed or having said why not: 18.2 million distinct states
over two paths, one of them new, two branches, three edits, two commits
beyond the first, a switch, a rule change, and a stopped pass, in about
twenty minutes. Two switches restore what git and the scripts once did, and
each loses an edit within nine steps: `ProtectIgnored` false (a switch
Personal follows overwrites an ignored file of its own) and `Cleanup` —
`"old"`, `reset --hard` and `git clean`, and `"hardreset"`, which is what
the script still did on 2026-10-12. That one TLC found: Personal's own
change stashed, the folder's commit fast-forwarded in, and the agent
editing another tracked file before the pop failed on a conflict; `reset
--hard` reverted the agent's edit, which no stash or commit held. The
script now reverts only the paths the stash touched, and of those only one
holding the stash's version or git's conflict markers (`peer::SYNC_SCRIPT`,
with a test that reaches the window through a `post-merge` hook), and the
older cleanup of a stash's conflict leftovers does likewise.

What it leaves out: rebases and other history rewrites (history here only
grows), merges of divergent branches (said, and left to the user), more
than one parent, a detached HEAD, submodules, and directories (Sync.tla's
planner test covers kinds). `build-aux/check-models.sh` runs all eight
configurations; `--quick` leaves out the long one.

## A damaged repository is repaired from its other copy

The folder and Personal's checkout each hold the whole history, so an
object one of them can no longer read is almost always one the other
still has (`taste_devcontainer::repair`). On 2026-10-19 a page of a pack
went bad in a VM's memory — the bytes on its disk were sound — and every
sync after it failed in `git fetch` with zlib's words, until it was
repaired by hand. A pass that fails on a damaged object now repairs it
and goes again, once: `git fsck` each copy; move a damaged pack aside and
unpack what is still readable in it (git will not read past a damaged
object in a pack to a sound copy elsewhere); copy each object still
missing from the other copy, checked against its id on the way in; then
repack and check again. The title bar's history says what was repaired,
in a sentence, and an object neither copy can read is named as lost
rather than failing every pass in git's words. git's own output goes to
the IDE log, never the title bar, and a failure said again is one entry
rather than one per pass.

The lifecycle, added 2026-12-24, found these the same day:

- The user's files deleted after a VM was made anew, a win that failed never
  made, and one stopped partway read as the agent's undoing (above, "A win
  is owed" and "The archive is of one Personal").
- The copy of Personal's old repository was empty where Personal was
  shallow, and the original was then replaced.
- A folder cloned with `--depth` could be neither placed nor pushed, and one
  on a detached HEAD was placed on a branch named `HEAD`.
- A stash that would not apply left git's `a~Stashed changes` in the files,
  and conflict markers in any file whose name has a quote or a letter past
  ASCII, and both went to the folder.
- A repository an agent made inside the checkout, with no commit yet or in
  the other format, failed every pass.
- A VM could be recorded as synced with a commit in a submodule taken out of
  it, which was then nowhere else (seed 1000263).
- Why Personal would not take the folder's commits went unsaid behind a
  standing remark about another branch (seed 1000655).
- A submodule staged in Personal lost its pointer to a commit arriving from
  the folder; and one that arrived in the folder had no directory, so the
  user's next `git add -A` took it out of the project (seed 1001350).
- Personal's last snapshot, fetched by a pass that then failed, went with
  the ref that held it when the VM was cleared (seed 1001530).
- A first commit with a directory where the other side has a file of that
  name failed every pass (seed 1001724). It comes in around the file.

And the rarer seeds, 2026-12-25:

- A rewrite went over an ignored file of Personal's own: `read-tree -m -u`
  was said to refuse one, and does not (seed 2000014).
- A file the user wrote while Personal was taking the repository they had
  cloned again was deleted from their folder, since what Personal was given
  had not been recorded; and a commit made on a detached HEAD was left with
  no ref (seed 2000241).
- A file Personal had as a new one, then committed in the folder beside a
  change that did not apply, was dropped from Personal's files when the
  stash was put back, and so would have been from the folder (seed 2000024).
- A VM was called synced over an object nothing here referred to (seed
  2000245).
- Two detached HEADs stayed apart for good, and the folder was moved off its
  branch under a note that said it was waiting (seeds 2000007, 2000009, and
  2000070).
- Personal would not follow a switch over any uncommitted change (seeds
  2000002 and 2000134). Every move of Personal's HEAD is the one script's
  now (`SYNC_SCRIPT`), which brings the changes along.
- An agent's edit of a file the sync was stopped while clearing of a
  stash's conflict was reverted with the conflict, and held nowhere (seed
  8181). A conflicted file is put back only while it is byte for byte what
  git left there. The stop test now has the agent edit after every kill.
- Personal, never at a commit, switched branch while the folder's first
  commit was being sent, and neither could move from then on (seed 2000473).
- A submodule taken out of a folder cloned afresh, before the first pass
  recorded what the two held, stayed in Personal unsaid (seed 2000625).
- A submodule the agent took out while a change was being sent into it was
  made again as a plain directory by that write, and a commit that turns a
  submodule into plain files failed every pass (seed 2001536).
