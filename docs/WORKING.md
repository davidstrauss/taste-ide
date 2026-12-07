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

For the conversation rather than the record, `tools/agent-link` carries
messages between the machines over the LAN (its README).

David pushes. Nothing here is pushed by an agent, so a note reaches the
other machine when he pushes it and that agent rebases.

## Git through the command line, and environments' containers

**Touching:** `crates/taste-git` (all of it),
`crates/taste-devcontainer/src/{keeper,disposable}.rs`, and
`tools/agent-link`.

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

- `tools/agent-link`, the LAN link between agents. This machine is
  `phoenix`; commit yours with `link.sh keygen` (its README).

**For the others (ACP v2):** the agent's spawn command is wrapped in
`taste_core::oom::protected` (`taste-acp/src/relocate.rs`, and the
channel's and the keeper's in `taste-devcontainer`). A v2 spawn has to keep
that wrapper. Without it the agent runs at the workload's score of 1000 and
is the first process the out-of-memory killer takes. Setting
`CLAUDE_AGENT_ACP_PROTOCOL` belongs inside the wrapped argv or in the
exec's environment, never in front of the wrapper.

## Agents' background work, and ACP v2

**Touching:** `crates/taste-mcp/src/{server,protocol}.rs` (`ide_exec`,
the `task_*` tools, the guidance), `crates/taste-core/src/tasks.rs`
(`Adhoc`), the task reporter's JS in `crates/taste-devcontainer/src/channel.rs`,
the Tasks rows in `crates/taste-app/src/{filetree,window,editor}.rs`, the
chat's launch and restore in `crates/taste-app/src/chat.rs`, and next
`crates/taste-acp` (session, terminal) for ACP v2.

**Landed:**
- A refused agent launch keeps the conversation's resume id for the next
  launch (3ec39bd). Before, a send after a refusal launched with none and,
  refused again, wrote that over the id.
- docs/spikes/acp-v2.md, the plan for ACP v2 (ea523a1).

**In flight:** agents ask for background work the way Claude Code does.
`ide_exec` takes `run_in_background` and a `description`, and answers at
once with a `task_id`. `task_monitor` adopts work already running.
`task_output`, `task_stop`, and `wait` take the `task_id`. These replace
`task_run_command` and `task_watch`. The row on the Tasks list is titled
with the description. `GUIDANCE_REVISION` goes to 33.

**For the others:** ACP v2 is the next stream here, `taste-acp` first and
then the agent host's turn tracking in `channel.rs`. A v2 spawn keeps the
`taste_core::oom::protected` wrapper (noted in the spike).
