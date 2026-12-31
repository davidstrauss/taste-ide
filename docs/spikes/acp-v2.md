# Spike: ACP v2

David, 2026-12-06, after weighing how agents get background work onto the
Tasks pane: "Let's pick up ACPv2." This note says what v2 is as of today,
what it buys the IDE, what in the IDE speaks v1 and so has to change, and
the order to build it in. Phases 1 and 2 are built, behind a switch that is
off (`TASTE_ACP_V2=1`); "As built" says how.

## Where v2 stands

- **The adapter calls it Preview.** The pinned Claude Code adapter
  (`@agentclientprotocol/claude-agent-acp` 0.119.2) speaks both, chosen by
  `CLAUDE_AGENT_ACP_PROTOCOL=v1|v2|auto`; its README marks v2 as Preview,
  not frozen.
- **The Rust schema calls it an unstable draft.** It is behind the
  `unstable_protocol_v2` feature, which exists in the crate the IDE pins
  (`agent-client-protocol` 5.7, schema 1.23, since 2026-12-10) and is not
  turned on. The v1 client is `Client.v1()`, its connection
  `v1::ConnectionTo`; with the feature on, `ProtocolVersion::LATEST` goes
  away, `Client.v2()` gives a `v2::ConnectionTo`, and `send_initialize`
  answers `v2::InitializeOutcome::{Initialized, LowerVersion}`.
- **One connection speaks one version.** Falling back from v2 to v1 means
  closing the connection and opening a v1 client. The process can stay.
- **No other agent the IDE ships is known to speak it.** Gemini
  (`@google/gemini-cli` 0.74.1) and Copilot (`@github/copilot` 1.0.129)
  show no sign of v2. The IDE speaks both versions for as long as that
  holds, and v1 is not legacy.

Because the draft can still change, the adapter and the crate are pinned
together and moved together. A v2 message the crate does not parse is
logged and dropped, never fatal.

## What v2 buys the IDE

**Background work the agent started, listed by the agent.** A
`state_update` carries `background`, a list of
`{type: terminal | tool_call | subagent}` that replaces the one before it.
Each item says whether it can be cancelled (`capabilities.cancel`), and
`tool_call/cancel` and `terminal/cancel` cancel it. `session/cancel` ends
the turn and leaves background work running. This is what Claude Code's
`run_in_background` Bash and its Monitor already are. Under v1 the IDE
sees none of it, and its own `ide_exec` `run_in_background` and
`task_monitor` exist to put such work on the Tasks pane by another road.

**Output from background terminals.** `terminal_update` (an output
snapshot, base64, with the exit status) and `terminal_output_chunk`
replace the v1 terminal `_meta` (`terminal_output`) the IDE reads today.
The adapter's `BackgroundOutputTail` reads a background command's output
file every 500 ms and sends it this way. Under v1 nothing about a
background command's output is sent at all.

**A turn's end as state, not as a reply.** `session/prompt` answers at
once with a `messageId` and takes an `idempotencyKey`. The turn ends when a
`state_update` says `state: "idle"` with its `stopReason`. Other states
are `running`, `requires_action`, and `unknown`. A send that is retried
after a reconnect carries the same key, so it cannot become two turns.

**Resume that replays, then says where it is.** `session/resume` with
`replayFrom: {type: "start"}` sends the history, then `replay_complete`,
then a `state_update` snapshot (background list included), then its reply.
v2 has no `session/load`.

**Smaller things.** `tool_call_update` is an upsert, and there is no
separate `tool_call`. Modes are config options (`config_option_update`).
Permission requests name a `subject` instead of embedding a tool call.
Subagents get `subagent_update`. Compaction gets `compaction_update` and
`compaction_summary_chunk`. `notice`, `session_info_update`, and
`usage_update` are their own variants. `session/close`, `session/list`,
and `session/delete` are methods.

**What v2 does not have.** `fs/*` and client-side `terminal/create` are
not in v2's method list. The IDE's buffer-aware reads (`fs/read_text_file`)
and IDE-applied writes are v1 methods today. Under v2 they would have to
reach the agent another way, most likely as MCP tools the IDE already
serves. That is a design question for phase 4, not an obstacle to phase 1.

## What in the IDE speaks v1

Every one of these has to understand v2, or be given v1 by a translation in
front of it:

- **`taste-acp`:** `session.rs` (the imports, `initialize`, the client
  capabilities, load and resume, the `CreateTerminalRequest` handler) and
  `terminal.rs`, the whole file.
- **The agent host in the container** (`channel.rs`, the JS). It replays
  the client's `initialize`, keeps each session's modes and config, and
  tracks a turn by its `session/prompt` and that request's reply. Under v2
  the reply comes at once, so the host's idea of a running turn has to come
  from `state_update`.
- **`hosted.rs`,** the IDE's side of the host's journal. It waits on
  `session/prompt` for a turn's end and makes `user_message_chunk`s for the
  prompts it replays.
- **The keeper** (`taste-serve`'s `keep.rs` and `permission.rs`). It uses
  the v1 schema types for permission requests.
- **The chat:** `chat/model.rs` (the `SessionUpdate` matches and the
  terminal `_meta`), `chat.rs` (three groups of matches), and
  `chat/agents_tab.rs`.
- **The record format.** A chat's record stores v1 `SessionUpdate` JSON
  (`chatarchive.rs`), and replay draws from it. Records already written
  stay v1 and must still draw.
- **`tests/fake_agent.py`,** which speaks v1.

## The approach: translate at the boundary first

Two ways to take v2 in:

1. **Teach every consumer both versions.** The chat model, the record, the
   host, and the keeper each match v1 and v2. That is two matches per
   place, which drift apart.
2. **Translate v2 to v1 in `taste-acp`, plus events for what v1 has no
   word for.** Messages, thoughts, tool calls (an upsert becomes a
   `tool_call` the first time and a `tool_call_update` after), plans, and
   usage become the v1 updates the chat already draws and the record
   already stores. What v1 cannot say (the background list, the turn's
   state, terminal output, subagents, notices) becomes the IDE's own
   events, recorded under their own keys the way `tasteNote` is.

**Recommended: 2.** It keeps the record format and the chat model as they
are, so old conversations draw unchanged, and it puts the v2 work in one
place. It loses whatever v2 says that v1 cannot hold. Where that loss turns
out to matter, the IDE's event grows.

**Built: 2, in the agent host rather than in `taste-acp`.** Everything
that reads an agent's messages sits after the host: its own journal and
turn tracking, the IDE's `hosted.rs`, the chat, the record, and the keeper.
Translating in `taste-acp` would leave the host and the keeper to learn v2
for themselves. Translating in the host, before the journal, means none of
them does, and the record cannot split, because the host is the only
writer of what they read.

## As built

- **The switch.** `TASTE_ACP_V2=1` in the IDE's environment makes the
  hosted start of Claude Code carry `CLAUDE_AGENT_ACP_PROTOCOL=v2`
  (`taste_acp::relocate::hosted_agent_start`). It is an environment
  variable of the exec, inside the `taste_core::oom::protected` wrapper.
  The variable changes the start's fingerprint, so turning the switch on or
  off restarts the agent once, and its conversation comes back by load.
- **The bridge.** The host starts an agent whose environment says
  `CLAUDE_AGENT_ACP_PROTOCOL=v2` with a bridge between them
  (`crates/taste-devcontainer/src/acp2.js`, carried in the host's program).
  `down` turns what a v1 client sends into v2: `initialize` asks for v2,
  `authenticate` becomes `auth/login`, `session/load` becomes
  `session/resume` from the start, a prompt gets an `idempotencyKey`, a
  mode is set through the mode option, and a stdio MCP server gets
  `type: "stdio"` and an absolute command, found on the agent's `PATH`.
  `up` turns what the agent sends into v1: whole messages become chunks,
  the `tool_call_update` upsert becomes `tool_call` the first time and
  `tool_call_update` after with its `_meta` patches merged, a git patch
  becomes the v1 diff's before and after text, terminal snapshots and
  chunks become `_meta.terminal_output` and `terminal_exit` on the tool call
  that owns the terminal (held until one names it, since the adapter sends
  the terminal first), plans, commands, and config options take their v1
  names, compaction becomes the "Compact conversation" step, and a
  permission's `subject` becomes its `toolCall`.
- **A turn's end.** The prompt's immediate reply is swallowed, and the
  `state_update` `idle` becomes the v1 answer, `{stopReason, usage,
  _meta}`, by the prompt's own id. The host's turn tracking, `hosted.rs`,
  and the keeper wait on that answer as they always have.
- **An agent that answers v1.** If `initialize` comes back with any version
  but 2, the bridge turns itself off and passes everything through.
- **The host's protocol** went to 6, so every running host is replaced once
  its turn ends, with or without the switch.
- **Tests.** `acp2_test.js` holds each mapping (`the_v2_bridge_translates_
  both_ways` runs it), and `an_agent_on_v2_is_heard_in_v1` lives a session
  through the host against `tests/fixtures/fake-acp2-agent.js`, a v2-only
  agent: initialize, a session with an MCP server, a turn, a detach and
  reattach mid-turn, a mode, and a load that replays.

**Checked against the pinned adapter (0.115.0), 2026-12-06,** with no
credential, so up to a turn's start: the adapter run on v1, and on v2
behind the bridge, the same requests sent to each, and what came back
compared. `initialize`, `session/new`, `session/set_mode`,
`session/set_config_option`, `session/resume`, `session/load`, and a prompt
the adapter refuses ("Authentication required", the same JSON-RPC error on
both) come out the same, but for three differences, each deliberate:

- v2 says each prompt back as a `user_message` as its turn takes it, and v1
  does not. The bridge drops the echo of a prompt still waiting on its
  turn, since the host has the prompt already; what a load replays goes
  through.
- Fast mode and Ultracode are booleans on v2 and off/on selects on v1. They
  pass as booleans, which the IDE draws as switches.
- `initialize` advertises only what the bridge translates: load, resume,
  and the prompt and MCP capabilities. The session methods v1 also lists
  (close, list, fork, delete, title) and prompt queueing are left out. The
  IDE uses none of them.

A turn that runs tools has not been lived on v2 against the adapter, since
that needs a model behind it.

**A turn lived on v2, 2026-12-06,** on the project's own credential, Haiku,
in a scratch container: a todo list, a command, a file written and edited,
and a command in the background waited for, once on v1 and once on v2
behind the bridge. The two streams the IDE would have read match, call for
call, in titles, kinds, statuses, tool names, terminals, diffs, and the
turn's end, but for two things:

- **v2 streams a background command's output.** v1 sends a background
  Bash's output once, at the end, if at all. v2's adapter tails it and
  sends each line as it comes, which the bridge passes on as
  `terminal_output`, so the step fills in while the command runs.
- **`_meta.claudeCode.toolResponse` is cut to two markers** (`status`,
  `isAsync`; the adapter's `toolResponseMarkers`) for a client that keeps a
  call's `_meta`, which a v2 client does. The Subagents tab read a
  subagent's model, duration, tokens, tool uses, and handback report from
  the full response; see "Subagents" below for what v2 gives instead.

**Subagents.** That first comparison had none, and v2 differs most there:
the adapter runs every subagent as a session of its own, whether or not
the client declares `capabilities.subagents` (checked both ways, live).
The parent is told with `subagent_update` (the child's session id, its
title, its type as `description`, its `state`), the prompt goes as a
`session_message` from the parent's session to the child's, whose
`messageId` is the launching call's id, and the launching `Agent` call is
never shown. The subagent's own calls, terminals, prose, model (a
`config_option_update`), and state are on its session; its end is a
`subagent_update` with `state: idle` and a `stopReason` (`end_turn`,
`cancelled`, `error` with the error's text); a foreground one's answer
comes as a `session_message` to the parent, `<launch>:reply`, and a
handback as another. A background one is listed in the parent's
`state_update` `background` as `{type: "subagent", sessionId}`. Before the
bridge read any of it, a subagent under v2 was invisible: no launch row,
and its calls sent under a session the IDE does not know.

The bridge turns it back into v1's one session (`acp2.js`, "subagents"):
the prompt becomes the launching tool call (`Agent`, titled by its
description, kind `think`, as v1's), the subagent's calls and terminals go
to the root session with `parentToolUseId` stamped on every update (v2
gives it only on the first), its requests are the root session's, a Stop
of its command goes to its own session, and a background listing
completes the launch as v1's completes at once. What v2 alone says rides
on the launch as `_meta.tasteSubagent`
(`taste_core::agent_host::SUBAGENT_META`): the model, the state and stop
reason, the error, a handback, and the subagent's last message, which is
what its launcher was given. `chat/subagents.rs` reads it: a background
subagent's end, which v1's own updates never say, now is. (Since
2026-12-30 v1 has it too, from the SDK messages the session asks for,
`taste_acp`'s `tasks.rs`, in the same `tasteSubagent`. The pinned adapter
sends those on v1 alone, so under v2 they are not asked for; its pull
request 1917 would send them there, with the tokens and the duration v2
lacks.) A replay (`session/resume`
from the start) sends the same, so a loaded conversation draws its
subagents and their calls, which v1's replay never did, though not which
ran in the background. v2 reports no tokens, duration, or tool-use count
for a subagent in any form (the adapter strips `<usage>` from what it
shows, and parsing what the model reads is not an interface), so under v2
the tab has none. Checked live: a foreground and a background subagent,
and the same conversation loaded by a fresh adapter.

**Stop, for a command in the background.** A v2 `terminal_update` with
`capabilities.cancel`, which the adapter gives a command while it runs in
the background, becomes `tasteTerminalCancel` on the call that owns the
terminal (`taste_core::agent_host::TERMINAL_CANCEL_META`). The IDE's
`AgentOwnedTerminals` gives that terminal's roster row a control, and the
chat's step for the call wears Stop, found by the call's id, although the
call itself finished when the command went to the background. A Stop sends
`_taste/terminal_cancel` (`TERMINAL_CANCEL`), which the bridge sends on as
`terminal/cancel`; the command's end comes back as `terminal_exit`, and the
Stop goes. Checked against the adapter: a background `sleep 120` was
stopped this way, and its exit reported. `TASTE_PROBE_CHAT=background`
poses the step. This replaces phase 3's plan of Tasks rows: the step is
where the command and its output already are, and a row on the Tasks pane
would show the same command twice.

**What is lost under v2, for now.** Compaction steps lose the tokens freed
and the trigger, which the adapter sends only to its own clients. A
subagent's tokens, duration, and tool-use count are not sent (above).
`notice` and the `background` list are not passed on (the list is kept by
the bridge; a background command's Stop comes from its terminal's own
`capabilities.cancel` instead, and a background subagent from its entry).
A subagent's prose is not sent, as v1 never sent it. A turn the agent
starts with no prompt waiting, which v1 has no word for, is not tracked as
a turn: a background subagent's end can start one, whose messages reach
the chat with no turn around them.

Before the switch goes on by default, the plan asked for two checks, and
both are done: a turn that runs tools, lived on v2 with a credential
(above), and a conversation begun on v1 and resumed on v2 (2026-12-06: a
v1 turn that ran a command, then a fresh adapter on v2 behind the bridge
loading it, the history replayed as v1, and a v2 turn that remembered what
the command printed).

## Phases

1. **The connection.** Upgrade the crate (to 5.x if it builds cleanly,
   else turn on `unstable_protocol_v2` in 3.6). Claude Code is spawned with
   `CLAUDE_AGENT_ACP_PROTOCOL=v2`, and `initialize` asks for v2. Any other
   agent, or a `LowerVersion` or `-32022` answer, gets v1 on a new
   connection. The spawn keeps the `taste_core::oom::protected` wrapper
   (`taste-acp/src/relocate.rs`, and the channel's and the keeper's in
   `taste-devcontainer`). Without it the agent runs at the workload's score
   of 1000 and is the first process the out-of-memory killer takes, so
   `CLAUDE_AGENT_ACP_PROTOCOL` goes inside the wrapped argv or in the exec's
   environment, never in front of the wrapper. The stdio
   MCP server the IDE hands the agent gets an absolute `command`, which v2
   requires. Steering (`_session/steering`) is v1-only, and on v1 the IDE
   uses it: a message sent during a turn of an agent that advertises it
   goes into that turn (`taste_acp::session`, `drive_turn`), and only an
   agent that does not queues it and is nudged. Under v2, `session/prompt`
   sent to a busy session steers natively, so this connection would have
   no queue of its own for Claude Code.
2. **The agent host and the keeper.** The host's turn tracking reads
   `state_update`. Its cached `initialize` is replayed with the version it
   was made with, and an attach that asks for the other version gets a new
   connection to the agent. `hosted.rs` waits on `idle`, not on the reply.
   The keeper's permission handling reads a v2 `subject`. A send carries an
   `idempotencyKey`.
3. **Background work on the Tasks pane.** Each item in a `state_update`'s
   `background` becomes a Tasks pane row, like the ad hoc rows. Its title is
   the item's description, its Stop is `tool_call/cancel` or
   `terminal/cancel` when `capabilities.cancel` allows it, and its output tab
   draws `terminal_update` and `terminal_output_chunk`. For Claude Code on
   v2, the IDE's own `ide_exec` `run_in_background` then duplicates the
   adapter's `run_in_background`, and per the house rule it comes out of
   that agent's tool list. It stays for v1 agents. `task_monitor` stays for
   every agent, because adopting work the agent did not start (a process
   already running, a log someone else writes) is something no agent's own
   interface does.
4. **Resume, close, and the file methods.** `session/resume` with replay
   replaces `session/load`, and the snapshot after `replay_complete` puts
   the background rows back. `session/close` ends a session on purpose.
   Decide how buffer-aware reads and IDE-applied writes reach a v2 agent.
   Until then, a v2 agent reads and writes the checkout directly, which in a
   container is what it does anyway.
5. **What v2 adds for the chat.** Subagents from `subagent_update` in the
   Subagents tab, compaction from `compaction_update`, and `notice` as a
   note, each replacing what the IDE now reads out of v1 `_meta`.

Each phase ships on its own and keeps v1 working. A fake v2 agent beside
`fake_agent.py` comes in phase 1, so the tests drive both versions.

## Risks

- **The draft moves.** A schema change breaks parsing. Pinning the crate
  and the adapter together, and dropping what does not parse, keeps it to
  missing rows rather than a dead chat.
- **The record splits.** If phase 1's translation is skipped somewhere and
  raw v2 lands in a record, replay has two formats to read forever. The
  translation is the only writer.
- **Continuity across the switch.** A conversation begun on v1 and resumed
  on v2 must come back. The session id is the adapter's either way, and
  `session/resume` on v2 is asked for it. This gets a test before phase 1
  ships, because losing conversations is the failure the continuity work
  exists to prevent.
