# Design: an agent keeps working through an IDE restart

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
2. The agent runs under the host: the journal, replay, the attach path,
   and the sequence number in the record. Live: a turn lived across a
   detach, its record equal to the same turn lived attached.
3. Busy markers, `keep_awake`, and the guest directory mounted into the
   container. Live: the marker exists during a turn.
4. The window-free core extracted from `taste-app`, and placeholders
   persisted. No change in behaviour.
5. `taste-keep`, its unit, the handover, the event queue, window-bound
   holds, and kept requests. Live: the IDE killed mid-turn, the turn
   finishing through the keeper, and a fresh IDE draining the queue.
6. The chat's Reattaching state, the stretch note, and kept cards, looked
   at in probes.
7. CLAUDE.md, ARCHITECTURE, and ENVIRONMENTS → Relocation.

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

