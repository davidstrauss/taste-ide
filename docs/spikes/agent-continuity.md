# Design: an agent keeps working through an IDE restart

**The handover between the window and the keeper (phase 5) is to be
replaced** by one keeper that is always the agents' client: see
[one-keeper.md](one-keeper.md) (David, 2026-12-22).

David, 2026-12-02: "I explicitly want to allow an agent to continue working
and builds to continue running through an IDE restart. The replacement IDE
can re-inject/update/restart things as necessary after it's up." And: "Since
some MCP tools are fundamental, it might be worth letting them work sans IDE
but queuing the events for the IDE to pick up after restart." And, of what
an agent is told: "You shouldn't just say the IDE is restarting. I might
have closed it for a good long while. All you know is that it went away,
perhaps briefly, perhaps not."

This reverses a commitment: CLAUDE.md ("continuity comes from the persisted
session id and `session/load`, never from the process outliving anything")
and ARCHITECTURE's relocation passage are rewritten in the batch that makes
it true. Reloads, safe↔container relocation, VM moves, and a VM stopped by
its shutdown policy still recreate the container and kill the agent; there
continuity stays `session/resume` or `session/load`.

## What ties an agent to the IDE today

- The agent is `podman exec -i`'d and speaks ACP over that exec's stdio,
  which the IDE owns (`taste-acp` `relocate.rs`); EOF at the IDE's exit
  ends it.
- Its MCP tools and its model requests reach the IDE through the
  environment channel: a helper `podman exec -i`'d by the IDE binds sockets
  inside the container and multiplexes them over its stdio
  (`taste-devcontainer` `channel.rs`), the direction SELinux allows.
- The auth proxy (`taste-authproxy`) lives in the IDE's process, holding
  the project's Anthropic credential host-side; its placeholders come from
  a seed held only in memory.
- The chat record stores updates verbatim, with no sequence number.

## The design

**An agent host in each container** owns the agent. A node script on the
node the IDE already ships into each VM (`agentnode.rs`), started with
`podman exec -d` as task runs are, so it lives under the container's
conmon and outlives any IDE; it dies with the container. It owns the agent
process, the channel's sockets (absorbing today's helper), and one attach
socket, mode 0600 in a 0700 directory. The IDE attaches by `podman exec -i`
of a small bridge that dials that socket from inside — container to
container, as the channel does — carrying ACP and a control stream on two
new service codes of the channel's framing. A newer attachment takes new
work; one in flight finishes where it started.

**Across a detach,** the host numbers every message the agent sends the
client and journals it in the container (capped, the oldest half dropped
past the cap). An attacher sends the sequence number it has; the host
answers with the agent's `initialize` result, its session, its modes and
options, whether a turn is in progress, and then the journal from there.
The IDE never re-initializes a running agent (an attach path beside resume
and load), and the chat record gains the sequence number, so an update is
recorded exactly once. The host terminates the agent's MCP connection
itself, so Claude Code never sees its server go away, and relays each call
to whoever is attached.

**Model access while detached:** a headless keeper, `taste-keep`, a
transient systemd user unit per workspace running the IDE's own binary in
its own sandbox (`flatpak run --command=taste-keep`), serves the same
`AuthProxy` code through the channel's streams only — no listening port.
It reads only this project's `anthropic.json`; the credential never leaves
the host side. Placeholders persist in the workspace's state (mode 0600),
so a token stays valid from the IDE to the keeper and back.

**The IDE's MCP tools while detached:** the keeper runs the same
`McpServer`, with no window — one implementation, whose window-free
branches already exist. Tools fall in three kinds:

- **Window-free**, served by the keeper: `ide_exec` and its output and
  kill, the `task_*` tools, `wait`, file reads and writes through the files
  service (with no window there are no buffers, so the disk is the truth),
  find, search, list, git status, references, the environment tool and its
  older names, the guide and conventions, memory, `environment_list`,
  `chat_status`, `chat_transcript_tail`, the nudge tool, and semantic
  search (unavailable when the keeper has no index).
- **Window-bound**: open files, selection, opening a file in the editor,
  screenshots, widget geometry, the app and permission logs, port checks,
  suggested replies, and `git_fetch` (the user's keys).
- **Supervisor-bound**, treated as window-bound: reload, create, destroy,
  move, reinstantiate, publish, update from main, merge, and `chat_send`.

A window-bound call is held about ten seconds, to ride out a quick
restart, then answered with what is known and nothing more: "No IDE is
attached (since 14:02). It may return at any time, or not for a long
while. Fundamental tools still work. This request was not run." It is
queued for the user.

**Requests that need the user:** a standing answer (`taste_core::standing`)
is applied as always. Otherwise a permission request or a question is held
about ten seconds, then declined once (the adapter's reject option; cancel
for a question) and kept for the user, and the agent learns why on its next
tool call, so its turn carries on (David chose this over ending the turn).
The permission mode does not change while detached (David's choice).

**The event queue:** an append-only, numbered `queue.jsonl` in the
workspace's state, into which the keeper writes what the IDE would
otherwise have seen — act cards, kept questions and permissions, refused
window-bound calls, files written (for the editor's changed-on-disk path),
memory changes, keep-awake leases, and spend. The returning IDE drains it
once the keeper has stopped, applying each entry and advancing an applied
mark atomically, so each lands exactly once. Jobs and task runs are not
queued: they come back from their own in-container journals.

**Messages queued behind a turn** when the IDE goes are handed to the agent
host, which sends them in order after the turn (David's choice); a message
with attachments stays unsent.

**Busy markers and keep-awake** (the VM shutdown policy reads markers under
the guest's `/run/taste-busy/`): the agent host writes one while a turn is
in progress, refreshed every minute, its reason the prompt's start. Kept
requests do not keep a VM up. A `keep_awake {reason, minutes}` and
`release` tool, listed by `taste-mcp` but answered by the agent host
itself, works with no IDE and no keeper, capped by the shutdown policy's
ceiling, and is shown on re-attach as an act and an amber mark on the
environment's row.

**Handover:** first, the close brings back everything the user has seen:
every environment's committed work fetched into its host-side peer and its
uncommitted work snapshotted there, and the folder brought up to date with
Personal (David, 2026-12-02: "at IDE exit, … all work the user has seen up
to that point is synced back, especially committed work"); only then does
the IDE's close path start the keeper and wait for its hello; after a crash, a standby keeper started at launch attaches when the
instance lock frees. A new IDE takes the lock and attaches (newest wins),
then stops the keeper, which drains for up to ten minutes and exits. A
keeper whose attachments have all ended (its VMs stopped) exits after five
minutes.

**On return, said honestly:** a "Reattaching" state, a turn still running
shown as "since 14:01, while the IDE was away", a note for the stretch
("The IDE was away 14:02–16:40. 3 turns ran; 2 questions and 1 permission
are kept for you."), and kept questions as cards marked as asked while no
IDE was attached; answering one sends a new prompt.

**Version skew:** an IDE supports agent hosts one version behind; for
anything older it waits for the turn to end, restarts the host, and
continues with `session/resume`.

## Security

Only the user can `podman exec`. Repo code in the container can dial the
attach socket, but it is already the same principal as the agent. The
keeper is the IDE's own code in its own sandbox, started by the IDE and
never by an agent, controlled only through systemd, and binding no
listener. Nothing new crosses the host boundary.

## Limits David accepted

- Agents and builds respect the user's lingering setting (David: "agents
  and builds respect my user's 'lingering' configuration"). The keeper and
  every VM are systemd user units, so they go on after a logout exactly
  when the user's systemd lingers (`loginctl enable-linger`), and stop at
  a logout when it does not. The IDE never turns lingering on or off, and
  never offers to. A cloud host runs in GCP for its week either way; its
  agent's model access is the keeper's, and so follows the same setting.
- A turn cut by the VM's 8-hour ceiling loses its tool call in progress.

## Phases

Each passes the gate.

1. **Done (2026-12-02).** The agent host owns the channel's sockets, and
   attach replaces the helper's exec. Live: drop the attachment and
   re-attach; the round trips work again through the same host. (The
   agent's MCP connection does not survive the drop yet: see "Phase 1, as
   built".)
2. **Done (2026-12-02).** The agent runs under the host: the journal,
   replay, the attach path, and the sequence number in the record. Live: a
   turn lived across a detach, its record equal to the same turn lived
   attached (see "Phase 2, as built").
3. **Done (2026-12-02).** Busy markers and `keep_awake`. Live: the marker
   exists during a turn, and a lease taken with no IDE attached writes its
   own (see "Phase 3, as built"; no guest directory is mounted, since the
   guest reads a container's markers where they are).
4. **Done (2026-12-02).** The window-free core extracted from
   `taste-app` (`taste-serve`), and placeholders persisted. Live: a chat
   attaches to its running agent across a real IDE-process restart (see
   "Phase 4, as built").
5. **Done (2026-12-02).** `taste-keep`, its unit, the handover, the event
   queue, window-bound holds, and kept requests. Live: the IDE killed
   mid-turn, the turn finishing through the keeper, and a fresh IDE
   draining the queue (see "Phase 5, as built").
6. **Done (2026-12-02).** The chat's Reattaching state, the stretch note,
   and kept cards, looked at in probes. Live: a turn the host began from a
   handed-over message, followed by the chat attached when it began (see
   "Phase 6, as built").
7. **Done (2026-12-02).** CLAUDE.md, ARCHITECTURE, and ENVIRONMENTS →
   Relocation (see "Phase 7, as built").

## Phase 1, as built

`taste-devcontainer` `channel.rs`, which the module's own doc explains;
what matters for the phases after it:

- **The host** is `HOST`, a node program run on the IDE's node (or the
  image's, as before) with `podman exec -d [--user U] <container> sh -c
  PROTECT … node -e HOST <dir> 1:mcp.sock 2:auth.sock 3:tasks.sock
  hold:10000`, out of the OOM killer's way like the helper was. Its
  directory is the channel's, `/tmp/taste-ide-<env>` (0700); its attach
  socket is `attach.sock` there (0600).
- **Its lock is the attach socket.** It binds that first: a socket file
  that answers is a host already running, and the newcomer exits; one that
  refuses is a dead host's, and is replaced. That is race-free for the
  sequential case only, which is what the IDE does (the supervisor's
  channel lock serializes starts per environment, and the instance lock
  allows one IDE); node has no `flock`, and an abstract socket would need a
  node recent enough to bind one, which the image's fallback node may not
  be.
- **Attach** is `podman exec -i … node -e BRIDGE <dir>/attach.sock w:…`:
  the bridge writes the task reporter and the `task` wrapper (so they are
  always the attached IDE's, whoever started the host) and pipes its stdio
  to the socket. No host there is `taste-ide agent host absent` and exit 3,
  with whatever the last host to fail wrote to `host.err` (a detached
  exec's output goes nowhere); the IDE then starts one and dials again.
- **The hello**, frame kind 3 on channel 0: the host's `{"v","pid","open"}`;
  the IDE's `{"v"}`; and the host's `{"…","attached":true}` before anything
  else is routed. That acknowledgment was not in the first cut and is not
  optional: without it `EnvChannel::start` returned while the host still
  routed to the previous attachment, and the routing test failed one run
  in two. `{"v","retire":true}` asks a host to go; it exits if `open` is 0
  and answers `refused` otherwise. `HOST_PROTOCOL` is 1; `meet` attaches to
  1, replaces anything else when idle, and refuses (with the count) when
  not. Service codes 4 and 5 are reserved for `Acp` and `Control`, and not
  yet defined.
- **Routing**: newest attached wins new connections; a connection stays on
  the attachment it started on, and **ends with it** — so in phase 1 an
  attachment's drop still cuts the agent's MCP connection, as it did when
  the helper died. The phase-1 line above once said that connection
  survives; it cannot until the host terminates MCP itself (phase 2), since
  a connection moved mid-stream to a new attachment could split a JSON line
  between two IDEs' servers, and an HTTP one an SSE response. Phase 2 owns
  it. While nothing is attached, a new connection waits `HOLD` (10 s),
  unread, for an attachment, and is then closed. The task reporter's
  `--taste-announce` runs at every attach rather than at the host's start.
- **Live** (`tests/provision.rs`, on a test VM, 2026-12-02): the host
  started and attached in 0.7 s, the reach probe's MCP and auth round trips
  went through it, the attachment was dropped by killing its `podman exec
  -i`, and a new one made in 0.11 s, the round trips working again through
  the same host pid. The killed bridge **leaves the container** — conmon
  closes its stdin when the client goes — so a dropped attachment is not
  left behind for the host to route to. `taste-acp`'s `tests/relocation.rs`
  (a real agent's MCP bridge, auth forwarder, and terminals, against host
  podman under SELinux enforcing) passes through the host too.
- **Phase 2 needs to know**: the host is where the agent process goes, and
  its `open` count is what "in use" means for a replacement — the agent's
  own connections will keep a host from being retired, so version skew
  needs the turn-end restart the design describes. The attach bridge
  survives as is; ACP and control would ride it as two more service codes
  that the IDE, not the container, opens — the first frames the IDE sends
  `Open` for, which the framing's comments say never happens today.

## Phase 2, as built

The host (`channel.rs` `HOST`, `HOST_PROTOCOL` 2), the wire
(`taste_core::agent_host`), the session's line pump (`taste_acp::hosted`),
the attach path (`taste_acp::session::attach_session`), and the record's
numbers (`taste_core::chatarchive`). What matters for the phases after it:

- **Two streams the IDE opens** on the attachment, on channel ids with the
  top bit set: Control (code 5) — `status`, `start` (argv, env, cwd, and
  two fingerprints), `stop` (by epoch, so a late stop never ends a newer
  agent), and `exited` said to every control stream — and ACP (code 4): an
  `AttachRequest {agent, have}` line, the host's `attached` answer, then
  envelopes `{seq, msg | ended | kept | exited, again}`. The start is what
  `relocate::hosted_agent_start` builds: the exec's in-container command
  line, its `--env`s, and its `--workdir`, run by the host as the
  container's user, in a process group of its own (a stop is SIGTERM to the
  group, SIGKILL five seconds on), out of the OOM killer's way as before.
  One agent per name per container; the chat's is `chat`.
- **Numbers are per agent process** (its `epoch`, `<host pid>-<ms>-<n>`),
  from 1. The record keeps both (`ArchivedUpdate::seq`, `epoch`, and the
  last of them in `<env>.seq` beside the stash), and a `have` of another
  epoch asks for everything. The journal holds everything the agent sent:
  updates, its requests, responses (a `session/prompt` result replays as
  `ended`, the rest are not replayed), and `kept` notes. Past the cap the
  oldest half goes; an attach below `oldest` is only logged.
- **When a session attaches** rather than starts: the agent runs the
  conversation being restored, and either its start's fingerprint is this
  start's or they differ only in the placeholder, which this IDE's proxy
  still honours (`authproxy::honours`). Placeholders are minted per spawn
  and held in memory, so today that is true **within one IDE process** — a
  lost attachment, or the chat's own respawn — and false across an IDE
  restart, where the old agent is replaced and the conversation resumed
  with `session/resume` exactly as before. Phase 4's persisted placeholders
  are what make an attach across a restart happen; nothing else in this
  path needs to change for it.
- **The attach path**: `Ready {restored: true, replayed: false}` — the chat
  draws the record as for a resume — then `TurnRunning {since}` when a turn
  is in progress or ended above `have`, then the replay as ordinary
  updates, each with its number (`SessionEvent::Update(update, numbered)`),
  and the turn's end as `TurnEnded`: the session waits on a turn it did not
  start with `_taste/await_turn`, which the pump answers with that turn's
  own result and never sends to the host.
- **A lost attachment under a live session** is attached again by the pump
  with the highest number seen, through the supervisor's link (which
  attaches the channel again when only the bridge went, and refuses at once
  when the container did, so a reload still closes the session promptly).
  The prompt in flight is answered by its `ended`; other requests in flight
  get an error; a request the agent still waits on is asked again
  (`again`) and dropped if the chat holds it; one the host answered
  meanwhile is withdrawn from the chat with `$/cancel_request`. The chat
  never sees it.
- **MCP** (`mcp.sock`, flagged `jsonrpc` in the host's argv) is terminated
  by the host: per client connection, an upstream channel per attachment,
  opened on the first request after it attaches and begun with the
  client's `initialize` (id `taste-host-initialize`, its answer swallowed)
  and `notifications/initialized`; responses to server requests go back to
  the upstream that asked. Auth and tasks are piped as in phase 1 and still
  end with their attachment.
- **With nobody attached**, an MCP request and a client-bound ACP request
  each wait `HOLD` (10 s). Then MCP and `fs/*`/`terminal/*` get -32000 "No
  IDE is attached (since HH:MM UTC). It may return at any time, or not for
  a long while. This request was not run."; a permission is answered with
  its `reject_once` option (else any `reject_*`, else cancelled), a form
  elicitation with `cancel`; each is journaled as `kept {method, id,
  params, answer}`. An MCP call in flight when its attachment goes is told
  "The IDE went away while this request was running (since HH:MM UTC);
  whether it finished is not known. …".
- **Version skew**: `meet` replaces a host of another protocol when no turn
  runs under it (retire, and if connections keep it, `kill` its pid in the
  container), and otherwise waits for the turn (polling every 5 s, up to
  15 minutes, the supervisor's channel start held meanwhile); a phase-1
  host says nothing of turns and is replaced. Its agent goes with it, and
  the chat continues with `session/resume`.
- **Live**, 2026-12-02. `taste-acp`'s `tests/relocation.rs` against host
  podman under SELinux enforcing, all eight through the host (the IDE's
  MCP tools, the auth proxy, and terminals included), and
  `a_hosted_agents_turn_outlives_its_attachment`: a turn of twelve updates,
  the attachment's `podman exec -i` killed after three, the journal in the
  container growing meanwhile, a new attachment's session attached 1.5 s
  after the kill without an `initialize` (one in the journal), taking the
  turn over, and the record afterwards twelve numbers in a row whose words
  are those of the same turn lived attached. `tests/provision.rs` does the
  same in a VM's container (attached again 1.9 s after the kill). The agent
  in both is the deterministic one of the host's own tests
  (`tests/fixtures/fake-acp-agent.js`), run by the path Claude Code runs
  by: a real model call needs a project's credential, which no test reads.
- **Phase 3 and on need to know**: the host knows when a turn runs
  (`a.turn`, with its prompt in `out`), which is where phase 3's busy
  marker goes. Until the keeper (phase 5), a detached agent's model calls
  still fail: auth is piped, held ten seconds, and closed. Kept requests
  are only logged by the session (and a card withdrawn); phase 6 draws
  them. On an attach the chat's `Ready` still settles running steps as if
  the process were gone, and redraws from the record before the replay —
  phase 6's Reattaching state should own both. Messages queued behind a
  turn when the IDE goes are not handed to the host yet. An IDE that quits
  leaves its agent running idle, detached, until the next IDE replaces or
  (from phase 4) attaches to it.

## Phase 3, as built

The host (`channel.rs` `HOST`, `HOST_PROTOCOL` 3), the marker format
(`taste_core::busy`), the lease wire (`taste_core::agent_host`: `Lease`,
`LeaseEntry`, `ControlRequest::Leases`), and the tools' listing
(`taste-mcp`). What matters for the phases after it:

- **No mount.** The guest's idle power-off already reads
  `/tmp/taste-busy` inside every running container through
  `/proc/<pid>/root` (`provision::GUEST_IDLE_OFF_SCRIPT`), so the host
  writes there, as the task wrapper does, and nothing of the guest's is
  bound into a repo-built container.
- **A turn's marker** is `agent-turn-<agent>`: written when the host
  relays a `session/prompt` (its reason `agent turn: ` and the prompt's
  text, cleaned and cut to 80 characters as the guest keeps it), rewritten
  every minute with an until two and a half minutes ahead on the boot
  clock, and removed when that prompt's response comes back, when the
  agent exits, and when the host is sent SIGTERM. A host removes every
  turn marker it finds at its start, since no agent of its own runs yet.
  Requests kept for the user write nothing: a turn whose permission was
  declined goes on, and its marker with it, and a turn that ended keeps
  nothing up.
- **Leases** are the host's own: a `tools/call` of `keep_awake` or
  `keep_awake_release` on the agent's MCP connection is answered by the
  host before it would be relayed or held, attached or not, with no
  `initialize` needed. `keep_awake {reason, minutes}` (minutes at most
  `busy::LEASE_MAX_MINUTES`, 480, the guest's `DETACHED_CEILING`, which a
  test holds equal) writes `keep-awake-<id>` (`k1`, `k2`, …) with the
  lease's end as its until, arms a timer for that end, and answers `{lease,
  minutes, until, capped?, next}`; `keep_awake_release {lease?}` ends one
  or all. Ids and entries number on across host restarts.
- **The lease journal** is `leases.journal` in the channel's directory
  (0600): one line per `keep`, `release`, or `expire`, numbered (`n`), with
  when, the reason, minutes and end on a keep, and whether an IDE was
  attached. The control stream's `{"op":"leases","after":N}` answers the
  leases in force and the entries above `N`, which is what phase 6 draws
  (an act per entry since the IDE last looked, the amber mark from
  `active`). A host reads the journal back at its start: a lease still in
  force has its marker written again on this boot's clock and its timer
  armed, one that ran out meanwhile is journaled as expired, and a lease
  marker no lease stands behind is removed. The last thousand entries are
  kept in memory, and the file is rewritten to them past two thousand.
- **Permission**: both tools are `Write`, and `taste_mcp::asks_nobody`, so
  the chat answers their card yes; the host answers it yes too when nobody
  is attached (a `session/request_permission` titled
  `mcp__taste-ide__keep_awake` or `…keep_awake_release`), which is what
  makes a lease work with no IDE — any other card is still declined once.
  A call that reaches the IDE's own server came by no host, and is told
  there is no VM behind it.
- **Guidance** (revision 31) says turns and task runs keep the VM up and
  names `keep_awake` for work that outlasts a turn.
- **Live**, 2026-12-02. `taste-acp`'s `tests/relocation.rs` against host
  podman (SELinux enforcing): the turn's marker present in the container
  while nothing was attached (`269307 agent turn: /slow 12 300`) and gone
  after the turn; `keep_awake` on the agent's MCP socket with the IDE
  detached answered by the host (`k1`, 20 minutes), its marker written, and
  removed by `keep_awake_release`. `tests/provision.rs` does the same in a
  VM's container.

## Phase 4, as built

- **`taste-serve`**, a crate with no GTK: `start_auth_proxy` (the
  proxy's one start, as `open_workspace` made it), `Core::assemble` (the
  registry, the private repositories' sweep, the logs on disk for the
  supervising process, packaging, the MCP server and its `serve_all`, and
  the semantic index, in the order the window made them), and
  `Core::serve_channels` (the channel services, moved whole from
  `taste-app`'s `env_channel.rs` to `taste_serve::channel`). The window
  calls them where it assembled these itself, and sets the git fetcher,
  which uses the user's keys and can ask for a touch, on `core.server`
  between the two, as before. The design's "`startup.rs`" was the wrong
  name: that file is the startup page, all GTK; what the keeper needs was
  in `window.rs` and `main.rs`. Nothing else moved: the tool calls the
  design calls window-bound reach the window through what the window sets
  on the server, so the keeper (phase 5) runs `Core` and leaves them
  unset, which is the refusal path phase 5 adds.
- **Placeholders** (`taste_authproxy::placeholders`): `placeholders.json`
  beside `anthropic.json` in the workspace's state, mode 0600 from its
  first byte, written by rename. It holds `{token, env, route, n}` per
  placeholder — never the credential — the newest sixteen per
  environment. The proxy reads it in once (off the caller's thread at
  start, or at the first look at a placeholder, whichever comes first),
  honouring what an earlier proxy issued with the environment and route it
  was issued for; writes it after every issue and revoke, off the caller's
  thread when there is a runtime (a spawn composes its placeholder from the
  GTK thread), and never lets an older state overwrite a newer one. A
  revoked placeholder stays revoked. Seeds stay per process: a placeholder
  is unguessable either way, and nothing derives from the seed after
  minting.
- **What it grants** is what it granted in memory: spending through this
  project's proxy, attributed to its environment, on its route, reachable
  only on the proxy's loopback port or through that environment's
  channel. The file is on the host side, in the user's state directory,
  which no container mounts.
- **The effect phase 2 predicted is real**: `attachable` needed no change.
  Live, 2026-12-02, `taste-acp`'s `tests/relocation.rs`
  `an_agent_is_attached_to_across_an_ide_restart`, against host podman
  under SELinux enforcing: a first IDE-side process (its own proxy,
  channel, and session) started the deterministic agent as Claude Code is
  started — a placeholder in its environment — ran a turn, and was killed
  with SIGKILL, its whole process group, three updates into the next. A
  fresh process found the same agent process (same epoch and pid) still in
  its turn, its proxy honouring the placeholder the first had issued
  though the start's fingerprint differed by it, and attached: `Ready
  {restored, !replayed}`, `TurnRunning`, the rest of the turn, no second
  `initialize` in the journal, and the record both turns' twelve numbers
  each, once, 3.2 s after the kill.
- **Phase 5 needs**: a `taste-keep` entry point that takes the instance
  lock's place (or waits on it), runs `start_auth_proxy` and
  `Core::assemble` with `keep_logs`, and `serve_channels`, and attaches the
  workspace's running environments' channels (the supervisor's reconcile
  does that today only on the way to bringing them up; the keeper must
  attach to what runs and start nothing); window-bound tools refused with
  the hold-then-"No IDE is attached" answer rather than each tool's
  "nobody to ask" path; the event queue; and the unit. Until then, a
  detached agent's model calls still fail after the hold, and an agent left
  idle by a closed IDE is attached to by the next.

## Phase 5, as built

Credentials stay in the IDE or another client, never in a VM (remote.md,
David, 2026-12-02), so the keeper is a headless client on this host, and
the parts that do not care where they run — the queue, the holds, the
kept requests — are `taste_serve` code that assumes no host.

- **The entry point** is the IDE's own binary: `main.rs` reads its name
  (`taste-keep <folder>`, a symlink the Flatpak manifest makes, so
  `flatpak run --command=taste-keep`) or `--keep <folder>` before any GTK
  starts, and runs `taste_serve::keeper::main`.
- **The process** (`taste_serve::keeper`) waits on the folder's instance
  lock, saying `waiting` in its hello (`<key>.keeper` beside the lock: its
  pid, its phase, and how many agents it has). Holding it, it starts the
  proxy **with no port** (`authproxy::start_streams_only`, over
  `AuthProxy::spawn_streams_only`: model access only down the channels'
  streams), opens the workspace with its standing answers,
  `Core::assemble_headless` (logs kept; no MCP socket bound on this host,
  since a returning IDE's `McpServer::serve` would find it answering and
  share it; no semantic index), `serve_channels`, and
  `EnvironmentRegistry::attach_running`, which restores the registry from
  disk, registers each running VM of the pool (cloud hosts skipped), gives
  the primary its remote checkout from its placement, and rechecks each
  supervisor, keeping those whose container runs. It starts no container
  and no agent. Each running environment with a chat entry becomes a
  `keep::Target`, and `Keep::attach` attaches to its agent as an
  attach-only session (`Restore::attach_only`), which never starts one.
- **What it serves** (`taste_serve::keep`): the agent's `fs/*`, its
  permission requests and questions, and its MCP calls through the
  server it is given, put in detached mode (`taste_mcp::Detached`). A
  permission request is read by `taste_serve::permission::settle`, the
  same function the chat pane now answers with: reads where the agent
  runs, tools that ask nobody, the project's standing answers, edits in a
  mode that runs them unasked, and the chat's auto-approve are answered
  at once. Anything else is held `Timing::hold` (10 s), then answered
  once with the adapter's reject option (cancel, for a question), and
  kept. The agent learns why on its next IDE tool call, as a second text
  item: "A permission request (“rm -rf build”) was answered “Reject”
  because no IDE is attached. The user is shown it when an IDE returns."
  A window-bound or supervisor-bound call is held the same 10 s and then
  answered with `taste_mcp::not_attached` ("No IDE is attached (since
  03:50 UTC). It may return at any time, or not for a long while.
  Fundamental tools still work. This request was not run."). It never
  says the IDE is restarting.
- **The queue** (`taste_serve::queue`): `queue.jsonl` in the workspace's
  state, numbered from 1, appended under an advisory lock on
  `queue.lock`; `queue.applied` is the high-water mark, written whole and
  renamed into place, and the log is emptied once everything in it is
  applied, the numbers carrying on. The keeper writes `refused`, `kept`
  (permission or question, with what was asked and answered), `wrote`,
  and `memory` entries. Act cards never arise (the keeper is not the
  coordinator), keep-awake leases are already in the host's journal, and
  spend is in the proxy's counters, so none of those three is queued.
- **Units**: `taste-keep-<workspace key>-<hash of the state
  directory>-<pid>-<n>`, so a test's scratch state never meets the
  user's keepers. Started with `systemd-run --user --collect -p
  KillMode=mixed -p TimeoutStopSec=660` (through `flatpak-spawn --host`
  inside the Flatpak), carrying the XDG homes, `PATH`, `RUST_LOG`, and
  the proxy's own settings, never a credential. They are found with
  `systemctl --user list-units --state=active,activating,deactivating`
  on the folder's prefix. Whether one outlives a logout is the user's
  lingering setting, which nothing reads or changes.
- **The standby**: every supervising window starts one at launch
  (`keeper::stand_by`, off the main thread), which waits on the lock. A
  crash frees the flock and the standby serves.
- **The handover on close**: after "Bring the environments' work here",
  a new step, "Keep the agents working without the window" (shown only
  when the folder mirrors a checkout in a VM; Close Now skips it), hands
  each chat's messages waiting behind its turn to its host
  (`ChatPane::hand_over_waiting`: text alone, up to the first with an
  attachment, which stays; the host's `after` sends them once the turn
  ends), lets the lock go, and runs `keeper::hand_over`, which starts a
  keeper if none stands by and waits up to 20 s for it to say `serving`.
  Its line names how many agents the keeper has, or says "No keeper took
  over — the agents work on alone".
- **The handover on return**: `open_workspace`, before building the
  window and off the main thread, runs `keeper::stand_down`:
  `systemctl --user stop --no-block` on the folder's units, then a wait of
  at most 15 s for the lock to be free. The design had the new IDE take
  the lock first; the keeper holds it, so a stop comes first, and the
  keeper lets the lock go on SIGTERM before anything else. It then
  drains (`Keep::drain`), taking nothing new and ending once nothing it
  serves is in flight (the proxy's requests for its environments, and
  the server's tool calls) and every agent it had has been taken over by
  the new IDE (the host's `superseded`), or after `Timing::drain`
  (10 min). A keeper with no attachments left exits after
  `Timing::idle` (5 min).
- **The window applies the queue** (`window.rs`'s `apply_kept`) twice:
  five seconds in, as the chats come up, and again once every keeper from
  before this window has gone (`keeper::wait_gone`, up to eleven
  minutes), since a draining keeper may still append. Each entry is a
  transcript note in its environment's chat, or an app-log line when no
  chat there is open, and the mark is advanced past the last; phase 6
  draws them as cards. A chat whose agent another client took over says
  so ("another client has this agent now") and does not reconnect.
- **Two faults the live run found**, both fixed:
  - The agent host kept one map of channels for every attachment, keyed
    by stream id. Stream ids an IDE opens are numbered per process from
    the same start, so a returning IDE's attach collided with a stream
    of the draining keeper's and was dropped unanswered ("the agent host
    did not answer an attach within 20s"). The map is per attachment now
    (`HOST_PROTOCOL` 5), and
    `two_attached_at_once_may_number_their_streams_alike` fails without
    it.
  - `wait_gone` asked `systemctl is-active`, which calls a unit still
    draining (`deactivating`) not active, so it said a draining keeper was
    gone. It lists units by state now, as `units` does.
- **Live, 2026-12-02**, `taste-serve`'s `tests/keeper.rs`
  `an_ide_killed_mid_turn_is_kept_for_and_the_next_one_applies_what_was_kept`
  (ignored: it needs host podman and the user's systemd; run the test
  binary on the host with `--ignored`, `TASTE_TEST_SCRATCH` under
  `target/`), against host podman under SELinux enforcing, with a mock
  upstream and a project credential in the scratch state. A first IDE
  process started the deterministic agent on a scripted turn (output,
  a model request, a command's permission, a window-bound tool, more
  output); a keeper stood by as a real transient user unit; the IDE was
  killed with SIGKILL, its whole process group, five updates in. The
  keeper was serving 0.31 s after the kill; the model request reached the
  upstream once, through the keeper's portless proxy, with the project's
  credential; the permission was declined and kept 13.5 s after the kill
  and the window tool refused and queued at 23.7 s, each after its 10 s
  hold; the turn finished. A second IDE process stood the unit down and
  had the lock 10 ms after asking, attached from its record's number, saw
  the whole turn (fifteen parts, none twice, the refusal's words with no
  "restart" in them), and drained exactly the two entries, once, a second
  drain finding none. The keeper's unit was gone about a second later,
  its exit `Served(Drained)`.
- **Not done, or found wrong in the design**:
  - The keeper serves the agent's `fs/*` requests; the design forgot
    them, and without them a turn's first file read fails.
  - The drain must wait for the agents to be taken over, not only for
    what is in flight, or a keeper exits between two requests of a turn
    the new IDE has not attached to yet.
  - Cloud hosts are skipped by `attach_running`; their agents are left
    alone while no window is open, as before.
  - `keeper_for(vm)` may start a VM's files service, which is the one
    thing the keeper starts.
  - A chat's relocation is built twice, in `chat.rs` and in
    `keeper::target_for`; they must agree, and nothing checks that yet.
  - The standby is started for every supervising window, a local one
    included, where it waits on the lock for nothing.
  - Whether `flatpak run` passes SIGTERM to the keeper inside its
    sandbox is unverified: under the Flatpak a stop may wait the unit's
    whole 660 s before `KillMode=mixed` kills it.
  - The keeper's report of a stretch (when it served, and how long) is
    only its journal; the stretch note needs it written down.
- **Hardened afterwards** (the "not done" list above, 2026-12-02):
  - **The stand-down needs no signal.** A returning IDE writes
    `<key>.keeper.stop` beside the hello (`keeper::ask_to_stand_down`,
    `{"at_ms"}`); a keeper that started before then — serving or still
    waiting on the lock — reads it within a quarter second, lets the lock
    go, and drains and exits by itself. One started after it (the
    returning IDE's own standby) is not asked by it, so the file is never
    removed. SIGTERM still drains the same way when it arrives.
    `systemctl --user stop` is the fallback only: for a keeper still
    holding the lock `keeper::ASK_GRACE` (5 s) after it was asked, and for
    one still there after the window's eleven-minute wait for the drain.
    `tests/stand_down.rs` (no podman, no systemd) asks a serving keeper,
    a waiting one, and one started after the last ask, and sends no
    signal: the lock was free 0.25 s after the ask. Live, the keeper test
    above again: the unit stood down through the file (`stopped: false`),
    the folder the second IDE's 0.11 s after it asked, the unit gone
    about a second later, `Served(Drained)`.
  - **One relocation.** `taste_serve::aim` decides where a chat's agent
    works and runs; the chat pane and `keeper::target_for` both call it,
    the keeper with `Hosting::Running` (the agent its host already runs is
    the container's answer, so the hosting probe a window makes is not
    asked for), the chat with `Hosting::Asked`.
  - **A standby only when there is something to keep**: the window starts
    one the first time a chat's agent starts under its container's agent
    host (`Chats::set_on_hosted`), and never for a window whose agents die
    with it.
  - **The keeper starts no files service.** `attach_running` connects to
    a VM's files service only when its container runs as this build makes
    it (`EnvironmentRegistry::running_keeper`, `keeper::is_up`); otherwise
    the environments are attached without it, and their file requests fail
    saying the service is not connected. An environment whose config is
    read through the files service then reads the mirror the last window
    left; one that cannot be resolved at all is not adopted, and its agent
    waits alone, as before the keeper.
  - **Cloud hosts stay deferred**: `attach_running` still skips them, so
    an agent on a cloud host works alone while no window is open (its
    model calls refused after the host's hold). Cloud environments are
    immature (David, 2026-12-02: "don't over-index on how they work now"),
    and remote.md's Path B′ moves this serving into stations anyway.
- **A keeper is not the IDE to the guest** (2026-12-06). Its
  attachments are long-lived `podman exec`s over the forwarded socket,
  and the guest's idle power-off took any client of that socket for the
  IDE, so a VM the keeper served never began its half hour or its eight
  hours, and the keeper, which ends only once its attachments do, held
  the VM's committed memory up indefinitely. Once it holds the lock and
  has attached, the keeper now writes `provision::GUEST_KEEPER_MARKER`
  (`/run/user/1000/taste-keeper`, its token, `<pid>-<started ms>`) in
  each running VM of the workspace on this machine, over ssh as `core`:
  `core`'s runtime directory is there as long as the podman socket it
  attaches through is, is `core`'s own to write with no sudo and no new
  guest configuration (no tmpfiles rule or credential to add, so a VM
  that predates the change needs only its script), and is a tmpfs, so a
  boot never inherits a marker. While it is there the guest counts the
  IDE gone (`ide=gone`, `keeper=here`): the agents' busy markers hold
  the VM up, the quiet rule applies, and the ceiling counts from the
  first look that found it. The write is done before the stop is
  watched, so the lock is let go only after it; the keeper removes the
  marker as it exits only while it holds its own token, so a draining
  keeper never removes the next one's; and a returning window removes
  it, whoever wrote it, at the top of its reconcile beside
  `settle_deferred_shutdown`, after its stand-down, so a window is never
  taken for a keeper, a keeper that crashed included. A running VM
  picks the new script up at a window's next bring-up of it
  (`VmSession::tune_guest` writes it, and the timer runs the file afresh
  every minute), with no reboot; until then it ignores the marker, as
  before. Cloud
  hosts are untouched: the keeper attaches to none.
- **Phase 6 needs**: kept entries as cards (`queue::Event::Kept` has
  what was asked and answered; answering one sends a new prompt), and the
  notes `apply_kept` adds made part of the record rather than meta rows
  that a restore does not draw; the Reattaching state; a turn the host
  began (a handed-over message, sent by `after`) shown as running to a
  chat attached when it began — an IDE attaching later learns of it from
  the attach answer, but one already attached gets the user's message and
  then the turn's updates, with no `TurnRunning` and no `TurnEnded`; and
  the stretch note, from the queue's times and the keeper's.

## Phase 6, as built

- **Reattaching.** `attach_session` says `SessionEvent::Reattaching
  { through }` before `Ready`, `through` the journal's number the attach
  answered with. The chat's loading state is `Loading::Reattaching` from
  then until it has caught up: the page reads "Reattaching to Claude
  Code" over "Catching up on what it did meanwhile", or the working line
  says the same over a conversation already on screen. On that `Ready`
  the steps the record left running are NOT settled — the agent that
  runs them is the one attached to — and once the record is drawn
  (`history_drawn`) the catch-up is watched (`watch_catch_up`): it ends at
  an update numbered `through` or above, or when none has come for 400 ms
  (the chat had everything already, which a recorded number at or past
  `through` says at once), or at 4 s. Then the steps still running settle
  unless a turn is under way, and what the keeper kept is shown under it
  all (`caught_up`).
- **A turn the window did not start.** `SessionEvent::TurnRunning
  { since }` marks the chat busy with it, and its working line says
  "Working since 14:02, while the IDE was away" — "while the IDE was
  away" only when its prompt reached the host before this window came
  (`launched_ms`), "Working since 14:02" otherwise. A tool's title still
  replaces it while the tool runs, as with any turn.
- **The handed-over turn, fixed.** A turn the host begins itself (the
  messages a window handed over, sent by `after` once the turn they
  waited behind ends) is now followed by a chat attached when it begins:
  the pump (`hosted::State`) marks the `prompted` envelope's first update
  with `_meta.tasteTurnBegan = since` when no prompt of the client's is
  in flight and nothing awaits a turn (`agent_host::TURN_BEGAN_META`); the
  session reads the mark and follows the turn as it follows the one an
  attach found (`follow_host_turn`: `TurnRunning`, `AWAIT_TURN`, the
  turn's updates, `TurnEnded`). A turn's end with no waiter is kept
  (`ended`) for an `AWAIT_TURN` that comes after it, and prompts the
  client sends are held until every host turn has ended. Live
  (`relocation.rs`, `a_turn_the_host_begins_is_followed_by_the_attached_chat`):
  a message queued behind a 3 s turn and handed over, its attachment
  killed, a second attachment mid-turn sees that turn end and then the
  host's own begin and end, both followed 2.9 s after the attach.
- **The stretch the keeper served** is written down by the keeper:
  `queue::Event::Away { from, until, turns }` per environment it served,
  appended once (`Keep::write_stretch`) when it goes idle or starts to
  drain, `turns` counted from the `TurnRunning`s it saw. Live (the keeper
  test again): the second IDE applied the kept permission, the refused
  call, and `Away { turns: 1 }`, three entries.
- **What was kept, in the chat's own record.** `apply_kept` hands each
  environment's entries to its chat (`ChatPane::take_kept`), which holds
  them while its conversation is on its way, being drawn, or catching up,
  then shows them (`show_kept`) as records of the chat's own format,
  beside `tasteNote` and `tasteAnswer`, never by rewriting a user's
  record: `{"tasteAway": from, "until", "turns", "questions",
  "permissions"}` draws the stretch's note ("The IDE was away
  14:02–16:40. 3 turns ran; 2 questions and 1 permission are kept for
  you.", its day said when it was not today; nothing for a stretch in
  which nothing ran or was kept); `{"tasteKept": n, "request", "at",
  "title", "answer", "asked"}` draws a kept request's card; refused
  calls, writes, and memory changes are notes, in local time. A chat with
  no agent coming shows them at once.
- **Kept cards.** A kept request is a card on the rail, amber until
  answered (amber is for attention; nothing failed): its title, "Permission
  asked at 14:05, while no IDE was attached — answered “Reject”" (a
  question's says "cancelled"), and Allow Now or Answer…. Allow Now sends
  "While no IDE was attached, you asked permission for “…”, and it was
  answered “Reject”. I allow it now; go ahead if it is still wanted." as
  the user's prompt. Answer… asks the kept form again on the card above
  the composer (the request is in the queue entry's `asked`, the
  `CreateElicitationRequest` itself), subtitled "Asked at 14:05, while no
  IDE was attached"; its answer goes as a prompt that quotes the question,
  and Skip leaves the card to answer later. Either answer is recorded as
  `{"tasteKeptAnswer": n, "how"}`, a record of its own, and settles the
  card ("; you allowed it since"). The words say the IDE went away, never
  that it was restarting: nobody knows how long it is gone.
- **Probes**: `TASTE_PROBE_LOADING=reattaching` with `TASTE_PROBE_CHAT=
  loading` or `loading-kept`; `TASTE_PROBE_CHAT=returned`,
  `returned-ask`, and `returned-answered`; and `roundtrip` now lives what
  a keeper kept and a kept permission allowed, read back the same (61
  rows, the same). Each was shot and looked at; near-miss.py names none
  in the new rows.
- **Not done**: what a chat holds in `kept_waiting` is in memory only
  once the queue's mark has advanced past it, so a window that quits
  before its chat catches up loses it; the mark could wait on the chats'
  word instead. A permission's kept request is not offered to be
  asked again as a permission card, since the call it asked about is long
  over: allowing it is a message to the agent, which decides.

## Phase 7, as built

- **CLAUDE.md**'s commitment that continuity comes "never from the
  process outliving anything" is rewritten in its rule "Where the agent
  runs follows VS Code": an agent in a container is run by its host and
  outlives the window, the keeper serves it meanwhile, the next window
  attaches; `session/load` bridges what still ends the process (a reload,
  a rebuild, a relocation, a VM stopped), and the cwd and home volume
  must still match at every spawn site, now with `taste_serve::aim` as
  the one place an attach's address is decided.
- **ARCHITECTURE**: the process topology's diagram has the host running
  the agent, journaling it, and attached to by the IDE or the keeper; and
  "Continuity comes from persisted state, not from the process" is now
  "The agent outlives the window; the conversation outlives the process",
  which says both halves and what the returning chat shows.
- **ENVIRONMENTS → Relocation** gains "The agent outlives the window":
  the host's journal, the handover, the keeper's queue, the stand-down by
  request, and the attach's catch-up; the confined-outside paragraph
  above it no longer counts an IDE restart among the respawns.
- **Still deferred**: cloud hosts (the keeper does not attach to them),
  and what a chat holds of the queue in memory only (Phase 6, "Not
  done").
