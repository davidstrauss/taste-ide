# What a sync pass costs, measured

**Status:** in progress, 2026-12-13. The cost map came first, as research
read off the code and the logs; this page records what a pass actually
costs on the repository that took minutes, and each cut made against it.

## The repository and the complaint

busybar-sidecar is a parent with 26 submodules, nested ones included, 28
repositories in all, and about 107,000 tracked files. lib/simplicity_sdk
alone has 61,000 of them, lib/matter_ext 18,000, and the rest are small:
lib/microtar has 9.

The primary's catch-up pass at launch, from "syncing it with the folder"
to "checkout and folder in step", with nothing changed between launches:

- 6.5 min at 19:44Z;
- 5.5 min at 20:08Z, after the first cuts (6f493f15);
- 13 min at 20:38Z, about 8 of them a one-time repair of partial clones.

A steady-state pass had taken 1,195 s before that, with the keeper burning
a core and a half and four pushes failing on every pass.

## How it is measured

`crates/taste-devcontainer/src/sync_cost.rs`, `perf_a_real_repository`
(ignored; the module's comment says how to run it). It runs whole passes of
the real sync (`peer::sync_primary_peer_with`) between two reflink copies
of the repository under the worktree's `target/`: one as the folder, one
as Personal's checkout. The VM's side is this machine: the files service is
the local filesystem, metered, and the ssh runs git's far end here. Each
pass prints:

- its wall time;
- its phases, by repository, from what the pass says;
- every process, by side and verb, with the time spent inside it;
- host git, by repository;
- the slowest processes;
- the files service's round trips, by kind, and the execs by script.

The first pass in the process is the launch's; the passes after it are the
steady state. Run it a second time on the same copies for a launch with
nothing changed since the last, which is what the user's launches were.

Since the VM is not far away here, `TASTE_PERF_RTT_MS` and
`TASTE_PERF_SSH_MS` add a latency to each round trip and each ssh
connection. The real one crosses ssh over vsock into a VM that is building
and indexing at the same time, so 100 ms each is the stand-in used below.
`TASTE_PERF_PLAIN=1` leaves out the logging `git` and ssh, for wall time
alone.

All numbers are a debug build in the devcontainer, as the IDE itself runs.

## Before any cut (6f493f15)

| pass | latency 0 | latency 100 ms |
| --- | --- | --- |
| launch, warm snapshot caches | 63.9 s | 109.9 s |
| quiet, steady state | 47.1 s | 95.8 s |
| first ever, Personal's snapshot cache cold | 151.6 s | — |

One quiet pass, with nothing changed on either side:

- 2,765 host git processes, 17.6 s inside git;
- 430 files-service round trips: 85 execs, 114 reads, and 231 stats;
- 57 ssh fetches, two per repository;
- 28 checks, one script per submodule (`SUBMODULE_SCRIPT`'s `check`);
- 29 snapshots in the checkout.

Where it goes:

1. **Round trips.** About fifteen per repository: a read of `.git`, seven
   `exists` for an operation in progress, the snapshot, a read of HEAD, an
   `update-ref` pin, and per submodule an `exists`, a check script, and two
   reads of its HEAD. At 100 ms each they are 43 s of the 110 s.
2. **Fetches.** Two per repository, the pin's own included, every pass,
   though a quiet pass's fetch brings nothing.
3. **adopt_tags** read each fetched tag with its own `rev-parse`: 831 of
   the 2,765 host gits. mbedtls, FreeRTOS, and nanopb carry hundreds of
   tags.
4. **Per-repository bookkeeping.** The mirror's record read 260 times
   (about nine a repository), the snapshot ref 116, `symbolic-ref HEAD`
   and `HEAD^{commit}` 143 each, and the repository found anew 115 times.
5. **Each host git costs about 13 ms outside git itself.** Of the 68 s
   of an instrumented quiet pass, 47 s pass with no process running, in
   uniform gaps of 10–40 ms between one git and the next, even between two
   consecutive `rev-parse`s in adopt_tags's loop.
6. **The launch's first pass** costs about 17 s over a steady one: the
   mirror decides every path in its first pass in a process (`RulesSeen`).
   That is 197 `ls-tree`, and a `check-ignore` of every path.
7. **The first snapshot without a cache** rehashes every file in the VM.
   simplicity_sdk's `git add -A` took 34 s of the cold pass's 58 s.

Ruled out:

- `GitWorkspace::status` for `clean`: about 2.4 s of a pass, on this
  machine. It is now asked only when it is read.
- The host's status walks: the parent's recursive status is 0.85 s warm.
  The 70 s a cold one takes is a copy's stale stat data, which the real
  folder does not have.

## The cuts

### One look per repository, and no fetch that brings nothing

`peer::LOOK_SCRIPT`, one exec per repository before anything else. It
says whether git is partway through an operation there, takes the
snapshot, reads HEAD (pinning a detached one), lists the refs a fetch
would bring, and says which of the folder's submodules the checkout holds.
`Look::fetch_needed` compares that list with the folder's
`refs/taste/vm*`. The fetch is made only when a ref differs, and the pin's
refspec rides in the same fetch. The submodule share's check script is
not run for a submodule the look found whole, and Personal's HEAD there
is read only at a first meeting.

| pass, latency 100 ms | before | after |
| --- | --- | --- |
| launch | 109.9 s | 58.2 s |
| quiet | 95.8 s | 41.4 s |
| round trips | 430 | 29 |
| ssh fetches | 57 | 0 |

Host gits went from 2,765 to 1,671 in the quiet pass, with adopt_tags
listing the folder's tags once.

### No fork for a host git

Most of the real launch's 5.5 minutes turned out not to be the VM at all.
std's `Command` spawns with posix_spawn only when it can: a command whose
environment sets PATH and whose program is a bare name falls back to fork
and exec, so that the child searches the new PATH. `cli::Git` clears the
environment, sets PATH, and runs `git`, so every host git forked. Fork
copies the parent's page tables. That costs little in a test binary, but
in the IDE, a process of gigabytes, it cost about 110 ms a spawn. Fork
also holds the mmap lock while it copies, which stalls the main thread's
page faults, so the sync lagged the UI as well.

`perf_a_spawn` measures it, spawning `git --version` with and without a
gigabyte of touched heap:

| spawn | small heap | 1 GiB heap |
| --- | --- | --- |
| `cli::Git`, before | 2.84 ms | 112.97 ms |
| `git`, env cleared, PATH set | 3.03 ms | 106.56 ms |
| `git`, env kept | 2.89 ms | 1.68 ms |
| `/usr/bin/git`, env cleared | 2.42 ms | 2.05 ms |
| `cli::Git`, after | 2.99 ms | 2.97 ms |

`Git::command` now resolves `git` on the PATH it sets (`cli::on_path`),
so std takes posix_spawn. The busybar passes make 1,700 to 2,700 host gits
each, which accounts for 3 to 5 minutes of fork in the IDE.

| pass, latency 100 ms | after the look | after this |
| --- | --- | --- |
| launch | 58.2 s | 47.8 s |
| quiet | 41.4 s | 22.6 s |

The harness's own process is small, so this understates what the IDE
gains.

### A quiet pair is passed over

Each repository is a pair of its own, and in a quiet pass nearly every
pair has nothing to do. Most of what such a pass still cost was the
mirror proving it: its status, its reads of the record, and the tree it
compares, in all 28 repositories.

`peer::quiet_print` hashes everything a pass reads that the user or an
agent can change, and nothing the pass writes itself. On the folder's
side that is HEAD, the branches and tags, the refs last fetched from the
checkout, the working tree as a tree, `info/exclude` and
`info/attributes`, where the index points each submodule, and which
submodules are cloned. On the checkout's side it is what the look saw:
HEAD, the refs, the snapshot, and which submodules it holds. The mirror's
own record is left out, since every pass writes it.

A pass that changes nothing, over a pair whose print is the same at its
end as at its start, leaves a mark in the repository's git directory:
`seen <print>`, or `confirmed <print>` when the last mark had the same
print. Any other pass removes the mark. A pass whose print matches a
confirmed mark, with no fetch to make and no conflict being answered,
does nothing else. Two passes, not one, so that what the first pass's
record changed is a state a pass has already been run from. The print is
read afresh every pass, never from a watcher, so a change made while no
IDE was open ends the skip like any other.

The simulation is what holds this to the specification. It runs every
third pass with no skip (`peer::full_passes`; such a pass still keeps the
marks), and ends each schedule with four passes that may skip and one
that may not before it judges. A skip that hid work is then a pass that
does something, which the check refuses. Its tally counts the pairs
passed over ("quiet pairs passed over"), which is how a skip the
schedules never reach would show.

The marks last across launches, so a schedule then closes the IDE
(`World::edited_while_closed`). Over pairs whose marks are confirmed, one
to three files are written or removed on either side, in the parent or in
the submodule, with nothing staged and no pass running: the user in the
folder, or a build in Personal while the keeper serves. Then the IDE
opens again, every pass may skip, and the two must come to agree. What
makes them look is that a mark is never trusted alone: the print is read
afresh from both working trees, by a status in the folder and by the
look's snapshot in Personal, and the snapshot's change also makes the
fetch needed, which forbids the skip by itself.

Over seeds 1000 to 1199 the schedules passed over 1,182 pairs and carried
199 sets of edits made while the IDE was closed, and held the
specification. The tally is also how the switch that turns the skip off
was caught leaking: a pass the simulation stops unwinds out of
`full_passes`, which left the switch on for every pass after it until a
drop guard put it back, and the tally read 11 skips in 40 seeds rather
than 217. `a_quiet_pair_is_skipped_until_either_side_changes`
covers the skip and its end on each side, in a parent and its submodule.

| pass, latency 100 ms | before | after |
| --- | --- | --- |
| launch, no marks yet | 47.8 s | 48.9 s |
| quiet, first two | 22.6 s | 26.8 s |
| quiet, after | 22.6 s | 12.2 s |
| host processes, quiet | 1,727 | 397 |

The first two passes after the change pay for two prints each, and the
marks then last across launches. What a skipped pass still costs is the
look, about 0.3 s a repository at this latency, most of it the snapshot's
`read-tree` and `add` in the checkout.

### Each repository's transfers settle with its pass

The file tree's rings and arrows (`taste_devcontainer::transfers`) were
cleared once, when the whole pass ended. In a pass over 28 repositories a
file in the parent that had long since crossed kept its ring until the
last submodule was done. Each repository now settles what is its own as
its own pass ends: the parent before its submodules' passes start
(`Transfers::settle_except`, which leaves the submodules' files to them),
and each submodule, its own submodules with it, when its pass returns.
The whole pass's settle stays at the end, for anything that changed
meanwhile, and a repository's settle that takes nothing out publishes
nothing, so a quiet pass sends no more sets than before.

### A rule that crosses, and paths an agent asks for first

On 2026-12-13 an agent in Personal added a `taste-sync` line for an
ignored file the user had made in the folder. It polled for the file for
100 s and gave up. Nothing was lost: the folder's `.gitattributes` was
rewritten at 07:59:23Z, and the file reached Personal one pass later. But
a pass took 40 to 76 s on busybar, and the file needed two of them. The
first carries the line across, and the folder lists an ignored file in
its tree only once its own rules sync it, which is the next look. The
same holds the other way round, for a file made in Personal and a line
added in the folder.

The mirror now says when a `.gitignore` or a `.gitattributes` landed on
either side (`Pass::rules_moved`), and the supervisor goes again at once,
as for a missed write. `peer::tests::an_ignored_file_crosses_once_an_attribute_syncs_it`
holds all eight cases: the file made on either side, the line added on
either side, and the file made before the line or after it. It fails
without the go-again.

An agent that needs certain files across can now ask for them by name
with `ide_sync_wait`, instead of polling. A pass for it goes only into
the submodules that hold the paths named (`peer::focusing`). On busybar
that is the parent's 10 to 25 s rather than a whole pass's 40 to 76 s.
