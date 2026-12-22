# Design: one keeper, always wrapping the agents

**Status: approved, 2026-12-22, all four batches; batch 1 is built.** What he
decided is under "Settled", and what he has not is under "Open questions".

David, 2026-12-22: "I like the keeper, and I keep telling you […] that I
don't want a switch to the keeper when the IDE closes. I want a keeper that
always wraps the agent/loop and gracefully handles the IDE being present or
not." He had said it before, on 2026-12-13: "I'd prefer to just proxy
everything and have it handle IDE inaccessibility as necessary (often, by
being a surrogate provider and logging the activity)." The design written
from that, docs/spikes/always-served.md, removed the keeper instead of the
switch.

## In one paragraph

A workspace has one keeper, a process on this machine that is every agent's
only client for as long as any agent runs. It holds the agents' ACP
sessions, answers their file requests and MCP calls, carries their model
calls with the project's credential, and writes their conversations down.
The IDE's window is a client of the keeper: it connects, draws what the
keeper has, and sends it what the user does. Closing the window is a
disconnect, a crash of it is the same disconnect, and opening one is a
connect. Nothing about an agent's connections changes at any of the three,
so there is nothing to hand over.

## What there is today

The keeper exists (`taste_serve::keeper`, agent-continuity's phase 5) and
does most of this work already, but as a stand-in. While a window is open,
the window is the agents' client: each chat pane owns a
`taste_acp::AgentClient`, and the window's process runs its own auth proxy
and MCP server. At a close the window starts a keeper or finds the standby,
lets the folder's lock go, and waits for it to say "serving"; the keeper
attaches to each agent as a second client. At an open it is asked to stand
down, the window takes the agents from it, it drains, and the window applies
its queue once it has gone. Everything that has gone wrong there is in the
exchange: closes held 20 s by the handover, a running agent's placeholder
lost between two proxies over one file, a displaced window ending the
session its keeper had just taken, and prompts at risk of being sent twice.

## Who does what

| | Keeper, always | Window, when there is one |
| - | - | - |
| ACP sessions, the prompts waiting behind a turn | Owns | Sends commands, draws events |
| The conversation's record | Writes | Reads, then follows live |
| Model calls and the credential | Carries | Nothing |
| MCP tools of `Reach::Free` | Answers | Nothing |
| MCP tools of `Reach::Window` | Forwards to the window, or says at once that none is open | Answers |
| The agent's file reads and writes | Answers from the checkout | Lends its unsaved buffers, and applies a write to an open one |
| Permissions and questions | Holds them, applies standing answers | Shows the card, sends the answer |
| Git with the user's keys, passphrases, and touches | Never | Owns |

`taste_mcp`'s `Reach` is that split of the tools already, tool by tool, and
`taste_serve::permission::settle` already decides permissions for both.

## The seam

A chat pane talks to its agent through `AgentClient` alone: `Command`s in,
`SessionEvent`s out. That is what crosses the socket. The payloads are ACP
types, which serialize. Three carry a live reply handle, which cannot cross:

- `SessionEvent::Permission` and `SessionEvent::Elicitation`: the keeper
  keeps the handle under an id, and the answer comes back as a command
  naming it. An answer to an id already answered changes nothing, which is
  what lets two clients show one card. A reply dropped unanswered means
  `cancel` to the agent, and a window that closes drops all of its own, so a
  drop counts only while its client stays connected.
- `Command::HandOver`: it goes, with the handover.

Every event carries the keeper's number. A client that connects says the
last one it has, and which keeper numbered it, since one started again counts
from the start; it gets what lies above it, as a chat attaching to an agent
host does now, so a returning window's transcript is caught up by the same
path that draws it live.

The socket is a unix one in the user's runtime directory, mode 0600, and the
peer's uid is checked. No container can reach it. Its hello states the
protocol's version and the build.

## The keeper's life

- **It starts** when a window opens a workspace that has none, as the
  transient user unit it is now, before any chat connects.
- **It ends** when no window is connected and no agent runs, after the idle
  bound it has now (five minutes). It follows the user's lingering setting,
  as now.
- **A crash or a new build** restarts it. The agent host in each container
  holds the agent's requests meanwhile and numbers what it says, so the
  keeper attaches again and asks for what it missed. This is the one
  reconnection left, between two of our own processes. After a kill, a
  standby keeper was serving 0.31 s later (measured 2026-12-02), against the
  10 s the host holds a request.
- **A window on a newer build** finds the version different in the hello and
  has the keeper restart on the new program before it connects.

## What goes

`keeper::stand_by`, `hand_over`, `stand_down`, `ask_to_stand_down`,
`wait_gone`, and the drain; `AgentClient::hand_over_waiting`; the attach-only
restore; the window's own auth proxy, MCP server, and environment channels;
the exchange of the folder's lock; and `queue.jsonl` as a file drained once,
since what happened while no window was open is in the record.

## Batches

1. **The protocol and a remote client.** Built, 2026-12-22:
   `taste_acp::remote`, whose `Hub` owns a session and serves any number of
   clients, and whose `connect` returns an `AgentClient` over a socket.
   Every session test runs both ways and must agree. Nothing uses it yet.
   One count moved with it: how far the agent had got since a waiting message
   was written is kept by the session now (`taste_acp`'s `count.rs`), because
   the note goes out the moment a turn ends, before whoever draws the
   conversation has counted that turn's last message. A chat still brings its
   own count, one short in that case, until batch 2 takes it away.
   For batch 2: the listener with its check of the peer's uid, a hello that
   names which chat, and a prompt one client sends shown to the others.
2. **The change-over.** The window starts the keeper and every chat goes
   through it; the window's own serving and the list above are deleted in the
   same batch, because two ways to serve an agent is the fault. The
   conversation's record moves with it. Checked live: a window killed
   mid-turn, closed mid-turn, and reopened, with the turn's updates each in
   the record once and the agent's host reporting one client throughout.
   *What it has to carry, read from the code (2026-12-22).* A chat starts its
   agent in one place (`ChatPane::ensure_client`, `AgentClient::spawn_aimed`),
   so that is the join. Of what it passes, two are live handles of the
   window's: the lookup of unsaved buffers, and the console's terminals. The
   keeper asks the window for the first when there is one and reads the
   checkout otherwise; the second is only for an agent outside a container.
   The rest the keeper works out itself, as it does today (`keeper::
   target_for`).
   The window still starts, stops, and rebuilds containers in this batch,
   while the keeper opens the channels into them, so the window tells the
   keeper when an environment is up and before one goes. The folder's lock
   then means supervising, which is the window's, and serving gets a lock of
   its own, which is the keeper's for its whole life.
3. **Supervision.** The registry, the VMs, and the folder's sync stay the
   window's in batch 2, and the environment tools with them, so those still
   need a window. This batch moves them. The sync then runs in the keeper,
   and a close still waits for it: the window shows the closing page, follows
   the keeper's progress, and goes once the folder and the checkout agree, or
   at once on Close Now. After Close Now the keeper finishes the sync.
4. **The phone page over Tailscale**, another client of the same hub
   ("Tailscale", below).

## Costs and risks

- **One more process while a window is open**, and one more hop for streamed
  text. Both are measured in batch 2, the hop against the frame clock.
- **Batch 2 is large**, because it cannot be done by halves.
- **Two processes read the registry's state between batches 2 and 3.** Only
  the window writes it; the keeper reads, as it does now.
- **Agents on cloud hosts** are not attached to by the keeper today, and in
  batch 2 they must be, or they lose the client they have.

## Tailscale

David, 2026-12-22, of the plan before this section was in it: "What I don't
see mentiond is the Tailscale integration, which I want." It is how a phone
reaches the keeper: the user's own private network, with nothing listening on
the internet and no relay of ours or anyone's in the middle.

**It comes with the IDE.** Nothing is installed on the machine (David,
2026-12-22, of having to install Tailscale: "Can we not put that into the
keeper?"). Tailscale publishes `tsnet`, a library that makes one program a
device of the tailnet by itself, with no root, no `tailscaled`, and a
userspace network stack. It is Go, so it is a small helper program beside the
keeper, as the embedding model and the confined parsers are, pinned and built
with the IDE. Tailscale's Rust library (`tailscale` 0.8.1) would do without
the helper, but it lists HTTPS certificates as unsupported and promises no
compatibility yet; it is the one to move to when that changes.

**How it is reached.** While the user has the remote on, the helper listens
with HTTPS inside the tailnet (`Server.ListenTLS`) and passes each connection
to the keeper over a socket only the two of them hold. There is no port on
this machine for a container, a VM, or another program to reach, which an
installed Tailscale would have needed: `tailscale serve` forwards to a
loopback port. HTTPS matters because a browser gives passkeys and push
notifications only to a secure context. Off means the helper is not running.
Funnel, which publishes to the internet, is never used.

**One device for each project** (David, 2026-12-22: "I want separate
keepers."). Each keeper runs its own helper, so nothing is shared between
projects and nothing routes between them. A device's name is public once it
has a certificate, and Tailscale has one name for a device, which its apps,
its admin page, and the address all show. So the name says nothing: two random
words, chosen once for the project and kept with its state, never the
project's name or the IDE's. The project's own name is put on where only the
user sees it, which is all inside the page:

- its title, and the name in its web manifest, so a project added to the
  phone's home screen is an icon with the project's name under it;
- a list of the user's other projects that have the remote on, each a link to
  its own address. Keepers read it from one file in the user's state
  directory, where each writes its own line;
- the IDE, which shows a project's address beside its name and its QR code.

In Tailscale's own apps it stays the two words, since there is no alias there.

**Who gets in.** Two checks, and both must pass:

1. **The device is linked**, once each: the IDE shows a QR code, the phone
   opens it, the IDE names the device and asks, and the phone makes a passkey.
   Every later visit signs in with it. The IDE lists linked devices, each with
   its last visit and a Remove. One link does for every project: `ts.net` is
   on the Public Suffix List, so the tailnet's own domain is one a passkey can
   belong to, and each keeper checks it against the same list of devices,
   and that it was used on its own address.
2. **The tailnet identity is the owner's**, which the helper asks Tailscale of
   the connection itself (`WhoIs`), so there is no header to forge.

**What the page is.** One more client of the same hub: it lists the project's
chats, follows one live, sends to it, and answers a permission or a question,
whose first answer is the answer wherever it came from. Its commands are a
short list of their own, checked by the keeper, and changing a security
setting, an agent's credential, or a standing answer is not on it.

**What only a person can do**, once, with the IDE saying which step is
missing: have a Tailscale account, and its app on the phone; and turn on
MagicDNS and HTTPS for the tailnet, which `ListenTLS` refuses to start
without. And once for each project: open the sign-in link the IDE shows as the
remote is turned on, which adds that project to the tailnet. The IDE says
first which name the certificate logs will hold.

**To settle in building it:**

- **A project whose keeper has ended** cannot be reached. *Recommendation:* a
  keeper whose project has the remote on does not end for being idle.
- How often a project's sign-in to Tailscale expires, and how the IDE says so
  before it does.
- **`tsnet` uploads its logs to Tailscale** (log.tailscale.com) unless built
  without that. Ours is built without it, and a test holds it to that.
- What the helper adds to the download, and to the devcontainer, which has to
  build Go for it.

From Tailscale's published documentation and the source of `tsnet`, read
2026-12-22. None of it has been run yet.

## Settled

1. **The credential lives in the keeper** (David, 2026-12-22, asked whether to
   keep it there: "Yes."). The 2026-12-13 approval had put it in the
   containers so that agents work with no window and Claude Code's Remote
   Control can run. An always-present keeper gives the first, and the phone
   page replaces the second, without repository code being able to read the
   credential.
2. **A close still waits for the sync, unless the user skips the wait**
   (David, 2026-12-22: "I still want closing to wait on the sync unless the
   user skips the wait. It can run in the keeper, but I usually want to know
   data has settled as I close a project.").

## Open questions

1. **A question nobody is there to answer.** Today it is held ten seconds,
   declined, and kept for the user, so the turn goes on (David's choice,
   2026-12-02). *Recommendation:* keep that until the phone page exists, then
   hold it for as long as a phone is linked.
