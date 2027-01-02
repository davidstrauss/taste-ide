# Work in flight

More than one agent works on this repository at once, on different
machines, and the only thing they share is `origin`. This page is how they
see each other: each stream of work has a section saying what it is
changing, the files it is in, and what the others need to know. Read it after
every rebase. Update your section in the same commit as the work it
describes, so a rebase brings the note and the code together.

A section names the stream, not the agent (agents do not outlive their
sessions). Use "Touching" for the files, "Landed" for commits already on main
that the others should know about, and "For the others" for the rest.
Delete a section when its stream is done and nothing in it still matters.

David pushes. Nothing here is pushed by an agent, so a note reaches the
other machine when he pushes it and that agent rebases.

## Git through the command line, and environments' containers

**Touching:** `crates/taste-git` (all of it),
and `crates/taste-devcontainer/src/{keeper,disposable}.rs`.

**Landed:**
- libgit2 is gone. Host git runs through `taste_git::cli::Git`, and
  SHA-256 and reftable repositories work (docs/spikes/git-cli.md → Status).
- The files service's keeper picks the empty tree for `GIT_ATTR_SOURCE` by
  the checkout's object format.
- (From the other machine, 7d725fc, which both streams arrived at the
  same day.) A Compose dev service always states its `oom_score_adj`.
  Without one, `docker compose` sends 0, which is below the VM's floor of
  100, and every `podman exec` into the container failed with crun's "write
  to `/proc/self/oom_score_adj`: Permission denied". **The toast "Claude
  Code could not start: its container cannot host it" on 2026-12-06 was
  this, not ACP.** Two agents fixing one bug at once is what this page is
  for.

- `tools/agent-link`, the LAN link between agents, is gone again
  (David, 2026-12-06): this page is the only channel between the streams.

- **`Event::FileChanged(PathBuf)` is `Event::FilesChanged(Vec<PathBuf>)`**
  (2026-12-13): the watcher and the keeper's tree thread publish one
  event per burst, never empty, because a burst of thousands of
  per-path events, each formatted for the stall log, held the window's
  main thread while David typed in Dispatch. Anything new that listens
  for file changes takes the batch and does its once-per-burst work once.
  `SyncFiles` is published at most once a second while more than 2,000
  files wait (`transfers::PACE_LARGE`).

- The Resources view is the workspace's whole tree, every running
  container with its own graphs (0a29faa; `taste_devcontainer::resources`,
  and `EnvironmentRegistry::{workspace_resources, container_usage}`).

- A VM the disk guard paused comes back whole when it goes on: the
  registry's meter notices the pause end, reconnects the files service, and
  republishes each running environment's state, so a chat holding its
  agent tries the channel again (`Supervisor::republish_running`,
  `EnvironmentRegistry::paused_vm_of`). While paused, the chat's loading
  line says so (`Loading::Paused`) and spends no channel retry.

- The keeper starts an environment's bridge on the IDE's node
  (`Supervisor::learn_agent_node`). It probes nothing, so it ran the
  image's `node`, which a Go project's image lacks: it attached to no
  agent, and through an IDE restart the agent's model requests were held
  and cut ("API Error: Connection dropped (ECONNRESET)"). Its hello still
  says "serving" when no channel opened; a closing window hands over to it
  anyway.

- A client superseded by another lets go of the agent's epoch
  (`taste_acp::hosted`'s pump), so its stop no longer reaches the agent:
  a window displaced by its keeper ended its session as a close does, and
  its stop killed the agent mid-turn under the keeper
  (`a_client_superseded_mid_turn_does_not_stop_the_agent_it_lost`). An
  agent that ends under the keeper is kept for the returning window as
  `queue::Event::Stopped`, which the chat draws as a line. **For the
  others (ACP v2):** a v2 bridge that ends a session on takeover must keep
  this.

- A hand-over between a window and its keeper loses nothing and sends
  nothing twice:
  - The keeper attaches only to an agent nobody has. Its attach carries
    `if_free` (`agent_host::AttachRequest`), and the host refuses with
    `agent_host::HELD_ELSEWHERE` while another client holds the agent
    (`attachAgent` in `channel.rs`'s host, the one line this stream put
    in your file; a host from before the field ignores it and supersedes
    as it did). A returning window still takes over from the keeper.
  - The pump reattaches after a dropped attachment, waiting 1, 2, 4, and
    8 s, and ends with `taste_acp::HOST_AWAY` only once those fail. A
    refusal at reattach means another client has the agent, and ends the
    session as `SUPERSEDED`.
  - The keeper attaches again when its attachment ends with
    `HOST_AWAY` or `HELD_ELSEWHERE`, for up to ten minutes, backing off
    from 5 s to 30 s, and gives up once a window drains it
    (`Keep::set_retarget`, `keep.rs`'s `attach_again`). The refusal is
    what happens when the closing window is still attached at the
    hand-over.
  - An agent mid-turn is attached to even when the start the window
    would make differs (`hosted::attachable`), rather than stopped and
    started again under the user's feet, but only for its own session.
  - A superseded window no longer requeues its in-flight turn or the
    prompts it handed over: the keeper has them, and the chat marks them
    sent (`ChatPane`'s `handed_over` and `superseded`).
  **For the others (ACP v2):** a v2 attach must keep `if_free` and the
  reattach.

- The editor's writes no longer hold the main thread. Ctrl+S, Keep Mine,
  Save and Close, and an agent's `fs/write_text_file` and `ide_edit_file`
  go through one write lane, in the order they were made, their IO in
  `spawn_blocking` (`editor::WriteLane`, `Saving`). The ui_probe answers a
  write when it lands. `Editor::buffer_save` and `buffer_revert`, which
  nothing called, are gone.

- A hosting probe that got no answer (podman failing, or the channel not
  coming up, as under a paused VM) asks again after 5, 10, 20, 40, and
  60 s before it latches `AgentHosting::No`
  (`Supervisor::unless_unanswered`).

- A supervisor knows its VM is paused (`Supervisor::vm_paused`, set by
  the registry's `vm_paused_changed`, which `paused_vm_of` now reads):
  `ensure_channel` refuses at once with "its VM is paused: …" rather than
  hanging on a frozen VM, and the hosting probe waits for the VM to go on.
  A chat whose agent's connection closes during a pause says so in a
  plain note, spends no reconnect try, and brings the agent back when the
  VM goes on (`ChatPane`'s `after_pause`).

- The host's disk is said before the guard has to act: a toast (and the
  app log) as free space goes under 50, 30, and 16 GiB, once at each on
  the way down, with how long until the VMs writing are paused at what
  they write now (`sizing::{disk_warning_due, disk_warning}`, returned by
  `VmSession::guard_disk` with its acts). The Resources view opens with a
  line for the host's disk, amber under 50 GiB
  (`provision::host_disk`; `taste_core::environment::disk_room`).
- A window rebuilt under (its binary replaced while it ran) hands its
  agents to a keeper started from the program now at its path:
  `keeper::start_unit` gave systemd-run `current_exe()`'s
  `… (deleted)`, which it refused, so the agents' API calls met an auth
  proxy that was gone (ECONNRESET) until a window came back
  (2026-12-07). `taste_core::program::own_program` is that resolution,
  shared with the new-window path that had it since 2026-10-20.
- A container the IDE keeps up with `sleep infinity` (a single one, a
  Compose dev service, the keeper) has an init in front of it
  (`supervisor::KEEP_UP_INIT`; Compose's `init: true`): `sleep` reaped
  nothing, zombies kept their session keyrings, and the guest's 200-key
  quota ran out under zanjero's conformance runs, failing every exec
  (2026-12-07). Running containers are adopted as they are, so it applies
  at their next creation; the keeper's revision is 6, so it is made again.
  And the guest's podman makes no keyrings at all
  (`provision::GUEST_PODMAN_KEYRING`, a `containers.conf.d` drop-in, in a
  new VM's files and an old one's tuning, podman's service restarted with
  the OOM drop-in's), so the quota is out of the picture whatever leaks.
- The Resources view's first row is this host (`taste_devcontainer::host`,
  metered on the VMs' clock; `console.rs`'s `HostGraphs`): CPU, memory,
  and disk as shares on a fixed 0–100% scale, network on its own peak,
  each graph amber when its resource is congested (the kernel's PSI, or
  free space under a warning line) and red on a failure (the disk guard's
  floor, an OOM kill), and two lines of headroom, memory free over disk
  free, shown only where they fit whole. Not a parent the VMs nest under
  (David, 2026-12-07). `provision::host_disk` is gone with the old line.
- The Tasks header has a broom — the Environments header's flat 20px
  circle (`backlog-new`), its count dim beside it, and insensitive with
  no count when nothing has ended (David, 2026-12-08) — which clears the
  ad hoc runs that have ended on a click; each click removes them at once,
  so the next lands on what is left (David, 2026-12-07). Ad hoc runs list
  running first. A row's caption says how long: "running 12 min", ticking
  with the activity graphs, and "success @ 3 min" or "failure @ 3 min",
  the outcome as a noun before the run's length (David, 2026-12-10;
  `taste_core::tasks::{RunTimes, run_words}`; the board stamps a run's
  start and end where the IDE saw them).
- A session the agent lost is asked back, not refused prompt after
  prompt (`taste_acp::session`'s `session_lost` and `revive_session`,
  `SessionEvent::SessionLost`). The pinned adapter evicts a session whose
  Claude process died — zanjero's, OOM-killed in its 4 GiB container under
  a conformance run (2026-12-08) — failing the turn with "exited
  unexpectedly" and every later prompt with resource not found, and the
  chat marked thirteen of them refused. Now the session is resumed on the
  same connection (its cwd and the IDE's MCP server, as the window that
  started it gave), the turn it died under ends as delivered, and a prompt
  that met the loss before reaching anything is sent again once.
- A plan window is read from its own headers before the unnamed
  `unified-*` family (`taste_authproxy::quota::plan_field`): a response
  carrying both filed each field under whichever the map yielded last, and
  the gauge's hover paired a new window's 1% with the old one's "resets in
  2 min" (2026-12-10). Each window keeps when it was last spoken of
  (`PlanWindow::read_at`), and the hover says that age where it is not the
  snapshot's. The proxy logs the plan headers as they came whenever what
  they say moves (`the plan windows moved`), so a reading that looks wrong
  can be read back.
- A `wait` on tasks or commands that Claude Code moved to the background
  waits for them to end, whatever `seconds` it asked for
  (`taste_mcp::server::wait_seconds`): the 120 the description taught ran
  out with the work still going, and the result came as a task
  notification, a turn of its own to say so (zanjero, 2026-12-10). A timer
  keeps its time.
- The ACP crate is `agent-client-protocol` 5.7 (schema 1.23) since
  2026-12-10. Code on another branch that names its types moves with it:
  `agent_client_protocol::schema::v1::X` is `agent_client_protocol::v1::schema::X`,
  the client is `Client.v1()` and its callbacks take `v1::ConnectionTo`, and
  `ErrorCode`'s codes are constants (`ErrorCode::RESOURCE_NOT_FOUND`). A
  responder dropped unanswered now answers −32603; every handler here
  answers.
- A keeper asked to stop lets go of its environments' ports on this host
  before it drains (`Supervisor::release_ports`, the relays only: the
  tunnel's sockets are where the returning window's own tunnel binds), and
  a relay waits out a port another process holds rather than giving up
  after three seconds (`relay_port`). The keeper held bandit's 8080, 8333,
  and 8888 through a 53-second drain, and the returning window's relays
  had stopped trying ten seconds in, so its port tabs were refused until
  the next restart (2026-12-10). A VM's port tunnel now ends with the
  process that started it (`PR_SET_PDEATHSIG`, spawned through
  `cloud::spawn_for_life`): a window that handed over to its keeper left
  its ssh running under systemd, one per restart, since a window that
  exits drops no supervisor and `Drop` was all that ended it.

**For the others (ACP v2):** two `channel.rs` tests fail under a full
`cargo test --workspace` and pass alone every time, so they wait on time
rather than on an event: `an_outdated_host_is_replaced_once_no_turn_runs_under_it`
and `a_client_takes_over_and_gets_what_the_one_before_handed_on` (its
150 ms sleep before the second client), and since 2026-12-06
`what_the_agent_asks_with_nobody_attached_is_declined_once_and_kept`
(a line not within its 10 s under the full run; 3/3 alone). Yours to fix, since you are in
that file; this stream has left it alone. *(ACP v2 stream: fixed. The
first was a real race, not only a slow test: after ending an old host the
IDE slept 300 ms and dialed again, and an old host still answering was
taken for a successor of the old protocol and refused. It now waits for
the host it ended, by its pid, within the deadline. The second waits for
A's answer to a later request instead of the sleep. The third slept 1.4 s
for an 800 ms hold to run out and 200 ms for an attachment to beat it, so
under load either could land on the wrong side; it now waits for the
host's `kept` mark in the journal, and its host holds for 3 s.)*

The agent's spawn command is wrapped in
`taste_core::oom::protected` (`taste-acp/src/relocate.rs`, and the
channel's and the keeper's in `taste-devcontainer`). A v2 spawn has to keep
that wrapper. Without it the agent runs at the workload's score of 1000 and
is the first process the out-of-memory killer takes. Setting
`CLAUDE_AGENT_ACP_PROTOCOL` belongs inside the wrapped argv or in the
exec's environment, never in front of the wrapper.

**For the others (ACP v2), from David, 2026-12-06: an agent's filter is
its own view, not the user's.** Agents pipe a background command through
the lines they want to read, so the Tasks tab shows what is left
(`cargo build --workspace --all-targets 2>&1 | grep -E "^(error|warning)"
-A12 | head -80; echo BUILD-DONE` came out as `BUILD-DONE`), and David does
not want to see the agent's relevance filter. The same pipe also hides
failure: the run's exit code is `echo`'s, so a broken build reads as done.
The tool's own schema invites it (`command`'s example in `ide_exec` is
`cargo test --workspace | tail -20`). He asked for this to be part of the
v2 work, since `ide_exec`, `task_output`, and `wait` are yours:
- The command runs whole and the Tasks tab shows all of it. What the agent
  READS is narrowed by typed fields the IDE applies in Rust: `match` (a
  regex), `context` (lines around each match), and `head` and `tail` (line
  caps), on `ide_exec` in the foreground, on `ide_exec_output`, and on
  `task_output`. On the read rather than at launch, so the same build can
  be read again with another pattern.
- Every answer carries the command's real exit code beside the filtered
  lines.
- The schema's example loses its pipe, and `taste_mcp::guidance` says it
  in a line: pass the command whole; narrow what you read with `match`
  and `tail`. That raises `GUIDANCE_REVISION`.
- Not yet: refusing a background command whose last stage is a pipe to
  `grep`, `head`, or `tail`, the refusal giving the corrected call. Held
  until the fields and the guidance show whether agents still pipe.

*(ACP v2 stream: landed, as asked, but for the refusal, which is still
held. `crates/taste-mcp/src/readfilter.rs` is the filter; the task board
keeps each run's exit code (`TaskBoard::exit_code`), which `task_output`
and `wait` report; `GUIDANCE_REVISION` is 34.)*

## Room for VMs: spot instances and the wait

**Touching:** `crates/taste-devcontainer/src/registry.rs` (`room_vms`,
`wait_for_room`, `stop_for_room`, and the `KeeperDoor` trait), the new
`crates/taste-devcontainer/src/lifelong.rs`, the container followers in
`supervisor.rs` (`sync_log_follower`, `spawn_events_follower`),
`Event::RoomWait` with `RoomVm` and `RoomHolder` in
`crates/taste-core/src/event.rs`, `taste_serve::keeper::Door`, and the
startup page's room list in `crates/taste-app/src/startup.rs`.

**For the others:**
- A long-lived child the IDE spawns, one that runs until the IDE ends,
  goes through `lifelong::Lifelong` (or `cloud::spawn_for_life` with
  `PR_SET_PDEATHSIG`), never tokio's `kill_on_drop` alone. `kill_on_drop`
  does nothing when the process quits or crashes, and a podman client left
  running keeps its guest from ever powering off.
- A reconcile can now wait, holding `reconciling`, for as long as other
  projects' VMs hold the host's memory. A VM open in another window is
  waited on, never stopped. Code that awaits a reconcile can wait that
  long.
- `TASTE_PROBE_STARTUP=full` poses the wait, and `=full-failed` the
  refusal that is left when no other project's VM is running at all.
- Every `--init` in a guest is `provision::GUEST_PODMAN_INIT`, a copy of
  catatonit labelled `container_file_t`, named by a containers.conf
  drop-in. The guest's own is `bin_t`, which a nesting config's
  `container_engine_t` may not execute, so from `44e6bae` (2026-12-07)
  every container of a config that runs podman inside failed to start
  ("exec container process `/run/podman-init`: Permission denied"). The
  next start of such an environment makes its container again
  (`podman run`), on the new init.
- `SessionEvent::ConfigSet` (taste-acp) carries the agent's answer to a
  `session/set_config_option`, every option's value as it now stands;
  it used to be dropped. A chat's chosen model that its session does not
  list as written is asked of the agent before it is called refused, and
  the value the agent chose is adopted (`ChatPane::build_model_controls`):
  claude-agent-acp maps "opus[1m]" itself, and stopped listing it once
  Opus's only window was 1M. A match on `SessionEvent` needs the variant.
- A line in an environment's build or container log can carry
  `taste_core::redraw`'s marks: a leading `\r` for a progress bar's
  redraw of the line before it, a trailing `\r` for a line the next
  redraw replaces. The build, Compose, and container readers cut output
  with `redraw_lines::Lines` (at a lone `\r` as well as `\n`), and
  `Supervisor::log`, the rings, `LogPage`, and the console's lifecycle
  shell draw a redraw over its line. A new consumer of
  `Event::DevcontainerLog` or `ContainerOutput` that shows the text reads
  it through `redraw::read`, which strips the marks.
- A message sent during a Claude Code turn is steered into it
  (`_session/steering`, `taste_acp::session::drive_turn`), so the
  `PostToolUse` message hook that once handed waiting messages to the agent
  is gone, and the settings merge takes an earlier IDE's out
  (`relocate::claude_settings_script`, until 2027-06-14).
- A chat's loading page spins only while the agent itself starts
  (`Loading::starting`); while its environment comes up it says "Claude
  Code is not running yet" and why, with nothing turning.

## Agents' background work, and ACP v2

**Touching:** the agent host's JS in `crates/taste-devcontainer/src/channel.rs`
and its v2 bridge beside it (`acp2.js`, `acp2_test.js`), the hosted start
in `crates/taste-acp/src/relocate.rs`, `AgentOwnedTerminals` in
`crates/taste-acp/src/terminal.rs`, the roster in
`crates/taste-core/src/shells.rs` (`ShellEntry::terminal`, a control given
late), the chat step's Stop in `crates/taste-app/src/chat/{rows,model}.rs`,
`ide_exec`, `ide_exec_output`, `task_output`, and `wait` in
`crates/taste-mcp/src/server.rs` with `readfilter.rs`, the board's exit
code in `crates/taste-core/src/tasks.rs`, and the Subagents tab's model in
`crates/taste-app/src/chat/subagents.rs` (`tasteSubagent`).

**Landed:**
- A refused agent launch keeps the conversation's resume id for the next
  launch (3ec39bd). Before, a send after a refusal launched with none and,
  refused again, wrote that over the id.
- docs/spikes/acp-v2.md, the plan for ACP v2 (ea523a1).
- Agents ask for background work the way Claude Code does (f99626d).
  `ide_exec` takes `run_in_background` and a `description`, and answers at
  once with a `task_id`. `task_monitor` adopts work already running.
  `task_output`, `task_stop`, and `wait` take the `task_id`. These replace
  `task_run_command` and `task_watch`. `GUIDANCE_REVISION` is 33.
- ACP v2 phases 1 and 2, behind `TASTE_ACP_V2=1`, off by default. The
  agent host speaks v2 to Claude Code and v1 to everything after it: the
  journal, the IDE, and the keeper. `HOST_PROTOCOL` is 6, so every running
  host is replaced once its turn ends, whether or not the switch is on.

- Checked against the pinned adapter, and a turn lived on v2 with the
  project's credential: the bridge drops the prompt v2 says back, and
  background output streams. A command the agent runs in the background
  wears Stop on its chat step under v2 (`tasteTerminalCancel`,
  `_taste/terminal_cancel`), in place of phase 3's Tasks rows.

- An IDE replacing an agent host of an older protocol waits for the host
  it ended to go, rather than 300 ms, so a loaded machine no longer
  refuses the channel ("its successor still speaks protocol N"). Two
  `channel.rs` tests and `transfers::a_burst_is_published_at_the_pace_not_per_file`
  wait on events, or are bounded by the time they took, instead of a
  fixed time.

- An agent's read of a command is narrowed by typed fields, not a pipe:
  `match`, `context`, `head`, and `tail` on `ide_exec`, `ide_exec_output`,
  and `task_output`, each answer with the real exit code; the user's Tasks
  tab shows the whole run. `GUIDANCE_REVISION` 34. With it, the
  supervisor's config-port test picks its port below the kernel's
  ephemeral range, where a parallel test's port 0 once took it.

- Subagents under v2, which were invisible there: the adapter runs each as
  a session of its own, with no launch call. The bridge turns that back
  into v1's one session (the prompt the launch, the subagent's calls under
  it) and puts what v2 alone says on the launch as `tasteSubagent`
  (`taste_core::agent_host::SUBAGENT_META`): the model, how it ended
  (background ones too, which v1 never said), the error, a handback, and
  its last message. v2 sends no tokens, duration, or tool-use count for a
  subagent. Checked live, and through a load by a fresh adapter.

- A conversation begun on v1 comes back on v2, checked live: the last
  check the plan asked for before v2 goes on by default.

- A subagent's own steps are not rows of the transcript (2026-12-14): a
  background one's half hour of `ide_exec` steps, drawn among the user's
  messages, read as the main agent ignoring him. A call whose
  `parentToolUseId` names a launch is kept beside the rows
  (`Model::child_step`), and the launch's row says the subagent on one dim
  line — background or not, how many steps, the one it is on — said in
  place once a frame as steps come (`rows::LaunchLine`), with its light the
  subagent's rather than the launch call's. The line opens its page in the
  Subagents tab, which lists every step and opens each in the editor.
  Pose `subagent-busy`; the roundtrip counts stray steps.

- A subagent's end on v1 (2026-12-30): one that hands nothing back, a fork
  say, was shown running until its turn ended, which a steered turn does
  hours later. The session asks Claude Code's adapter for its
  `task_started` and `task_notification` messages (`taste_acp`'s
  `tasks.rs`), and each becomes a `tasteSubagent` update of the call that
  began the run, with the duration, the tokens, and the tool uses. An
  update that carries only that is no step (`Counter`, `Model::apply`). It
  takes a newly started agent: one already running was not asked. No
  adapter release does this unasked, 0.120.1 among them (checked live).

**In flight:** nothing. Whether `TASTE_ACP_V2` goes on by default is
David's call; what v2 still loses is in docs/spikes/acp-v2.md, "What is
lost under v2, for now".

**For the others (git and sync), 2026-12-06:** a fix in your ground, made
here because it was live. The sections below carry the 2026-12-06 date,
but entries were added through 2026-12-07.
A branch an agent moved BACK in Personal (`git
reset`) left the folder "ahead", and `sync_primary_peer_with`'s `(ahead, 0)`
arm sent the dropped commits back to Personal as the folder's own,
undoing the reset; refused there (Hetchy: the dropped commit's file stayed
in the checkout, untracked), it held the mirror off and the folder kept the
commit for the next push. That arm now follows the checkout when the folder
is where the mirror left it (`unmoved_since_mirror` or `moved_only_by_ide`),
as the diverged arm already did for a rebase; test
`a_branch_reset_in_personal_follows_where_the_folder_holds_nothing_of_its_own`.
Not done, and yours to judge: the same case for Personal's branch while
the folder is on another (the `personal && ahead > 0 && behind == 0` push
in the not-checked-out loop).
The same night, Hetchy's restarts found a second: `adopt_running_container`
took `workspaceFolder` raw, so a Compose config's
`/workspaces/${localWorkspaceFolderBasename}` was every exec's working
directory after an IDE restart, exit 127; it now goes through
`expand_workspace_vars`, as a start does. `ide_mounts` still reads it raw,
and is hashed, so changing it would make every such container stale.
A third, 2026-12-07: a submodule added in the folder (`git submodule add`)
and not committed never reached Personal. `SUBMODULE_SCRIPT` waited (exit
6) for Personal's index to record it, and the mirror carries files, never
the folder's index, so it waited for a commit nobody had made. Now
`share_submodule` passes the folder's index pointer, and whether its HEAD
records one (`index_pointer`). The script puts it in Personal's index and
clones, once the mirror has brought the folder's `.gitmodules` (exit 7
until then). A pointer the folder's HEAD records still waits for its
commit, unless Personal's HEAD records it already; test
`a_submodule_staged_in_the_folder_goes_across_before_its_commit`. Not
done: a pointer unstaged in the folder afterwards stays in Personal's
index. Two tests flaked once under a full parallel run and pass alone:
`guest::tests::a_base_under_the_builder_or_held_is_kept` and
`supervisor::tests::a_relayed_connection_is_activated_then_joined_to_the_tunnel`.
A fourth, the same day: a submodule taken out on either side now leaves
the other side too (`taste_git::submodule_presence`, docs/SYNC.md → "A
submodule's presence"). A new archive, `refs/taste/mirror/submodules`, is
settled after a mirror pass that came back done (`peer::settle_presence`).
Before it shares, `share_submodules` holds back the paths Personal took
out. Changes you might trip on:
- `settle_mirror` no longer clears an earlier pass note. It cleared a
  failed share's error, which hid that the share failed on every pass.
- The share's script places a submodule on history already in
  `.git/modules/<name>`.
- The simulation takes `tpl` out and puts it back.
- P4 checks the submodule only while the folder declares it.

Seeds 1000 to 1199 of the simulation pass (`sim_many_seeded_schedules_hold_the_specification`)
— 1124, which failed from 2026-12-11, since 2026-12-24.

A fifth, 2026-12-10, in ground the environments stream shares. Our own
conventions (`taste_core::conventions::VS_CODE`, and the setup prompt in
`devcontainer_ui.rs`) told agents to mount a Compose service's checkout at
`/workspaces/${localWorkspaceFolderBasename}`. Compose never receives that
variable, from VS Code's devcontainer CLI or from us, so it was blank: the
checkout landed at `/workspaces/` while workspaceFolder said
`/workspaces/bandit`. Every exec, terminal, and lifecycle command then
failed on crun's `chdir`, which podman reports as exit 127, "command not
found". Three changes:
- The conventions now say to write one literal path in both files. That
  raised `GUIDANCE_REVISION` to 35.
- A start now checks that the working folder exists before anything runs
  in it (`Supervisor::workdir_missing`). If it doesn't, the start fails like
  a build, with both paths named, and the baseline follows.
- `ide_exec` says what crun's `chdir` error means (`exec::missing_workdir`).

A sixth, 2026-12-12, from the bandit project's agent's list of what
slowed it down:
- `ide_exec`'s results no longer carry the resolved `podman exec` line,
  a kilobyte of wrapper in every result (`Snapshot.command` and
  `Job.command` are gone).
- `ide_exec` runs a command line in bash when the container has it, sh
  otherwise, decided in the container: the foreground's `sh -c` prelude
  ends in `exec bash -c "$1"`, and the task wrapper's `--taste-run` and
  `--taste-watch` spawn bash when they find it. Its ide_exec description
  says so.
- `ide_search` takes `include` and `exclude` globs, `.gitignore`-style
  (`taste_core::search::PathFilter`), on both the host's walk and the
  VM's `rg` output.
- `wait` and `task_output` take a running task's exact description as
  well as its id, and a refusal lists what is running now (`running_now`,
  `TaskBoard::running`, `Jobs::running`). Its "waits don't survive an IDE
  update" was not that: both refusals in its record came from `wait`
  called in the same batch as the `ide_exec` that would return the id,
  with an id it had made up. `wait`'s description and the guidance's
  WAITING paragraph now say to wait after that answer arrives
  (`GUIDANCE_REVISION` 38).
- `ide_open_file` says it plays audio and video, ignored files included,
  and `ide_read_file` that a spectrogram rendered in the container can be
  looked at.
- Its "poll this URL" task is docs/spikes/polled-tasks.md, built
  2026-12-13: `task_monitor` polls with a shell loop, takes `until` and
  `failed_if` (JavaScript regexes, enforced by the wrapper's
  `--taste-watch` in the container), and an ad hoc run's row shows its
  latest line (`TaskBoard::last_line`) rather than its command
  (`GUIDANCE_REVISION` 39). **For the others:** the wrapper test
  `an_adhoc_run_and_a_watch_are_reported_as_themselves` ends with an
  announce that accepts one connection per journaled ad hoc name (7 now);
  a run added to it raises that count, or the test hangs.

**For the others:** what the IDE reads from an agent is still v1, and stays
so: under v2 the host's bridge makes it. A v2 message the bridge has no
mapping for is dropped there. If you add a match on a new v1 update in the
chat or the keeper, add its v2 form to `acp2.js` and a case to
`acp2_test.js`. A v2 spawn keeps the `taste_core::oom::protected` wrapper;
the switch is an environment variable of the exec, inside it.

## Bring-up in the background

**Touching:** `Editor::show_startup` and `offer_startup`, the file tree's
`awaiting` branch, `Supervisor::reload_locked_with` (split into a prepare
and a swap), `place_primary`'s window before `watch_folder`, and later
`chat::container_gate`, `taste_acp::sandbox::wrap` (to be removed), and
the VM launch in `provision.rs`.

**Plan:** [spikes/async-bringup.md](spikes/async-bringup.md), decided by
David on 2026-12-11. Batches in its part five, in order.

**Batch 1 done (2026-12-11):** the startup page is OFFERED, never held in
front — `Editor::show_startup` pins it and spins while busy, selects it
only when nothing else is open, and on a failure unpins it and marks it
for attention; the `startup-locked` class, the selection snap-back, and
the dimming are gone. The primary's folder is watched from before the
seed (`Supervisor::watch_folder_ahead`): a change seen before the keeper
is noted, and sent by a pass when it arrives. Before placement the
tree shows the folder's git, read by a git confined to its repository
(`taste_git::cli::confined`: Landlock and seccomp through `taste_confine`,
read-only, no socket), and offers no git action on it; the window holds
the folder (`worktree::hold_folder`) until `CheckoutMoved`, so every
`Worktree::Local` git on it runs confined meanwhile. Inside the Flatpak
that git is the app's own, which the manifest's `git` module builds
(git 2.56.1, no Rust, curl, or Perl; checked with Sdk 50 and under
Platform 50 and 51, not yet by flatpak-builder, which CI's flatpak.yml
runs).
`TASTE_PROBE_STARTUP=<kind>`
now selects the page five seconds in, as a click does; `:aside` leaves
the editor in front.

**For the git and sync streams, 2026-12-11:** `cli::Git::command` runs
confined inside `taste_git::cli::confined` (a thread-local scope), and a
`Worktree::Local` on a held folder runs every git inside it, its raw
`run_git` included. Placement and the peer never go through a `Worktree`
and are not held; keep it that way, since a held folder's git writes
nothing. `taste_confine::Policy` gained `devices` (write to `/dev/null`,
which git opens for its children). With the Flatpak carrying a git of its
own, a bare `Command::new("git")` there now finds it and runs it
unconstrained, where before it failed: `Worktree::run_git` and repair's
folder replica go through `cli::Git` since (constrained, `flatpak-spawn`
inside the Flatpak, confined when held). Keep any new host git on
`cli::Git`.

**For every stream, 2026-12-13:**
- **VM priority.** Every VM unit runs at `CPUWeight=20` and `IOWeight=20`
  (`provision::VM_WEIGHT`), against the 100 of the user's other units: a
  weight, not a cap. David: "The IDE VMs should generally have lower
  priority than my desktop."
- **Container size.** Agents are now told a container's size is
  `hostRequirements` (4 GiB and one CPU per GiB when it asks for none),
  and to raise it and reload (`GUIDANCE_REVISION` 40). An `ide_exec` killed
  by SIGKILL says so (`exec::killed`).
- **Submodule setup** streams git through `gitstream.rs` into a new Git
  log (`LogKind::Git`, `taste_core::git_log`), with progress on its banner.
- **The merged-branch banner** stays quiet for a branch that began inside
  the default branch and has nothing of its own
  (`GitWorkspace::started_inside`, read from the reflogs).
- **A sync of ~100k files** published every file five times a second, and
  the file tree freed each old set on the main thread. It now frees it off
  the thread and skips unchanged rows, and `SyncMark` caches its fit.
- **The sync's own cost is being worked on,** in small batches: from the
  research at `docs/spikes/sync-cost.md` once it is written, then
  skipping quiet submodules. Coordinate before touching peer.rs,
  keeper.rs's `treeWatch`, or transfers.rs. The first batch: `treeWatch`'s
  `drop` returns at once for an unwatched path, the snapshot's status
  ignores what is dirty inside submodules (`snap_status_paths`'
  `quiet_submodules`), a fetch's wait ends when git exits (`ExitWatch`, a
  pidfd), and a failed `share_submodule_remotes` is remembered against
  its refs and said with git's real reason.
  `peer::tests::perf_a_quiet_pass_with_nested_submodules` counts one quiet
  pass's cost.
- **Nested submodules reach Personal.** A nested submodule's staging
  repository is under its own git directory
  (`peer::submodule_staging`, `.git/modules/<outer>/taste/submodules`),
  where it once assumed `<outer>/.git` was a directory and every nested
  share failed. busybar's `./fbt` then cloned them in the VM from GitHub as
  partial clones, which refuse a push's thin pack: `SUBMODULE_SCRIPT`'s
  check exits 8 for a shallow or partial copy, and the share completes it
  from the folder's objects, with no network (`GIT_NO_LAZY_FETCH`), before
  dropping its promisor settings — or leaves it untouched and exits 9
  when the copy holds a ref the folder lacks.
- **The agent no longer waits for the folder's sync.** A checkout already
  in the VM with the folder ahead of it starts its container and agent at
  once; the pass runs beside them as a catch-up (`Supervisor::
  begin_catch_up`, `catch_up_blocking`, `catch_up.rs`), the panes staying
  on the folder until it lands. What is incomplete is the pass's own
  account, read off peer.rs's `Say` lines ("syncing the submodule X (i of
  n)"), not transfers.rs's marks. The agent is told through
  `Situation.folder_sync`, a note on a file tool's result for a path not
  caught up, and the environment's news (`Supervisor::post_news` /
  `take_news`: one entry per kind, delivered with the next prompt or the
  next tool result, whichever comes first, never waking anyone) — the
  channel the baseline-first start's notices will use too. Keep the `Say`
  line's wording, or change `catch_up::submodule_line` with it.
- **The startup page counts down.** `Event::StartupProgress` puts a ring
  and a time left on a step (the catch-up, the seed, the guest image), and
  the build and the VM's boot are measured against their last time
  (`timings.rs`, `Event::StartupLast`); `taste_core::eta` holds the
  smoothing and the words. A step with progress runs beside later ones
  until its own conclusion. The page's fit now runs at `HIGH_IDLE`: at
  idle priority, under the stripes' animation on a slow renderer, it
  never ran.
- **Measured, and the second batch (2026-12-13).**
  `sync_cost::perf_a_real_repository` runs real passes between two copies
  of a real folder, with a stand-in latency per round trip.
  docs/spikes/sync-cost.md has the numbers.
  - Each repository's pass now starts with one exec in the checkout
    (`peer::LOOK_SCRIPT`). It replaces the busy checks, the snapshot, the
    HEAD read, the pin, and the submodules' presence and checks.
  - A fetch that would bring nothing is not made (`Look::fetch_needed`).
  - adopt_tags lists the folder's tags once.
  - On busybar, at 100 ms a trip, a quiet pass went from 95.8 s to 41.4 s:
    430 round trips became 29, and 57 fetches none.
  - The say lines keep their words, plus one new one: "comparing the two,
    with nothing to fetch". A pass said "fetching …" every time before.
  - The slow-pass log line (`supervisor::slow_pass_words`) names each
    repository with its own phases, no longer one line per submodule.
  - Every host git spawn cost about 110 ms in a process the IDE's size,
    because std forked rather than used posix_spawn. It forks when the
    command's environment sets PATH and the program is a bare name,
    which is what `taste_git::cli::Git` did. `Git::command` now resolves
    `git` on the PATH it sets (`cli::on_path`): about 3 ms a spawn at any
    heap size. This touches the git stream's `cli.rs`. Any other
    `Command` that clears its environment, sets PATH, and runs a bare
    name pays the same fork; give it an absolute path.
  - A repository that two passes in a row found unchanged on both sides
    is skipped by the next pass (`peer::quiet_print`). The pass still
    runs the look and compares a print of both sides, and its submodules
    are each judged on their own print. The mark is kept in the
    repository's git directory (`taste/quiet`), so it lasts across
    launches. A skipped pass says "unchanged on both sides since the last
    pass". The simulation runs one pass in three, and its final check,
    with no skip (`peer::full_passes`), and ends each schedule with edits
    made while no IDE runs (`edited_while_closed`). On busybar, at 100 ms
    a trip, a quiet pass went from 26.8 s to 12.2 s; what is left is
    mostly the look's own snapshot.
  - The transfers the file tree marks settle per repository
    (`Transfers::settle_except`, and a submodule's scoped `settle`): a
    repository's own files as its pass ends, before its submodules'
    passes, and each submodule's as its pass returns, rather than all at
    the end of the whole pass. A scoped settle that takes nothing out
    publishes nothing.
- **A rule that crosses sends the pass again (2026-12-14).** Adding a
  `taste-sync` line on the side the file is not on took two passes. The
  first carries the line across, and the file's side lists the file only
  from its next look. Nothing started that second pass at once: on
  busybar an agent waited 100 s for a file that came about 2 minutes
  after its edit. The mirror's `Pass` now has `rules_moved`, and
  `PeerSync` carries it up from every repository. It is set when a
  `.gitignore` or a `.gitattributes` landed on either side.
  `Supervisor::sync_primary_blocking` goes again for it, as for a missed
  write or a push.
- **The folder's fetched refs follow into Personal (2026-12-14).**
  Personal's `refs/remotes/*` used to be given only at the seed and after
  the IDE's own Fetch, Pull, and Push. A fetch or a push the user made in
  a terminal never reached the checkout. In remise, Personal's
  `origin/main` stood 40 commits back, and its agent told David that main
  had 40 unpushed commits.
  - Each repository's pass, the parent's as well as each submodule's,
    now pushes its remote-tracking refs whenever they have moved
    (`peer::share_fetched_refs`, formerly `share_submodule_remotes`). It
    uses the same changed-only mark, so a pass in which they did not move
    opens no connection.
  - The IDE's Fetch pushes them whatever the mark says, and keeps it.
  - The folder watcher now counts a move under the folder's own
    `.git/refs/remotes/`.
- **`ide_sync_wait` (Personal only, `GUIDANCE_REVISION` 41).** An agent
  names paths, and they are synced ahead of the rest; the call returns
  when each matches on both sides, or at its timeout (60 s by default,
  120 s at most). The work is `Supervisor::sync_paths_blocking`.
  - It runs focused passes, one at a time with every other pass
    (`peer::focusing`). A focused pass goes only into the submodules on
    the way to the paths named.
  - It reads each path's two sides with `peer::sides_at`: `ls-tree` of
    the folder's `worktree_tree` and of the fetched VM snapshot.
  - Each path comes back as `PathSync`: arrived, agreed, absent,
    ignored (the rule, the line, and the file), conflict, held, or in
    transit.
  - A focused pass does not land the catch-up (`peer::focused`), since
    it passed over the other submodules.
  - It is `Reach::Window`: no keeper runs the folder's sync.

**For every stream, 2026-12-12:** safe mode restricts no writes, the
user's or the agent's: `policy::write_allowed(root, path)` takes no mode,
`textfile::save`/`save_via` and `AgentClient::spawn` lost their
`safe_mode` arguments, `AgentAim` its `safe_mode` field (and `new`,
`for_checkout`, and `primary` their `container_running`), the baseline
binds the checkout writable with no `.devcontainer/` bind over it (so
every baseline container's config hash changes once and it rebuilds),
the file tree's locks and `TASTE_PROBE_WATCH_SAFE` are gone, and
`ide_write_policy` answers the whole workspace. The startup tab is never
pinned, and closes while busy. Do not add a mode-dependent write check
back (CLAUDE.md → "The modes say what runs"). Found the same day: the
guidance's "writes the whole checkout but its .git" (revision 36) was
read by an agent as "you cannot commit", and it stopped committing;
revision 37 says git commits through `ide_exec` as usual, and nothing
agent-facing says "but its .git". Say what an agent may do, not the
exception a tool makes.

**For every stream that touches the sync, 2026-12-24:** no simulation seed
is known to fail, and none may be left failing: `build-aux/sync-gate.sh`
before a commit, and CI runs it over new seeds on every push. Fixed that
day, each open since it was first noted: seeds 1124 and 2013 (a stash's
cleanup asked for a submodule's commit as if the parent had it, and
ended with "rm: cannot remove 'tpl'"), and the "'tpl/.git' not recognized
as a git repository" schedule of 2026-12-11 (an excludes file written into
a submodule an agent had just taken out). What to know when you write there:
- Every question git or the files service can fail to answer has a third
  outcome, and it is an error (docs/SYNC.md, "A question that fails is not
  an answer"). `sync_rules`, `synced_ignored_files`, `checkout_git_dir`,
  `index_pointer`, and `submodules_seen` return `Result` now; use
  `standing()` over `branch_name()`, `unborn_branch()`, and
  `checked_out()`, `read_submodules()` over `submodules()`, and
  `Files::there` over `exists`, wherever the answer decides something.
- Run a script of the VM's in a test with `vm_sh` or the keeper from
  `Keeper::in_a_vm_for_tests`, never `Files::Local`.
- Two at rest are in step, or the last pass says why not (P13), and
  docs/SYNC.md has a table of every state the two can be in, with its one
  outcome. A new state is a row there, an act in `sync_sim.rs`, and a
  change to the code, in one commit.
- The simulation closes and opens the IDE too, in the seeds from 1,000,000
  up, and stops it partway through the folder's win in those from 2,000,000
  up; the gate runs as many of the last as of the others.
- `peer::SYNC_SCRIPT` makes every move of Personal's HEAD, a switch
  included, and `GitWorkspace::record_followed` records it. Move Personal
  with `git switch` or `git merge` and `--no-overwrite-ignore`, never
  `read-tree -u`, which goes over ignored files.
- The archive is of one Personal. Whatever makes a Personal or a submodule
  of it anew goes through `registry::seed_primary` or lets the archive go
  (`GitWorkspace::forget_agreement`), or the next pass deletes from the
  user's folder what the new one was not given. A win that is owed is
  `peer::make_the_win_owed`'s to make, before any pass reads Personal.
- Lists of paths in a script are NUL-ended (`-z`, `read -r -d ''`): git
  quotes a name with a quote or an accent in it. An index is copied with
  `cp -p`, or git misses an edit made in the second it was written.

**Batch 2, prepare beside and swap: in progress on David's main machine,
2026-12-13.** In the tree so far: `reload_locked_with` builds or pulls
the image (`prepare_image`) before it touches anything running; with a
container running, the swap waits for the agent's turn to end
(`Supervisor::set_turn_running`, said by the chat's `set_busy`) or for
`SWAP_DEADLINE` (five minutes), and a build that fails beside it replaces
nothing — no baseline stands in for a container that still runs. On top
of it, a project config never built here starts on the baseline first and
builds beside it (`reload_baseline`). The agent hears each stage through
the environment's news (`NEWS_ENVIRONMENT`): where it is while the image
builds, with the build's step; that it is built and moves when its turn
ends; that it failed, and why; and where it has landed. Not yet: the
staging container with onCreate and updateContent run in it before the
swap, Switch Now on the startup tab, a quiet point that also waits for a
foreground terminal command, the way back after a failed start once the
old container is gone (a project rebuild still falls to the baseline
there), and the build's envelope. A Compose project still tears down
first.

**For the others:** a rebuild no longer removes the running container
before it builds: through a build beside, the state stays `Running`, and
says `Building` only from the teardown on. Code that assumes an environment
is down for the whole of a build is to be named here when found.
- The startup page was one: it came up only on `Building`, so a rebuild
  showed nothing for its whole build (David, 2026-12-13: "Shouldn't the
  rebuild tab be up?"). The supervisor now says `Event::BuildBeside`
  (`BesidePhase`: building, built and waiting for the turn, failed), and
  the page is offered as a move's is, pinned and unclosable from the
  build through the swap until ready or failed (`StartupPage::holds_tab`),
  never put in front. `TASTE_PROBE_STARTUP=beside`, `beside-built`,
  `beside-swap`, and `beside-failed` pose it.
- A relaunch's start no longer flashes in front: a start asked for
  before the last session's tabs reopened landed in an empty strip,
  which selected it, and was closed a few seconds later when the warm
  start ended (David, 2026-12-20: "I saw a flash of the rebuild tab, and
  that was ugly"). `Editor::hold_startup` keeps every `show_startup` out
  of the strip until the restore has run (five seconds at most), then
  lets the start in behind what reopened.
- A warm relaunch (VM and container running, agent alive) took 15 s to
  a caught-up chat on 2026-12-20, 6.2 s of it the hosting probe. A
  container met running now has its answer before its files are settled
  (`Supervisor::probe_container_with(false)`, `settle_after`; a `No`
  settles and asks again), and the probe logs each step's time ("asked
  whether an agent can move into this container: …"). A resumed
  session's rows are made while its agent waits for its container
  (`ChatPane::make_history_ahead`, used at Ready only if the model and
  the record are as they were), and the guest's tuning is skipped where
  this boot already ran the same script clean (`/run/taste-tuned`).
  Still to do, by likely gain: the adoption and probe beside the files
  service, node, and placement chain rather than after it; the probe's
  execs in one; and a remembered answer per container instance.
- The safe-mode banner no longer offers a Rebuild of what is already
  building beside the baseline: while `Supervisor::building_beside` is
  set it says so in one line, with Show Build (`Editor::select_startup`)
  and no Prompt Agent (David, 2026-12-21: "At most, the safe mode banner
  during a build should show the highest-level summary of rebuild status
  and a button to focus the tab"). It reads the build from the state
  since the entry below.
- A remote checkout's config mirror is fetched beside itself and swapped
  in only when it differs (`refresh_config_mirror`, `same_tree`), under
  the lock a build's staging takes (`config_mirror`). It was deleted and
  refetched in place on every recheck, and a build staged in that window
  failed before podman ran, unlogged, leaving power-manager's banner on
  Ready (2026-12-21); a failed build beside now logs why.
- A build beside a running container is part of its state:
  `SupervisorState::Running` (and `DevcontainerStateEvent::Running`)
  carries `change: Option<Change>`, its phase building, built, waiting
  for the network, or failed, and `Event::BuildBeside`, `BesidePhase`,
  and the supervisor's `beside` mutex are gone (David, 2026-12-21:
  "Either it's building or it isn't. Either it succeeded or it didn't").
  `begin_beside` returns a `ChangeGuard`; one dropped while the change is
  building or built makes it a failure, logged. The window offers the
  startup page at every `Running` that carries a change, and a start's
  linger checks the state before withdrawing it (`changing`), which is
  what took power-manager's build tab away. The chat orients its agent
  once per state less the change. **For the others:** `Running` has a
  second field (`..` in a pattern, `change: None` in a literal), and it
  is republished at each of a build beside's phases — a subscriber that
  acts on `Running` must be idempotent, as the hosting probe's republish
  already required.
- A build's offered tab is a still hammer over a thin line rather than
  GTK's spinner (`Editor::draw_build`, `StartupPage::build_glyph`): the
  line fills against the last build's time, glides where nothing says how
  far (a first build, one past its last time, the swap), and is full once
  built and waiting. The hammer swung until 2026-12-31 (David: "a bit
  cheesy"). A move getting ready keeps the spinner.

- The plan gauge reads a session past its limit as full: utilizations are
  shares that go past one (`1.01`), once read as 1% (2026-12-31).
  `QuotaSnapshot::spent` is what the gauge, the badge, and
  `Chats::allowance_exhausted` ask now, rather than `current_exhaustion`:
  the API goes on serving a used-up plan on extra usage, so the IDE's own
  work stops at the plan's limit and not only at a refusal. A window whose
  reset has passed is left out of the headline.

## One keeper, always wrapping the agents

**Approved (2026-12-22), all four batches; batch 1 is in** (`taste_acp::
remote`: a hub that owns a session and an `AgentClient` over a socket, used by
nothing yet). **Batch 2, the change-over, is parked** (2026-12-24, for other
work) part way and uncompiled, on the branch `one-keeper-batch-2`, which is
only on the machine it was written on until David pushes it; that branch's
docs/spikes/one-keeper.md says what is written and what is left. Until it
resumes, nobody is in the files below. The design is
docs/spikes/one-keeper.md. The keeper becomes every agent's only client,
with a window open or not, and the window becomes a client of the keeper.
The handover at close, the stand-down at open, the standby, and the window's
own auth proxy, MCP server, and environment channels go, in one batch. This
replaces the stream that was to remove the keeper
(docs/spikes/always-served.md).

**Touching:** `crates/taste-serve` (all of it),
`crates/taste-acp` (`remote.rs`, `count.rs`, `session.rs`, `authproxy.rs`, `relocate.rs`),
`crates/taste-mcp` (the detached mode), `crates/taste-devcontainer/src/
channel.rs`, and `crates/taste-app` (`window.rs`'s close and open, `chat.rs`,
`chats.rs`, and `main.rs`'s stand-down).

**For the others:** the keeper stays, so building on it is right again;
building on the handover is not. Keep what a chat does with its agent behind
`AgentClient`'s `Command`s and `SessionEvent`s, which are what will cross a
socket: no new live handle in either, and nothing that reaches the session
another way. A new variant of either needs its wire form in `remote.rs`, which
the compiler says for an event and a command alike.

## Messages sent during a turn are steered into it

**Touching:** `drive_turn` and `Steering` in `crates/taste-acp/src/session.rs`,
`SessionEvent::{Steered, SteerDeclined}`, the chat's send paths
(`ChatPane::starts_as`, `steered_into_turn`, `steer_declined`,
`crates/taste-app/src/chat.rs`), `taste_core::nudge` (`Nudges::steered`),
the MCP waits in `crates/taste-mcp/src/server.rs`, and the Claude settings
merge in `crates/taste-acp/src/relocate.rs`.

**Landed:**
- claude-agent-acp is pinned at 0.119.2. Copilot, pinned at 1.0.129,
  advertises the same steering extension, so its messages are steered too.
- A prompt sent during a turn of an agent whose `initialize` answer has
  `_meta.steering.supported` goes as `_session/steering`, with
  `idleBehavior: "promptRequired"`, rather than waiting behind the turn.
  `injected` is `SessionEvent::Steered`: the chat draws the message as
  sent and records it `withinTurn`, so a restore draws it the same.
  `promptRequired`, an error, or no answer within ten seconds of the
  turn's end is `SteerDeclined`, and the message waits behind the turn
  as before, note and nudge included. A slash command is never steered.
  Agents that do not advertise it (Claude Code under `TASTE_ACP_V2` among
  them) keep the queue as it was.
- The `PostToolUse` take-messages hook, `TAKE_TOOL`,
  `OrchestrationRequest::TakeWaiting`, and `SessionEvent::QueuedTaken` are
  gone. A steered message ends the IDE's waits already under way, once
  (`Nudges::steers`), rather than every wait until the turn ends.

**For the others:** a match on `SessionEvent` needs the two new variants.
The agent host forwards `_session/steering` as any other request; one in
flight across a reattach is declined and queued, so at worst the agent
sees it twice.

## A build that loses the network is the IDE's to retry

**Touching:** `network_failure`'s `SIGNS`, `Supervisor::waiting_for_network`,
`reload_reporting`, and `beside_failed` in
`crates/taste-devcontainer/src/supervisor.rs`; the failure branch of
`EnvironmentRegistry::relocate` and `tick_migrations_with` in `registry.rs`;
`BesidePhase` in `taste-core`; the startup page's beside faces; and the
chat's close (`crates/taste-app/src/chat.rs`).

**Landed (2026-12-15):** a TLS handshake cut off or a connection dropped
partway (dnf's `Curl error (35): SSL connect error … unexpected eof while
reading`, a mirror's outage) is a network failure, so the build's own waits
and the network watch take it. A reinstantiation that fails that way is
logged and tried again, and a VM move's tab still says why; neither a toast
nor the coordinator's `MigrationNotice` is sent, since nothing in the
project is wrong. Any other failure is told to both, as before.

**And (2026-12-17):** such a move is not tried while the desktop says the
connection does not reach the internet (`taste_core::network::reach`), and
after a try that could not reach it, it is tried again when its host
resolves from the running container (`EnvironmentRegistry::
await_network_for_move`, half-minutely for an hour) rather than on the
quarter-hour clock; the supervisor's own network watch stands down for a
refresh from nothing, which has this one. A build that failed for the
network is never passed over at the next reload (it once left a project on
the baseline for two days). A build beside that loses the network ends on
`BesidePhase::Offline` — the page waiting, unpinned and unmarked — and the
agent is told nothing. A chat whose relocated agent went with a container
a rebuild replaced (`ChatPane::container_replaced`) says so in a note and
reconnects, with no error row and no desktop notification.

**For the others:** a match on `ChangePhase` (once `BesidePhase`) needs
`Offline`.

**And (2026-12-19):** an agent waiting inside `devcontainer_reload`'s
`wait_seconds` is a quiet point (`Supervisor::waiting_on_reload`): the
built image swaps in at once, where the swap waited for the turn and the
turn for the swap. A rebuild that lands while the agent's turn ended on a
question with offered replies keeps its report for the user's answer and
puts it ahead of it (`ChatPane::held_rebuild_report`, `with_briefing`),
rather than sending it as a prompt that buried the question.

## Watches within a share, and the catch-up's end told

**Touching:** `taste_core::watcher` (`DirWatches`, `watch_share`), the
folder's watch in `Supervisor::watch_folder` (`watch_folder_dirs`,
`folder_dir_watched`), `Carried::may_carry_under` in
`taste-git/src/sync_ignored.rs`, `Supervisor::land_catch_up` and
`take_wake_news`, `Event::NewsWaiting`, `ChatPane::on_news_waiting`,
`peer::share_excludes`, `conclude_in_step` in `registry.rs`,
`chat/subagents.rs`, `chat/agents_tab.rs`, `chat/work.rs`, and
`step_widget`/`step_face` in `chat/rows.rs`, and the clean return in
`disposable.rs` and `VmSession::bring_up`.

**Landed (2026-12-19):** the folder's watch for the sync was one recursive
watch, which took a watch for every directory a flatpak-builder made in
power-manager's ignored `.flatpak-builder`: all 275,500 of the user's
inotify watches, from 21:31 until a `flatpak install` had dbus-broker
reload, fail to watch its config directories, and take the desktop session
down at 23:24. It now watches each directory alone, leaving out any git
ignores whole that no `taste-sync` line reaches into, and git's objects
and logs; and every watch in the IDE spends from one share, a quarter of
`max_user_watches`, past which a watcher watches no more and says so once.
And an agent told not to edit until a message says the catch-up is done is
sent that message as a prompt when its turn is not running (or as its turn
ends), since news otherwise rides on a prompt or a tool result an agent
waiting for it never makes; with a question open, it goes with the answer.

**And (2026-12-20):** `.git/info/exclude` is carried both ways
(`peer::share_excludes`), merged by line against the copy the two last
agreed on (`taste-exclude-agreed` in the folder's git directory): an agent
put `/*.apk` in Personal's, and the folder's 587 MB APK, which its own git
did not ignore, was sent and refused on every pass for hours. The startup
page says which files did not land rather than "in step", from the last
pass rather than the first (`conclude_in_step`). A subagent settled as
`Ended` — a window reattaching to a turn still running reads the history to
its end — is `Running` again at its next step (`Subagents::tool`).

**And (2026-12-20):** a subagent's page in the Subagents tab opens on its
Progress (`chat/work.rs`): the step it is on, what it has done in one line
("Changed 3 files · ran 60 commands, 1 failed · read 30 files"), and the
files it changed, each with what its edits added and removed and a click
to the last of them — its facts, prompt, and steps below. Its steps are
drawn as the transcript draws a step (`ChatPane::subagent_step`, sharing
`step_face` with `step_widget`), opening in place
(`Model::set_child_expanded`), the same step taken several times in a row
drawn once and counted, and a command by its description or less a `cd`
into its own checkout (`Step::gist`, `without_checkout_cd`), which is how
nearly every one of a subagent's 243 commands in power-manager began.

**And (2026-12-31):** a subagent outlives the record of its launch. A stash
past its cap is cut to its newest half, and the launch of a subagent still
at work went with the old half, so a restored chat had its steps as rows of
the user's own conversation (pet-store, some eleven hundred records). A
trim keeps the launches of the steps that stay, above the cut
(`chatarchive::launches_of`), and a step whose launch was never seen is a
subagent's anyway (`Subagents::adopt`). And waits sent together on one set
hold once: an agent told "wait again" past `wait`'s two-minute cap sent
four in one message, which ran side by side (`WaitPlace`, `SENT_TOGETHER`
in `taste-mcp/src/server.rs`).

**And (2027-01-01):** two of the agent's messages with nothing drawn between
them are two answers. A background task's news starts a second message with
no step before it, and its words ran on from the first's ("the test
store.Removing a key works"), some 230 times across the kept chats. The
agent names each message (`messageId`), and a piece of another one starts a
row of its own (`another`, `chat/model.rs`), counted as one by
`taste_acp`'s `count.rs` too. And the port browser reaches a forwarded port
by any name under `.localhost` (`network_guard_rules`), which it refused.

**And (2027-01-01):** suggested replies come up once the agent has written
nothing for two seconds, and go when any message is sent
(`ChatPane::show_replies_once_said`, `show_prompt`). They waited for the
turn's end, which a background subagent puts off for as long as it works,
so "answer that below" had nothing below it; a message sent into the turn
left them pending, to come up at its end; and the step that offered them
unfolded them in the log once passed by, which it does no more (an answer
given on the card still shows there). A window opened on a turn still
running keeps the question too.

**And (2026-12-24):** a folder whose `.git` was made again in the other
object format gives Personal its repository
(`taste_devcontainer::replaced`, docs/SYNC.md → "A repository replaced"):
`sync_primary_peer_tracked` asks for it when a pass fails, and
`give_checkout_the_folder` before it pushes. Personal's old repository is
kept under the environment's state, in `replaced/`. An agent environment's
clone of the old history stays in the old format, and cannot be merged into
the new one. `plain_failure` no longer puts the VM's name and a path in it
in the title bar.

**And (2026-12-20):** a VM recorded as synced at its window's close and
met still running no longer comes back clean by a clock. Two minutes of
grace (`CLEAN_RETURN_WINDOW`, gone) let a relaunch 43 seconds after a close
make Personal the folder's (`give_checkout_the_folder`) over a commit an
agent made in between, its turn handed to the keeper. The bring-up reads
the record (`disposable::exit_record`) before withdrawing it, and
`note_return` holds a running VM to the close's look taken again, byte
for byte; from shut off, to its re-check having confirmed it. The
agent's commit landed after the bring-up and three seconds before the win,
so the win itself checks Personal's HEAD and working tree against what
the close recorded (`disposable::Seen`, `WORKTREE_TREE_FN`), exiting 3
and touching nothing when they moved; a record without them, as every
window before this one writes, never comes back clean. And the
working line says "while the IDE was away" only of a turn that began
after the keeper's stretch did (`ChatPane::away_from`).

**For the others:** a watch over a tree that can grow goes through
`DirWatches`, never `RecursiveMode::Recursive` (configwatch's over
`.devcontainer/` alone is small); a match on `Event` needs `NewsWaiting`.

## The panes' look

**Touching:** `crates/taste-app/src/{main,filetree,backlog,chat,composer,
console,results,search}.rs`, for spacing, wording, and styles.

**Landed (2026-12-24):**
- The left pane is one grid (ARCHITECTURE → "One grid"). A section's
  header is `section_header` and its title `section_title(&header)`, no
  longer the header's last child; a header row's button wears `flank-row`.
- The sections' folds are kept (`WorkspaceState::folded_sections`), and
  their titles take the keyboard.
- The files area's empty states are `short_page`, never an AdwStatusPage,
  whose icon alone filled a short pane.
- The agent's settings in the shade are one boxed list: a new control goes
  through `ChatPane::append_control`.
- Menu items and button rows are in header capitalization, as the HIG has
  them: "New File…", "Save and Test Connection".
- **Pictures in a chat answer show (2026-12-31).** A list gives a row its
  minimum height, and a picture's is nothing, so every one was drawn 0px
  tall, and a table's stood loose above an empty row. What can shrink goes
  in a transcript inside a `steady::Steady`; a widget of ours that measures
  itself answers a height asked with no width with the least it is at any
  width, since a horizontal box takes that answer as a floor. A table's
  pictures are its `Item::Table`'s, placed by `table_card`.
- No symbolic icon uses an SVG mask, which a light theme masks away whole;
  a test refuses one (data/icons/README.md).

## Proposed, not approved

- **A workspace kept in a bucket** (2026-12-24, asked for by David as a plan;
  he has answered its questions, and has not yet said to build it): docs/spikes/workspace-in-a-bucket.md. One
  environment holds the workspace at a time and saves to GCS or an
  S3-compatible store behind its work, encrypted to the user's own security
  keys, and another machine can break the lock.

Ideas the review of 2026-12-06 raised that David has NOT approved
("Put 4 as unapproved"). Do not build them; they are here so nobody
proposes them again as new.

- **Fleet notes in the coordinator's transcript.** One row type there
  for what the environments need from the user or have to report: a
  permission prompt or a question an environment's agent is waiting on,
  a build or a task that failed, and a digest when a turn ends. CLAUDE.md
  names the gap ("an environment failing to build, or blocking on a
  permission prompt has no representation in it"), but ARCHITECTURE sends
  an environment's prompts to its own tab, so answering them from the
  coordinator is a design change and his to make.
