# Design: agents hold their credential, and a proxy in the VM stands in for the window

**Superseded, 2026-12-22, by [one-keeper.md](one-keeper.md):** the keeper
stays, and wraps the agents all the time, with a window or without, and the
credential stays in it. What this says of removing the keeper, of agents
holding their credential (batch 2), and of Claude Code's Remote Control (batch
6) is not to be built; a phone reaches the keeper over Tailscale instead.

**Status: approved, 2026-12-13** (docs/ROADMAP.md → "Agents hold their
project's credential, and outlive the window"). This is the plan of record.
What the approval did not settle is under "Open questions", each with a
recommendation; the batches that depend on one say which.

David, 2026-12-13, first of the close: "I notice there's a switch to a
placeholder IDE thing in the VM that takes a while on shutdown. I'd prefer
to just proxy everything and have it handle IDE inaccessibility as
necessary (often, by being a surrogate provider and logging the
activity)." Then, of where that proxy lives: "No, I didn't say to own
everything. Credentials shouldn't be in the VM." And then, of the
credential itself: "I mostly want long-running stuff to keep going and
survive an IDE detach/reattach. However, I think we should consider just
giving agents their credentials: Claude Code is already super sandboxed
for its creds (basically billing only); I want Claude Code remote to
work." The last is what he approved.

## In one paragraph

Every Claude Code agent holds its project's own credential and reaches
Anthropic itself, so a model call needs nothing on the host. Every agent
talks, all the time, to one proxy beside it in its container — the agent
host that already runs it (`taste_core::agent_host`, `channel.rs`'s
`HOST`) — for everything it gets from the IDE: MCP tools, file reads and
writes, terminals, permissions, and questions. While a window is attached,
the host forwards what needs the window and answers what lives in the
container itself; while none is, it answers as a surrogate wherever it
can, holds and then declines what needs a person, refuses what needs the
host, and logs all of it in the container, numbered, for the window to
read on its return. Closing a window ends its attachments and nothing
else; opening one attaches. There is no keeper, no handover, no
stand-down, no drain, and no second auth proxy sharing a placeholder file.
Terminals and `ide_exec` builds move under the host too, so long-running
work survives the window going and coming back, which is what David most
wants from this.

## What it replaces, and what that costs today

The keeper (docs/spikes/agent-continuity.md, phase 5) is a second
host-side client: a transient user unit, `taste-keep`, running the IDE's
own binary with its own auth proxy, MCP server, and channel attachments.
A closing window starts it (or finds the standby), lets the folder's lock
go, and waits for it to say "serving"; a returning window asks it to stand
down, waits for the lock, and later waits for it to be gone before
applying its queue. The app logs' `close:` lines show what the close pays
(`~/.local/state/taste-ide/logs/app-*.log`, 2026-12-12 to 2026-12-14):

| Handover | Mark | Whole close |
| -: | -: | -: |
| 1408 ms | 305 ms | 1729 ms |
| 1621 ms | 361 ms | 2000 ms |
| 4309 ms | 1267 ms | 5615 ms |
| 4682 ms | 1547 ms | 6319 ms |
| 7497 ms | 30007 ms | 37622 ms |
| 20201 ms | 30026 ms | 50264 ms |
| 20025 ms | 30018 ms | 70733 ms |

The handover's 20 s is `keeper::hand_over`'s bound running out waiting for
the keeper's hello. The mark is `disposable::record_exit_sync`, the record
that each VM was synced at exit: its step's outer 30 s bound, not one VM's
20 s (`MARK_TIMEOUT`), is what fired, so the time went into listing the
VMs or around the looks rather than into one slow VM. Every close whose
handover took 7.5 s or more had its mark hit 30 s; every one under 4.7 s
had a mark under 1.6 s. The likeliest common cause is the keeper's own
start contending for the same VMs and the same user systemd at the same
moment (its `attach_running`, its files-service connections, and its
guest marks over ssh); batch 1 measures that rather than assuming it.

The open pays too: `open_workspace` runs `keeper::stand_down`, up to 15 s,
before it builds the window, and `apply_kept` waits up to eleven minutes
for every keeper from before to be gone. And two auth proxies over one
`placeholders.json` lost a running agent's placeholder on 2026-12-13
(fixed on main, but the class of bug is the two writers).

## The credential

### Which kinds a project can have, what each reaches, and how it is revoked

A project is provisioned with `anthropic.json` in its own state directory
(`taste_authproxy::credentials`), holding one of the two credentials
Anthropic documents for a program to be given. Remote Control needs a
third, which only a sign-in made inside the agent's own home can produce.

| Kind | How the agent gets it | What it reaches if it leaves the VM | How the user revokes it |
| - | - | - | - |
| **Console API key** (`x-api-key`) | `ANTHROPIC_API_KEY` in the agent's start | The Claude API in the key's Console workspace, billed to its organization: Messages and the rest of that workspace's API. Not only billing: "Any API key with access to a workspace can access any files uploaded to that workspace" (Files API docs), so a key in a shared workspace lets its holder list, delete, and have the model read every file anyone uploaded there, and use its batches and other workspace resources. Not the Admin API, which needs an admin key. | Disable or delete the key in the Console (platform.claude.com, API keys). Immediate, and it touches nothing else. |
| **`claude setup-token` token** (OAuth, one year) | `CLAUDE_CODE_OAUTH_TOKEN` in the agent's start | Inference on the user's subscription: its five-hour and weekly windows, and usage credits if the account has them on. "It can't establish Remote Control sessions or fetch claude.ai connectors" (authentication docs), which is what makes "basically billing only" true of this kind. Good for a year. | The docs describe a revoked token as one whose user "signed out everywhere or an admin removed access"; I found no documented way to revoke one token alone. It expires at its year. |
| **A claude.ai login made with `/login`** (full scope, refreshed) | Claude Code's own store in the agent's home volume, written by Claude Code during a sign-in the user does in that environment | Everything Claude Code can do as that account: inference, Remote Control sessions under the account, the account's **claude.ai connectors** (whatever services the user connected there), and `/schedule`. This is well beyond billing. | `/logout` in that agent's home; signing out everywhere on claude.ai. A copied login breaks refresh ("run `/login` on each machine and don't copy it again"), so each home has its own. |

What "Claude Code is already super sandboxed for its creds (basically
billing only)" holds for, then: the setup-token kind, exactly. An API key
is billing plus its workspace's resources, which a **dedicated Console
workspace** for the project (with a spend limit on it) brings back down to
billing; and a full login is the account. The settings shade's credential
row says so where each is provisioned (open question 5).

### Claude Code remote

From Claude Code's documented surfaces (code.claude.com/docs/en/
remote-control and authentication), Remote Control needs:

- **A full-scope claude.ai login.** "API keys are not supported", and a
  `setup-token` token is refused: "Remote Control requires a full-scope
  login token … Remove `CLAUDE_CODE_OAUTH_TOKEN` … run `claude auth
  login`". So neither kind `anthropic.json` holds can turn it on.
- **Anthropic reached directly.** It is unavailable when
  `ANTHROPIC_BASE_URL` points "at a host other than `api.anthropic.com`,
  such as an LLM gateway or proxy", which is what the auth proxy is.
- **Feature flags on.** `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` and
  `CLAUDE_CODE_DISABLE_FEATURE_FLAGS` turn it off.
- **A plan that has it**: Pro, Max, Ultra, Team, or Enterprise (and on Team
  and Enterprise an Owner's toggle).
- **Credential precedence that lands on the login.** `ANTHROPIC_API_KEY`
  and `CLAUDE_CODE_OAUTH_TOKEN` both outrank a `/login` credential, so an
  agent meant for Remote Control is started with neither.

docs/spikes/remote.md found the pinned adapter (0.116.0) handles
`/remote-control` (its `remote-control.js`) and, on ACP v2, connects at
startup when Claude Code's initialize result says
`remote_control_auto_enable`; Claude Code honours `remoteControlAtStartup`
from user settings, which for an agent is the `settings.json` in its home
volume. A session started from a phone or the web reaches the agent
through Claude Code's own connection, not ACP, so what the IDE's
transcript shows of a turn begun there is to be measured in batch 6, not
assumed.

So the design has **two credential sources**, both the project's, never
the machine's:

1. **The project's credential** (default): `anthropic.json`'s API key or
   setup-token, handed to every Claude Code agent the project starts. No
   remote. This is what keeps agents working with no window.
2. **The agent signs in itself** (opt-in, per environment, for Remote
   Control): the user runs Claude Code's own sign-in in the auth terminal
   the registry already has (`AgentSpec::login`, device code, nothing
   reaching back), which writes Claude Code's store in that environment's
   home volume. The IDE starts that agent with no Anthropic variables at
   all, and Remote Control's toggle writes `remoteControlAtStartup` there.
   The home volume is per environment (`environment::env_home_volume`),
   and a login must not be copied, so each environment that wants remote
   signs in once. This is remote.md's Path A, now under the approval
   rather than beside it.

### How the credential reaches the agent

- **Read on the host, off the main thread**, from the project's
  `anthropic.json` as today, by the window, at each agent start.
- **Carried in the agent host's control stream**, inside the `start`
  request's environment (`relocate::hosted_agent_start` builds it, as it
  builds the placeholder today), over the IDE's `podman exec -i` bridge.
  Never on a `podman exec --env` command line, where the guest's and the
  host's process tables would show it, and never in the image, the
  checkout, the devcontainer config, or a file of ours in the VM.
- **Held by the agent process only.** The host spawns the agent with it in
  its environment and keeps no copy: the start's environment is never
  journaled, never written to `host.err`, never logged, and never part of
  a fingerprint in clear (`relocate.rs` already excludes the placeholder
  from the start's fingerprint; the credential takes its place there, so a
  rotation is a different start).
- **Who can read it.** The agent runs as the container's user. Anything
  else running as that user in the container — the agent's own commands,
  the user's terminals, task runs, lifecycle hooks, and any repository
  code — can read `/proc/<agent pid>/environ`. Agent and repository code
  are one principal (CLAUDE.md → "Mediation is user experience, not a
  gate"), so this is said, not defended. Claude Code's documented
  `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1` takes it out of the environments of
  the commands, hooks, and stdio MCP servers Claude Code itself starts, and
  on Linux runs its Bash commands in a PID namespace of their own so they
  cannot read it through `/proc`; it is a layer, not a wall, since the
  user's terminals and task runs are not Claude Code's children (open
  question 2).
- **A `/login` credential** lives where Claude Code puts it, in the agent's
  home volume, mode 0600, the container user's; readable by the same
  principal, and kept across rebuilds with the volume. The IDE never reads
  it, copies it, or writes it.
- **Rotation.** The user replaces `anthropic.json`. Agents started after
  that get the new one. A running agent keeps the credential it started
  with, so the window restarts each one at its next quiet point (no turn
  running) and continues the conversation with `session/resume`, as a
  rebuild does. While no window is open nothing rotates; an agent whose
  credential was revoked meanwhile fails its next model call with Claude
  Code's own words ("OAuth token revoked", a 401), which its transcript
  carries and the window shows on return.
- **The machine's environment is not a source.** `credentials::discover`
  falls back to `ANTHROPIC_API_KEY` and `CLAUDE_CODE_OAUTH_TOKEN` in the
  IDE's own environment. Once the credential leaves for VMs, a variable in
  the user's session would reach every project's agents, which "Credentials
  are the project's" forbids; that fallback goes for the agent path, and
  `CREDENTIAL_PATH_VAR` (an aimed file) stays for tests (open question 7).

### What the auth proxy did besides holding the credential

| What | Where it lives today | What becomes of it |
| - | - | - |
| **Per-environment spend** (requests, bytes, `usage` tokens; `Handle::spend`, the Environments panel's spenders, the Utilization tab's breakdown) | The proxy counts every response, by placeholder | **Replaced** by the adapter's own account. Each environment's chat already receives `usage_update` (context used and size, and the session's `cost` with its currency) and each turn's token usage over ACP; the host journals them, so they survive a detach. Spend becomes what the agents report, per environment, which is the house rule's direction. Lost: requests and bytes as counts, and traffic Claude Code makes outside the ACP session (title and summary calls are counted only if the adapter folds them into its cost). |
| **The traffic witness** (`Handle::traffic`: whether a reply is streaming, waited on, or not asked for; the working line's "the model is writing" after a quiet minute) | The proxy sees the stream | **Lost** for the Anthropic route: the stream is TLS from the agent to Anthropic, and nothing documented carries it. The working line falls back to what ACP shows: the last update's age, and a running tool. |
| **The Plan gauge and the Utilization tab's Subscription section** (the rate-limit headers, a 429's `retry-after`) | Harvested off responses the proxy carried | **Replaced where Claude Code surfaces it, else quiet.** Claude Code documents a status line whose JSON carries `rate_limits.five_hour` and `rate_limits.seven_day` (`used_percentage`, `resets_at`) for subscribers, set by `statusLine` in the agent's user settings; whether it runs under the Agent SDK the adapter is built on is unverified. Batch 2 tries it: if it runs, the agent's settings name a command that writes its input to the host's directory, and the host relays the windows to the IDE, which is a documented surface used as documented. If not, the gauge says "not observed for agents that hold their own credential" rather than guessing (open question 8). A 429 still reaches the chat, in Claude Code's words. |
| **The custom-model route** (`custom-model.json`, "Claude Code (Custom)") | The proxy dials a LAN host the VM cannot reach, with the user's key for it | **Kept, in the window only.** It is a host-side dialer for a machine on the user's network, which the VM's nftables deny the containers, and its key must not enter the VM (an agent that could write it could aim requests anywhere). One proxy, in the window's process, for `Route::Custom` alone: a Custom chat works while a window is open and its model calls are held and then refused while none is, logged like any other refusal (open question 4). Never Remote Control, since its base URL is the proxy. |
| **The models listing** (`models.rs`, the one picker row a placeholder cost: `top_tier_picker_row`, `ANTHROPIC_CUSTOM_MODEL_OPTION`) | The proxy asked the Models API with the credential | **Dropped**, by the house rule: it existed because "a subscription's Fable row is reported only to a Claude Code that holds the account's login", and now Claude Code holds the credential. Batch 2 checks the adapter's model option lists the account's top tier for each kind (a setup-token included) before deleting the IDE's row; `models.json` goes with it. |
| **Per-environment revocation** (`Handle::revoke` at an environment's destroy) | A placeholder dies alone | **Lost as such.** Every environment holds the same project credential, so revoking one revokes all. What a destroy still does: the container and the home volume go, and with them the agent process and any `/login` store. A credential suspected leaked is revoked at its source (the table above) and replaced in `anthropic.json`. |
| **Wake notices** (`wake.rs`: Wake-on-LAN for a sleeping custom server, said in the chat) | The proxy, on the custom route | **Kept with the custom route**, unchanged: it needs the host's neighbour table and a broadcast on the user's LAN. |
| **Placeholders** (`placeholders.json`, shared with the keeper) | Minted per spawn, persisted | **Gone for the Anthropic route**; for the custom route, one proxy in one process, kept in memory, with no file another process writes. |
| **The `unauthenticated` count** (the CLI's `HEAD /api/hello` probe) | The proxy | Gone with the route; it was a diagnostic. |

### The proxy switch

`TASTE_AUTH_PROXY=0` today is "the escape hatch for debugging the proxy
itself, not a supported mode". The Anthropic route is removed, not kept
behind the switch: "What an adapter implements, the IDE uses — and drops
its own" applies to holding a credential, counting its spend, and listing
its models, and a second path that differs by a detail is the thing that
rule exists to prevent. The switch goes with it; the custom route's proxy
starts when a project has `custom-model.json`, and not otherwise.

## The proxy in the VM: the agent host, grown

### Why the agent host

It is already the endpoint for everything the agent reaches the IDE by:
it binds `mcp.sock`, `auth.sock`, and `tasks.sock` inside the container
(the only direction SELinux lets a confined process dial), it terminates
the agent's MCP so Claude Code never sees its server go away, it runs the
agent and journals what it says, numbered, it holds a client-bound request
while nobody is attached and then declines or refuses it, it answers
`keep_awake` itself, and it outlives every IDE under the container's
conmon. One per environment, so the environment is still the channel and
never a field on the wire. A per-VM daemon instead would need sockets in
each container that it did not bind, which is the wall the channel was
built around. So nothing new is started in the VM: the host gains a rule
and a few services.

### The rule

**What lives in the container is answered in the container; what needs
the user or the host is forwarded while a window is attached, and stood in
for while none is.** Terminals and `ide_exec` builds run in the container,
so the host runs them, attached or not, and the window watches. A file on
the checkout's disk can be read and written there, so with no window the
host does it; with a window, the window does it, because its unsaved
buffers and its undo stack are the point (CLAUDE.md → "Mediation is user
experience"). A permission needs a person, unless the project already
answered it. A fetch with the user's keys, or a question about the fleet,
needs the host, and waits for it.

### What the window gives the host when it attaches

Each attach sends, on the control stream, what the host needs to stand in
with no window, so nothing is fetched later from a host that may be gone:

- **The exec profile**: the user, working directory, and environment the
  IDE would give a command in this environment (what `ExecContext`
  resolves to, `GIT_CONFIG_*` included), so a command the host starts runs
  as one the IDE would have started.
- **The project's standing answers** (`taste_core::standing`), sent again
  on every change: a copy, one way. The book stays the host's, under
  `$XDG_STATE_HOME`; nothing the copy says ever flows back.
- **The chat's auto-approve and the tools that ask nobody**
  (`taste_mcp::asks_nobody`), as data.
- **The guidance and conventions text** (`taste_mcp::guidance`,
  `taste_core::conventions`), so `ide_guide` and `ide_conventions` answer.
- **The project's memory index and notes** (`taste_core::memory`), so
  `memory_list` and `memory_read` answer.
- **The workspace root and the write rule's inputs**, for the write check.

### What the host does, capability by capability

Enumerated from the code: ACP's client methods
(`taste_acp::session`'s handlers), the MCP tools by `taste_mcp::Reach`, and
the channel's services (`channel.rs`'s `Service`).

**`fs/read_text_file`.** Attached: forwarded; the window answers from an
unsaved buffer if there is one, else the disk through the files service
(`session::read_text_file`). Away: the host reads the file from the
container's disk at the same path (the checkout is mounted at its real
path), confined to the workspace, honouring `line` and `limit`. No hold: a
read degrades to the disk already. Logged: a count per path, not the bytes.

**`fs/write_text_file`, and `ide_write_file`, `ide_edit_file`.**
Attached: forwarded; the editor applies it (one step of the user's undo,
`UiRequest::BufferWrite` and `BufferEdit`). Away: the host checks the
write rule (inside the workspace, never its `.git`, after resolving links,
which is `policy::write_allowed`'s rule) and writes it as sent, by rename;
an edit is the exact-string replace `agentedit::replace` does. Logged:
each path written, which the window uses for its changed-on-disk path (the
keeper's `wrote` entries today).

**`terminal/create`, `output`, `wait_for_exit`, `kill`, `release`.**
Attached or not: **the host runs them**, as its own children in the
container, with the exec profile, and answers the agent itself. Today the
window's `TerminalHost` runs each as a `podman exec` from the host, which
ends when the window does. The host keeps each terminal's output (capped,
the oldest dropped first, as the journal is) and tells an attached window
what it is doing on the control stream (created, output, exited), which is
what the console's read-only tab and Kill mirror (`ShellRoster`); the
window's Kill is a control request. Logged: each command, its start, and
its exit, away or not.

**`session/request_permission`.** Attached: forwarded to the chat's card,
as today. Away: the host settles it as `taste_serve::permission::settle`
does — a read where the agent runs, a tool that asks nobody, the project's
standing answer (a standing yes to a tool that runs code is never honoured
however it got into the copy), an edit in a mode that runs edits unasked,
the chat's auto-approve — and otherwise holds it 10 s, then answers once
with the adapter's reject option and keeps it; the agent is told why at
the end of its next tool result, as the keeper tells it now. Logged: each
answer and its reason (the rule that settled it, or "held and declined").

**Elicitations** (form questions; Claude Code's AskUserQuestion).
Attached: forwarded to the card above the composer. Away: held 10 s, then
cancelled once and kept, with the whole request, so the window can ask it
again (Phase 6's kept cards). Logged: the question and its options.

**MCP, the tools whose work is in the container.** Answered by the host,
attached or not, since their state lives there now: `keep_awake` and
`keep_awake_release` (already), `ide_exec`, `ide_exec_output`, and
`ide_exec_kill` (the jobs are the host's children, as terminals are), and
`wait` on jobs, terminals, and timers. Attached, a call the window has
more to say about still goes to the window's server, which asks the host
for the job's state rather than holding a `podman exec` of its own.

**MCP, tools that read the checkout or say fixed things.** Attached:
forwarded to the window's server, as now. Away: `ide_read_file`,
`ide_write_file`, `ide_edit_file` (above), `ide_guide`, `ide_conventions`,
`ide_write_policy`, `memory_list`, and `memory_read` (from what the attach
sent). `memory_save` and `memory_delete` are journaled with their whole
note and applied to the project's memory by the window on return, since
memory is the project's, on the host, by decision (`taste_core::memory`),
and is never made the VM's. Logged: each, with the note.

**MCP, tools that need the host's knowledge.** `ide_find`,
`ide_search`, `ide_list_files`, `ide_semantic_search`, `ide_git_status`,
`ide_references`, `environment`, `devcontainer_status`,
`devcontainer_resources`, `devcontainer_logs`, `ide_environment`,
`flatpak_status`, `flatpak_logs`, `task_list`, `task_output`,
`task_run`, `task_monitor`, `task_stop`, `chat_status`,
`chat_transcript_tail`, and `environment_list`. Attached: forwarded. Away: held 10 s,
then refused with `taste_mcp::not_attached`'s words, plus the one line
that names the agent's own tool for the same need (Grep and Glob for the
searches, Bash for git and `task`, Read for the files), since a turn that
can carry on should. This is thinner than what the keeper served while
away (open question 3); each one moves to the host's column when the
refusals logged say agents need it. Logged: the tool and when.

**MCP, window-bound** (`ide_open_files`, `ide_selection`,
`ide_open_file`, `ide_screenshot`, `ide_widget_geometry`, `ide_app_log`,
`ide_permission_log`, `ide_port_check`, `suggest_replies`, `git_fetch`)
**and supervisor-bound** (`devcontainer_reload`, `environment_create`,
`environment_destroy`, `environment_move`, `environment_reinstantiate`,
`environment_reinstantiate_request`, `publish`, `update_from_main`,
`review_merge`, `chat_send`). Attached: forwarded. Away: held 10 s, then
refused with `not_attached`, exactly as the keeper does. Two of them are
worth keeping for the return rather than only refusing:
`suggest_replies` is logged with its replies, so the window draws them
under the question they belong to; `ide_open_file` is logged with its path
and line, so the window can offer to open it. Logged: each.

**The task reporter** (`tasks.sock`, the `task` wrapper's runs from any
shell). Attached: forwarded to the window's task board, as now. Away: the
host journals each report instead of holding the connection and closing
it, and the window replays them into the board on return. Task runs
themselves already outlive the window (`podman exec -d`).

**The auth service** (`auth.sock`). Carries only the custom route now.
Attached: forwarded to the window's proxy. Away: held 10 s and closed, as
today; logged.

**The sync** (the folder mirroring Personal's checkout, `taste_git::mirror`)
is the host's by nature and has no surrogate: the checkout keeps changing
while no window is open, the close has already brought the folder up to
date with what the user saw, and the window's catch-up on its next open
takes what changed (SYNC.md). The writes the host logs are what the
window's tabs use to say a file changed.

**Messages queued behind a turn** when the window goes are handed to the
host (`ChatPane::hand_over_waiting`, the control stream's `after`), as
today, and sent by it once the turn ends. That is the one thing the close
still hands over, and it is bounded at 5 s per chat.

### The log, and the return

The host keeps one journal beside its others, `stood-in.journal` in its
directory (0600 in the 0700 directory, like `leases.journal`): one line
per act, numbered, with when, which agent, what was asked, what the host
did, and whether a window was attached. The control stream answers
`{"op":"stood_in","after":N}` with the entries above `N`, as `leases`
does. Past a cap the oldest half goes, and an attach below the oldest
number is told how many were dropped.

The window reads it at every attach, off the main thread, and hands each
environment's entries to its chat as Phase 6 does with the queue's:
`tasteAway` for the stretch (from the host's own record of when the
attachment ended and came back, and the turns it saw begin, which is more
exact than the keeper's), `tasteKept` cards for permissions and questions,
notes for refusals, writes, the terminals and builds that ran, and memory
changes, the memory changes applied to the project's memory, and the
suggested replies drawn where they belong. The highest number applied is
written in the chat's archive beside `<env>.seq`, in the same write as the
records it produced, so an entry lands exactly once and a window that
quits before its chat has caught up reads it again next time. That closes
Phase 6's "Not done" (kept requests held only in memory once the queue's
mark had passed them). `taste_serve::queue` and `queue.jsonl` go.

### Holds

A request that needs a person or the host is still held 10 s before it is
answered, to ride out a window's quick restart or a dropped attachment
being made again; that is the only waiting the absence costs an agent.
Everything the host can answer itself is answered at once.

## Close and open

**A close** saves, brings Personal's work into the folder, brings every
running environment's work into its peer, hands each chat's waiting
messages to its host, records the exit sync on each VM, and exits. Its
attachments end with its process, and every host goes on serving its
agent with nobody attached. No unit is started, no lock is handed over,
nothing is waited for on the keeper's account, and the close page's
"Keep the agents working without the window" step is gone.

**An open** takes the folder's lock, reconciles, and attaches to each
running environment's host, as it does now on the way up; there is
nothing to stand down first. The chat attaches from its record's number
and catches up from the journal, and the stood-in journal comes in beside
it.

**The guest's idle power-off** counts a podman-socket client as the IDE.
The keeper was such a client while it served, which is why it wrote
`GUEST_KEEPER_MARKER` to say it was not the IDE. With no keeper, a closed
window leaves no client, the guest counts the IDE gone on its own, and the
agents' busy markers and the ceiling govern the VM as designed. The
marker, its write and removal, and the window's removal at reconcile all
go.

## The window's main thread

It gets lighter. The close and the open stop waiting on a second process
(the 20 s handover, the 15 s stand-down before the window is built, the
eleven-minute wait before the queue's second apply). The window stops
running an auth proxy for the Anthropic route, whose per-request work and
1 Hz quota reads the fleet's console assembled, and stops holding a
`podman exec` per terminal and per build. What it gains is a stream of
terminal and job output from each host, which arrives on the runtime and
mirrors into the shell roster as output does now, coalesced as the roster
already coalesces it; the stood-in journal, read off the main thread at
attach and drawn through the chat's existing `take_kept` path; and the
standing answers' copy, sent from the runtime on change. Nothing new runs
per keystroke, and nothing new runs on the main thread at all.

## Version skew

The host is the IDE's own program, started by whichever IDE first found
none, and it now runs things a replacement would end: terminals, builds,
and the log. So:

- **The hello carries capabilities** beside `HOST_PROTOCOL`
  (`{"v","caps":[…]}`): `terminals`, `jobs`, `stood_in`, `settle`, and so
  on. An IDE uses what the host it found has, and does the rest itself as
  today, so a newer IDE attaches to an older host without replacing it,
  and an older IDE ignores capabilities it does not know.
- **A host is replaced only when nothing runs under it**: no turn, no
  terminal, no build. `meet` already waits for a turn; it waits for all
  three, polling as it does now, and the environment's row says what it
  waits for.
- **The framing and the hello stay fixed forever**, as they are.

## Security, against "Isolation: the standard, and what meets it"

The standard is David's: "projects I load up present no special threat
to me or my systems beyond what a random VM on the internet could do."
Clause by clause, against what it must never reach:

1. **The Anthropic credential as bytes. This clause changes, by David's
   decision.** Usage was granted and capture was not; now the project's
   credential is in its agents' containers, and capture is possible by
   anything running as the container's user. What a captured credential
   reaches is the table under "The credential": a setup-token, the
   subscription's windows for up to a year; an API key, its Console
   workspace (billing, and that workspace's files and resources, so a
   dedicated workspace with a spend limit keeps it to billing); a
   `/login`, the claude.ai account, connectors included, in an environment
   where the user turned Remote Control on. ENVIRONMENTS' clause 1 is
   rewritten to say what is granted now ("the project's own credential,
   provisioned for its agents; never the machine's") and what it reaches.
   A random VM on the internet given a token is the comparison, and it is
   apt: the project's token is now one more thing the project's VM holds.
2. **The host, `$HOME`, ssh keys, and git remotes: unchanged.** The
   credential travels from the host to the VM on a stream the IDE opens;
   nothing in the VM gains a way back. The surrogate runs in the container
   and touches only the container's files.
3. **Pushing to the user's upstreams: unchanged.** No git credential
   moves.
4. **A process on the user's machine: unchanged, and better.** The keeper,
   a host process that agents' requests drove (proxying, serving MCP
   calls, running commands through `podman exec`), is gone; while no
   window is open no host process serves agents at all. The window still
   runs nothing an agent asks for on the host, and every exec gate still
   refuses a `false` `has_exec_target()`.
5. **Other projects: unchanged, if the user provisions per project.** Each
   project's credential is its own file, as before. The same key provisioned
   to two projects is shared by the user's choice; the settings row says a
   leak of one is a leak of both.

And the rest of what changes:

- **The surrogate grants nothing new.** It answers in the container what
  the agent can already do there with a shell (read and write the
  workspace, run commands), and it holds and declines what needs a person
  exactly as the keeper does.
- **The standing answers' copy is advisory.** It lives in the host's 0700
  directory, which is the container user's, so repository code could
  rewrite it. What that would buy is this container's detached answers
  only, the same principal granting itself what its shell already has;
  every answer the host gives is logged with the rule it cites, and the
  window shows that log on return. The book itself stays on the host,
  outside every VM.
- **The `/login` store is Claude Code's**, in the agent's home volume, and
  the IDE never reads, copies, or writes it (CLAUDE.md → "Intended
  interfaces only").
- **Nothing pushed carries Taste's fingerprints, still.** Remote Control
  session names default to the machine's hostname, which in a container is
  the container's; nothing reaches a git remote.
- **Egress is needed for the model now.** An agent reaches
  `api.anthropic.com` from the container's network, which the standard
  already grants. ENVIRONMENTS' planned "cutting egress for the chat's own
  commands" (GLM, phase 5) would cut it too; open question 9.

## Batches

Each passes the gate, ships on its own, and is said in WORKING.md as it
lands. The first is the one that removes the most waiting at close.

1. **The close waits for no keeper.** The handover step starts the keeper
   unit if none stands by and returns at once (`systemd-run` returns as
   soon as the unit has started); it no longer waits up to 20 s for its hello. The
   mark runs beside the handover rather than after it, since the handover
   changes nothing the mark looks at, and its timings are logged per part
   (listing the VMs, each VM's look) so the 30 s is attributed. The keeper
   behaves as today otherwise; an agent's model call in the second or two
   before it serves rides the host's 10 s hold. Measured: the `close:`
   lines before and after on the same machine, closing with agents running
   in two VMs. Expected: the handover under 200 ms, and the mark back
   under 2 s if the keeper's start was its cause; if the mark still hits
   30 s, its parts' timings say where, and that is the next fix.
2. **Agents hold the project's credential.** The start carries
   `ANTHROPIC_API_KEY` or `CLAUDE_CODE_OAUTH_TOKEN` and no base URL or
   placeholder; the Anthropic route, the models row, `models.json`, and
   `TASTE_AUTH_PROXY` go; the custom route's proxy stays in the window;
   spend comes from the agents' ACP usage; the status-line route for the
   Plan gauge is tried, and the gauge says "not observed" if it does not
   run; `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB` is tried in the baseline image
   and a project image (open question 2). The keeper still serves files,
   permissions, and tools while away; its proxy now serves nothing for
   the Anthropic route, so a detached agent's model calls need no host
   process from here on. CLAUDE.md, ARCHITECTURE, and ENVIRONMENTS change
   in this batch (below), because clause 1 changes here. Live: a turn with
   the window closed whose model calls reach Anthropic with no keeper
   running (on a mock upstream, as the keeper test does, since no test
   reads a project's credential).
3. **Terminals and builds run under the host.** `terminal/*`, `ide_exec`,
   its output and kill, and `wait` on them, as the host's children, with
   the exec profile; the console mirrors them from the control stream; the
   hello's capabilities and `meet`'s wait for idle. Live: a build started
   by `ide_exec` and a `terminal/create` command, the window killed
   mid-run, both finishing, and a new window showing their whole output
   and exits. This is the batch that makes long-running work survive a
   detach.
4. **The host stands in.** The attach's profile, standing answers, guidance,
   and memory; `fs/*` and the file tools on disk; permissions settled and
   held; questions held and kept; the refusals with their pointers; the
   task reports journaled; the stood-in journal and its `op`; the window's
   reading of it into the chat's records, exactly once. Live: the keeper
   test's script (output, a command's permission with a standing answer
   and one without, a question, a window-bound tool, a file read and
   write, more output) with no keeper and no window, then a window that
   draws all of it once.
5. **The keeper goes.** `taste-keep` and its entry point, its units,
   `stand_by`, `hand_over`, `stand_down`, `Keep`, the queue, the guest
   keeper marker, `apply_kept`'s waits, the open's stand-down, the close's
   handover step, and `placeholders.json`. `taste-serve` keeps what the
   window assembles (`Core`, `aim`, `channel`, `permission`, which the
   settle fixtures hold the host to). Measured: the `close:` and open
   timings again.
6. **Remote Control, opt-in per environment.** The auth terminal's sign-in
   into that environment's home, the agent started with no Anthropic
   variables, the toggle writing `remoteControlAtStartup`, and the settings
   row saying what a full login reaches. First, a live check that the
   pinned adapter's agent connects and that a turn begun from the web
   shows in the IDE's transcript; if either fails, the batch stops with
   the finding written here, as "Intended interfaces only" requires.

## Changes to the standing documents, for David to approve

None is edited yet. They land with batch 2 (credential), batch 3
(terminals), and batch 5 (the keeper's removal), as noted.

**CLAUDE.md**

- House rule "Credentials are the project's, and never imported from the
  machine": add that the project's credential is given to its own agents
  in their containers, read from the project's file and never from the
  machine (its environment included), and that a `/login` made in an
  environment's home for Remote Control is the project's too. (Batch 2.)
- Layout, `crates/taste-authproxy`: "loopback proxy holding the Anthropic
  credential; agents get a placeholder …" becomes "the custom model's
  host-side dialer: a project's `custom-model.json`, its key, and Wake-on-
  LAN; Claude Code agents hold the project's Anthropic credential
  themselves." (Batch 2.)
- Layout, `crates/taste-serve`: drop "and so will the headless keeper".
  (Batch 5.)
- Rules of the road, "Where the agent runs follows VS Code": "the keeper
  (`taste-keep`) serves it while no window is open" becomes "its host
  stands in for the window while none is attached, and logs what it did";
  "for the chat and the keeper alike" becomes "for the chat". (Batch 5.)
- The probe catalogue's `returned`, `returned-ask`, and
  `returned-answered`: "what the keeper kept" becomes "what the agent's
  host kept". (Batch 4.)

**docs/ARCHITECTURE.md**

- The process topology's diagram: `taste-authproxy` under the app becomes
  the custom route only; the agent host's lines say it runs the agent's
  terminals and builds and stands in while no window is attached; "the
  IDE (or, with no window open, the keeper) attaches" loses the keeper;
  the agent subprocess "pays for turns over the channel's in-container
  sockets" becomes "reaches Anthropic itself with the project's
  credential". (Batches 2, 3, and 5.)
- "Relocation was gated on the auth proxy and still is: the token never
  sits beside repo-supplied build code" is rewritten: the token now does,
  by decision, and what that grants is in ENVIRONMENTS. (Batch 2.)
- "The agent outlives the window; the conversation outlives the process":
  the keeper's paragraph becomes the host's (stands in, logs, the window
  reads the log at attach). (Batch 5.)
- The state table: `anthropic.json` stays, read by the window and passed
  to agents; `models.json` and `placeholders.json` go. The crate table's
  `taste-authproxy` row changes with CLAUDE.md's. (Batches 2 and 5.)

**docs/ENVIRONMENTS.md**

- "Isolation: the standard, and what meets it": clause 1 of "What it must
  never reach" becomes "a credential of the user's machine", and "What the
  standard explicitly GRANTS a project" gains "its own Anthropic
  credential, provisioned for its agents, and what it reaches if it
  leaves" (the kinds table). "What already meets it"'s first bullet ("The
  credential is host-side by construction") is replaced by what holds now:
  the credential is the project's, delivered on the IDE's stream, never on
  a command line or in a file of ours, scrubbed from Claude Code's
  subprocesses, and revocable at its source. (Batch 2.)
- "The auth proxy (prerequisite for relocation)": becomes the custom
  route's section, with the Anthropic route's history kept as history.
  "Subscription usage" says where the readout comes from now. (Batch 2.)
- Relocation → "The agent outlives the window": the keeper's part becomes
  the host's, and the guest's keeper marker goes. (Batch 5.)
- "A model on a cloud VM" and the cloud hosts: an agent on a cloud host
  holds the credential too, in the user's GCP project, and works with no
  window, which the keeper never did for them. (Batch 2.)

**docs/spikes/remote.md**: its "Settled (David, 2026-12-02): … Never in a
VM that runs environments" is superseded by the 2026-12-13 approval, and
Path A is what batch 6 builds; a line at its top says so. (Batch 2.)

**docs/spikes/agent-continuity.md**: a line at its top points here for
the keeper's replacement. (Batch 1.)

## Open questions

1. **Remote Control: per environment, by the agent signing in itself?**
   Remote Control cannot run on the project's `anthropic.json` credential,
   whichever kind it holds (above). *Recommendation:* yes, an opt-in per
   environment (remote.md's Path A): the user signs in once in that
   environment's auth terminal, that agent gets no Anthropic variables,
   and the opt-in says, before the sign-in, that a full login in the
   container reaches the account's claude.ai connectors and `/schedule`.
   Suggest an account kept for agents; enforce nothing.
2. **`CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1` for every agent?** It is Claude
   Code's documented way to keep the credential out of what Claude Code
   runs, and on Linux it puts Bash in a PID namespace of its own, which a
   repository's image may not allow. *Recommendation:* on by default,
   tried in batch 2 on the baseline and on a project image with nested
   podman; where it breaks Bash, off for that environment, said on its
   row. It is a layer, and the docs say so too.
3. **A thinner set of IDE tools while no window is open than the keeper
   served.** The host answers the in-container families and the file
   tools, and refuses the searches, git status, references, the
   environment and devcontainer reads, and `task_*` with a pointer to the
   agent's own tool. *Recommendation:* accept it, and widen it by evidence:
   the stood-in journal counts every refusal by tool, and a tool that
   agents keep reaching for while away moves into the host. The
   alternative, running the IDE's Rust tools in the VM, is a second
   implementation of each, which is what the keeper's single `Core` was
   built to avoid.
4. **Custom-model chats stop while no window is open.** Their dialer is
   host-side by necessity (a LAN host and Wake-on-LAN), and no host-side
   process serves while the window is closed. *Recommendation:* accept:
   their model calls are held 10 s and refused, logged, and the turn
   continues on the window's return.
5. **What the credential row says.** *Recommendation:* for an API key,
   that it should be a dedicated Console workspace's, with a spend limit,
   because a workspace's key reaches that workspace's files; for a
   setup-token, that it spends the subscription's windows and expires in a
   year; for both, that the agents hold it in their containers.
6. **The write rule and the permission settle, in the host.** The host is
   node (nothing is compiled for the guest), so `policy::write_allowed`
   and `permission::settle` would be rules in two languages, which "consult
   it, don't reimplement it" argues against. *Recommendation:* the rules'
   data comes from Rust at attach (the root, `asks_nobody`, the standing
   answers, auto-approve), and the two small decision functions are held
   equal by one table of fixtures run through both — paths with links,
   `.git`, and outside the root, and every kind of permission request —
   as the Taskfile reader is held to Task. Compiling the Rust to
   WebAssembly for node is the alternative, and costs a toolchain for two
   functions.
7. **The credential in the IDE's own environment.** `discover` honours
   `ANTHROPIC_API_KEY` and `CLAUDE_CODE_OAUTH_TOKEN` from the process's
   environment. *Recommendation:* the agent path reads the project's file
   only, and that fallback goes, since a variable in the user's session
   would otherwise reach every project's VMs.
8. **The Plan gauge.** *Recommendation:* try the status line in batch 2;
   if it does not run under the adapter, the gauge and the Subscription
   section say "not observed for agents that hold their own credential"
   and show the session's cost from ACP, and the IDE asks for nothing to
   refresh them, as now.
9. **Environments with egress cut** (the planned GLM phase). A Claude Code
   chat there could not reach Anthropic. *Recommendation:* decide with that
   phase; the likely answer is that such an environment's Claude Code
   chats use the window's proxy as Custom chats do, and pause with them.
10. **Cloud hosts.** The credential would be in a VM in the user's GCP
    project, for the host's week. *Recommendation:* the same rule as the
    local pool, since the approval does not distinguish them, and their
    agents then work with no window, which they never did.
11. **Rotation while a turn runs.** *Recommendation:* the window restarts
    each agent at its next quiet point and resumes the conversation; a turn
    in progress is never cut for a rotation.
