# Multi-environment design

> Approved 2026-08-31. This document is the design of record for the
> multi-environment program; ARCHITECTURE.md sections it supersedes carry
> pointers here and get rewritten as each phase lands. Until a phase
> ships, the code is the old design and ARCHITECTURE.md still describes
> what runs.

## What changes

A workspace stops meaning "one checkout, one devcontainer, one chat." An
open folder maintains an **arbitrary number of named environments**: one
backing each agent chat, plus human-created ones. Each non-primary
environment owns a **git clone of the main checkout** and a devcontainer
built from that clone's config. The main checkout becomes the local
integration point — a mini-GitHub in the sense of *sharing access*, not
in the sense of shared write access (see Git topology).

The clone chain is: GitHub (first) → the user's main checkout (second) →
per-environment clones (third). Agents do their work in the third,
publish branches into the second for the user's review, and never touch
the first.

Decisions locked up front, each elaborated below:

1. **Git topology: mediated publish.** No container ever holds write
   access to shared git. The IDE moves branches between repos host-side.
2. **Agent locus: inside its environment's devcontainer, auth proxy
   first.** This resolves ROADMAP's "where the agent runs" as option C,
   gated on the credential proxy so relocation never puts the Anthropic
   token beside repo-supplied build code.
3. **Supervision: the coordinator chat plus a fleet view.** The
   coordinator is the primary environment's chat — the user's own — with
   nothing to designate. Human and AI supervision share one surface;
   sub-chats are ordinary chats the user can also drive by hand, at their
   own model settings — each in its own environment, reached by selecting
   it.
4. **Issues: a dedicated ref in the main repo**, written only through IDE
   MCP tools, riding along to GitHub on the *user's* push and never on an
   agent's.

And one correction adopted during review: **safe mode generalizes per
environment rather than disappearing.** The repair loop — an agent
helping define or fix a devcontainer config before it can launch — is
load-bearing and applies to every environment, not just the primary one.

## The environment model

An **environment** is: an identity, a git clone (or the main checkout,
for the primary), a devcontainer supervised from that clone, a mode
(container or safe, evaluated per environment), and **at most one chat**.

That last one is an invariant, not a tendency (locked 2026-09-01): a chat
*is* an environment's conversation. Two chats in one environment has no
answer to "which one does the pane show", and the design never wanted one
— `issue_start` makes the pair. So the chat tab strip is gone,
`ChatEntry::environment` is required, and the state is keyed by it
(`WorkspaceState::set_chat`; state v5, v4 discarded rather than merged).
Wanting a second conversation means wanting a second world, and a world
is an issue in progress: write the issue down and Start it.

- **Primary environment.** The main checkout itself. Exists always;
  behaves exactly as the single-environment IDE does today. The editor,
  file tree, and git UI view the primary by default; other environments
  are reached through chats, terminals, the fleet view — and read-only
  watching (below).
- **Agent environments.** Created on demand when a chat wants an
  exec-capable world of its own; one chat ↔ at most one environment. The
  clone is created host-side from the main checkout; the container is
  built lazily on first need, not at chat creation.
- **Human environments.** Same machinery, no chat bound; console
  terminals can attach to any running environment (tabs already label
  their context).

**Where clones live**: `$XDG_STATE_HOME/taste-ide/environments/
<workspace-key>/<env-id>/repo`, bind-mounted into that environment's
container the same way the primary workspace is today. The directory is
IDE-owned state, not user data; the fleet view is its UI and `env_remove`
its lifecycle. Destroying an environment **must** enumerate unpublished
branches (commits not reachable from any `agents/*` ref in the main
checkout) and warn — the clone is the only copy of unreviewed work.

**A new environment is born holding the project's standing permission
answers.** Everything else an environment has is its own — its clone, its
container, its agent process, its conversation — but "don't ask again" is
not, and cannot be. It is answered on a permission card in one chat and it
is about the project, so it lives in the workspace's state file rather
than in any environment (`taste_core::standing`, ARCHITECTURE →
Permissions). Every chat pane shares the one handle the workspace hands
out, so an answer given in the environment that was asked is in force in
the ten that were not, at the moment of the click and with no restart; an
environment `issue_start` makes tomorrow reads the same book and is
therefore born with the same answers. Nothing about this rides in the
clone, which is the point — the alternative was the same question once per
environment, forever.

**A clone shares no inode with anything, and that is a boundary
requirement.** A local clone's default is to hardlink the whole of
`.git/objects` — libgit2 does it exactly as `git clone --local` does, and
it is normally free. It is not free here. Every clone is bind-mounted into
a container with `:Z`, and `:Z` means *relabel this tree with a custom
SELinux MCS category*; a label belongs to the **inode**, so relabelling
one end of a hardlink relabels the other. Starting one environment
therefore rewrote the security label on the object store of every other
clone — each of which holds a different category pair, so SELinux denied
them the read and every git command in them failed with `fatal: bad object
HEAD` — and rewrote it on the user's own checkout under `~` on the way
through, since that is where the objects were hardlinked from.

Two of this project's lines meet there. *Nothing an agent or a container
runs reaches the user's home*: a container's mount option was rewriting
metadata on files in `~`, through inodes nobody meant to share. And *the
boundary is the host, not the agent*: so the fix is to stop the sharing,
not to drop `:Z` to a shared label — the private label is what keeps one
environment's checkout out of another container's reach, and it was doing
its job. `taste_git::clone_local` passes `CloneLocal::NoLinks`, which
still bypasses the git-aware transport (no negotiation over a path on the
same disk) and copies the objects rather than linking them; one object
store per environment on disk is the honest price of an environment being
a separate world.

`taste_git::unshare_inodes` holds that postcondition whatever libgit2
did, and repairs the clones made before any of this was known: `reconcile`
runs it over every restored environment at startup, before anything mounts
one. It is idempotent and costs one `stat` per file in `.git` once there
is nothing left to break, so it needs no marker on disk saying it has
run.


**A row shows a stage and two conditions.** The pipeline is New →
Approved → Starting → Working → Review → Finished, with Declined the one
offramp (David, 2026-09-09). Each stage has its own glyph, and none of
them is a checkbox — the slot they sit in becomes a real one under the
pointer.

**None of the stage glyphs is a checkbox**, and that is a constraint
rather than a taste: this glyph shares its slot with a real checkbox, so
Finished drawn as `checkbox-checked-symbolic` was indistinguishable from
a row somebody had ticked. Finished takes the bare tick, Approved the
arrow — cleared to proceed, not yet gone. The guard test asks for
`checkbox` anywhere in the name now; asking for `checkbox-symbolic`
alone is what let the ticked box through.

**The stage is the only place a review is announced.** The row used to
carry an eye of its own beside the sparkline, so a flagged environment
showed two; and because the mark came from `ReviewState` while the stage
came from the work, an issue could be *complete* and still wear the
"waiting for your review" rail. The rail follows the stage now, and the
row's own review icon is gone — except the stalled warning, which is not
a review state anybody asked for but "idle, holding commits nobody else
has a copy of", the one thing on the row no stage carries. (Settled's
icon was `emblem-ok-symbolic`, which this icon theme does not ship, so it
had been drawing nothing at all.)

Rejecting a branch at review is deliberately **not** a transition:
"retracted at review just leaves an item in review … if I want to revise
it or request changes, I'll just ask for that". Asking is a conversation,
not a state. Finished **is** merged — this project has no "done but not
in" — and an issue is never created approved; approval is the user's, or
the coordinator's when the user asks for it.

**A stage is a position, never a condition**, which is the whole of the
split. `WorkState` mixed the two: `Waiting`, `Failed` and `Stopped` sat
in one enum beside `Review` as though they were places work had got to,
when they are things that can be true almost anywhere along it. They are
now the two badges on the glyph — attention at the upper right (the agent
is stopped on the user), health at the lower right — and `Standing` is
the derivation, with `Light::Off` and `Light::Unknown` producing **no**
health badge at all, because an environment deliberately stopped or never
started is not unhealthy. A settled row reports no health either.

The badges need the overlay to be bigger than the glyph (20px against a
13px icon, inside a 26px slot): aligned to the glyph's own box, two
ringed dots cover most of the icon they annotate.

**Interventions are a bar at the panel's foot, and they have a subject.**
Start, Stop, Rebuild and Delete came off the header (David, 2026-09-09).
A toolbar in a header cannot say what it is about, and these four all act
on something: the bar appears only when there IS a subject and names it,
and it is gone otherwise, which is the honest resting state for a panel
whose rows are what matter.

What it acts on is the **checked** rows, or the selected one when nothing
is checked, or nothing at all — and nothing is what hides it
(`backlog::targets_of`). Checking is done on a row's status glyph, which
becomes a checkbox under the pointer: a second way to say what an action
is for, because the selection aims the panes and opens the composer, so
it can only ever mean one row, and an intervention that wants three
environments needs somewhere else to say so. Checks win over the
selection whenever there are any — checking is deliberate, while the
selection moves whenever the user looks at a row.

The bar is one row of ordinary toolbar buttons and nothing else — no
subject line and no close box (David, 2026-09-09). Square rather than the
header's circles, because four of them together are a toolbar; otherwise
the platform's own size, since a row of shrunken buttons reads as one
that does not want to be pressed. They shed the header's `backlog-new`
class to get there: 20px and no padding is right for a glyph tucked into
a header line and wrong for this. The checks and the
selection are on screen directly above it, so a label restating them
spends a row of a panel that has none to spare, and unchecking is how the
bar goes away.

The glyph and the box share a `GtkStack` sized to the wider of them, so
the title beside them does not move when the pointer arrives — and the
hover that swaps them is on the **slot**, not the row: pointing anywhere
in a row turned its status glyph into a checkbox, so reading the list
made the states flicker away under the pointer. With nothing checked and
nothing hovered, every row shows its stage glyph and its badges. **Checking
one row shows the boxes on all of them**: the list is either in a
checking mood or it is not, and a half-checked list that showed a box
only where it was checked made the other rows read as unavailable. A button is
live when its action applies to at least one target and then acts on
every target it applies to; all-or-nothing would grey out Stop because
one of four checked environments happened to be down already. Checks
clear once an intervention has run.

Delete is the exception that stays one at a time: an issue with an
environment goes through the console's intervention, which names what
that clone holds before anything happens, so a batch asks once per
environment rather than once for the batch — a single "delete 4?" would
be a confirmation that hid the very thing it exists to show.

**Identity and naming.** Environments get a stable short id (slug).
Everything currently derived from the workspace-root hash gains the env
dimension:

| Resource | Old scheme | Multi-env (shipped, phase 2a) |
|---|---|---|
| Container name | `taste-<root-hash6>` | `taste-<workspace-key>-<env>` |
| Image tag | `<container>-image` | `taste-img-<build-hash12>` — keyed by **config content alone**, shared across envs with identical config; N environments must not mean N copies of a 2.4 GB image |
| MCP socket | `<container>-mcp.sock` | one per environment (the socket is the identity — see MCP); all bound, shipped 2b. A **relocated** agent reaches the same server through its environment's channel instead, at `/tmp/taste-ide-<env>/mcp.sock` inside its container — see Relocation |
| Build staging | `<container>` dir | per environment |
| Agent home volume | `taste-agent-home` (machine-global!) | `taste-env-<workspace-key>-<env>-home` |
| Config named volumes | verbatim from devcontainer.json | `taste-env-<workspace-key>-<env>-cfg-<declared>` — namespaced at run time, so no repo-declared cache is shared by accident |

**What outlives a container is a volume.** The container is removed on
every stop, reload, and rebuild, and made again when the environment
starts, so whatever was written in its own layer — the image user's home
among it — is gone then; the checkout and the volumes are not. A config
volume is kept across stops, reloads, rebuilds, and the IDE's restarts,
and a move to another VM carries it with the agent's home
(`EnvironmentRegistry::carry_and_place`), failing the move rather than
arriving without it. It goes when the user removes it or the environment,
or with a VM destroyed outright, since it lives on the VM's disk. Podman
hands a new volume to the container's root when the image has nothing at
its target, so on each start one that is still empty and still root's is
given to the container's user before the lifecycle hooks run
(`Supervisor::settle_new_volumes`); one with anything in it is never
touched. Agents are told all of this, and the string form `mounts` must
be written in, in `taste_core::conventions::STATE` (2026-10-24: a
project's MariaDB kept its data in `~/mysql-data` and lost it with every
container).

The workspace key is 6 bytes of SHA-256 over the main checkout's path, hex
— the same width the old scheme used, which is what lets the sweep
recognise its leavings. All of it is derived in `taste_core::environment`
and nowhere else.

Two hashes fell out of this and both are needed: the **config hash**
covers the config *plus* the IDE's own mounts (this environment's checkout
and its home volume — no socket rides in any more, see Relocation) and
answers "is this container stale?"; the **build hash** covers the config
alone and keys the image.
Keying images off the drift hash would have given every environment its
own copy of a byte-identical image.

Containers and images carry `taste.workspace` and `taste.env` labels, and
reconciliation enumerates by those rather than by a name lookup — a name is
what some build of the IDE computed, a label is the container's own claim.

Naming is uniform from day one — the primary is just the environment
with the reserved slug, not a legacy special case. Containers and
volumes from the old single-environment scheme are not adopted: they are
detected, removed, and reported once (see ARCHITECTURE → Compatibility
posture). Pick up the pieces, don't carry them.

**Supervision.** One `Supervisor` per environment behind an
`EnvironmentRegistry`; the lifecycle mutex, running-hash, pending flag,
and log ring all become per-environment by construction rather
than by threading ids through a singleton.

The **watcher is the exception, and deliberately so.** Config watching is
one inotify instance for the whole fleet (`configwatch::ConfigWatch`,
owned by the registry, which is the only thing that knows what the fleet
is), because the two limits involved are nothing like each other:
`fs.inotify.max_user_instances` is 128 and per *uid* — and under rootless
podman with `--userns=keep-id` the IDE, the user's desktop session, every
editor they have open and every agent in every environment all spend from
that one budget, of which 67 were already gone on the machine this was
measured on before an environment came up — while
`max_user_watches` was 273731 on the same machine and one instance may
hold descriptors on any number of unrelated paths. So the fleet's cost
scales with the number of *paths* it cares about and not with the number
of environments: `<root>` non-recursively (which catches
`.devcontainer.json`, and the creation or removal of `.devcontainer/`
itself) plus `.devcontainer/` recursively whenever it exists, per
environment, all on the one instance, dispatched to the owning supervisor
by longest matching root.

It replaced a `Supervisor::start_watching` that opened an instance each,
whose failure was a logged warning at all three call sites — so an
exhausted budget produced environments that silently stopped noticing
config drift, with no banner and no toast, and drift is what gates
`devcontainer_reload`.

**A read is not a change.** notify's inotify mask includes `IN_OPEN` and
`IN_CLOSE_*`, which arrive as `EventKind::Access` — and `recheck`'s whole
job is to OPEN `.devcontainer/devcontainer.json`, inside the directory it
is watching. So every recheck raised an event that asked for another
recheck: a loop clocked by file IO, measured on a live IDE at 8,000
rechecks and 96,000 inotify events a second with a core gone. The handler
drops accesses, which cannot lose a change — drift is a question about
content, and Create, Modify, Remove and the renames all still come
through. It is the only fix available at this layer, because notify
chooses its own mask.

The loop was invisible before the fleet-wide watcher because the
per-supervisor one deadlocked itself on its first event: what would have
spun was already dead.

**Arming is once, and the queue coalesces.** `Supervisor::recheck` asks
for the recursive `.devcontainer` watch every time it runs, and an event
is what makes it run — so an arm that did real work on each call turned
one event into a `readdir` plus an `inotify_add_watch` per directory plus
a blocking round-trip to notify's event loop, and that churn kept the
cycle fed. Measured on a live IDE: 8,000 rechecks a second, 96,000
inotify events a second (48,102 opens of `devcontainer.json` in six
seconds), one core gone, and 25 MiB a minute accumulating in the queue
behind it. The watch is now armed only when it is not already armed — and
disarmed when the directory goes, so its return re-arms — and at most one
recheck per environment sits in the queue, since rechecks are not
additive and events arriving while one is queued are worth exactly one
more run. That second half is what bounds the queue at all: the producer
is an inotify stream and the consumer reads files.

**The rule the module exists to keep**: nothing on notify's event-loop
thread may call `watch()`, and no lock that thread needs may be held by a
caller of `watch()`. One thread both delivers events to the handler and
services `watch`/`unwatch` — `watch_inner` posts `AddWatch` and blocks on
the reply (notify 8.2 `src/inotify.rs`) — so a handler that calls
`watch()` waits on the thread it is running on, and a `watch()` caller
holding a mutex the handler wants deadlocks the pair.

The per-supervisor version had the first of those shipped. Its handler
called `recheck`, `recheck` re-arms the `.devcontainer/` watch, and that
`watch()` ran on the handler's own thread — so the *first* filesystem
event in any environment that had a `.devcontainer/` directory froze that
environment's watcher permanently. It is invisible by construction: a
dead watcher thread and a config nobody is editing look exactly alike,
which is why it survived. Consolidating is what made it a single place to
get right. The handler now locks the owner map and nothing else and posts
the recheck to a `taste-config-recheck` thread over an unbounded channel
— unbounded because a handler that blocks on a send is the same deadlock
in a different hat — and the watcher sits behind its own mutex that is
never held together with that map. The test writes to a watched
`.devcontainer/` and then asserts a further `add` completes, which only
passes while the event loop is still answering; with the old shape put
back it hangs instead. A supervisor no longer takes a watcher down with
it when it drops, so `destroy` calls `ConfigWatch::forget`, and the
instance itself goes when the last environment leaves. The same idea from
the other end is `WatchSlot`, which keeps *one* workspace tree watcher
re-aimed at whichever checkout is on screen rather than one per
environment ever opened — so the whole fleet, at any size, is three
instances: config, the aimed workspace tree, and the sign-in URL bridge. Events gain an environment id
(`DevcontainerState`, `DevcontainerPendingChanges`, `DevcontainerLog`),
and every subscriber is rewritten to route on it in the same pass — no
untagged compatibility variants, no default-env fallbacks.

## Two modes, per environment

Each environment is in exactly one of the two modes, and since the baseline
shipped (below) the mode is derived from **whose config** its running
container was built from rather than from whether one is running at all.
Writes stay confined to the safe-mode scope **of that environment's clone**
in safe mode; what changed is that safe mode now has somewhere to run:

- A chat whose environment is down, broken, or not yet built can author or
  repair that environment's devcontainer config, with the IDE's baseline
  container up so it can actually *run* things while doing so. This is the
  bootstrap path for every new agent environment: clone, baseline up,
  config authored/validated, start, relocate.
- A clone is of a commit, so configuration that exists only uncommitted in
  Personal is not in it. Before anything looks for its config, a new
  environment is given each kind its clone has none of — the devcontainer
  config (`.devcontainer/` or `.devcontainer.json`), a Taskfile, and
  `.editorconfig` — whole, from Personal's working copy, as untracked files
  its snapshot keeps and review sees (`crate::seed`; David, 2026-10-06:
  "so I can launch other envs even if I only have uncommitted devcontainer
  config"). A kind the clone has is left as committed, and the VM is sized
  for the config that will run.
- There is no configuration-authority split any more: the agent authors
  and applies, because every lifecycle command runs in the environment's
  VM and the user is told how the rebuild ended (a toast for the
  environment in use, the row's light for the rest). The split — the
  agent authors, the user applies, `devcontainer_reload` naming what will
  run — held while those commands ran on the host's kernel, and it comes
  back for anything an agent writes that would run outside the VM.
- The primary environment's safe mode is exactly every other
  environment's.

**The confined-outside spawn path is therefore permanent infrastructure,
not legacy.** Every chat's agent must be spawnable in either topology —
outside-confined (nothing running) or inside the env's container (up) —
and the transition between them is a respawn bridged by the persisted
session id and `session/load`, the same continuity mechanism reloads
already rely on. The chat never restarts; the process does. What the
baseline changes is how *often* that rung is reached: it is now the answer
to "podman is gone", not to "this repo has no devcontainer".

## Relocation (shipped, phase 4)

A chat whose environment has a container running spawns its agent **inside
that container**, via `podman exec` (through `flatpak-spawn --host` when the
IDE is sandboxed). `taste_acp::AgentAim` stays the address and gains
nothing about topology; `taste_acp::relocate` is the topology.

**The conversation survives the move because nothing addressable changes.**
Each of ROADMAP's three pitfalls is defused by a value being identical on
both sides rather than by a code path remembering to translate:

- **Working directory**: the environment's checkout at its REAL host path.
  The supervisor's double bind already mounts it there, clones included, so
  the adapter's `~/.claude/projects/<flattened-cwd>/` key does not move.
- **`HOME`**: this environment's home volume, mounted at `/home/agent` in
  both topologies. It is a volume, so it outlives container rebuilds; it is
  per environment, so two agents never share a history. (The old
  machine-global `taste-agent-home` is gone — it put every workspace's
  agent in one directory, and an existing one is not adopted.)
- **Path translation**: none, which falls out of the first.

**The agent brings its own node** (`taste_devcontainer::agentnode`, David,
2026-09-23). Every adapter is a node program, and so are the MCP bridge and
the auth forwarder, so relocation once required the project's image to
carry node — a plain Rust or Python image kept its agent outside, and on a
bare host there is no outside to run it in. VS Code has the same problem
with its server and brings its own node; so does this. The official Linux
build, pinned by version and SHA-256, is fetched once per VM into the
workspace's directory there, right after the files service is up, and every
environment's container mounts it read-only at `/opt/taste-agent`. The
hosting probe asks that node for its version — running it is the test,
since the build is glibc's — and when it answers, the agent's command runs
with its `bin` first on the image's own `PATH` (prepended in the
container's shell, not set with `--env`, which would replace the image's
`PATH` and hide the toolchain the agent's shell is there to reach). An
image it will not run on, which today means Alpine's musl, falls back to
the image's own node, and without one keeps the agent out and says why;
Alpine is unsupported by decision, for now. Checked on node-less Debian
slim, Ubuntu, and Fedora minimal images, where the pinned adapter answers
`initialize`, and on Alpine, where the probe refuses.

**The socket direction is inverted, and that is what makes relocation work
at all.** (Shipped as phase 4's sibling batch; the paragraph it replaces
described mounting the IDE's sockets in, which never worked on an
SELinux-enforcing host.)

The IDE used to bind its sockets — one MCP socket per environment, one auth
socket per workspace — and bind-mount them into the container at their host
paths. Mounting succeeded and dialling did not: a `container_t` process is
refused `connectto` on a socket whose listener is the unconfined desktop
app, so the file was readable and `connect(2)` returned `EACCES`. `:z`
relabels the socket `container_file_t` and changes nothing, because the
denial is about the listener's domain, not the file's label. Two things
*are* permitted, both verified live: a container may dial a socket it bound
itself, and the unconfined IDE may dial a socket a container bound.

So the endpoints moved inside. Per environment with a container up, the IDE
runs one **channel helper** — `podman exec -i <container> node -e …` — which
binds `/tmp/taste-ide-<env>/mcp.sock` and `.../auth.sock` in the container
and multiplexes every connection it accepts over its own stdio back to the
IDE. The agent's MCP stdio bridge and its auth forwarder dial those, which
is container-to-container and permitted. On the IDE side each demultiplexed
connection is handed to `McpServer::serve_stream` or
`AuthProxy::serve_stream` — the same servers, a different door.

Why `podman exec` stdio and not a socket the container binds in a shared
mount (which SELinux also permits): the exec pipe is one the IDE already
owns and already depends on — it is how the relocated agent speaks ACP —
and it needs no mount, no rendezvous protocol and no connection pool to
arrive at the same place. Measured byte-exact for 200 KB of random data.

Why it multiplexes rather than one exec per connection: `podman exec` costs
~190 ms. MCP would survive that (one agent, one long-lived connection); the
auth path would not, since hyper pools connections and an SSE turn holds one
open, so every request would pay it on the path the user watches token by
token. One exec per *environment* pays it once per container.

The framing is nine bytes — `u32` channel, `u8` kind, `u32` length — with
open/data/close, backpressure honoured in both directions, and a **closed
set of two service codes**. `Open` only ever travels container→IDE.

**Identity is unchanged, and unchanged by construction.** "The socket is the
identity" generalizes to "the channel is": the IDE attaches the environment
at the demux because it knows which container it exec'd into, exactly as it
used to attach it at `accept`. Nothing a client sends names an environment,
and a container can ask for one of two services and nothing else.

**What the container sees of the host is now its checkout, and nothing
else.** Dropping the two socket mounts also drops them from the config
hash, which correctly makes every previously running container stale once.

**The auth forwarder is unchanged** except for which socket it dials. It
takes an **ephemeral** port and starts the agent from inside its `listen`
callback with `ANTHROPIC_BASE_URL` pointing at it: no fixed port to collide
with what the repo runs, and no race to lose. The proxy's placeholder model
is untouched — one workspace-wide auth service, because the auth wire
carries its own identity in the placeholder token, unlike MCP where the
channel *is* the identity.

**Conventions a devcontainer must meet to host an agent**, checked once per
container and reported rather than assumed:

- **It carries `node`.** Every ACP adapter here is a node program, and so
  are the MCP bridge and the auth forwarder. The IDE does not install it —
  the image belongs to the repo.
- **The agent home is writable.** Podman hands a brand-new named volume to
  container-root when the image has nothing at that path; the IDE chowns it
  once, as container-root, which under rootless podman is the user's own
  uid seen through the userns.
- **The IDE answers through its channel.** Not "is the socket there" — the
  helper just bound it. Each service is made to reply as itself: MCP gets a
  JSON-RPC `ping` and must return a result carrying the id, the auth proxy
  gets a credential-less request and must return its own 401. That proves
  the whole path — helper, framing, demux, the IDE's own server — and costs
  no token and no upstream call. Only services the IDE actually offers are
  probed, so `TASTE_AUTH_PROXY=0` does not fail an environment for a door
  nobody opened.

Any of these unmet, and **relocation is refused**: the chat keeps the
outside-confined topology, which works everywhere, and says why in the
transcript. Weakening the devcontainer's confinement was never on the table
— it is the container the repo's own build code runs in — and with the
direction inverted it is not needed: verified live on Fedora 44 with
`getenforce` reporting `Enforcing`, against an ordinary confined container
with no `label=disable`, no policy module and no relabelling. The agent
relocates, the `environment` tool answers as its own environment and names its
own clone, and a turn's API call reaches the upstream with the real
credential swapped in and that environment's spend counters moved.

**Transitions are debounced by settling, not by a timer.** Only settled
lifecycle states move an agent, so a rebuild's stop → build → start is one
respawn rather than three, and the reconnect backoff stands down while an
environment is in transition. A topology change arriving mid-turn waits for
the turn to end — moving the process would throw away work the user is
watching. An agent inside a container dies with it, and needs no special
case going down: the existing bounded reconnect brings it back
outside-confined, because that is what the environment now is.

## Watching an environment (shipped, phase 5a)

**Design commitment, locked 2026-09-01: the panel at the foot of the
file tree is the app's single top-level control, and every other pane
shows the selected environment's resources.** Since 2026-09-05 that panel
is the backlog — one list: your own checkout, then every issue, a started
one carrying its environment — and the Environments panel it stood beside
is gone (docs/spikes/issue-is-the-environment.md). The file tree, the git
views, the editor's tab set, the console and the chat all render one world
— the one the backlog says you are in — and selecting there IS the context
switch. It is the only one: no pane has a switcher of its own, because a
second one is something the first can disagree with.

This supersedes two earlier descriptions in this document. Editor tabs
from a watched environment are no longer *mixed* alongside the user's;
each environment owns its tab set, stowed and restored whole. And the
console is no longer a list of every environment with a selection of its
own; it is the selected environment's detail, shown as a flat strip of
tabs and named nowhere — the backlog in the flank is the one place the
selected environment is named. What did
not change is the predicate: whose checkout a file is in still decides
whether it is read-only and which set it belongs to
(`policy::in_environment_checkout`), never what is on screen.

Three consequences worth stating because they are what make it usable:

- **One selection, stored once.** `window.rs`'s `aim_panes` owns it. Every
  surface that can ask — a panel row, a console action, a notification
  click, a gadget row, the editor being told to open a foreign file —
  asks it, and it tells each pane. An environment it cannot resolve is
  refused rather than replaced by the primary: there is no fallback
  environment anywhere in this design.
- **Switching loses nothing and costs nothing.** Chat panes are stack
  pages that are never destroyed, so a hidden conversation goes on
  streaming; editor pages transfer between tab views, so buffers, undo
  and unsaved edits survive by never being taken apart (only the scroll
  offset is written down and put back). No filesystem or git work runs on
  the main thread during a switch.
- **A chat you cannot see can still ask for you.** A waiting permission
  request marks that environment's row in the panel, which is on screen
  whether or not its chat is. With one chat per environment and only the
  selected one rendered, that row is the only place in the window the
  question can appear. Desktop notifications are the same fact, outside
  the window.

The user can open any environment and watch its agent work — **read,
never edit**. The fixed pane layout does not change; what the panes are
aimed at does, by explicit action only:

- **Where the panes are aimed is said once, by a permanent panel at the
  very bottom of the file-tree pane** — below anything else that pane
  opens (its own interventions open inside it, under its list), because a context indicator that
  can be displaced by a transient panel is not an indicator. **It lists
  every environment, always, one row each**, primary first as the way back
  and named "Personal"; clicking a row aims the panes there. No menu, no
  reveal: the switcher was a popover, which meant the fleet existed only
  while it was open, and between openings the panel could not say that
  another environment was building, or waiting on you, or had gone down.
  The panel tints itself whenever the context is not home, and the aimed
  row is bold and carries the read-only lock.
  Every row carries a **traffic light** — green (up), amber (building,
  starting, drifted config, safe mode on the baseline, or a chat stopped on
  a question only the user can answer), red (nothing runs here) — and an
  **activity sparkline**, the last five minutes of that environment's
  event, output and turn traffic (`taste_core::activity`). A state cannot
  tell an environment that is up and hammering from one that is up and
  idle; that is what the sparkline is for. Silence draws an empty frame
  rather than a flat line, which would claim a measurement where there is
  only an absence; every sparkline in the app wears that frame. A chat waiting on an answer gets a **mark of its own** beside
  them, because amber is a steady state a fleet can sit in — baseline mode
  alone would keep half the lights amber — and a question nobody has
  answered must not drown in it.
  The row's title is the issue's, because the environment IS that issue
  in progress: there is no name to put under it, and "what is it working
  on" is answered by the row itself. (An earlier round drew the issue's
  title as a dim second line under a generated name like `calm-1`; the
  generated name is gone, and with it the line.)
  Past seven rows the panel filters and scrolls inside itself instead of
  growing into the tree. Ctrl+Shift+E focuses it and walks the rows;
  Enter switches. Its header holds **+**, the composer, whose primary
  action is **Start**: the way to make a world is to write down what it is
  for, and it lives where the moving between worlds does. It replaced the
  "Viewing `<env>` / Back to Personal" bar the tree header used to grow, then
  the popover switcher that replaced that, then the Environments panel
  that replaced *that*.
- The panel is the only switcher. A notification click and a gadget row
  still arrive somewhere, and both do it by asking for the same
  transition rather than moving a pane of their own. Nothing auto-follows:
  watching is deliberate, and the tree never jumps out from under the user.
- **Every environment is the user's to work in, not only Personal.** Its
  files are edited and saved, its git — stage, discard, stash, commit,
  branches, Pull, and Push — and its file operations work as Personal's
  do, and nothing marks it locked: no row locks, no refused saves, no
  tint on the panel (David, 2026-10-26: "drop all the user restrictions
  for other envs … There really isn't any reason to not let humans
  leverage the other envs more directly"). Safe mode still locks, and
  per environment: one whose own container is not running wears the
  safe-mode locks, as Personal does in the same state ("The locks should
  still work for safe mode"). Push from another environment
  sends that environment's branch, from its peer, to the push target the
  branch names, with the user's keys, on the user's press. An agent
  working there meets the user's edits as it meets any change to its
  files; reviewing published branches and taking over the chat remain the
  paths for its own work.
- **Each environment owns its editor tab set.** Files opened from a
  watched environment are tabs badged with the environment name, and they
  live in *that* environment's set: switching away stows
  them, switching back restores them in order, with their selection and
  scroll. (They used to be mixed in beside the user's own tabs. That was
  the last place two environments shared a pane.) Opening a file that
  belongs to another environment moves the one selection rather than
  stranding a tab nobody can see — a tab the user cannot see is not an
  open file. **The predicate is whose
  checkout the file is in, not what the tree is currently showing** — so
  such a tab stays read-only after the user returns home, and the same
  ownership is what bounds an agent's mediated *write* to a file in its
  own clone (that write is checked against its environment's checkout and
  mode; the window's workspace root was the wrong wall for a file the
  window does not own). The clone gets a workspace watcher while (and only
  while) it is watched, so the agent's edits reload clean buffers in
  place, restyle the tree, and refresh git state — the existing "an
  agent's work shows up like your own" machinery, aimed at the agent's own
  world.
- **Live shells are first-class.** Wherever the agent relocates — the
  project's own devcontainer or the baseline alike — the IDE serves the
  ACP terminal extension — a change of position, deliberate: the "no
  third route to a process" refusal was written for the outside-confined
  topology and still holds there (the rung below both modes has no exec
  target at all, so relocation itself is refused and the extension goes
  unserved). Post-relocation the agent
  already runs beside the files, so client-served terminals add
  *visibility*, not authority. Agent-created terminals execute in that
  chat's environment container through its `ExecContext` (agent git
  policy attached) and surface **in the chat, on the step that ran
  them** — the command, its output, and a Kill on the step while it is
  running: stopping a runaway process is supervision, not editing.

  The console had a tab for this and no longer does. First a tab per
  command, labeled `env · command`, on the grounds that the output is the
  record of what happened; the adapters serve their own shell tools over
  the terminal extension, so an agent's grep is an agent terminal, and an
  agent that grepped twenty times left twenty dead tabs to close by hand.
  Then one read-only `env · agent` tab per environment, pinned and
  unclosable, that every command accumulated into. That one earned
  nothing either: the transcript already carries each command AND its
  output, in order, on the step that asked for it, which is where anyone
  actually reads it (David, 2026-09-08: "it's honestly sufficient to just
  have it in the chat"). So the Kill moved to the step, and the tab is
  gone.

  ANSI is why the tab looked appealing — build output is colours and
  carriage-return progress bars, and a `TextView` shows the escape codes
  instead of obeying them — and ANSI still belongs in a *log*. What does
  not belong there is the agent's activity: an environment's build log is
  the record of the environment building itself, not of what an agent did
  inside it afterwards. `chatdoc::command_block` renders the escapes the
  transcript's own way.

  The **roster** (`taste_core::shells`) is untouched by any of this: every
  agent shell still registers there, because the fleet counts,
  `chat_status` and varlink read it — and because it is what the step's
  Kill finds its process through. An ACP tool call and a roster entry are
  two systems with no shared id, so they are joined on the command string
  (`chat::running_shell`).
- **The console's tabs are the user's own terminals; the agent's work is
  in the chat.** User terminals attached to the environment (interactive
  — they carry no Kill button; closing the tab is how they end) live
  side by side with the environment's other tabs, following the
  selection the same way they always did: closing one loses nothing —
  the shell keeps running (or its output keeps sitting there) and
  reopening the environment brings its tab back. Ownership reads off the
  tab itself — an indicator badge marks a tab that is not the user's own
  (agent-owned, read-only) — and a tab whose process has exited is
  marked exited and keeps its output on screen until the user closes it
  by hand; nothing auto-closes it any more. `taste_core::ShellRoster`
  is still the model every one of these tabs watches (and what fleet
  counts and the varlink read model draw on) — only the console's own
  *listing* of it went away, folded into the tabs it used to enumerate. A
  new terminal opens in the *selected* environment when that environment
  has a container, and in the workspace's own context otherwise: a clone
  with no container resolves to the host, and a shell there would claim
  an environment while showing the user's files. Honest limit, stated
  plainly: a process the agent spawns without a terminal is not
  observable — visibility is by convention (the adapter prefers client
  terminals when offered), not by ptrace. After relocation that
  convention covers nearly everything the agent runs.
- The git filters earn their keep here: the Dirty view over an agent's
  clone is a live review-in-progress of work not yet published.

## Git topology: mediated publish

**No container ever holds write access to git it does not own.** The
sharp edge in any "local GitHub" design is shared writable git: a
container that can write another repo's `.git` can plant hooks the
user's host-side git later executes — a host-boundary crossing — or
corrupt refs other environments depend on. So all inter-repo git flows
run **host-side, in the IDE, via libgit2** (which executes no hooks),
between two repos only the IDE can see as a pair:

- **Publish** (agent → user): the agent commits in its clone, then calls
  the `publish` MCP tool. The IDE fetches that branch from the env clone
  into the main checkout at the environment's **branch of record**.
  Explicit handoff, no shared mounts, nothing polled. With Personal's
  checkout in a VM (2026-09-23), that checkout is where the branch of
  record LIVES, since the coordinator reviews and merges there: the
  publish syncs Personal's branches home first, is measured and computed
  on this host as before, and its result is written into Personal's
  checkout before the tool answers; the sync then carries it to the
  folder like any other of that checkout's branches (David: "Publishing
  should go directly to the VM personal branch, not the local copy").
  The environment's own branch is read from its checkout's HEAD, never
  from the refs-only peer's, whose HEAD is parked on `taste-peer`.
- **Refresh** (user → agent): an `update_from_main` tool (and fleet-view
  action) fetches the main checkout's branches into the env clone's
  remote-tracking refs; the agent rebases inside its own world.
- **Personal's branches, kept** (user → environment, 2026-10-04): every
  other environment's checkout has a remote named `personal` holding
  Personal's branches as the folder last fetched them, pushed in by the
  IDE whenever they move — after each of Personal's syncs, at placement,
  and after the environment's own sync for one whose VM was down
  (`crate::peer::share_personal`, `EnvironmentRegistry::share_personal`).
  The branch an environment starts on is Personal's, and it tracks
  `personal/<branch>` unless an upstream was set there, so a plain `git
  pull` takes what was committed in Personal (David: "When I commit
  something to my personal env, I'd like to be able to easily pull it into
  a secondary/agent env with a simple pull"). The checkout can reach
  nothing to fetch from, so the remote is the checkout itself (`url =
  .`), its fetch mapping `refs/remotes/personal/*` onto themselves:
  `git status` counts against Personal before anything is fetched. Where
  `update_from_main` is asked for and lands in `origin/*`, this is
  automatic and lands in `personal/*`.
- Inside a container, the clone's `origin` points at a host path that is
  not mounted; fetch/push from inside simply fail. The existing
  `agent_git_config` push-blocks stay as defense-in-depth.

### Strictly one branch per environment

**An environment has exactly one branch, `agents/<env>`, and nothing
chooses its name.** It is derived from the environment id
(`taste_git::env_branch`), created by the first publish, and moved by
every publish after that. `publish` takes no topic, because there is no
topic to take.

The reason is that **the environment is the unit of review.** An
environment is already one clone, one container, one agent session and one
merge target; letting it publish N topic branches means the thing the user
reviews is not the thing they stop, and the thing they merge is not the
thing they destroy. With one branch those are the same object, which is
what makes the whole review lifecycle below expressible at all: "this
environment is done" is a statement about a branch, a container and a
conversation at once.

Consequences worth stating:

- Publishing twice moves one ref. There is no accumulation to garbage
  collect, and no per-environment list for a view to render.
- `update_from_main` still carries `agents/*` down into every clone, so
  an environment integrating N others' work — an integration issue the
  coordinator files and starts — merges N branches and publishes the
  result as *its own* branch of record.
- The mediation itself is untouched: host-side libgit2, no hooks, no
  working tree moved on either side, fast-forward by default with force
  gated on the user.
- **Review is fast-forward only, in both directions.** The user merges
  an environment's branch by moving their ref onto it
  (`GitWorkspace::fast_forward_branch`), never by a merge commit: history
  stays linear, and what was reviewed is exactly what lands. So
  `publish { ready: true }` is refused, before anything is published or
  flagged, unless the branch already contains every commit on the user's
  checked-out branch (`GitWorkspace::publish_readiness`, asked in the
  clone against the tip the hub holds). The refusal names how far behind
  the branch is — or that the clone has not fetched the target's tip at
  all — and says what to do: `update_from_main`, rebase onto
  `origin/<target>`, rerun the gate, publish again. A checkpoint
  (`ready: false`) is not gated, because an environment mid-work is
  behind main most of the time. On the merge side the review row says
  "N behind — not a fast-forward", its Merge button is disabled with the
  same sentence, and a merge attempted anyway writes nothing (David,
  2026-09-16: "pulling in good work from a subagent can only FF").
  `merge_branch`, which records a merge commit when it must, stays for
  callers that want that shape; the review flow no longer does.

  The coordinator merges by the same rule, through `review_merge`: the
  same `fast_forward_branch` in the user's checkout, refused with nothing
  changed when the branch is behind (its `next` sends the worker to
  rebase and publish again) and refused while the checkout is not on the
  user's branch. It once merged with git in its shell instead, checking
  each environment's branch out in Personal to try it — which the
  user's folder follows — and recording `Merge branch 'agents/…'` when
  the user's branch had moved (2026-10-24). So its brief says to merge
  only with `review_merge` and never to check another branch out there,
  agent-run git carries `merge.ff=only` (`taste_core::policy::
  agent_git_config`), and the user's branch (`issue_target_branch`) is
  the default branch while the checkout is borrowed: an `agents/…`
  branch or a detached HEAD is never the target of a publish or a merge.

  The two fast-forward rules meet at one point, and it is settled in the
  rule's favour. An environment that checkpoints, falls behind, and
  rebases has rewritten history the user could already see — the
  checkpoint — and the publish rule would ask the user to approve the
  overwrite. But the rebase is what the readiness refusal demanded, so
  the question was answered when the rule was set: a `ready: true`
  publish whose old tip was behind the target, whose new tip is a
  fast-forward of it, and whose change is identical against each tip's
  own merge base (by patch id) moves the branch of record on its own
  (`GitWorkspace::rebased_publish`; the result says
  `rebased_onto_target: true`). The shape is tight on purpose. A rebase
  that also resolved a conflict or edited anything fails the content
  check and asks; a checkpoint that rewrites history asks, whatever it
  contains; a rewrite whose old tip already had the target was never
  the gate's doing and asks. Nothing the user can see is overwritten
  without their yes except the one overwrite they asked for by rule
  (David, 2026-09-16: "You should definitely allow envs to publish w/
  force push for this scenario").

**`agents/<env>/<topic>` is a dead generation.** Alpha rules: nothing
migrates it. A publish blocked by a leftover topic branch — git cannot
hold both a ref and a directory of the same name — says exactly that and
names the branches to delete, and `review_list` reports whatever is left
under `dead_generation_branches`, attributed to nobody.

**Push to GitHub stays user-only and host-side**, exactly as today. The
issues ref (below) rides along on that push; agent branches do not,
unless the user merges them first — publishing to the world remains a
deliberate human act.

`taste-git` grows the plumbing this needs (all parameterized, no
singleton state): remote management, fetch-from-local-path with explicit
refspecs, arbitrary-ref read/write (`refs/taste/*`), commit-to-ref
without touching HEAD, branch enumeration by prefix, and a push that can
carry an extra refspec.

## The review lifecycle: environments, not an inbox

**This replaces the review inbox.** The inbox was a list of published
branches; review is now a state each environment is in, and the list is
the fleet you already have. The arc:

```text
Working ──ready──▶ FlaggedForReview ──▶ Merged ──┐
   ▲                     │                       ├──▶ destroyable
   └───── back to work ──┘             Rejected ──┘
```

**Flagging is a sentence the agent says, not a side effect of
publishing.** `publish` is a checkpoint: it moves the branch and changes
nothing else. `publish { ready: true }` is the submission — it flags the
environment and **stops its container**. The two are separate because an
agent checkpoints far more often than it finishes, and a publish that
always flagged would stop environments mid-thought.

**Flagging stops the container, to save the machine.** A flagged
environment is waiting on a person and running nothing; so is a merged or
rejected one. The stop is the ordinary `Supervisor::stop`, not a second
kind of stopped-ness, and revival is the ordinary start — the row's Start
action, `devcontainer_reload`, or **sending a message to its chat**.
Nothing restarts an environment on the IDE's own initiative: a review
state is never a reason to spend the user's machine.

**The stop waits for the agent's turn, and a message is back to work.**
The container goes once the turn that flagged it is over, plus a
three-second beat (`REVIEW_STOP_GRACE`, bounded by `REVIEW_TURN_WAIT`):
it went three seconds after the `publish` itself, which cut an agent off
in the middle of the summary it wrote after it. A prompt to a flagged
environment's agent — the coordinator's `chat_send` or the user's own —
puts it back to `Working` (`ReviewBoard::reopen`), the arrow above, and
the stop is asked of the state as it stands then, so a prompt in the beat
keeps the container. Until 2026-10-25 nothing took that arrow: an
environment the coordinator sent back to rebase stayed flagged through
the rebase, its second ready publish was "already flagged", and the
coordinator, woken only by a change of state, never heard of it. A ready
publish that moves a branch already flagged is announced again for the
same reason, whoever started it. And `chat_status` says a chat its review
stopped is stopped on purpose, with review_merge as the next step, where
it said "needs a person".

That third way in is a gesture, not a mechanism. A flagged environment's
conversation is still there to read, and typing into it used to go
nowhere useful — the agent spawned into the outside-confined fallback
against an environment with no exec target, and the container stayed
down. Now the composer carries a line saying what a send will do
("calm-1 is stopped — sending will start it"), and the send calls the
same `Supervisor::reload` the other two do. The message is not dropped
and not raced: it goes into the transcript at once, wearing the
composer's existing queued badge, and is handed over when the
environment has an exec target — so it reaches an agent living beside
the files rather than the topology the container is about to replace.

**Until that send, nothing spawns the agent.** The agent dies with the
container, and its chat used to treat that like a crash: it reconnected,
and with no container to go into it spawned outside one, which a host
with no `npx` refuses — so a review flag's stop was answered with two
refused launches and a note about a container "started when it is
started", under the line saying a send would start it (2026-11-15). An
issue environment's chat whose container stopped — not rebuilt, not moved
— now parks instead (`chat::parked_by_stop`), its conversation armed for
whatever starts the environment, and every later spawn a settled state or
a reconnect would make is parked the same way while the environment is
stopped (`chat::parks_spawn`). Its note is one line saying why and what a
send does: "flagged for review, so its container stopped; sending a
message starts it again" (or merged, rejected, or plainly stopped,
`chat::stopped_note`). The primary is exempt, as the container gate
exempts it: its chat is the coordinator.

It goes in **again** if it has to. This is the one send that builds its
card before spawning the agent — every other calls `activate` first and
builds the card afterwards — and spawning into a persisted session
replays that session's history, which `ensure_client` renders by
clearing the transcript first (three reconnects used to show "Hi,
Claude." three times). A prompt that has not been sent yet cannot be in
the history being replayed, so the clear took the user's own message off
screen and the agent then answered a question with no visible asker
(David, 2026-09-08: "it seemed to get the message, but it's not in the
chat"). `flush_revive_queue` checks whether the card is still the
transcript's and rebuilds it at the bottom if not, which is where the
thing about to be sent belongs.
`chat::revive_wanted` is the gate, and `ChatPane::send` is its only
caller passing `user_initiated: true`, so "who started this container"
stays answerable. (The stop is deferred by a beat, because the agent that
asked for it lives in the container being stopped and its answer has to
get out first.)

**That queue is not the composer's — it is the chat's.** Anything the
IDE accepts on somebody's behalf goes on it, and comes off it when this
chat has an agent to hand it to: a typed send into a stopped
environment, an orchestrator's `chat_send` into a chat whose container is
still coming up, and a prompt orphaned by a process that died holding it.
The rule is one sentence — **a prompt the IDE accepted is never dropped**
— and `chat::delivery` is where it is decided (`Send`, `Hold`, `Refuse`),
`chat::flush_wanted` where the hold ends. Holding starts *nothing*: it
waits on something already on its way, which is what keeps `chat_send`
outside the environment cap (a send from an orchestrator still cannot
spend a slot). A chat with nothing coming refuses instead, because a
prompt held for an agent nobody is bringing up reads as dispatched and
never runs, which is the same failure wearing a nicer answer.

What it cost to learn: `submit_prompt` — every prompt that does not come
from the composer — refused outright when the agent was not live, and
outside the user's own environment "not live yet" is the *normal* state
of a chat `issue_start` has just made, because the agent is deliberately
held back for its container. So the first prompt of a start was dropped
and the caller handed a refusal, nine starts out of nine, while
`issue_start`'s own description promised the opposite ("the first prompt
is queued while the container comes up"). The result looked worse than a
failed start: an issue claimed, an environment running, a slot spent
against a cap of six, and nothing happening inside it (i-0011).

Three seams had to hold for the prompt to survive, and each was open.
The hold itself, above. Then the **orphan**: a prompt already handed to a
process that then dies takes that process's fate, and a typed one goes
back to the composer — but one nobody typed has no box to go back to and
simply evaporated. It goes back on the queue now (`chat::Unfinished`).
Only ever a prompt whose turn never ended — a finished one has left
`pending_prompts` — so what can be repeated is a turn that had started
and did not get through, which the resumed session's replay shows beside
it. A brief restated after a crash is a cost; a brief that never arrived
is the bug. A *refusal* is the one death that does not requeue: the agent
is up and has said no, and handing it straight back would be a loop.
Then the **retry**: a chat whose agent died before its first `Ready` has
no session id, and `schedule_reconnect` read that as "the user ended this
conversation" and stayed quiet forever. It now asks whether anything is
*owed* — a held prompt, or somebody waiting on the first `Ready` — and a
disconnect with a promise outstanding reconnects on a fresh session
(`chat::reconnect_wanted`). The queue drains at both ends of the wait:
the environment settling, and the session reaching `Ready`.

`chat_status` carries `held_prompts` for the same reason the tools say
anything: a chat holding its brief has no process, so it reads
`disconnected`, and "a chat that stays here needs a person" is precisely
the wrong instruction for one that is merely waiting for podman. The
count is what tells an orchestrator not to re-send.

**Merged and Rejected mean destroyable with nothing to warn about.** The
destroy warning exists for work nobody else has a copy of; once the user
has looked at an environment's branch and ruled on it, its leftovers are
what they already decided against. Suppressing the warning there is what
keeps the warning meaningful everywhere else. This is how a fleet drains
instead of accumulating.

**Merged is a record, never a latch.** Whether the work is actually *in*
the target is `taste_git::Mergedness`, asked fresh: the environment's
branch tip reachable from the merge target, `ahead == 0`. A force-moved
target un-merges the work and the fact says so. That is one function with
two callers — the review state and the issue close gate — because two
implementations of `ahead == 0` means one of them is eventually wrong.

**The flag is persisted with the environment** (`EnvironmentEntry.review`,
state v6 — old files are discarded with a notice, per alpha rules) and
read through `taste_core::ReviewBoard`, a handle on the workspace. An IDE
that forgot which environments were waiting would restart every container
it had stopped to save the user resources.

## The auth proxy (prerequisite for relocation)

Relocating the agent into its environment's devcontainer puts it beside
repo-supplied build code. The one thing it holds that repo code must
never read is its Anthropic token — so before any relocation, the token
moves to the IDE:

- The IDE runs a loopback HTTP proxy (rustls; no openssl inside
  Flatpak). Agent environments get `ANTHROPIC_BASE_URL` pointing at it
  and a **per-environment placeholder token**; the proxy swaps in the
  real Authorization header on the way out and streams SSE responses
  without buffering.
- The placeholder doubles as identity: the proxy knows which environment
  is spending, giving attribution and per-environment revocation for
  free.
- **Both halves use documented mechanisms, deliberately.**
  `ANTHROPIC_BASE_URL` is Anthropic's own way to "route requests through
  a custom API endpoint", and `ANTHROPIC_AUTH_TOKEN` is documented for
  "routing through an LLM gateway or proxy that authenticates with
  bearer tokens". The IDE is that gateway. Nothing here depends on an
  adapter internal, so nothing here breaks when one changes.
- **The credential is one the user provisioned to the IDE**, and the IDE
  reads no other program's credential storage. Two intended surfaces:
  a Console API key (`ANTHROPIC_API_KEY`, no expiry), or the one-year
  OAuth token from `claude setup-token`, which prints to the terminal
  and is saved nowhere — so pasting it into the IDE *is* the sign-in.
  Either is held in IDE state, in **this project's** state directory:
  `$XDG_STATE_HOME/taste-ide/workspaces/<name>-<hash of the root>/anthropic.json`,
  beside the workspace's own state file and named the same way
  (`taste_core::state::workspace_state_dir`):

  ```json
  {"kind": "oauth_token", "token": "…", "expires_at_ms": 1788250887800,
   "label": "work"}
  ```

  `kind` is `oauth_token` or `api_key`; `expires_at_ms` is optional
  because `setup-token` prints no expiry metadata; `label` is optional and
  is what the chat header and the Utilization tab call this identity.
- **The label is where the identity becomes visible**, beside the spend it
  pays for. It **replaces** "Plan" in the chat header's caption slot
  rather than joining it — that slot holds one caption, and its three
  states are the three true answers to "whose pool is this": the
  account's ("Plan"), a named account of yours ("work"), and not the
  account at all ("Custom"). "Plan · work" was tried and measured: at
  1440x900 with the divider where it sits by default the chat pane is
  about 410 wide, which is not two captions wide. The Utilization tab's
  Subscription section carries the same fact at full length, leading with
  an Account row that names it and says credentials are the project's.
- With **no** label the header keeps saying "Plan" — it does not fall back
  to the credential's kind. "API key" is a fact about which header carries
  the token and not about whose account it is, so it would answer a
  question nobody asked. The label exists to tell two identities apart,
  and a user with one has nothing to tell apart. The caption is the one
  ellipsizing thing on that row, so a long label is cut before either
  gauge is, and the whole of it is in the gauge's tooltip.
- **The credential is the project's, and there is no fallback.**
  Authenticating one project must not authenticate another — work
  projects use work agent APIs, personal ones a personal account, on one
  machine, with nothing to remember (David, 2026-09-16: "I don't want to
  auth my personal projects to certain work agent APIs, for example").
  Resolution is the aimed path (`TASTE_ANTHROPIC_CREDENTIALS`), then
  either documented environment variable, then **this project's file**,
  then nothing: no machine-wide file is consulted anywhere, and a project
  with no credential refuses its first request naming the provisioning
  step. That absence is the feature — a machine-wide default is precisely
  the mechanism that would let a work key into a personal project.

  Two consequences worth stating. The same repository cloned at two paths
  is **two scopes**, each provisioned on its own, because the key is the
  root's path and not its name. And an environment's clone inherits the
  project's credential with no file of its own: the clone's proxy is the
  workspace's proxy, and the clone only ever sees a placeholder.

  Project-scoped means *keyed by* the checkout's root, never *inside* it.
  Nothing is written into the working copy, hidden or otherwise, so
  nothing can be committed (David: "I don't want it actually in the
  working copy, even as a hidden file, because it risks getting
  committed"). The three files the proxy reads — the credential, the
  custom model, and the account's model listing — are all keyed this way,
  the listing because it is a cache of what *that account* can run.
- **An existing machine-wide file is never read, not even to offer it.**
  A `$XDG_STATE_HOME/taste-ide/anthropic.json` from before this scope
  existed is left where it is, and nothing in the IDE looks at it. The
  first version of this scope offered it once, in a toast with a button
  that copied it into the project; that offer was removed (David,
  2026-09-16: "Never offer to import system credentials into a project.
  Always require project-level creds"). A credential reaching a project
  because it was on the machine is the leak the scope closes, whether it
  gets there by default or by a click, and a project is provisioned with
  a file of its own or it is unprovisioned — the first turn's refusal
  names the file to write.
- **There is no OAuth refresh, by construction.** A year-long token and
  a non-expiring key both outlive any session, so the problem dissolves
  instead of being solved: no token endpoint, no client id, no refresh
  grant. A known expiry is refused with an error naming the fix, and an
  upstream 401 drops the cache so a re-provision lands without an IDE
  restart.
- **Provisioning is the settings shade's.** A plain Claude Code chat's
  Settings carry an **Anthropic account** group: the token, which kind it
  is (a `claude setup-token` token or a Console API key), and an optional
  name for the identity. **Get a token in a console tab** runs the agent's
  own `claude setup-token` in the auth terminal — the same tab and
  confinement as a sign-in, because that is where the CLI's browser bridge
  works (`AgentSpec::token`, registry.rs). The token it prints is taken
  up by the IDE when the tab ends (`CommandTabExited` carries the tab's
  last screenful; `find_setup_token`, chat.rs): the row is filled, and
  the save-and-test below runs on its own, so signing in IS provisioning
  and nothing has to be copied across (David, 2026-09-16: "Claude web
  returned me to a page expecting that the token was already filled in").
  Pasting a token by hand still works. The command is Claude Code's OWN
  package,
  pinned beside the adapter: the adapter runs on the Agent SDK, which
  bundles no `claude` command, so running `claude` out of the adapter's
  tree was "command not found". **Save and test connection** writes this
  project's file, mode 600, and nothing else ever does
  (`taste_authproxy::credentials::store`; a blank token keeps the one on
  file, so renaming the identity does not ask for it again). The proxy
  then reads the file at once, so the header names the identity, and asks
  the Models API with it (`Handle::probe_account`): the line under the
  rows says how long the API took, how many models the credential can
  run, and which is the top tier — or that the API refused, in which case
  the token is stored all the same and turns will fail the same way. That
  read is the listing every Claude Code picker follows, so a passing test
  puts the top tier in the pickers through the respawn described under
  the picker row above — no turn and no restart needed.
  Until a project is provisioned, the first turn of each of its Claude
  Code chats is refused by the proxy AND said in that chat as a note
  pointing at the group, once per chat rather than once per retry
  (David, 2026-09-16: "It's not properly re-authing to Claude Code" — the
  refusal had been a log line and a file to write by hand). The file is
  still a file, and writing it by hand still works:

  ```sh
  state="${XDG_STATE_HOME:-$HOME/.local/state}/taste-ide/workspaces"
  dir="$state/$(basename "$(ls "$state"/<folder-name>-*.json)" .json)"
  mkdir -p "$dir" && cat > "$dir/anthropic.json" <<'EOF'
  {"kind": "oauth_token", "token": "…", "label": "work"}
  EOF
  chmod 600 "$dir/anthropic.json"
  ```

### A custom model, as the proxy's second upstream

A Claude Code (Custom) chat starts in **Accept edits**, not Auto. Auto
mode asks a second model to judge every tool call, and on the custom
route that second model is the same small local server the turn runs on,
prefilling a prompt it has never seen for every Write and Bash; the
reviewer's own timeout gave up, and the agent reported "the environment
doesn't allow shell execution" (2026-09-16). Accept edits lets edits
through and asks the user about commands, with no second model in the
loop. The Permissions row keeps the user's own choice per chat, and says
under itself why Auto costs what it costs here.

A silent custom stream is not ended by the idle window alone. A local
model prefilling a long prompt — auto mode's permission reviewer sends a
second, different prompt for every tool call, which no prompt cache
covers — is silent for longer than the window and is not gone, while a
machine that went to sleep is. When the window fires on the custom
route the proxy asks the server's own `/health`; any answer means busy,
and the stream waits another window, up to half an hour; no answer means
gone, and the stream ends with the `error` event as before (David,
2026-09-16: "The second call is failing, though. It should properly use
the local model"). The account's route keeps the plain window: the API
does not go to sleep.

A llama.cpp server behind the custom endpoint speaks the Anthropic
Messages API, so a custom model is not a new integration: it is a
different *upstream* for the one hop the IDE already owns. The agent, the
permission cards, and the transcript are unchanged, and the containers
still reach nothing on the LAN — only the host-side proxy dials it, which
is the boundary this codebase defends.

- **Two agents, one adapter.** The custom model is offered where agents
  are offered: **Claude Code (Custom)** is a second entry in the agent
  registry (`taste_acp::registry`, id `claude-code-custom`), the same
  pinned adapter with the same home, differing in one field —
  `AgentSpec::upstream`. Its spawn mints a placeholder for the custom
  upstream (`Handle::issue_placeholder_for`) instead of the API, and the
  proxy reads the route off the placeholder per request. So which host a
  chat spends on is decided by which agent it was opened as, holds for
  the chat's life, and is per **chat** rather than per environment: one
  environment can hold a plain Claude Code chat and a custom one at
  once, which is the mix this exists for. `taste_authproxy::Route::Anthropic`
  is the default: the custom endpoint is reached because a placeholder was
  minted for it, never because something was absent.

  It used to be a row in the model drop-down that flipped a
  per-environment route. That made the custom model look like a model of
  Claude Code's when it is a different place for Claude Code to send its
  requests, tangled the drop-down's remembered value with a value no agent
  advertised, and could not put two chats of one environment on two hosts.
- **The credential follows the route**, so neither key is ever sent to the
  other host — one decision in one place rather than two branches that
  have to agree. A route with nothing behind it **fails the request** and
  does not fall back to the API: a chat deliberately put on the user's own
  hardware must not quietly spend their subscription because a file went
  missing.
- **The setting is IDE state**, beside the Anthropic credential and scoped
  the same way, at `custom-model.json` in this project's state directory
— never the checkout, never an environment variable the agent sees. The
user configures it from a Claude Code (Custom) chat's Settings, where a
Custom model group of rows — endpoint, key header, key, model name,
context window, Save and test connection — is shown on that variant only,
filled from what is on file, the key included, or with the README's own
defaults when nothing is (a key left blank keeps the stored one);
saving writes the file `0600`, refreshes the proxy without restarting the
IDE, the proxy, or an agent session, and then sends the server one short
`/v1/messages` request through the proxy's own client
(`Handle::probe_custom`), so a wrong host or key surfaces under the rows
rather than in an agent's turn — the placeholders live sessions hold were minted for the custom
upstream, whatever is behind it. It holds a key, and an agent that could
write it could aim the IDE's own requests at a host of its choosing. Per project for the same reason the credential
is: the endpoint is a thing they chose for this
work, and a project with none does not inherit another's.

  ```json
  {
    "base_url": "http://tower.lan:9931",
    "kind": "api_key",
    "token": "…",
    "model": "gpt-oss-20b",
    "label": "gpt-oss-20b",
    "context_tokens": 65536
  }
  ```

  `kind` is which header carries the key — `api_key` for `x-api-key`,
  `bearer` for `Authorization: Bearer` — and it is the user's to say
  rather than the IDE's to sniff, because `llama-server --api-key` is one
  flag whose accepted header has moved across releases and trying both in
  turn means sending the key to a server that already refused it.
  `model`, `label`, and `context_tokens` are optional: the first two are
  what the settings row calls this thing, and the third is the
  server's `-c`, so the context gauge measures against the window that
  actually exists rather than assuming Anthropic's 200k. The file is
  re-read whenever it changes, exactly as the credential file is, so a
  moved server or a rotated key lands on the next request.
- **The custom endpoint's stream is put in the documented block order on
  the way through** (`taste_authproxy::sse`). Anthropic stops one content
  block before it starts the next; `llama-server` leaves the thinking
  block open under the text block and closes it last, and that order made
  the ACP adapter — which dedupes Claude Code's per-block consolidated
  messages against the deltas it already forwarded, resetting after each
  — forward every reply that had a thought in front of it twice. The
  proxy is the one hop the IDE owns and the format is documented, so it
  emits the open block's stop before the next block's start and drops
  what the server sends for that block afterwards (an empty signature, a
  second stop). The API's own stream is never touched: it is already in
  order, and a transform on those bytes is a risk with nothing to buy.
- **A stream that falls silent is ended, not waited out.** A machine
  running a custom model goes to sleep mid-answer and TCP holds the
  connection open indefinitely; left alone, the agent waits out its own
  ten-minute timeout with "Working…" on screen (David, 2026-09-16: "You
  should handle the API going away without hanging on Working"). The
  proxy watches every streaming response for silence and, after ninety
  seconds without a byte — long past any gap a live stream has, since
  the API pings every few seconds and a custom endpoint streams each
  token — ends it with the Messages API's own `error` event naming the
  silence, so the agent's client raises a readable failure
  (`taste_authproxy::proxy::STREAM_IDLE_TIMEOUT`). Both routes, because
  the API can go away too. Meanwhile the chat's working line says how
  long the session has been quiet from twenty seconds on, and names Stop
  after a minute, which covers the silences the proxy cannot see.
- **A network that is gone holds the turn rather than ending it.** A
  request whose connection to the upstream fails — no network, or a
  captive portal waiting for a sign-in — is held, and the chat told on
  one row (naming the portal when the desktop's network monitor has seen
  one, `taste_core::network::Reach`), while the proxy asks the upstream
  every three seconds with its certificate checked, since a portal takes
  the connection itself. When it answers, the held request is answered
  with a 503 the agent retries at once, and that retry goes through;
  requests sent meanwhile wait unsent and then go as usual. After nine
  minutes, under Claude Code's ten-minute request timeout, it fails with
  how long it waited (`taste_authproxy::proxy::OUTAGE_HOLD`). The agent's
  own ten retries were spent in a minute or two, which ended the turn on
  a 502 behind a portal (David, 2026-11-15: "This isn't resilient to
  captive portals").
- **A sleeping machine is woken, not reported unreachable.** Before a
  request goes to the custom endpoint the proxy checks that something is
  listening; if nothing is, it sends a Wake-on-LAN packet to the machine
  and waits up to a minute for it to come up, then sends the request
  (`taste_authproxy::wake`). Nothing is configured: the machine's
  hardware address is read off the kernel's neighbour table — over
  netlink, both families in one dump, since IPv6's Neighbor Discovery
  entries have no `/proc` file the way ARP's do — the first time the
  server answers from the LAN, kept beside the custom-model
  file as `custom-model-wake.json`, and re-learned daily. Every step is
  said where the user is — a note in the chat whose turn it is
  (`Event::ChatNotice`), or the connection test's own verdict: not
  answering, wake-up sent to which address, answered after how long,
  still asleep, or cannot be woken yet because the address has not been
  learned (David, 2026-09-16: "Just do it and provide transparency").
  The check goes before the request because a request body is a stream
  that cannot be sent twice. The packet goes out as a broadcast for an
  IPv4 neighbour and as all-nodes multicast on the neighbour's own
  interface for an IPv6 one; the machine's firmware and NIC have to
  allow wake from a magic packet.
- **Spend is still the environment's; quota is not harvested.** A turn on
  the custom endpoint costs no money and no allowance, but the
  question the counters answer is who drew and how much, and an
  environment that spent its afternoon on the free rung is worth being
  able to see. The account's rate-limit headers are a different matter:
  a custom endpoint's response says nothing about the subscription, and
  reading a turn it served as proof that a closed Anthropic window had
  reopened would be a gauge lying about a pool the request never touched.
- **The chat header says which upstream a session is on.** On Claude Code
  (Custom) the identity at the row's start says so by name, and the
  account's "Plan" gauge is not dimmed or zeroed — it is **hidden**, with
  nothing in its place, because there is no subscription figure to report
  for a conversation that is not drawing on one and the name beside the
  slot has already said why. The context gauge stays: that one is this
  conversation's, and it is measured against the custom endpoint's own
  window when the file names it. The variant shows no model drop-down —
  the server serves what it loaded whatever the request names, so the one
  choice there is to make is the server's configuration, and that is what
  the shade shows.
- Gemini/Copilot: the proxy is per-provider machinery, and until theirs
  exists those agents carry their own credentials — in the agent home
  volume (`~/.gemini`, `~/.copilot`), which is on the agent's side of the
  boundary in both topologies. They **relocate like Claude Code does**:
  the gate asks whether the environment has somewhere to be, not which
  agent is asking, and every container that can host an agent has node —
  the IDE's own, mounted in, or the image's — so each is launched as its
  pinned npm package (`npx -y <pkg>@<version>`)
  rather than as a bare command the container was never going to have.
  What they lack is the proxy's half — spend accounting and a placeholder
  in place of a credential — and that is the difference to say out loud.

### A model on a cloud VM: GLM-5.3 on GCP, as the proxy's third upstream (planned)

**Planned, 2026-10-01; nothing of it is built.** The research behind every
choice below, with its commands and sources, is
`docs/spikes/glm-on-gcp.md`; this section is what the IDE commits to.

A third place for Claude Code to send its requests: GLM-5.3, run on a
machine the IDE provisions in the user's own GCP project, started when a
chat needs it and stopped when nothing does. What was asked for, ranked
the way David ranked it (2026-10-01): **capability first** ("I don't want
any compromise on the model's capabilities … Capability is more important
than speed"), **cost managed**, **no capacity games** ("I really don't
care about token speed as long as cost is managed. Capability comes
first, and I'd rather no[t] play capacity games"), and a machine that
**only the IDE can reach and that reaches nothing itself** ("I don't
entirely trust GLM-5.3, so I want the VM sandboxed for egress. I only
want my IDE client to be able to access it").

- **What runs: the model as trained, on whatever is cheapest per task.**
  GLM-5.3 itself — not GLM-5.3-Flash, not a 4-bit quant — as unsloth's
  Q8_0 GGUF, pinned by commit and per-shard digest, on llama.cpp at or
  after its GLM indexer support (#25407, 2026-07-24), so the model's
  DeepSeek Sparse Attention runs as it was trained rather than densely.
  That last clause is checked, not assumed: llama.cpp treats the indexer
  tensors as optional and runs a GGUF without them densely and silently,
  so the pin is verified to carry them (`build-aux/gguf-tensors.py`)
  every time it moves, and the bake-off reads the server's own load log.
  The machine is on-demand, never Spot, and is chosen by **measured cost
  per task** among `c4-highmem-192`, `c4d-highmem-192`, and
  `g4-standard-192`: billing is hourly, so a slow machine is not a cheap
  one, and dollars per hour ranks them wrongly. Rejected, each for the
  requirement it fails: 8× H200 running the official FP8 (no on-demand
  capacity at all — Spot, a two-hour queue, or a reservation that bills
  around the clock), GLM-5.2 on Vertex (faithful and managed, but a
  measured gap where this work lives: 4.6 against 28.3 on
  Terminal-Bench 3.0, 24.4 against 54.4 on ExploitBench), and anything
  smaller than Q8_0.
- **One agent option, a third route.** "Claude Code (GLM-5.3)", id
  `claude-code-glm`, is a third entry in the agent registry: the same
  pinned adapter and home as the other two, differing in
  `AgentSpec::upstream`, which is `Route::Cloud`. Everything "Two agents,
  one adapter" says above holds for three: the route is per chat, decided
  by which agent the chat was opened as, and a route with nothing behind
  it fails the request rather than falling back to the account. Like the
  custom variant it starts in Accept edits, for the same reason and more
  so — auto mode's reviewer would be the same slow model, prefilling a
  fresh prompt for every tool call — shows no model drop-down, measures
  its context gauge against the server's own window, and hides the Plan
  gauge. Unlike it, the header's slot is not empty: it says **this
  month's spend against the cap** ("$41 of $300"), because on this route
  the bill is the thing to watch.
- **The upstream is the IDE's to manage, so there is no endpoint to
  type.** `custom-model.json` holds an address the user writes. Here the
  upstream is a loopback port the IDE's own IAP tunnel listens on, opened
  when the VM is ready, and the key llama-server checks is minted by the
  IDE at every start. What the user provides is a GCP project, a sign-in,
  and the few choices in `cloud-model.json` — the project, the zone, and
  the monthly cap — kept in this project's state directory, never the
  checkout, for the reason the custom model's file gives: an agent that
  could write them could aim the IDE's own requests, and its own GCP spend,
  wherever it liked.
- **gcloud, the IDE's own, signed in per project** (David, 2026-10-03:
  "Let's go with gcloud, but don't make me install it to the base
  system"). The IDE talks to GCP the way the tools around it do —
  SkyPilot, DevPod's GCP provider, and Google's own Cloud Workstations all
  use the gcloud CLI and its sign-in (docs/spikes/glm-on-gcp.md → "What
  other projects do") — with three differences this project's rules
  require:
  - **It is not installed on the host.** Google's Linux archive is
    self-contained (it bundles its own Python), so the IDE fetches it,
    pinned by version and SHA-256, into `$XDG_DATA_HOME/taste-ide/gcloud/`
    and runs it from there, inside its own sandbox — a pinned artifact
    fetched once and checked, exactly as the VM guest image is
    (`taste_models::fetch_pinned`). Nothing is layered onto the base
    system and nothing needs root.
  - **Its credentials are this project's.** Every invocation sets
    `CLOUDSDK_CONFIG` to `gcloud/` in the workspace's state directory and
    strips `GOOGLE_APPLICATION_CREDENTIALS` and every inherited
    `CLOUDSDK_*` variable, so the user signs in once per project and
    nothing reads `~/.config/gcloud` or any machine-wide login (David,
    2026-09-16: "Always require project-level creds").
  - **What it does is least privilege.** The IDE's calls run as a keyless
    service account, `taste-ide@<project>`, that holds only the custom
    role of exactly the calls the IDE makes; the user's sign-in is used to
    impersonate it (`auth/impersonate_service_account`) and for the setup,
    and nothing else. Its access tokens are what the IDE's REST client
    sends (`gcloud auth print-access-token`), so the resource plans and
    their tests are unchanged by the choice.

  What this accepts, stated plainly: the sign-in leaves a refresh token on
  disk, in the project's state directory, that carries the user's own
  GCP authority until it is revoked — the risk every tool above accepts,
  and the one a TPM-held identity (built, measured against a software TPM,
  and set aside in favour of this; commits `0822020` through `ee549e2`)
  would have removed. It never reaches an agent: it is IDE state on the
  host, and agents run in VMs.
- **Two machines, and the weights in a bucket rather than on a disk**
  (David, 2026-10-03: "What's the need for the weights on disk, anyway?";
  the spike's "Weights from GCS instead of a disk"). The weights are
  mirrored once into the project's bucket, `taste-weights-<project>`, by a
  **staging VM**: small, on its own network, with egress to port 443 and
  ordinary DNS. It downloads each pinned shard the bucket lacks, checks
  its digest, and uploads it through a resumable upload the IDE signed
  for that object and that digest; then the pinned llama.cpp server
  image, checked by its image ID. It reports through guest attributes and
  powers off, and the IDE deletes it and checks the bucket itself. It
  runs nothing from the weights — a download, a hash, and an upload are
  all it does with them. Nothing standing is a disk: the bucket costs
  ~$15 a month for GLM-5.3 where the disk was $68–158, and a bucket is
  regional where a disk is zonal. The **serving VM** is the one the model
  runs on, on a second network that has:
  - no external address at all, so nothing on the internet can reach it
    and it can reach nothing on the internet;
  - a deny-all egress rule above every allow but the window's, besides;
  - a DNS server policy forwarding every query to an unassigned custom
    address, because the metadata server answers DNS and no firewall
    reaches the metadata server;
  - no Cloud NAT, and Private Google Access only while the window is
    open;
  - no service account, so the metadata server mints it no credentials;
  - no SSH (no rule admits port 22, project keys are blocked, and OS
    Login is off) and no serial console;
  - one ingress rule: IAP's own range, `35.235.240.0/20`, to llama-server's
    port, and nothing else;
  - no disk but its boot disk, the weights being in memory, and Shielded
    VM's secure boot.
- **The window: open to load, shut to serve.** The serving VM pulls the
  weights on every boot, so for that pull alone the IDE opens one way
  out: Private Google Access on its subnet, and an egress rule at
  priority 0, above the deny, to `custom.googleapis.com`
  (199.36.153.8/30) on 443 (`model::window_firewall`). The VM still has
  no credential: it fetches with GET URLs the IDE signed for exactly the
  shards and the image, through IAM's `signBlob`, lasting 45 minutes. It
  dials them by address, its DNS being the black hole, with parallel
  ranged GETs into a tmpfs, and says when it is done; the IDE then
  deletes the rule, turns Private Google Access off, removes the URLs
  from its metadata, and only then tells it the window is shut. The
  guest checks every shard against the digests pinned in its own
  Ignition, so a tampered bucket feeds it nothing, and starts the server
  only once a fresh connection to Google's APIs fails — so nothing from
  the model ever runs while there is a way out, and the IDE's word is
  not taken for it. The order matters because GCP's firewall tracks
  connections and lets an established one outlive a rule change: the
  downloads are over, and their connections gone, before the window
  shuts. A serve that fails anywhere shuts the window on its way out, and
  every serve starts by shutting one an interrupted run left open.

  Why a window rather than standing access to Google's APIs, which would
  be simpler and was weighed (David, 2026-10-03: "I prefer simpler
  methods if we can just bring up the VM with the correct isolation at
  the start"; kept, same day): having no service account means the VM has
  no credential, not that it has no way out. Google's APIs take whatever
  credential a caller brings, so a server subverted by a crafted weights
  file or prompt could carry an attacker's own key, or use a bucket
  anyone may write, and upload the prompts — the user's code — there. No
  firewall rule can say "this project's bucket only"; only VPC Service
  Controls can, and that is an organization-level policy with an
  exception for the IDE's own calls, which is more setup rather than
  less. The window costs about ten seconds a wake.
- **Reached only through IAP, so the model's machine faces nothing**
  (David, 2026-10-02: "My IP changes frequently as I move my laptop
  around"). The IDE runs `gcloud compute start-iap-tunnel` to the serving
  VM's llama-server port, as the impersonated service account, and the
  proxy dials the tunnel's loopback end. Google's Identity-Aware Proxy
  admits the connection only for a principal holding
  `iap.tunnelInstances.accessViaIAP` on the project — which the service
  account does, and the internet does not — so there is no port anyone
  can scan, the laptop's address does not matter, and the VM never has a
  public address to be found at. llama-server still checks the key the IDE
  writes into the instance's metadata before each start, so a firewall
  rule widened by mistake is not an open door. This is the posture
  DevPod's private mode and Cloud Workstations take; the earlier designs
  here — an address allowlist, then mutual TLS on a port open to the world
  — each faced the internet with something, and this faces it with
  nothing.
- **The guest is the pool's guest.** Fedora CoreOS from the same pinned
  stream the local pool boots (`taste_devcontainer::guest`; the stream
  metadata already carries the GCP image ID for the release), configured
  by Ignition through `provision::ignition`'s builder, never
  self-updating (Zincati off — and with no egress it could not anyway).
  Its units pull the weights into a tmpfs through the window, check them,
  load the image and check its ID, wait for the window to shut and prove
  it, run llama-server on the VM's internal address (with `--jinja`, the
  context window the gauge measures against, the key from the metadata,
  and `--load-mode mmap --no-repack`: tmpfs pages are resident, so
  "ready" means loaded, and cannot be evicted, so a repacked copy would
  hold the weights twice — whether Titanium SSD with repacking is the
  better landing for GLM-5.3 is the bake-off's question), publish
  `taste/ready` with the boot id once `/health` answers, and keep the idle
  watchdog. The container is to run rootless, with a read-only root
  filesystem and no capabilities, so a weights file crafted to exploit
  the loader finds no way out and nothing worth taking; **not yet** — the
  smoke test runs it under root's podman, which the window and the
  lockdown still contain, and that is closed before GLM-5.3 is served.
- **Waking is creating.** The custom route's hook is the one this uses:
  before a request goes out, the proxy checks that something is listening,
  and on this route "wake" means create the VM rather than send a magic
  packet — nothing on one outlives its boot, so there is nothing to
  start. In order: check the cap; mint the key; open the window; create;
  wait for the pull; shut the window; wait for `taste/ready`; open the
  IAP tunnel; send. Every
  step is a sentence in the chat whose turn it is (`Event::ChatNotice`), as
  Wake-on-LAN's are — "Starting GLM-5.3 on c4-highmem-192 ($12.51/h); the
  weights take a few minutes to load", "ready after 4m10s", "not
  started: this month's GCP spend is $298 of the $300 cap" — because a turn
  that waits seven minutes in silence is a turn the user abandons. One wake
  at a time per workspace: several chats share one VM, and the second
  waits on the first's start rather than issuing its own. The custom
  route's silence rule applies unchanged: a stream quiet past the idle
  window is held while the server's `/health` answers, which on a CPU
  reading a long prompt it will be for minutes.
- **Stopping, in three layers, so that no one failure leaves it running.**
  The IDE deletes the VM after fifteen minutes with no request in flight —
  it sees every request — and when the window quits. The guest powers
  itself off after the same span, judged from the terminator's own log,
  which is the dead man's switch for an IDE that crashed or a laptop that
  closed. And the instance is created with a maximum run duration and
  DELETE as its termination action, which GCP enforces even against a
  hung guest. The first two never interrupt a turn in flight; the third is the
  backstop and can.
- **The ledger, and the one setting.** What the VM has cost is computed
  from the Compute API's own start and stop timestamps, so a crash loses
  nothing, at the SKU prices the Cloud Billing Catalog API reports, with
  the bucket's standing cost prorated in (`cloud-ledger.json`, IDE state).
  The monthly cap is the one thing on this route that is configuration,
  because it is the user's money: $300 by default, standing costs
  included. At the cap the VM is not started, and the chat says why; a
  session that crosses it finishes its turn and stops. The ledger is an
  estimate of the bill and is labelled as one — the bill is Cloud
  Billing's — and the settings shade recommends a budget alert on the
  billing account, which the IDE does not create, because the federated
  identity is given no billing permissions.
- **Nothing to park.** Parking — deleting a weights disk nobody had used
  for a fortnight — existed because the disk was most of the standing
  cost; the bucket is ~$15 a month, so the weights stay. "Remove from
  GCP" in the shade deletes everything the IDE created for this
  workspace, every resource carrying its label, and nothing else; the
  bucket is the project's, shared by its workspaces, and the setup's
  `--remove` lists it.
- **Setting it up, in the IDE** (David, 2026-10-03: "I do want to be able
  to run setup and, ideally, set up the restricted service account, and
  finally impersonate it, directly in the IDE"). The connection lives in
  the **title bar's cloud** (`syncstatus.rs`), with the folder's sync,
  not in any chat's settings (David, same day: "this GCP connection
  doesn't belong in the chat settings"): one cloud icon whose badge is
  the worse of the two — green when the folder is in step and the
  connection is ready or was never set up, yellow while a pass has
  something to move or the connection is under way or waiting on the
  user, red on a conflict, a sync that failed, or a connection that did —
  and one popover laid out as a GNOME popover menu is, the sync on top and
  the **Google Cloud** section (`cloud_form.rs`) below a separator: the
  project's ID, three actions as flat menu items, and the traffic-light
  verdict. **Sign In with Google…** fetches the pinned gcloud if it is not
  there yet, with its progress on the verdict line, and runs gcloud's
  browser sign-in in a console tab into the project's own config. **Set
  Up Project…** runs `build-aux/gcp-setup.sh` in a console tab with that
  gcloud, as the user: it enables the APIs, creates the custom role and
  the keyless service account, grants the one to the other, and lets the
  user impersonate it — every step repeatable, `--remove` to undo, and
  runnable by hand or in Cloud Shell just the same, since it is the same
  file. **Test Connection** asks Google, *as the service account* — the
  impersonation every later call makes — which of the role's permissions
  it holds (`testIamPermissions`, by name), and says ready or names what
  is missing; it runs on its own after a clean setup, and at launch for a
  project that is signed in, so the badge is an answer rather than a
  guess. The console steps run wrapped, in the IDE's own context and
  never an environment's container, and their command line strips every
  inherited sign-in first, since a tab can only add to its environment.
  The zone, the monthly cap, and the regional vCPU quota join the section
  with the machines.
- **A close shows what it is finishing** (David, 2026-10-03: "On close,
  I'd like the current sync/cloud status to take over the entire window
  to show remaining work before shutdown"). The first close request
  replaces the window's content with the closing page (`closing.rs`): the
  steps the close is waiting on, in the startup page's own checklist rows
  — save the tabs and chats, schedule the VMs to stop, keep Personal's
  uncommitted work, bring the folder up to date — and under them the
  cloud popover's content itself, moved rather than copied, so the
  transfer under way keeps drawing and the connection's verdict stays in
  view. The snapshot and the sync share the twenty seconds the close
  already allowed them, so a VM that does not answer holds the window no
  longer than before; "Close Now" skips what is left, which is safe,
  since the work stays in Personal's checkout and the folder catches up
  at the next launch. When the stopping of the model's VM exists, it is
  one more step on this page.
- **What this protects, and what it does not.** It protects against the
  serving stack — llama.cpp, its GGUF loader, and anything in the weights
  — sending the user's code or prompts anywhere: the machine has no
  address on the internet, no route out, no name resolution, and no
  credentials, and only a principal IAP admits can reach it. It does not
  protect against:
  - **the model's outputs.** They become tool calls in the user's
    environment, and that environment has egress, so a model that wants
    to exfiltrate asks the agent to `curl` something. Phase 5 below closes
    this, and the option is not offered until it has;
  - **a model that writes subtly wrong code.** That is review's job, and
    the acceptance test's for the parts of it that are the engine's
    fault;
  - **Google**, whose machine it is, and whose proxy carries the traffic;
  - **the project's own IAM principals**, who can read the key from the
    instance's metadata. They can also delete the instance, so it is no
    new power;
  - **a copy of the project's state directory**, which holds the gcloud
    sign-in and with it the user's GCP authority until it is revoked.
#### The plan

Each phase ends at a gate it can be judged by, and Phase 4's gate can end
the plan.

**Phase 1 — `taste-gcp`, the client.** A crate with no GTK: the pinned
gcloud (fetched, checked, and run with the project's own config and no
inherited credentials), its access tokens, its IAP tunnel, REST over the
hyper and rustls stack the proxy uses, and the Compute, Cloud DNS,
Billing Catalog, and IAM permission calls the lifecycle needs. Plus the
resource plan as data — names, labels, networks, rules, the policy, the
disks, the instances — so what the IDE will create can be read and
tested before it is created. The same client is what "Phase 3 — cloud
provisioners" in the substrate plan needs to place environments in GCP,
and it is written once for both. One thing is settled by the first live
setup rather than guessed: that the impersonated service account's
token and tunnel do everything the plan needs. Gate: unit tests against
a recorded mock of the API and a gcloud that records its calls; a live
test gated on `TASTE_GCP_TESTS=1`, which spends money and is run by a
person.
**Phase 2a — the smoke test.** Before the 800 GB model, the whole path
is proved with a small one (David, 2026-10-03: "Let's start with a less
ambitious model to test that things can work"): gpt-oss-20b, the model
the custom route was first proved against, pinned by commit and digest
like GLM-5.3 (`taste_gcp::model::GPT_OSS_20B`), mirrored into the bucket
by the same staging VM, and served from an `n4-standard-8` with the same
lockdown — no address, no route out but the window, no name resolution,
ingress from IAP alone. `examples/gcp-bringup smoke` runs it: stage,
serve, open gcloud's IAP tunnel, ask one question through the Messages
API with the VM's own key, print the answer, and delete the VM;
`teardown` deletes everything else the plan made. Well under a dollar a
run. Done 2026-10-03, first from a disk and then from the bucket: the
12.4 GB arrived in 6.2 s on a `c4-standard-8`, 2.0 GB/s, and the model
answered through the tunnel once the window was shut. The guests are
Fedora CoreOS at the local pool's own release, configured by Ignition
(`taste_gcp::guest`), and say how far they have got only through guest
attributes, written to the metadata server by IP.

**Phase 2 — staging, and the bake-off.** Stage the pinned weights once,
then run each candidate machine against them: load time, prompt-reading
and writing rates at 2k, 32k, and 128k tokens of context, and cost per
task on one fixed replay of a real session. From inside the serving VM,
verify what the lockdown claims: a public name does not resolve, an
outbound connection does not complete, the metadata server mints no
token, and llama.cpp's load log names the indexer. Pin the llama.cpp
build and its image by digest, measure the bucket's load rate on each
machine and the two landings — tmpfs without repacking, and Titanium SSD
with it — write the numbers into the spike, and choose the machine and
the landing. Gate: the spike's estimates are all replaced by measurements.
The bake-off costs on the order of a hundred dollars, which is the
estimate it exists to replace.

**Phase 3 — the route and the lifecycle.** `Route::Cloud` in the proxy,
dialing the IAP tunnel's loopback end, waking as starting with its
notices, the three stopping layers, and the ledger and cap. Gate: the
proxy against a local fixture standing in for the tunnel (the key
honoured, a rotated key honoured, a stale one refused), and the lifecycle
against the mock — including the IDE crashing mid-session, which the
guest's watchdog has to cover.
**Phase 4 — the acceptance test, against Z.ai's own stack.** The same
public tasks run through the real route and through Z.ai's hosted
GLM-5.3, which is served on the reference stack; only public material
goes to Z.ai. What it measures is what remains unmeasured: tool calls
whose arguments are escaping-heavy (regexes, YARA and Sigma rules, shell
one-liners, payload strings, JSON inside strings) checked byte for byte
against the content the task specifies, and finding a known flaw planted
in a public codebase at 30k, 100k, and 150k tokens of context. Gate: no
corrupted tool argument, and success rates within noise of the
reference. A failure stops the plan here, with the finding written up
for llama.cpp, because an agent option built on a stack that loses
backslashes is a liability.

**Phase 5 — cutting egress for the chat's own commands** (David,
2026-10-01: "Yes, cut it"). Designed in its own step, from one decision
recorded now: egress is a property of the **environment**, not the chat,
because a GLM-5.3 chat's commands run in the environment's container,
where every chat's commands run. So Claude Code (GLM-5.3) is offered only
in an environment created without egress, and a plain chat opened beside
it inherits the same cut. Such an environment keeps the IDE's own unix
sockets, the proxy's and the MCP server's, which is how a relocated agent
reaches them already. This narrows, for those environments only, what
"Isolation: the standard" grants a project, and that section says so when
it lands. Open for that step: whether the cut is the container's
(`--network=none`) or the guest's (its own VM, with nftables dropping all
output rather than only the LAN); what becomes of lifecycle hooks that
need the network, and of forwarded ports.

**Phase 6 — the agent option and its surfaces.** The registry entry
(with `AGENT_IDS` and `PROXIED_AGENTS`), the shade's GCP group, the
header's spend slot, the Utilization tab's starts, hours, and costs, and
staging in the backlog's header — each posed under the probe
(`TASTE_PROBE_CLOUD`: setup, staging, starting, ready, capped) and looked
at before it ships. The drop-down offers it only in an environment Phase
5 has cut, so it first appears when both have landed. ARCHITECTURE's
state table gains `cloud-model.json`, `cloud-ledger.json`, and the
identity's certificates in the same change.

**Settled since the plan was first written.** 2026-10-02: the address
allowlist and the service-account key went, the first because the
laptop's address changes as it moves, the second because organizations
created since May 2024 forbid such keys, and Claude Code's background
requests (titles, summaries) landing on the VM and keeping it awake were
accepted as they are (David: "I don't see a problem with background
requests"). 2026-10-03: a TPM-held identity with mutual TLS replaced
them, was built, and was then set aside for the gcloud CLI the tools
around this one use, run from the IDE's own pinned copy rather than the
base system, with IAP in place of any port facing the internet.
### Subscription usage

The credential the IDE holds is billed to a subscription, and a
subscription is **one pool**: every environment in the fleet and the
user's own interactive Claude use draw on the same rolling windows. Being
the last hop of every Anthropic request the fleet makes, the proxy is the
one place that can see the state of that pool — so it does, **passively**.

- **Harvested, never asked for.** Each response the proxy is already
  carrying is read for its rate-limit headers on the way past: the
  documented `anthropic-ratelimit-*` family
  ([response headers](https://platform.claude.com/docs/en/api/rate-limits#response-headers)),
  and — recognised by shape rather than by documentation, because none
  describes them — any family naming itself a unified or plan window.
  Claude Code's own `/usage` asks an endpoint; that endpoint is
  undocumented, so it is not ours to call, and no request is ever made to
  refresh a gauge — spending the user's quota to describe their quota
  would be an absurd way to report it.
- **What a subscription actually sends** (observed live through this
  proxy on a `claude setup-token` credential, 2026-09-01):

  ```text
  anthropic-ratelimit-unified-status:                allowed
  anthropic-ratelimit-unified-utilization:           0.03
  anthropic-ratelimit-unified-reset:                 <epoch seconds>
  anthropic-ratelimit-unified-7d-utilization:        0.03
  anthropic-ratelimit-unified-7d-reset:              <epoch seconds>
  anthropic-ratelimit-unified-representative-claim:  five_hour
  anthropic-ratelimit-unified-fallback-percentage:   0.5
  ```

  Two things follow. **None of the documented per-minute headers came
  back at all** — that family is API-key traffic, so on a subscription
  the plan windows are the whole of what there is, and the code renders
  the per-minute rows only if they ever appear. And the unnamed `unified`
  family is *one* window rather than the union of them: which one is what
  `representative-claim` says, so it is read rather than assumed —
  otherwise a five-hour number would silently wear the weekly label.
  `fallback-percentage` is kept verbatim and shown nowhere, because a
  name is not a meaning. Every unrecognised `anthropic-ratelimit-*`
  header is kept the same way, so the next person can see what the
  account is sending now rather than what it sent when this was written.
- **A 429 is the authoritative signal.** Utilization headers describe
  headroom; a refusal is the account declining to serve, and it carries
  `retry-after` and a message naming the window. It is recorded whatever
  the headers said, and lifted by the next response that is *served* —
  proof the window reopened, again without asking.
- **As of last turn, by nature.** There is no reading without traffic, so
  every snapshot carries the moment it was taken and every surface says
  so: the environments panel's gauge fades once a reading is an hour old,
  and the chat's Utilization tab puts "as of 4 min ago" in the section
  heading rather than in a footnote. Before any turn has run, the tab
  says nothing has been observed — which is not the same as nothing
  having been spent, and the difference is the point.
- **Per-environment spend is the breakdown, not the total.** The proxy's
  own counters say who drew on the pool *through this IDE*; the account's
  windows include whatever the user did in Claude elsewhere, which
  nothing here can see. Both appear in the Utilization tab, labelled as
  what they are.
- The snapshot is workspace-global and rides the fleet's existing 1 Hz
  assembly (`PoolFacts`, beside the fleet rows): the console reads the
  proxy, and the panel and the chats render what it hands them.

## MCP: the socket is the identity

The MCP server today cannot tell which caller is which, and the wire has
no room for identity without changing every client. So: **one socket per
environment**, all served by the one workspace `McpServer`, with the
environment id attached at accept time.

A relocated agent's connections arrive over its environment's channel
rather than on that socket, and the rule generalizes without weakening:
the id is attached at the demux, because the IDE knows which container it
exec'd the far end into. Decided before a byte is read, either way. What
must stay true is the negative — **there is no environment id on the
wire** — and there still is not.

Tools route on it:

- `ide_exec` → that environment's `ExecContext` (and job registry;
  handles stop being a shared namespace). rust-analyzer instances are
  per-environment, spawned in that env's container.
- `devcontainer_*` → that environment's `Supervisor`.
- `publish`, `update_from_main` → that environment's clone.
- `fs/read_*`/`fs/write_*` (ACP side) and `write_allowed` evaluate
  against that environment's clone root and mode.
- Orchestration tools (below) are served **only** on the coordinator's
  socket — the primary's — and other connections don't see them.
  (Shipped, phase 6; simplified 2026-09-06: the role is the primary's,
  always, and there is nothing on the server to write.)

The primary environment's socket is the existing path, so current agents
keep working untouched.

**Shipped (2b), with two clarifications the implementation forced.** First,
not every tool routes. `ide_open_files`, `ide_selection`, `ide_open_file`,
`ide_screenshot`, `ide_widget_geometry`, `ide_app_log`,
`ide_permission_log` and `flatpak_*` describe the IDE the user is looking
at, of which there is one; routing them would invent per-environment
editors. The line is: a tool routes when it names a checkout, a container
or a mode. Second, the routing lookup can **fail** — an environment
destroyed under a live connection leaves that connection pointing at
nothing — and it says so rather than answering for the primary. There is no
fallback environment anywhere in this design.

## Supervision: fleet view + coordinator chat

**The fleet is enumerated once, and detailed once** (shipped, phase 5a;
scoped to one environment 2026-09-01; sections promoted to flat tabs, then
the console's own pane header deleted, 2026-09-02; the environment tab
itself dissolved 2026-09-06). The file tree's backlog is the list — your
own checkout and every issue, always, a started one with its environment's
traffic light and activity sparkline — and it is the app's **single namer**
of the selected environment. It is also, now, where an environment is
*acted on*: nothing below it repeats the name, the state, or the actions.

The console is what a row cannot hold: the **machine room** for the
environment the panes are aimed at, in **one flat strip of tabs and
nothing above them** — `[resources] [terminal…]`.

**Why the environment tab is gone.** It was the last surface drawing
things that had a better home. The state in words sat under a backlog row
that lights the same fact; the build log sat beside a Logs section that
opens the same stream as a document; a review banner offered Merge one
click from a row and none from a diff; a `⋮` menu of lifecycle actions sat
on a tab the user had to be looking at for it to say anything. Two
renderings of one fact are two things to keep in agreement, and the stale
one is always whichever the user is not looking at. So each fact went
where it is already read:

| What it was | Where it is |
|---|---|
| state in words, traffic light | the backlog row (its light, its second line) |
| what the mode means, the token spend, the publish ledger | the backlog row's tooltip |
| Start / Stop / Rebuild / Delete | the backlog header, on the selected row |
| Rename, Nuke, Open Review | the backlog row's `⋮` menu |
| Refresh everything | the backlog header, beside those actions |
| rename / destroy / reject panels | the backlog's intervention panel, under its list |
| the review banner's Merge and Reject, and the mergedness note | the review tab in the editor, under the comparison |
| the build and lifecycle log | a document, opened from the tree's Logs section |

Nothing is lost by the log's move: the supervisor's ring seeds the page
and `Event::DevcontainerLog` feeds it live, so a build is watchable while
it runs, and "View Log" opens exactly that page.

The fixture tab is **pinned, and therefore icon-only**: pinning is
how `AdwTabBar` draws a page as its icon alone, no title and no close
button, held at the strip's left edge — which is what it is. A
tab is a glance; the tooltip carries what a glance cannot.
(The pin travels: at the consolidated rung it is grafted into the
editor's one strip and is the same icon-only, unclosable page
there, as is the chat's grafted trio. It comes off only for the crossing
itself. See the responsive ladder.)

- **The resources tab** is the selected environment's podman objects
  (container, image, volumes with their own guarded removal), on its own
  rather than one page of a switcher. Its tooltip carries the **disk
  footprint** — it is the tab that enumerates the things that size is the
  sum of, and a footprint on a row the eye scans was answering a question
  nobody asks at a glance.
- **There is no Services tab any more** (2026-09-06). systemd units and
  their journals were a third fixture here; it was shelved for want of
  anything exercising it, and what it learned — and how a return should
  differ — is in `docs/spikes/systemd-services.md`.
- **Terminal tabs** keep short titles (`env · command`) — a terminal's
  identity IS its command, and four icon-only terminal tabs would be four
  indistinguishable tabs — but pick up the same badge convention for two
  facts of their own: an indicator marks a tab that is not the user's own
  (agent-owned, read-only), and a tab whose process has exited is marked
  exited and keeps its output on screen until the user closes it, rather
  than closing itself. The second overwrites the first, which is why it
  takes a different frame to photograph each.
- **New Terminal is at the tab strip's end**, right-anchored, because the
  strip it adds a tab to is the thing it acts on. It spent a round buried
  in a tab's content, and the reason is worth keeping: at the
  consolidated rung this pane's *pages* move into the editor's strip and
  this tab bar stays behind with the pane, so a button parented to the
  bar and then forgotten leaves the window at 960sp. **Bar furniture does
  not graft.** The fix is not to hide the button in a page — it is for
  the rung change to install it on whichever bar is hosting the family,
  which is what `set_rung` does in both directions, composing it after
  the selected tab's controls at the editor's bar's end. The button is
  at the far right end of the bar at both rungs, and since the editor's
  bar says nothing about which environment is selected, its tooltip names
  the one a terminal would open in.
- The strip carries a menu of its pages at the end, beside +, because an
  environment with a few terminals already scrolls a
  700px pane. A menu rather than `AdwTabOverview`: the overview
  is drawn to cover a window, and in a pane its header carried the
  window's close control and its way back sat in a different corner from
  its way in. GNOME Builder's frames do the same.

**What the console still owns is the model, not a drawing.** The
off-thread git and podman passes live here — every environment's branch
and unpublished work, the published branches, the merge-base question, the
issue queue, the footprint — and the fleet is assembled here from the six
places those facts live, as **pure data**, so the backlog, gadget mode and
the varlink read model render the same rows rather than re-deriving them.
The passes and the pane happen to share a file; only one of them is on
screen.

### The backlog's header, and what it costs

The header is a section header like Logs' and Ports': arrow, glyph,
title. After it come the count and the actions — Start, Stop, Rebuild,
Delete on the selected row, then Refresh and New issue, which are not
about a row and are always sensitive. The subscription gauge was here too
until 2026-09-12, when it went to the chat's header to sit beside the
context gauge (David: "This should not be the indicator above backlog. It
should be in the chat area near the context window indicator") — the two
things that measure what a conversation spends now read as one pair.

Seven controls and two labels in a 335px flank is a budget, and it is
spent down to the pixel:

- the actions are **one tight cluster**, not seven items on the header's
  own spacing. A toolbar group reads as a group when its own gaps are
  smaller than the gaps around it, which is how every GNOME header bar
  packs icon buttons — and six 6px gaps was a button's width taken from
  the only label here that can give any up.
- the gauge that used to sit here is **40px** (`gauge.rs`), and the width
  is what this header's budget bought: eight pixels of bar is nothing to a
  reader asking "how full"; eight pixels of caption is "4 · 3 active"
  against "4 · 3 …". The number has since left the header altogether: the
  status filter's toggles under it carry the counts, the way the file
  tree's do (David, 2026-09-16: "We should no longer need the existing
  count text").
- Rebuild wears the platform's **build** glyph, not `view-refresh`, which
  is Refresh's four buttons along. Two identical glyphs on one line
  meaning "re-read the facts" and "rebuild the container" is worse than no
  glyph at all.

Measured rather than guessed: the panel's minimum is 286 against a 335
flank, so it does not decide how wide the column has to be, and the count
gets 58 for a natural 54.

### The responsive ladder

**One window, three widths, and nothing is ever rearranged.** The layout
commitment is that the panes keep their places; what changes with width is
how many of them are *columns*. Two `AdwBreakpoint`s, and at each rung the
thing that gives way is **moved, never rebuilt** — the same widget,
reparented, exactly as the editor stows a tab set when the selection moves.

| Width | Flank | Chat | Console | Editor |
|---|---|---|---|---|
| full | column | column | pane under the editor | column |
| ≤ 960sp *or the full layout's minimum* — *consolidated* | column | tabs in the one strip | tabs in the one strip | **is** the strip |
| ≤ 520sp *or the consolidated layout's minimum* — *gadget* | **is** the window | — | — | — |

- **Consolidated** is a window tiled beside a browser: four panes are still
  wanted and no longer fit as four *columns*. **Consolidation is of tab
  sets, and it goes all the way**: the chat column and the console pane
  stop being panes, and their views become tabs at the end of the editor's
  strip, so the window has exactly ONE tab strip in it —

      [file 1] … [chat] [subagents] [usage] [agent] [resources]
      [terminal 1] [terminal 2]

  — which is the same principle the console follows at every width: **no
  nested tab sets**, every leaf view a first-class tab in its region's one
  strip, and down here there is one region. The chat's own four-toggle
  strip hides and its four views become four tabs; the console's tabs are
  *transferred pages*, so a terminal's pty crosses the breakpoint without
  noticing. Whichever tab the user is reading takes the whole width.

  Everything is reparented, never rebuilt: the chat is the same widget the
  column was, so switching environments keeps working, and the subagents,
  utilization, and settings shades are lifted out of its overlay rather
  than built a second time — a second set would be a second answer to which agent this
  conversation uses. A conversation stopped on the user lights its tab the
  way a tab strip says it: `needs-attention`. The utilization tab keeps
  its badge, which is the same badge its toggle wears at full width: the
  glyph is never tinted, and how full the conversation is rides as a
  **traffic dot in the glyph's corner** — amber filling up, red nearly
  full, nothing at all while there is room — at the size, corner and
  hairline the container and services glyphs already badge with. One icon
  name carries it, so the toggle and the tab cannot disagree and neither
  needs CSS a tab page does not have; the colour comes from the palette,
  because GTK recolours a symbolic icon's `warning`/`error` classes. It
  cannot be the page's *indicator* — the obvious slot — because
  `AdwTabBar` gives a pinned tab one 16px slot and draws the indicator
  *instead of* the icon in it.

  Grafted tabs are **guests**: they arrive as a family, stay together, and
  refuse to close — they are panes, and a pane you can accidentally close
  is a pane the user has to know how to get back.

  **A pane's tab is its icon and nothing else**, and it is `pinned` to be
  so. That is the one rendering `AdwTabBar` has for "icon alone, no title,
  no close button", and both halves are wanted: a pane is known by its
  glyph everywhere else in this window — the chat's own four toggles at
  full width, the console's fixtures in its own strip — so a labelled
  `[💬 Chat ×]` was the one place these views wore a label, and the × was a
  button that could only ever be refused. A shorter title is not an
  alternative: `AdwTabBox` allocates every *unpinned* tab the same width
  (measured: nine tabs, 126px each, from "Chat" to "primary · cargo test
  --workspace"), so an empty title buys a tab with nothing in the middle.

  The price is the position — `AdwTabView` keeps pinned pages in a section
  of their own at the leading edge — and it is worth paying. The rule it
  replaces ("guests trail the user's files") was written to stop a strip
  that interleaved documents with panes, and the pinned section
  interleaves with nothing: it is a separate, non-scrolling box, so the
  files stay together in theirs, in their own order. What trailing actually
  produced at 900px was six labelled guests scrolled off the end of the
  strip, which made the chat — the pane this rung exists to keep — the
  hardest thing in the window to reach. **Terminals are not pinned**: a
  terminal is closable, closing its tab is how the user ends the shell, and
  its identity is the command it is running, so it keeps a short title.
  What is left for `tabfamily` to arrange is the run the user can drag:
  documents first, terminals after.

  The console's fixture crosses unpinned and is pinned again on arrival
  (`Console::begin_migration` / `Console::set_host`), so a transfer never
  has to have an opinion about which section a page is in. Nothing rides
  along beside the pages: the console has no header to bring, and nothing
  it draws is about anything but the page itself. Everything else survives
  the trip too — an unsent prompt, a live transcript, a terminal's
  scrollback.

  The pinned section is four icons wide and always on screen; the documents
  and terminals scroll beside it, and a tab you cannot see is found by
  scrolling the strip.

  The flank stays put: it keeps its column, with the backlog in it. An
  earlier version of this rung also collapsed it;
  that made the window a stack of full-width bands, and took away the one
  pane that says which environment you are in.
- **Gadget mode** is not editing at all. The panes give way to the one
  panel that was already answering the supervision question: the backlog,
  moved into the window. What it does not bring is the subscription gauge,
  which lives in the chat's header since 2026-09-12 and has no chat here;
  a second one drawn for this mode would be the mistake below all over
  again. This used to be a bespoke card rendering the fleet snapshot — its
  own list, its own glyphs, its own spend bars — which was a second widget
  tree drawing the same facts as the panel, and the one that went stale was
  always whichever nobody was looking at.

The two breakpoints are **ordered widest-first**, and that is load-bearing:
libadwaita applies the *last* breakpoint whose condition matches, and at
400sp both of these match. Added the other way round the middle rung
shadows gadget mode entirely, and a window dragged into a corner keeps its
panes and merely squeezes them.

520sp is chosen to sit below every width GNOME's own tiling produces, so
gadget mode is entered by dragging a corner and never by snapping the IDE
beside a browser; 960sp is deliberately *above* them, for the opposite
reason — being tiled beside a browser is exactly when consolidating helps.

**Both numbers are floors, not thresholds, and the difference was a bug.**
A rung that is still in force at a width it does not fit in does not
degrade: its panes are allocated below their minimums and the last one in
the row is cut off the edge of the window. And whether a rung fits is not a
constant — it is the sum of the panes' own minimums, and the flank's
minimum carries a branch name and a git status line. Measured: the full
layout needs 973px against a real checkout and 863px against the
screenshots' fixture, while the breakpoint handed over at 960sp — so
between 961 and 973 the chat column ran off the right edge, which is
exactly what it was reported doing.

So each rung hands over at the **larger** of its constant and the measured
minimum of the rung above it, recomputed as the window resizes; the
constants can only ever be raised by the arithmetic. The chat's term in
that sum is a constant (`chat_column.rs`: its width is never computed from
its content), so what moves the thresholds is the flank and the centre —
and the retune logs its arithmetic at info level (`responsive ladder
retuned`, in `ide_app_log`) so a rung change can be read back rather than
guessed at. The window's own
minimum cannot be asked to do this job: a window with breakpoints reports
the minimum of its *narrowest* configuration (360px here, the gadget
card's), because otherwise it could never be dragged small enough to reach
the rung that needs less room. `TASTE_PROBE_WALK=1500-380` walks the
ladder and fails on any width where a pane leaves the frame.

The consequence to know about: against a real checkout the consolidated
rung's own minimum is 660px (flank 335 + handle + strip 320), so a window
tiled to half of a 1280 display lands in gadget mode rather than in a
middle rung that does not fit. Keeping 520sp real means keeping the
**flank's** floor down — `TASTE_MEASURE_MIN=1` attributes it — not
restating the constant.
A floating always-on-top gadget is deliberately not attempted: Wayland does
not grant apps keep-above, and panes never float.

The companion is **GNotifications for moments needing the user** — a
waiting permission prompt, a turn ended, a failed env build, an environment
flagging itself for review. Glancing is ambient; action gets a
notification. The rule, in one line: never notify about the surface the
user is already looking at — window focused AND that surface on screen —
with ids scoped per chat and per environment, so two chats needing the user
are two notifications and one chat asking twice is one. A finished turn is
the one exception and needs only the focus half: nothing waits on it, so a
user at the window is told by the tab rather than by the shell. A flag is
persisted, so the digest baselines on its first read: a restarted IDE does
not announce a fleet that was already waiting.

**Shell integration rides a varlink interface — varlink, not D-Bus, by
decision.** Phase 5 exports the fleet as a varlink service on a unix
socket (named by `taste_core::environment`, IDL checked in-tree):
environment states, busy chats, the quota gauge, how many environments are
flagged for review, and what each has claimed off the backlog — the same
rows every surface in the IDE renders. It costs little, is testable like every
other socket in this codebase, and is the substrate for a **thin
optional in-tree GNOME Shell extension** (top-bar indicator + fleet
popover, GJS consuming the socket via `Gio.SocketClient`) — a separate
install by nature (extensions cannot ship in a Flatpak) and kept to a
dumb renderer so GNOME version churn touches nothing that matters. The
"no extension mechanism, ever" rule is about extending taste-ide;
taste-ide extending the desktop through the desktop's own intended
mechanism is a different act, done in-tree and curated like everything
else. The rule, stated precisely: **varlink for interfaces we design;
the established contract — D-Bus included — when implementing someone
else's.** So the GNOME search provider (`org.gnome.Shell.SearchProvider2`,
a D-Bus contract) is a legitimate optional surface: overview search
returning live fleet rows, backed by the same data. Ruled out for real:
MPRIS impersonation and AppIndicator routes — misuse of interfaces, not
transports.

The service landed in phase 5b as `taste-fleetlink`. What a GJS client
needs: the socket is `taste-<workspace-key>-fleet.sock` in
`$XDG_RUNTIME_DIR` (glob `taste-*-fleet.sock`; one per open window), the
protocol is stock varlink — NUL-terminated JSON, `more` for streaming —
and the two methods are `List()` and `Watch()`, which return the same
shape. `org.varlink.service.GetInfo` and `GetInterfaceDescription` are
served on the same socket, so a client can discover the whole interface
from the connection rather than shipping a copy of it.

**Coordinator chat (shipped, phase 6; the designation dropped
2026-09-06).** The primary environment's chat — the user's own; same
ChatPane, same ACP agent, its own model settings — whose MCP connection
additionally serves the orchestration tools that *act* (`issue_start`,
`issue_reorder`, `chat_send`). The tools that *read* — `chat_status`,
`chat_transcript_tail`, `review_list`, and the issue tools — are served
on every socket since 2026-09-05: read-only, and coordination is simpler
when any agent can look. The full set:

- `issue_list` / `issue_status { issue }` — the issues, and through them
  the environments. The listing is one compact row per issue — id,
  title, state, `work`, who has it, age, counts of comments and
  attachments, and three facts of its runtime — open work by default,
  paged by `limit` and `offset` with `next_offset` for the rest;
  `detail: "full"` brings back the bodies, comments, attachments, links,
  and the whole runtime row, and `issue_status` does that for one issue.
  `issue_status` is also the way to read an issue by id without listing
  anything — a pasted id, a pill in the chat (the backlog row's menu has
  "Copy ID" at the top for exactly that) — and its description says so
  first, because a model that read it as a runtime monitor told the user
  the backlog could only be listed whole (2026-09-16).
  Compact by default because the full shape of a real backlog came to
  130,000 characters on one line, which no model should have to hold to
  answer "what next", and a local one could not (David, 2026-09-16: "How
  can we better support smaller LLM deployments … that struggle with the
  backlog?"); for the same reason every tool result is pretty-printed,
  so a result that spills to a file can be read line by line, and the
  tool descriptions say what a tool does in a few sentences with typed
  `enum`s for their arguments — the reasoning behind them lives here.
  None of this is a concession to a lesser model: it is token efficiency,
  and what is ergonomic for the smallest model asked is effortlessly so
  for the largest (CLAUDE.md → House rules).
- `issue_start { issue, agent?, model? }` — creates the issue's
  environment and its chat, hands it the issue as its first prompt,
  returns `{ chat }`, an id that IS the issue's. One chat per
  environment, one environment per issue: starting work *is* creating a
  world. It is created in the background; the user reaches it by
  selecting that row, and can take it over at any time.
- `issue_reorder { issue, position }` — move an issue in the backlog's
  queue; 0 is the top. The queue is the user's order, and the
  coordinator's brief is to keep it honest and say why when it moves
  something. Coordinator-only, like `issue_start`: a worker promoting its
  own issue is exactly what this must not serve.
- `environment_destroy { environment, force? }` — `issue_start`'s
  opposite: the clone, the container, that environment's volumes, and the
  chat that lived in it. The only thing that gives the disk budget back —
  stopping an environment releases its container, its agent and its slot,
  and keeps every byte. Coordinator-only, like starting.
- `issue_delete { id, force? }` — `issue_create`'s opposite, for unmaking
  a mistake. Refused while that issue's environment still exists, naming
  it: two objects, two acts, in an order that cannot orphan a clone whose
  issue is gone.
- `chat_send { chat, text }` / `chat_status { chat }` /
  `chat_transcript_tail { chat, max? }` — drive and observe sub-chats.
  A chat may not `chat_send` itself; the prompt would only come back.
- `review_list { flagged_only? }` — where every environment stands for
  review: its branch of record, its mergedness against the user's
  branch, and its review state. Read from the hub.

**The coordinator is the primary's chat, and nothing designates it.** It
used to be a switch in a chat's settings, one per workspace, insensitive
on the primary — because sockets tell environments apart, not chats, and
every chat without an environment of its own shared the primary's, so
serving `issue_start` there would have handed it to all of them. That
premise is gone: since one chat per environment (state v5) there are no
unbound chats, and the primary's socket is exactly one conversation's —
the one that sits where the user does, in the user's checkout. So that is
the coordinator (David, 2026-09-06: "the chat/agent associated with my
personal/primary environment to be the coordinator with no configuration
otherwise"). `ChatEntry::role` went with the switch; an old state file's
`role` key is ignored. What the coordinator is *for* is in the
`instructions` its socket hands back at `initialize`, on top of the
backlog rule every socket carries: keep the backlog in the user's order
(`issue_reorder`), start environments for the most pressing items
(`issue_start`), add what the user asks for, and review what comes back
(below). Its authority is the fleet's and the backlog's, in full (David,
2026-09-06: "the orchestrator has authority over the fleet and the
backlog. It just should never be able to push to GitHub without my
involvement") — and that line is structural, not instructional: the
agent's sandbox has no push route and the credential proxy holds no git
credential, so what the coordinator merges waits in the user's checkout
for the user's push.

**Every agent is told to use the backlog.** Work the user asks for is
written down before it is done — an environment is an issue in progress,
and the backlog is the one list of what is wanted — so an agent asked to
do or change something files it with `issue_create` first, and before
filing shows the user the exact title and body and confirms them, because
the issue is the user's to read later. The one exception is written into
the same instruction: when the user has asked for a *set* of backlog
items, the agent files the set and shows the list rather than confirming
each (David, 2026-09-06). Follow-up work found while working an issue is
a new issue, not a detour.

**Chats are addressed by their environment, and environments by their
issue.** `issue_start` returns an id that *is* the environment id, which
*is* the issue id: it already exists, the backlog shows it under the
issue's title, a person can say it out loud, and it survives a restart,
where a tab ordinal does none of those. `"primary"` is a chat id like
any other — the coordinator's own — now that one chat per environment
leaves no unbound chat sharing the primary's socket; the one prompt it
refuses is the coordinator's to itself.

**`issue_start`'s order is the tool:** cap, the issue's pre-flight, create,
start, prompt. The refusals that cost nothing — the concurrency cap
(`taste_core::environment::MAX_ORCHESTRATED_ENVIRONMENTS`, six: soft in
the precise sense that it bounds the tool and not the user's own hand), an
issue that does not exist or is resolved, and an issue somebody already
started (named, with `started_by`) — happen before a clone exists. The
start is the store's compare-and-swap on `started_by`, so two machines
racing for one issue settle it in the ref, and the loser is told who won:
refused is the default, and the override can wait for someone to need it.
It happens *before* the task is sent, so a dispatch that loses leaves an
idle chat rather than one working somebody else's issue. Starting is the
link: the environment is named by the issue, and the close gate follows it
to `agents/<issue>`. `issue_link` survives for the case that cannot
express — work that landed from an environment other than
the one holding the issue, which is what integration produces.

**The cap counts environments that are RUNNING, not clones on disk**
(i-0013). The three things it is about — a container, an agent process,
and a share of the user's subscription — are all released the moment an
environment stops, which is exactly what flagging one for review does;
what survives a stop is the clone, the cheapest of the four and the one
least in need of a hard stop at six. Counting clones meant a workspace
whose every piece of work was finished and merged could start nothing at
all until the user went and destroyed some by hand.
`SupervisorState::holds_a_container` is the predicate — a container up,
building, or starting, the same one that decides whether a settled
environment has anything to stop — and `issue_list` reports `running`
against `cap`, with the total beside it as `environments` rather than
standing in for it.

**What bounds the clones is a second ceiling in a second unit: bytes**
(David, 2026-09-11: "Bound total clones by space. You can take 10 GiB").
A count would only ever be a proxy — what runs a machine out is space, and
two environments of the same repository are not the same size — so the
budget is stated in the unit the problem is in.
`taste_core::environment::MAX_ORCHESTRATED_DISK_BYTES` is the number and
`DISK_BUDGET_SCOPE` is what it is a number *of*, declared one line apart
because neither means anything without the other: ten gibibytes is thirty
clones under `ClonesOnly` and less than one environment under
`WholeEnvironments`, on a repository whose checkout is 326 MiB and whose
`target/` is 111 GiB. The two ceilings are weighed together and answer
different questions — a stopped environment gives back its slot and keeps
every byte, so the refusals differ in what they tell the caller to do:
the cap says wait or destroy, the budget says destroy, and says that
stopping will not help.

The measurement is the work. `du` on a tool call's request path is
unacceptable for the same reason reading the fleet snapshot was — walking
111 GiB to answer a gate is not a gate, it is a stall — so
`EnvironmentRegistry::start_disk_meter` walks every agent environment on
a background cadence (the scope's own interval: two minutes when it prunes
at the build output, fifteen when it walks it), each supervisor caches a
`DiskSample`, and `disk_budget()` is a sum over those caches that touches
no filesystem. `issue_start` also measures the environment it has just
created, so a fan-out of starts inside one interval is not weighed as
nothing. What the walk counts is **allocated blocks** (`st_blocks` × 512),
not apparent size: the honest number for a claim about a disk filling up
is what is actually consumed, and on fuse-overlayfs `st_blocks` is the
lower filesystem's answer. Under `ClonesOnly` the split is git's own —
`.gitignore` is the project's statement of which files are a cache — and
an ignored directory is pruned rather than counted, which is what makes
the cadence affordable at all. The primary is in none of it: the user's
own checkout is not the tool's spend, and folding their `target/` into the
agents' budget would refuse every start forever.

`issue_list` reports `disk` beside `running` and `cap` — used against the
budget, in bytes and in words, with the scope, how many environments are
in the sum, and how old it is — so the ceiling an agent is held to is one
it can read. A sum with something unwalked in it is a **floor**, and says
so: an unmeasured environment can only add, so a floor over the ceiling is
still a refusal, while a workspace nobody has measured yet refuses
nothing.

**The third ceiling is the one that actually binds, and it is not about us
at all: the disk** (David, 2026-09-11: "You should also never take free
disk below 10 GiB."). `MIN_FREE_DISK_BYTES` is declared beside the other
two and counts everything on the volume the environments are written to —
the user's own `target/`, their downloads, another program's logs —
because a disk does not care who filled it. The budget cannot close that
gap by construction: under `ClonesOnly` the clones can total a couple of
gibibytes against a ten gibibyte budget, unspent and cheerfully cloning
again, while `df` reports 6.9 GiB free of 930 GB and 100% used — the
hundred gigabytes of build output that filled the disk being exactly what
that scope prunes away (measured here, 2026-09-11). A ceiling that reads
"plenty of room" on a full disk is not a ceiling.

That one is read **on the request path**, deliberately, and it is the only
number here that is. One `statvfs` is a constant-time question to the
kernel rather than a walk, and free space is the single quantity that
moves underneath you while a build runs, so routing it through the
cadence would buy nothing and cost a stale answer about exactly the thing
that changes: the cadence exists to avoid `du`, not to avoid asking the
kernel. The volume asked about is the environments' own — if the clones
and the user's checkout sit on different filesystems, it is the clones'
filesystem that a clone fills — and the question is answered before that
directory exists, by walking up to the nearest ancestor that does. The
number taken is `f_bavail`, what an ordinary user may still write, not
`f_bfree`: space a filesystem reserves for root is not space an agent may
take. When the kernel will not answer at all, nothing is refused, for the
same reason an unmeasured workspace is not: a ceiling enforced on a number
nobody has refuses for a reason nobody can check.

**Everything the VM side can make this host store is held to the floor
too** (David, 2026-09-23: "focus on preventing resource exhaustion on the
desktop, specifically on disk"). An agent decides how many bytes it
writes, and each of these is a way those bytes reach this disk:

- **A VM's own disk.** A qcow2 is sparse and grows on the host as the
  guest writes, up to its virtual size, so that size is the agent's to
  reach. A new VM's starts at 12 GiB, and is refused when free space, less
  the floor, less what the VMs already made could still grow into, does not
  cover that (`sizing::disk_for_new_vm`, which reads each disk's virtual
  size from its qcow2 header). It grows by 8 GiB whenever its guest has
  under 6 GiB free, into the same room, with no size of its own to stop
  at (`sizing::grown_disk_gib`, checked at boot and every fifteen
  seconds; a 64 GiB cap stood there until 2026-11-15, when it stopped a
  Rust project's `target/` with 352 GiB free on the host).
  What the VMs might want together is overcommitted; what their ceilings
  hold is not (David, 2026-10-19: "size these smaller but leverage the
  upsizing mechanism more readily"). The VMs together can then never
  take the disk under the floor — unless something else on the machine
  eats the reserve, which is the case a running watchdog would cover and
  nothing yet does.
- **The fetch into the folder's repository.** A pack's size is not known
  until it has arrived, so the fetch is refused under the floor and stopped
  when the disk crosses it, its half-received pack removed
  (`peer::fetch_within_floor`).
- **The mirror's writes into the folder**, which store a second copy of
  every file it brings in: counted before anything is written, and a pass
  that would cross the floor pauses with the numbers in the title bar
  (`GitWorkspace::mirror_from_within`).
- **Backlog writes**, which land in the user's repository: none on a disk
  under the floor.
- **The chat stash**, the agent's stream kept on this machine for a week:
  capped at 32 MiB per environment, its oldest half dropped past that
  (`chatarchive::MAX_STASH_BYTES`).

Its refusal carries a different instruction from the other two, which is
the whole reason the three are kept apart. The cap says wait or destroy;
the budget says destroy, and that stopping will not help; the floor says
neither, because destroying every clone in the workspace need not recover
what is missing — the space is the machine's, and usually the user's own.
So it names what is free, what the floor is, and that freeing space on
this machine is theirs to do, and it keeps pointing at the same way
through the other two point at: the user's own Start, which no ceiling of
ours bounds. `issue_list`'s `disk` object carries `free`, `floor`, and
`below_floor` beside used and budget for the same reason — a ceiling
nobody can read until it refuses is a surprise, and this is the one most
likely to refuse.

**Every path that starts a container counts, not only this one.** A
ceiling enforced where environments are *created* is one a restart walks
straight past, so `devcontainer_reload` — the way a stopped environment
comes back up on an agent's say-so, its agent having respawned outside the
container — is held to **all three** of them, and only when it would actually
spend: reloading something that already holds a container is the ordinary
repair loop and is never refused. A restart clones nothing, but it is what
makes an environment *grow* — a container builds, writes, and caches — so
a workspace already over its budget wants tidying rather than another
spender. Every refusal there is recorded in the permission log as a
denial, and they point at the same way out: the user's own Start, from the
environment's row in the fleet view, which none of the three bounds. The third way in, a send into a stopped chat,
revives a container for a *person* alone (`chat::revive_wanted`, whose
`user_initiated` gate `ChatPane::send` is the only caller to pass), so
`chat_send` spends nothing and is deliberately not gated.

There is deliberately **no user prompt per creation**. The gate that
matters is further in: the sub-agent's own permission prompts surface in
its own tab. A dialog whose only answer is yes is how consent gates stop
being read.

**`issue_start` has an opposite now, and so does `issue_create`**
(i-0022). `environment_destroy` and `issue_delete` are on the
coordinator's socket beside them, for the reason starting is there: a
worker removing a sibling's world, or deleting the issue it was told to
argue with, is what the socket split exists to refuse. The coordinator is
also the participant the ceilings were written for — it reads
`disk.used_bytes` against the budget on every `issue_list`, and until
these shipped, every reclaim was a hand-off where it certified a list and
the user clicked Destroy once per row.

**Who forgets: the event, and only the event.** Destroying an environment
is not just `EnvironmentRegistry::destroy`. The rest of the app has to let
go — the chat that lived there, the editor tabs stowed for it, the
console's git, claim, review and disk caches, the review board's verdict,
its lifecycle stream, the selection if the panel was pointed at it — and
that fan-out used to be spelled out inline in the GTK function behind the
Destroy button, where a second caller could only have reproduced it and
drifted. It moved to the one place both callers already pass through:
`destroy` publishes `Event::EnvironmentRemoved` when the environment
really is gone, the window's arm for that event is the whole fan-out, and
`Console::forget_environment` is the console's share of it. The MCP tool
therefore knows nothing about widgets, which is not a concession — GTK
objects never leave the main thread, so a tokio-side destroy *cannot*
touch one — and it answers the awkward case for free: a destroy requested
while the panel has that row selected comes home to `primary` on the main
thread, like any other.

**What replaces the confirmation dialog: the same facts, as data.**
`destroy_intervention` reads the clone *before* it offers the button —
unpublished branches with their commit counts and summaries, how many
files are dirty, that volumes go too — because the clone can be the only
copy of an agent's unreviewed work. An agent calling a tool sees none of
that, so `environment_destroy` enumerates the same things and **refuses**
with them, the way `issue_update`'s completion gate refuses on facts
rather than taking the caller's word. `force: true` is the caller saying
it read them, exactly as `publish` uses the word. Two environments are
refused outright, force or no: the primary, which is the user's own
checkout, and the caller's own, which is a live foot-gun the server can
rule out without asking anyone, because the id is attached at accept time.
`issue_delete` has the same shape — an issue carrying a resolution,
comments, links or somebody's claim is refused with the list — plus the
ordering refusal above, and it says in its own description that deleting
is not how work gets closed: `declined` exists precisely so a decision
survives the thing decided against.

**And `force` is not the last word.** What is destroyed is the user's —
their disk, their backlog — so the force path asks them, in the same
words the refusal used, and no answer is a no. That is
`devcontainer_reload`'s gate with its narrowing intact: the reload asks
only when the config has *drifted*, and these ask only when something
would actually be lost. A reclaim of an environment the user has already
merged goes through in one call with nobody interrupted, which is the
common case and the one the tools exist for — and it is why the paragraph
above can say there is no prompt per creation and this one can say there
is a prompt per destruction without the two contradicting each other. A
creation's prompt would always be answered yes; this one is genuinely in
doubt, which is the whole test of whether a consent gate is worth having.
Neither carries `_meta["anthropic/requiresUserInteraction"]`, and that is
the same sentence rather than a hole in it. The flag rides on the tool
*descriptor*, so it is static and per-tool: it is written at `tools/list`
time, before anyone has named an environment or said `force`, and it
cannot see whether anything is at stake. A client honouring it would put
a card in front of every call alike, so clearing six merged environments
would cost six of them — the dialog per environment this replaces, moved
one layer up. The gate these two keep is the IDE's own `Confirm`, which
asks on the `force` path only, names the branches and the commit counts,
and fails closed when there is nobody to ask. What the descriptor does
say is `destructiveHint`, which is what a client needs in order to decide
whether to run one unasked.

**The container starts first, and the agent starts inside it** (David,
2026-09-08: "outside the personal env, the container should be started
before the agent starts"). `issue_start` used to leave it stopped, so a
sub-agent began outside its container, in safe mode, and moved in later
if the user pressed Start — a topology nobody wanted, paid for with a
respawn and a `session/load`, and one the coordinator's own brief already
contradicted by telling it that `issue_start` "builds the environment's
container". Now the clone's container comes up, the agent is held back
until it does (`ChatPane::hold_for_container`), and the first prompt
queues in the meantime. If it cannot come up — no podman at this rung, a
build that fails — the agent starts outside it and says so in the chat,
which is what the rung below the containers has always done.

The prompt half of that sentence was not true for the first nine starts:
the ordering held the agent back and `submit_prompt` refused anything
that arrived while it waited, so the brief was dropped and the start
answered "exists but did not take the issue". What holds it now — and
what brings it back when the container is up but podman will still not
exec into it — is above, under "sending a message to its chat" (i-0011).

What this does NOT hand over is configuration authority. The consent this
paragraph used to rest on is `devcontainer_reload`'s, and that gate is
about a config that has **drifted** from the running container — the
agent-authored case, which is the whole of the risk (CLAUDE.md →
"configuration authority is execution authority"). A container started at
creation applies the config as cloned, which is the user's own, from
their own checkout, already running in their own environment. The agent
has written nothing yet; the ordering is what guarantees that. What the
user gives up is starting each sub-agent's container by hand, so a repo
whose committed lifecycle hooks are hostile runs them once per
environment rather than once — the same hooks, more times, still gated by
`taste_devcontainer::security`, and never a config an agent wrote.

Model choice per level is ACP session config — the orchestrator picks its
own from the pane's existing controls, and passes a `model` when creating
a sub-chat. The value is applied at the sub-session's `Ready` and
validated against what that session actually advertises.

**A model cannot be validated when the start is answered, and pretending
otherwise was a bug (i-0029).** Only a live session knows what the agent
advertises, and the container starts before the agent, so the ordinary
`issue_start` is answered while there is no session and will not be for as
long as a build takes. Holding the tool call open for that is not an
option. So there are two branches and two honest answers. Where a session
is already up — the user's own environment, a rung with nothing to wait
for — the promise holds as written: an unknown id is refused by naming the
advertised ones, and the chat is left created and *unprompted* rather than
quietly running on a different model. Where the agent is held for its
container, the reply carries the choice as `model_pending` rather than
`model`, says so in its note, and the verdict arrives at `chat_status`,
which reports four things that used to be one nullable `model`: the model
the session is running, a choice nothing has confirmed yet, a choice the
agent refused, and the ids it advertises. The refusal is also a note in
the sub-chat's transcript — but a transcript nobody reads is where this
defect lived for five starts, so the status is the surface of record.

The failure mode that produced the issue is worth naming, because it will
recur: a model id is a value in one agent's list, and the ids look like
family names without being them. `opus` and `fable` are both plausible and
both wrong for a list holding `opus[1m]` and `claude-fable-5-1[1m]`.
Matching is exact, deliberately — a near miss resolved generously is a
chat running a model nobody chose. What the
pinned Claude Code adapter advertises today, read off a live session by
`taste-acp/tests/orchestrator.rs`: option `model` with values `default`,
`opus[1m]`, `sonnet`, `sonnet[1m]`, `haiku` (alongside `mode`, `effort`
and `fast`, which the IDE renders but does not yet let an orchestrator
set per sub-chat) — plus the Fable row the proxy puts back. Claude Code
lists a subscription's Fable model only when it holds the account's login
itself, and behind the proxy it holds a placeholder, so the IDE adds that
one entry through Claude Code's documented custom-picker variables
(`taste_acp::authproxy::spawn_env`). Which model is the proxy's to know,
not the IDE's to remember: it asks the documented Models API what the
credential can run and offers the newest model above Opus in that list
(`taste_authproxy::models`), cached in the IDE's state so the first spawn
of a launch has last time's answer; an account with nothing above Opus
gets no row, because Claude Code's own picker is already complete for it.

The listing follows the credential, not the launch. A project with no
credential yet cannot be asked at start-up, so the first turn that goes
through — the moment the credential is known to work — reads it, off the
request's path, and a 401 forgets what was read so the next working turn
reads it for whichever account the re-provision named. A read that changes
the top tier reaches the app (`Event::ModelsRefreshed`), and every Claude
Code pane compares the row its spawn was given with the row a spawn would
add now: a pane that is missing one respawns onto the same conversation
(`session/load`, as relocation does) once its turn is over, and says so in
its transcript. Without that, a project provisioned after the IDE opened
stopped at Opus until a restart (David, 2026-09-16: "Make it properly
freshen the list once authorized to connect to Claude Code").

**The custom model is not in that list; it is an agent.** `issue_start`
takes `agent: "claude-code-custom"` for a chat on the endpoint configured for the project
(above), and such a chat takes no `model`: `llama-server` serves the one
model it loaded whatever name the request carries, so the model name in
the request is not a choice anybody is making, and a value passed anyway
is refused in the chat's transcript and in `chat_status` like any value
an agent does not advertise. Which host a chat spends on is therefore
decided once, when it is opened, and the orchestrator can mix the two
freely — a custom chat and a plain one in the same environment.

The alternative was available and was rejected. Claude Code's documented
custom-picker variables would take a custom id happily ("any string your
API endpoint accepts"), so the custom model *could* have been a value the
agent really advertised — but there is exactly one such row and the proxy
already spends it on the account's top tier, so buying the custom entry
would cost the Fable entry, for every user who owns a custom model and
most of the time is not using it. The custom variant gets no top-tier
row either, since the account's listing says nothing about that server.

Sub-chat permission prompts still surface in their own tabs to the user;
the orchestrator cannot approve on the user's behalf, and there is **no
tool that would let it** — `chat_status` reporting `awaiting-permission`
is how it learns to tell the user instead.

**The coordinator sits at the hub.** It is the primary's chat, and the
primary's checkout is the user's — the one every `publish` lands in — so
what a worker publishes is in front of the coordinator the moment it
lands, with no pull: `review_list` for where each environment stands, and
`git log` / `git diff` over `agents/<env>` in its own checkout for the
work itself. It has no clone of its own to integrate in (`publish` and
`update_from_main` are refused on the primary's socket, as they always
were), and that is the point: integration is a merge in the user's
checkout — the coordinator's own `git merge` of `agents/<env>` into the
user's branch, since that checkout is where it works — or, for work that
needs its own build and tests first, an *integration issue* the
coordinator files and starts like any other,
whose environment pulls the `agents/*` refs down through
`update_from_main` (which carries them — a Phase 3 requirement) and
publishes the combined result as its own branch of record. Phase 6 added
no git machinery for this and the simplification removed none.

**The IDE wakes the coordinator to review.** When an environment's agent
flags its work (`EnvironmentReviewChanged`, the review state `flagged`),
the window sends the primary's chat a prompt naming the environment and
its branch of record: call `review_list`, read the branch against the
user's in your checkout, merge it and complete the issue if it passes
(`issue_update state: completed`, which is verified against the merge),
or send the agent what to fix if not, and say which. Mid-turn it queues
like any other prompt; with no agent in the primary nobody is woken and
the user reviews alone, as they always could. The push is the user's.

**…and to triage what lands on the backlog.** The other wake-up is a new
item on the queue (`Event::IssueFiled`, David, 2026-09-08: "Wake up the
coodinator agent whenever a new item is added to the backlog. It can
decide what to do"): the coordinator is sent the id and title and told to
do whichever of its moves the item actually calls for — reorder it if it
outranks what sits above it, start it if it is ready and there is room
under the cap, link or decline it if the queue already covers it, or
leave it and say why — and to file nothing in reply.

Not its own filings. The event carries **who filed it**, published where
the issue is written rather than derived from a re-read of the ref,
because the ref cannot tell the coordinator's filing from the user's
(both carry `primary` as the reporter) and that is the whole of the
question. `by: None` is the user, in their own composer — the one filer
that is not an environment, and the one most worth waking for. A filing
the coordinator did itself is dropped: being told about the issue it just
wrote is a turn spent to learn nothing, and a loop if the reply files
another. An item the user files *and starts* in one gesture is dropped
too — they have already decided what happens to it.

**…and restarts it when it goes SILENT — if the user asked for that.**
The watchdog is a per-chat switch (chat Settings › **Restart when
silent**, `ChatEntry::restart_when_silent`) and it ships **off** (David,
2026-09-09: "disable it by default"). The asymmetry is the reason: waking
is additive and visible — a prompt lands in the chat and the user can
read it — while respawning kills a turn in the one chat the user talks to
themselves, so the IDE does not do it unbidden. With the switch off the
wake-up is still sent and nothing watches the clock afterwards; a wake-up
that could not be *sent* is noted in the transcript instead of retried.
The switch is only shown on the primary's chat, since that is the only
one the IDE ever wakes.

With it on: `coordinator.rs` reads the chat's own facts after ten
minutes (`ANSWER_DEADLINE`), and if nothing at all has happened in there
since — no chunk, no prompt, no turn ending, all of which
`ChatPane::touch` records — the IDE respawns the coordinator with its
conversation (`session/load`, the relocation mechanism), notes the
restart and the reason in the transcript, and asks again with a pointer
at the backlog and the review list, which are the high-level state a
fresh session picks things up from.

The deadline measures **silence, not elapsed time**, and it did not
always: `Streaming` was a restart reason on its own, and "did the errand
happen" was only asked of an idle chat. Between them those two restarted
the coordinator mid-conversation every ten minutes (David, 2026-09-08:
"the main chat gets restarted every 10 minutes because it's not properly
watching for turn-taking/chat activity") — and the coordinator's chat is
the one the *user* talks to, so what a respawn threw away was often the
user's own turn. A turn that ended after the wake-up closes the watch
whatever the chat is doing now; a chat that has done anything within the
deadline re-arms it, on the same restart count, because waiting for a
chat that is working is not a failed attempt at anything. The errand is
not lost by waiting: its prompt is already in the chat's queue and lands
when the conversation next comes up for air. What restarts the
coordinator is ten minutes of nothing, which is the wedge the deadline
was built for and the only thing a respawn actually fixes. No toast: the user may be asleep, and the chat is where the story
is told (David, 2026-09-06: "do the restart automatically … just note it
in the chat"). A wake-up that cannot be sent at all restarts at once. A
chat sitting on a permission prompt is not restarted — only the user can
answer it, and the card is already there; the note says so. After two
restarts the IDE stops and leaves a note that the errand needs the user.
The same note-in-the-chat is written when the user starts a new session
from the chat's settings, marking where the agent's memory now begins.

**An exhausted allowance stops what the IDE would start by itself.** The
credential proxy sees every refusal the account issues
(`QuotaSnapshot::exhausted`), and while one stands the IDE starts nothing
new on its own: either wake-up becomes a toast with the wake as a
button, and `issue_start` and `chat_send` are refused on the strip side
with a message telling the agent to stop and tell the user
(`Chats::allowance_exhausted`; David, 2026-09-06: "Require user
intervention to continue running if session allowances are exhausted").
The user's own prompts are not gated — typing one is the intervention.

**The coordinator's acts are cards the user can read at a glance.** Its
tool calls that *do* something — `issue_create`, `issue_start`,
`issue_update` (completed, which is merged; declined; reopened),
`issue_reorder`, `chat_send` — render in its chat as headline cards
(`chat.rs::act_kind`): an accent border, a glyph for the kind, and one
sentence written from the call's arguments and answer ("Filed i-0012 · The
composer loses…", "Started i-0012 · Claude Code · opus[1m]", "Completed
i-0007 · merged", "Declined i-0009", "Moved i-0012 to the top", "Prompted
i-0004 · …"), rewritten as the answer lands. Reads and shells keep the
plain card. `TASTE_PROBE_CHAT=acts` is that transcript, posed.

**The star is deliberate: no direct env→env channel, even mediated.**
Everything anyone integrates is first a ref in the user's checkout, so
the user's visibility is total and unpublished-work accounting on destroy
stays simple. The coordinator holds no special git authority — the extra
capability rides on its MCP socket, and its checkout is the user's, not a
privileged clone.

## Issues: a ref, not a service

**Shipped.** Issue tracking lives at `refs/issues/queue` in the main
checkout — no database, no server, nothing in the working tree. One
directory per issue: `issues/<id>/issue.md` (front-matter + markdown
body) with comments as sibling files under `comments/`. Three storage
choices are load-bearing:

- **The path is the id.** No `id:` in the front-matter, because two
  places that must agree eventually do not.
- **The start records its settings.** `started_by:` says who claimed the
  issue, and beside it `agent:` and `model:` say what the work began
  under — written by the start that wins (`issue_start_with`), from the
  chat the strip actually brought up, never from the request's wish. So
  the settings an issue was worked under travel with the issue and its
  branch in the ref, not with one machine's IDE state (David, 2026-09-06:
  "Do we at least persist those agent settings in git on a per-branch
  (read: per-issue) basis?" — now yes). What a chat is switched to later
  is the chat's; the issue keeps what it began with.
- **Comments are files, not appended sections.** Concurrent commenters
  touch disjoint paths, so a compare-and-swap loser re-reads, re-numbers
  and re-applies rather than rewriting someone else's prose — and a
  comment shows up in review as an added file, not a hunk in the middle
  of a paragraph.
- **Ids are short, random, and never reused** (`i-k7m2qx`: `i-` and six
  of `[a-z0-9]`), drawn inside the retry loop and re-drawn if the ref
  already holds the draw. Random rather than sequential because the ref
  is carried between checkouts on several machines, and two machines
  filing from the same tip must merge rather than collide (David,
  2026-09-16: "Issues shouldn't use a sequence of IDs but some [a-z0-9]
  identifier that can merge new issues without likely collision"). The
  sequence era's ids (`i-0001`) stay valid where they are. A deleted
  issue leaves nothing behind: with 36⁶ ids and no reuse, a reference to
  an id the ref no longer holds is read as a reference to a deleted issue
  wherever it appears (David, 2026-09-16: "We don't need a mergeable
  tombstone list"). A UUID would dodge the race by being unreadable; six
  lowercase characters still fit in a chat message and a branch name.

One more file sits beside them on the same ref: **`order`**, one issue id
per line, top of the queue first. The queue is a **backlog**, and its
order is the user's to author.

One file rather than a `position:` per issue, and that is what makes it
work: ordering is a statement about the *list* — moving one issue up moves
another down — so a per-issue field would need N writes to say one thing,
and two landing out of order would leave two issues claiming one place.
One file is one compare-and-swap, and the loser of a race re-reads the
winner's list and re-applies its move to it. The file is advisory in one
direction only: ids in it that no longer exist are skipped, and issues it
does not mention append in id order — so an untouched queue reads exactly
as it did before there was an order file, and an issue created during a
reorder cannot be lost.

Five MCP tools — `issue_list`, `issue_status`, `issue_create`,
`issue_update`, `issue_link` — are served on **every** environment
socket, the primary's included, because the user's own agent files
issues too; `issue_start` and `issue_reorder` are the coordinator's
alone — one makes a world, the other rewrites the user's order. What the socket decides is not whether they exist but who the
caller is: a comment's author is the accept environment, never a
parameter, and who started an issue is the store's own identity
(`taste_git::starter_identity`, user@host), because the environment is
the issue's and no longer names anyone.

**Ordering, editing and deleting are the user's, and are deliberately not
MCP tools.** Agents create and start; the person with the queue in front
of them decides what matters next, retitles what was filed badly, and
unmakes mistakes. `issue_move`, `issue_reorder`, `issue_delete` and the
title/label half of `IssueChange` are IDE-side functions for the
environments tab, compare-and-swap like every other write on the ref.
(`issue_reorder` is the coordinator's since 2026-09-06 — its brief says
to keep the queue in the user's order and say why when it moves
something — and only the coordinator's, because a tool that lets a worker
promote its own issue above the user's is exactly the one not to serve on
a worker's socket.)

Durability rides the user's own push: the IDE's push includes
`refs/issues/queue:refs/issues/queue` when the ref exists, and is
byte-identical to the old push until it does. Sync fetches the remote's
ref into a tracking ref and fast-forwards the local one when that is
clean; when both sides moved it says so in one line and changes nothing.
That is the compare-and-swap problem across two machines, and a merge UI
is not the alpha's answer to it. Agents never push it anywhere.

**Four durable states, and only one of them is written down.** An issue
is **Queued** (filed, nobody has started it), **Started** (somebody did,
and its environment is its row), **Completed** (done, and its work is
merged) or **Declined** (it will not be done — and the record stays, which
is what separates declining from deleting). The row the user reads has
one state derived from those and the environment's runtime
(`taste_core::work`): queued, starting, working, waiting, failed, stopped,
review, completed, declined.

Only the *resolution* is on the `state:` line: `open`, `completed` or
`declined`. Started is derived from `started_by`, because that is already
where "who started it" lives, and a stored second copy is a mechanism that
can disagree with the first — the one that drifts is always the one nobody
is looking at. That also makes the format read forward:
`state: closed`, everything written before there was a second way to end,
parses as Completed because that is what it meant. Nothing migrates and
nothing resets a ref full of the user's own prose.

Declining exists because a queue that could only be closed as "done" had
one honest way to say "we are not doing this", and it was `issue_delete` —
which takes the id away and with it any way to find out the idea was ever
had, let alone why it was refused. A decision is worth keeping. So the
fourth state is the decision, written where the next person to have the
same idea will find it.

**The lifecycle the tools carry** (the loop is: the user and the
coordinator write issues; worker agents — any ACP agent, any lab —
pick them up; the coordinator completes them once the work is merged, and
the user declines what is not going to happen):

- **Starting an issue is the env↔issue link, and there is nothing to
  draw twice.** The environment is named by the issue, so from the issue
  you have the environment and from the environment you have the issue
  without a lookup; `started_issues_for` is the id itself. The second
  starter's compare-and-swap fails, it re-reads, and it is told who holds
  it. Push dispatch (the coordinator's `issue_start`) and pull dispatch
  (the user's Start in the composer) are the same operation from two
  ends. One issue, one environment: follow-up work found while working an
  issue is a new issue, filed with `issue_create` and either started as its
  own world or left queued for the user — which is what "issues are how
  work outlives a conversation" already asks for.
- **The user's Start drafts the brief; the coordinator's sends it**
  (`taste_core::orchestration::start_brief`). The coordinator's
  `issue_start` hands the issue to the agent at once — supervision at the
  orchestrator level is a started issue worked without anyone typing. The
  user's Start (the backlog row's, the file tree's, the editor's play)
  brings the environment up with its agent idle and puts the same brief in
  Dispatch, aimed at that environment: Enter hands the issue over, two
  keystrokes where there was one, and a draft deleted or ignored leaves
  the environment the user's (David, 2026-11-15: "I want to be able to
  work in these other environments without an agent taking over"). The
  draft is in the box only while the panes are aimed at its environment,
  parked while they are elsewhere, and never written over words the user
  already has there — it waits for the next arrival with the box empty
  (`compose::Handoffs`); the Dispatch header names it ("i-0007's brief,
  unsent") while it is there. Until the draft is sent the chat keeps the
  issue as withheld (`ChatEntry::withheld_brief`, in workspace state, so a
  restart and a `session/load` keep it), and the first prompt of each
  session there carries a short preamble instead of the brief: the issue,
  its branch of record, and that the user is working here — do what they
  ask, publish when asked, and `ready: true` only when they ask
  (`issue_assist_preamble`). A message of the user's own sent there ends
  the parked draft. Starting an environment that already exists — stopped,
  or on the other side — drafts and sends nothing.

  An earlier round had environments with generated names that *claimed*
  issues, and two panels each drawing one end of the claim. The claim was
  the model waiting to be noticed.
- **Destroying an environment hands its issue back**, with a comment
  saying why. An issue started in a world that no longer exists is not
  free for anyone else and looks, in the queue, exactly like work in
  progress — silence there is worse than either alternative. A released
  issue goes back to **Queued**, which is the same path a
  rejected review takes: rejecting is a judgment about the work, not about
  the need, so the issue is not declined for it. The need survives its
  first attempt; the comment trail says what was already tried.
- **Completing requires verified mergedness, not belief** — and the check
  is in the *tool*, not in an agent's good intentions. The branches
  checked are the issue's explicit links **and the branch of record of the
  issue's own environment** (`agents/<issue>`), so starting an issue and
  publishing unmerged work holds the close whether or not anyone called
  `issue_link`.
  It is the same `taste_git::Mergedness` the review lifecycle asks
  (`ahead == 0` against the user's current branch); otherwise the call is
  refused, naming the branch and its ahead count, and nothing is written.
  An issue with no branches behind it completes freely: not every issue
  produces code, and an environment that has never published is not
  evidence of anything. Links record the branch tip as
  well as its name, because the honest workflow merges and then deletes
  the branch — without the tip, that issue would be unclosable forever.
- **Declining requires nothing, and that is not a hole in the gate.** The
  gate asks whether the work is in the target branch; a decline says there
  will be no work, so there is nothing to verify and demanding evidence
  would only make the honest answer unwritable. It is not a way around the
  gate either: it changes what the issue *claims* — from "this was done" to
  "this was decided against" — and an agent that declined its way out of
  unmerged work would be writing that decision down under its own name.
  Same transaction as every other end, and the comment is not optional:
  `issue_decline` writes `Declined: <reason>`, which is what the backlog's
  state tooltip reads back.
- **The user authors in the backlog**, in the file-tree flank. It was a
  section of the console's environment tab, which put a *workspace* fact
  inside the pane that is about the environment you are in, behind a tab
  you had to switch to; then a second panel under the Environments panel;
  and since 2026-09-05 it is the panel — the fleet is its started rows.

  It is **permanent**: it names where you are, and an indicator a panel
  can displace is not an indicator. Rows with an environment come first,
  then the queue in the `order` file's order, then the resolved. A row
  with an environment carries the environment's marks; a row without one
  carries **a state glyph and a title**, nothing else. Three of the glyphs
  are one checkbox at three points of its life (empty, dashed for
  "started, but not here", ticked); Declined leaves the family for a
  circle-and-slash, because it is not a checkbox outcome, and its title is
  struck through. Every row is two lines — the title, and what the work is
  doing — so a started row has room for its state line and marks, and a
  queued one says how long it has waited. Only a started row is at full
  strength: weight rather than hue, because this flank already
  spends colour on traffic lights. The claiming environment is on the
  glyph's tooltip, in the name the panel above uses for it — one fleet
  assembly, so the two surfaces cannot disagree about what a world is
  called.

  A row is **not activatable**. It used to be: clicking a claimed issue
  aimed every pane in the window at the environment holding it, which is a
  jump with no affordance, off a row that looked exactly like the unclaimed
  rows around it. Selecting an issue selects the issue.

  A row is reordered by **dragging it** where you want it, or from the
  row's **own context menu** — move to top, up, down, to bottom, then edit,
  decline and delete in a section of their own. Right-click, long-press, or
  the Menu key on the focused row, because an action reachable only by
  pointer is not reachable. An action that is meaningless on a row (the top
  row cannot move up; an issue that already ended cannot be declined) is
  shown disabled rather than hidden: an item that vanishes teaches a
  different menu each time, where an insensitive one teaches the reader
  where in the list they are and what has already been decided.

  The rows carried six hover buttons once, and the reason they are gone is
  worth keeping. Every defect they had came from one place: a control that
  appears under the pointer, on a list that **rebuilds itself whenever
  anything writes**. The click destroyed the very button handling it, so
  the reveal (`:hover`, `:focus-within`) died with it, the keyboard lost
  its focus outright, and — because the rows had just re-sorted — the row
  that swapped into that spot got the second click. Worse, the delete
  confirmation appeared in the exact slot the delete button had occupied,
  wearing the same trash glyph, so a double-click destroyed an issue
  having asked nothing. A drag has none of this: the gesture ends before
  anything rebuilds, and it says where the row is going by putting it
  there. The menu is built per summoning and dismissed before the write it
  starts, so nothing it holds can be disposed under it. In both, **the row
  identity is the issue id, never a list index** — an index means
  something different the instant the list moves, which is exactly when
  these actions are used.

  The `+` opens an **inline composer** — title and body, in the backlog's
  own intervention panel under its list, no modal, the same convention the
  file tree's dirty-file flows follow under the file list, and the same
  slot the console's rename, destroy and reject ask in — and Edit opens a
  Save composer in that slot.
  The menu also carries what only makes sense pointed at one row's
  *environment*: Open Review, Rename and Nuke, in a section of their own
  that a row without an environment does not get at all. **Decline sits
  directly above Delete** in the menu
  because they are the same gesture with opposite consequences, and the
  choice should be one item apart: declining keeps the record and is
  undoable, deleting takes the id away for good. So deleting confirms
  **inline on the row** — arriving from a menu that is already dismissed,
  which is why the confirmation can no longer appear under a pointer that
  has not moved — and declining does not: there is no honest undo for a
  delete on the issues
  ref, because the id cannot come back, and a toast offering one would be a
  lie. Every write is off the
  main thread and optimistic: the row moves now, the compare-and-swap
  follows, and the refresh is the correction. A write that loses its race
  is re-read by `taste-git`'s retry, so what lands is the winner's list. A
  write that *failed* is put back by the panel itself — the refresh cannot
  do it, because git still says what it said before and every reader of
  the queue is equality-guarded, so nothing would announce and the row
  would stay where the gesture optimistically put it.
- The queue joins `fleet::snapshot`, so the gadget card, the varlink
  socket and the console cannot disagree about how much is open. It is
  the one number there that is not a sum over the rows — an unclaimed
  issue belongs to no environment — which is why the read model went to
  **version 2** with `openIssues` rather than deriving it.
- Worker agents from other providers participate fully — issues, publish,
  per-env exec are all IDE-served MCP, agent-agnostic. Their one
  asymmetry is auth: no proxy for their providers yet, so they keep
  their own credentials and the outside-confined topology.

**What the ref substrate had to learn.** A compare-and-swap has to be
against the tip the *decision* was made on. `commit_to_ref` re-read the
ref for itself, which is right for a write whose content is fixed and
wrong for every write here: an id allocated as "one past the highest on
this tree", committed onto whatever tree arrived meanwhile, produces a
well-formed chain in which the second writer's `issues/i-0001/issue.md`
lands on top of the first writer's, with no conflict reported anywhere.
`commit_to_ref_at` takes the expected tip. Two smaller ones came with
it: `Repository::reference(force: false)` tests availability *before* it
locks, so ref writes go through a transaction now; and libgit2 caches
references per handle, so the check under the lock reads through a
handle opened for it — a stale read under a lock is a lock that does
nothing.

## Trust model deltas

Restated against ARCHITECTURE.md's trust model, which otherwise stands:

  **The composer is the chat's, and it lives in a panel** (2026-09-06;
  `composer.rs`). The header's **+** (New issue) opens it in the backlog's
  intervention slot — a panel under its list, the shape every one-shot
  flow in the files area uses under the file list — for a new issue only:
  the first line is the title, the rest
  the body, `+` attaches (a selection, the active file, a file, an image;
  drop or paste works too), the microphone dictates into the field, and
  the pill is **Create** — Ctrl+Enter creates, and the panel closes. There
  is no permanent field under the list any more (David: "Drop the
  chat-style compose panel entirely from the backlog … If I don't actually
  want the item, I'll just delete it"); Ctrl+Shift+I opens the panel and
  dictates. The composer is never repurposed for editing, because the
  issue being written may be half-typed when a row is clicked. Existing issues
  are acted on from the header's right: **Start** (a queued issue),
  **Stop** (a running environment), **Delete** (asked on the row; for a
  row with an environment, the console's destroy intervention). The row's
  menu keeps Edit, Decline and Delete, and Edit opens the same composer in
  a popover on the row with Save as its pill. Attachments are written into
  the issue's directory on the ref and read back by agents with
  `issue_attachment`. This replaced a card composer with two fields that
  opened on demand and could not attach anything.

- **The host boundary is unchanged and still the line.** Environment
  clones are IDE-owned state directories; a container sees exactly one
  host path — its own clone — plus its own sockets and volumes. Nothing
  gains reach into `$HOME` beyond what the workspace bind already meant.
- **"Read-only remote git" refines to: real remotes are read-only,
  inter-repo flows are IDE-mediated.** Agents gain no credentials and no
  push targets; "push" is a tool call the IDE fulfills by fetching.
- **"The agent holds no credentials" becomes literally true** (proxy) —
  and is a *prerequisite*, not a follow-up, because relocation without it
  is a regression against today's accidental-but-real separation of repo
  code from the token.
- **One principal per environment, not one principal globally.** Agent
  and repo code remain one principal *within* an environment; separate
  environments are separate worlds that meet only through the review
  lifecycle and the issues ref, both IDE-mediated. An agent environment gone
  hostile can burn its own clone and its own container, and nothing
  else.
- **The ACP terminal extension becomes served wherever the agent
  relocates** — container mode and, since the baseline shipped, safe mode
  too (unserved only at the rung below both, which has no exec target to
  relocate into). ARCHITECTURE.md's "no third route to a process" holds
  where it was argued — the outside-confined topology. Inside an
  environment the agent already executes beside the files; the extension
  trades nothing and buys the user live visibility of every command the
  agent runs.
- **The orchestration tools that act are execution authority** —
  `issue_start` spawns an agent that will run code in a container, and
  `chat_send` prompts one, and `issue_reorder` rewrites the user's order.
  Those are confined to the coordinator's socket — the primary's (absent
  from `tools/list` elsewhere, and refused by the arm besides); the reads are every socket's, and container creation stays
  subject to the same
  user-consent gates as today's `devcontainer_reload`: `issue_start`
  starts the clone's container from the config as cloned — the user's own,
  which their own environment already runs — and a config that has since
  drifted still needs the user, which is the case that gate is for.
  What bounds the tool itself is a resource ceiling, not a dialog, because
  a prompt per creation is a prompt whose only answer is yes. There are
  three: `MAX_ORCHESTRATED_ENVIRONMENTS`, counted over the environments
  actually running; `MAX_ORCHESTRATED_DISK_BYTES`, summed over what their
  clones take on disk; and `MIN_FREE_DISK_BYTES`, which is not about the
  agents at all but about the volume those clones are written to, asked of
  the kernel on the request itself, because a disk filled by the user's own
  build output is still a disk nothing can be cloned onto — each refused by
  naming its number, what is held against it, and what to do about it.
  `devcontainer_reload` answers to all three, since restarting a stopped
  environment spends exactly what creating one does.

## The substrate: where containers run

Decided 2026-08-31, spiked (`docs/spikes/vm-substrate.md`), shipped
2026-09-01. Agent activity should sit behind KVM, not only rootless
podman — the trust model's "kernel escapes are out of scope" line gets
retired once N autonomous agents run semi-unattended. The requirements
that shaped it:

- **Container builds run in the VM too, not just containers.** The build
  executes repo-supplied `RUN` steps — the earliest and least-confined
  untrusted-code path in the system — so any substrate that covers runs
  but not builds misses the sharpest edge.
- Devcontainer compatibility is non-negotiable (same devcontainer.json,
  same images); rootless is non-negotiable.

The spike settled the candidate question — **`podman machine`, for
everything, and no `krun` variant**. krun was disqualified on capability
rather than speed: it cannot `podman exec`, which is the transport the
environment channel, relocation, `ide_exec` and live shells all ride; it
cannot run systemd as PID 1; and it ignores `containerUser`/keep-id,
which is a devcontainer-compatibility break. Read the spike for the
numbers.

**What shipped is not a machine feature. It is a connection
abstraction.** The output of the whole subsystem is a
`taste_core::PodmanTarget` — a name podman knows — and every podman
invocation in the IDE composes against one. That choice is what makes
the providers below peers rather than special cases:

| Provider | Containers run | Reached by | Status |
| --- | --- | --- | --- |
| `Vm` | a VM the IDE provisioned for this workspace, behind KVM | the connection the provisioner registered | **the default**, shipped 2026-09-21 |
| `Remote` | a host with podman the IDE was pointed at | a connection over ssh | transport shipped, adopted not provisioned |
| `None` | nowhere | nothing; every start is refused with the reason | what a host without a provisioner gets |
| cloud | a host the IDE provisions in the project's GCP | the connection the provisioner registered, over an IAP tunnel | shipped 2026-10-03, as a `Vm` whose `cloud` says where (`taste_devcontainer::cloud`) |

A cloud VM is not a fourth kind of thing. A provisioner authenticates to
GCP/AWS/Azure, creates a host, registers a connection, and hands back a
VM. Provisioning reduces to **produce a connection**, and nothing
downstream learns a new word — which is the point of not adding a `--vm`
flag. It is also what makes the end state David named reachable: the
*coordinator* environment running persistently on a cloud VM is a
coordinator whose substrate is a connection that outlives the IDE
process.

**Two providers this table used to have are gone** (2026-09-21). `Local`
— the user's own rootless podman, where every container ran before any of
this existed and where the ladder ended when nothing else answered — and
`Machine`, a `podman machine` named `taste-ide` that the IDE adopted if
one existed (the spike's candidate; `docs/spikes/vm-substrate.md` has the
numbers and the `krun` disqualification). Both were rungs below VM
isolation, and there is no rung below VM isolation once it runs (David,
2026-09-17). What a `podman machine` withheld — a network backend the IDE
controls, sizing it can change, a definition it can read back — is what
user-session libvirt gives, so the machine had nothing left to be for.
The host's own podman survives in one place: `Substrate::host_for_tests`,
for the suites that exercise the container lifecycle without a
hypervisor, and the ladder never resolves to it.

### How the provider is chosen — convention, not configuration

1. the connection named by `TASTE_PODMAN_CONNECTION`, if set (a host you
   registered yourself with `podman system connection add`, adopted
   rather than provisioned, and the seam a remote provisioner terminates
   at);
2. otherwise a VM from this workspace's **pool** — one libvirt has for it,
   brought up, or a new one made when it has none and the host has room.
   Provisioning is automatic: configuring nothing is choosing the default
   provisioner, user-session libvirt;
3. otherwise **nothing**. The environments do not start, and each says
   which provisioner is missing or failed and why.

There is no substrate setting, no sizing knob, and no per-project
substrate. VM sizing is IDE-decided and derived from the host
(`taste_devcontainer::sizing`): vCPUs are every thread of the host's but
two, which are the desktop's, memory a third of host RAM clamped to 4–16 GiB, the disk a sparse
overlay on the shared base image that starts at 12 GiB and grows as it fills, and a VM is refused when the disk has
under 20 GiB free or when the running VMs plus this one would take the
host past its reserve (`sizing::room_for`). Memory is creation-time: a VM
is never given more of the one commitment, because a VM is never updated
— it is replaced, and its environments restored into the replacement (see
"Uncommitted work, backups, and artifacts"). The other two grow in place
when the host can give more: the disk by a step when its guest is short
of space and the host has room (`sizing::grown_disk_gib`), and the vCPUs before a boot when the sizing
gives more than the VM has (`LibvirtSession::grow_vcpus`), since a vCPU
idle costs the host nothing.

**Never degrade silently — and there is nothing to degrade to.** A VM
that exists for this workspace and will not come up, a connection the
user named that does not answer, a VM that could not be made, a host with
no room: each is a note — toast and app log — because the user did not
get what they chose, and each leaves the workspace's substrate at `None`,
so every environment refuses to start with that reason on its row
(`Supervisor::reload` → `SupervisorState::Failed`). A host with no libvirt
at all is a log line and the same refusal: nothing was chosen, so nothing
is shouted, but nothing runs either. The rows say what is missing, and
"Host packaging, settled" below says how to supply it.

### The pool, concretely

- **A workspace has a pool of VMs, not one VM**, named
  `taste-<workspace-key>-<six characters>` — entropy, not a counter
  (David, 2026-09-20: "I don't want to deal with a counter") — and
  enumerated from libvirt by that prefix, so there is no list to keep in
  step with the hypervisor's. Environments are placed across the pool by
  **fit** (`Pool::place`): each environment has a **grant**
  (`config::Grant`) — its devcontainer.json's `hostRequirements` (`cpus`,
  `memory`), or 4 GiB when it says nothing (David, 2026-09-21: "a fine
  default grant"), or 2 GiB for the baseline — and the grant's memory is
  real: `podman run` carries it as `--memory` and `--memory-swap`, so what
  the pool plans by is what the container runs under. **CPU follows
  memory**: placement counts memory alone, a contended VM is ordered by
  the weights below, and a container sees one CPU for each GiB of its
  memory, never fewer than two (`Grant::cpu_ceiling`), because a build
  sizes its jobs by the CPUs it sees and its jobs are what take the
  memory. A fixed two-CPU cap had a Bevy build on two of a VM's eight
  vCPUs (David, 2026-10-17: "Unlike memory pressure, CPU pressure isn't
  catastrophic"); no cap at all had cargo running fourteen jobs in four
  GiB, the container stalled on memory nine tenths of the time and its
  agent unable to start. More memory in `hostRequirements` is more of
  both. A VM's capacity is its size less a reserve for the guest and its
  keeper, and what is placed on it counts only while it RUNS — an idle
  environment is a checkout and nothing else, so nine mostly idle
  environments pack onto one VM rather than booting three; the fullest VM
  the grant still fits in takes the environment; when it fits nowhere a
  new VM is made if the host has room, and refused otherwise — never oversubscribed, because a VM's
  capacity is why a workspace has several ("some aspects of capacity
  don't scale linearly"). A grant no VM of this host's size could hold is
  refused by name. The Resources row shows each container's grant beside
  the VM's numbers. **The primary comes first** (David, 2026-09-21): its
  grant is reserved on its VM whether or not it is running, so agents fill
  what is left and never what is its; and on a contended VM its container
  weighs four times an agent's for CPU (`--cpu-shares`), holds its whole
  grant as a memory floor (`--memory-reservation`, cgroup `memory.low`).
  Agent containers carry `--oom-score-adj 500`, which reaches only their
  first process, `sleep infinity`: everything a `podman exec` starts takes
  the score the VM's podman service started with, not the container's
  (measured 2026-11-17), so it is not what decides who the OOM killer
  takes. A VM serves one workspace only.
- **The OOM killer takes the work, never the IDE** (`taste_core::oom`;
  David, 2026-11-17: "We should take measures to not have the agent and
  IDE integrations OOM-killed"). The VM's user podman service runs at the
  kernel's maximum score, 1000 (`provision::GUEST_PODMAN_OOM`), so every
  process exec'd into a container starts as the killer's first choice:
  the agent's commands, the user's, tasks, language servers, and anything
  a later spawn site starts without knowing of this. The IDE's own
  processes lower themselves to the floor the kernel allows an
  unprivileged process — 100, which systemd writes for `user@.service` —
  before they exec: the agent and its auth forwarder (and so the MCP
  bridge it starts), the channel helper, and the keeper. In a 4 GiB
  container that is 3.6 GiB of difference, so the agent is chosen over
  the work only when the agent is what filled it. A VM that predates this
  gets the drop-in at bring-up, its podman service restarted then, before
  the IDE attaches anything, since podman reads its score once, when it
  starts; until then, and in an environment whose agent started before
  it, the old scores stand.
- **The substrate is per environment.** The registry keeps one substrate
  per VM it has brought up (`EnvironmentRegistry::substrate_for`), and an
  environment's is its VM's; the workspace's "resolved" substrate is the
  first VM, where the primary lands. At reconcile every VM a restored
  environment's checkout is in is brought up and registered, and an
  environment whose VM is gone is placed anew (below).
- **Sizing is a ceiling the host stays able to give.** Without a
  balloon, guest page cache ratcheted host RSS to the configured memory
  and never returned it (measured in the spike: 1.3 GB idle → 8.4 GB
  after one image build and one cargo build; 2026-10-26, a guest using
  1.2 GiB held 6.3 GiB). So the guest has a balloon that is never
  inflated and carries free page reporting, and a timer in it hands the
  host back the page cache gone cold and then compacts the guest's memory,
  since the balloon reports only whole 2 MiB blocks
  (`provision::GUEST_BALLOON`, `GUEST_RECLAIM_SCRIPT`): a throwaway guest
  holding 2.6 GiB after a large read went to 764 MiB, and a compaction
  gave back another 292 MiB a fragmented guest had stranded. KSM and zram
  were measured beside it and left out: 50 MiB across three agents for a
  scanner waking fifty times a second, and 40 MiB that mostly came back. What a VM holds now follows what it uses,
  but it can grow back into the rest at any moment, so placement still
  counts the configured memory whole. Each VM
  appears as its own row in the environment Resources view —
  *"taste-799f-k7m2qx — running, 12 vCPU, 10.0 GiB committed, 4.3 GiB on
  disk of 64 GiB"* — because no per-environment number can explain memory
  the VM took and disk a sparse qcow2 will not give back.
- **A launch stops the VMs nobody owns.** Before this workspace asks the
  host for room, every running Taste VM of another workspace whose window
  is gone — the domain wears another prefix, and its XML names no folder
  or nobody holds that folder's supervision lock, probed without claiming
  it — gets its ACPI shutdown, said once in a toast naming the projects;
  when the host was at capacity, the bring-up waits for them to be down
  first (David, 2026-09-22: "simply stop any local Taste IDE VMs that
  lack an active owning IDE"). Each would have stopped on its own within
  minutes; a launch wants its room now, and a VM nobody is using is the
  host's memory committed for nothing.
- **A VM is the install's that made it.** The Flatpak and a build run
  from a checkout keep their own state — the Flatpak under
  `~/.var/app/net.davidstrauss.Taste/`, as Flatpak apps do — and talk to
  the one user-session libvirt, where a domain's name says which folder
  it serves but not which install made it. Its ssh key, Ignition, and
  supervision lock are in the maker's state, out of the other's reach, so
  each install takes for its pool, sweeps, and reports only the domains
  whose disk is in its own `guests/machines` (`provision::made_here`),
  and the other's VMs for the same folder are left alone; the room check
  still counts every install's, since the memory is the host's (2026-10-06:
  the Flatpak's first launch on a folder started a build's VM for it and
  waited on a key it did not have). A domain whose key is missing anyway
  is refused when its connection is registered, with the reason.
- **VMs are cattle, and they are never updated.** The guest does not
  self-update (Zincati is off) and the IDE never reshapes one. The answer
  to a VM that is wrong, old, or gone is a fresh one from the stream's
  current base image, with its environments restored into it from what this host kept:
  each peer's refs and last snapshot. That is the restore path with its
  first callers — `EnvironmentRegistry::replace_environment` for an
  agent environment whose VM the pool no longer has, and `place_primary`
  for the primary, which seeds a fresh checkout from the folder and
  restores the peer's last snapshot when the folder is clean, or the
  folder's own uncommitted work when it is not. What a replacement costs
  is every container inside the old VM, so
  `Supervisor::reconcile_container_presence` asks whether the container
  an environment believes in still exists and reports the environment
  *down* rather than phantom-running.
- **The VMs stop with the window — two minutes after it, and on their
  own when the window never says so.** The window leaves one sleeper
  behind per workspace that, after a grace (`CLOSE_SHUTDOWN_GRACE`),
  lists the workspace's domains and sends each its ACPI shutdown — the
  list is taken when it fires, so a VM the registry never registered is
  stopped too — and a relaunch inside the grace kills the sleeper and
  finds the VMs up; before, a relaunch met a VM half-way down and paid
  for the whole shutdown and the boot after it (David, 2026-09-22: "A
  ton of time gets wasted waiting on this"). The guest carries a dead
  man's switch as well: a timer that powers it off once no ssh session
  has been established for five minutes, the IDE holding one for as long
  as it lives, so a crash, a kill, or a logout that ran no close handler
  still ends in a stopped VM ("How can we ensure the VMs shut down when
  closing the IDE"). The guest stops in seconds: Ignition sets systemd's
  stop timeouts to ten seconds per unit and fifteen for the user manager;
  a VM that predates any of this gets the files over ssh at bring-up.
  Reconcile starts the VMs again next launch, and a guest that goes down
  while the IDE waits for its sshd is said and brought back at once, not
  at the four-minute deadline. Idle-stop stops containers, never a VM. The
  Resources view's VM row has the VM's own lifecycle, in the backlog
  rows' scheme: **Stop** (its containers first, then the guest), **Start**
  (the VM, then everything in it, by reconcile), **Rebuild**, held to
  confirm — the restore path run on purpose: every environment in it is
  snapshotted afresh, the domain and its disk go,
  a fresh VM comes from the pinned image, the primary is seeded from the
  folder with its last snapshot, and every environment that was in it is
  placed anew from its peer and snapshot — and **Delete**, held to
  confirm, which is the same teardown without the replacement: what
  lived in the VM is placed across the pool's other VMs, and a new one
  is made only when the primary, or an orphan, has room nowhere else.
  The row also graphs
  the VM's CPU, memory, disk, and network over the last five minutes,
  each behind a glyph naming the resource, from one `virsh domstats`
  every five seconds. The row is there from the moment the domain is —
  a VM still booting is listed as booting while the banner says the
  workspace's VM is coming up — and every VM of the pool is listed, the
  environment's own first with its containers under it. The Logs
  section's **Virtual Machine** row is the VM's story: the provisioner's
  steps as the IDE takes them (define, start, wait for sshd and podman,
  stop, destroy), the registry's (placement, the files service, a stop
  or a rebuild by request), and the guest's own serial console followed
  from the file libvirt writes it to — the boot, kernel to sshd, as it
  happens. Rebuild and Delete snapshot every environment in the VM
  first, synced to its peer, and say in that story when a snapshot
  failed and the peer's last one restores the environment instead.
- **What the guest is**: Fedora CoreOS, pinned by release and digest
  (`taste_devcontainer::guest`), configured by Ignition
  (`provision::ignition`) once per release, into the golden base its VMs
  boot (`taste_devcontainer::golden`, "The guest, concretely" below):
  rootless podman as `core`, ssh in on a loopback
  forward passt provides, the IDE-minted host key so the VM is known
  before first boot, and nftables on the guest's own egress — internet
  allowed, RFC1918 and link-local rejected — because host-side
  enforcement needs root this design has nowhere (see "Egress policy" in
  the plan).

- **A disk left behind says whether it may go** (2026-10-11,
  `taste_devcontainer::disposable`). A VM stays on disk when its window
  closes, so the next launch is a warm boot — and the capacity check
  counts what every disk could still grow into, so a few projects opened
  once were enough for a new one to be refused a VM (43.9 GiB free,
  274.2 GiB claimed by five VMs, four idle for weeks). Only the IDE that
  owned a VM knows what is on it without booting it, so it says so, on
  disk, for every other IDE on the host (David: "leave an indication on
  disk for other IDE instances to know if the VM that was owned has no
  unique data on it … but not clutter the host disk in a way that's hard
  to clean up"). At the close, after the last snapshot and sync, each
  running VM of the workspace is looked at as it runs: every checkout
  on it, and every submodule in those, must have its HEAD, every ref tip,
  and its working tree's tree (through a throwaway index, so nothing is
  touched) in the folder's repository on this host — or, for an agent
  environment's checkout, in its peer here, where its commits and
  snapshots are fetched (held to the folder alone, no VM with an agent
  environment on it could be marked). One that passes gets
  `<domain>.disposable` beside its disk, naming the disk's inode, and a
  `<domain>.recheck` beside that. The look once stopped every container
  first, so nothing could write after it, and a relaunch inside the
  shutdown's grace found the jobs an agent had left running killed (a
  mail restore, twice). Now the deferred shutdown's sleeper runs the
  re-check just before it shuts the VM down: the same look, with the
  containers stopped then, when that costs nothing, and the marker taken
  back unless the report is byte for byte the one the close saw. A
  relaunch cancels the sleeper's whole process group, re-check included,
  and finds the containers up. Ignored files, volumes, and images are not counted: they are derived,
  and an environment is its refs plus its config. The marker is withdrawn
  before the VM is used again, in `LibvirtSession::bring_up`, the one
  path every local VM takes back into use. An IDE whose new VM does not
  fit clears marked VMs that are shut off and whose owner is not open,
  least recently used first (by the disk's modification time, which a
  running guest keeps current), until it does, then the base images no disk overlays any
  more; an unmarked disk is never touched, and the refusal names those
  kept by project, with what would mark them (opening and closing it).
  Room alone was not enough: a host with a hundred gigabytes free never
  ran short, so it kept every VM it had made (2026-10-22, 76 GiB of five
  idle VMs; David: "How can we clean up the disk of junk and keep it
  clean?"). So every launch also retires the VMs that may be cleared and
  have not run for two weeks (`disposable::retire_idle`,
  `IDLE_RETIREMENT`), never one of the workspace it is opening, and
  removes a guest image's download once its base image is verified,
  since a damaged base is fetched again rather than unpacked from a kept
  copy (`guest::drop_unpacked_downloads`).
  A running VM's disk that is short and has no room to grow makes room
  the same way (`disposable::clear_for_growth`): growth once only asked,
  so a Rails project's image build filled a 12 GiB disk with 386 GiB
  free on the host, every gibibyte of it held for fourteen other disks
  to grow into (2026-11-13). Still short, it says which unmarked VMs
  hold the room, and a build that ran out of space says that first
  rather than leaving the Dockerfile's last step looking at fault.
  A VM whose folder is gone (`Pool::stale`) is decided by the same
  marker (`disposable::clear_strays`). Marked, it held nothing the folder
  lacked when its window last closed, so whether the folder was deleted
  or moved, what was on the VM is in it or went with it on purpose: the
  VM is removed at launch, and the log says so. Unmarked, it may hold
  work found nowhere else, so each is a notice of its own — the folder,
  the space, and that it may hold work — with Remove…, which asks first,
  says what goes, and removes only a VM whose folder is still gone. Those
  were once one line naming the domains and a `virsh undefine` to type
  (David, 2026-11-13: "Not helpful").

### What did not change, and why that is the result

Per-environment volumes were already the design, and the spike showed
they are load-bearing rather than an optimization: moving `target/` off
the shared filesystem into a VM-local named volume is worth 30% of a cold
build (70.5 s vs 100.0 s), which is what keeps a VM within 7% of a
CPU-matched host. The stdio-over-`podman exec` environment channel
crosses the VM boundary transparently — one transport for SELinux hosts
and VM substrates alike — and `AgentHosting` probes whatever the
substrate actually is, unchanged. The relocated agent follows its
container onto the substrate because the connection rides on the
`Relocation` value: a container name alone is not an address.

**No agent rung runs on this host's podman** (David, 2026-09-23: "This
shouldn't exist. Remove it."). There was one: for an environment with no
container to relocate into, the agent ran in a container of the IDE's
image on the HOST's podman, with `--network=host` and SELinux separation
off — the host's kernel and the host's network, whatever the image, and
its home a host volume the relocated agent in the VM never read, so a
sign-in there landed nowhere the agent looked. What is left below the
environment's own container is the bwrap rung (`taste_acp::sandbox::wrap`),
which runs the agent from this machine's own OS and so needs its tools
there; a bare host has no node, and the agent says so and starts when its
container is up (`sandbox::runs_outside_a_container`). Sign-in runs where
the agent does, in the environment's container, in device-code mode
(`relocate::relocated_login_command`). The chat's container gate holds a
spawn while an environment is on its way, so the lower rung is reached
only by an environment settled without a container.

### The one compatibility rule the substrate imposes

**A VM shares no filesystem with the host, by decision** (see "The
topology: remote by default"). So a container in a VM binds only paths
that exist in the VM: the checkout at its own path there, the staged
build context copied over, the keeper's mount of the workspace's
directory. Anything the IDE would bind from this host — a path under
`$HOME`, `/tmp`, a socket — is not there, and binding it fails loudly at
`statfs` rather than mounting an empty directory, which is the good
failure mode but still a failure. `taste-devcontainer::security` refuses
repo-supplied binds outside the checkout for the same reason it always
did, and the live suite is the tripwire for anything new staged on the
host. One more thing a VM reads differently: a repo's mount that asks for
a **custom** SELinux label (`Z`, or `relabel=custom`) is bound
**shared** there. On a host the private label is what keeps one
environment's files from another container; in a VM the keeper is
another container over the same files by design, and a private label
locked it out — every `git` it ran in the checkout failed with EACCES the
moment the project's container came up (2026-09-21).

### Remote substrate: what is proven, and the gate

The remote provider is **proven end to end** against a real `ssh://`
podman connection: environment lifecycle (image built and container
started over there), `ide_exec` through `ExecContext`, and the
environment channel — including the production `AgentHosting` reach probe
— all round-trip through it. Every provisioned VM *is* such a host: its
podman is reached over `ssh://core@127.0.0.1:PORT`, the connection the
provisioner registered, so the whole path is exercised on every launch
with nothing faked.

**What a genuinely foreign host differs in is not the transport. It is
the files** — and that gate, **clone locality**, is closed: a checkout
lives where its containers run and the host keeps a peer (see "The
topology" and "The plan"). What `TASTE_PODMAN_CONNECTION` still assumes
is the old shape, a host whose podman sees this machine's files, because
an adopted connection has no provisioner to place a checkout through; it
is the seam a remote libvirt or cloud provisioner terminates at, and until
one exists a connection to a host that does not share this machine's
files fails at the bind, loudly.

**Safe mode joins the same substrate — shipped, ahead of the VM work.**
The IDE ships a **baseline environment definition** in-tree
(`data/baseline-environment/`, compiled into the binary and written out at
first need) — git, node for agents, inspection tools, no project toolchain,
on a digest-pinned `fedora-minimal` base. An environment whose own config
is broken or absent runs the baseline instead: same topology as container
mode, different config authority. A config that is merely UNBUILT in the
VM an environment lands in is built by its start (2026-09-23): setting it
aside for a Rebuild was a consent step while lifecycle commands ran on the
user's kernel, and with them in the VM it only put new environments in
safe mode for no visible reason. What this changes and what it does not:

- "No exec in safe mode" was derived from absence — the only target
  would have been the host. A baseline container is not the host; the real
  principle (no agent process on the host, ever) is untouched, and the
  repair loop gains real tools. The gates ask
  `ExecContext::has_exec_target()` and still refuse when it is false.
- The write wall stays real: the baseline mounts the env's clone
  **read-only** — on both binds, since the host-path bind would otherwise
  be the way around the first — while writes remain IDE-mediated through
  `write_allowed`'s safe-mode scope, still the single source of truth. The
  mount is strictly the more restrictive of the two, never a second opinion
  about what is writable. Reads go native — the one mode where the
  read-only bind was always the right answer. One directory is bound
  writable over it, at both container paths: `.devcontainer/`, the config
  the agent is in safe mode to author. The pinned adapter writes files
  natively (its Write and Edit are Claude Code's own, not the IDE's
  `fs/write_text_file`), so a read-only mount there turned the one
  permitted write into "EROFS: read-only file system, mkdir .devcontainer"
  (2026-09-16). The IDE makes the directory on the host before the
  container starts; empty, it is not a config.
- The baseline comes up on its own whenever the user's checkout has no
  container: at launch with a devcontainer.json not yet built, with no
  config at all, after a stop and a config edit
  (`Supervisor::reload_baseline`, started by the window on the primary's
  ConfigDetected and NoConfig states). Until 2026-09-16 the baseline ran
  only when a reload was asked for, so "configured, not started" was a
  checkout with NOTHING running, and its agent fell to the rung below both
  — outside any container, on the stand-in workspace, where the config it
  had just written read as "File does not exist" (David: "I really need
  you to actually fix these reads"). The project's own build is still the
  user's: the banner's Rebuild, or the agent's `devcontainer_reload` with
  the user's yes.
- The host user is mapped onto the container's user. Rootless podman
  maps the host user to container root by default, so a bind-mounted
  checkout shows as root's inside and an image whose user is not root
  cannot write it — the agent reported a read-write `.devcontainer/` as
  "mounted read-only" (David, 2026-09-16: "Shouldn't this be writable?").
  When the config sets no `--userns` of its own, the IDE asks the image
  which uid and gid its user runs as (`remoteUser`/`containerUser` when
  named) and passes `--userns=keep-id:uid=U,gid=G` for a non-root user —
  the line configs used to have to carry themselves, which is also
  podman-only and so a line a Docker-based reader of the same config
  rejects (David, 2026-09-16: "I just don't want to need that for the
  containers to work"). Root needs no mapping, and a config's own
  `--userns` is respected. The mapping's
  generation is a hashed label, so a container started before it reads as
  stale and is offered its rebuild rather than adopted as it is; and the
  probe after a start tests that the container's user can write the
  checkout, logging and toasting when it cannot.
- Every command the IDE runs in the container runs as that same user —
  `ide_exec`, the user's terminals, tasks, language servers, the channel's
  helper, and the relocated agent (`ExecContext::set_container_as`,
  `Relocation::user`) — as the devcontainer spec has terminals and tools
  run, and VS Code runs them. They ran as the image's own user until
  2026-10-28, and an image whose Containerfile ends on `USER root` beside
  `"remoteUser": "dev"` ran all of them as container root, which under
  `keep-id` is a subordinate uid in the VM: Personal's agent committed
  as it, and the IDE's own push of a published branch into that
  checkout failed on "unable to write file ./objects/70/…: Permission
  denied". What root left behind is given back on every start
  (`Supervisor::settle_ownership`): the agent's home whole, the
  channel's directory, and in the checkout what root owns, never what is
  mounted inside it.
- A lifecycle command that fails — `composer install` wanting an
  extension the image lacks — does NOT fail the environment. The
  container is up and real, so it stays up and the environment runs; the
  commands after the failed one are skipped, the row reads "running ·
  lifecycle command failed: …" and its light goes amber (the container
  is real, and what the command was to set up is not there), a toast
  says so once — up for thirty
  seconds rather than five, with a Prompt Agent button that sends that
  environment's chat the repair prompt for a failed command (the
  container is up and the checkout writable, which the prompt says,
  where the failed-build prompt says the opposite) with the build log
  attached — and
  the `environment` tool carries `lifecycle_failed`. Failing the
  environment instead left a usable container with no exec target, and
  the agent that could have fixed the command outside any container on
  the stand-in, where its own devcontainer.json read as "File does not
  exist" (David, 2026-09-16: "So friggin tired of these read/write
  errors. Get it straight").
- A project environment that will not build, pull, or start is passed
  over the same way: the baseline stands in, with podman's own last line
  as the reason in the `environment` tool and the repair prompt, until any
  file of the setup changes. Bind sources inside the workspace are created
  before `podman run`, since podman refuses a missing one rather than
  making it. The
  alternative — nothing running — put the agent that could repair the
  config on the rung below both, outside any container on a read-only
  stand-in, where its own devcontainer.json read as "File does not exist"
  (David, 2026-09-16: "The agent is getting stymied again").
- **A build that could not reach the network is not a broken config**
  (2026-10-27; David: "I'll be on flakey connections often"). A move to
  a fresh VM rebuilt a project's image from nothing a minute after the VM
  booted, its `dnf` could not resolve the mirrors, and the environment
  came up in safe mode as though its definition were wrong. A failed
  build or pull whose own output says it could not reach the network
  (`network_failure`: a name that would not resolve, a connection that
  timed out or had no route — dnf's, curl's, apt's, npm's, pip's, and
  Go's own words for it) is tried again after 10, 30, and 60 seconds,
  the startup page's build row saying it is waiting for the network,
  before anything is said to have failed. Still unreachable, the
  baseline stands in, the page says the network was the reason rather
  than the definition, and the failure is never pinned: a watch asks the
  running container every half minute, for an hour, whether the host the
  build could not reach resolves again, and builds the project's
  environment when it does — without replacing the safe-mode environment
  and its agent on a timer meanwhile.
- Builds stay IDE-supervised: the project's image is built by the IDE,
  never by a container runtime inside another container. A project's OWN
  use of podman — its build, its tests, its tasks — is a different thing,
  and is granted: see "Nested podman" under the isolation standard.
  The agent-authors / user-applies split is unchanged, and the baseline
  declares **no lifecycle hooks**, so the fallback itself asks nothing of
  the consent gate.
- `NoConfig` stops being a dead state: a repo with no devcontainer gets
  the baseline immediately — one environment is always usable.
- The outside-confined topology (bwrap, stand-in workspace) is kept only
  as the rung of last resort for a broken substrate, and becomes deletable
  the day that rung is judged unnecessary. Its sibling agent container on
  the host's podman was judged so on 2026-09-23 and is gone. One topology, two config authorities — that is the end
  state.

**Three things the implementation settled.** First, the mode predicate had
to split. `ExecContext::is_container()` was answering two questions that
agreed only because safe mode had no container — "is the project's config
in force" (writes unlocked) and "is there anywhere to run" — and the
baseline answers them differently. `is_container()` keeps the first, so
every write check, tree lock, mode label and agent aim stays correct
untouched; `has_exec_target()` is the second, and is what the exec gates
ask. Second, the authority rides on a `taste.authority` container label as
well as on the exec target, because adoption at startup cannot recover it
from the config on disk: a baseline container running beside a config the
agent has since repaired is exactly the case that matters, and reading the
config would adopt it as the project's. Third, drift collapses to one
question — does the running container match what the ladder resolves today?
— which is also how the repair loop *finishes*: a project config that has
just become healthy while the baseline runs reads as drift, so the
backlog row's light goes amber with "needs rebuild" beside the toolbar's
Rebuild, and `devcontainer_reload` asks the user to apply it. (The top
banner used to announce drift too; it no longer does — the row is the one
place, David, 2026-09-06.)

**Naming and images.** The baseline is an ordinary `DevcontainerConfig`
staged at one fixed, machine-wide path, so it flows through the existing
machinery with no parallel copy of it: `taste-img-<build-hash>` by content,
`taste.workspace`/`taste.env` labels, reconciliation by label. The fixed
path is load-bearing — `config_hash` covers the config file's own path, so
a per-workspace staging directory would give every workspace its own copy
of a byte-identical 300 MB image.

**The agent process relocates too — wired.** `ChatPane::relocation` asks
`has_exec_target()` rather than `is_container()`, so in safe mode the agent
runs *inside the baseline container*, beside the files, exactly as it does
in container mode. Terminal advertisement came with it for free: it is
derived from the relocation this same spawn computed rather than re-decided
from the mode, which is why there was one predicate to change and not two.

The mode predicate stays where it was. `AgentAim::safe_mode` still reads
`is_container()`, and must: the agent is in a container, but it is the
IDE's container, the checkout is bound read-only, and the write scope is
still safe mode's. Relocation answers "is there somewhere to be"; the aim
answers "whose config is in force". The rung below both is unchanged — no
podman, nothing to relocate into, and the outside-confined topology with no
exec target at all is what remains.

**Packaging, noted not solved.** For alpha the baseline image is built
locally by podman on first need. Bundling it as an OCI archive in the
Flatpak — so the rung that must always work never depends on a registry —
is a packaging task, not a design one.

## Isolation: the standard, and what meets it

### The standard

> My goal is that projects I load up present no special threat to me or my
> systems beyond what a random VM on the internet could do.
> — David, 2026-09-17

That is the whole bar, and it is testable, which is why it is written
here in his words rather than paraphrased into a list of controls. A
random VM on the internet can run any code, spend its own resources, and
talk to the network. It cannot read your home directory, use your ssh
keys, push to your repositories, or start a process on your laptop.

**What the standard explicitly GRANTS a project**, because these were
asked about and ruled out of scope (David, same day):

- **Spending the AI API allocation.** "I do not need to isolate usage of
  my AI API allocations (beyond protecting the credential itself from
  capture/exfiltration)." Tokens are a bill, not a boundary.
- **Altering its own git history and working copy**, "without ability to
  push upstream/remote or run things on my personal machine".
- **Network egress.** A random internet VM has it; so does this.
- **Consuming its own CPU, memory, and disk**, up to the limits the
  environment already carries.

**What it must never reach**, which is the actual boundary:

1. The Anthropic credential *as bytes*. Usage is granted; capture is not.
2. The host, `$HOME`, and the ssh keys and git remotes in it.
3. Any ability to push to an upstream the user owns.
4. Any process on the user's machine.
5. Other projects the user has open. A random internet VM cannot reach
   your other work, so neither may this one — this is the clause that
   decides VM granularity below.

### What already meets it

- **The credential is host-side by construction.** `taste-authproxy`
  holds it; the agent gets a placeholder and talks to a loopback
  forwarder that the IDE places in the container. Nothing in the
  container ever holds the bytes, so "usage without capture" — exactly
  the line drawn above — is the design as shipped, not a thing to build.
- **`$HOME` is never mounted.** Only the checkout is bound, twice, at the
  container path and at its host path.
- **No push, ever.** Agents launch confined (`taste_acp::sandbox`), the
  remote is the user's alone, and mediated publish moves refs between two
  local repositories rather than dialling out.
- **No host process.** Every exec gate asks `ExecContext::has_exec_target()`
  and refuses a `false` rather than falling back.
- **Repo-supplied config is vetted** (`taste_devcontainer::security`):
  `--cap-add` other than `SYS_ADMIN`, `--device` other than `/dev/fuse`
  and `/dev/net/tun`, `--security-opt` other
  than nesting's own values, `--pid=host`, `--network=host`, and arbitrary
  `-v` binds are refused; `--privileged` is never passed as asked, and
  becomes nesting (below). What is checked is the argv podman is given,
  entry for entry (`security::run_args_to_pass`), and a `mounts` string is
  read the way podman reads it or refused: no quotes (podman parses the
  string as CSV, so `"type=bind"` was a bind to podman and an untyped
  volume to the check), a stated `type`, no repeated or aliased key, and
  only the options this file lists for that type (`volume-opt` makes a
  volume a bind of any path in the VM). Both were found passing on
  2026-10-10 and measured against podman 5.8.7
  (docs/spikes/sandbox-tightening.md). The pool's grant is the last
  `--memory` and `--cpus` podman sees, so a config cannot raise its own.
- **A Compose config is held to the same rules, service by service**
  (2026-11-12; David: "Same rules, every service"). A `dockerComposeFile`
  config is read by Compose itself — the pinned `docker compose`
  (`taste_devcontainer::compose::VERSION`, fetched into the VM beside
  Task, digest checked), run over ssh against the VM's podman socket —
  and its `config --format json` is what is checked, so the IDE never
  parses YAML and never disagrees with Compose about a file. Each
  service's keys are a list (`compose::SERVICE_KEYS`), and one off it
  refuses the config by name: no host network, PID, IPC, or UTS
  namespace, no sysctls, `cap_add`, `devices`, and `security_opt` only
  from nesting's set, `privileged` turned into that set, no external
  volumes or networks, no volume `driver_opts` (the local driver's bind
  any path of the VM), no network driver but bridge, and binds, build
  contexts, Dockerfiles, and secret files only inside the checkout,
  checked on disk for symlinks as a `mounts` bind is
  (`security::bind_stays_inside`). A bind of a folder ABOVE the
  checkout — the Codespaces convention mounts `../..` at `/workspaces` —
  is narrowed to the checkout, at the path the repository has under it
  (`/workspaces/<folder>`): the folder above a checkout in the VM holds
  the workspace's other environments (David: "Narrow to the
  checkout"). Published ports are dropped — every environment of a VM
  would publish the same ones — and `forwardPorts` is published on
  loopback on the service whose network the port's service shares: the
  dev service's, or the one an entry names (`"db:5432"`, the spec's
  `host:port` form). A port is keyed by its number on this machine — its
  row, its tab, its forward — so one number from two services refuses the
  config, as a named port in a single container's config does. Every
  service gets the environment's memory and CPUs. An environment's
  Compose volumes are found by Compose's own project label, which is the
  environment's name, so a destroy or a move finds them after a restart
  too, and a move carries each volume's labels into the new VM with it.
- **Nested podman is granted, and only as much of it as it needs**
  (2026-09-23). Projects that run podman themselves — a build in a
  container, a test that starts one — are ordinary, and a devcontainer
  that could not host them sent that work to the user's machine, which is
  the one place it must not go. `"privileged": true` (or `--privileged` in
  `runArgs`) becomes `--security-opt=label=type:container_engine_t`,
  `--security-opt=unmask=ALL`, `--device=/dev/fuse`,
  `--device=/dev/net/tun`, and `--cap-add=SYS_ADMIN`, and a config may
  state those itself, or `label=disable` and `label=nested`, which
  podman-in-podman guides also give. Measured in a Fedora CoreOS 44 guest
  with the IDE's own `--userns=keep-id`: with the default flags a nested
  build works and a nested `podman run` fails, SELinux's `container_t`
  refusing the `devpts` mount; container-selinux's `container_engine_t`
  (still confined, still MCS-separated) gets past that, and `unmask=ALL`
  lets the inner container mask `/proc` paths that the outer one's own
  masked `/proc` forbids. Storage is the third: on a volume, native overlay
  works, but container storage on the container's own overlay root — the
  ordinary case — makes podman fall back to fuse-overlayfs, which needs
  `/dev/fuse` (the first measurement missed this, its image having
  declared its storage as volumes; an agent's own image found it).
  Networking is the fourth: a nested container's network is pasta's,
  which needs `/dev/net/tun` (missed by a probe run with
  `--network=none`, and found by an agent the same way). The hostname is
  the fifth: podman's default seccomp profile allows `sethostname` only
  to a process holding `CAP_SYS_ADMIN` in the outer container, so a
  nested container could not name itself. `--cap-add=SYS_ADMIN` is the
  grant, chosen over a seccomp profile of the IDE's own allowing the one
  call and over every project running nested containers with
  `--uts=host` (David, 2026-09-23): a capability in the container's own
  user namespace, which also lets seccomp pass the rest of that
  capability's calls — more of the VM's kernel in reach, none of the
  host's. No real `--privileged`.
  `"privileged": true` is the spelling to use, because VS Code and
  Codespaces read it too (Docker's docker-in-docker wants exactly that),
  while `unmask` is podman's word alone. What it widens is the container's
  reach into its own VM, whose kernel is not the user's; the line this
  section defends is the host, and nothing about it moves. The image
  supplies the rest, and each part of it was a dead end an agent met only
  by failing, measured against an image built the way an agent builds one:
  podman, fuse-overlayfs, and passt; `newuidmap` and `newgidmap` given their file
  capabilities back with a `setcap` in a RUN step after the package
  install (the image build drops them, and making them setuid instead did
  NOT work); and subordinate IDs for its user inside the container's range
  (a `keep-id` container has IDs 0–65536, and `useradd`'s default range is
  not in it). The authoring prompt spells that recipe out, and after every
  start of a privileged config the supervisor probes the container for it
  (`Supervisor::probe_capabilities`: a user namespace, then an image built
  FROM scratch and a container run on it, offline). A gap is reported,
  never fatal — the container is up — as the failure in the `environment`
  tool and the agent's next orientation, with the remedy for the stage
  that failed. The same probe checks for Task when the checkout has a
  Taskfile, which Fedora packages as `go-task`; the IDE runs either name.

- **The folder mirrors the checkout, and that widens the line on
  purpose** (2026-09-23). The user's folder follows the primary's
  checkout both ways (`taste_git::mirror`, `peer::sync_primary_peer_with`;
  what it must guarantee under every interleaving of edits is
  [SYNC.md](SYNC.md)): its HEAD onto the checkout's branch, its index onto that commit, its
  working tree onto the checkout's latest snapshot, which is `git
  status`'s working copy, so ignored files are never written or removed
  — except those whose `taste-sync` git attribute is set, which are part
  of both working copies and sync like any other path
  (`taste_git::sync_ignored`). The file tree's Sync Ignored Files (on a
  folder), Force sync this file (on a file), and Sync *.pdf files
  (on a file, for its type, at any depth) write that line to the root
  `.gitattributes` — `/dir/** taste-sync`, `/file taste-sync`, `*.pdf
  taste-sync` — which is a change to commit like any other, and any line
  setting it counts the same. Each is a checkbox for its own line only;
  any other line that applies to the row, a folder's above or one written
  by hand in whichever attributes file, is taken out by Remove other
  matching sync rules, offered only when there is one (David,
  2026-10-20). Such a row wears ⇅ in the status letter's place, which a real
  state of its own takes back. It is an attribute because `.gitattributes`
  is git's place for per-path facts a tool acts on (Git LFS, Linguist,
  `export-ignore`), and because a marker file inside an ignored directory
  would have to be un-ignored itself, line by line (2026-10-11). In the
  VM git decides, through `:(attr:taste-sync)` pathspecs that read the
  repository's attributes for that listing only — no filter runs on one —
  and, since that pathspec decides a folder git does not track by the
  folder's own attribute and so never enters one under `*.pdf`, a second
  listing of the same roots without it, each file's attribute asked after
  (2026-10-20: a new deck's PDF missing from the tree) —
  while the snapshot's `add` reads none, so no filter the repository
  names runs on what it takes. It replaced Copy Ignored Files to Your
  Folder, a one-way copy on request.
  A path changed only in the folder goes to the checkout first, before
  anything is written back; a path changed on both sides to different
  content is a conflict, asked about with nothing written either way.
  Every write a VM names — the mirror's and a first commit's adoption —
  goes through `taste_git::beneath`: inside the
  folder, never into `.git`, never through a directory that is a link,
  and staged under a name created fresh, since a link the checkout
  planted at the staging name once carried a file's bytes to wherever it
  pointed (2026-10-10). A submodule whose path passes through a link in
  the folder is not a submodule to the sync.
  Triggers are a working-tree change in the VM or the folder (two seconds
  after a burst, build churn aside), every snapshot, and the window's
  close, which waits up to twenty seconds for the last one (David: "I
  should be able to just open up Taste, edit and save some files, and
  close it"). **What this concedes:** files an agent wrote, uncommitted,
  now land in the user's home, and a few kinds are run there — a
  `.githooks/` under `core.hooksPath`, an `.envrc` under direnv, an
  editor's task files. Committed work already reached the folder by
  fast-forward, so this widens an existing path rather than opening one,
  and it was chosen over holding those paths back (David, 2026-09-23:
  "Mirror all, note the risk"). Anything that would run such a file
  without the user asking is still the user's host tooling, not this.
- **A folder without git is tracked privately** (2026-09-23). Placing,
  snapshotting, and mirroring all travel as git, so a folder with no
  repository of its own is given one of the IDE's, in
  `$XDG_STATE_HOME/taste-ide/folders/<name>-<hash>.git` with the folder as
  its `core.worktree` (`taste_git::custom`): the folder never gains a
  `.git`, its first commit is the folder as it was, and build output and
  caches are excluded from the start (and the checkout in the VM is given
  the same excludes). `GitWorkspace::discover` finds it and
  `custom::cli_prefix` names it on every `git` command line. A folder
  over 50,000 files is refused, so a home directory opened by mistake is
  not walked into a repository. Each launch sweeps the custom
  repositories whose folder is gone or has since got a `.git` of its own.

### What does not meet it, and why the VM is the answer

**The kernel.** A project's `RUN` steps and its `postCreateCommand` are
arbitrary code, and today they execute against the user's own kernel with
the user's uid mapped in. Rootless podman and a user namespace are a real
boundary, and a kernel privilege-escalation bug goes through them. A
random internet VM does not get to attack your kernel; a project loaded
today does. **That gap is the entire case for the VM**, and it is a
capability gap rather than a hardening preference.

**The build is the first thing to run, and runs earliest.** `podman
build` executes repo-supplied steps before an environment exists, before
an agent has been asked anything, and before any permission prompt can be
shown. Whatever isolates running must isolate building, or it protects
the second thing an untrusted project does and not the first.

### The residual a VM cannot close

Said plainly, because a threat model that only lists what it fixes is an
advertisement. Most of this list is a consequence of a checkout sitting on
the host at all, so the topology below removes it rather than mitigating
it — but it is what stands today, and it is what stands for any project
the user keeps locally:

- **The IDE parses attacker-controlled bytes on the host.**
  `devcontainer.json`, git objects through libgit2, markdown through
  pulldown-cmark, source through GtkSourceView, `.editorconfig` through
  `ec4rs`, and — the widest of them — **WebKitGTK rendering whatever a
  project's dev server serves** on the port tab's browser face. No
  substrate helps here: the process doing the parsing is the IDE.
- **The semantic indexer reads project files host-side**, for the same
  reason and with the same consequence.
- **Forwarded ports are published on the host's loopback.** The project
  chooses what to serve there, and the user's own browser may open it.
- **The MCP socket inside a container is reachable by every process in
  that container**, not only by the agent. Project code therefore gets
  the IDE's mediated capabilities. Under the standard above this is
  acceptable — those tools are bounded by `policy::write_allowed`, the
  exec gates, and a publish that reaches the user's hub but no remote —
  but it is a real consequence of "agent and repo code are one
  principal", and it should not be discovered later.

### VM granularity: the clause that decides it

Clause 5 — other projects — is what settles how many VMs there are, and
it rules out the cheapest arrangement.

| Arrangement | An escape inside the guest reaches | Meets the standard |
| --- | --- | --- |
| One machine, default `$HOME:$HOME` share | the user's entire home, keys included | **no** |
| One machine, share narrowed to the state directory | every project the user has open | **no** — clause 5 |
| **One machine per project, sharing only that project** | that project alone | **yes** |
| Clones live in the VM, nothing shared at all | that project alone | yes, and unnecessary |

The default share is the trap worth naming twice: `podman machine init`
shares `$HOME:$HOME` unless told otherwise, and **shares can only be set
at init** — `podman machine set` will not change them. A machine created
without `--volume` fails the standard on creation, and because machines
are cattle the remedy is `remove` and `create`, not repair.

**The last row is the one, and the reason is not only isolation.** Sharing
a host directory into a VM means virtiofs, and virtiofs is a virtio
device — shared-memory queues between a host and its guest. There is no
network transport for it, so any design resting on a share works locally
and cannot be lifted to a VM on another machine. Choosing the row that
shares nothing is what makes local and remote the same topology instead
of two that must agree (David, 2026-09-17: "deploying, updating, and
using TCP/UDP to access the VMs" is what is portable).

**So: one machine per workspace, not one per user.** `MACHINE_NAME` stops
being a constant and becomes a function of the workspace key that already
labels every container. What that costs is the memory ratchet, which is
per machine and one-directional: qemu never returned the page cache it
grew into (until the balloon, 2026-10-26: "Sizing is a ceiling the host
stays able to give", above). Two projects open is two ceilings committed, which argues for
sizing machines smaller once they are per-project, and for stopping a
machine when its window closes rather than only its containers.

### The topology: remote by default, and only over the network

Everything a container needs lives in its VM. Nothing of the host is
mounted into it, and the IDE reaches it only over TCP/UDP — `podman
--connection` over ssh, and the exec channel that already rides it. That
single rule is what makes a VM on this laptop and a VM in a datacentre
the same thing, and it is why virtiofs is out even where it would work.

The consequences are worth stating plainly, because two of them reverse
earlier intentions:

- **No environment has a host-side working copy, the personal one
  included.** There is no "the primary is special" case left; it is an
  environment whose VM happens to be nearby. The folder the user opened is
  the primary's **peer**: it receives branches and snapshot refs by fetch,
  the IDE pushes to the user's remote from it with the user's keys, and
  its own working tree is fast-forwarded when it is clean and on the same
  branch — otherwise left alone, and the file tree says so (David,
  2026-09-20).
- **Clone locality is the gate for all of it**, not a remote-tier
  refinement. Until a checkout can live where the containers are, none of
  this runs.
- **The review surfaces survive untouched**, because they read the object
  database and check nothing out. An environment with no working tree the
  IDE can see is still fully reviewable on the day it is created.
- **The host parses far fewer untrusted bytes**, though not none: the
  working tree, its hooks, its filters, and every `git` that acts on it
  are in the VM. What still reaches a host process is listed below,
  because a threat model that only lists what it fixes is an
  advertisement.

**The local checkout, where one exists, is a git PEER and never a
mirror.** Two repositories related by refs over ssh — which is the
mediated-publish pattern already in `taste-git`, pointed at `ssh://`
instead of a path — and never a file-level sync. Divergence then is an
ordinary branch relationship the review surfaces already draw, rather
than a conflict a daemon has to resolve.

### The residual, as it stands (2026-09-21)

The kernel gap is closed: nothing a project supplies runs on the host's
kernel. What follows is every place a host process still handles bytes a
project controls, with what bounds each. None of these is a boundary
crossing by design; each is an attack surface a bug in the named parser
would open, the same surface any developer has who fetches from a remote
they do not run.

- **The host `git` binary fetches from, and pushes to, the checkout in
  the VM** (`peer::sync_primary_peer`, over ssh with the workspace's own
  identity, no agent, no prompts). Fetch parses untrusted objects and
  ref names; that is git's own protocol, built for untrusted peers, and
  it runs no hooks. Objects and refs are the only things that cross:
  never `.git/hooks`, `.git/config`, or a filter definition.
- **libgit2 writes the folder's working tree** when it fast-forwards a
  clean folder to what the VM has (`taste_git::merge`). No hooks, no
  external filter drivers, git's own path checks on `.git`; a checkout
  bug in libgit2 would be exposed here, on commits the VM already holds.
  The IDE's own writes from VM data (the mirror and `adopt_first_commit`)
  do not go through libgit2's checkout and carry
  their own checks (`taste_git::beneath`).
- **Your own Push and Pull run the host `git` with your config and your
  keys**, against your remotes. That is the point — the credential never
  enters the VM — and it means your `.gitconfig` (aliases, a hooks path,
  helpers) applies to those two operations. The folder's hooks are yours,
  never the project's: nothing copies them from the VM.
- **libgit2 reads the peer's objects** for the log, the branches, the
  ahead/behind, and the review diffs — bytes the VM's git produced.
- **The IDE renders what it reads through the files service**: source
  through GtkSourceView, markdown through pulldown-cmark,
  `devcontainer.json` through serde (vetted, but parsed first),
  `.editorconfig` through ec4rs. The bytes come from the VM; the parser
  is the IDE.
- **The semantic indexer** reads project files through the files service
  and runs the embedding model host-side, in its own helper process.
- **WebKitGTK renders whatever a project's dev server serves** on the
  port tab's browser face, reached through an ssh forward of the VM's
  loopback. The widest surface here, and the one the spike doc names.
- **The host's `ssh` and `podman` clients talk to the guest's sshd and
  podman**: their replies are guest-controlled bytes parsed on the host.
  The host key is pinned at creation; the guest is one the IDE made.
- **qemu itself**: a guest that escapes qemu is on the host. This is the
  residual every VM has, and the reason the guest is pinned and never
  updated in place.
- **The MCP socket inside a container is reachable by every process in
  that container**, so project code gets the agent's mediated
  capabilities, bounded as the agent's are.
- **Environments of one workspace share a VM.** Clause 5 separates
  projects, not an agent's environment from another's in the same
  project: two issues' containers are neighbours on one kernel, each
  seeing the other's checkout path. A VM per environment would close
  that (David, 2026-09-21: "I feel like we should consider a VM per
  environment"), and the pool makes it a placement policy rather than a
  new mechanism — `Pool::place` always making a new VM, sized to the
  grant plus the guest's reserve, instead of best-fit. What it costs is
  the memory ratchet, per VM and one-directional, and a boot per
  environment start. Under consideration; not decided.

### Uncommitted work, backups, and artifacts

Three needs, and the first two are one mechanism.

**A snapshot ref is what crosses the wire.** Refs travel over the
portable transport; a dirty working tree does not, and an agent's output
is uncommitted for most of the time it is interesting. So the environment
snapshots itself into `refs/taste/` — a temporary index, `add -A`,
`write-tree`, `commit-tree`, `update-ref`, touching no working tree —
which captures exactly what `git status` would show, because `add -A`
honours `.gitignore` for free (David, 2026-09-17: "If git status shows
it, I want it in addition to any basic data"). Snapshots are
content-addressed, so an unchanged file costs nothing to snapshot again.

**Backups are that ref, mirrored, plus the things git does not hold.**
Pull-only, with no sync semantics and no conflict handling, because a
backup is an archive and not a second working copy. Mirroring *all* refs
carries more than it appears to: the backlog, the issue queue and the
review verdicts already live on `refs/taste/*`. The workspace state
directory is an explicit EXCLUSION, because `anthropic.json` and the
project's provisioner credentials are in it and credentials do not belong
in an archive. A restore that has never been performed is a hope, so the
restore path is part of the feature rather than a later addition.

**Conversations are the deliberate exception: stashed on the machine, kept
out of the archive** (`taste_core::chatarchive`). They are the one artifact
that does not become a ref, and the reason is that refs travel:

> I'm concerned about conversations getting pushed to GitHub, and I care
> less about them than other artifacts. I want the IDE to back them up to
> state the IDE keeps on my machine — but not store in the restorable
> archive itself. When I restore an archive, see if my machine has the chat
> stashed. If not, then start the chat fresh. Delete old chat archives
> after 7 days.
> — David, 2026-09-17

A transcript is the likeliest place in the system for a pasted secret to
be sitting, and it is worth less than the code, so durability at the price
of a thing that can be pushed is a bad trade. So the stash is host-side
state under the workspace's own state directory — inside the exclusion
above, which is now doing two jobs for one reason — holding the ACP
`SessionUpdate` stream verbatim, one line per update, because that is the
documented wire type rather than the adapter's private history directory.

Restore therefore asks a question and never fails on the answer: is this
environment's chat stashed on this machine? Replay it if so, start fresh
if not. A workspace restored onto a new laptop talks again rather than
refusing to, and after seven days that is what happens anyway.

**Restore is a first-class operation, not a disaster story.** The same
path answers four different sentences: I replaced my laptop, this VM has
gone stale, I want this workspace on another provisioner, and the spot
instance was reclaimed (David, 2026-09-17). Which means **an environment
IS its snapshot ref plus its devcontainer config** — everything else, the
VM and the container and the image and the caches, is derived and
disposable, exactly as `machine` already says of machines.

That makes cloud spot instances usable, and agent environments are the
right tenants for them: their work is checkpointed by construction and
nobody is typing into them. Two things have to be true first. Preemption
notice is short — about two minutes on AWS, about thirty seconds on GCP —
so a snapshot rides that signal and the caches are written off rather than
rescued. And **agent conversation history is not in the ref**: the adapter
keys it by cwd inside the environment's home volume, which is why
continuity survives a reload today. A reclaimed VM takes that volume with
it, so either the home volume is part of what restore carries or a
restored agent has amnesia. The restored environment must also land at the
same path, since that is what the adapter keys on — which the IDE controls,
so it is a constraint to honour rather than a problem to solve.

**Artifacts come down over the connection that already exists.** `podman
cp` from the environment's container through the same `--connection` the
IDE uses for everything else: no second transport, no second credential,
nothing to keep in agreement. The spike measured 8 MiB round-tripping
through a connection in 0.491 s, so a Flatpak bundle is seconds rather
than minutes. That is the answer to developing a GUI app remotely — what
comes home is the built artifact, not the source, so there is no file
management at all. It generalises past this project: "bring the artifact
home and run it" is a first-class operation for any project whose output
is an application, not a carve-out for the IDE that happens to be one.

For most visual iterations nothing needs to come home: `TASTE_PROBE_CHECK`
runs under Xvfb in the VM and returns PNGs and a geometry dump, and
`near-miss.py` judges alignment better than an eye does. What a
screenshot cannot show is interactive feel — latency, input handling,
whether the composer stutters per keystroke — and that is what the
artifact pull is for.

### VM provisioners

A **provisioner** is something that can produce a podman connection and
owns the lifecycle of whatever is behind it. Not a hypervisor abstraction
and not a **guest image** — a place VMs come from, with the authority to
make and unmake them. Every one of them still terminates at
`Provider::Remote { connection }`, so nothing below the substrate learns a
new word.

| Provisioner | Makes VMs | Credential |
| --- | --- | --- |
| Local `qemu:///session` | yes — **the default** | none; it is the user |
| Remote libvirt (`qemu+ssh://host/session`) | yes | ssh key |
| GCP | yes — shipped 2026-10-03 (`taste_devcontainer::cloud`, below) | the project's own gcloud sign-in, acting as its keyless service account |
| AWS / Azure | yes | the project's cloud credential |
| An ssh host already running podman | **no — adopted** | ssh key |

The last row is shipped and proven: it is `TASTE_PODMAN_CONNECTION`. It is
listed because **provision versus adopt** belongs in the type rather than
in a comment — the IDE may destroy a VM it created and may not destroy a
host it was merely pointed at.

#### Cloud hosts, as built (2026-10-03)

David, 2026-10-03: "I want you to now complete the work to provision
environments on cloud VM(s). Provide me a separate 'play' button (and
corresponding MCP for the agent) to start one. The cloud 'play' button
should be the regular play button with a cloud badge. If I 'cloud play' a
non-cloud environment, migrate it. If I 'regular/local play' a cloud
environment, migrate it."

- **A cloud host is a pool VM made elsewhere.** The same Fedora CoreOS
  release the local pool boots (the stream's own GCP image for it), the
  same Ignition (`provision::ignition`, handed in as `user-data`) with the
  same workspace keys, so it holds environments exactly as a local VM
  does. It is a `Vm` whose `cloud` field says where it is; everything
  above the pool reads it as one more VM.
- **Reached through IAP, and only so.** The hosts' network
  (`taste_gcp::hosts`, `taste-<id>-envs`) admits IAP's forwarders to port
  22 and nothing else. The IDE runs `gcloud compute start-iap-tunnel` to
  each host it uses, bound to a loopback port recorded for the host's life
  (`cloud-hosts.json`, workspace state), so `ssh core@127.0.0.1:<port>` —
  the keys, `known_hosts`, the podman connection, git's push and fetch,
  and the files service — is unchanged. Egress is the internet, by the
  host's own ephemeral address: the isolation standard grants a project
  that. In the guest the private-network refusal still holds, with DHCP
  and NTP to the metadata server let through (its HTTP port is not: it
  serves the Ignition config, host key and all).
- **Made by fit, in the project's region.** `n4-standard-8` first, the
  other eight-vCPU machines while a zone has none, the region's zones in
  turn; a 100 GiB boot disk is the host's only disk, kept while it is
  stopped. A new environment goes on the fullest host it fits, a stopped
  one included, before a host is made.
- **Billed only while it works.** Reconcile never starts a cloud host; a
  start of an environment in one does (`Supervisor::set_waker` →
  `EnvironmentRegistry::wake_vm_of`). The registry stops a host that has
  held no running container for ten minutes
  (`stop_idle_cloud_hosts`), and the guest's own idle timer powers it off
  five minutes after the IDE is gone, which GCE takes as a stop.
- **Moving is relocation.** `EnvironmentRegistry::move_to(env, host)` is
  `relocate_inner` aimed at the other kind: a fresh snapshot, the
  container stopped, its volumes carried (the agent's home and every one
  its config declares), the checkout placed
  from the peer and the snapshot, the old copy removed (and the old VM,
  once it holds nothing of the workspace), and the container started where
  it now is. The primary stays local: it is the folder you opened,
  mirrored both ways (David, 2026-10-03: "Keep the personal env local
  for now, but I'll eventually want a way to run it on the cloud"; what
  that takes is ROADMAP → "Personal in the cloud").
- **The two Starts.** The backlog's bar has Start and, beside it, the same
  glyph with a cloud badge. Each makes a queued issue's environment on its
  side, moves one that is on the other side, and starts one stopped where
  it is. The coordinator has the same through `issue_start`'s `where`
  (`local` by default, or `cloud`) and `environment_move`; `environment`
  reports `runs_on`. A cloud start in a project with no cloud set up is
  refused before anything is made, naming the title bar's cloud.
- **Resources lists the hosts**, with their zone and machine; Stop stops
  one, Delete deletes it and brings its environments home, and Rebuild
  puts its environments on a fresh cloud host.
- **Proven live** on 2026-10-03 with `examples/cloud-host` in
  `taste-devcontainer`: a host made from the pool's Ignition in project
  `taste-ide` (a `c4-standard-8`, `n4` being out in `us-central1-a`),
  ssh through IAP, and podman answering, in 163 seconds.

This retired `Provider::Machine` (gone since 2026-09-21). `podman machine`
exists to hide VM creation, and it needs qemu on the host exactly as
libvirt does, so once the IDE provisioned directly there was nothing left
for it to buy.

**A pool per workspace, not a VM per workspace** (David, 2026-09-20). A
workspace needs at least one VM from its provisioners, and its environments
are placed across as many as capacity calls for — a few smaller VMs are
easier to obtain than one large one, and some capacity does not scale
linearly. Clause 5 still decides the outer boundary: a VM serves one
workspace only. Every domain is named `taste-<workspace-key>-<slug>`, the
slug being six random characters from the same draw as issue ids and never
a counter, so the pool is enumerated from libvirt by prefix and nothing has
to be remembered about it. The ssh port a VM listens on is in its domain
XML as the passt `<portForward>`, and the workspace it serves is in its
`<metadata>`; both are read back with `virsh dumpxml`, never kept in a
second file that could disagree.

**The guest, concretely** (`taste_devcontainer::provision`). Fedora CoreOS
from the pinned image (`guest`), as a sparse qcow2 overlay on a base image
decompressed once per host and checked against the release's own
uncompressed digest. Sized by `sizing`: every host thread but two,
a third of its memory clamped to 4–16 GiB, a disk that starts at 12 GiB
and grows as it fills to at most 64, and no VM created with under 20 GiB
free. Podman in the guest is **rootless, as
`core`** — the shape the spike measured and `podman machine` uses — so the
supervisor's `--userns=keep-id` mapping is unchanged when a checkout is
over there; Ignition makes `core` linger and enables its user
`podman.socket`. The IDE reaches the guest with a per-workspace ssh
identity (`keys`, under the workspace's state directory beside
`anthropic.json`), and installs a per-workspace **host key** through
Ignition so the guest's identity is known before it boots and survives
recreation. The one inbound door is that ssh forward, on the host's
loopback; the podman connection is registered against it as
`ssh://core@127.0.0.1:<port>/run/user/1000/podman/podman.sock`, named for
the domain. The serial console goes to a file, so a guest that does not
come up is read rather than guessed at.

**A release's VMs boot its golden base** (2026-10-26,
`taste_devcontainer::golden`; docs/spikes/golden-base.md). The first VM
of a release prepares it: the base image booted once in a builder VM that
belongs to no workspace, with the same Ignition every VM was given, the
baseline image built in it, everything that makes it one machine removed,
and the disk flattened and zstd-compressed into a standalone qcow2, about
1.2 GiB with the baseline image in it where the base image alone was 1.8.
The base image is then pruned as soon as no VM overlays it, so the next
golden base is a fresh download. A VM made from it boots past Ignition in
seconds with the files service's image already there, and is told who it
is through **systemd system credentials** in `fw_cfg` files
(`provision::guest_credentials`): `system.hostname`, and a
`tmpfiles.extra` that writes `/etc/hostname`, core's key, and the host
key. They are files, never values on qemu's command line, which every
user of the host can read. Credentials are also what systemd's IMDS
import fills from a cloud instance's userdata, so a cloud host whose
guest has it takes the same two, and nothing in the guest changes. Until
then a cloud host boots Fedora CoreOS with Ignition, as does a local VM
whose golden base could not be prepared. Being nobody's is what lets the
builder's baseline image go under every project's checkouts, where a copy
saved out of a workspace's VM may not. A local VM made before its
release's golden base is outdated as one behind the release is
(`Pool::outdated`): nothing new is placed in it, and its environments move
to a VM on the base by the same migration — the agent told, the
coordinator approving, forced after two hours, at once when nothing runs.
When such a VM exists and the golden base does not, a launch prepares it
in the background, once, with room for the builder and not while metered
or presenting (`EnvironmentRegistry::prepare_golden`).

**Provisioner credentials are the PROJECT's, under the same rule as the
Anthropic one** (David, 2026-09-17: "cloud provisioning keys are also
project-specific. I want different providers depending on if it's work vs.
personal"). A project is provisioned with its own or it is unprovisioned;
nothing reads a machine-wide credential and nothing offers to import one.
That rule was written for an API token and it fits a cloud key better than
it fits a token: it means an ambient `~/.config/gcloud` or a stray `AWS_*`
in the environment can never be what creates infrastructure, and that the
work account cannot quietly provision the personal project. It lives
beside `anthropic.json` in the workspace state directory, and the backup
excludes both.

**A guest is never updated in place; environments move to fresh VMs**
(David, 2026-09-20: "instead of ever updating the VMs, leveraging backup +
restore to move envs to new hosts"). Fedora CoreOS would update itself
through zincati, and zincati reboots the guest to apply an update — every
container in it killed at a moment nobody chose — so Ignition switches
auto-updates off, and a VM runs the release it was built from for its
whole life. **New VMs follow the stable stream** (David, 2026-09-22):
each reconcile, and every six hours after, reads Fedora CoreOS's stream
document and records the release it names (`guest::refresh_from_stream`);
that record is what a new VM is built from, checked against the digests
the stream states, and the release compiled into the IDE is only the
fallback for a machine that has never reached the stream. Each VM records
the release it was built from beside its disk (`LibvirtSession::
release_of`, which reads an older VM's off its disk's backing file). A VM
behind the stream takes no new environments, and the ones in it move: an
environment gets the newer guest the way it gets a new laptop or a new
provisioner — a fresh snapshot, its container stopped, its agent's home
volume and every volume its config declares exported and imported, so the
conversation and the project's data come along, its checkout
restored from its peer in a VM on the current release, the old copy
removed, the old VM destroyed once nothing of the workspace is left in it,
and the container started again.

**A move that has no room for its new VM shuts its old one down first**,
when the moving environment is the last of the workspace in it
(`Pool::free_retiring`). The new VM was made before the old one was
given up, so a host holding two VMs with no memory for a third could move
nothing: each environment waited on another's move to free a VM, and all
of them retried every minute and failed (2026-10-20: three environments
on two 10 GiB VMs of a 31 GiB host, after a release). By the time the new
VM is chosen, everything the move carries is on this host — the snapshot
in the folder's refs, the agent's home in a tar — so the old VM is shut
down (stopped hard after a minute) and its memory counted free. It is shut
down, not removed: a move that fails after that starts it again
(`Pool::bring_back`), and one that succeeds removes it as before. Moves
then free VMs in turn: the last environment of one VM moves into a new
one, the others follow into the room it has, and the last of the next
VM frees that one.

**A move is said as it happens** (David, 2026-10-19, after one ran for
three minutes under a safe-mode banner: "There was no indication why
anything had failed"). From the snapshot to the start at the end, the
environment's state is `Preparing` with the step under way —
"moving to a VM on the current release: placing its checkout"
(`Supervisor::begin_move`) — whatever its container's stop would have
said. So the startup page draws the move as it draws a start, under a
heading that names it, from "Save work and stop container" to the
container up in the new VM; the safe-mode banner and its Start button
stay away; the safe-mode environment, which comes up on its own over a
checkout with nothing running, does not come up in the VM being left; and
the chat, whose agent stops with the container, waits for the move to end
rather than trying to start its agent anywhere else, and says what it is
waiting for.

**And said in detail** (David, 2026-10-26: "Could I get a lot more
progress feedback on these moves?"). A move has rows of its own — stop
and save, copy volumes out of the old VM, copy them into the new one,
clear out the old VM — between the start's, rather than its steps sorted
onto the start's rows by their words. A volume being copied says how far
it has got, as the bytes go: out, what has gone and how fast (podman
says nothing while it writes, so the tar's size is read as it grows); in,
the share of it, how fast, and how long is left, counted as it is fed to
`podman volume import`. Every step is a line in the VM's story as well as
the row's words, so the log keeps the move as it happened, and each
copy's conclusion says how much and in how long. The page and the Logs
follow the VM the move is going to from the moment the pool names it
(`Supervisor::set_move_target`): the checkout names the VM it is leaving
until it is placed, minutes later, and the new VM's whole boot once went
to a log nothing drew, the page showing one line of its own throughout.
The step under way says how long it has been at it, past five seconds.
And the page fits the strip it is in, never the strip it: the log's tail
gives way first, down to two lines; then the checked steps lose their
conclusions, fold into one line, and the steps after the next two into
another, then all of them; then the log goes to one line, and to none —
the active step's own line is the latest news — so the user's editor and
console keep the layout they were given (David: "abbreviate the startup
logs currently being tailed rather than disrupting the user's
editor/console layout"). Meanwhile the file tree says the checkout is
away because the environment is moving or starting, rather than that its
VM is not answering, which read as a fault (David: "This shouldn't be
presented like a malfunction when the VM/container are getting
rebuilt").

**Packages age too, and are refreshed the same way** (David, 2026-09-22:
"that too — and with the same notifications and constraints"), with as
little rebuilding as starting fresh allows ("minimize the work while
starting fresh frequently"). An image's layers are cached, so its packages
are what they were the first time it was built. Once a day its package
manager is asked, as root in a running container, whether anything has an
update — `dnf check-update`, apt's simulated upgrade, `apk -u list`;
seconds, where a rebuild is minutes — and an image pulled from a registry
is asked by pulling it and comparing. Nothing found resets the clock and
restarts nothing. A refresh becomes pending on a yes, on a manager that
cannot be asked, and in any case a week after the image's last build from
nothing, since what a package manager does not see — a tool fetched by
`curl`, a `pip install` — only a rebuild refreshes. The work is per image
in a VM, not per environment (`image-freshness.json` beside the
environments): the first environment on an image rebuilds it with
`--no-cache --pull=newer`, and the others restart on what it built without
building, as does an environment whose image was rebuilt since its
container started. The checkout, the uncommitted work, and the
conversation are untouched. The safe-mode baseline keeps its base pinned by
digest and upgrades the base's packages in its first step, so a build from
nothing brings those current too. A pending move takes the place of a
refresh, since a new VM holds no cache and builds from nothing anyway.

**Who times a reinstantiation** (`crate::migration`, David, 2026-09-22) —
a move or a refresh, by the same rules: it restarts the container under
the agent, so the environment's agent is told as soon as one is pending
and every ten minutes after until it calls
`environment_reinstantiate_request`; the coordinator approves with
`environment_reinstantiate` — asked the moment the agent asks, and told once
when a move has waited an hour on it — and at two hours from pending the
move happens anyway, since what is ageing is the kernel isolation rests
on. The primary's agent is the coordinator, so its asking is approving.
An environment with nothing running has nobody to ask and moves at once.
A move that fails says so to the coordinator and is tried again fifteen
minutes later; the fleet row reads "move pending (<release>)" or
"package refresh pending" while one waits — never "moving", which read as
a move under way (David, 2026-10-20) — and the move's own steps once it
starts. Moving is one operation with four reasons, never a reboot the
IDE schedules.

**A metered connection holds what the IDE would download by choice**
(`taste_core::network`, kept current from the desktop's network monitor;
David, 2026-10-06: "I want the IDE to respect metered connections").
While the connection is metered, the clock above nudges nobody, tells
the coordinator nothing, and forces nothing, since each ends in a rebuild
that downloads; the person sees, once per metered stretch, a note in that
environment's chat that the agent would have been asked, which the agent
never sees. Once the connection is not metered the agent is nudged first,
at once, and a move the stretch held past its two hours is forced no
sooner than half an hour after that nudge (`migration::AFTER_METERED`;
David, 2026-10-08: "I want to nudge it first"); the hold is recorded
beside the environment, so a restart in between changes nothing.
An agent that asks for its rebuild is choosing it, and is not held. The
stream is not read for a newer guest release, the next release is not
fetched ahead of the moves, and an image's package check waits; a VM made
meanwhile boots the newest verified base already on this machine rather
than download the release the stream last named, and the startup page's
guest image step says the freshness check was skipped and why. Only a
machine with no base image at all downloads one on a metered connection,
because nothing else can boot, and its notice says so.

**Staleness is per kind, and must be said before it is needed.** A cloud
credential expires or is revoked and its quota moves; a remote libvirt
host is simply off; any of them can stop offering the guest image a
release resolves to, or the nested virtualisation that per-build microVMs
want. A provisioner that has gone stale says so on the fleet, not when an
environment fails to start.

**Provisioned VMs are labelled and reconciled, because the failure mode is
a bill.** A VM carries the workspace and the IDE the way every container
already carries `taste.workspace`, and startup reconciles the registry
against what each provisioner actually holds — which is exactly what
`EnvironmentRegistry::reconcile` already does for containers, promoted
from housekeeping to mandatory. The fleet's disk honesty gains a sibling
in cost honesty: an IDE that crashed must not leave a meter running.

**A workspace is MOVED to a provisioner; it does not have a setting for
one.** Moving is an act with a record, like bringing an artifact home, and
it is the restore path above pointed at somewhere new. There is no
convention that could choose between this laptop and `us-central1`, and no
per-project scripting of IDE behaviour to invent one.

**There is no rung below VM isolation.** Once this runs, an environment
whose provisioner cannot supply a VM does not start, and says which
provisioner failed and why (David, 2026-09-17: "I don't want to degrade
below VM isolation once this is all running").

This does not contradict the silence rule above; it removes the case that
rule existed for. The rule has two branches: a VM you CHOSE and did not
get earns a note, and a VM nobody ever asked for earns nothing, because
otherwise every launch on an ordinary host would nag about infrastructure
the user does not want. Configuring a provisioner IS choosing VM
isolation, so from then on every failure to supply one falls in the first
branch — the loud one. The silent branch only ever covered "nobody asked",
and for environments that case is gone.

What a user sees, before and since 2026-09-21:

| Situation | Before | Since |
| --- | --- | --- |
| No VM configured | containers on the host, silently | does not arise; user-session libvirt is the default provisioner |
| Configured provisioner will not start | fell back to the host with a note | **the environment refuses to start, naming the provisioner and the reason** (`SupervisorState::Failed`, the row's light, a toast) |
| No local virtualisation on this host | fell back to the host | environments refuse to start, and the log says to install libvirt or point the IDE at a provisioner; a remote or cloud provisioner runs them elsewhere once one exists |

The third row is the one that matters for packaging: a host without
libvirt does not run environments with weaker isolation, it runs them
somewhere else or not at all. Local virtualisation is one way to obtain a
VM rather than a precondition for using the IDE, which is what keeps the
packaging question below from deciding anyone's security posture.

This is what runs: "How the provider is chosen" above has no host rung,
and `taste_devcontainer::substrate` has no `Provider::Local`.

### Startup, step by step

What happens between a window opening and the primary running, in order,
with what may act on the primary at each step (audited 2026-09-21; the
code is `window.rs` → `EnvironmentRegistry::reconcile`, and the
supervisor's `reload_locked_with`).

**How it is shown** (2026-09-22): the startup takes the editor's strip
over for as long as it runs — a pinned tab, first and held current, the
other tabs dimmed in place — as a checklist of these steps over the
construction stripes, slowed to a crawl at that size, with the log the
current step is writing beneath it: the Virtual Machine log until the
container's build begins, the Environment Build log from there
(`crates/taste-app/src/startup.rs`). Each step is named as its act,
short — "Download guest image" — and a step a start did not need is
simply checked, its conclusion saying it was already so ("Already built
in this VM"); they were worded as states to be in until 2026-09-23, so
that a check needed no conclusion, and the conclusions made that
wording unnecessary. Only the active
step carries a detail, and it is that step's current substep, never a
description: "Step 2 of 9: RUN dnf install", the IDE's own line from the
VM's story, or a measure where there is one — the guest image's MiB of
MiB, git's percentage, objects, and bytes as the checkout's seed crosses
(`Event::VmProgress`, paced to once a second, in tabular figures, and
kept out of the log). A checked step says what it came to instead, as
what is now true — "Stopped 2 unused VMs. 12.4 GiB of memory available
for IDE VMs; one takes 10.7 GiB.", "976 MiB, released 2026-08-29
(44.20260829.3.1), verified 2026-09-20", "Built in 3 min 2 s: 9 steps, 7
from the cache." — the registry's steps through `Event::StartupConcluded`,
the build's and the container's worked out by the page from the log it
watched. A pending step is its title alone. The page says why
when the safe-mode environment is what is coming up — the project's
devcontainer is missing, or it failed, with the failure — and points at
the banner for the next step rather than offering a button of its own:
the page goes when the start succeeds, and a next step that vanishes
with it is no next step (David, 2026-09-23). The banner's safe-mode faces
carry it for as long as it applies — Create and Prompt Agent (which asks
for a definition to be written) when there is none, View Log and Prompt
Agent (which hands over the repair) when it failed. The safe-mode environment itself failing is
said apart: that is the machine's setup, the VM provider, or a bug in the
IDE, and no agent is offered, since there is none to hand it to. The
banner above the strip says nothing during a start; its faces are the
settled states — safe mode's Rebuild, a failed build's repair, git's
questions.

1. **The window.** `EnvironmentRegistry::new` builds the registry with
   `Substrate::unresolved()` — nothing runs against it; its target is a
   podman connection that does not exist — and the primary's supervisor
   in `NoConfig`. The window claims supervision of the folder (a file
   lock). A window that is **not** supervising sets
   `Substrate::not_supervising()` and checks the primary at once, whose
   every start then refuses by name; nothing below happens in it.
2. **Persisted tabs** are opened where the checkout is now, which is the
   folder; `Event::CheckoutMoved` carries them into the VM later.
3. **The chats** come up. The primary's agent is **held** while its
   environment is in transition (`Preparing`, `Building`, `Starting`)
   and spawned when it settles — inside the container when there is one,
   outside when the environment settled without one, so the coordinator
   can still speak. Agent environments' agents wait the same way.
4. **Reconcile**, on the runtime, supervising windows only. The primary's
   row says each step (`Preparing { what }`, `announce_preparing`, never
   over a state that knows more):
   1. *bringing up the workspace's VM*: the ladder
      (`Substrate::resolve_with`) — the named connection, else the pool
      (`Pool::ensure_one`: the VM the primary's placement names,
      `pinned_primary_vm`, else the first, else a new one), else nothing.
      The guest image is fetched here if it is not on the machine, drawn
      in the backlog's header.
   2. the legacy sweep and the stale-VM listing (reports, never removes
      a VM).
   3. environments on disk are restored (`restore_from_disk`, not the
      primary), every VM a restored checkout is in is brought up and
      registered, and one keeper per VM is connected.
   4. *placing the checkout in the VM*: `place_primary_now`, one caller
      at a time — the checkout made from the folder with its uncommitted
      work, or synced when it is there. The folder becomes the peer.
      `Event::CheckoutMoved` re-aims the panes.
   5. environments whose checkouts are still on this host are moved into
      the VM (`migrate_environment`); environments whose VM is gone are
      placed anew (`replace_environment`).
   6. each restored environment: `recheck`, its config watch, its agent
      hosting probe.
   7. **the primary's first check**: `recheck` adopts a container of its
      own left running by a previous window, or reads the config and
      says `ConfigDetected`; its config watch is armed (the keeper's
      watch on `.devcontainer/` in the VM, since the folder is not the
      checkout); its hosting probe runs.
   8. every supervisor confirms its container is still there
      (`reconcile_container_presence`); the substrate's note or log line
      is said once.
5. **The environment starts itself.** The window, on the primary's
   `ConfigDetected` or `NoConfig` (never on `Preparing`), calls
   `reload_baseline`, which is the one automatic start. It runs the
   **project's** environment when the project's image is already on the
   substrate — built by an earlier Rebuild, which is the act that applied
   the config — and the **baseline** when the config has never been
   built, with the banner offering the Rebuild; the build itself stays
   the user's Rebuild or the agent's approved `devcontainer_reload`. It
   returns at once when a container is already running. (On this host a
   container of the last session was still there to adopt; in a VM the
   containers stop with the window, and the built image is what carries
   the user's yes across launches.)
6. **Every start** (`reload_locked_with`) logs its first line as what
   asked for it and what state it found, so a container replaced under
   its agent is attributable. Then, in order: a substrate still pending
   → the environment waits in `Preparing`; a checkout the substrate
   cannot host → placed first when there is a placer (the primary's),
   refused with the reason otherwise; the config resolved and validated
   where the files are; the previous container torn down; the grant and
   the primary's priority applied; the container run.

What may start the primary, exhaustively: the window's automatic
baseline (step 5); the banner's Start or Rebuild and the row's Rebuild
(`console::rebuild_environment`); the agent's `devcontainer_reload`,
which asks when the config has drifted and runs without asking when it
has not; a typed send into a stopped environment (`revive_wanted`, never
while in transition); and a new environment's own start. Nothing else
tears a running container down except Stop and Destroy.

### The plan

**The files service** (`taste_core::files::Files`, and the **keeper**,
`taste_devcontainer::keeper`). A checkout in a VM cannot be opened from the
host, so everything the IDE does to files — the editor's open and save, the
tree's listing, `git status`, search, the ACP `fs/` methods — goes through
one API with two arms: this host's filesystem, or a service that has the
files. The remote arm is the keeper: one container per VM from the IDE's
own baseline image (which is why the baseline carries `ripgrep` now),
mounting the workspace's directory in the guest, running a small node
program that answers file requests over its own stdio. The IDE execs into
it once per VM and multiplexes every request over that pipe — the
environment channel's transport, for the environment channel's reason: an
exec through a connection costs about four hundred milliseconds and a
tree has thousands of entries. The keeper outlives every environment's
container because the files do; a project's container is rebuilt and
stopped and passed over, and the editor's view of the checkout must not go
with it. The API blocks, on purpose: a `Files` call belongs off the main
thread exactly where its `std::fs` predecessor did, and taste-core stays
free of a runtime. Every path is the checkout's own, in whichever world it
is in — the container that mounts the checkout sees the same path, so
nothing anywhere translates.

The keeper's image is built in a VM the first time; a copy of it is then
saved on this host, under the workspace's key
(`$XDG_CACHE_HOME/taste-ide/images/<key>/`), and the workspace's next VM
loads that in seconds rather than building it for a minute
(`image::ensure_image_kept`, 2026-10-22). The copy is per workspace and
never shared: it comes out of a VM, where agents run, and the keeper's
image goes under every checkout in the VM that loads it, so one project's
VM seeding another's would carry whatever was done to it across the line
between projects. Sharing one across projects wants an image from a
builder outside every VM — published and pinned by digest — which there
is not yet.

**Agent environments live in the VM** (as of 2026-09-20). Creating one
clones the main checkout on this host as before — that clone is now the
**peer** — then makes the checkout in the guest by git's own transport: an
empty repository there, the peer's refs pushed into it over the VM's ssh
forward with the workspace's identity (`receive.denyCurrentBranch =
updateInstead` makes the push check the branch out), and the peer stripped
to refs and objects with HEAD parked on an unborn branch, so a fetch may
update any branch and `status` on it is honestly empty. The placement is
recorded beside the peer (`placement.json`), which is the one fact the
disk cannot say on its own. The supervisor reads the checkout's
`.devcontainer/` through a host-side **mirror** refreshed from the files
service before every recheck and resolve, so discovery, hashing, and the
staged build context read the bytes the checkout has without knowing where
it is; the container is started by the VM's podman with the checkout bound
at its own path there. The snapshot runs **where the files are** —
`taste_git::snapshot::script`, the same definition as the library's spelled
in git plumbing, run through the keeper — and the ref is fetched home to
the peer with the branches, which is what review and publish read. An
agent's `fs/read_text_file` and `fs/write_text_file` go through the files
service its aim carries, and the MCP tools that walk files — search,
listing, find, conventions, git status — answer through it: `rg` and `git`
run beside the files in the keeper's container and only their output
comes here, which is why the baseline carries ripgrep. A remote container's
forwarded ports are published on the VM's loopback and brought to this
host's by one `ssh -N -L` per container, started when it runs and ended
when it stops, so the port tab and the browser face dial the address they
always did. **The IDE holds the port; the tunnel feeds it.** The ssh
forwards each port to a unix socket of the IDE's
(`Keys::ssh_relay_argv`), and the supervisor listens on both loopbacks
and relays what connects (`relay_port`) — so the IDE sees each
connection, and the port is held by the IDE's process, gone with it,
where a tunnel left by a killed IDE once held 8000 until a sweep killed
it under the next one. **A connection to a port nothing serves starts
its service**: before relaying, the app's hook
(`taste_devcontainer::activation`, `window::activate_service`) looks for
the task that serves the port — the task whose own `env` in the Taskfile
sets `PORT` to it, the twelve-factor convention the server itself reads,
which any tool can read where a block of this IDE's own in
devcontainer.json could only be read here (`taste-taskfile`; David,
2026-11-13) — and when it is not running and the container has no
listener on the port, starts it as the row's play does and holds the
connection until the server listens, up to a minute, so the page that
asked loads (David, 2026-10-24). A tunnel is no longer restarted when a
state is republished over an unchanged container. Where the supervisor
has no runtime to relay on, it forwards straight to the loopback as it
used to. **Each Ports row graphs its traffic**, in and out, over the
last five minutes: the guest is the IDE's, root included, so beside the
forward the supervisor keeps an nftables table there (`inet taste_ports`,
`taste_devcontainer::ports`) with a pair of chains per environment that
count bytes to and from each published port on the input and output
hooks — TCP and UDP alike, which the kernel's per-socket counters never
gave (the port-traffic spike's conclusion 3 is superseded by this) — and
the registry's meter reads them every five seconds with one `nft -j list`
over ssh. The rules accept everything; they only count. **Personal's
forwarded ports are announced to the user's local programs**
(`taste_core::discovery`): each IDE writes
`$XDG_RUNTIME_DIR/taste-ide/ports/<workspace-key>.json` — every port's
number in the container, the address and number it answers on here, its
label and protocol — in one directory whether the IDE runs natively or as
the Flatpak (which is granted `xdg-run/taste-ide`), one file per
workspace, so several IDEs at once never collide. A file is live while its
IDE holds an exclusive `flock` on the `<workspace-key>.lock` beside it: a
reader that can take a shared lock has found a crashed IDE's file and
skips it, and the next IDE sweeps it. Zeroconf was rejected for this: it
announces on the network, and these ports are this machine's alone
(David, 2026-10-18). Agents learn it from the guidance's PORTS paragraph,
and the `environment` tool lists each port with its address here. The keeper's recursive watch on the checkout drives config
rechecks in place of inotify — every edit under `.devcontainer/` is one
recheck a quarter second later. Placement is by capacity across the
workspace's pool (`Pool::place`, "The pool, concretely" above). Not yet:
watching a remote agent environment in the panes is refused — the tree
and editor read one remote checkout, the primary's, and aiming them at
another environment's VM path is the next step of the files service.

**The primary lives in the VM too** (as of 2026-09-21; David, 2026-09-20:
"The primary env is on a VM, same as agent envs"). At reconcile, once the
VM is up and its keeper connected, the registry places it
(`EnvironmentRegistry::place_primary`): a checkout made in the guest by
git's own transport, the folder's branches, tags, IDE refs, and
remote-tracking refs pushed in, and its uncommitted work carried as a
snapshot ref and restored over there as exactly what it was. From then on
**the folder the user opened is the primary's peer**: the checkout in the
VM is the working copy of record, and the panes read it —
`Workspace::checkout_path()` and `Workspace::files()`, moved by
`Event::CheckoutMoved`. The file tree lists it through the files service
(`git check-ignore` beside the files answers what the walk here decided
from `.gitignore`); status, stage, unstage, discard, commit, switch,
stash, unstash, conflict sides, and rebase go through
`taste_devcontainer::Worktree`, one call per operation, libgit2 here and
`git` there; the editor opens, reloads, saves, reverts, and diffs against
HEAD through the checkout's files, and reopens its clean tabs at the new
place when the checkout moves; content search and the file index are
`rg` beside the files; the semantic index is built over `Files`; Dispatch
reads its attachments where the tree read them. The git views that read
REFS — log, branches, ahead and behind, review, issues, fetch and push
with the user's keys — stay on the peer. **The folder's working tree is
fast-forwarded when it is clean** (`peer::sync_primary_peer`): after
every snapshot, and at once after every commit, switch, or rebase the
tree makes in the VM — and two seconds after any ref moves in the
checkout by other hands, the agent's or a shell's, which the keeper's
watch sees on `.git/HEAD`, `.git/refs/heads/`, and the packed refs: a
snapshot, then the sync, for every environment in a VM — the checkout's branches are fetched into
`refs/taste/vm/`, every branch not checked out here is moved to what the
checkout has, the checked-out one is fast-forwarded when the folder is
clean and left with a note when it is not, a folder that is AHEAD (the
user committed here with another tool) is pushed into the checkout, and
two sides that both moved are named as a divergence and left for the
person. Pull spans both: the fetch is the peer's with the user's keys,
the peer's remote-tracking refs are pushed into the checkout, the rebase
runs where the working tree is, and the peer is synced after. **This host
fetches; the sandbox merges** (2026-10-26). The rebase, the fast-forward
with the autostash put back over it, and a rebase's Continue run in the
environment's own container (`Worktree::with_sandbox`), not through the
files service: the files service is one per VM, shared by every
environment in it, so its git reads no attributes and runs every filter
as `cat`, and a repository's own `merge=` driver, or a filter that has to
see both sides, never ran there. The container is where that
repository's code already runs, so its merges run there too (David:
"we should use custom merge drivers inside the container+VM sandboxes,
which is where complex merges should all happen, anyway"). Safe mode's
baseline binds the checkout read-only, so its merges stay with the files
service, as does one the container cannot start at all (podman's 125, or
no `git` in the image), before anything has been touched. Nothing merges
content on this host: a review lands by fast-forward, and what the
merged-branch check computes in memory is never written. One merge is
still the files service's: the sync's stash put back over a folder that
was ahead (`SYNC_SCRIPT`), which keeps the stash for Unstash when it
does not apply rather than merging it. **A `filter=` driver runs there too**
(2026-10-26), Git LFS's among them: stage (the clean filter), discard,
switch, a conflict's side (the smudge), and stash and Unstash (both) go
to the container, and status, which the files service still answers,
asks the container only about the files a filter applies to — the files
service's `cat` took an LFS file's content for a change against its
pointer forever — refreshing their stat data there, which never stages
anything (`Worktree::filtered_unchanged`). The driver is the image's to
carry (`git-lfs` in the Dockerfile); without it, git's own refusal is
what the file tree shows. The folder's mirror needs no filter: both
sides snapshot a file's bytes, so a filtered file cannot loop it the way
an `ident` one did. Not yet: an LFS object reaches the remote only with
a push that carries it, and the push is this host's while the objects
are in the checkout's `.git/lfs`. The primary
is snapshotted on the same cadence as every other environment now, and
the two early returns that kept it out are gone.

**A branch rewritten here is pushed over, never pulled** (2026-10-19).
An agent rebased a pushed branch onto `main`, and the user's held Pull
then rebased it back onto its own pushed copy: the branch was "1 behind"
its upstream, and that one commit was the same change as one of its own.
So a branch that has diverged from its push target is checked for being
its own rewrite (`GitWorkspace::rewrite_dropping`): every commit the push
target has that it lacks makes the same change as one of its own (git's
patch-id), or the push target's tip is one the branch itself has held
(its reflog, where the mirror's moves land too). Such a branch reads
`↓ 0` (`SyncStatus::rewritten`), Pull — click or hold — moves nothing and
says why (`PullPlan::Rewritten`), and Push's hold replaces the old copies
with `--force-with-lease` on the tip last seen there, as it does for a
fork's rebased branch; a click says what the push replaces, and how many
of those commits make a change the branch no longer has. Someone else's
commit among them is not a rewrite, and Pull's rebase is still the answer.

**The header's three arrows** (David, 2026-10-19: "I'm rebasing branches
for PRs all the time"). Pull had one target, the branch's upstream, which
for a pull request's branch is its own pushed copy — the wrong thing to
rebase onto almost every time. Now each button has one target, a click
does the light thing and a hold the heavy one, and the counts are by
change, not by commit:

- **⇊ N** — the canonical branch: the branch's base when it has one, else
  the default remote's default branch (`origin/HEAD`, then `main` or
  `master`), never a local branch (`GitWorkspace::canonical_of`). N is the
  changes there the branch lacks. A click fast-forwards when the branch has
  nothing of its own; a hold rebases onto it. Absent on that branch itself.
  Its arrow is a ↓ with a double stem, since neither ⇊ nor ⇓ is in
  Adwaita Sans, and a fallback's sat heavier and apart from its count. All
  three arrows are drawn by one function (`sync_arrow.rs`), in the UI font's
  own ↓ box and at a weight taken from it, so they stay one set.
- **↓ N** — the branch's own copy on the remote, for commits someone else
  pushed to it: a click fast-forwards, a hold rebases. 0 when what it lacks
  is its own old copies (above).
- **↑ N** — push, N being the branch's own commits, not the ones a rebase
  brought along from the canonical branch; amber when the push replaces
  history, which is a hold.

The holds (`filetree::push_hold_for`): a plain push of a branch is a click
and replacing it two seconds; on the default branch's own checkout every
push is two seconds and replacing its history ten.

**What a fetch brings reaches every checkout.** The fetch is the folder's,
with the user's keys; no checkout in a VM can make one. After the file
tree's Fetch and Pull, after a background fetch that moved anything, after
a Push, and after an agent's `git_fetch`, Personal's checkout is given the
folder's remote-tracking refs as its own, and every other environment the
folder's default remote's as `upstream/*`, beside `origin/*` (the folder's
branches, `update_from_main`) and `personal/*` — given with Personal's
branches, whenever either moves (`peer::UPSTREAM_REMOTE`). An environment
rebasing a pull request's branch onto `origin/main` was rebasing onto the
user's local `main`, however long ago that was pulled.

**Personal's checkout tracks what the folder tracks** (David, 2026-10-20:
"I don't even want the agent to be able to set it; I just want it to be
correct"). It was given the folder's remote-tracking refs and no remote to
own them, so git would not take `origin/<branch>` as an upstream and `git
status` counted nothing. Now its remotes' URLs and fetch rules and every
branch's upstream are the folder's (`GitWorkspace::tracking_config`,
`peer::share_tracking`), written at every share and after every sync pass,
and only when they differ: one the agent sets lasts until the next ref
moves. A URL's userinfo is dropped where it can be a token, and push URLs
and URL rewrites are not given at all.

**An agent fetches through the IDE** (`git_fetch`): the folder's fetch,
then the share above, answering with the refs that moved and how long ago
the folder last fetched (its `FETCH_HEAD`). A remote whose key would ask
the user for a touch, a PIN, or a passphrase is fetched only when the
call says `ask_user: true`, and then through the strip and agent the
file tree's Pull uses; otherwise nothing runs, and the answer says why
(David, 2026-10-19: "it's allowed, but it shouldn't be accidental").

**An agent is told what happened to its git** (`Supervisor::note_for_agent`).
The user's Push publishing its branch, the user's Pull moving it, and the
folder sending the user's own commits into its checkout each leave a note,
which the chat puts ahead of the agent's next prompt, once, with a meta row
saying it went: an agent that did not know its branch had been pushed
reworded it and told the user to push it plainly, which the remote
refuses. The supervising window's
first check of the primary runs from reconcile, after placement, because
a container started before the move would bind the folder. A folder that
is not a git repository has nothing to move: the primary stays on this
host, and — there being no host rung — refuses to start until the folder
is one; the tree's Initialize offers it.

**The fetch is drawn where the environments' facts are** (David,
2026-09-21). The guest image is fetched once per machine, at the first
VM's provisioning, and for that minute the backlog's header carries a
download glyph and a rule in the accent colour filling as it goes, with
the numbers in the tooltip: how much of how many megabytes, the rate, the
time left, and where it lands. The registry publishes the progress as it
runs (every phase change and every few megabytes, never every chunk), the
header re-reads the disk once a second while it is up — the download's
part file is the measure — and Refresh re-reads it too when the last word
was not "ready". Decompressing and verifying show the same way; ready
hides it. `TASTE_PROBE_GUEST_FETCH=612/976` poses it for a shot.

**Verified live, 2026-09-21, on this host.** The live test
(`TASTE_PROVISION_TESTS=1`, `tests/provision.rs`) passes end to end in
about a hundred seconds: a VM defined and reaching a podman that answers
over its connection in 22 s from start, a container in it on a different
kernel from the host's (7.1.10 against 7.2.5), rootless as `core`, the LAN
refused from inside a container, the keeper's container up in 30–50 s (the
baseline image built in the guest), an environment cloned into the VM,
its config mirrored, its snapshot taken there and fetched home, its
baseline started by the VM's podman, and everything destroyed with
nothing left. Three things the first boot found, each now a fix with its
reason beside it: the guest's egress rule has to accept
`established,related` first, because passt sources the IDE's own ssh from
the LAN-side gateway and the guest's replies were being rejected; DNS has
to be allowed through, because passt answers it from the host's resolver
at that same gateway address; and a checkout in a VM is bound with the
**shared** SELinux label (`z`), because the keeper is a second container
over the same files and a private label (`Z`) locked it out of them.

**What of this exists, as of 2026-09-21.** All of Phases 0 to 2 below,
and the flip: the files service and the keeper; `Checkout` and the peer,
threaded through every host-path reader so the compiler named each one;
the provisioner lifecycle (`LibvirtSession`: create, start, wait for
podman over the registered connection, stop, destroy, facts), the
workspace's pool (`Pool`) with placement by capacity, and
auto-provisioning at reconcile; agent environments and the primary alike
placed in the VM, snapshotted there on the chat's cadence, their peers
synced; the restore path with its callers (an environment whose VM is
gone is placed anew from its peer and last snapshot; the primary's fresh
checkout gets the peer's last snapshot, or the folder's own work); the
VMs shown in the Resources view with what they commit, stopped with the
window, and named in the startup sweep when their workspace has left the
machine; and no rung below any of it — `Provider::Local` and
`Provider::Machine` are gone, and an environment without a VM refuses to
start with the reason. `taste_core::chatarchive`, the host-side
conversation stash, is wired as before: appended per turn, swept at
launch, forgotten with its environment, and replayed onto the pane under
a banner when the agent has no history and this machine does. Still
prose: Phase 3's AWS and Azure (GCP shipped 2026-10-03) and Phase 4
(the WebKit residual),
and host-side egress enforcement, which needs root this design has
nowhere.

**Phase 0 — the guest contract.** Fedora CoreOS configured by Ignition,
podman inside, ssh in, **never self-updating** (Zincati off; a guest is
replaced, never updated, and its environments restored into the
replacement). Portable by construction: the
stream metadata carries a `sha256` and a `signature` for the local qcow2
**and** the AWS, GCP and kubevirt image IDs for the same release, so one
stream and one version resolve to either tier. **Guest images** — the
qcow2 and the cloud image IDs, not to be confused with the VM
provisioners below — are managed the way this project already manages
fetched artifacts: pinned, digest checked, deliberate to move, which is
`taste-models`' shape rather than a new one. One update path: the image
cache updates what NEW VMs are built from, and a running guest never
changes.

**Phase 1 — clone locality.** The gate, closed. A checkout that lives
where the containers are, git as the transport, snapshot refs for what is
not committed, and the file surfaces gated on `Checkout::Local` versus
`Checkout::Remote` so the compiler enumerated what could not work rather
than leaving it to be discovered.

**Phase 2 — the provisioner, user-session libvirt first.**
`qemu:///session` is the default: rootless, no root anywhere, and it
gives the IDE what `podman machine` withholds — a network backend it
controls, sizing it can change, and a definition it can read back.
Provisioning terminates where the substrate already expects it, at a
registered podman connection, arriving as `Provider::Vm`.

**Egress policy cannot live where it should, and this is the correction of
a claim made here before it was checked.** The right place is the host,
outside the guest, because a stack inside the guest is one a compromised
guest can switch off. There is no way to say it: libvirt's passt
`<backend>` element accepts `type`, `tap`, `vhost`, `logFile`, `hostname`
and `fqdn` and nothing about egress — read off libvirt 12.0.0's own
`domaincommon.rng`, not assumed — passt itself has no CIDR filter, and a
host firewall rule would need root, which this design has nowhere.

So it is **nftables inside the guest**, delivered by Ignition
(`taste_devcontainer::provision`): internet allowed, RFC1918 and
link-local rejected on output, which covers every container in the guest.
What that stops is the threat that exists — project code in a container
reaching the user's router, NAS or printer, since containers get no
`NET_ADMIN` and a repo-supplied config asking for it is refused. What it
does not stop is somebody who has become root in the guest itself.
Host-side enforcement is the hardening this wants next and it is not
done.

**Phase 3 — cloud provisioners.** Small, once Phases 0 to 2 exist:
authenticate, create a host from the same stream, register a connection.
Nothing below the substrate learns a new word. **GCP shipped 2026-10-03**
(VM provisioners → "Cloud hosts, as built"), on `taste-gcp`, which the
GLM-5.3 route built first; AWS and Azure remain.

**Phase 4 — close what none of it closes.** WebKit on a remote dev
server's page is the widest residual and the one most worth bounding.

**Host packaging, settled.** `qemu:///session` needs libvirt and qemu,
and stock Silverblue and standard Bluefin ship neither — verified against
the base image, which carries `podman` and `passt` and no virtualisation
at all. Only Bluefin DX has them.

The IDE therefore **requires a VM provisioner, local or remote** (David,
2026-09-18: "it's okay to require a local or remote VM provider. Assume we
have libvirt on the user session for now. A user who lacks that can either
install it (relaxing 'nothing is installed on the host') or connect to a
cloud API to obtain VMs"). The default assumption is a user-session
libvirt on the host; a user without one has two ways forward and neither
is a weaker sandbox:

- **Layer libvirt and qemu**, or run Bluefin DX, which ships them. This is
  the case that amends "nothing is installed on the host", and it is now
  amended rather than defended — the promise was about toolchains, and it
  cost isolation to keep for virtualisation.
- **Point a cloud provisioner at an account** and run environments there.
  No host virtualisation at all, and the same VM boundary.

What does NOT exist is a third way: there is no rung that runs
environments on the host with less isolation. See "There is no rung below
VM isolation" above.

## Resource policy

- Lazy everything: clone on environment creation, container build on
  first need, agent spawn on first prompt.
- Image dedup by config hash (the common case: every env of a workspace
  shares one image).
- Idle-stop: environments with no chat activity and no running exec for
  a configurable-by-convention interval get their container stopped
  (state survives; restart is cheap). A soft cap on concurrently
  *running* environments, surfaced in the fleet view rather than
  silently enforced.
- Disk honesty: the fleet view shows per-environment footprint (clone +
  target + volumes); `env_remove` reports what it frees.

## Phases

Detailed sequencing lives in ROADMAP.md. In outline:

0. ~~**Multi-chat tabs**~~ — **shipped, then superseded (2026-09-01).**
   N ChatPanes in an AdwTabView, with a chat list in WorkspaceState. The
   laziness it introduced survives and was the point — a remembered chat
   connects on first selection, never at startup, which is the same
   laziness environments needed — and so does one chat per environment,
   which the strip enforced by hand. **The tab strip itself is gone.**
   Once every chat had an environment, a strip of chats was a second
   environment switcher beside the panel that is the real one, able to
   disagree with it about where the user is. The chat pane now shows the
   selected environment's conversation, one per environment, keyed in the
   state so nothing can recreate the situation (v5). "New chat" is not a
   gesture any more: a new conversation is a new environment, and a new
   environment is an issue started (v7: environment ids are issue ids).
1. **Auth proxy** — new crate, per-spawn env injection, placeholder
   tokens. Ships value alone (hardening #1) even before relocation.
2a. ~~**Environment core**~~ — **shipped.** `EnvironmentRegistry` owning N
   `Supervisor`s, identity injected rather than derived; all derived names
   in one `taste_core::environment` module; per-env volumes, ExecContexts,
   staging and sockets; images keyed by build hash and shared;
   `taste.workspace`/`taste.env` labels with reconciliation by label; the
   clone lifecycle (`create` clones with libgit2, `destroy` enumerates
   unpublished work first); old-scheme containers and images swept and
   reported once; tagged devcontainer events with every subscriber
   rewritten; WorkspaceState v3 (`ChatEntry::environment`, environment
   metadata), discarded not migrated. The MCP server and the Containers tab
   still act on the primary only, and the server still binds only the
   primary's socket.
2b. ~~**Environment surfaces**~~ — **shipped.** One MCP socket per
   environment, the environment attached at accept time, and every
   environment-facing tool routing on it (IDE-facing ones deliberately do
   not — see MCP above); `taste_acp::AgentAim`, which turns a chat's
   binding into the checkout, socket and mode a spawn needs, so an agent
   follows its environment without the spawn path knowing what an
   environment is; the per-chat "Give This Chat Its Own Environment"
   affordance that clones off the main thread, records the binding in
   `ChatEntry::environment`, respawns the chat's agent against the new aim
   (`session/load` carrying the conversation), and names the environment in
   the tab. Binding is one-way and closing a tab does not destroy its
   environment — the clone is the only copy of that agent's work, and
   environment lifecycle belongs to phase 5. `WorkspaceState::environments`
   stays deliberately **unwritten**: its documented job is what the disk
   cannot say — a human name — and there is no naming UI yet; filling it
   with slugs the clone directory already carries would make it a second
   inventory that can disagree with the first.
3a. ~~**Mediated git plumbing**~~ — **shipped.** `publish_from` /
   `update_refs_from` between two local paths, libgit2 only (a `git fetch`
   would run the other repository's hooks — the host-boundary crossing this
   design refuses); `refs/taste/*` read/write without HEAD, index or
   working tree; branch enumeration by prefix with ahead/behind.
3b. ~~**Mediated publish + review inbox**~~ — **shipped, and the inbox
   half has since been REPLACED by the review lifecycle (phase 9); what
   follows is what 3b landed.**
   `publish_branch` and `update_from_main` on agent-environment sockets
   only — the primary is the hub, and neither tool is even listed there.
   Publish is fast-forward by default: divergence comes back as a refusal
   naming the commits a force would cost and the rebase that avoids it, and
   `force: true` does not force — it asks the *user*, in a prompt naming the
   branch and the loss, and an unanswerable question is a no (the
   `devcontainer_reload` gate, applied to the second thing an agent can
   destroy). Update carries `agents/*` as well as the user's branches, which
   is what makes an integration environment possible. On the
   user's side, an Inbox filter beside Dirty/Staged: published branches with
   summary, age and ahead/behind against the current branch; opening one
   lists its changed files against the merge base; bulk Merge and Delete
   Branch in the existing bottom panel. A merge that would conflict is
   computed in the object database and refused whole — nothing half-applied,
   no second conflict UI. Freshness rides the existing status refresh, so
   the `.git` watcher, fetch/sync and the publish tool's event all move the
   count.
4. **Relocation** — **shipped, and now working everywhere.** The agent
   spawns inside the env container when Running and outside-confined
   otherwise, bridged by session/load; hosting is probed per container and
   refused with a reason. The socket-direction inversion landed as this
   phase's second batch: the container's own helper binds the MCP and auth
   endpoints and multiplexes them over `podman exec` stdio, no IDE socket is
   mounted into a repo-built container any more, and the SELinux gate that
   refused relocation on every enforcing host is lifted — proven live on one.
   See "Relocation" above.
4c. **Live shells** — **shipped.** The IDE serves the ACP terminal
   extension in container mode. What the protocol models was checked rather
   than remembered: the crate's v2 draft terminals are *agent*-owned and sit
   behind a feature this workspace does not enable, while v1 — what the IDE
   negotiates — is client-served, five requests (`terminal/create`,
   `output`, `wait_for_exit`, `kill`, `release`) and one
   `ClientCapabilities::terminal` flag sent once at `initialize`. That makes
   advertisement per connection, which is per session, and that is the
   honest mechanism here rather than a limitation: a topology change is
   already a respawn, so a relocating session comes back advertising
   terminals and one dropping to safe mode comes back without them, with
   per-request refusal covering the window in between. The gate is
   *relocation's* gate, derived from it rather than re-decided from
   `AgentHosting`, because two predicates that must agree eventually do not.
   Commands compose through `ExecContext::resolve_for_agent_in` — the same
   `podman exec` route relocation and `ide_exec` take — so the agent git
   policy rides along (applied after the agent's own variables, so a request
   cannot shadow it) and one environment stays of record. No permission
   prompt per terminal: creating one is exec authority the agent already
   holds there, and a dialog whose only answer is yes is how consent gates
   stop being read — supervision is the Kill button instead. The channel was
   deliberately **not** extended: a terminal the agent asks for is the IDE
   running `podman exec` in its own right and wants nothing from that pipe,
   so `Open` stays container→IDE and `Service` stays a closed set of two.
   The shell roster (`taste_core::shells`) landed as the data half — user
   terminals, agent terminals, `ide_exec` mirrors and lifecycle streams, per
   environment, with per-shell watchers so output never rides the broadcast
   bus. The console rendered agent terminals and exec mirrors as read-only
   VTE tabs for a while; it does not any more (see above) — the transcript
   was already saying it, and the roster remains as the data half.
   **One assumption did not survive contact.** The pinned Claude Code
   adapter (`@agentclientprotocol/claude-agent-acp` 0.113.0, as 0.73.0,
   0.81.0, 0.99.1, and 0.107.0 before it) never sends `terminal/create` — the string is not
   in the package. It runs Bash in its
   own process and *reports* what it ran, as
   `ToolCallContent::Terminal { terminal_id }` plus `_meta.terminal_info` /
   `terminal_output` / `terminal_exit`, gated on the client advertising
   `_meta["terminal_output"]`. That is the v2 draft's agent-owned model
   carried over `_meta` as a v1 extension; the only capability the adapter
   reads called "terminal" is `auth.terminal`, the sign-in TUI. So the IDE
   serves both directions on the one gate: correct client-served v1 for
   agents that ask, and this reporting path for the default agent, both
   landing in the same roster so the console renders them identically.
   Honest asymmetry: agent-owned rows are **not killable** (the process is
   inside the adapter, there is no child to signal and no request to ask
   with) and their output arrives once with the tool result, so the row
   appears while the command runs and fills in when it ends. The console
   says so in the disabled button's tooltip rather than offering a control
   that would do nothing. Proven live on an enforcing host against an
   ordinary confined container: terminals offered, commands run in the
   environment's own container, a long one watched and killed from the
   roster, safe mode advertising nothing and refusing with a reason.
5a. ~~**Fleet view + watching**~~ — **shipped.** The console is the
   environments view (a list then, one environment's detail now): name
   (human when given, slug otherwise), mode and container state live off
   the tagged events, bound chat with a busy indicator, branch,
   published-branch count, an unpublished marker, disk footprint and
   per-environment token spend,
   with Start/Stop/Rebuild/Nuke, Open, Rename and Destroy per row and the
   selected row's build log, shells and podman resources beneath (all
   three later flattened into the strip's own tabs; see phase 10). The
   row model is pure data (`taste-app/src/fleet.rs`) assembled from the six
   places those facts live and tested as such — gadget mode and the varlink
   read model consume rows, not six sources. Two costs are kept off the
   render and off the main thread: the per-environment git pass and the
   footprint walk, both cached and refreshed on demand. Destroy enumerates
   what the clone holds *before* the button becomes sensitive.
   Watching landed whole: "Open Environment" — from a fleet row or a chat's
   own environment row — aims the tree and git views at that clone, says
   so on the backlog pinned under the tree (which is also the one click
   back, and the switcher), keeps the active filter
   (the Dirty view over an agent's clone *is* the live review), locks every
   row, disables every write at the control and refuses it again at the
   entry point, and gives the clone a watcher for exactly as long as it is
   watched. Files opened from it are read-only editor tabs badged with the
   environment, and they stay that way afterwards, because the predicate is
   whose checkout the file is in rather than what the tree is showing.
   (Read-only no longer, since 2026-10-26: every environment is the user's
   to edit, commit in, and push from — "Every environment is the user's to
   work in" above.)
   That predicate also fixed a real bug it uncovered: the editor bounded
   every write by the *window's* workspace root, so an agent's mediated
   write to a file in its own clone was refused for being outside the
   workspace. Writes are now bounded by the checkout that owns the file.
   The roster is complete — the user's own terminals register themselves
   (interactive; closing the tab is how they end) and the build/lifecycle
   stream is a roster row of its own.
5b. **Gadget mode + varlink + notifications** — *done.* The compact fleet
   card below an `AdwBreakpoint` at 520sp (`gadget.rs`), the
   `net.davidstrauss.taste.Fleet` varlink service on a per-workspace socket
   (`taste-fleetlink`, IDL checked in and served over
   `GetInterfaceDescription`), and GNotifications for the moments needing
   the user (`notify.rs`, one pure decision function). All three consume
   `fleet::FleetRow` through one projection, `fleet::snapshot` — the card
   renders the same `Snapshot` struct the socket publishes, so no surface
   grew an inventory of its own. The service is read-only: a control
   interface, if ever wanted, gets its own name and its own argument about
   authority.
6. ~~**Orchestrator**~~ — **shipped**, then simplified into the
   coordinator (2026-09-06). Orchestration tools on the primary's socket —
   the user's own chat's — and on no other (the `publish_branch`
   precedent, for a stronger reason: these spawn agents), with every arm
   re-checking the socket rather than trusting that the tool was listed.
   There is no designation: it was a switch in the chat's settings,
   insensitive on the primary because every unbound chat shared the
   primary's socket, and one chat per environment left no unbound chat.
   `issue_start` runs cap → issue pre-flight → create → start → prompt,
   so the cheap refusals cost no clone and a lost start leaves an idle
   chat rather than a misdirected one; per-level model config rides the
   session's own advertised
   options. The strip answers over `taste_core::orchestration`, shaped
   like the UI probe: plain data out, never a pane, and no request
   variant for answering a sub-chat's permission prompt. Proven live
   against a real Claude Code session (`taste-acp/tests/orchestrator.rs`):
   tools present on the coordinator's socket and absent from another
   environment's (the test now spawns the coordinator in the primary; the
   live run has not been repeated since the simplification), the model
   calling what is now `issue_start` off the descriptions alone,
   and the task landing in a second agent's real ACP session.
7. ~~**Issues**~~ — **shipped.** `refs/issues/queue` with one directory per
   issue, comments as sibling files, and ids allocated inside the
   compare-and-swap; five tools on every socket with the caller's identity
   taken from it; the close gate enforced in `issue_update` against the
   same mergedness primitive the review inbox renders; the queue and its
   composer in the environments tab (the queue became an ordered backlog
   in phase 9); `openIssues` through `fleet::snapshot`
   to the card and the socket (read model v2); and the ride-along on the
   user's push and sync. The ref substrate gained `commit_to_ref_at` on the
   way — see "Issues: a ref, not a service" for why a swap against the
   ref's *current* tip is not a swap at all.
8. ~~**Baseline environment**~~ — **shipped** (the safe-mode half of the VM
   substrate, taken ahead of the VM itself because it needed none of it).
   Safe mode stops meaning "no container": an in-tree, digest-pinned
   baseline definition carrying node, git and an inspection set runs
   whenever the project's config is absent, unbuilt, malformed or refused
   by the security validator, with the clone bound read-only and the
   security validator still running *before* the rung is chosen. The mode
   predicate split in two (`is_container` keeps meaning container mode, so
   every write check and lock stayed correct untouched; `has_exec_target`
   is what the exec gates ask), the authority rides a `taste.authority`
   label so adoption cannot mistake a baseline for the project's, and drift
   became one question, which is what makes a repaired config raise the
   banner. `NoConfig` is no longer a dead state. Proven on real podman with
   SELinux enforcing (`taste-devcontainer/tests/baseline.rs`): the
   container starts for a repo with no config, node and git run in it, a
   write to the checkout from inside fails and leaves the host copy
   untouched, an IDE-mediated write to `.devcontainer/` lands and is
   visible through the read-only bind, and the repaired config then reads
   as drift. Two bugs fell out: the config watcher was armed only after a
   successful parse — so a malformed `devcontainer.json`, the one file the
   repair loop exists to edit, raised no events — and the baseline's shared
   staging directory needed atomic writes, because two environments coming
   up together is the normal case and `fs::write` truncates before it
   fills. Still open: relocating the agent *process* into the baseline (one
   predicate in `ChatPane::relocation`), and bundling the image as an OCI
   archive rather than building it locally on first need.

9. **One branch per environment + the review lifecycle** — **shipped,
   model and surfaces.** The three moves are one idea: the environment is
   the unit of review. `agents/<env>` is
   derived from the id and moved by every publish, so `publish_branch`
   collapsed to `publish` with no topic to name; the inbox became a state
   each environment is in (Working → FlaggedForReview → Merged/Rejected →
   destroyable), persisted with the environment (state v6) and stopping the
   container when it leaves Working; and `branches_published` became
   `review_list`. Mergedness stopped being two copies of `ahead == 0` and
   became one function the close gate and the review state both ask. A
   claim is now a first-class env↔issue link readable from both ends,
   released with a comment trail when its environment is destroyed, and
   enough on its own to arm the close gate. The queue gained a
   user-authored `order` file — IDE-side operations, deliberately not agent
   tools. `agents/<env>/<topic>` is a dead generation: reported, never
   migrated.

   The surfaces followed. The Inbox filter is **deleted**, not deprecated:
   review is a state, the fleet is the list, and a flagged environment is
   marked on the row you already look at (an accent rail and an eye —
   deliberately not a fourth traffic light, since a flagged environment's
   container is stopped and its light is honestly grey — off, not
   failed; red is for a fault). The console's
   environment detail leads with a review band carrying the branch, the
   target, the ahead count and the mergedness, plus Open Review, Merge,
   Reject and — once settled — a Destroy with nothing left to warn about.
   Open Review is where the inbox's own machinery survived: one branch's
   changed files against the merge base, which is why the filter could be
   deleted rather than replaced. The console's Issues section became the
   Backlog panel in the flank. Gadget mode stopped being a bespoke card
   and became those two panels, moved. `BranchesArrived` became
   `ReadyForReview`, one per environment. The varlink read model went to
   **v4** — the first bump that removes a field: `inbox` (a sum of
   published branches, which counted checkpoints) is gone, replaced by
   `flaggedForReview`, and rows gained `review` and `workingOn`.

10. **One flat strip, and nothing above it** — **shipped, 2026-09-02.**
    Two moves that arrived together and are one idea: the console stops
    nesting, and it stops repeating the panel.

    Log, Shells and Resources were an `AdwInlineViewSwitcher` over an
    `AdwViewStack` inside one pinned "Environment" tab — a row of
    tab-shaped controls under a row of tabs. They became real pages in the
    console's own `AdwTabView`, siblings of Services and of every
    terminal, and the responsive ladder went with them: below
    `CONSOLIDATED_MAX_WIDTH_SP` those pages are *transferred* into the
    editor's strip (`tabfamily`, `Editor::graft_pages`), so the window has
    one tab strip and a terminal's pty crosses the breakpoint untouched.
    `TASTE_PROBE_ROUNDTRIP=1` makes the trip and shoots what came back,
    which is how "nothing rearranged" is checked rather than asserted.

    What described the environment landed, for one round, in a pane header
    above the strip. That header is now deleted outright, and every fact in
    it found a new home rather than being dropped. Name: nowhere, because
    the backlog already names the selected environment and nothing below
    it should say it again. State, working-on and the review
    band moved into the environment tab's own content (what that round
    called "Log"), which now leads with an `AdwBanner` when the environment
    is flagged — a persistent condition wants a persistent widget. Tail
    moved into a toolbar directly above the log it controls. Refresh and
    the environment `⋮` menu became that tab's first row. New Terminal
    went there too, and has since come back out to the tab bar's end
    where it belongs (2026-09-02) — the objection that put it in a page
    was real but the conclusion was wrong: this pane's pages move to the
    editor's strip at the consolidated rung while its tab bar stays
    behind, so an end widget *left there* is a control that leaves the
    window at 960sp. Bar furniture does not graft, so the rung change
    installs it on whichever bar is hosting the family instead. Container
    state, drift and "you have to answer something" became the
    environment tab's icon, indicator and `needs-attention`.

    The three fixture tabs are pinned, which is how `AdwTabBar` renders
    them **icon-only with badges** — and the pin travels with them: in the
    editor's strip at the consolidated rung they are the same three
    icon-only, unclosable pages, as is the chat's grafted trio. It comes
    off only for the crossing itself, so a transfer never has to have an
    opinion about which section a page is in.

    The Shells tab is deleted: terminals already have their own tabs, so a
    roster listing the same shells a second time was two lists of one
    truth. Ownership (agent-owned vs. the user's own) and exit status read
    off the terminal tab itself — an indicator badge for the one that is
    not the user's own, another for one whose process has exited — and an
    exited tab keeps its output on screen until the user closes it by hand
    rather than closing itself on a countdown. `taste_core::ShellRoster` is
    unchanged and still backs fleet counts and the varlink read model; only
    the console's UI listing of it is gone.

11. **No environment tab at all** — **shipped, 2026-09-06.** The flat
    strip above was the right shape and one page too many. Every fact on
    the Environment tab had, by then, a surface that already showed it:
    the backlog row lights the container's state and says it in words, the
    Logs section opens the build stream as a document, the review's
    judgment belongs beside the diff it is a judgment on, and the row's own
    `⋮` menu is where an environment is acted on. So the tab is deleted and
    each fact went to the one place it is read — see the table under
    "Supervision" for where.

    Two of the moves are more than tidying. **Merge and Reject are on the
    review tab in the editor**, under the comparison line, which makes them
    unreachable until a file of the branch is open: judging before looking
    is what the review lifecycle exists to prevent, and a banner one click
    from a row was the opposite arrangement. And **the interventions moved
    under the backlog's list** — the panel of the subpanel whose rows they
    are about (later that day, `intervention.rs`: the files' flows under
    the file list, the backlog's under the backlog) — because there was
    never a case for a modal.

    The console keeps Resources, the terminals, and every off-thread pass:
    the git walks, the podman queries, the issue read, the fleet assembly.
    That is a model job. Only its drawing shrank.

Each phase lands green (`cargo test --workspace` in the devcontainer),
updates ARCHITECTURE.md for what it changed, and is independently
useful.
