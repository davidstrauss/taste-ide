# Bring-up in the background

2026-12-11. David: "I'd like the IDE to make the devcontainer/VM builds
async. This means: launch immediately into a pretty full file/editing
experience, perhaps with an agent in a micro-VM; build almost everything
in the background (still in that tab); swap over as atomically as
possible, with some considerations for maintaining an envelope of system
resource usage." And, of the same work: "Let's consider whether we can
close any standing security gaps in the sandbox model as we revisit all
this."

Part one is what bring-up is today, measured and read off the code; part
two is the design; part three is what it closes in the sandbox and what it
must not open; part four is what David decided of it; part five is the
work, in batches.

## Part one: what bring-up is today

### Measured

From this machine's app logs (`~/.local/state/taste-ide/logs`), the
primary of one workspace, cold:

| Stage | 2026-12-07 | 2026-12-10 | 2026-12-12 |
| --- | --- | --- | --- |
| Launch to VM booted | 22 s | 22 s | 52 s |
| Files service connected | 0.3 s | 0.3 s | 0.8 s |
| Checkout placed | 12 s, fresh | 11 s, fresh | 8 s, in place |
| Container up | 54 s, a full image build | — | — |
| Agent spawned | 4 s | — | — |
| **Launch to a working agent** | **96 s** | | |

The 54 s was not a cached start. A VM made fresh has none of the
project's images, so `podman build` ran from its `FROM` (`dnf install` of
git, ImageMagick, go-task, and the rest). A project whose image takes
minutes takes minutes on every new VM, and on every config edit.

### What the code does

`EnvironmentRegistry::reconcile` is one task, and every step waits on the
last: the guest stream, the sweep, the wait for room, the VM
(`Pool::ensure_one`, `VmSession::create`, `ensure_running`), the files
service and placement (`place_primary`, which needs the keeper, which
needs the baseline image built in the guest), the first `recheck`, and
then — from the window's `DevcontainerState` handler, not the reconcile —
`Supervisor::reload_baseline` into `reload_locked_with`: `rm -f` the old
container, `podman build`, `podman run`, the lifecycle hooks one after
another, the probes, `Running`. Then the tunnels, then the agent.

What the user can do meanwhile:

- **The editor is locked.** `Editor::show_startup` pins the startup page
  on the first `Preparing` and snaps the selection back to it from any tab
  until `Running` (editor.rs, `startup-locked`). For the 96 s above, the
  window shows progress and nothing else.
- **The file tree lists the folder, without git.** Before placement the
  checkout is `Files::Local(folder)`; `refresh_status` takes its
  `awaiting` branch and shows one line.
- **The chat holds what is sent** (`delivery`, `flush_wanted`) and shows
  its `Loading` phase.
- **Nothing runs beside a build.** Every `reload_locked_with` removes the
  running container before it builds, so a rebuild — the agent's own,
  after it edits `.devcontainer/` — kills the agent and leaves the
  environment without a shell until the new image is up. The baseline
  stands in only after a failure; the branch that would run it while a
  never-built project config builds is unreachable since 2026-09-23 ("a
  project config is built, not set aside").
- **A move prepares one thing ahead**, the guest image
  (`Editor::offer_startup`, the `premove` face); the VM, the keeper, and
  the build all come after the container is stopped.

## Part two: the design

Four things, each useful alone, in the order a launch meets them.

### 1. The window is the user's from the first frame

The startup page is OFFERED, never pinned: `Editor::offer_startup`, which
a move already uses — a tab beside the others with a spinner while busy,
marked for attention on a failure, selected only when the user selects it
(or when nothing else is open). The editor, the file tree, and the
composer work throughout.

**Confined, as decided (2026-12-11):** David's 2026-12-06 decision in
`FileTree::query_status` ("I would hold off on showing git status until
it can all run in the VM") "really means 'until safely sandboxed.' That's
actually possible without the full VM." So the folder's git runs in the
kernel's confinement (`taste_git::cli::confined`, `taste_confine`): it
reads the repository and the system and nothing else, writes nothing,
and opens no socket. The window holds the folder until the checkout moves
(`worktree::hold_folder`), so every git the panes run on it through a
`Worktree` is confined, the editor's included; the tree shows the status
and offers nothing to do with it until the checkout is in the VM. Where
git cannot be confined — no Landlock ABI 3, or a folder inside a larger
repository — the tree keeps its one line saying what comes first. The
Flatpak's runtime has no git, and the host's is reached through
`flatpak-spawn`, beyond any confinement the app applies, so the manifest
bundles one (`build-aux/flatpak`'s `git` module; David, 2026-12-11: "I
don't care if you bundle git"), built small and confined the same way. A
repository whose config includes a file outside it is refused by git
itself, which cannot read the include, and the tree says git refuses it
with git's words, never "not a git repository".

Before placement the tree reads the folder as it already does, and gains
git: the folder IS a repository the host's git reads today for the peer,
run the constrained way (`taste_git::cli`, hooks off). Its status is the
folder's own, which is what the checkout will be seeded from. Saves land
in the folder; placement seeds a fresh checkout from the folder as it is,
and an existing one meets it in `sync_primary_peer`'s two-way pass, so
nothing new carries them. What is new is the window between the seed's
snapshot and `set_keeper`'s `watch_folder`: an edit made there must reach
the checkout, and the sync simulation (`sync_sim.rs`) gains that
interleaving before this ships.

### 2. Builds happen beside what runs

A build no longer starts by removing the container. `reload_locked_with`
splits into a **prepare** that touches nothing running — the image built
or pulled, the new container created under a staging name, and the
lifecycle commands the spec runs before a user arrives (`onCreateCommand`
and `updateContentCommand`, the two Codespaces prebuilds run) — and a
**swap** (below). While the prepare runs, the old container keeps its
agent, its shell, its tasks, and its ports. A prepare that fails leaves
everything as it was and says why where the user is looking: the startup
tab marked, the agent's `devcontainer_reload` answered with the build's
failure. Today that failure replaces the project container with the
baseline; under this design it replaces nothing.

On a launch with no container at all (a fresh VM, a first open), there is
nothing to keep running beside the build, and the interim agent of
section 4 is what the user has instead.

### 3. The swap

Atomic from the user's side means: one moment when the environment
changes, chosen so nothing in flight is cut, and a way back.

1. **Wait for a quiet point.** The agent between turns, and no foreground
   command running through the IDE's terminals. A background task or a
   dev server is not waited for; it is restarted on the other side, as a
   container restart does today. A deadline (proposed: five minutes) ends
   the wait, and the startup tab offers Switch Now before it.
2. **Stop the old container** (`stop_orderly`, so the snapshot is
   current), **start the new one** under the environment's own name, and
   run `postCreateCommand` and `postStartCommand`. Stop before start, so
   the VM never holds two grants of memory at once; the cost is the gap
   between them, which is a container start and the post commands, not a
   build.
3. **Re-home what pointed at the old one.** The exec target; the agent,
   by the relocation that exists (`retopologize`, then `session/load`,
   which keeps the conversation because the home volume is the same
   volume); the ports, where only the tunnel's far side changes — since
   2026-12-10 the listener on this host is the relay's, so a port tab
   reconnects rather than losing its address.
4. **On a failure after the stop**, the old image is still there:
   start a container from it again and report. The old image is removed
   only once the new container has been `Running` for a while.

### 4. An agent before the VM: the micro-VM

The workspace VM takes 20 to 50 s to boot and the checkout 10 more, so an
agent that waits for them waits that long at best and through the build
at worst. The interim agent runs in a VM of its own, booted for that and
destroyed at the swap:

- **Small and fast.** Booted by `systemd-vmspawn` with `--linux` and
  `--initrd` straight from a kernel and an image the IDE ships beside the
  guest image, with node and the pinned adapter in it: no Ignition, no
  CoreOS, no podman. Its boot time is the first thing to measure (part
  five); the design assumes a few seconds, and is not worth building if
  it is twenty. Memory: a gigabyte and a half, counted by
  `sizing::room_for` like any VM.
- **No network device at all.** The model is reached through the
  environment channel, as a relocated agent reaches the auth proxy now,
  and the IDE's MCP server the same way, the channel carried over vsock
  instead of a container's stdio (that transport is new work).
- **No files of its own.** The pinned adapter's file tools are off
  already; it reads and writes through ACP `fs/*`, which the IDE serves
  from whatever `Files` the workspace has — the folder before placement,
  the checkout after — through `policy::write_allowed`, as for every
  agent. Its commands go through the IDE's terminals, which refuse with a
  sentence ("commands run once the environment is up, in about N s")
  until there is an exec target. Once the checkout is placed, the exec
  target can be an interim container of the baseline image — the image
  the files service already runs, so already in the VM — and the agent
  has a shell well before the project's image is built.
- **At the swap it moves** into the project container like any agent: its
  home (Claude Code's sessions under it) carried into the environment's
  home volume, which is what `session/load` reads, and the micro-VM
  destroyed.

What it gives up while it lives: WebFetch and anything else that wants
the network from the agent's own process; a slower `fs/*` than a local
disk.

### The envelope

- **Across the host.** The micro-VM is counted by `sizing::room_for` and
  `Pool::check_room` like any VM, and the wait for room
  (`wait_for_room`) covers it. It lives from launch to the swap, so it
  overlaps the workspace VM for the build's length and no longer. One per
  workspace, never two.
- **Inside a VM.** One background build per VM. The build's container
  gets the lowest CPU weight podman gives (`--cpu-shares=2`) and a memory
  cap of what the VM has beyond the running container's grant and the
  guest's reserve, instead of the fixed `--memory 8g` it has now (in a
  10.3 GiB VM whose container holds its grant, 8 GiB for a build beside it
  is an overcommit). The guest's memory pressure (PSI `some avg10`) above
  a threshold pauses the build (`podman pause` on the build's container),
  and below it resumes, so a running agent's test suite wins.
- **The swap never doubles a grant** (stop before start, above).

## Part three: the sandbox

[sandbox-host-side.md](sandbox-host-side.md) (2026-11-14) is the open
list, and three of its batches stand squarely in this work's path. Read
off the code on 2026-12-11: batch 9 (the transport) is done, batch 2 (no
hooks on this host) is done for the common paths, and batches 1, 4, 7,
and 8 are not.

**Closed by this design:**

- **Batch 4, "No agent runs without a VM"** (decision 3: "Remove it").
  The bwrap rung still exists (`sandbox::wrap`, used when Personal has
  settled with no container), and it is the only thing between a
  repository's content and an agent process on this host's kernel, with
  this host's network and its `/` read-only. The micro-VM is what takes
  its place: an agent with nowhere else to run runs there, and the rung
  goes, as batch 4 describes, in the same batch. Finding 6's link-following
  read (`McpServer::checkout_file` through a link while the checkout is
  local) goes with it, and matters more here, since the micro-VM's agent
  reads the folder before placement.
- **Batch 7 for the new VM.** The micro-VM's image is new, so it starts
  with what batch 7 asks of the guest: no nested virtualisation, no
  sudo, no USB. Batch 7 for the workspace VM is unchanged.
- **Batch 8 for the new VM, by having nothing to enforce.** A VM with no
  network device reaches nothing; the egress question does not arise.
- **Batch 1 where the build path is rewritten.** The prepare and the swap
  are new code around `podman build` and `podman run`; they start from a
  cleared environment, as batch 1 asks of every client.

**Proposed with it, because the VM launch is being opened anyway:**

- **Batch 8 for the workspace VM: egress enforced on this host.** Today a
  guest's root removes the nftables table that stands between it and this
  host's loopback (every project's port relays, at `10.0.2.2`) and the
  LAN. The November design assumed libvirt's passt; with vmspawn the
  shape is to run vmspawn itself in a network namespace of the IDE's
  (pasta, `--no-map-gw`, as rootless podman does for a container), with
  that namespace's own nftables refusing private, link-local, and CGNAT
  space — rules a guest cannot reach, set without root. Two things need
  measuring first: vmspawn under the namespace's user mapping (KVM,
  machined registration), and whether vsock still reaches a VM started
  in another network namespace from the IDE's on this kernel (7.3).
- **Ports on a name per workspace.** Every project's forwarded ports are
  on `127.0.0.1`, so a browser gives all of them one cookie jar (cookies
  ignore the port), and two projects that both forward 8080 contend for
  it. `<workspace>.localhost`, which browsers resolve to loopback
  themselves, or a loopback address of the workspace's own out of
  `127.0.0.0/8`, separates both. It costs the apps that insist on the
  literal `localhost`, an OAuth callback chief among them; David chose
  the name (part four).

**Not closed, and not made worse:** WebKitGTK rendering a dev server in
the IDE's process (its network process is not sandboxed at all, as the
file-drop investigation of 2026-12-10 found), the MCP socket's reach to
every process in a container, and the mirror's concession that files an
agent wrote land in the folder (`.envrc`, a hooks directory). The early
window does not widen any of them: the micro-VM agent's writes to the
folder are the same writes the mirror makes, through the same
`write_allowed`.

**What the design must not open:**

- The micro-VM must never share anything of this host: no `--bind`, no
  virtiofs ("Clones live in the VM, nothing shared at all",
  ENVIRONMENTS → "VM granularity"). Its files come over ACP, as above.
- A swap must not let an old container's process outlive it with the
  new one's mounts: the old container is stopped and removed before the
  new one starts.
- The interim exec container is the IDE's baseline image with the
  project's checkout, never the project's config: config authority stays
  where it is until the project's own container runs.

## Part four: decided

David, 2026-12-11, each the proposal above:

1. **The swap happens by itself at the agent's next quiet point**, with a
   line in the chat when it does, Switch Now on the startup tab for
   sooner, and a five-minute deadline.
2. **onCreate and updateContent run in the new container before the
   swap**, as Codespaces prebuilds do, accepting that they write the
   shared checkout while the old container still runs.
3. **The micro-VM is measured before it is built**: a kernel and an
   initramfs with node and the adapter, booted by vmspawn to a listening
   agent host, timed on this machine. It goes ahead only if that is a few
   seconds; if not, the bwrap rung is removed as batch 4 says, with no
   early agent.
4. **Each workspace's ports get a name of their own**
   (`<workspace>.localhost`), at the cost of the literal `localhost`.

## Part five: the work

Each batch passes the gate on its own and is useful on its own.

1. **The window is the user's.** The startup page offered, never pinned,
   on every bring-up; the tree's git from the folder before placement;
   the sync simulation's new interleaving. A probe of the launch's first
   frames (`TASTE_PROBE_STARTUP=vm` with a file open) shows the editor in
   front. *Done 2026-12-11:* the folder's git, confined (part two, 1); the page
   offered (`Editor::show_startup`: pinned and spinning while busy, never
   selected but by a click or by being alone, unpinned and marked on a
   failure); the folder watched from before the seed, a change seen
   before the keeper sent by a pass at its arrival
   (`Supervisor::watch_folder_ahead`); the simulation's folder edits
   between the seed and the first pass (`sync_sim`, "during placement",
   on a random stream of its own so every seed's schedule is unchanged).
   *2026-12-12:* the Flatpak's own git, run only confined (the manifest's
   `git` module); safe mode's write scope gone for the user and the agent
   alike (`policy::write_allowed` asks no mode, the baseline binds the
   checkout writable, the tree's locks are gone; David: "this ends the
   general restrictions during safe mode -- becoming basically a
   non-devcontainer mode"), so a cold start's files are editable from the
   first frame; and the start's tab holding nothing: never pinned,
   closable while busy and kept closed for that start, offered again on a
   failure ("and any exclusivity for the env build tab").
2. **Prepare beside, then swap**, for rebuilds of a running environment:
   `reload_locked_with` split, the staging container, the quiet-point
   wait, the swap and its way back, the build's envelope, batch 1 for
   these clients. Done when an agent that edits `.devcontainer/` and calls
   `devcontainer_reload` keeps its turn going through the build, and a
   failed build leaves its container running.
3. **Measure the micro-VM.** A kernel, an initramfs with node and the
   adapter, vmspawn's `--linux`/`--initrd`, no network: boot to a
   listening agent host, timed on this machine. Go or no-go for 4.
4. **The micro-VM agent**, and batch 4 with it: the rung removed, the
   interim exec container, the carry of its home at the swap.
5. **Batch 8 for the workspace VM**, after its two measurements.
6. **Ports on a name per workspace** (decision 4).
