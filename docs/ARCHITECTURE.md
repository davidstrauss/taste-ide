# taste-ide Architecture

> In an era of AI software authoring, all that's left is taste.

taste-ide is an opinionated, AI-supported coding IDE: Rust, libadwaita-native,
Flatpak-first, devcontainer-native via rootless Podman.

## Compatibility posture: alpha

taste-ide is alpha. **No backwards compatibility until beta** — persisted
state (workspace state files, volumes, naming schemes, on-disk layouts)
carries a schema version, and a version mismatch means the data is
discarded and rebuilt, never migrated. The one courtesy owed is a notice:
when stale data is reset, the IDE says so once (a toast, or a warning in
the app log) rather than silently starting over. Do not write migration
shims, dual-format readers, or deprecated aliases; delete the old shape
and move on.

## Non-negotiable opinions

1. **One window arrangement.** Files on the left, editor in the center,
   console (tabbed terminals) on the bottom, AI chat on the right. Panes can
   be resized and collapsed, never rearranged, never floated, never split
   further.
1b. **The Environments list is the app's single top-level control; every
   other pane shows the selected environment's resources.** One list: your
   own checkout first, then every other environment by name, each row
   carrying the environment's light, sparkline, and marks. There is no
   second list of them, and no queue of work behind it: an environment is
   a container stack with its own checkout, branch, and chat, made when
   the user asks for one (an agent may offer another when fully separate
   container stacks would help, and never makes one on its own). The file
   tree, the git views, the editor's tab set, the console, and the chat
   all render one world — the one the list says you are in. Selecting
   there IS the context switch, and it is the only one. See "The
   Environments list is the single top-level control" under The panes.
   Until 2026-12-02 the list was a backlog of issues, an environment was
   an issue in progress, and the issues lived on `refs/issues/queue`
   (David: "I want to drop the whole local issue system and its
   persistence in git. Environments are still fine, but they don't need
   approved/etc. status any more.").
2. **ACP is the primary agent abstraction.** The IDE is an
   [Agent Client Protocol](https://agentclientprotocol.com) client first.
   Claude Code, Gemini CLI, GitHub Copilot, and anything else that speaks ACP
   are interchangeable agents. A thin escape hatch exists for direct Agent SDK
   embedding, used only for capabilities ACP does not model yet.
3. **Git lives in the file tree.** There is no separate git panel. The file
   tree shows status, staging is a click on the row, sync/push live in the
   tree's header bar, and committing happens in the Staged view's bottom
   pane. Local work meets the remote by *fetch + rebase onto the remote
   tip* (the Sync tool), never by merge-pull.
4. **The IDE never reloads to change containers.** The devcontainer is a
   *supervised resource*, not the IDE's own runtime. Building, starting,
   stopping, and reconnecting to the container happen while the window, the
   editor buffers, and — critically — the AI session all stay alive.
5. **The AI can operate the IDE.** taste-ide runs an MCP server exposing IDE
   state (devcontainer status, pending config changes, reload triggers) so
   the agent in the chat pane can supervise and repair the devcontainer it is
   running against.
6. **There is no general local mode.** The devcontainer is the only real
   working mode. Everything else is **safe mode** — see below.
7. **Convention over configuration over code.** Projects behave uniformly
   because things live in fixed places. The IDE dictates conventions;
   per-project configuration exists only where a convention genuinely can't
   hold; per-project scripting of IDE behavior does not exist. No plugin or
   extension mechanism, ever — capabilities are built in-tree, curated, and
   integrated.

## Conventions

The fixed places. A project that follows these needs zero IDE-specific
configuration:

| Thing | Where it lives |
|---|---|
| Devcontainer | `.devcontainer/devcontainer.json` (spec'd fallbacks honored) |
| Flatpak manifest | `build-aux/flatpak/<app-id>.json` (or reverse-DNS `<app-id>.json` at root) |
| Offline cargo sources | `cargo-sources.json` beside the manifest |
| Editor behavior | `.editorconfig` at the root |
| Tree filtering | `.gitignore` |
| The project's named commands | `Taskfile.yml` at the root ([taskfile.dev](https://taskfile.dev); any name `task` looks for) — listed under Tasks in the flank as `task --list-all --json` in the environment says them, read off the file when it cannot, and run in the environment's container; a task's output is a log tab. A task whose `requires` names `FILE` is offered on a file's menu in the tree, one that names `DIR` on a folder's, and one that names `FILE_OR_DIR` on both; `FILE_RS` is a file offered only on `.rs` files, in any case (`FILE_TAR_GZ` on `.tar.gz`), and nothing enforces it; given the path absolute in the container; a play asks for whatever else `requires` names, with an `enum`'s values as a choice. `requires` is read from the Taskfile by the confined `taste-taskfile` helper, which a test holds to the pinned Task's own `--dry`. An agent's long-running work that is no task — a command it runs with `ide_exec`'s `run_in_background`, as Claude Code's own background commands are asked for, or work already running that it watches with `task_monitor` (one command printing its output, one that exits when it ends) — is a row above the Taskfile's, titled with the agent's description and answered with a `task_id` the agent's `task_output`, `task_stop`, and `wait` take (`taste_core::tasks::Adhoc`); the command runs whole and the row shows all it prints, while what the agent reads of it is narrowed by typed fields on the read — `match` (a regex), `context`, `head`, and `tail`, on `ide_exec`, `ide_exec_output`, and `task_output` (`taste_mcp`'s `readfilter.rs`) — each answer with the command's real exit code, so an agent's relevance filter is never the user's view and a pipe never hides a failure, run through the same wrapper in the container, so it is journaled, keeps the VM up, and outlives the IDE as a task's run does; its one button is Stop while it runs (a watch's ends the watching, not the work) and Remove once it has ended, and nothing is written to the Taskfile |
| User file templates | `~/.config/taste-ide/templates/<file-name>/<variant>` — one plain file per variant; the directory listing *is* the configuration |
| An environment's branch | `agents/<env>` in the main checkout — one per environment, derived from its id (`taste_git::env_branch`), never chosen |
| Repo-level IDE config | `.taste.yaml` at the root — currently nothing needs it (state is not config and lives in `$XDG_STATE_HOME`); any future project-level setting that survives the convention-over-configuration bar goes here and nowhere else |
| The Anthropic credential | `$XDG_STATE_HOME/taste-ide/workspaces/<name>-<hash of the root>/anthropic.json` — **this project's** IDE state, keyed by the checkout's root and never inside it, and never another program's storage (`taste_authproxy::credentials`) |
| The account's model listing | `…/<name>-<hash>/models.json` beside it — a cache of the documented Models API, discarded on a version mismatch. Per project because it caches what *that credential's* account can run (`taste_authproxy::models`) |
| A custom model's endpoint and key | `…/<name>-<hash>/custom-model.json` beside it, for the same reason: it holds a key, and an agent that could write it could aim the IDE's own requests at a host of its choosing (`taste_authproxy::custom`, ENVIRONMENTS → The auth proxy) |

The last three are **state, not configuration**, and the row above about
`.taste.yaml` says why that matters: they are secrets and caches belonging
to this machine's IDE, so they live under `$XDG_STATE_HOME` and there is no
checkout path that would be right for them. A project does not configure
which model its agents run on; a person does, on their own machine.

They are also **per project, keyed by the root's hash the way the
workspace state file is** (`taste_core::state::workspace_state_dir`), with
no machine-wide fallback: authenticating one project must not authenticate
another, so a work account and a personal one coexist on one machine with
nothing to remember. Keyed by the root is not the same as inside it —
nothing lands in the working copy, where it could be committed — and the
same repository cloned at two paths is two scopes. ENVIRONMENTS → The auth
proxy has the resolution order and what a project with no credential does.

The ghost files in the tree are these conventions made visible: a project
missing one shows it faintly, one activation away from existing — created
from a user template (offered when any exist for that file name) or the
built-in default. Each ghost sits in the folder it belongs to, and the
devcontainer's take turns: with no `.devcontainer/` the folder itself is
the ghost, and activating it makes the directory; inside the folder,
`devcontainer.json` is a ghost until a config exists, and the
`Containerfile` is one until a build file does — the file the config's
`build.dockerfile` names, or `Containerfile` while there is no config; an
image-based config wants none, so none is offered (David, 2026-09-16).

## The two modes

> **Status.** The multi-environment program (`docs/ENVIRONMENTS.md`,
> approved 2026-08-31) generalizes both modes to apply **per
> environment** — every environment (the primary workspace and each
> agent/human environment) is in exactly one of the two modes, and the
> safe-mode repair loop applies to each environment's own devcontainer
> config. This section describes the shipped single-environment
> behavior, which becomes the primary environment's behavior unchanged.

taste-ide is always in exactly one of two modes. **Both are containers**;
what separates them is whose configuration built the one that is running —
`taste_core::ConfigAuthority`, recorded on the exec target so the mode and
the container can never disagree:

- **Container mode** — the working mode. The container is built from the
  project's own `.devcontainer/`. Terminals and builds run in it; the
  workspace is writable.
- **Safe mode** — the fallback whenever that config is absent, unbuilt, or
  broken. The environment runs the IDE's own **baseline** definition
  instead (`taste_devcontainer::baseline`, bundled in-tree: node for the
  adapters and the MCP bridge, git, and an inspection set, on a
  digest-pinned base). Think of it as the project's recovery console — its
  purpose is defining, debugging and entering the project's own setup — but
  it is a console with tools in it now. In safe mode, *both the user and
  the AI* may write only the safe-mode scope: the devcontainer setup
  (`.devcontainer/`, `.devcontainer.json`) plus the workspace-ergonomics
  dotfiles (`.editorconfig`, `.gitignore`, `.gitattributes`) — configuring
  the container is work, and work deserves its comforts. Everything else is
  readable (context matters when writing config) but locked. The agent
  reconfigures the environment — which is not the lesser permission it
  sounds like, since applying a config runs its lifecycle commands, so the
  *user* applies it (see Trust model). The persistent banner names the mode
  and carries the start/rebuild/retry action; the file tree shows locks on
  out-of-scope rows; the editor refuses out-of-scope saves.

  **The user's locks are the baseline's.** With no container at all — a
  cold start building the project's config, a rebuild between containers,
  an environment stopped — nothing has said the config is wrong, and the
  user's own writes are not held to the scope
  (`ExecContext::holds_user_to_safe_scope`; David, 2026-12-12, of saves
  refused during a cold start: "Yes", to allowing them). The agent's are,
  as before: `write_allowed` is asked with `!is_container()` for it, and an
  agent with no container has nowhere to work from in any case.

  **Exec exists in safe mode**, which is the change the baseline made.
  "No exec in safe mode" was *derived* from there being no container — the
  only target would have been the host — and was never the principle
  itself. The principle is that no agent-triggered process runs on the
  user's machine, and it is untouched: `ide_exec`, rust-analyzer and agent
  terminals ask `ExecContext::has_exec_target()`, and when that is false
  they refuse rather than fall through. What the repair loop gains is real:
  an agent debugging a broken build can now run things to find out why.

  **The checkout is bound read-only in the baseline**, on both binds. That
  is the mount half of the write wall, and it exists because safe mode now
  has a shell — `taste_core::policy::write_allowed` remains the single
  source of truth for writes that go through the IDE, and the mount is
  strictly the more restrictive of the pair rather than a second opinion.
  Reads go native, which is the one mode where a read-only bind was always
  the right answer: the agent must read the repo to repair its config, and
  must write nothing but the config. The config directory itself,
  `.devcontainer/`, is bound writable over the read-only checkout at both
  container paths (made on the host first, empty, which is not a config):
  the pinned adapter's Write and Edit are Claude Code's own rather than
  the IDE's fs methods, so the one write safe mode grants has to be
  possible on the mount, or the agent's experience of a project with no
  config is "EROFS: read-only file system" (2026-09-16).

  The mode is evaluated per operation, not baked into anything at startup.
  An agent session started in safe mode sees the workspace unlock the
  moment the project's devcontainer comes up — it does not need restarting.

Below both sits one **last rung**: a substrate too broken to build even the
baseline (no podman). The environment lands in `Failed` with no exec target
at all, and the agent keeps the outside-confined topology, which works
everywhere. That rung is the fallback's fallback — kept because it is what
"no container anywhere" must resolve to, and deletable the day it is judged
unnecessary.

The ladder says *whose config* a container was built from. It deliberately
says nothing about **where that container runs**, which is a separate axis:
a VM of the workspace's pool, behind KVM, or a remote podman over an ssh
connection — never the user's host, since 2026-09-21. Every rung works on
every substrate, because the substrate's whole output is a connection name
that `taste_core::PodmanTarget` composes into each podman invocation. See
ENVIRONMENTS.md → "The substrate".

`NoConfig` is therefore no longer a dead state: a repo with no devcontainer
gets the baseline, so one environment is always usable. The IDE opens in
safe mode and enters container mode only on a successful start from the
project's config. A failed start drops back to safe mode with the build log
in the console — exactly the state in which the chat agent (which can read
that log, edit that config, and now run commands) is most useful.

The agent *process* relocates into the baseline too: the chat's relocation
gate asks `has_exec_target()`, so safe mode puts the agent beside the files
in the IDE's own container rather than outside-confined against a stand-in.
The mode itself is unchanged by that — `is_container()` still answers
"whose config is in force", which is what the write scope, the tree locks
and the agent's own aim read — and only the bottom rung, with no podman to
relocate into, keeps the outside-confined topology.

## Trust model

**The boundary is the host.** The agent and the containers are on one
side; the host, the user's `$HOME`, their ssh keys, their credentials and
their processes are on the other. That line is what the user should not
have to audit anything to keep, and weakening it is a design change rather
than a bug fix. Everything below is in service of it.

**Inside that line there is one principal, not two.** It is tempting to
treat "the agent" and "the repo's code" as separate untrusted parties and
put a boundary between them. There is no such boundary to build: the agent
*writes* `build.rs`, the tests and the devcontainer config, and can run
them. Any mechanism that confines the agent but not the code it authors is
decoration. Design accordingly — and do not justify mediation, the write
check, or the exec broker on these grounds. They earn their place on user
experience and correctness (see Process topology).

What that leaves genuinely enforced, in every mode:

- **No host home, ever.** Neither container bind-mounts the user's home.
  The devcontainer's `/home` holds only the image's own user; the agent's
  home is a named volume. The only host path either sees is the workspace.
- **No host execution.** No agent-triggered process falls back to the host
  when no container is running — every spawn site refuses that case
  explicitly rather than inheriting `ExecContext`'s passthrough, because
  "nowhere to run" must never resolve to the user's machine.
- **No container runtime inside.** Nothing in either container can start a
  container, which would be host root by another name.
- **Read-only remote git.** Fetch and pull work; push does not, because no
  credential that could push is reachable — no ssh keys, no credential
  helpers, and `taste-devcontainer::security` refuses any repo config that
  would mount some in. The push-URL rewrite
  (`taste_core::policy::agent_git_config`) is defense-in-depth and a clear
  error, never the enforcement. Push is a deliberate, user-only action in
  the file tree header, and it pushes the branch and nothing else. (Until
  2026-12-02 it also carried the local issue queue,
  `refs/issues/queue`; the IDE now neither reads nor writes that ref, and
  never deletes one a repository already holds.)
- **The repo cannot break out via its devcontainer config**
  (`taste-devcontainer::security`): `runArgs` allowlisted (no
  `--privileged` as asked, no extra volumes, and `--security-opt`,
  devices, and capabilities only as far as nested podman needs them —
  ENVIRONMENTS → "Nested podman");
  mounts must be named volumes or binds inside the workspace, resolved
  through symlinks; and the build names no host path at all — the context
  is the config directory by convention, staged before use, so there is
  nothing to point elsewhere and nothing to swap after checking.
- **Configuration authority is execution authority, in the VM.** Applying
  a devcontainer config runs its lifecycle commands, and `.devcontainer/`
  is the one thing writable in safe mode. Those commands run in the
  environment's VM, on its kernel, with nothing of the user's in reach —
  so the agent may write the config and apply it, and `devcontainer_reload`
  asks nobody. The user learns how it ended: the startup page when that
  environment is the one in use (it ends on ready or on the failure), its
  row's light otherwise, and the agent is told in its next prompt. Until 2026-09-21 the hooks ran on the host and the user
  applied; that split returns for any agent-written path that would feed
  something executed outside the VM.
- **Supply chain**: agent adapters fetched from registries are version-
  pinned; they run next to the agent's own auth material.

And one thing that is *not* enforcement, stated plainly because it reads
like it should be:

- **One write check** (`taste_core::policy::write_allowed`): every agent
  write arriving as ACP `fs/write_text_file` passes the same check the
  user's own edits do — inside the workspace, never `.git`, and in safe
  mode only the safe-mode scope. Symlinks are resolved before deciding,
  because the repo can commit them. **In container mode this bounds the
  mediated path, not the agent**: `ide_exec` gives it a shell with the
  workspace writable, so treat the check as the IDE keeping its own
  writes honest, not as a wall around the agent. Safe mode is where it
  confines, because there is nothing to exec into.
- **Why configuration authority needed splitting.** `.devcontainer/`
  defines what runs at container start (`postCreateCommand`);
  `security.rs` validates `runArgs` and mounts but deliberately not
  commands, since a devcontainer without hooks is useless; and
  `devcontainer_reload` used to apply it on the agent say-so. Write a
  hook, call reload, execute — in the mode whose premise is that the agent
  runs nothing. Hence the split above. Reloading an *unchanged* config is
  not gated: it re-runs only what the user already accepted, and prompting
  for that trains people to click through.
- **The ACP terminal extension is served wherever the agent relocates —
  container mode and safe mode alike — and unserved only where it has
  not**, which is the relocation form of the "no third route to a process"
  rule rather than an exception to it. That rule was argued for the
  outside-confined topology, where a client-served terminal would have been
  a genuinely new way into a container the agent does not live in — and
  there it still holds: the rung below both modes has no exec target at
  all, so relocation itself is refused there and terminals go unadvertised.
  Once the agent relocates — into the project's own container or the
  baseline alike — it is already inside its environment's container with
  a shell (`ide_exec`) and a writable workspace, so serving terminals adds
  visibility, not authority: every command becomes a live read-only console
  tab with a Kill button, instead of a summary in a transcript. The gate is
  relocation's own, so an environment that cannot host agent processes
  advertises no terminals; creation is not separately prompted, because it
  is authority the agent already holds and a per-command dialog is one
  people learn to click through. See ENVIRONMENTS.md → "Watching an
  environment" and "Trust model deltas" for the reasoning, and
  `taste_acp::terminal` for what ACP v1 actually models.

Accepted residual risks, stated plainly: agents need network access for
their APIs, so a hostile agent can exfiltrate *workspace contents* — the
sandbox bounds what it can read, not what it can transmit. Rootless podman
is the container boundary for repo-supplied build/lifecycle code; kernel
escapes are out of scope. The user's own terminals are the user's.

And one that touches the line that does matter. An agent can plant a hook
in `.git/hooks` — through `ide_exec`, or by writing the file, and neither
the mount set nor `write_allowed` meaningfully prevents it, because the
agent and the repo code are one principal. Inside the container that is
unremarkable: it is the agent running code it wrote, which it can do
anyway. It becomes a **host-boundary crossing** the moment the user runs
git host-side and their own shell executes it.

What blunts it: `core.hooksPath` (`taste_core::policy::agent_git_config`)
points agent git at an empty path, so a repo cannot hijack the agent's
commits either; and the IDE's own git is the host's `git` run through
`taste_git::cli`, with `core.hooksPath=/dev/null` and no filter or merge
driver the repository names, so it runs no hooks for the operations it
performs. What would close it is a
`.git`-aware confinement that rootless podman's single-uid mapping cannot
express today. Worth knowing rather than worth pretending about.

## Many windows, one machine

Each `taste-ide <folder>` is its own process and window — the application is
`NON_UNIQUE`, deliberately, because a person works on several projects at
once. A bare `taste-ide` at a shell prompt is `taste-ide .`: the working
directory is the project, as every editor with a CLI reads it, except a
home directory or `/`, which are where a shell starts rather than
anything anyone is working on; a desktop launch, with no terminal, opens
the folder chooser (`project_from_cwd`, main.rs). From inside a window,
the title bar's Open Folder (Ctrl+O, and the main menu) is the same
gesture: the folder chosen goes to another `taste-ide <folder>`, a
process of its own, rather than to a second window in this one
(`open_folder_in_new_window`). That makes every shared name on the machine a collision waiting to
happen, so there is exactly one rule and one exception.

**The rule: everything derives from the canonicalized workspace path.**
`taste_core::environment::workspace_key` is 64 bits of SHA-256 over the
folder, and it keys the container names, the volumes, the per-environment
MCP sockets, the fleet socket, the build staging directory, the clone
directory, the restore-state file, the sign-in URL bridge and the desktop
notification ids. Canonicalized because the key is an *identity*: a folder
reached through a symlink is the same folder, and two keys for one checkout
would be two sets of containers fighting over one working tree. There is no
instance id and no setting — convention over configuration, and the folder
is the convention.

Three things are shared on purpose, and each is safe for its own reason:

- **The workspace's VMs** (`taste-<workspace-key>-<slug>`) — a pool per
  workspace, serving that workspace only. Only the supervising window
  provisions, starts, and stops them; `ensure_running` is a check-then-act
  that settles on the world (*is it running now?*) rather than on any one
  command's exit, so a second window that merely looks does no harm.
- **Images** (`taste-img-<hash>`) — content-addressed. Two projects with
  byte-identical devcontainer configs genuinely want one image, and nothing
  looks an image up by workspace. `podman rmi` without `-f` refuses while
  any container anywhere still uses it, which is the right answer whoever
  the other container belongs to.
- **The baseline staging directory** — one fixed path, because the config
  hash covers the path and a per-workspace one would give every workspace
  its own copy of an identical image. Writes go to a pid-and-thread-unique
  temporary and `rename(2)` over the target, so concurrent writers are
  indistinguishable from one.

**The exception: two windows on the SAME folder.** Keying cannot help here —
the key *is* the folder, so both windows compute the same names. No
arbitration makes two supervisors correct, so there is none: the first
window to open a folder supervises it, and a second opens for editing and
supervises nothing. It runs no reconciliation, binds no fleet socket, and
does not write the restore-state file; files, git, search and the editor
work exactly as always, which is most of the IDE. The second window says so
once, calmly, naming what still works.

The claim is an advisory `flock` on a file under the state directory, held
for the window's life (`taste_core::instance`) — the right tool for the
reason a pid file is the wrong one: the kernel drops it however the process
dies, so a crashed window never leaves a folder permanently unsupervisable.
A state directory that will not cooperate grants supervision rather than
refusing to open the folder; this coordinates cooperating windows and is not
a security boundary. The fleet socket enforces the same rule independently —
it probes before binding and refuses a path something is already answering
on, rather than unlinking a live service out from under the window that owns
it.

## Process topology

This is the design decision everything else hangs on:

```
Host (Flatpak sandbox)                      ← the boundary is HERE
└── taste-ide (GTK4/libadwaita app)
    ├── taste-mcp server        (unix socket per environment, + channels)
    ├── taste-authproxy         (loopback, + channels)
    └── environment registry    (one supervisor per environment)
          └── podman (rootless, via flatpak-spawn --host when sandboxed)
                ├── agent host      ← `podman exec -d node`, one per env
                │     · binds /tmp/taste-ide-<env>/{mcp,auth}.sock IN HERE
                │     · outlives the IDE; the IDE (or, with no window open,
                │       the keeper) attaches through a bridge
                │       (`podman exec -i node`) whose stdio carries the mux
                │     · runs the agent, and journals what it says, numbered
                └── devcontainer   ← terminals, builds, AND the agent
                      └── agent subprocess (e.g. claude-code-acp)
                            · the workspace is right there
                            · started by the agent host, outlives the IDE
                            · talks ACP over stdio, relayed by its host
                            · talks MCP, and pays for turns, over the
                              channel's in-container sockets
```

**Nothing the IDE binds is mounted into a repo-built container.** The MCP
and auth sockets used to ride in at their host paths, and on an
SELinux-enforcing host that was theatre: a `container_t` process is refused
`connectto` on a socket the unconfined IDE bound, so the file was there and
`connect(2)` returned EACCES. The direction is inverted — the container
binds, the IDE dials, and the bytes ride a `podman exec` pipe the IDE
already owns — so the container's whole view of the host is its own
checkout. See `taste_devcontainer::channel`.

**The agent runs beside the files.** This follows VS Code, which for Dev
Containers, Remote-SSH and WSL moves the extension host to where the files
are rather than brokering file access across a boundary. An agent with the
workspace in front of it needs no translation layer, no private toolchain,
and no second copy of the environment: its `cargo test` *is* the user's
`cargo test`, because it is the same container.

**Both modes put the agent beside the files.** Container mode does it in
the project's own devcontainer; safe mode does it in the IDE's own
baseline — a container built from the IDE's config rather than the
project's, but a container all the same, so relocation applies there too.
Only the rung below both — no podman, nothing to relocate into — has
nowhere to be: the agent runs confined outside any container, against a
read-only stand-in workspace, with no exec target at all. One topology,
two config authorities, and a last-resort rung that is neither.

> **Status: SHIPPED** (multi-environment phase 4). A chat whose
> environment has a container running spawns its agent inside it, via
> `podman exec`; a chat whose environment is down keeps the
> outside-confined topology, which is permanent infrastructure and not
> legacy. The diagram above is what runs in the first case.
>
> The move costs no conversation, because nothing addressable changes
> across it: same working directory (the checkout at its real host path,
> which is how the adapter's cwd-keyed history stays findable), same home
> volume at the same mount point, no path translation anywhere. The
> transition is a respawn bridged by `session/load` — the mechanism a
> reload already used.
>
> Relocation was gated on the auth proxy and still is: the token never
> sits beside repo-supplied build code, and inside the environment's
> network namespace the proxy is reached over that environment's channel
> rather than loopback.
>
> **The SELinux gate is lifted.** Relocation used to be refused outright
> on every enforcing host, because the agent could not dial the sockets
> the IDE bound. Inverting the direction removed the question rather than
> answering it: both endpoints are now bound by the container's own
> helper, so the only connections are container-to-container, which
> SELinux permits. Verified live on Fedora 44, `Enforcing`, against a
> container with no `label=disable` and no policy of ours.
>
> **Where it still does not happen, it is refused rather than attempted.**
> A devcontainer must carry `node`, offer a writable agent home, and
> answer through its channel — the IDE makes each service reply as itself
> (a JSON-RPC ping, the proxy's own 401) rather than settling for a
> socket that exists. It probes each container once and keeps the chat
> outside-confined when it cannot host, saying so in the transcript.
> Details in `docs/ENVIRONMENTS.md` → Relocation.

**The agent outlives the window; the conversation outlives the process.**
An agent in a container is run by that container's agent host, not by
the IDE (docs/spikes/agent-continuity.md, 2026-12-02): the host journals
every message it relays, numbered, and the agent works on when the window
goes — a quit, a crash, a kill. While no window is open the keeper
(`taste-keep`, a transient systemd user unit) attaches in the window's
place: it lets the agent's model calls through, answers what it can
without the user, and keeps the rest — a call that needed the window, a
permission declined and a question cancelled after a hold, the stretch it
served — in a queue the next window applies once (`taste_serve::queue`).
That window asks the keeper to stand down (a request file, no signal),
attaches to the same process, and asks the journal for what lies above
the chat's record's last number. The chat says it is reattaching while it
catches up; a turn still running reads "Working since 14:02, while the
IDE was away"; and what was kept comes in as the stretch's note ("The IDE
was away 14:02–16:40. 3 turns ran; 2 questions and 1 permission are kept
for you.") and cards the user answers, each answer a new prompt.

What ends the process — a reload, a rebuild, a relocation, a VM stopped —
still ends it, and across those continuity comes from persisted state, as
it did for every restart before the host ran the agent: the IDE persists
every chat's session id (`taste_core::state`, one `ChatEntry` per
environment), the agent keeps its history, and `session/load`
reassembles them. Both work because nothing addressable differs between
the two topologies: the same cwd, the same home volume, and one decision
of where the agent is (`taste_serve::aim`) for the chat and the keeper.
Covered by tests, live ones included, not by hope.

**A transcript is a model of rows, drawn only near the reader.** Every
row the chat pane shows comes from one stream of records, kept per
environment on this machine (`taste_core::chatarchive`): the agent's ACP
updates verbatim, the user's messages as the `user_message_chunk` a
replay would bring back (recorded where the agent took them, so a message
queued behind a turn is after that turn), and the IDE's own notes. A
`tasteSession` marker says where a session's history begins. The records
become rows as plain data — a message, an answer, a thought, a step, a
task's report, the plan, a note, each with its piece of the timeline's
line — in one place (`chat/model.rs`, `Model::apply`), live and restored
alike, and a test holds a conversation lived and the same one read back
to the same rows. On a reconnect, a session whose whole history is in the
record is resumed (`session/resume`, which replays nothing) and drawn
from the record; one that is not is loaded (`session/load`), and its
replay, being complete, replaces the record. Either way the record is
made into rows off the main thread (`Model::of_record`) and handed to the
transcript at once. The transcript is GTK's own virtualized list
(`gtk::ListView`) with one item per row: a row's widgets are built from
its data when the list binds it (`chat/rows.rs`), in a millisecond or so
— a step's content only once it is opened — and dropped when it
unbinds. The list keeps the reader's place as items are measured, binds
only those near the view, and recycles the rest; nothing stands in for a
row not yet drawn. A change to a row is drawn where the list has it: its
line, its light, and an answer patched in place, and anything else built
again. An answer is Markdown as it streams, not text formatted at its end
(`markdown_view::Incremental`; David, 2026-10-21: "process MD in chat as
it comes in, but without jitter from reformatting/reflowing existing
chunks"): each update is laid out whole and compared block by block with
what is drawn, a block that has not changed keeps its widget, the run of
prose being written is given its new markup in the same label, whose lines
above the change wrap as they did, and what follows is built — a block
that has ended does not change, so only the bottom moves. Updates are
drawn once a frame; a fence still open is code, never a diagram drawn
again at every line; a long answer is clipped as it streams by the rule
it is clipped by once it ends, so the head shown stops growing and the
more line counts on; and what is drawn is widget for widget what a
restored conversation draws of the same text. The reader can scroll to
the first message the record holds (up to the newest 32 MiB of it).

**The transcript's scrollbar counts rows, not pixels** (`chat/rowbar.rs`).
The list knows the height of only the rows it has built and estimates the
rest from them, so its extent swings with whichever rows are built — by
thousands of pixels in a conversation of one-line steps and screen-tall
answers — and a scrollbar drawn from it jittered under a dragging pointer
until it was unusable (David, 2026-10-19). Its slider is the item at the
top of the view and the items on screen, which no measuring moves; a drag
takes the view to the item the slider names, and between drags the bar
follows the view. The wheel, the touchpad, and the keys scroll in pixels
as before. It is drawn and faded as the native overlay indicator is. For
the same reason, the jump banner's "new below" is new items, never the
extent growing.

**A prompt is a row from the moment it is sent.** The IDE gives each
prompt it sends an id, carried as the `messageId` of its records, and the
record gets the prompt as it is sent — its message, and the notes it was
briefed with — then where it got to, as it gets there: taken (with the note
it went out after, if it waited behind a turn), refused (with what the
agent said), not sent, lost with the agent, or withdrawn. That delivery is
data on the prompt's row, and its card is drawn from it: the badge, Ask for
a Turn, the refusal. A prompt taken after a turn it was typed during moves
to where the agent took it, its notes with it, and leaves a marker where it
was typed; because the move is the model's, a restore makes it too. A
refused prompt stays where it was sent, marked (David, 2026-10-20: "For a
prompt the agent refuses, keep it and mark it refused"). A session's mark,
or a replay put in the record's place, is followed by the prompts still on
their way, which the agent's history does not have yet; and a restore that
finds a prompt never taken, which nothing in this process is holding, says
it was not delivered.

**What mediation is for.** The IDE still serves the agent files, search
and commands, and it is worth being exact about why:

- `fs/read_text_file` answers from open editor buffers, so an agent reads
  the user's **unsaved** edits rather than stale disk.
- The IDE-applied write lands in the buffer the user is looking at — their
  undo stack, their tab — and never clobbers unsaved work.
- `ide_exec` names one environment of record, and carries the agent git
  policy on the command rather than on the container.
- `ide_search` / `ide_list_files` answer from what the IDE already knows.

None of that is a security boundary, and it must not be argued as one.
**The agent writes the code the container runs** — it authors `build.rs`,
the tests and the devcontainer config — so agent and repo code are one
principal and a boundary between them means nothing. Mediation is user
experience and correctness. The boundary is the host.

The escape hatch (direct SDK embedding) follows the same topology.

## Crate layout (Cargo workspace)

| Crate | Role |
|---|---|
| `taste-core` | Shared state, event bus, workspace model, config. No GTK. |
| `taste-acp` | ACP client: agent registry, subprocess lifecycle, session model, the SDK escape hatch trait. No GTK. |
| `taste-authproxy` | HTTP proxy holding the Anthropic credential so agent processes hold only a revocable placeholder. Serves loopback, plus any byte stream handed to `serve_stream` — which is how a relocated agent reaches it, over its environment's channel, from inside a container that can neither route to the IDE's loopback nor dial a socket the IDE bound. On by default; `TASTE_AUTH_PROXY=0` opts out. No GTK. |
| `taste-git` | Status/stage/unstage/commit/push over the host's `git`, run one constrained way (`cli`: no hooks, no drivers, no machine config) in either object format, and the `refs/taste/*` substrate (compare-and-swap writes that touch neither HEAD, index nor working tree). No GTK. |
| `taste-devcontainer` | devcontainer.json discovery, config-change detection, Podman lifecycle state machine, the **environment channel** (`channel`) that carries the IDE's services into a container that may not dial out to them, and the **substrate** (`substrate`, `machine`) that decides *which* podman all of that reaches. No GTK. |
| `taste-flatpak` | Flatpak manifest discovery and the build→install→launch pipeline (user-triggered only). No GTK. |
| `taste-mcp` | MCP server exposing IDE state and control tools. No GTK. |
| `taste-models` | The IDE's local models — the speech model, the embedding model — one fetcher: pinned by URL and digest, fetched once into the user's data directory, a mismatch refused. No GTK. |
| `taste-semantic` | Search by meaning: a per-checkout index of line-window chunks kept current by content hash, and the answer to `ide_semantic_search`. Local only. No GTK. |
| `taste-embed` | The embedding model (pinned, `taste_semantic::EMBEDDING`) through llama.cpp, as a helper process the IDE talks to over stdio — because whisper.cpp and llama.cpp each bundle a ggml and the two cannot link into one binary, and because a native library's crash belongs in a process that is not the IDE's. CPU only. |
| `taste-fleetlink` | The `net.davidstrauss.taste.Fleet` varlink service: the fleet read model, the wire protocol, the checked-in IDL. Read-only, holds no inventory of its own. No GTK, and no dependency on any other taste crate. |
| `taste-app` | The libadwaita application. The only crate that links GTK. |

Everything below `taste-app` is UI-free and unit-testable in a plain
container. `taste-app` subscribes to `taste-core`'s event bus and renders.

### Threading model

GTK owns the main thread (GLib `MainContext`). A multi-thread tokio runtime
runs the ACP connection, MCP server, podman supervision, and file watching.
The two meet only through channels: tokio-side code emits `Event`s on an
`async-channel`; the GTK side drains it with `glib::spawn_future_local`.
No GTK object ever crosses a thread.

## The panes

### The Environments list is the single top-level control

Pinned to the bottom of the file-tree pane (`backlog.rs`, the file keeping
the name of what the panel was), below anything else that pane opens,
because an indicator a transient panel can displace is not an indicator;
its own interventions open inside it, under its list. It is one list. The
first row is the user's own checkout, "Personal". Every other row is an
environment, by name, in the order `fleet::assemble` sorts them: the
environment's glyph for where it stands (starting, running, or stopped),
badged for an agent waiting on the user and for the container's health,
the activity sparkline, the amber mark when its chat waits on the user, a
warning when it holds commits nobody else has, and the lock while it is the
one being watched. A row is two lines: the name, and under it what the
environment is doing. Selecting a row aims every pane at it. Ctrl+Shift+E
focuses it. The panel tints itself when the aim is not home.

An environment is a container stack with its own checkout, branch of record
(`agents/<env>`), and chat, made by the Environments panel's New
environment button or the coordinator's `environment_create`, and **made
when the user asks**: an agent may offer another when fully separate
container stacks would help, and otherwise does the work in the
environment it is in (David, 2026-12-02: "update agent instructions to
tell it to only create additional envs by request, though it's welcome to
offer them if it thinks fully separate container stacks would be
helpful."). Environments have no state of their own beyond what they are
doing: no queue, no approved or rejected, and no review stage. Until
2026-12-02 the list was a backlog of issues on `refs/issues/queue`, an
environment was an issue in progress (`docs/spikes/issue-is-the-environment.md`,
shipped 2026-09-05), and a flagged environment's container stopped; David
dropped the whole local issue system ("Environments are still fine, but
they don't need approved/etc. status any more.").

**The header carries the two actions that are not about a row.** (The
subscription gauge was here until 2026-09-12; it is in the chat's header
now, beside the context gauge — one place where what a conversation
spends is measured.) New environment and Refresh sit at the end and are
always sensitive. The status filter under it is All, Live, and Stopped,
and blank rows at the list's foot stand in for the filtered-out ones, so a
filter does not move the panel's height. Start, Stop, Rebuild, and Remove
live on the intervention bar at the panel's foot, which appears when there
is something for them to act on and acts on the **checked rows**, or the
selected one when none is checked. Refresh re-reads everything no render can compute: every
environment's branch and unpublished work, the published branches,
podman's resources, and the disk footprint.

The actions are one tight cluster rather than items on the header's own
spacing — a toolbar group reads as a group when its own gaps are smaller
than the gaps around it, and in a 335px flank six 6px gaps was a button's
width taken from the count, the only label here that can give any up.
Rebuild wears the platform's *build* glyph rather than a second
`view-refresh`, which is Refresh's. Folded, the header keeps its facts and
loses its actions: a row nobody can see is not a row to act on.

**The row's `⋮` menu** (right-click, Menu key, Shift+F10) is what is
pointed at *one* row: **Open Review**, **Rename**, and **Nuke**, on any
row that has an environment, the primary's included. Items disable rather
than disappear, because an action that does not apply to this environment
still exists.

**A new environment is named in the panel's own intervention slot**, under
its list, where New environment asks for a name; the console asks there
about a rename or a destroy. The universal composer under the chat
(`compose.rs`) is the chat's, and has no destination for work to come:
there is no backlog for it to file into. Voice is hold-to-talk into the
field, local (`taste-voice`), and never acts on words nobody read: the
transcript lands in the field for the user to send.

**Every other pane is that environment's, and holds nothing of any
other's.** This is the layout rule's companion: the arrangement never
changes, and neither does what the panes are *about*. Concretely —

| Pane | What the selection decides |
|---|---|
| File tree, git views | which checkout is walked, staged, filtered |
| Editor | which tab set is on screen (`Editor::aim_at`) |
| Console | whose shells are in the strip, and whose podman objects Resources lists |
| Chat | which conversation is on screen (`Chats::show`) |

**A checkout is not a host path.** Since 2026-09-21 the primary's working
copy, like every agent environment's, lives in the workspace's VM, and
the folder the user opened is its git peer. So every pane that reads
files does it through `taste_core::files::Files` — this host's filesystem
or the VM's files service, one API — and every working-tree operation
the tree offers goes through `taste_devcontainer::Worktree`, the host's
`git` through `taste_git` here and `git` beside the files there. The git views that read refs (log,
branches, ahead/behind, review, and the fetch and push that carry
the user's keys) read the peer. `Workspace::checkout_path()` is what the
tree lists and the editor opens; `Workspace::root()` is the folder, and
the two are the same path only until the registry places the primary
(`Event::CheckoutMoved`). ENVIRONMENTS.md → "The plan" has the whole of
it.

The Environments list itself is the one thing in the flank that is **not**
the selected environment's: it lists every environment, and is
workspace-scoped on purpose. Until 2026-09-05 it was two panels — an
Environments list above a Backlog — and then one list of issues carrying
their environments (`taste_core::work`); the issues are gone and the
environments are what is listed.

**One selection, stored once.** `window.rs`'s `aim_panes` is the only
thing that moves it; every surface that can ask (a panel row, a console
action, a notification click, a gadget row, the editor following a file)
asks *it* rather than moving anything of its own, and it pushes the new
environment into each pane. The per-pane `current`/`selected`/`aimed`
fields are mirrors written only from there — never a second opinion that
has to be kept in agreement. An environment `aim_panes` cannot resolve is
**refused**, not silently replaced by the primary: there is no fallback
environment anywhere in this design, and a switch that quietly landed
elsewhere would move every pane at once. Coming home when the watched
environment is *destroyed* is a different act, and `EnvironmentRemoved`
asks for it by name.

**Switching is O(tabs), never a rebuild.** Editor pages transfer between
the visible `AdwTabView` and an unparented one per environment, so buffers,
undo history and unsaved edits survive because the widgets are never taken
apart; only the scroll offset is recorded and restored, since an unmapped
widget may forget it. Chat panes are stack pages that are never destroyed,
so a hidden conversation keeps streaming. Nothing on this path touches the
filesystem or git on the main thread — the tree's own refresh is the
existing async machinery.

**Three surfaces are exempt, and each for the same reason: they are
monitors, not panes.** Gadget mode (which *replaces* the panes below a
breakpoint), the `taste-fleetlink` varlink service (which is external),
and the Environments list itself all enumerate every environment on purpose.
They read the same `fleet::FleetRow`s through one projection, so no
surface grows an inventory of its own.

**A chat the user cannot see still reaches them.** `ChatBinding::attention`
(a permission request nobody has answered) lights an amber dot on that
environment's row in the Environments list, so a question in an environment nobody is
looking at still has a way to ask — the selected environment's own prompt
is already on screen. Desktop
notifications are the out-of-window half of the same fact.

### The one exception to four panes: the responsive ladder

Two `AdwBreakpoint`s, three rungs, and at each one what gives way is
**moved rather than rebuilt**:

| Width | Flank | Chat | Console | Editor |
|---|---|---|---|---|
| full | column | column | pane under the editor | column |
| ≤ `CONSOLIDATED_MAX_WIDTH_SP` (960sp) | column | tabs in the one strip | tabs in the one strip | **is** the strip |
| ≤ `GADGET_MAX_WIDTH_SP` (520sp) | **is** the window | — | — | — |

The middle rung is a window tiled beside a browser, and it **consolidates
tab sets — all of them**. The chat column and the console pane stop being
panes: their views graft onto the end of the editor's `AdwTabView`
(`Editor::graft`, `Editor::graft_pages`), so the window has exactly one
tab strip — `[file 1] … [chat] [subagents] [usage] [agent]
[resources] [terminal…]` — and whichever tab the user is reading gets the
whole width.

The principle is the one the console follows at every width: **no nested
tab sets.** Every leaf view is a first-class tab in its region's one
strip, and at this rung there is one region. The chat's own toggle strip
hides, and the console's sections are already siblings of the
terminals rather than pages of a switcher inside one tab.

Everything is reparented, never rebuilt. The console's pages are
`transfer_page`d between views, so a terminal's pty crosses the breakpoint
untouched; the chat is the same widget the column was, so switching
environments keeps working; its subagents, utilization, and settings shades
are lifted out of its overlay into slots that follow the selection. A chat stopped on
the user sets `needs-attention` on its page, which is how a tab strip says
what the panel says with a mark.

Grafted pages are guests: `tabfamily` says which families the strip
carries at a rung and what order they sit in, and the editor enforces it
on every reorder and attach, so a terminal dragged in among the files is
put back behind them. They refuse to close, delegated to the pane that
owns the tab, and **a pane's tab is pinned** — the one rendering
`AdwTabBar` has for a tab that is its icon alone, with no title and no
close button, which is what a pane's tab is in every other strip in this
window. Pinned pages lead, in a section of their own that scrolls with
nothing, so the files stay together in theirs; an unpinned page cannot be
made to render that way, because `AdwTabBox` gives every unpinned tab the
same width whatever its title says. The console's fixtures cross
unpinned — `Console::begin_migration` and `Console::set_host` are the two
ends of that — so a transfer never has to have an opinion about which
section a page is in, and are pinned again on arrival. Nothing else
crosses: no pane hands over a header
any more, because the console does not have one. The section the user was
reading is remembered by name, so it survives a strip that also holds
files and terminals. A tab that scrolled off is found by scrolling the
strip: the menu of its pages that once stood at its end is gone (David,
2026-10-20: "Drop the whole 'down arrow' tab listing interface, both for
documents and terminals"), and the end of the editor's bar carries the
selected tab's own controls instead (below).

The flank does not move: it keeps its column, so the geometry above the
console is what it was — and it keeps the Environments list, which is the
app's single namer of the selected environment and therefore the reason
nothing in the console needs to name it. This rung once collapsed the
flank as well, which made the window read as a stack of full-width bands
and took that panel away at exactly the width where there is least room
to name the environment.

Gadget mode replaces the panes with the one panel that was already
answering the supervision question — the Environments list — moved into
`gadget::Gadget`'s slot by `FileTree::stow_panels`. It was a
bespoke card rendering `taste_fleetlink::Snapshot`, which was a second
widget tree drawing the same facts as the panel. What gadget mode does
*not* show is the subscription gauge: it moved to the chat's header in
2026-09-12, and this mode has no chat in it. Drawing a second one here
would be the card's mistake again.

**The two breakpoints are added widest-first, and that is load-bearing.**
libadwaita applies the *last* breakpoint whose condition matches, and at
400sp both match — added the other way round, the middle rung shadows
gadget mode and a window dragged into a corner keeps its panes and merely
squeezes them.

ENVIRONMENTS.md → "The responsive ladder" is the design; three things make
it not a violation of the fixed-layout rule:

- **One window, one layout.** The panes and the gadget's container are two
  children of one `GtkStack`, swapped by a breakpoint setter. The panes are
  never torn down, nothing is rearranged, and every setter the breakpoint
  applies is restored when the window grows back — as is every reparent,
  which is why `stow`/`release` and `graft`/`ungraft` are written as exact
  inverses — one function applies a rung in both directions
  (`tabfamily::strip_families` says what it should hold), so growing back
  is the same code path read the other way and cannot forget half of what
  shrinking did. `TASTE_PROBE_ROUNDTRIP=1` makes the trip and shoots what
  came back, which is how the claim is checked rather than asserted. There is no second window and no always-on-top attempt (Wayland
  grants apps no keep-above, and panes never float).
- **The stack is `hhomogeneous: false`.** A homogeneous `GtkStack` requests
  room for every child at once, which would make the window's minimum width
  the panes' minimum even while the card is showing — the window could then
  never be dragged small enough to reach the breakpoint at all.
- **520sp is unreachable by accident.** Every width GNOME's own tiling
  hands out is larger (half of the narrowest targeted display, 1280, is
  640). Gadget mode is entered by dragging a corner, never by snapping the
  IDE beside a browser. 960sp is deliberately the opposite — *above* those
  widths — because being tiled beside a browser is exactly when
  consolidating helps.

Choosing an environment from a window with no panes in it is a request for
the panes back: the panel's own row hook grows the window to a size with
four columns in it before it moves the selection, and `restore_panes` is a
no-op at every other width.

### Left: file tree = git interface

- `GtkListView` over a `GtkTreeListModel`; rows lazily expand directories.
- `.gitignore` honored via the `ignore` crate (ignored files hidden by
  default, toggleable).
- Every row carries git status (new/modified/staged/conflicted) as icon +
  color, fed by `taste-git`; in safe mode, out-of-scope rows carry a lock.
- Find-in-project lives in the pane header (case-insensitive, .gitignore-
  aware, binary-skipping); results replace the tree and click through to
  file:line. Right-click rows for file operations (new/rename/delete),
  policy-checked like every other write.
- A workspace watcher makes external edits visible: content changes reload
  clean editor buffers, structural changes rebuild the tree, `.git` changes
  refresh status — an agent's work shows up like your own.
- A row dragged onto a folder moves into it, or copies with Ctrl held,
  and files dropped from outside (a file manager, a download) are copied
  in (`tree_drop.rs`, 2026-10-26). Everything goes through the files
  service, so a checkout in a VM moves as one on this host does: a copy
  is `cp -a` beside the files, and an import writes each file, its
  executable bit put back and its symbolic links skipped, so a drop never
  pulls in what a link points at. A folder never goes inside itself, a
  copy takes a free name ("name (copy).ext") rather than replacing
  anything, a move asks before replacing and waits for unsaved edits to
  what it moves, and the tabs of what moved follow it. A drag out offers
  other applications a copy and nothing else, so a file manager cannot
  move a file out of the user's folder by a drag.
- Rows stay uniform icon+label+badge; stage/unstage lives in the row's
  context menu (with file operations), and directories aggregate their
  children. Header bar: branch indicator, the Sync tool (upstream
  ahead/behind indicator + fetch-then-rebase-onto-remote-tip button;
  ahead/behind counts stay honest via a throttled background fetch that
  rides on status refreshes, quiet when offline, and held altogether when
  the remote is over SSH and the key would ask for a touch — a FIDO `sk-`
  key in the agent's listing or in `ssh -G`'s identity files
  (`taste_git::presence`) — because a background fetch must never pop a
  presence prompt; Pull is the deliberate act, and its tooltip says the
  counts are as of the last one. Every git the IDE runs is
  non-interactive (`taste_git::non_interactive_env`: git's own prompts
  off, ssh in BatchMode), so a step that would have asked fails into a
  toast instead of putting a password prompt on the launching terminal);
  it fetches every
  remote and the push target's tip), push button (user-only; agents cannot
  push), and the git-state filters.
- The filters (All / Stashed / Dirty / Staged, with live counts)
  are one-at-a-time radio toggles; the git states swap the tree for a
  changed-files list whose rows open as diffs (the editor's Changes face)
  and carry selection checkboxes for bulk ops in a non-modal pane anchored
  under the list. Bulk ops are **directional**: the views sit on a
  pipeline — files are furthest from the commit in the stash, closest in
  the stage — and each view offers exactly the single-step moves out of
  it (left = away from the commit, stays put; right = toward it, the view
  follows the files). The **Staged view** is where committing happens: its
  pane is permanent (ops row + a hint that the message is written in the
  universal composer — F6, Y on a controller — with the chat's
  suggestion a click away), every staged file starts checked, and a
  partial selection blocks the commit behind a banner — a commit takes the
  whole index, never a subset.
- **The filter views reconcile, never rebuild.** The Dirty, Staged,
  Stashed and Conflicts lists keep their `ListBox` across status ticks
  and change it row by row — a row whose path and state are unchanged is
  the same widget, checkbox and all; one whose state moved is rebuilt
  with its checkbox as it was; one that vanished goes, and out of the
  selection with it (2026-09-08; David: "I'm still getting flicker on the
  file tree when changes happen" — the list was built afresh on every
  tick). A change of view is a change of shape and starts over. Unstash
  restores the working tree alone (`git restore --worktree`, the stash
  commit first and its untracked third parent second) and drops an entry
  that held nothing else; it used to `checkout` the file, which staged
  it. Every stash verb names its entry by commit id, never by
  `stash@{n}`: a position is true only at the moment it is read, and a
  stash pushed meanwhile — from a terminal, from an agent's shell in the
  same checkout — moves every entry below it, so a drop by the position
  read first took the wrong one (2026-09-28). Discard restores a file
  from the index (`git restore --worktree`), so what is staged stays
  staged and only the edits on top of it go, which is what its panel
  says; a conflicted path, which `restore` refuses, gets HEAD's version
  over index and file both, resolved.
- **Conflicts are a first-class view, not a dead end.** A paused rebase
  (or any conflicted state) surfaces a Conflicts filter — auto-entered
  when conflicts appear, auto-left when the rebase ends — listing the
  conflicted files: rows open at the first conflict marker; bulk ops are
  Keep Yours / Take Remote (meaning-stable across rebase's ours/theirs
  inversion) and Mark Resolved for hand-fixed files. Continue Rebase and
  Abort Rebase sit in the header while a rebase is paused. That is the
  entire git UI, by design.
- **Review is looking at an environment's branch, not a list of branches.**
  Work an agent environment published (docs/ENVIRONMENTS.md, "Git topology:
  mediated publish" and "Reviewing an environment's branch") lands in this checkout on
  that environment's one branch of record, `agents/<env>`, and review
  happens where the environment already is — the console's fleet — because
  the environment is the unit of review. It has no review *state* any more
  (until 2026-12-02 an environment could be flagged for review, merged, or
  rejected, and a flagged one's container stopped): the merge is the one
  act that settles anything. What the file tree still owns is
  the *diff*: a branch's changed files against the merge base, and the
  merge itself.

  The Inbox filter is **deleted**, not deprecated. It listed published
  branches, and publishing stopped being the thing a user judges: an
  environment has one branch, and publishes to it as a checkpoint as often
  as it likes. A list of checkpoints is not a
  review queue.

  What survived is the half that was about *files*: `FileTree::open_review`
  takes one branch of record and its merge target, and lists the changed
  files **against the merge base**.

  A review row does **not** open the same diff the other changed lists do.
  Those diff the working tree against HEAD, which is the right answer for
  your own uncommitted work and the wrong one for someone else's branch —
  it showed the reviewer's edits instead of the agent's, and a file the
  branch added has no copy on disk to open at all. `Editor::open_review_diff`
  opens `taste_git::review_blobs` instead: the merge base's blob against
  the branch's, out of the object database, no checkout and no working
  tree. Such a tab is not a file — it is keyed outside the filesystem's
  namespace so it can sit beside your own tab for the same path, it is
  read-only and refuses saves by name, it carries the branch in its title
  the way a watched file carries its environment, and a bar over the diff
  says what is being compared. Leaving the review closes them, through the
  one `FileTree::leave_review` every exit goes through — the Close Review
  row, entering a filter, aiming the panes elsewhere, and a merge
  settling the environment.
  It replaces the list rather than joining the filter group — a review is a
  view of its own, not a sixth state to get out of — and it outranks the
  filters on refresh, so a status pass cannot paint the Dirty list over a
  review nobody left. **Open Review**, on the Environments row's `⋮` menu, is
  what aims it here; the judgment is on the review *tab* the list opens
  (`editor.rs`), under the line that says which two things are being
  compared — so merge (the host's git, computed in the object database
  and refused whole if it would conflict) is unreachable until
  a file of the branch is on screen. The console does the git and keeps the
  mergedness, and hands it to whatever tab is showing that branch.
- The ignored-files eye moved out of the filter row and up beside the
  search-ghosting toggle: both are listing choices, and the filter group
  needed the row (ROADMAP's crowded-header debt, paid).
- **Two sections under the files: Ports, then Logs** (2026-09-06;
  `logview.rs`, `portview.rs`, `rest.rs`). Each is a header row in the
  project-folder row's shape — `[glyph] Logs`, `[glyph] Ports` — over a
  short list in the Environments list's row geometry, collapsible from the header.
  Both are the *selected environment's*: Logs lists its build and
  lifecycle stream (the supervisor's ring), **what the container itself
  writes** — its main process's stdout and stderr, followed with `podman
  logs` while it runs, since the devcontainer spec has no notion of a log
  to discover and that stream is the one a container formally has — and
  the IDE's own log, each row with a sparkline of how much it has said in
  the last five minutes (`LogActivity`, the Environments rows' own drawing);
  Ports
  lists the devcontainer's `forwardPorts`, each with its `portsAttributes`
  label and a dot that says whether anything is behind it — **asked of
  the container, never of the host**. Rootless podman publishes a port by
  holding it open on the host for as long as the container runs, so a
  connect to the published address says "this container is up" and nothing
  more: it accepts, fails to reach anything inside, and resets. That makes
  a dev server on the container's OWN loopback — where `php artisan
  serve`, `rails server` and `python -m http.server` all default —
  indistinguishable from a port nothing holds, and both of them
  indistinguishable from a healthy one. So the question is asked inside:
  one read of `/proc/net/tcp` and `/proc/net/tcp6` per environment every
  few seconds, off the main thread, answers for every port it forwards
  and tells the three states apart — reachable, bound to the container's
  loopback, nothing listening (`portview::PortState`). `/proc` rather
  than `ss`, because this answer must not depend on the image carrying
  iproute2; plenty do not. The loopback state carries its own fix
  wherever it is drawn, because it is the one the user cannot see. A port is
  published on its own number when that is free at start and on the
  nearest free non-privileged number above it when it is not — 8000 taken
  reads as 8001, which a person recognises as the same service where a
  kernel-chosen 34603 reads as nothing — two environments of one project forward the same
  numbers, and the second `podman run` used to fail with "Couldn't listen
  on requested ports" — so the row and the tab dial `PortSpec::host`, the
  container's label `taste.ports` carries the pairs to an adopting IDE,
  and the environment log says when a port moved. Their rows
  open **in the editor's strip, like files**: a log opens at its end and
  follows, until the reader scrolls up, and a port opens as a page about
  the port — number, label, the loopback address it is published on, what
  is behind it (the process in the container, named by `ss` where the
  image has it and by the listening socket's inode under `/proc/<pid>/fd`
  where it does not, plus the server header and content type from one GET,
  which only a reachable port is asked for) — over one of two faces, a WebKitGTK
  **Browser** with an ephemeral session — whose background is the pane's
  and whose error page is the IDE's own, drawn in the IDE's theme,
  redrawn when it changes or when the probe has since said why the load
  failed, and naming that cause rather than repeating WebKit's word for a
  reset, while a page that asks `prefers-color-scheme`
  gets the dark preference libadwaita keeps on GtkSettings — and a **REST**
  client that finds
  the service's OpenAPI or Swagger document, lists its operations, writes
  an example body from the request schema, formats JSON and shows the
  answer highlighted. The face, like a log's Follow, is chosen on the
  editor's tab bar — the one-click toggles at its right end that switch a
  Markdown file between Edit, Preview, and Changes, after the tab's own
  tools: a PDF's or an image's zoom, GNOME's zoom menu (one button wearing
  the zoom as a percentage, the fits as radio items and the steps under
  them), and a PDF's Continuous and Single page (`Editor::show_view_modes`;
  David, 2026-10-20: "pack these now quite lean controls into the right
  side of the document tab bar area"). An SVG file is edited as XML and
  previewed as a picture, drawn by the confined helper Mermaid uses. An
  HTML file is edited as markup and previewed as a page, in a WebKit view
  (`html_view.rs`): the buffer, unsaved edits and all, with what it links
  to read from beside it in its checkout, on a `taste-html://` scheme
  whose every answer carries a Content-Security-Policy of this preview's
  own origin and inline content, so nothing it runs reaches the network,
  and whose requests are answered only for the view that made them; a
  click to another file of the checkout opens that file's tab, and one to
  the web the user's browser (2026-10-26). A web archive (MHTML, WARC, or
  WACZ) opens in a viewer tab: the confined `taste-archive` helper unpacks
  it and rewrites every URL its pages and stylesheets name to that
  resource's path in the archive, and a WebKit view draws it from a
  `taste-archive://` scheme under the same policy, its pages on the tab
  bar's drop-down; a link to a page the archive does not hold opens the
  live page in the browser (`archive_view.rs`). An
  image file, a picture in a Markdown preview, and an image in a
  transcript are decoded by glycin (`glycin.rs`), the GNOME platform's
  loaders, each format's in a sandboxed process of its own (bwrap, or
  `flatpak-spawn --sandbox` in the Flatpak), and audio and video play in a
  WebKit view (`taste-media://`), whose web process WebKitGTK always
  sandboxes — never GDK's in-process decoders or a `GtkVideo`'s
  GStreamer in this process (2026-10-26). A place in a file is
  named as a URI names one (`taste_core::anchor`): the reference's path
  says which file and its fragment where, in that kind of file's own
  convention — `#L42` a line, RFC 8118's `#page=3` a PDF's page — so a
  Markdown link an agent writes, `[slide 3](deck/main.pdf#page=3)`, opens
  the file there, and `ide_open_file` takes the same line or page. These tabs are *surfaces*, keyed outside the
  filesystem's namespace (`log:<env>/…`, `port:<env>/<port>`) the way
  review tabs are, so nothing that walks open files takes one for a file;
  they do stow and return with their environment's tab set. Their width
  is the editor's to give, never their forms' to demand (`chat_column`).
  The devcontainer spec has no notion of a service; a forwarded port is
  the one running thing it describes, which is why the section is Ports.
  **The three sections wear one header** (`filetree::section_header`):
  glyph and bold title in the project-folder row's insets — Logs, Ports,
  and the Environments list too, whose actions follow on its row
  (David, 2026-09-06: "Logs, Ports, and Backlog should all use the same
  design"). Each folds when its header is clicked, with no disclosure
  arrow announcing it (David, same day). **The flank follows the
  strip**: whichever tab is in front in the editor, its row is the
  selected one here — a file's in the tree (folders above it expanded,
  the row scrolled into view as the listing arrives), a log's or a port's
  in its section — and a tab with no row (a terminal, a chat face, a
  review, another environment's file) clears the selection rather than
  leaving a stale one (`Editor::set_on_focus_changed`,
  `FileTree::select_for_editor`).
- **The Environments list is pinned to the bottom of the pane** — below the files'
  intervention panel, below everything else this pane can open, so the one
  thing that says which world you are in is the one thing that never gets
  displaced (`backlog.rs`; VS Code's remote-indicator corner is the
  acknowledged precedent). **It is a persistent list, not an indicator with
  a menu behind it:** "Personal" first as the return path, then every environment.
  Clicking a row that has an environment calls the window's one watching
  transition — one click, no menu. The panel tints itself whenever the
  context is not home, and the row the panes are aimed at is selected and
  carries the read-only lock.
  A started row carries two signals and no more, because a row is about
  180px:
  - a **traffic light** — green (up; busy or idle alike), amber (building,
    starting, a config the running container no longer matches, safe mode
    on the baseline, or a chat stopped on a question only the user can
    answer), red (failed), grey (stopped or never configured — nothing
    runs here, and nothing is wrong). The mapping is `FleetRow::light`,
    beside the assembly, so no two surfaces that draw a light — the row,
    gadget mode, the varlink read model — can disagree about whether an
    environment is healthy.
  - an **activity sparkline** — five minutes of `taste_core::activity` in
    44×14px, drawn in the theme foreground at reduced alpha. Silence draws
    nothing: a flat line at zero claims a measurement, and a row that just
    appeared has no history rather than a history of nothing.

  One badge joins them, and only one: an **amber dot on a row whose chat is
  waiting for an answer**. It is not a third reading of activity but the
  opposite of it — that environment will not move again until a person
  answers — and the light cannot carry it alone, because amber also means
  rebuilding and also means baseline, steady states a whole fleet can sit
  in. With one chat per environment and only the selected one on screen, an
  unanswered question in an environment nobody is looking at has no other
  way to ask. (The unpublished-work dot is the other conditional mark, and
  it is about the checkout rather than the chat.)

  A row with no environment here carries a **state glyph** instead of a
  light: an empty box for queued, a ticked one for completed, a
  circle-and-slash and a struck title for declined, and a mixed box for
  "started, but not on this machine" — the one state the light cannot show
  because there is no container to read it from.

  Past seven rows the panel grows a type-to-filter entry and scrolls
  inside itself rather than growing into the tree, and a floating
  back-to-top button appears once it is scrolled more than a page — the
  rows that are moving are at the top. The header holds New environment and
  Refresh, which are not about a row; Start, Stop, Rebuild, and Remove are
  on the bar at the panel's foot ("The Environments list is the single
  top-level control" above has the detail, and the row's `⋮` menu with
  it). New environment
  is how a world gets made: name it, and it comes up with its own
  checkout, container, and chat.
  Ctrl+Shift+E focuses the panel and walks the rows; Enter switches. A
  single 1 Hz tick refreshes the fleet (pure, equality-guarded) and
  repaints the sparklines (guarded on their own samples), because a
  permanent list has no open-moment to refresh on. The panel renders
  assembled `FleetRow`s and derives nothing of its own.
- **The tree can be aimed at another environment — read, never edit.**
  Selecting it in the panel — or a console action, a notification, or the
  editor being told to open a file another environment owns, all of which
  ask the same one transition — points the tree and every git view at that
  environment's clone: its branch, its statuses, its filters, and the other
  panes with it: the editor's tab set, the console's detail, the chat. The
  panel says so — that is its whole job,
  and there is no second indicator in the header. The active *filter*
  survives the move on purpose — the Dirty view over an agent's clone is a
  live review of work in progress, which is what watching is for — while
  the search, the selections and any open panel do not, because they were
  about the other checkout. The state is never persisted (a fresh IDE
  opens on the user's own checkout).
  - Every row wears the lock, the same affordance safe mode uses, because
    it means the same thing to the user: you are looking, not editing.
    Watching's reason wins where both apply — "this is calm-1's file" is
    the more useful answer than "the devcontainer is down".
  - File operations, stage/discard/stash/commit/push and branch
    operations are **disabled, never hidden**, and every
    one of them refuses at its entry point as well, naming the
    environment. The background fetch stops too: fetching another
    environment's repository on its behalf is not watching.
  - The clone gets a workspace watcher **while, and only while, it is
    watched** (`taste_core::watcher::WatchSlot`), so the agent's edits
    reload clean buffers, restyle the tree and refresh git state — the
    same machinery as your own edits, aimed at the agent's world. Going
    back drops it rather than accumulating one watcher per environment
    ever opened.

### Center: editor

- Tabbed (`AdwTabView`): one buffer per open file. Switching never discards
  anything; closing a dirty tab asks (save / discard / keep editing).
  External changes (agents, builds) reload clean buffers in place and flag —
  never clobber — dirty ones.
- `GtkSourceView` 5: syntax highlighting, line numbers, style schemes that
  follow the libadwaita dark/light preference.
- **A file from another environment opens badged, and is the user's to
  edit.** The tab title carries the environment (`main.rs · calm-1`), and
  a save writes it into that environment's checkout, under that
  environment's own rules, as a save of Personal's file writes Personal's
  (David, 2026-10-26: "There really isn't any reason to not let humans
  leverage the other envs more directly"). Such a tab lives in *that*
  environment's tab set rather than beside the user's own — switching stows
  it and switching back restores it, selection and scroll intact
  (ENVIRONMENTS.md, "Each environment owns its editor tab set"). The
  predicate is
  *whose checkout the file is in*, not *what the tree is showing*, so a
  tab opened while watching still saves to that environment after the user
  has gone home.
  The same ownership decides what bounds a **write**: an agent's mediated
  write to a file in its own clone is checked against that environment's
  checkout and mode, not against the window's workspace — the window's
  root was the wrong wall for a file the window does not own. It also
  picks the repository the **Changes face** diffs against: HEAD's copy of
  the file is read out of the checkout the file is in, because the
  window's checkout does not carry that path at all. A left side that is
  *missing* is not a left side that is *empty*, and rendering the first as
  the second is how every diff over another environment's clone came to
  show the whole file as newly written. The tabs' **dirty dots** follow
  the same ownership from the other end: the status pass runs once per
  checkout the open tabs come from (`editor.rs::status_roots`), because a
  root nobody asks about has no entries in a map keyed by absolute path,
  and a tab whose checkout was never asked reads as clean however far its
  agent has edited it.
- `.editorconfig` (via `ec4rs`) applied per-file on load: indent style/size,
  charset, trailing-newline and trailing-whitespace policy on save. Enter
  keeps the line's indentation and Backspace takes back a level of it
  (GtkSourceView defaults both off), which is also the only moment those
  indent settings are *visible*: the whitespace auto-indent inserts is tabs
  or spaces at the width that file's config asked for.
- **A file's encoding is its project's.** Buffers are UTF-8; a file that
  is not opens in the encoding a UTF-16 byte-order mark, `.editorconfig`'s
  `charset`, or its git attributes (`working-tree-encoding`, or
  `encoding`) name, and saves back in it, byte order and BOM kept
  (`taste_core::textfile::read_text`, `encode`). A character that
  encoding cannot hold refuses the save and says which, rather than
  writing something else in its place. Only a file that is not plain
  UTF-8 asks: a UTF-8 file opens as it always did.
- **A diff is shown as the repository's attributes say** (2026-10-26),
  each answer git's own rather than a reimplementation
  (`Worktree::diff_display`): a file marked `-diff` or `binary` is a
  note, not lines; one marked `linguist-generated` is folded under its
  counts with Show Diff; and every hunk's header names the function git
  names for it — the `diff=` driver's `xfuncname`, git's built-in driver
  for `rust`, `python`, and the rest, or git's default rule — read with
  `diff -U0 --no-ext-diff --no-textconv`, so a pattern is read and
  nothing a repository names is run. A hunk only the buffer's unsaved
  edits make has no name until it is saved.
- AI inline suggestions render as grey "ghost text" after the cursor
  (Tab accepts, Esc dismisses), sourced from the active ACP agent where the
  agent supports completion-shaped prompts, or from the escape hatch.
- **Markdown is WYSIWYG, low-distraction, in place.** `.md` files open with
  the buffer itself styled from a pulldown-cmark parse: headings scale,
  emphasis renders, code sits on a subtle wash — while markup characters
  (`#`, `**`, fences, link URLs) stay present but dimmed. Dimmed, not
  hidden: hiding markers makes the cursor jump and the file lie about
  itself. The buffer content is always plain markdown; a toggle drops to
  raw source with ordinary syntax highlighting. No web engine — repo
  content is untrusted, and raw HTML in documents renders as inert, dimmed
  text.

- **A Jupyter notebook opens as a notebook, and runs in its environment**
  (2026-10-11; `notebook.rs`, `kernel.rs`, `kernel_bridge.py`). The
  `.ipynb` is the page's buffer like any file, and its JSON is the Edit
  face; the notebook face draws its cells into the same preview holder a
  Markdown preview uses, so it is double-buffered and has the overview
  strip. Markdown cells render through `markdown_view`; code cells are
  editable, highlighted in the notebook's language, and run with their
  gutter button, Shift+Enter (and on), or Ctrl+Enter (in place); outputs
  are text with its ANSI colour, Markdown, and figures — PNG and JPEG, a
  retina PNG at the width its metadata gives, and SVG, all drawn by the
  confined `taste-diagram` helper (a picture is checked against its
  format's magic bytes, sized from its own header and refused past 50
  megapixels, then wrapped as the one image of an SVG so resvg's
  memory-safe decoders unpack it there — never libpng, libjpeg, or a
  sniffed loader in this process), which is how matplotlib's and Seaborn's
  every output format is covered. HTML is named, not drawn; a DataFrame's
  text beside its HTML is what shows. A run's outputs and count are
  written back into the buffer when it finishes — one undoable edit, kept
  by a save — and only into a cell whose source is still what ran, found
  by its nbformat id when it has one. A run ends on its reply AND its
  request's idle (a figure can follow the reply); write-backs are batched,
  computed off the main thread, and spliced in as the difference only; a
  running cell is redrawn at most every 50ms, and a stream appends in
  place, a carriage return's overwrite collapsed as a terminal shows it.
  A kernel's flood is bounded at every step — lines past 64 MiB dropped,
  a bounded queue, events taken in batches with the main loop let in.
  **The kernel runs in the notebook's environment's container**, through
  `podman exec` as rust-analyzer does, and is refused when there is no
  container (David: "I expect that to happen in the sandboxed
  workspace"). **The runtime is the container's**: the launcher takes the
  first of the project's `.venv/bin/python`, `venv/bin/python`,
  `python3`, and `python` that can import `jupyter_client`, and the bridge
  — the one thing the IDE brings, a page of glue — starts the notebook's
  kernel with it and relays the Jupyter messaging protocol as JSON lines
  over the exec's stdio. The kernel's ZeroMQ stays on the container's
  loopback. It starts on the first Run, never on opening; dropping the
  page ends the bridge's input, which shuts the kernel down. A kernel that
  cannot start raises a banner whose Prompt Agent hands what it said to
  that environment's agent to fix in place (David: "give me a button in a
  banner for the editor to prompt the agent to fix what the container
  needs in place"), and the devcontainer authoring prompt says what
  notebooks need. Another environment's notebook is read, not run.
  **Interactive widgets are drawn natively** (`widgets.rs`; David: "I want
  interactive widgets to work in the preview"): the bridge relays
  ipywidgets' comms both ways, binary buffers included, and a widget
  manager keeps each model's state and draws GTK views of the core widgets
  — sliders (log and range among them), number and text fields,
  checkboxes and toggles, dropdowns, radio and toggle buttons, selections,
  buttons, labels, progress bars, Play, images, colour pickers, the
  boxes, tabs, and accordions that hold them, and the Output widget
  `interact` draws into, which takes every output whose parent its
  `msg_id` names. A change made here is an `update`; its `echo_update` is
  ignored for a key changed since, so a dragged slider does not jump
  back; `jslink` is kept here, as the protocol has the frontend keep it.
  Not a web page: a widget library's views are its own JavaScript, so one
  whose views are not drawn here (plotly's, ipyleaflet's) shows the text
  the kernel sent beside it. A notebook saved with its widgets' state
  draws them from it, unusable, until a run opens live models.
  Agents are told all of this in the MCP instructions' NOTEBOOKS section
  — what is drawn, what is not, and what the container must have — so
  they write notebooks to what this frontend does (David: "Ensure the
  agent knows about the full breadth of Jupyter capabilities we have").

### Bottom: console

The **machine room** for the environment the panes are aimed at: what
podman is holding for it, and the shells running in it. Nothing here says
what the environment IS — the Environments row in the flank names it, lights
it, and carries its actions.

- `AdwTabView` of VTE terminals, plus one fixture tab — Resources — which
  is **pinned, and therefore icon-only**. (There were three: Services —
  systemd units and their journals — was shelved 2026-09-06 for want of
  anything exercising it, and what it learned is in
  `docs/spikes/systemd-services.md`; Environment was dissolved the same
  day, see below.)
  Pinning is not decoration here: it is how `AdwTabBar` renders a page
  (icon alone, no title label, no close button, held at the left edge),
  and it never moves and never closes. The tooltip carries the words.
  Terminal tabs stay unpinned and keep short titles
  (`env · command`): a terminal's identity IS its command, and four
  icon-only terminal tabs would be four indistinguishable tabs — a
  deliberate asymmetry, noted in the code.
  The pin **travels with it.** At the consolidated rung these pages are
  grafted into the editor's one strip, where they are the same
  icon-only, unclosable pages they are here — as is the chat's grafted trio
  (`GraftedTab`), for the same reason. It comes off only for the crossing
  itself. See the responsive ladder.
- When a devcontainer is *running*, new tabs spawn inside it
  (`podman exec -it <container> <shell>`); otherwise on the host. Each tab is
  labeled with its context. A terminal opens in the **selected
  environment** when that environment has a container of its own, and in
  the workspace's own context otherwise — a clone with no container
  resolves to the host, and a shell there would claim to be that
  environment's while showing the user's files.
- **There is no pane header, and no environment tab either.** Three
  arrangements preceded this one. First the sections were an
  `AdwInlineViewSwitcher` over an `AdwViewStack` — Log, Shells, Resources
  — *inside* one pinned tab, which put a row of tab-shaped controls under
  a row of tabs. Promoting them to real tabs fixed that and left the facts
  that described the environment in a header above the strip; that header
  was deleted (2026-09-02) and its facts moved into the Environment tab's
  own content, because a page's content crosses the consolidated
  breakpoint with the page and a header has to be carried by hand. Then
  the tab itself went (2026-09-06), for the reason the two moves before it
  were circling: **every fact on it was already drawn somewhere the user
  looks more often.**

  The Environments list is the app's single namer of the selected environment
  ("The Environments list is the single top-level control" above), it is permanent,
  it is on screen at every rung, and it is where the panes are aimed
  from. So it is also where an environment's state and its actions belong.
  What went where:

  | What it was | Where it is |
  |---|---|
  | the state in words, the traffic light, "needs rebuild" | the Environments row: its light, its second line |
  | what the mode means for running and writing; the token spend; the publish ledger; the primary's claim | the Environments row's tooltip |
  | Start / Stop / Rebuild / Remove | the Environments panel's intervention bar, acting on the checked rows or the selected one |
  | Rename, Nuke, Open Review | the Environments row's `⋮` menu, per row |
  | Refresh everything (branches, published work, podman, footprint) | the Environments panel's header, beside those actions |
  | the rename / destroy panels | the Environments panel's intervention slot, under its list |
  | the review banner's Merge, and the mergedness note | the review tab in the editor, under the comparison line |
  | the build and lifecycle log, and its Tail | a document, opened from the tree's Logs section (`logview.rs`) |
  | the disk footprint | the Resources tab's tooltip |

  Two of those are more than a move. **The judgment is on the review
  tab**, which makes Merge unreachable until a file of the
  branch is open — judging before looking is what the whole review
  lifecycle exists to prevent, and a banner one click from a row and none
  from a diff was the opposite arrangement. And **the interventions open
  under the Environments list**, the subpanel whose rows they are about
  (`intervention.rs`: the files' flows open under the file list, the
  Environments list's under it — David, 2026-09-06: "at the bottom of the
  relevant subpanel"): the console kept a panel inside its own tab, one
  click from nothing it asked about, and there was never a case for a
  modal.

  Nothing is lost by the log's move. The page is seeded from the
  supervisor's own ring and fed live by the same `Event::DevcontainerLog`
  the console used to append, so a build is watchable while it runs, and
  "View Log" (`Event::ShowDevcontainerLog`) opens exactly that page.
  Following is the log page's own mode, a toggle at the end of the editor's tab bar.

  - **New Terminal is on the tab bar**, at its end, right-anchored — the
    strip it adds a tab to is the thing it acts on, and the platform puts
    "one more of these" at the end of the bar that holds them. It spent a
    round in a tab's content because `AdwTabBar::set_end_action_widget`
    is a trap taken naively: at the consolidated rung this pane's *pages*
    are transferred into the editor's strip while this tab bar stays
    behind with the pane, so a button left here is a control that quietly
    leaves the window at 960sp. **Bar furniture does not graft** — the
    answer is not to hide the button inside a page, it is for the rung
    change to install it on whichever bar is hosting the family.
    `Console::release_new_terminal_button` /
    `reclaim_new_terminal_button` hand it over and take it back, and
    `Editor::attach_end_action` composes it into a box at the bar's end
    after the selected tab's controls rather than replacing them, so it is at the
    far right end of the bar at both rungs — the same place, whichever
    bar it is. It creates a terminal in the *selected* environment at
    both rungs, and because the editor's bar says nothing about which
    environment that is, the tooltip names it ("New terminal in i-0007").
  - **The Resources tab** is the selected environment's podman objects —
    container, image, volumes with their own guarded removal — its own
    tab rather than one page of a switcher. Debugging a broken container
    build stays a first-class, visible activity — one the chat-pane agent
    can follow via the read-only `environment` MCP tool, with `resources`
    and `log` included. Its tooltip carries the footprint,
    because this is the tab that enumerates the things that size is the
    sum of.
  - **Destroy is held, not asked.** The Environments panel's bar has a
    slashed container that removes the checked environments, and it
    confirms by being held for two seconds: while held the icon gives way to a completion
    ring that fills clockwise from twelve, and the action fires when it
    closes; a release before that fires nothing and a toast names the
    hold (`holdbutton.rs`; David, 2026-09-16: "The user will confirm by
    pressing and holding the button"). (Until 2026-12-02 a second held button, a trash, deleted the selected
    issue.) The inline "Delete?" on the row
    and the console panel that enumerated the clone's unpublished work
    before offering a button are both gone; what a destroy removed is
    said afterwards in its toast, and the registry still refuses the
    primary.
  - **Nuke keeps its confirmation**, and keeps saying what it does not
    take: the container and its image go, so the next start rebuilds from
    scratch, and the clone and the named volumes stay. It applies to
    every environment including the primary — the container is the IDE's
    to rebuild, and the checkout, which is the user's, is untouched.

- **The console still owns the model.** The off-thread passes live here —
  each environment's branch and unpublished work, the user's published
  branches, the merge-base question behind the review, podman's resources, the footprint — and the fleet is assembled
  here as **pure data** (`taste-app/src/fleet.rs`) from the six places
  those facts live: registry, workspace state, chats, git, podman, proxy.
  The Environments list, gadget mode and the varlink read model render those rows
  rather than each re-deriving them, and the rows are unit-tested as data.
  Two things are never computed on a render: the per-environment git pass
  and the footprint (a directory walk plus each volume's mountpoint). Both
  run off-thread, cache, and refresh on demand — a state event must not
  cost a `du`.
- **Every shell is a console tab; there is no separate roster listing.**
  `taste_core::shells` is unchanged and still complete — the user's own
  terminals (interactive, registered when the console spawns them —
  closing the tab is how they end, so there is no Kill button hijacking
  them), the agent's ACP terminals and `ide_exec` mirrors (read-only,
  Kill in the tab's own header where there is a process to signal), and
  the build/lifecycle stream, which is the roster row an environment
  wears while it is building itself — but the
  console stopped rendering it as a second list once every shell already
  had a tab of its own. Ownership and exit status read off the tab
  itself instead: an indicator badge marks a tab that is not the user's
  own, and a tab whose process has exited is marked exited and keeps its
  output on screen until the user closes it by hand — nothing auto-closes
  it on a countdown any more. `ShellRoster` still backs fleet counts and
  the varlink read model; only the console's UI listing of it is gone.

### Right: AI chat

- **The chat's width is never computed from its content.**
  `chat_column.rs` answers a horizontal measure with constants —
  `MIN_WIDTH` 320, `NATURAL_WIDTH` 420 — and clips what does not fit
  (David, 2026-09-06: "you should never force the chat wide like that. We
  will cope with rendering issues if the chat is too narrow… that content
  will change all the time"). The responsive ladder's thresholds are the
  sum of the panes' minimums, and GTK sums whatever refuses to fold —
  revealers measure unrevealed children, stacks every page, dropdowns
  their selected item — so every new kind of card was another way for the
  window to flip to a narrow rung while sitting still, and for the chat to
  take width from the editor. Never add a width request or a
  non-wrapping widget in the chat expecting the pane to widen, and never
  derive a chat width from content anywhere, including in whatever the
  chat grafts into the editor's strip. Measure with `TASTE_MEASURE_MIN=1`
  (with `TASTE_PROBE_CHECK=1 TASTE_PROBE_CHAT=busy`, or it measures the
  empty page).
- Session view over `taste-acp`: streamed agent message chunks, tool-call
  cards with expandable detail, plan display, permission prompts rendered as
  inline libadwaita banners (approve/deny), file-diff previews for
  agent-proposed edits.
- **Context attachments**: a "+" menu queues the current selection, the
  active file, any file (embedded text resource), or an image (base64) as
  prompt content blocks, shown as removable chips until sent.
- **Stop** cancels the in-flight turn (`session/cancel`); the prompt
  resolves with `Cancelled` rather than being torn down. The IDE ends the
  turn's own work at the same moment rather than leaving it to the agent
  (`taste_core::calls`): every IDE tool call that environment's agent has
  in flight answers at once that the user stopped it, and what the call
  started is stopped where it runs — an `ide_exec` command and its
  children, by the run's mark in the container; a task run that `task_run`
  started and is still waiting on; a search's `rg`. Work an earlier call
  handed back to run on — an `ide_exec` that returned a handle, a task run
  whose `task_run` answered — is the agent's, and Stop leaves it; the
  console's Kill and the Tasks section stop those. The same ending follows
  an MCP client's `notifications/cancelled` for one call, which is not
  answered, as the protocol asks. Every path that cancels a turn (Stop,
  Ctrl+Stop, a held Stop, a message fast-forwarded past the turn) does
  this, because the session reports each as `TurnCancelled`.
- **The header's tabs** are Chat, Subagents, Utilization, and the gear's
  Settings: four flat toggles in one group, the transcript under the other
  three as an opaque shade (an overlay, never a stack, so the transcript
  stays allocated at its width), each glyph in-tree and never tinted, a
  state riding as a dot in its corner — the gear's link, the bars' room,
  and the Subagents glyph's green "running". The agent's name beside the
  gauges stands whole or not at all (`chat/shy.rs`): with four tabs the row
  asked for more than the column's 320px floor, and the column clips.
- **Subagents** (`chat/agents_tab.rs`, `chat/subagents.rs`): the
  subagents this conversation's agent has running or has run, the running
  first and then the rest, newest first — each with its description, its
  type, how it stands, how long it ran (ticking while it runs, and once it
  has ended only as Claude Code reported it), its latest step while it
  runs, and what it spent where that is reported; a row opens onto a page
  of its facts as property rows, its report (or why it failed, or what its
  launch returned), its prompt, its own steps, each a click to its place in
  the transcript, and Show in Transcript for the launch. It is the model's
  (`Model::apply` reads every tool call into it), so a restore lists what
  the live conversation did, and `TASTE_PROBE_CHAT=roundtrip` compares the
  two. It shows what the pinned adapter reports and nothing it would have
  to guess, which, to a client that takes none of its native-subagent
  extensions, is: the `Agent` (once `Task`) call and its `rawInput`
  (`description`, `subagent_type`, `prompt`, `run_in_background`); the
  subagent's own tool calls, stamped `_meta.claudeCode.parentToolUseId`,
  but not its prose; Claude Code's account of the launch in
  `_meta.claudeCode.toolResponse` (for a foreground one `agentType`,
  `resolvedModel`, `totalDurationMs`, `totalTokens`, `totalToolUseCount`,
  `handbackReport`; for a background one `isAsync`, `agentId`,
  `resolvedModel`), absent from a `session/load` replay; and
  `_meta.claudeCode.nonExecutionKind` on a launch a cancel interrupted,
  which reads as stopped. A background subagent's end is reported by
  nothing but its `SubagentHandback` call (its `rawInput.message` the
  report, its `toolResponse.success` the delivery): Claude Code's
  `task_notification` frame reaches only a client of the adapter's native
  subagent sessions, and the `<task-notification>` message is not sent —
  one an older adapter's replay did send is still read. Since the adapter
  holds a turn open until the subagents it started have ended, one still
  unreported when its turn ends is listed as Ended, how unknown; one
  running when the user stops the turn, as Stopped. No cost, and nothing to
  stop one subagent with: ACP has no such request, and Stop cancels the
  turn, which ends them.
- **Utilization**: session-cumulative token usage (in/out/total/cached)
  from each turn's response renders in the pane footer. Account-level
  quotas (5-hour/weekly limits) are not modeled by ACP; agents announce
  those in-band. (Behind the crate's `unstable_end_turn_token_usage`
  feature until it stabilizes.)
- **A conversation left idle is compacted before its cache goes cold —
  by the adapter.** `claude-agent-acp` (since 0.101.0) compacts a quiet
  session shortly before its one-hour prompt cache expires, so the next
  message sends a summary instead of reading the whole conversation again
  uncached: Claude Code's own `idleCompaction`, which Claude Code arms only
  for attended sessions and so never under the SDK. The adapter decides it
  from what only it sees — the cache's TTL off each response's usage, the
  rate-limit status, a timer that lapsed while the machine slept — and the
  IDE does nothing but draw it. From 2026-11-10 to 2026-11-14 the IDE ran
  its own copy of the feature and turned the adapter's off; that is gone,
  and the settings merge (`taste_acp::relocate`) takes the `idleCompaction:
  false` it wrote back out of every agent's home (David, 2026-11-14: "One
  minute of different is a terrible reason to keep a different
  implementation"). A compaction step reads by what it freed, from the
  counts the adapter reports in its `rawOutput` for every compaction
  ("Compacted · 504k of 612k tokens freed"), and the adapter's own idle one
  as "Compacted while away", by its `trigger: "idle"`.
- Agent picker (Claude Code / Gemini / Copilot / custom command) is a
  dropdown; switching agents starts a new session, never a new window.
- **One composer — Dispatch — under the chat, for everything the user
  writes**
  (`compose.rs`, 2026-09-07; David: "a universal composition and dispatch
  box … only has one position in the interface"). A section of its own
  under the chat — header, collapse, the left column's shape — holding
  the field, the chip row, `+`, the microphone and two buttons, one per
  destination, each sending straight there (2026-09-08; David: "each
  dispatch option to have its own button under the compose box that
  directly sends"): **Send to Chat** is the pill, rightmost, where Enter
  and the controller's A go; **Commit** stands beside
  it and is a HOLD — F6 or Y held commits, and a tap only lights the
  button (`pulse`) — because a slip must not commit a prompt. (Until
  2026-12-02 a **To backlog** hold, F5 or B, filed an issue.) Autodetection was rejected outright (a commit message
  and a prompt look alike); so was a sticky mode, which a half-typed
  prompt would be sent by (the segmented switch of 2026-09-07 went the
  same day); so were modifier-Enter chords, which a controller has none
  of. Ctrl+D focuses — the pair to Ctrl+F and Find, a tap to focus and a
  hold to talk on both.
  `availability(destination, draft, surroundings)`
  is the one rule for what a destination can take — Commit needs a staged
  index, no partial selection and no image; Chat
  needs a chat — and a destination that cannot is disabled with the reason
  as its tooltip, never hidden. Everything that used to own a field points
  here instead: the Staged view's hint
  row (with the chat's suggested message a click away), the chat pane
  itself, whose composer this replaced. The transcript's Stop moved to its
  working row. At the consolidated rung, where the chat is a tab in the
  editor's strip, the composer moves under the centre column at full
  width: one position still, every destination still.
- **A game controller is a first-class way in** (`controller.rs`,
  2026-09-07; David: "a game controller as an accessibility option for
  driving focus and controlling things"). Read straight off evdev — GTK
  has no gamepad API — on a thread of its own, published as
  `Event::Controller { button, pressed }` through the bus, mapped to the
  Xbox layout by the kernel's own names (`BTN_SOUTH` is A). The window
  answers: tap X focuses the composer and a hold talks into it; A sends
  to the chat, Y held commits (a tap lights the button);
  Start is Ctrl+F (and held, speech to
  search); LB/RB step search's sections like Tab; the D-pad steps results
  while a query stands and A opens one, and steps the Environments list otherwise;
  the triggers (read as axes on xpad, a pull past halfway is the press)
  step the Environments list whatever stands, as Ctrl+↑/↓ do from the keyboard,
  through the rows the filter and the query leave on screen, in their
  order; the logo button held is F1. Holds are one gesture
  everywhere (`compose::Hold`, 350 ms): a tap and a hold on the same key
  are two different requests, told apart on release, and two taps within
  350 ms are a third — clear the box — told on the second press. What is
  said joins the field at the cursor, never replacing it. The Flatpak asks for
  `--device=input`, the self-hosting run mounts `/dev/input`, and with
  neither the thread finds nothing and says so once.
- **Hold F1 and every key shows itself, in the same bubble** (`reveal.rs`,
  2026-09-07; David: "always use a callout box (like a comic speech
  bubble) … That way, the size of the UI element doesn't dictate its
  prominence"). A layer over the whole window, `gtk::Fixed` in a root
  `gtk::Overlay`, on which each registered target gets a card in the
  accent with a pointer at it, above or below as registered; two that
  would land on each other stack away from their targets. Keys are drawn
  as keycaps (`[Ctrl+F]` in the label text) and controller buttons as
  generic glyphs (`(A)`: a letter in a ring; the shoulders and D-pad in
  rounded boxes), so a bubble reads like the hardware. Nothing in the
  window points at it: the title bar carried an "F1 for shortcuts" button
  for a day and it went (David, 2026-09-08: "just drop the F1 for
  Shortcuts thing in the header bar") — the header is the search box's,
  and its Tab strip was being drawn straight over the words. The
  shortcuts dialog under the menu is where F1 is written down now. The
  bubbles are still the ONLY place keys and buttons are written: not
  in the Dispatch panel, not in a ghost row, not in a tooltip (2026-09-08:
  "don't put keyboard/controller stuff in tool tips, either. just let F1
  do the job") — the shortcuts dialog under the menu lists what F1 cannot
  point at. Drawn in the
  window on purpose, not as popovers: popups are surfaces of their own,
  take grabs, and cannot appear in the window's frame — which is also
  why `TASTE_PROBE_REVEAL=1` can photograph it. The layer takes no clicks
  and empties on release; nothing about the reveal is interactive.
- **The chat's width is its own, never its content's** (`chat_column.rs`,
  2026-09-06). The column answers the width question with two constants —
  a 320px floor and a 420px natural — whatever is inside it, and clips
  content that asks for more. A transcript, a permission card, a settings
  shade, a pasted path: none can widen the pane, move the divider, or
  raise the responsive ladder's thresholds, which are the sum of the
  panes' minimums. The rule came from watching those thresholds move
  while the window sat still: a `GtkRevealer` measures its child whether
  or not it is revealed, a `GtkStack` its every page, and each new card
  was a new way for the chat to take width from the editor. We cope with
  a chat that renders badly when narrow, never with one that takes width.
  The same wrapper goes around the usage and settings faces when the
  consolidated rung grafts them into the editor's strip, because an
  `AdwTabView` takes its minimum from its widest page.
- **The transcript is a timeline, and it is dense** (`chat.rs::append_step`,
  `chatdoc.rs`, 2026-09-07). Claude Code's shape: the user's prompts are
  full-width boxes, and everything the agent does under one — prose, a
  thought, a tool call, the plan — is a step on a rail of connected dots,
  the line running from the prompt's box to the first dot and on to the
  latest (Claude Code starts it at the first bullet; here the prompt is
  where the turn starts, so the line says so).
  The dot carries the state in the traffic light the environment rows
  already speak: green for a call that finished, red for one that failed,
  amber while a permission question about it is open, the spinner while
  it runs; prose and asides keep a neutral dot. A tool call is one line
  plus a dim digest (the last line a command printed, `+12 −3` for an
  edit) and opens on a click. Nothing huge is drawn whole: a prompt, a
  response, a command's output, a tool's result and a diff each show a
  head and say how many lines they left out, and the whole of any of them
  opens as a read-only tab in the editor's strip (`editor.rs::open_document`),
  keyed so a second click finds the first tab. A clipped prompt's box is
  itself the click, and the clipping is done to the text, never with
  GtkLabel's line limit, which Pango applies per paragraph and so lets a
  pasted diff through whole. The transcript reads a step smaller than the
  window's text and its code a step smaller again, which is the scale a
  chat is read at — with Claude Code's air: a gap between steps and a
  wider one under a prompt, the rail's line running through both
  (2026-09-08: "chat should be a lot airier"; a CSS line height was tried
  and cut the last line of capped labels). A reply's first line carries
  no spacing above it, whatever the markdown made of it, so it centres on
  its dot; and the list keeps room under its last row while the jump
  banner or the open-item pill floats over its foot. The blue that
  says a step's document is the tab in front lands on the step's own text
  column and on a prompt's card, never on the row, whose edge with the
  rail is nobody's boundary ("tint the existing boundary, not … a bigger,
  not matched boundary"). Commands are Claude Code's IN/OUT pair. A diff is side by side when two unwrapped columns of its
  longest line fit the width the block is given, and one unified block
  — each change's removed lines, then its added ones — when they do not;
  the block decides from its own allocation and redecides as it changes,
  and the editor page is always side by side, scrolling sideways. Side by
  side carries each file's own line numbers in a gutter and emphasizes
  the words that changed within a paired line, over the line's wash — VS
  Code's diff, in libadwaita's materials. The same view is the editor's
  Changes face and a review tab's diff (`editor.rs::render_changes`),
  which decide the layout from the pane's width the same way.
- **Every floating jump is one pill** (`inset.rs`, 2026-09-07). A
  scrolling area with somewhere to take you — the chat's newest message
  or the item open in the editor, the Environments list's top, a log's end — says
  so with the same OSD pill, an icon and a word, floating inside the area
  on the edge it points at and set in by whatever is pinned there (the
  chat's pinned prompt). Nothing scrolls on its own: an item lit as open
  in the editor stays where it is, and the pill is the way to it.
- **One chat per environment, and the pane shows the selected one's**
  (`chats.rs`). There is no tab strip: a chat *is* an environment's
  conversation, so a strip of them was a second environment switcher
  sitting beside the real one and able to disagree with it about where
  you are. The pane is a `GtkStack` of chat panes keyed by environment,
  and the Environments list's selection chooses the visible one — see
  "The Environments list is the single top-level control" above.

  **Permissions are the agent's mode, not the IDE's switch.** The chat's
  mode defaults to `auto`, which is Claude Code's own shipped default on
  Pro, Max and Team: a second model — the classifier — reviews each action
  in the user's place, auto-approving read-only work and edits inside the
  working directory, sending the rest for review, and still prompting for
  anything a rule or a `requiresUserInteraction` tool insists on. The IDE
  matches that default deliberately (David, 2026-09-09: "I want the latest
  VS Code Claude Code default as the default").

  Beside it the IDE has one switch of its own, and it is an override
  rather than a policy: it answers yes to whatever the mode escalated. It
  used to be called "Auto-approve" and sat above a dropdown reading
  "Auto", so it read as the same feature — the reviewer — when it is the
  thing that turns the reviewer off. It is "Skip all prompts" now, says
  what it overrides, and the dropdown wears a "Permissions" heading. (It
  still sits above the control it overrides, which is the order the static
  rows are built in.)

  The IDE's own must-ask class rides on the documented MCP field:
  `devcontainer_reload` carries
  `_meta["anthropic/requiresUserInteraction"]`, so it prompts in every
  mode, is never skipped by an allow rule, and is offered no "don't ask
  again" — which is "configuration authority is execution authority" said
  where the client can act on it, rather than a refusal the IDE issues
  after the fact. `publish` is deliberately not in that class: it writes
  only the environment's own branch of record, which is the environment's
  to rewrite (below).
  Neither is `environment_destroy`, destructive as
  it is: the field is static and per-tool, so it would ask on every
  call — the reclaim of an environment the user has already merged
  included — and it asks for itself instead, in the IDE, on the
  force path, naming what dies (ENVIRONMENTS.md → "What replaces the
  confirmation dialog").

  **"Don't ask again" is the third answer, and the project keeps it**
  (`taste_core::standing`, i-0025). Annotations were not the whole of the
  read-only complaint: Claude Code gates MCP tools on the user's allowlist
  *before* the auto classifier runs, so `readOnlyHint: true` does not
  exempt them, and the client's own answer to that is a third permission
  option the IDE never showed. The card built one allow and one deny
  button out of `allow_option`/`reject_option`, which prefer the one-shot,
  so an agent offering yes, yes-and-don't-ask-again, and no had the middle
  answer dropped. It now renders one button per option the agent offered
  and sends the one the button says (`session::card_options`,
  `session::option_of_kind`); `allow_option` is unchanged, because the
  skip-all-prompts override takes it and approving a call is not
  rewriting the agent's standing policy.

  The card is a wrap box rather than a row. The pane's minimum is 320px
  and an agent's own wording for a standing answer is a sentence, so at
  the narrow rung the answers drop to a second line instead of the
  meaning dropping behind a disclosure arrow — a standing answer hidden
  under one would be dropped a second time, more politely. Order is the
  card's own: refusals left, approvals right, each standing answer just
  outboard of the one-shot it strengthens, which keeps the suggested yes
  rightmost and leaves the everyday two-option card exactly where it was.

  **Where the standing answer lives is the whole of the second half.** An
  agent that is told "always" keeps it in its own world, and an
  environment is a clone with its own agent process and its own agent home
  — and in this IDE it cannot even do that much, since an agent's cwd is a
  read-only stub (`taste_acp::sandbox::ensure_workspace_stub`) and it has
  no project to persist into. With eleven environments restored at startup
  an answer given once would be given eleven times, and again for every
  environment `environment_create` makes tomorrow (David, 2026-09-13: "Ensure
  that any 'don't ask again' policies get encoded for the project —
  including all environments").

  So **the IDE holds the policy and answers for every chat**. It already
  mediates every permission request, from every environment, in one
  process, so a standing answer is in force the moment it is given; it
  survives a restart in the workspace's own state file, which is per
  project and shared by every environment in it; and it is agent-agnostic,
  which matters because ACP serves Gemini and Copilot too. A standing
  answer is checked before the skip-all-prompts override and before the
  card, because a specific instruction outranks a blanket one — which is
  the direction that counts for a standing *no*.

  Two things come before even that. **Reading where it runs is never
  refused** (`taste_mcp::never_refused`; David, 2026-10-03: "We should
  never deny 'read where it is running'"): the `environment` tool carries
  nothing of the user's and is how an agent orients itself, so the IDE
  answers it yes before any standing answer or card, and no standing no
  can stand in its way. And **a question waits its turn**: a request that
  arrives while a card is up queues behind it, and comes back through the
  whole path — never refused, asks nobody, standing answer, card — when
  that one is answered, so a "don't ask again" given on the first can
  settle the second. It used to displace the card on screen instead,
  whose dropped reply went out as cancelled, which Claude Code reports to
  its model as the user refusing the call: two tool calls made at once
  cost one of them a refusal nobody gave. A turn that ends with questions
  still waiting cancels them all, and the permission log says that nobody
  refused them.

  The other candidate was for the IDE to write `.claude/settings.json`'s
  `permissions.allow`, and it is **not** built. It would work: `.claude`
  is in `policy::agent_context_scope` and is bound into every agent's
  stub, so the client would read it. Four reasons against, and the next
  reader should weigh them rather than assume. It is one client's file,
  and the abstraction here is ACP. It arrives late — a running environment
  would not see it until `update_from_main` and a respawn, and a new one
  only at clone time, where the IDE's own answer is in force at the click.
  It is a commit the user did not make, in tracked files, surfacing as a
  dirty tree in every environment and in review. And it puts the project's
  permission policy inside the checkout, which is the one thing an agent
  can write: `write_allowed` does not protect it (it bounds writes
  *through* the IDE, and in container mode `ide_exec` is a shell with the
  workspace writable), so the file that says what the agent may do would
  be a file the agent may widen. What protects the book instead is that it
  is not reachable at all — it lives beside the rest of the workspace's
  state under `$XDG_STATE_HOME`, outside every checkout, and the only code
  that writes it is a permission card's click handler. The two mechanisms
  are not exclusive and this is not a closed door: if the per-call round
  trip ever shows up as latency, the IDE could *also* write the allowlist
  — still the IDE, still at the user's click, still naming the file.

  The grain is the tool, and only the IDE's own. A read is a read whatever
  its arguments, which is what the complaint was about; `ide_exec` is
  where that stops being true, so a standing *yes* is refused for it and
  for anything else `taste_mcp::protocol::effect` calls destructive —
  "always allow `ide_exec`" is not a permission about a tool, it is a
  shell with no gate — and refused for a `requiresUserInteraction` tool,
  since a server that tells the client a tool is offered no "don't ask
  again" may not keep one behind the client's back. A standing *no* is
  refused for nothing, because refusing is never a widening; that is the
  asymmetry and that is its reason. Another server's tools are keyed on
  nothing at all: the effect table is a judgement about this server's
  tools, and the IDE has no business ruling on GitHub's. The card says
  which of these is happening under its buttons, before the answer is
  given, and the chat's settings shade lists what the project has settled
  with an undo on every row — a policy with no way to see or revoke it is
  a trap.

  That list is per chat only in the sense that every chat shows the same
  one. The answers are the project's, so the coordinator's own shade lists
  and revokes an answer given in any environment, and nobody has to visit
  an environment's tab to take back a policy it happened to be asked in
  (CLAUDE.md → "Supervision happens at the orchestrator level"). What
  scales with the size of the fleet here is nothing: one list, one place,
  however many environments are running.

  A chat carries its session, transcript, model, permission mode
  and its skip-prompts override — its prompts arrive from the universal composer below
  the pane, which is not the chat's — and `ChatPane` takes its environment at construction
  and never re-aims: there is no "give this chat an environment" row any
  more, because a chat is born in one. The invariant is enforced where it
  cannot be forgotten — `ChatEntry::environment` is required and
  `WorkspaceState::set_chat` is keyed by it, so a second write for one
  environment is an update rather than an addition (state v5; a v4 file is
  discarded rather than merged, since nothing in it says which of two
  conversations an environment keeps).

  Chats restore **lazily** and, once alive, stay alive: a remembered chat
  arms its session id and connects the first time its environment is
  selected, and selecting away never disconnects it — the pane goes on
  streaming into widgets nobody is looking at and comes back mid-sentence.
  The window addresses the **visible** chat (sign-in completion, the
  destroy-session toast, commit-message suggestions, the `chat` / `chat.*`
  ui-probe targets), and `Chats::selected()` is an `Option`, because an
  environment need not have a chat at all.

  **An environment with no chat offers to start one**, and that is the
  only way a chat is made by hand. Making another chat means making
  another environment — the panel's New environment (`environments.rs` —
  one creation path, shared with `environment_create`).
  Destroying an environment destroys its chat with it: there is nowhere
  else for a conversation to live.

  The container is still **not** started on creation (environments are
  lazy, and starting one runs its config's lifecycle commands — the user's
  call, through the existing reload gate).
- **The coordinator is the primary environment's chat.** The user's own
  chat — the one in the primary, whose checkout is the user's — serves
  the orchestration tools that act on its *environment socket*:
  `environment_create`, `environment_move`, `chat_send`, `review_merge`, and
  `environment_reinstantiate`, plus the removal, `environment_destroy`,
  which is `environment_create`'s opposite; no other socket
  lists them, and every arm re-checks the socket rather than trusting the
  list.
  The reads (`chat_status`, `chat_transcript_tail`, and the fleet itself
  through `environment_list`) are every socket's: any
  agent may look at the fleet, another chat's status and transcript tail
  included, which is read-only and simplifies coordination; the tail's
  description says whose words they are. Nothing designates the
  coordinator and nothing is persisted for it (David, 2026-09-06: "no
  configuration otherwise"). It used to be a switch, insensitive on the
  primary because the primary's socket was shared by every unbound chat;
  one chat per environment removed the last unbound chat, and with it the
  reason. The chat header marks the coordinator with a quiet glyph beside
  the conversation's name.

  The coordinator is told what it is for at `initialize`, on top of the
  paragraph every agent gets (work where you are; other environments are
  separate container stacks, made only when the user asks): listen first,
  make a change the user asks for here, in their checkout, start another
  environment only when the user asks for one, offer one when fully
  separate container stacks would help, and otherwise do the work in the
  user's own environment. When an environment's branch of record has work
  to take, the brief is to read it in the user's checkout and merge it
  with `review_merge`, or steer the agent if it fails. Nothing wakes the
  coordinator for a review any more: until 2026-12-02 an environment
  flagged for review (`EnvironmentReviewChanged`) sent the primary's chat
  a prompt, and the coordinator kept an issue queue in the user's order
  (David, 2026-12-02: "update agent instructions to tell it to only create
  additional envs by request, though it's welcome to offer them if it
  thinks fully separate container stacks would be helpful."). The
  coordinator's authority is the fleet's in full; the one line is the
  push to the remote, which is the user's — and structural (no push route
  in the sandbox, no git credential in the proxy), not a rule the brief
  asks it to keep.

  A sub-chat created by the coordinator is created in the background: it
  does not steal the selection, its permission prompts go to the *user* in
  its own environment (which lights that row in the panel), and the user
  can take it over by selecting it. The coordinator has no tool for
  answering those prompts; `chat_status` reporting `awaiting-permission`
  is how it learns to ask the user instead. The pane keeps a bounded
  plain-text mirror of its transcript for `chat_transcript_tail` —
  forgetful at the front, and it counts what it forgot, so a truncated
  view never reads as a quiet agent.
- **The permission mode belongs to the chat, not the process.** Each chat
  re-applies its mode (default: the agent's `auto`) to every session it
  connects — fresh, restored, or respawned after a crash — through the
  session-modes state where the agent advertises one and its `mode`
  config option where it does not. The choice is persisted per chat, as
  the model and the client-side auto-approve switch are.
- **The model is a drop-down of what the agent advertises**, every value
  in the agent's own order under the agent's own labels — Copilot's list
  spans vendors and has no ladder to slide along (David, 2026-09-06: "this
  model slider is awful for Copilot's approach to models. Let's switch to a
  drop-down that lists them all"). A chat's remembered model is one agent's
  value: re-applied only if the session advertises it, and forgotten
  otherwise, so switching a tab to another agent runs that agent's default
  instead of sending it a model id it has never heard of. The agent's own
  `/model`, typed in the chat, is a choice the same way: the model the
  session reports after it is remembered as a pick from the drop-down is.
  Kept only on the session, it lasted until the next respawn, which put
  the old choice back (David, 2026-11-11). Only after the user's `/model`:
  a switch the agent makes on its own, a fallback from a model that
  refused, is the session's and not the chat's.

## ACP client (`taste-acp`)

- Wraps `agent-client-protocol` (Zed's Rust implementation).
- **Agent registry**: a small curated table of known agents — display name,
  spawn command, args, sandbox-bind paths, and how to sign in when ACP
  cannot. **Claude Code is the first-class, default agent**; Gemini CLI and
  GitHub Copilot are supported alternatives held to a very-good bar. No
  extension mechanism: new agents are added in-tree.
- **Sign-in is a terminal.** An agent that advertises an ACP `Terminal`
  auth method gets its login TUI run in a console tab, in the agent's own
  confinement and home, and the tab's clean exit reconnects the chat. An
  agent that advertises none but signs in from inside its own CLI
  (Copilot, Gemini) carries a `LoginHint` in the registry — the same
  pinned package without the ACP flags, in its **device-code** mode, and
  what to do in it — and the chat opens that in the same tab, the auth
  terminal, instead of sending an `authenticate` the agent can only fail
  (David, 2026-09-06: "It ought to leverage a new terminal"). Device code,
  never a browser callback: a CLI's web flow listens on a loopback port for
  the redirect, in the login's network namespace, and the browser is on
  the host, never reachable from the environment's own container, which
  is where the sign-in runs (`relocate::relocated_login_command`). Only an agent with neither is asked over ACP.
- **Session model**: `AgentSession` owns one ACP session; exposes
  `prompt()`, a stream of `SessionUpdate`s, and cancellation. Sessions
  survive devcontainer transitions because nothing in them references the
  container.
- **Every agent is aimed at one environment.** `AgentAim` is that binding
  in the shape a spawn takes it — the environment's checkout as `cwd`, that
  environment's MCP socket (and the bridge command spelled around it), and
  that environment's mode — computed together from one id so no caller can
  pair one environment's socket with another's working directory.
  `AgentClient::spawn_aimed` is the IDE's entry point. Two things follow
  from the `cwd` and are invisible at the call site: the **stand-in
  workspace is keyed by checkout**, so each environment's agent gets a stub
  carrying its own clone's `CLAUDE.md`; and **`write_allowed` is evaluated
  against that `cwd`**, so a bound chat's writes are bounded by its clone
  and its mode. The aim is not the confinement: relocation decides that
  separately and identically for both modes (`ENVIRONMENTS.md` →
  Relocation), which is exactly why a chat can move between the two
  topologies and keep its conversation.
- **Client-side services**: taste-ide implements the ACP client callbacks.
  Both filesystem directions are declared and served, because the agent has
  no workspace of its own — this *is* its filesystem, not a shortcut past
  one.
  - `fs/read_text_file` — answered from the editor's open buffers, so the
    agent reads what the user sees, unsaved edits included. Falls back to
    the disk; a read degrades to slightly-stale, never to failure.
  - `fs/write_text_file` — checked against `write_allowed`, then applied by
    the editor. An open file takes the edit through the user's own buffer
    — as the lines that differ, one step of their undo history, their
    unsaved typing kept — and is saved, typing and all: the agent read
    that typing, so the disk then holds what it believes it wrote, and its
    next shell command reads that. This is how VS Code's own agent edits
    (David, 2026-10-05); until then a file with unsaved edits had its disk
    written behind it and the conflict bar asked. Unlike a read, a write
    does not fall back on timeout — the editor may already have applied
    it, and the honest answer is an error the agent can retry (the request
    carries whole file contents, so a retry is idempotent).

  The pinned Claude Code adapter calls neither: it reads and writes with
  Claude Code's own tools, natively. So the same two paths are also MCP
  tools — `ide_read_file`, `ide_edit_file` (an exact replacement, the
  contract of Claude Code's Edit), and `ide_write_file` — and Claude
  Code's own Read, Edit, Write, and MultiEdit are turned off through its
  documented `permissions.deny` setting, merged into the agent's
  `~/.claude/settings.json` as it starts (`taste_acp::relocate`). An edit
  through them is drawn as Claude Code's own edit is, a diff, and asks
  as one does: unasked in a mode that accepts edits, on the card
  otherwise. What still reaches a file behind the editor's back — a
  `sed`, a `git checkout`, a build — arrives through the watcher, and an
  open file it changes is reloaded the same way, as one undoable step.
  - Permission requests (surfaced in the chat pane) and terminal creation
    (surfaced as console tabs). A permission or questions the agent takes
    back with `$/cancel_request` — the pinned adapter does when the call it
    asked about stops mattering — come down unanswered and are logged as
    withdrawn, never as refused (`SessionEvent::Withdrawn`).

  A tool call is told apart by its programmatic `name` (stable in ACP since
  2026-09-17) and by its title only when the agent sends none
  (`chat.rs`, `call_key`): a title is words for people, which the adapter
  chooses and the IDE itself rewrites for an edit, so a shell command titled
  like one of the IDE's tools must not be read as that tool — not for its
  card, and not for a standing answer.

  `session/close` is not sent. Each chat's agent is a process of its own,
  which ends with the chat's connection to it (the SDK closes its stdin and
  kills its process group if it lingers), so there is nothing left for the
  close to free; it is for an agent that serves several sessions, which an
  agent host would (`docs/spikes/agent-host.md`).

  Both handlers run with the IDE's privileges, not the agent's, so each
  enforces the workspace boundary itself rather than assuming a mount does.
- **Escape hatch**: `trait EmbeddedAgent` mirroring the session model's
  surface, for direct Agent SDK embedding when ACP lacks a capability.
  Kept deliberately thin; anything that graduates into ACP moves there.

## Devcontainer supervision (`taste-devcontainer`)

**One supervisor per environment, not one per workspace.** An
`EnvironmentRegistry` owns them: the **primary** environment (the main
checkout, always present, holding the workspace's own `ExecContext` — which
is why terminals and `ide_exec` are unchanged) plus any number of named
environments, each rooted at its own git clone under
`$XDG_STATE_HOME/taste-ide/environments/<workspace-key>/<env>/repo`. The
lifecycle mutex, drift flag, running hash, log ring and config watcher are
per-environment by construction rather than by threading an id through a
singleton. The primary is the environment with the reserved slug
`primary`, not a special case. See `docs/ENVIRONMENTS.md` for the design of
record; per-environment MCP sockets and the chat↔environment binding,
relocation and the fleet view have all landed there since.

An environment whose checkout is a **clone** gets
`ExecContext::for_cloned_environment()`, which never inherits the
self-hosting "the IDE's own container IS the environment" flag. That is
true of the primary alone — its checkout is what that container has
mounted. A clone is in safe mode until its own supervisor starts its own
container.

State machine, per environment:

```
NoConfig → ConfigDetected → Building → Starting → Running
                 ↑______________________________↓
                     ConfigChanged (pending)
```

- **Naming and labels.** Every podman-visible string is derived in
  `taste_core::environment` and nowhere else:

  | Resource | Name |
  |---|---|
  | Container | `taste-<workspace-key>-<env>` |
  | Image | `taste-img-<build-hash12>` — keyed by config content, **shared** across environments that hash the same |
  | Agent home volume | `taste-env-<workspace-key>-<env>-home` |
  | Repo-declared volume | `taste-env-<workspace-key>-<env>-cfg-<declared>` |
  | MCP socket | `<container>-mcp.sock` (one per environment) |
  | Channel endpoints | `/tmp/taste-ide-<env>/{mcp,auth}.sock` — **inside** that environment's container, bound by its agent host, never mounted from the host |
  | Build staging dir | `<container>` |

  Containers and images carry `taste.workspace=<key>` and
  `taste.env=<slug>`; containers additionally carry `taste.config-hash`.
  **Reconciliation and resource listing enumerate by those labels, never by
  a name lookup** — a name is only what some build of the IDE happened to
  compute, while the labels are the container's own claim about what it is.

  Two hashes, deliberately: the **config hash** (config files *plus* the
  IDE's own mounts) answers "is this container stale?" and is therefore
  per-environment; the **build hash** (config files alone) keys the image,
  so N environments running identical config share one image instead of
  each holding a copy. Volumes go the other way — a repo declares a volume
  with a verbatim string, so each environment's is namespaced or two agents
  would build into one cache.

- **Old-scheme resources are removed, not adopted.** At startup the
  registry sweeps this workspace's containers and images from the
  single-environment naming scheme (`taste-<key>`, `taste-<key>-image`,
  recognised by that name *and* the absence of a `taste.env` label) and
  reports the removal once, as a toast and an app-log line. Other
  workspaces' resources, and anything claiming an environment, are left
  alone. This is the alpha compatibility posture applied to podman state.
- **Events name their environment.** `DevcontainerState`,
  `DevcontainerPendingChanges` and `DevcontainerLog` all carry an
  `EnvironmentId`. There is no untagged variant and no default: a
  subscriber compares the tag and drops what is not its environment's. The
  window's panes speak for the primary, so that is what they filter to.
- **Discovery**: `.devcontainer/devcontainer.json` (and the other spec'd
  locations), resolved against *that environment's* checkout — which is
  what lets one config serve N environments with no conditionals.
  Parsed leniently (JSONC).
- **Change detection**: content hash of the config and everything it
  references (Containerfile, compose files, build context inputs). A
  `notify` watcher re-hashes on change; a mismatch with the *running*
  container's recorded hash raises `PendingChanges`.
- **Pending changes UX**: the environment's row in the Environments list — its light goes
  amber and its subtitle says "needs rebuild", with Rebuild on the panel's
  bar. No banner: a drifted container is a running one, and the row is
  the one place that says so (David, 2026-09-06). The same state is exposed
  via MCP so the agent can see it and ask for the reload.
- **Lifecycle**: direct rootless-Podman drive (`podman build` / `podman run`
  with `--userns=keep-id`, bind-mounting the workspace) implementing the
  core devcontainer spec: image/Containerfile/compose, mounts, env,
  runArgs, remoteUser, lifecycle hooks (onCreate/postCreate/postStart).
  A Compose config (`dockerComposeFile`, `service`, `runServices`;
  2026-11-12) is brought up by the pinned `docker compose` in the VM,
  from a model the IDE makes out of Compose's own `config --format json`
  (`taste_devcontainer::compose`): the project is the environment's
  (`taste-<workspace>-<env>`), the dev service's container is named and
  labeled as a single container is and given its mounts, user mapping,
  and limits, so exec, the agent's channel, hooks, and every lookup by
  name are unchanged, and the other services are
  `taste-<workspace>-<env>-<service>`, labeled `taste.env-service`
  rather than `taste.env`. Every start, stop, and nuke removes those by
  their label and takes the project down. The rules it is held to are
  ENVIRONMENTS → "A Compose config is held to the same rules". Agents
  are told to prefer it when the stack's parts have official images
  (David, 2026-11-12: "Prefer using it when there are ready-made
  containers for components in the stack"), rather than one Debian
  image built up by hand.
  Before the hooks run, the checkout is given the **project's** git
  author — the `user.name`/`user.email` the folder's repository sets, which
  the IDE also remembers in the workspace's state (`git-author`), so a
  re-clone that takes `.git/config` away does not lose it
  (`taste_git::project_identity`). Never the host's: `~/.gitconfig` is the
  user's machine state. In a project that names no author, the user's
  commits refuse with git's "Author identity unknown" until the user sets
  one from the file tree's banner: a name and an email to edit, filled with
  a suggestion — `user.name` and `user.email` from the nearest
  `.gitconfig` in the folders above the project up to the home folder,
  then the XDG and system files (`taste_git::suggested_identity`) — and
  written nowhere unasked. Its menu saves to just this project or, as
  well, to the `.gitconfig` of any folder above it up to the home folder,
  so the projects under that folder are offered the same author next
  time. What the IDE must sign regardless
  — a rebase's committer, its own bookkeeping —
  is signed `nobody <nobody@localhost>` (`taste_git::NOBODY_NAME`), never
  with the IDE's name, since nothing pushed should carry its fingerprints. (Earlier versions copied the
  host's pair into every container and into the primary's checkout; a
  start takes those copies back out.)
  Build output streams to the supervisor console tab and into a ring buffer
  the MCP server serves.
- **Nuke is per environment, and honest about sharing**: it removes that
  environment's container and attempts its image, but an image another
  environment's container still uses survives — podman's refusal is the
  right answer, and it is logged rather than forced.
- **Reload without interruption**: reload = stop container → rebuild →
  start → re-point *that environment's* "container context" handle its
  terminals and exec use.
  Editor buffers, git state, and agent sessions never pass through the
  container, so they cannot be interrupted by this.
- Inside Flatpak, every podman invocation goes through
  `flatpak-spawn --host` (`--talk-name=org.freedesktop.Flatpak`).

## Flatpak packaging (`taste-flatpak`)

The devcontainer is where work happens; the Flatpak is how work leaves the
machine. The IDE supervises packaging natively: a header-bar button (shown
when a manifest is discovered under `build-aux/flatpak/` or as a
reverse-DNS-named JSON at the root) runs build → install (user
installation) → launch, host-side via `org.flatpak.Builder`, streaming into
a "Flatpak" console tab. Preflight checks turn the two common
failures — builder not installed, `cargo-sources.json` missing — into
actionable messages before a long build starts.

**The AI never triggers this pipeline.** Installing to the host is exactly
the "user deploys" line in the trust model, so the trigger is the user's
button only. Agents get read-only `flatpak_status` and `flatpak_logs` over
MCP — enough to see the failure and fix the manifest, not enough to deploy.

## MCP server (`taste-mcp`)

**The channel is the identity.** One server per workspace, on **one unix
socket per environment** in `$XDG_RUNTIME_DIR`, and the environment
recorded at accept time and carried through dispatch. The wire carries no
caller identity and gains none: which socket a connection arrived on IS
which environment the caller is. That is the whole mechanism — no protocol
change, no field for a client to set or an agent to get wrong, and no
fallback environment.

A relocated agent arrives the other way, and the mechanism is the same
shape: its connections come out of its environment's channel
(`McpServer::serve_stream`), and the environment is which container the IDE
exec'd the far end into — decided before a byte is read, exactly as accept
decides it. "The socket is the identity" generalized rather than weakened;
there is still nothing on the wire to forge.

Binding follows the `EnvironmentRegistry`, which
announces environments appearing and disappearing, so a clone restored at
startup gets a socket exactly as a fresh one does and a destroyed
environment loses both its socket and its per-environment services.

**Two revisions, and tasks on the newer.** The server speaks MCP
2025-06-18, whose `initialize` handshake agrees the version once, and
2026-07-28, which is stateless: `server/discover` lists both, a request
names its revision and the client's capabilities in its own `_meta` and
is checked on arrival (`-32022` for one it does not speak), and every
result says its `resultType`. A request that names no revision is the
older one, answered as it always was. Claude Code's v2 MCP runtime asks a
stdio server which it speaks and uses the newer where it can (Claude Code
docs, MCP → "MCP client runtimes"); the SDK that runtime is built on,
`@modelcontextprotocol/client` 2.4, was run against this server and
negotiated 2026-07-28, listed and called tools, and fell back to the
handshake when told to.

On the newer revision the server offers the tasks extension
(`io.modelcontextprotocol/tasks`, `taste-mcp/src/tasks.rs`). A
`tools/call` that declares it and is still running after five seconds
answers as a task, which the client follows with `tasks/get` until it
ends, without the agent spending turns or being held; a quick call
answers as a call. In a call that may become a task, the tools that wait —
`ide_exec`, `ide_exec_output`, `wait`, `task_run`, `devcontainer_reload` —
wait to the end of what they wait on, up to thirty minutes, rather than the
two minutes a call holding the agent may take, so a cold build comes back
as its result instead of a handle to poll. A task belongs to the
environment whose socket started it, and every `tasks/*` request is
answered on that socket only: another environment's agent is told it does
not exist. The store is the server's, not a connection's, so an agent that
dies with its container in a rebuild finds its task again when it comes
back on the same socket. The task shapes were checked against the
extension package's own guards (`@modelcontextprotocol/ext-tasks` 0.2).

Whether Claude Code makes tasks of our calls is its decision, and its
documentation names what it needs: Claude Code 2.1.304 or later, a
session that fetches feature flags, and, for an Agent SDK session (which
is what the ACP adapter runs), `CLAUDE_AUTO_BACKGROUND_TASKS=1`. The pinned
adapter (`taste_core::orchestration::CLAUDE_CODE_ADAPTER`, 0.116.0) carries
Claude Code 2.1.333, and the relocated agent is started with the variable
(`taste_acp::relocate`), which also moves a subagent running past about two
minutes to the background. Nothing the IDE sets turns flag fetching off:
the auth proxy's `ANTHROPIC_BASE_URL` is not among the things that do
(Claude Code docs, environment variables → "Features that need
feature-flag fetching"). Anthropic turns MCP tasks on per kind of session,
which only a live session shows.

Tools split in two, and the split is not arbitrary:

- **Environment-facing** — they describe a world with a checkout, a
  container and a mode, so they route on the accept environment: `ide_exec*`
  (that environment's `ExecContext`, and its **own job-handle namespace**,
  so two agents polling handle 1 collect their own builds),
  `environment` and `devcontainer_reload` (its supervisor, and its own
  config in the reload consent prompt), `ide_git_status` / `ide_list_files` / `ide_search` /
  `ide_write_policy` / `ide_conventions` (its checkout and its mode), and
  `ide_references` (a **rust-analyzer per environment**, spawned in that
  environment's container over that environment's checkout, respawned on
  that environment's reloads).
- **Environment-only** — `publish` and `update_from_main` route on
  the accept environment *and* are absent from the primary's tool list.
  The main checkout is what environments publish INTO; publishing it to
  itself would mean nothing, so the tools are not offered there rather
  than offered and always refusing. Calling them anyway says why.
- **IDE-facing** — they describe the IDE the user is looking at, of which
  there is one, so they do not route: `ide_open_files`, `ide_selection`,
  `ide_open_file`, `ide_screenshot`, `ide_widget_geometry`, `ide_app_log`,
  `ide_permission_log`, `flatpak_*`. Per-environment copies of the editor
  or the screenshot would be an invention. All but `ide_permission_log`
  are **listed on the primary's socket only**: an agent in a clone would
  be directing the user's attention to paths in a tree they cannot see,
  or photographing an IDE built from someone else's checkout, and a tool
  an agent can see is a tool it spends turns on.

`environment` sits across the line on purpose: it names the IDE *and*
says which environment the caller is in, its checkout, its mode, what is
writable, the last failure, and what to do next.

**The listing is designed for the smallest model that will read it**
(CLAUDE.md → House rules): each description is one to three plain
sentences — what the tool does, when to reach for it, the one argument
that matters — and the reasoning is here, not in the text every turn
pays for. Three more rules follow from the same house rule. Every paged
tool speaks one envelope, `limit`, `offset`, and a `next_offset` that is
null on the last page (`ide_search`, `ide_list_files`, `ide_find`,
`environment_list`). Every refusal names the next action and the tool that
takes it, so a refused call is a turn spent learning something rather
than a turn spent — and so does every *state*: `environment_list` rows carry `next`
for their state (`WorkState::next_step`) and `chat_status` for the
chat's, because a state
with no next step is one the smallest model misreads (David, 2026-09-16:
an environment "being started" taken for work in progress, an agent's
"finished" taken for completed work — "Let's guide this better"). And one argument vocabulary is listed —
`chat`, `environment`, `path`, `query`, `limit`, `lines`, `handle` —
while the spellings a model reaches for (`id`, `file`, `max_hits`,
`max_files`, …) are accepted silently (`server.rs`, `arg`): a refusal
over spelling is a turn spent on nothing.

The same rule puts the orientation *ahead of the prompt* rather than
behind a tool call. The chat pane prepends "where you are" — environment,
mode, what is writable, the last failure, what to do next, and that the
tools are the listed ones plus the agent's file tools, with no skills or
slash commands — to the first prompt of every session and to the first
prompt after the environment settles into a new state
(`ChatPane::orientation`, from `Supervisor::situation`, the same words
the `environment` tool answers with). An agent that would not have asked
is told anyway, and the one that would have asked saves the round trip.

Tool surface:

- `environment` — where the caller is and how its environment is doing,
  in one answer that ends in `next`: id, checkout, mode, authority
  (project or baseline), what is writable, the container's state, pending
  config changes, a passed-over config, a failed lifecycle command, and
  the IDE's version and display. `include: ["log"]` adds the build and
  startup log tail, `include: ["resources"]` the podman objects
  (container, image, volumes). It folded `devcontainer_status`,
  `devcontainer_logs`, `devcontainer_resources`, and `ide_environment`
  (2026-09-16), which still answer under their old names but are not
  listed. `devcontainer_reload` — rebuild and restart; the one
  agent-triggerable lifecycle action, by design. It returns at once, or
  waits up to `wait_seconds` (120 at most, inside the tool watchdog) and
  reports `settled` either way, so an agent that would otherwise poll
  every few seconds blocks once and is handed to `environment` when a
  cold build outlasts the wait. An agent that asked for the reload lives
  in the container being rebuilt and dies with it, so when the reload
  finishes its chat hands it the outcome as its next prompt
  (`Event::ReloadReport` → `ChatPane::on_reload_report`): whether the
  project's environment came up, the failure to read if it did not, and
  that its session was restored — under the orientation a settled
  environment already puts ahead of the next prompt.
- `flatpak_status` / `flatpak_logs` — read-only packaging visibility.
- `ide_git_status` — per-file state + branch, as the file tree sees it.
- `publish` / `update_from_main` — the mediated-git pair, on agent
  environments only. Publish fetches one branch out of the caller's clone
  into the main checkout at `agents/<env>` — the environment's one branch
  of record, derived from its id, moved by every publish — host-side,
  the host's git through `taste_git::cli`, no hooks. A publish that does not build on the last one
  replaces it, asking nobody, and says in `replaced_commits` how many it
  replaced: the branch is the environment's own, and its rewrites are not
  the user's to approve (David, 2026-10-17: "I don't need to review these
  pushes for approval. Just let them work"). It once refused, then asked
  the user through a ten-second wait an approval could miss. (Until
  2026-12-02 `ready: true` also flagged the environment for review and
  stopped its container; publish now moves the branch of record and
  nothing else.) Update brings the hub's branches and every
  environment's branch of record down as remote-tracking refs, moving
  nothing local.
- `ide_open_files` / `ide_selection` — what the user is looking at: open
  tabs with dirty state, and the current selection with its line range.
- `ide_open_file` — direct the user's attention to a file:line
  (workspace-confined, non-destructive).
- `ide_read_file` / `ide_edit_file` / `ide_write_file` — the workspace's
  files as the editor has them: read from, and changed in, the buffer the
  user has open (unsaved edits included, each change one undo step, then
  saved), the disk otherwise; an image is read as an image, and a PDF as
  each page's text and picture, rendered where the file is by the files
  service's poppler (`pages`, as Claude Code's Read took them: a short PDF
  whole, at most twenty at a time). They stand in for Claude Code's own
  file tools (Client-side services, above).
- `memory_list` / `memory_read` / `memory_save` / `memory_delete` — the
  project's memory: an agent's notes to itself across sessions, one
  Markdown file a note in the workspace's state directory on the user's
  machine (`taste_core::memory`), shared by every environment of the
  project, the index handed to each agent in the server's instructions
  as its session starts. They replace Claude Code's own auto memory,
  which lived in one environment's home in the VM and is turned off
  (`autoMemoryEnabled: false`) by the same settings merge that turns its
  file tools off. Those instructions run far past Claude Code's default
  2,048-character cut for an MCP server's, so the agent is started with
  `CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH` raised (`taste_acp::relocate`).
- `ide_list_files` / `ide_search` — the agent's `ls` and `grep`. The
  workspace is not mounted where the agent runs, so the IDE enumerates and
  searches it: `.gitignore` honored, `.git` and binaries skipped, absolute
  paths so results feed straight back into `fs/read_text_file`. Caps report
  themselves — a truncated list must not read as a complete one.
- `ide_semantic_search` — the question grep cannot answer, by meaning:
  a local embedding model over a per-checkout index the IDE keeps current
  (`taste-semantic`; SEARCH.md → "By meaning"). Says "indexing" or
  "unavailable" honestly, so an agent falls back to `ide_find`.
- `ide_exec` / `ide_exec_output` / `ide_exec_kill` — the agent's shell, in
  its environment's devcontainer. Commands resolve through
  `ExecContext::resolve_for_agent`, so they land where the user's builds
  land and carry the agent git policy. Refused in safe mode; never run on
  the host. A command that finishes inside `timeout_seconds` returns its
  result directly; anything slower becomes a handle to poll, because a cold
  build outlives the MCP watchdog and being guillotined at 150s with no
  result is worse than being asked to poll. Output is capped at both ends —
  a compiler's first error and its final summary both survive, and the
  elision says how much it dropped.
- `ide_write_policy` — the write policy, queryable per-path. When an agent
  hits the safe-mode wall (EROFS), this tool explains the philosophy
  concisely and invites it to act accordingly: author the devcontainer
  config, diagnose with logs, reload, and the workspace unlocks.
- `environment`, again, as the liveness proof: an agent's `/proc` shows
  only its own confinement, and this tool answering IS the IDE being
  alive. The same story is told twice more so no layer misses it: the MCP
  `initialize` response carries `instructions` introducing the
  environment to the model, and every agent spawn exports
  `TASTE_IDE_VERSION` / `TASTE_IDE_CONFINEMENT` (container | bwrap |
  direct) so even a bare `env` in a shell says whose process it is.
- `ide_screenshot` / `ide_widget_geometry` — the agent's eyes on the UI.
  A pane (or a named widget inside one, `chat.composer`) rendered to a PNG
  exactly as the compositor sees it, and the widget subtree's geometry *as
  computed* — allocations, margins, CSS classes, scroll offsets. Together
  they close the "unverified on screen" loop: an agent's UI change is
  checked by the agent, analytically where possible, visually otherwise.
  Served by the GTK main thread over `taste_core::ui_probe` (the MCP
  server asks, the window answers; requests are bounded so a wedged main
  thread degrades to a tool error).
- `ide_app_log` — GTK/GLib structured-log warnings (unknown CSS
  properties, missing icons, unparented widgets) plus the IDE's tracing,
  in one ring buffer. What GTK grumbles to stderr is a first-class answer
  for the agent that just changed the UI.
- `ide_permission_log` — how the IDE answered recent permission requests,
  *and why*. ACP's reply is an option id or `Cancelled`; "the user clicked
  Deny", "auto-approve had no allow option", and "the turn was stopped"
  all look identical on the wire. The log keeps them distinct so an agent
  never spends turns concluding the user is refusing work they never saw.
- `ide_references` — exact references for a symbol across the caller's
  checkout, from a rust-analyzer the MCP server keeps alive *inside that
  environment's devcontainer*
  (spawned through `ExecContext`, respawned when the container changes;
  container↔host paths translated at the boundary). Replaces
  grep-and-count for rename impact and call-site questions.

This mirrors what Claude Code gets from its editor integrations (open
editors, selection, open-file navigation) — the parity target is a
first-class Claude Code experience — while diff review deliberately stays
in ACP (tool-call diffs + permission prompts). Broader diagnostics still
await a full LSP integration; `ide_references` is the deliberate first
slice of one.

The devcontainer tools are the point: the chat agent can notice the pending
config change, read the failing build log, edit the Containerfile, and
trigger the reload — the exact "AI helps me debug the devcontainer" loop.

## Fleet service (`taste-fleetlink`)

The second socket the IDE serves, and the opposite of the first. MCP is
**per environment** because the socket an agent connects on *is* which
environment it is; the fleet service is **per workspace** because it
answers "what is this window supervising", all of it at once. One window,
one open folder, one socket:
`taste_core::environment::fleet_socket_path` — `<workspace-key>.socket`
inside a discovery directory (`taste-ide/fleet` under the runtime
directory), socket mode 0600, directory 0700, derived beside every other
podman- and socket-visible name.

- **A directory, because enumeration is the point.** N windows are open at
  once by design, so a client that wants all of them — the shell extension
  aggregating every project the user has open — reads a directory rather
  than matching a pattern over the runtime directory, where it might sweep
  up an environment's MCP socket. Every entry is one open window's fleet and
  there is nothing else in there. Keys are not meant to be reversed: dial
  each socket and ask who it is (`GetInfo` names the folder, `List` gives it
  in full as `workspaceRoot`). An entry that refuses a connection is a dead
  window's leavings.
- **Binding refuses a live service** rather than unlinking it. Two windows
  on one folder derive one path, so the old unconditional unlink let the
  second silently steal the first's socket — the first kept serving a name
  nothing pointed at, and every watching client followed the thief. Only a
  socket nobody answers on is cleared. See "Many windows, one machine".

- **varlink, not D-Bus, and that is a rule rather than a preference.**
  ENVIRONMENTS.md states it: *varlink for interfaces we design; the
  established contract — D-Bus included — when implementing someone
  else's.* This interface is ours, so it is varlink. The GNOME search
  provider, when it lands, is `org.gnome.Shell.SearchProvider2` over D-Bus,
  because that one is GNOME's.
- **Hand-rolled protocol**, the same call `taste-mcp` made for JSON-RPC:
  NUL-terminated JSON over a unix stream, ~150 lines, fully specified at
  varlink.org. The `varlink` crate's model is a synchronous `std::io`
  server plus a build-time code generator — a second concurrency style and
  a codegen step in a workspace that has neither.
- **The IDL is checked in** at
  `crates/taste-fleetlink/src/net.davidstrauss.taste.Fleet.varlink` and
  served verbatim over `org.varlink.service.GetInterfaceDescription`. A
  test parses it and compares its fields against what serde actually
  emits, so the description and the wire cannot drift.
- `List()` returns the fleet once; `Watch()` streams it, using varlink's
  `more` flag, driven off the same tagged events that redraw the console.
  Both return the same shape. Updates coalesce (`tokio::sync::watch`): a
  slow client sees the latest fleet, never a queue of them.
- **Read-only by design, not by omission.** No method mutates anything. A
  process that can open a socket in the user's runtime directory is not
  thereby entitled to start containers or answer permission prompts; a
  control interface, if ever wanted, arrives under its own name with its
  own argument about authority.

## Desktop notifications

`notify.rs` holds the whole policy as pure logic — `decide(Moment,
Attention, scope) -> Option<Notice>` — and the gio calls are three lines
each. `scope` is the workspace key, and it is in every id because gio ids
are per *application* while a taste-ide window is not one: chat keys are
process-local ordinals, so without it two windows' first chats are both
`chat-1` and one window's "needs permission" replaces the other's in the
shell. `notification_id` is the only place an id is spelled, so the sender
and the withdrawer cannot drift.
**One rule: never notify about the surface the user is already looking
at**, where "looking at" means the window has focus *and* that surface is
on screen. A permission prompt in a chat whose environment is not
selected notifies even with the window focused — and lights that
environment's row in the panel, which is the in-window half of the same
fact. **A turn ending is the one exception: window focus alone silences
it**, whichever tab is forward. The AND rule is for news that stays
unanswered while it goes unseen; nothing waits on a finished turn, the tab
already carries the mark, and the user is right there — so interrupting
them about a background conversation is exactly the notification people
learn to dismiss.

Coalescing is the notification id, scoped per chat and per environment
(`taste-permission-chat-3`, `taste-build-calm-1`):
two chats each needing the user are two facts, one chat asking twice is
one. `Digest` supplies the
other half of quiet — the first sighting of anything is a baseline, so an
IDE opened onto an already-failed environment, or onto a fleet that was
already waiting when it last quit, comes up silent. Clicking a
notification activates the application-scoped `app.surface` action, whose
target names a chat, an environment, or an environment under review; the
window grows back to a size with panes in it and lands there.

## Flatpak

- App id `net.davidstrauss.Taste`; GNOME runtime + `rust-stable` SDK extension.
- Cargo dependencies vendored offline (`cargo --offline` +
  `cargo-sources.json` generated by `flatpak-cargo-generator`).
- Sandbox: `--talk-name=org.freedesktop.Flatpak` (host podman),
  `--filesystem=home` initially (project directories; to be narrowed to the
  portal once the file tree drives selection).
- Agent subprocesses also launch via `flatpak-spawn --host` so they are real
  host processes with access to podman and user credentials.

## Self-hosting

taste-ide develops taste-ide. This repository carries its own
`.devcontainer/` (Fedora + Rust + the GTK stack + node for agents); the IDE
opened on this repo supervises that container, builds itself inside it, and
the chat agent fixes the container when it breaks.

**Bootstrap semantics** (the IDE running *inside* a container, before the
packaged IDE exists): detected via `/run/.containerenv`. The container the
IDE runs in **is** the environment — it is the devcontainer image, running
the same tools a supervised container would. `Running (self)`; lifecycle
operations (build, reload, stop, nuke) are refused with a pointer to the
host IDE, because a container cannot rebuild itself.

**No container runtime is reachable from in there, and that is a design
commitment, not a missing feature.** Forwarding the host's podman socket
would make the devcontainer a supervisable *sibling* — and would also hand
every process inside the container the ability to start host containers
with arbitrary mounts, which is host root by another name. That reach would
extend to the agent (which spawns without bwrap here — it cannot nest in a
rootless container) *and* to the repo's own build and test runs, both of
which are untrusted by the rules above. Exercise real devcontainer
supervision from a host-side IDE instead: `./bootstrap.sh --host` or
`--flatpak`. As belt and braces, an IDE that finds itself inside a
container strips `CONTAINER_HOST`/`DOCKER_HOST`/`CONTAINER_CONNECTION` from
its own environment at startup, so no child inherits a runtime handle that
leaked in from the launch environment.

Agents spawn without bwrap because the container already *is* the
confinement: the user's real home is not mounted. This is the one topology
where the agent and the IDE share a process space and the workspace really
is present for both — a container cannot hand the agent a stand-in for a
workspace it is itself running inside. Mediation still applies to
everything the IDE serves (writes are checked, `ide_exec` still resolves
through `ExecContext`), but self-hosting is a bootstrap convenience, not
the confinement story; `--host` or `--flatpak` is. Sign-in OAuth works via
the URL bridge (`$BROWSER` → drop dir → IDE confirmation dialog with
Open/Copy) and `--network=host`, with credentials persisted in the
`taste-ide-home` volume.

## Testing posture

- `taste-core`, `taste-git`, `taste-devcontainer`, `taste-acp` carry unit
  tests runnable headless in the devcontainer (`cargo test --workspace`).
- `taste-devcontainer` gets integration tests against real rootless podman
  (gated behind `--ignored` so CI without podman still passes).
- UI logic stays thin enough that pane view-models are testable without a
  display; GTK snapshot testing is deferred.
