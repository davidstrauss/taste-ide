# Spike: running the fleet from a phone

**2026-12-22:** the keeper is to wrap the agents all the time
([one-keeper.md](one-keeper.md)), and Path B's page is then one more client
of it. A worked example of the same shape is thel's phone page
(github.com/joaquimrocha/thel, branch `new-features`, docs/phone.md): it
listens on the machine's Tailscale addresses only, accepts only the
computer's owner by `tailscale whois`, and links each device once by QR code,
with a passkey over HTTPS.

David, 2026-12-02, asking for Remote Control in Claude Code (the main one, not
Custom), on by default with a way to turn it off; and, once it turned out
the IDE's auth rules it out: "Maybe we need our own remote control system."
Then: "Though I'm also considering just giving the agents creds." This note
covers both paths and what each one costs. Nothing here is built yet.

## Why Claude Code's own Remote Control does not work here

Claude Code's Remote Control (`/remote-control`, `--remote-control`, the
`remoteControlAtStartup` setting) lets a local session be continued from
claude.ai/code or the Claude app. The pinned adapter (0.116.0) supports it:
`remote-control.js` handles the slash command, and on v2 it connects at
startup when Claude Code's initialize result says
`remote_control_auto_enable`. The IDE's auth arrangement rules it out on
three documented counts (code.claude.com/docs/en/remote-control):

- It needs a full-scope claude.ai login made with `/login`. API keys,
  `ANTHROPIC_AUTH_TOKEN`, `apiKeyHelper`, and `claude setup-token` tokens
  are all named as blockers. A `setup-token` token is refused as not "a
  full-scope login token".
- `ANTHROPIC_BASE_URL` set to anything but `api.anthropic.com` makes it
  unavailable, even with a claude.ai login.
- `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` and the feature-flag switches
  turn it off too.

The IDE's agents get the base URL of the auth proxy (`taste-authproxy`) and a
placeholder token. The proxy holds the project's credential, which is an API
key or a `setup-token` token (`credentials.rs`), so all three counts apply.
The user's own claude.ai login lives in Claude Code's private storage on
the host, which the IDE never reads (CLAUDE.md → "Credentials are the
project's").

## Path A: give the agent a credential of its own

A per-project opt-in under Model and security: "This project's agent signs
in itself." The user runs `/login` inside that project's agent container (in
the terminal, or through a card that opens the URL Claude Code prints). That
is a fresh login, not the machine's, so it doesn't break the rule against
importing machine credentials. Claude Code keeps it in the agent's home
volume. For that project, the IDE starts the agent without
`ANTHROPIC_BASE_URL` or `ANTHROPIC_AUTH_TOKEN`, and Remote Control's toggle
(on by default, as asked) writes `remoteControlAtStartup` where Claude Code
honours a `true` (only user or managed settings, per the docs; the agent's
own `~/.claude/settings.json` in its home volume is the user scope, as Claude
Code sees it). Claude Code (Custom) never offers it.

What it costs:

- **The agent holds a real, full-scope account token.** Today, anything
  that takes the agent over (a prompt injection from a README, an issue, or a
  dependency) can spend the project's allocation through the proxy, but it
  cannot take the credential away with it: the placeholder is worthless
  outside the proxy, and the proxy is on the host. With Path A the token is
  in the container, on the agent's side of the boundary, and it is good
  for the whole claude.ai account (its chats, its other Remote Control
  sessions, its plan) until the user revokes it. ENVIRONMENTS → "Isolation:
  the standard, and what meets it" grants a project spending; this is
  more than spending.
- **On a cloud host, the token is in GCP**, for the host's week.
- **What the proxy gives the IDE goes dark for that project**: the Plan
  gauge and the Utilization tab (the proxy reads the quota headers), spend
  accounting, and placeholders that die with a restart. The keeper's model
  access (agent-continuity phase 5) is not needed for that project, since
  the agent reaches the API itself.
- **Transcripts on Anthropic's servers** while a session is connected, per
  the docs. That is Anthropic's product working as designed, and the user's
  call.
- **The house rule on adapter features points this way.** When the
  adapter brings a feature, the IDE uses it rather than keeping its own.
  Path A follows that rule, and Path B goes against it for a reason that
  belongs in this note (below).

A use that limits the damage: a claude.ai account kept for agents, separate
from the user's own, so a stolen token reaches only that account. The IDE
cannot enforce that, only suggest it.

Effort: small. One setting, one spawn-site branch (with the relocation
hash's credential exclusion, `relocate.rs`, extended to cover the absence of
the proxy's variables), the login card, and a test that the setting's
`false` keeps the agent off the network path Remote Control needs.

## Path B: the IDE's own remote

### What it is for

David works from the coordinator's chat (CLAUDE.md → "Supervision happens
at the orchestrator level"). Away from the desk, the questions are: is anything
waiting on me, did anything fail, and can I unblock it. So the first version
is:

- **The coordinator's chat**, read and written: its transcript, a prompt
  sent, Stop.
- **What is waiting on the user**, answerable: permission cards, the agent's
  questions (`elicit.rs`'s forms), and suggested replies, for every
  environment, since one blocked agent anywhere is news.
- **The fleet, one line each**: running, building, failed, stopped, or
  waiting, with the reason as the IDE's row has it.
- **A notification** when something starts waiting or fails.

Not in the first version: environment chats other than the coordinator's
(readable later), the editor, diffs beyond a read-only view, terminals,
and anything that writes a file.

### Where it runs

In the keeper's process (`taste-keep`, agent-continuity phase 5), whether or
not a window is open: the window and the keeper share one `taste_serve::Core`
(phase 4), and a remote attaches to the agent hosts exactly as a returning
IDE does (phase 2's attach and journal). Concretely:

- **The model of a conversation is already GTK-free.** `chat/model.rs` and
  `chat/subagents.rs` use no GTK. They move to a core crate, and the remote
  renders the same items the transcript does, as HTML, rather than a second
  reading of raw ACP that would drift.
- **More than one attacher.** Today a newer attachment takes new work. With a
  remote, the window and a phone may both be attached. The agent host gains a
  read-only follower kind (journal and live updates, no new work). The
  remote's writes (a prompt, an answer, Stop) go through the keeper or the
  window, whichever is attached for work, so there is still one writer and
  the record stays exactly-once.
- **Answers already have one path.** A permission answered from the phone is
  the same `taste_core::standing` and ACP response the card sends. While no
  IDE is attached, agent-continuity's kept requests are what the phone
  answers (answering a kept question sends a new prompt, as the returning
  IDE does).

### How a phone reaches it

The default is reachable from nowhere. The keeper serves the remote on a unix
socket in `$XDG_RUNTIME_DIR/taste-ide/`, mode 0600. It never opens a port,
which matches its "binding no listener" commitment in agent-continuity's
Security section. Getting from a phone to that socket is the user's choice,
and the IDE has two rungs:

1. **The user's own private network.** Tailscale's `tailscale serve`
   publishes a local service over HTTPS on the tailnet, with a real
   certificate for the machine's tailnet name and the caller's tailnet
   identity in a header. Cloudflare Tunnel does the same with Access in
   front. The IDE documents the command and checks that what fronts it
   speaks HTTPS. It never runs the tunnel itself and never reads its
   configuration. Checked 2026-12-02: `tailscale serve unix:/path`
   exists in Tailscale's code (its serve tests cover it, and it refuses
   tailscaled's own socket), but the official `serve` reference lists only
   HTTP and HTTPS targets. Until it is documented, the IDE offers a
   loopback port for this rung, bound only when the user turns the remote
   on, with the sign-in below doing all the work, since any local process
   can dial a loopback port.
2. **Through the project's GCP** (the cloud-host machinery,
   `taste_gcp`): a small relay behind Identity-Aware Proxy, so the phone
   signs in with the user's Google account and the keeper dials out to it.
   It works from anywhere with no VPN. Checked 2026-12-02: Cloud Run
   takes IAP directly (`gcloud run deploy --iap`, covering the default
   `run.app` URL, no load balancer, announced as generally available,
   though one Terraform example still marks it beta). Its identities must
   be in the project's organisation unless the project makes its own
   OAuth client. Still open: a relay pinned to one instance
   (`--max-instances=1`) so the phone and every station meet, and Cloud
   Run's request timeout (an hour at most), which a station's outbound
   connection outlives by redialling. It needs
   new roles in `gcp-setup.sh`'s custom role, and the test that holds that
   list equal to the crate's.

A relay Taste operates is ruled out: it is infrastructure to run, and
every transcript would pass through it.

### Sign-in

Anything that can send the remote a prompt can make an agent run commands in
its container, so the remote sits on the agents' side of the boundary, not
the host's. It reaches what the agent hosts' attach reaches, and nothing on
the host: no files outside the files service's view, no git with the user's
keys, no supervisor acts the coordinator could not already take. Inside that,
it still needs real sign-in, because the agent's side is still the user's
allocation and the user's code.

- **Pairing:** the IDE shows a QR code holding the remote's URL and a
  one-time secret (good for five minutes). The phone opens it and registers a
  passkey for that origin. WebAuthn needs a secure context, which is one
  more reason rung 1 must be HTTPS with a real certificate. A self-signed
  one does not give a secure context, and browsers turn WebAuthn off on a
  page with a certificate error.
- **After that:** a passkey assertion starts a session, which is an
  HTTP-only, `SameSite=Strict` cookie lasting a day, and the IDE lists
  paired devices where the user can drop one. The keys the server verifies
  sit in the workspace's state, mode 0600, beside `passkeys.rs`'s.
  (`passkeys.rs` is the other half of WebAuthn, an authenticator for the
  port browser, so it shares a file layout, not code.)
- **The tunnel's identity is a second factor**, not a replacement: a
  tailnet login or an IAP identity that is not the user's is refused even
  with a passkey.

### Notifications

Web Push, from the keeper, through the browser vendor's push service. The
payload is encrypted end to end (RFC 8291), so the vendor sees only that
something was sent. It says "i-0004 is waiting on a permission" and no
more. On iOS, Web Push needs the page added to the home screen, so the
remote is an installable web app (a manifest and a service worker). Waiting
and failed events come from the same feed the event queue keeps.

### Why this is not "an adapter feature the IDE copies"

House rules say a feature the pinned adapter provides is removed from the
IDE. Remote Control is provided, and the IDE cannot use it without Path A's
trade. If Path A is taken for a project, that project uses Claude Code's
Remote Control and Path B stays off for it. Path B also covers what the
adapter's cannot: Claude Code (Custom), every other ACP agent, and the fleet
and its permission cards rather than one session.

### Effort and order

Path B depends on agent-continuity phases 4 and 5 (the core and the keeper).
After them:

1. The chat model moved to a core crate, and a read-only follower on the
   agent host. Live: two attachments, one following, the record unchanged.
2. The remote's server in the keeper: the unix socket, pairing, passkeys,
   sessions, and the read-only fleet and coordinator transcript. Looked at
   on a phone over rung 1.
3. Writes: prompt, Stop, permission and question answers.
4. Web Push.
5. Rung 2, if wanted.

## Path B′: environments and clients as peers

David, 2026-12-02: "I'm kind of interested in a Path B, but that still
allows interacting with running cloud envs with the IDE shut down. It may
imply that envs <-> IDE/clients are architecturally peers." And: "Cloud envs
are pretty immature, so don't over-index on how they work now." So this
section assumes only that a VM may run on a machine other than the one
the IDE runs on, and that this machine may be off while it does. It says
nothing about how such a VM is made or reached.

Path B as written puts the remote's server in the keeper, on the machine
the IDE runs on. That is the wrong place once a VM can run elsewhere: with
this machine off, no keeper runs, and the VM's agents lose their model
access, their MCP tools, and any client that could reach them. The fix is to
move the serving into the VM itself and make every client, the IDE window
included, an equal attacher.

### The shape

**A station per VM**, in the guest and outside every environment's
container, outliving them as the files service's keeper does
(`taste_devcontainer::keeper`, one container per VM from the IDE's own
image). The keeper is the natural thing to grow into it: the IDE's own code
is already running there, for each VM, beside the checkouts. The station
serves, for every environment in its VM:

- **The agents.** It attaches to each container's agent host locally (no
  exec through ssh) and holds the conversation's record, sequence-numbered,
  as the authority. Today the record is the IDE's, on this host; in this
  shape each client keeps a copy brought up to date by sequence number.
  Existing records are read once to seed it and never rewritten.
- **Model access, forwarded to a client.** The credential stays with
  clients (David, 2026-12-02: "I want to keep credentials in the IDE or
  other client"); no VM holds it, guest or container. The agent still
  gets a placeholder and a base URL, which now lead to the station, and the
  station forwards each model request to an attached client that offers
  model access, which checks the placeholder, puts the credential on, and
  streams the answer back: the auth proxy, unchanged, at the client's end
  of the attachment. With no such client attached, a request is held (a
  quick restart rides it out), then refused with the same honest words as
  a window-bound tool, and the turn ends there; it is an event every
  client sees, and the next prompt continues the conversation. So an agent
  keeps working with the window shut exactly while some client holding
  the credential is attached: the IDE's headless keeper on this machine,
  or on another machine of the user's that stays on, or an oracle (below).

**A credential oracle beside the cloud hosts.** David, 2026-12-02: "I also
wouldn't oppose deploying a credential proxy/oracle alongside cloud envs.
The goal is isolation, not strictly localness." So what the credential
needs is a home no agent's VM can reach into, not this machine in
particular. An oracle is the auth proxy run as a service of its own in
the project's cloud, and it is a client in this design's sense: it
attaches to stations and offers model access, as the keeper does, and
nothing else.

- **Its own machine and identity.** A Cloud Run service (or a small VM),
  never a process on a host that runs environments. The credential sits in
  Secret Manager, readable only by the oracle's service account; the hosts'
  service account cannot read it, so a container that broke out into a
  host's guest still finds no credential there and no identity that can
  fetch one.
- **The same placeholders.** A client the user drives (the IDE) mints an
  environment's placeholder and registers it with the oracle as it does
  with its own proxy, so a placeholder means the same thing wherever it
  is honoured, and revoking it at the IDE revokes it at the oracle at the
  next sync.
- **Reached by the station, not the container.** The station dials the
  oracle; the container still reaches only the station. The guest's
  egress rules gain one allowance, for the station's process and the
  oracle's address alone, and the containers' rules stay as they are.
- **What the proxy reads, it reports.** The quota headers, spend, and the
  Plan gauge travel from the oracle to the stations and on to every
  client, so moving the credential costs the IDE none of its gauges.
- **It is the cloud's answer to "every client off".** With this machine off
  and an oracle deployed, a cloud host's agents keep thinking for the
  host's week, and a phone can prompt them.

For VMs on this machine the keeper stays the oracle: it is isolated from
every VM already, and a second one would add a moving part and no
isolation.
- **The window-free MCP tools** (agent-continuity's first kind), the same
  `taste_serve` code the window runs, with the disk as the truth.
- **Requests that need the user**: kept and served to whichever client
  answers first, with the project's standing answers replicated to it.
- **One client endpoint**, which every client uses: the IDE window, a phone,
  or an IDE on a second machine.

**Clients are peers of each other and attachers of stations.** The IDE
window becomes one client with powers the others lack: the user's keys
(fetch, push, signing), the folder and its mirror, the window-bound tools,
and the supervisor's acts that need the user's cloud identity (making and
deleting VMs). A phone is a client with a subset. Writes from any client
(a prompt, an answer, Stop) go to the station, which serialises them, so
the record stays exactly-once without a "newest attachment wins" rule
between clients.

**What becomes of the keeper on this host** (agent-continuity phase 5).
It becomes a headless client: the one that holds the credential and
offers model access while no window does, exactly as agent-continuity
designs it. The MCP tools, the record, and kept requests are the
station's, so the keeper does not serve those once stations exist; until
then it does, from the same `taste_serve` code. A phone is a client that
offers no model access: a browser page is suspended in the background,
which a stream of model output cannot ride, and a key in a page's storage
is a key on a phone. What also stays host-side is the close's sync of the
user's work into the peers, which already runs before the IDE exits.

**The fleet view** is assembled by a client from every station it can
reach. Each station reports its own environments. A phone reaches them
through the relay (rung 2 above), which every station dials out to. The
relay just forwards traffic; the station is the authority.

**The coordinator** is an environment like any other, so it is reachable
with this machine off exactly when its VM runs elsewhere (ROADMAP →
"Personal in the cloud"). Until then, with this machine off, a phone talks
to the environments whose VMs run elsewhere, one by one, and the fleet line
for the rest says they are off.

**Git with this machine off:** commits pile up in the environment's
checkout and come back to its peer at the next attach, as they do now. A
push needs the user's keys, so it waits for the window, unless the project
gives the environment a credential of its own (the GCP credentials plan's
territory, not this note's).

### What it changes in the plan

- **Phase 4** (the window-free core in `taste_serve`) is exactly what a
  station runs. It stands as it is.
- **Phase 5** splits: the station (in the VM, grown from the files
  keeper) in place of the host-side `taste-keep`, and the window
  reattaching through the station rather than to agent hosts directly, so
  there is one path for every client, not one for the window and another
  for the rest. Agent-continuity's event queue becomes the station's
  feed, which every client reads from its own mark.
- **The remote** (Path B's steps) is then a client, not a server: the
  station already serves; the phone needs pairing, a page, and the relay.

### What it costs

- **Model access needs a credential-holding client attached.** With
  every one of them off and no oracle deployed, a VM elsewhere still
  serves its record, kept requests, and tools to a phone, but its agents
  cannot think: a prompt sent from the phone waits for a client that can
  lend them model access.
- **An oracle is infrastructure in the user's project**: a service to
  deploy, a secret to keep current when the credential is renewed, and
  roles added to `gcp-setup.sh`'s custom role (with the test that holds
  that list equal to the crate's).
- **Shipping and updating the station** in every VM. The station is the
  IDE's own code, so its version follows the IDE's: a client newer than a
  station updates it when no turn is running, and supports stations one
  version behind (the version skew rule agent-continuity already has).
- **Authority moves away from this machine.** The chat record, kept
  requests, and fleet state each have one home per VM rather than one in
  the IDE. Losing a VM loses what it did not yet hand to a client, which
  for the record is what no client has yet seen.

## Recommendation

Build toward Path B′, in an order that does not commit to it early:

- **Now, common to every shape:** phase 4 (the window-free core), and
  phase 5's parts that do not depend on where they run: kept requests,
  window-bound holds, the event queue as a numbered feed, and attach by
  sequence number. All of it lives in `taste_serve` and runs the same
  whether it ends up in a host-side keeper or a station in the VM.
- **Settled (David, 2026-12-02):** the credential lives where no agent's
  VM can reach it ("The goal is isolation, not strictly localness"): with
  the IDE, the keeper, or another client on the user's machines, or an
  oracle of its own beside the cloud hosts. Never in a VM that runs
  environments, guest or container. The keeper is built as
  agent-continuity designs it; stations, when they come, forward model
  requests to whichever of these is attached.
- **Path A** stays available as a per-project opt-in if a phone is wanted
  before B′ exists, with its larger exposure (a full account token in the
  container) said plainly where it is turned on.
- **The remote client** (pairing, passkeys, the page, Web Push, the relay)
  comes after the station, since a client needs something to attach to.
