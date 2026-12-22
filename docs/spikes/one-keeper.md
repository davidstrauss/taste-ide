# Design: one keeper, always wrapping the agents

**Status: the shape is David's, 2026-12-22; nothing here is built yet.**
What he has not settled is under "Open questions".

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
  what lets two clients show one card.
- `Command::HandOver`: it goes, with the handover.

Every event carries the keeper's number. A client that connects says the
last one it has and gets what lies above it, as a chat attaching to an agent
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

1. **The protocol and a remote client.** `Command` and `SessionEvent` in a
   form that serializes, replies by id, and an `AgentClient` over a socket.
   The session tests run against both and must agree. Nothing uses it yet.
2. **The change-over.** The window starts the keeper and every chat goes
   through it; the window's own serving and the list above are deleted in the
   same batch, because two ways to serve an agent is the fault. The
   conversation's record moves with it. Checked live: a window killed
   mid-turn, closed mid-turn, and reopened, with the turn's updates each in
   the record once and the agent's host reporting one client throughout.
3. **Supervision.** The registry, the VMs, and the folder's sync stay the
   window's in batch 2, and the environment tools with them, so those still
   need a window. This batch moves them. A close then waits for nothing,
   where today it waits for the sync; until this batch, that wait stays.
4. **The phone page**, another client of the same socket: remote.md's Path B
   served by the keeper, over Tailscale.

## Costs and risks

- **One more process while a window is open**, and one more hop for streamed
  text. Both are measured in batch 2, the hop against the frame clock.
- **Batch 2 is large**, because it cannot be done by halves.
- **Two processes read the registry's state between batches 2 and 3.** Only
  the window writes it; the keeper reads, as it does now.
- **Agents on cloud hosts** are not attached to by the keeper today, and in
  batch 2 they must be, or they lose the client they have.

## Open questions

1. **Where the credential lives.** *Recommendation:* in the keeper. The
   2026-12-13 approval put it in the containers so that agents work with no
   window and Claude Code's Remote Control can run. An always-present keeper
   gives the first, and the phone page replaces the second, without repository
   code being able to read the credential.
2. **A question nobody is there to answer.** Today it is held ten seconds,
   declined, and kept for the user, so the turn goes on (David's choice,
   2026-12-02). *Recommendation:* keep that until the phone page exists, then
   hold it for as long as a phone is linked.
