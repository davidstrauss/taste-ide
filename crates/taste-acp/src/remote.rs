//! An agent's session served to clients over a socket
//! (docs/spikes/one-keeper.md): the keeper owns the [`AgentClient`], and
//! whatever shows the conversation — the IDE's window, a phone's page —
//! holds a remote one, which takes the same [`Command`]s and gives the same
//! [`SessionEvent`]s.
//!
//! - [`Hub`] is the keeper's side. It is the session's one consumer: it
//!   numbers every event and keeps the recent ones, so a client that
//!   connects again says the last number it heard and is told what lies
//!   above it. Any number of clients may be connected, none included.
//! - [`connect`] is the other side, and returns an [`AgentClient`].
//!
//! **Requests that wait on the user cross by number.** A permission request
//! and an agent's questions carry a live reply handle in this process
//! ([`SessionEvent::Permission`]); the hub keeps the handle and sends a
//! number. The first answer to a number is the answer. Every other client
//! holding it sees its own reply closed and a [`SessionEvent::Withdrawn`],
//! exactly as when the agent takes a request back. A client that connects
//! is asked whatever is still open.
//!
//! **Leaving is not answering.** A reply dropped unanswered means `cancel`
//! to the agent, and a window that closes drops every reply it holds. So a
//! dropped reply counts only while its client stays connected ([`LEAVING`]).
//!
//! The wire is one JSON value a line, over any byte stream.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_client_protocol::v1::schema::{
    AuthMethod, AuthMethodId, ContentBlock, CreateElicitationRequest, CreateElicitationResponse,
    RequestPermissionOutcome, RequestPermissionRequest, SessionConfigId, SessionConfigOption,
    SessionConfigValueId, SessionModeId, SessionModeState, SessionUpdate, StopReason, Usage,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use taste_core::chatarchive::Numbered;
use taste_core::queued::{Queued, Reference};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::sync::{mpsc, oneshot, watch};
use tracing_mutex::stdsync::Mutex;

use crate::count::Counter;
use crate::session::{
    AgentClient, Command, ElicitationReply, Live, PermissionReply, RemoteHandle, SessionEvent,
};
use crate::AgentSpec;

/// The wire's version. The two ends are usually one build, and are not
/// after an upgrade: a keeper refuses a client of another version, which
/// is how a new window learns to have the keeper restarted.
pub const PROTOCOL: u32 = 1;

/// The longest line either side reads: a prompt with pictures in it is
/// one line.
const MAX_LINE: u64 = 64 * 1024 * 1024;

/// How much of the recent conversation a hub keeps for clients that come
/// back. One further behind reads the conversation's record.
const KEEP_BYTES: usize = 16 * 1024 * 1024;

/// How long a reply dropped unanswered waits before it counts as `cancel`,
/// for its client's own end to show that it was leaving instead.
const LEAVING: Duration = Duration::from_millis(250);

/// How far a client has heard: an event's number, and whose. Another hub —
/// the keeper started again — numbers from the start, so its numbers say
/// nothing of this one's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub hub: u64,
    pub n: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FromClient {
    Hello {
        protocol: u32,
        /// The last event this client heard; none for one that starts.
        have: Option<Mark>,
    },
    Prompt {
        blocks: Vec<ContentBlock>,
        queued: Option<WireQueued>,
        id: Option<String>,
    },
    Cancel,
    CancelAll,
    Withdraw(String),
    Expedite(String),
    Authenticate(AuthMethodId),
    SetMode(SessionModeId),
    SetConfigOption(SessionConfigId, SessionConfigValueId),
    SetConfigBool(SessionConfigId, bool),
    /// End the agent on purpose ([`AgentClient::stop`]).
    Stop,
    Permit {
        ask: u64,
        outcome: RequestPermissionOutcome,
    },
    Answer {
        ask: u64,
        response: CreateElicitationResponse,
    },
    /// The reply to `ask` was dropped: `cancel`, unless the client is
    /// leaving ([`LEAVING`]).
    Unanswered {
        ask: u64,
    },
}

/// [`Queued`] without what only its own process has: its clock, and the
/// chat's live count of the agent's messages and steps. The session keeps
/// that count itself ([`Counter`]) and the hub knows what it was at every
/// event, so a message's note is right with no window open to count for it.
#[derive(Debug, Serialize, Deserialize)]
struct WireQueued {
    waited_ms: u64,
    after: Reference,
    /// The last event its writer had heard, which is where it was written.
    heard: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FromHub {
    Hello {
        hub: u64,
        hosted: bool,
        steers: bool,
        /// Set when the hub no longer holds everything above what the
        /// client has: its events start here, and the record has the rest.
        behind: Option<u64>,
    },
    /// The client is not served; the connection ends.
    Refused(String),
    Event {
        n: u64,
        steers: bool,
        event: Box<WireEvent>,
    },
}

/// [`SessionEvent`], with its reply handles as numbers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireEvent {
    AuthRequired {
        methods: Vec<AuthMethod>,
    },
    PromptFailed {
        message: String,
    },
    SessionLost {
        why: String,
        cut_turn: bool,
        resumed: Result<(), String>,
    },
    Ready {
        session_id: String,
        restored: bool,
        replayed: bool,
        restore_failed: bool,
        modes: Option<SessionModeState>,
        config_options: Vec<SessionConfigOption>,
    },
    Reattaching {
        through: u64,
    },
    Update(SessionUpdate, Option<Numbered>),
    TurnRunning {
        since: u64,
    },
    Permission {
        ask: u64,
        request: RequestPermissionRequest,
    },
    Elicitation {
        ask: u64,
        request: CreateElicitationRequest,
    },
    /// This request is over: answered, or taken back by the agent.
    Settled {
        ask: u64,
    },
    QueuedJoined {
        count: usize,
    },
    QueuedDropped {
        count: usize,
    },
    QueuedWithdrawn {
        ids: Vec<String>,
    },
    Steered {
        id: Option<String>,
    },
    SteerDeclined {
        id: Option<String>,
    },
    QueuedHandedOver {
        ids: Vec<String>,
    },
    TurnCancelled,
    TurnEnded {
        reason: StopReason,
        usage: Option<Usage>,
    },
    ModeChangeFailed {
        mode: SessionModeId,
        message: String,
    },
    CommandFailed {
        message: String,
    },
    ConfigSet(Vec<SessionConfigOption>),
    Closed(Option<String>),
}

impl WireEvent {
    /// The request this event asks, when it asks one.
    fn asks(&self) -> Option<u64> {
        match self {
            WireEvent::Permission { ask, .. } | WireEvent::Elicitation { ask, .. } => Some(*ask),
            _ => None,
        }
    }
}

enum Reply {
    Permission(PermissionReply),
    Elicitation(ElicitationReply),
}

impl Reply {
    fn is_closed(&self) -> bool {
        match self {
            Reply::Permission(reply) => reply.is_closed(),
            Reply::Elicitation(reply) => reply.is_closed(),
        }
    }
}

struct Logged {
    n: u64,
    /// The event as it goes to every client.
    line: Vec<u8>,
    /// The request it asks, when it asks one.
    asks: Option<u64>,
    /// The agent's messages and steps up to and with this event.
    counted: u64,
}

#[derive(Default)]
struct State {
    log: VecDeque<Logged>,
    bytes: usize,
    last: u64,
    asks: HashMap<u64, Reply>,
    /// The session's current `Ready`, its mode and options as they are now,
    /// and each open request, under their numbers: what a client is told
    /// on connecting even when it lies below what the client has.
    standing: Vec<(u64, WireEvent)>,
    counter: Counter,
    /// The count before the first event still kept.
    counted_before: u64,
}

impl State {
    /// The session's `Ready` follows its mode and options, so a client that
    /// connects later starts from what they are.
    fn follow(&mut self, event: &WireEvent) {
        let ready = self.standing.iter_mut().find_map(|(_, event)| match event {
            WireEvent::Ready {
                modes,
                config_options,
                ..
            } => Some((modes, config_options)),
            _ => None,
        });
        let Some((modes, options)) = ready else {
            return;
        };
        match event {
            WireEvent::ConfigSet(now) => options.clone_from(now),
            WireEvent::Update(SessionUpdate::ConfigOptionUpdate(now), _) => {
                options.clone_from(&now.config_options);
            }
            WireEvent::Update(SessionUpdate::CurrentModeUpdate(now), _) => {
                if let Some(modes) = modes {
                    modes.current_mode_id = now.current_mode_id.clone();
                }
            }
            _ => {}
        }
    }

    /// Whether the log still holds everything after `have`.
    fn covers(&self, have: u64) -> bool {
        self.log
            .front()
            .map_or(have >= self.last, |first| first.n <= have + 1)
    }

    /// How many messages and steps of the agent's there were at event `n`.
    fn counted_at(&self, n: u64) -> u64 {
        self.log
            .iter()
            .rev()
            .find(|logged| logged.n <= n)
            .map_or(self.counted_before, |logged| logged.counted)
    }
}

struct Inner {
    client: AgentClient,
    /// Which hub this is ([`Mark::hub`]).
    id: u64,
    /// How many bytes of the recent conversation are kept.
    keep: usize,
    state: Mutex<State>,
    /// The last event's number, and whether the session is over: what a
    /// connection waits on.
    tide: watch::Sender<(u64, bool)>,
}

/// One agent's session, served to whoever connects. Dropping the last
/// handle and connection drops the [`AgentClient`].
#[derive(Clone)]
pub struct Hub(Arc<Inner>);

impl Hub {
    /// Take `client` over, its events included. Runs on the current tokio
    /// runtime.
    pub fn new(client: AgentClient) -> Self {
        Self::keeping(client, KEEP_BYTES)
    }

    /// [`Hub::new`], keeping `keep` bytes of the recent conversation.
    pub fn keeping(client: AgentClient, keep: usize) -> Self {
        let events = client.events.clone();
        let hub = Self(Arc::new(Inner {
            client,
            id: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos() as u64),
            keep,
            state: Mutex::default(),
            tide: watch::channel((0, false)).0,
        }));
        // Weak: the session ends when the hub is let go, not the reverse.
        let weak = Arc::downgrade(&hub.0);
        tokio::spawn(async move {
            while let Ok(event) = events.recv().await {
                let Some(inner) = weak.upgrade() else { return };
                inner.hear(event);
            }
            if let Some(inner) = weak.upgrade() {
                inner.tide.send_modify(|(_, over)| *over = true);
            }
        });
        hub
    }

    /// The session itself, for what the keeper does on its own account.
    pub fn client(&self) -> &AgentClient {
        &self.0.client
    }

    /// Serve one client until it goes or the session is over.
    pub async fn serve(&self, stream: impl AsyncRead + AsyncWrite + Send + 'static) -> Result<()> {
        let (read, mut write) = tokio::io::split(stream);
        let mut read = BufReader::new(read);
        let have = match next_line::<FromClient>(&mut read).await? {
            Some(FromClient::Hello { protocol, have }) if protocol == PROTOCOL => have,
            Some(FromClient::Hello { protocol, .. }) => {
                let why = format!("this keeper speaks version {PROTOCOL}, not {protocol}");
                return send_line(&mut write, &FromHub::Refused(why)).await;
            }
            Some(_) => bail!("a client that did not say hello"),
            None => return Ok(()),
        };

        let (hello, standing, mut at, joined) = {
            let state = self.0.state();
            let (have, covered) = match have {
                None => (0, state.covers(0)),
                Some(mark) if mark.hub == self.0.id => (mark.n, state.covers(mark.n)),
                // Another hub's: what lies between is the record's to say.
                Some(_) => (0, false),
            };
            let at = if covered {
                have
            } else {
                state.log.front().map_or(state.last, |first| first.n - 1)
            };
            let standing: Vec<(u64, WireEvent)> = state
                .standing
                .iter()
                .filter(|(n, _)| *n <= at)
                .cloned()
                .collect();
            let hello = FromHub::Hello {
                hub: self.0.id,
                hosted: self.0.client.hosted(),
                steers: self.0.client.steers(),
                behind: (!covered).then_some(at + 1),
            };
            (hello, standing, at, state.last)
        };
        send_line(&mut write, &hello).await?;
        for (n, event) in standing {
            let steers = self.0.client.steers();
            let event = Box::new(event);
            send_line(&mut write, &FromHub::Event { n, steers, event }).await?;
        }

        let here = Arc::new(AtomicBool::new(true));
        let _gone = Gone(here.clone());
        let mut tide = self.0.tide.subscribe();
        let mut told_turn = false;
        let commands = async {
            while let Some(said) = next_line::<FromClient>(&mut read).await? {
                self.0.act(said, &here);
            }
            anyhow::Ok(())
        };
        let events = async {
            loop {
                let (last, over) = *tide.borrow_and_update();
                while at < last {
                    let Some((next, line)) = self.0.after(at, joined)? else {
                        break;
                    };
                    at = next;
                    if let Some(line) = line {
                        write.write_all(&line).await?;
                    }
                }
                if !told_turn && at >= joined {
                    // Caught up: is there a turn under way?
                    let Some(turn) = self.0.turn_at(at) else {
                        continue;
                    };
                    told_turn = true;
                    if let Some(since) = turn {
                        let steers = self.0.client.steers();
                        let event = Box::new(WireEvent::TurnRunning { since });
                        let line = line_of(&FromHub::Event {
                            n: at,
                            steers,
                            event,
                        })?;
                        write.write_all(&line).await?;
                    }
                }
                write.flush().await?;
                if over || tide.changed().await.is_err() {
                    let _ = write.shutdown().await;
                    return anyhow::Ok(());
                }
            }
        };
        // A client that goes takes its connection with it, whatever was
        // still being written to it.
        tokio::select! {
            ended = commands => ended,
            ended = events => ended,
        }
    }
}

/// Marks a connection gone when its serving ends, however it ends.
struct Gone(Arc<AtomicBool>);

impl Drop for Gone {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Inner {
    fn state(&self) -> tracing_mutex::stdsync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One event of the session's, numbered and kept.
    fn hear(&self, event: SessionEvent) {
        let mut state = self.state();
        let n = state.last + 1;
        let event = match event {
            SessionEvent::Permission { request, reply } => {
                state.asks.insert(n, Reply::Permission(reply));
                WireEvent::Permission { ask: n, request }
            }
            SessionEvent::Elicitation { request, reply } => {
                state.asks.insert(n, Reply::Elicitation(reply));
                WireEvent::Elicitation { ask: n, request }
            }
            // Which one was taken back is told by its reply, closed by now.
            SessionEvent::Withdrawn => {
                let mut closed: Vec<u64> = state
                    .asks
                    .iter()
                    .filter(|(_, reply)| reply.is_closed())
                    .map(|(ask, _)| *ask)
                    .collect();
                closed.sort_unstable();
                for ask in closed {
                    self.settle(&mut state, ask);
                }
                return;
            }
            SessionEvent::AuthRequired { methods } => WireEvent::AuthRequired { methods },
            SessionEvent::PromptFailed { message } => WireEvent::PromptFailed { message },
            SessionEvent::SessionLost {
                why,
                cut_turn,
                resumed,
            } => WireEvent::SessionLost {
                why,
                cut_turn,
                resumed,
            },
            SessionEvent::Ready {
                session_id,
                restored,
                replayed,
                restore_failed,
                modes,
                config_options,
            } => WireEvent::Ready {
                session_id,
                restored,
                replayed,
                restore_failed,
                modes,
                config_options,
            },
            SessionEvent::Reattaching { through } => WireEvent::Reattaching { through },
            SessionEvent::Update(update, number) => WireEvent::Update(update, number),
            SessionEvent::TurnRunning { since } => WireEvent::TurnRunning { since },
            SessionEvent::QueuedJoined { count } => WireEvent::QueuedJoined { count },
            SessionEvent::QueuedDropped { count } => WireEvent::QueuedDropped { count },
            SessionEvent::QueuedWithdrawn { ids } => WireEvent::QueuedWithdrawn { ids },
            SessionEvent::Steered { id } => WireEvent::Steered { id },
            SessionEvent::SteerDeclined { id } => WireEvent::SteerDeclined { id },
            SessionEvent::QueuedHandedOver { ids } => WireEvent::QueuedHandedOver { ids },
            SessionEvent::TurnCancelled => WireEvent::TurnCancelled,
            SessionEvent::TurnEnded { reason, usage } => WireEvent::TurnEnded { reason, usage },
            SessionEvent::ModeChangeFailed { mode, message } => {
                WireEvent::ModeChangeFailed { mode, message }
            }
            SessionEvent::CommandFailed { message } => WireEvent::CommandFailed { message },
            SessionEvent::ConfigSet(options) => WireEvent::ConfigSet(options),
            SessionEvent::Closed(why) => WireEvent::Closed(why),
        };
        self.append(&mut state, event);
    }

    fn append(&self, state: &mut State, event: WireEvent) {
        state.last += 1;
        let n = state.last;
        match &event {
            WireEvent::Ready { .. } => {
                state
                    .standing
                    .retain(|(_, standing)| !matches!(standing, WireEvent::Ready { .. }));
                state.standing.push((n, event.clone()));
            }
            WireEvent::Settled { ask } => state.standing.retain(|(n, _)| n != ask),
            _ if event.asks().is_some() => state.standing.push((n, event.clone())),
            _ => state.follow(&event),
        }
        match &event {
            WireEvent::Update(update, _) => state.counter.hear(update),
            WireEvent::TurnEnded { .. }
            | WireEvent::PromptFailed { .. }
            | WireEvent::SessionLost { .. } => state.counter.message_over(),
            _ => {}
        }
        let counted = state.counter.progress().get();
        let asks = event.asks();
        let line = line_of(&FromHub::Event {
            n,
            steers: self.client.steers(),
            event: Box::new(event),
        })
        .unwrap_or_else(|e| {
            tracing::error!("event {n} reaches no client: {e:#}");
            Vec::new()
        });
        state.bytes += line.len();
        state.log.push_back(Logged {
            n,
            line,
            asks,
            counted,
        });
        while state.bytes > self.keep && state.log.len() > 1 {
            if let Some(first) = state.log.pop_front() {
                state.bytes -= first.line.len();
                state.counted_before = first.counted;
            }
        }
        self.tide.send_modify(|(last, _)| *last = n);
    }

    /// Request `ask` is over, for every client that holds it.
    fn settle(&self, state: &mut State, ask: u64) -> Option<Reply> {
        let reply = state.asks.remove(&ask)?;
        self.append(state, WireEvent::Settled { ask });
        Some(reply)
    }

    /// Whether a turn is under way at event `at`, and since when: none when
    /// more has happened by now, which may have ended it.
    fn turn_at(&self, at: u64) -> Option<Option<u64>> {
        let state = self.state();
        (state.last == at).then(|| self.client.turn_since())
    }

    /// The event after `at`, as its line: none for a request that was over
    /// before the client `joined`, which it has nothing to do about. One
    /// taken back since is told like any event, and then so is its end. An
    /// error when the log no longer holds the event: the client fell
    /// further behind than is kept.
    #[allow(clippy::type_complexity)]
    fn after(&self, at: u64, joined: u64) -> Result<Option<(u64, Option<Vec<u8>>)>> {
        let state = self.state();
        let Some(first) = state.log.front().map(|logged| logged.n) else {
            return Ok(None);
        };
        if first > at + 1 {
            bail!("a client fell behind what is kept");
        }
        let Some(logged) = state.log.get((at + 1 - first) as usize) else {
            return Ok(None);
        };
        let over = logged.n <= joined
            && logged
                .asks
                .is_some_and(|ask| !state.asks.contains_key(&ask));
        Ok(Some((logged.n, (!over).then(|| logged.line.clone()))))
    }

    /// What a client asked for.
    fn act(self: &Arc<Self>, said: FromClient, here: &Arc<AtomicBool>) {
        let command = match said {
            FromClient::Hello { .. } => return,
            FromClient::Prompt { blocks, queued, id } => Command::Prompt {
                blocks,
                queued: queued.map(|queued| self.queued(queued)),
                id,
            },
            FromClient::Cancel => Command::Cancel,
            FromClient::CancelAll => Command::CancelAll,
            FromClient::Withdraw(id) => Command::Withdraw(id),
            FromClient::Expedite(id) => Command::Expedite(id),
            FromClient::Authenticate(method) => Command::Authenticate(method),
            FromClient::SetMode(mode) => Command::SetMode(mode),
            FromClient::SetConfigOption(config, value) => Command::SetConfigOption(config, value),
            FromClient::SetConfigBool(config, value) => Command::SetConfigBool(config, value),
            FromClient::Stop => return self.client.stop(),
            FromClient::Permit { ask, outcome } => {
                let settled = self.settle(&mut self.state(), ask);
                if let Some(Reply::Permission(reply)) = settled {
                    let _ = reply.send(outcome);
                }
                return;
            }
            FromClient::Answer { ask, response } => {
                let settled = self.settle(&mut self.state(), ask);
                if let Some(Reply::Elicitation(reply)) = settled {
                    let _ = reply.send(response);
                }
                return;
            }
            FromClient::Unanswered { ask } => {
                let (inner, here) = (self.clone(), here.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(LEAVING).await;
                    if here.load(Ordering::SeqCst) {
                        // Dropped, which is `cancel` to the agent.
                        drop(inner.settle(&mut inner.state(), ask));
                    }
                });
                return;
            }
        };
        // A session that is over has said so (`Closed`).
        if self.client.send(command).is_err() {
            tracing::debug!("a client's command came after its session ended");
        }
    }

    fn queued(&self, queued: WireQueued) -> Queued {
        let state = self.state();
        let writing = matches!(queued.after, Reference::Writing(_));
        let waited = Duration::from_millis(queued.waited_ms);
        Queued {
            at: Instant::now()
                .checked_sub(waited)
                .unwrap_or_else(Instant::now),
            after: queued.after,
            progress: self.client.progress(),
            seen: state.counted_at(queued.heard) + u64::from(writing),
        }
    }
}

/// A connection to an agent's [`Hub`].
pub struct Connected {
    /// The agent, as if it ran here. Dropping it disconnects and does
    /// nothing to the agent.
    pub client: AgentClient,
    hub: u64,
    heard: Arc<AtomicU64>,
    /// Set when the hub does not have everything above what was asked for —
    /// it kept only so much, or it is another hub than the one heard: the
    /// first event it has, the record having the rest.
    pub behind: Option<u64>,
}

impl Connected {
    /// The last event received, for a later [`connect`].
    pub fn heard(&self) -> Mark {
        Mark {
            hub: self.hub,
            n: self.heard.load(Ordering::SeqCst),
        }
    }
}

/// Connect to a hub over `stream`: `spec` is the agent it runs, and `have`
/// the last event this side heard, if it has been connected before.
pub async fn connect(
    stream: impl AsyncRead + AsyncWrite + Send + 'static,
    spec: AgentSpec,
    have: Option<Mark>,
) -> Result<Connected> {
    let (read, mut write) = tokio::io::split(stream);
    let mut read = BufReader::new(read);
    let hello = FromClient::Hello {
        protocol: PROTOCOL,
        have,
    };
    send_line(&mut write, &hello).await?;
    let (hub, hosted, steers, behind) = match next_line::<FromHub>(&mut read).await? {
        Some(FromHub::Hello {
            hub,
            hosted,
            steers,
            behind,
        }) => (hub, hosted, steers, behind),
        Some(FromHub::Refused(why)) => bail!("the keeper refused: {why}"),
        Some(FromHub::Event { .. }) => bail!("the keeper did not say hello"),
        None => bail!("the keeper hung up"),
    };

    let (command_tx, command_rx) = async_channel::unbounded::<Command>();
    let (event_tx, event_rx) = async_channel::unbounded::<SessionEvent>();
    let (out, mut outgoing) = mpsc::unbounded_channel::<FromClient>();
    // Only the command task holds the way out strongly, and it ends with
    // the client: everything else finds it gone, and the socket closes.
    let weak = out.downgrade();
    let live = Arc::new(Live::default());
    live.steers.store(steers, Ordering::Relaxed);
    let heard = Arc::new(AtomicU64::new(
        have.filter(|mark| mark.hub == hub).map_or(0, |mark| mark.n),
    ));

    tokio::spawn(async move {
        while let Some(said) = outgoing.recv().await {
            if send_line(&mut write, &said).await.is_err() {
                break;
            }
        }
        let _ = write.shutdown().await;
    });

    let heard_by_commands = heard.clone();
    tokio::spawn(async move {
        while let Ok(command) = command_rx.recv().await {
            let said = match command {
                Command::Prompt { blocks, queued, id } => FromClient::Prompt {
                    blocks,
                    queued: queued.map(|queued| WireQueued {
                        waited_ms: queued.at.elapsed().as_millis() as u64,
                        after: queued.after,
                        heard: heard_by_commands.load(Ordering::SeqCst),
                    }),
                    id,
                },
                Command::Cancel => FromClient::Cancel,
                Command::CancelAll => FromClient::CancelAll,
                Command::Withdraw(id) => FromClient::Withdraw(id),
                Command::Expedite(id) => FromClient::Expedite(id),
                Command::Authenticate(method) => FromClient::Authenticate(method),
                Command::SetMode(mode) => FromClient::SetMode(mode),
                Command::SetConfigOption(config, value) => {
                    FromClient::SetConfigOption(config, value)
                }
                Command::SetConfigBool(config, value) => FromClient::SetConfigBool(config, value),
                // What waits behind a turn is the hub's already: there is
                // nobody to hand it to.
                Command::HandOver(reply) => {
                    let _ = reply.send(None);
                    continue;
                }
                // The session says this to itself, where it runs.
                Command::FollowHostTurn { .. } => continue,
            };
            if out.send(said).is_err() {
                break;
            }
        }
    });

    let live_heard = live.clone();
    let heard_by_events = heard.clone();
    let replies = weak.clone();
    tokio::spawn(async move {
        let mut open: HashMap<u64, Settle> = HashMap::new();
        let mut said_closed = false;
        let why = loop {
            let (n, steers, event) = match next_line::<FromHub>(&mut read).await {
                Ok(Some(FromHub::Event { n, steers, event })) => (n, steers, *event),
                Ok(Some(_)) => continue,
                Ok(None) => break None,
                Err(e) => break Some(format!("{e:#}")),
            };
            live_heard.steers.store(steers, Ordering::Relaxed);
            heard_by_events.fetch_max(n, Ordering::SeqCst);
            let event = match event {
                WireEvent::Permission { ask, request } => {
                    let (reply, answered) = oneshot::channel();
                    let settle = answer(replies.clone(), ask, answered, move |outcome| {
                        FromClient::Permit { ask, outcome }
                    });
                    open.insert(ask, settle);
                    SessionEvent::Permission { request, reply }
                }
                WireEvent::Elicitation { ask, request } => {
                    let (reply, answered) = oneshot::channel();
                    let settle = answer(replies.clone(), ask, answered, move |response| {
                        FromClient::Answer { ask, response }
                    });
                    open.insert(ask, settle);
                    SessionEvent::Elicitation { request, reply }
                }
                WireEvent::Settled { ask } => {
                    // Still held here: somebody else answered it, or the
                    // agent took it back. Its reply is closed before the
                    // event says so, which is how the pane tells which.
                    let (closed, is_closed) = oneshot::channel();
                    let held = open
                        .remove(&ask)
                        .is_some_and(|settle| settle.send(closed).is_ok());
                    if !held || is_closed.await.is_err() {
                        continue;
                    }
                    SessionEvent::Withdrawn
                }
                WireEvent::AuthRequired { methods } => SessionEvent::AuthRequired { methods },
                WireEvent::PromptFailed { message } => SessionEvent::PromptFailed { message },
                WireEvent::SessionLost {
                    why,
                    cut_turn,
                    resumed,
                } => SessionEvent::SessionLost {
                    why,
                    cut_turn,
                    resumed,
                },
                WireEvent::Ready {
                    session_id,
                    restored,
                    replayed,
                    restore_failed,
                    modes,
                    config_options,
                } => SessionEvent::Ready {
                    session_id,
                    restored,
                    replayed,
                    restore_failed,
                    modes,
                    config_options,
                },
                WireEvent::Reattaching { through } => SessionEvent::Reattaching { through },
                WireEvent::Update(update, number) => SessionEvent::Update(update, number),
                WireEvent::TurnRunning { since } => SessionEvent::TurnRunning { since },
                WireEvent::QueuedJoined { count } => SessionEvent::QueuedJoined { count },
                WireEvent::QueuedDropped { count } => SessionEvent::QueuedDropped { count },
                WireEvent::QueuedWithdrawn { ids } => SessionEvent::QueuedWithdrawn { ids },
                WireEvent::Steered { id } => SessionEvent::Steered { id },
                WireEvent::SteerDeclined { id } => SessionEvent::SteerDeclined { id },
                WireEvent::QueuedHandedOver { ids } => SessionEvent::QueuedHandedOver { ids },
                WireEvent::TurnCancelled => SessionEvent::TurnCancelled,
                WireEvent::TurnEnded { reason, usage } => SessionEvent::TurnEnded { reason, usage },
                WireEvent::ModeChangeFailed { mode, message } => {
                    SessionEvent::ModeChangeFailed { mode, message }
                }
                WireEvent::CommandFailed { message } => SessionEvent::CommandFailed { message },
                WireEvent::ConfigSet(options) => SessionEvent::ConfigSet(options),
                WireEvent::Closed(why) => {
                    said_closed = true;
                    SessionEvent::Closed(why)
                }
            };
            if event_tx.send(event).await.is_err() {
                return;
            }
        };
        if !said_closed {
            let why = why.unwrap_or_else(|| "the connection to the keeper ended".into());
            let _ = event_tx.send(SessionEvent::Closed(Some(why))).await;
        }
    });

    let stop = move || {
        if let Some(out) = weak.upgrade() {
            let _ = out.send(FromClient::Stop);
        }
    };
    Ok(Connected {
        client: AgentClient::remote(
            spec,
            command_tx,
            event_rx,
            live,
            RemoteHandle {
                hosted,
                stop: Box::new(stop),
            },
        ),
        hub,
        heard,
        behind,
    })
}

/// Tells the task waiting on a reply that its request is over elsewhere:
/// it closes the reply, and then says so.
type Settle = oneshot::Sender<oneshot::Sender<()>>;

/// Send what the user answers to request `ask`, or that they dropped it,
/// unless it is settled first.
fn answer<T: Send + 'static>(
    out: mpsc::WeakUnboundedSender<FromClient>,
    ask: u64,
    mut answered: oneshot::Receiver<T>,
    say: impl FnOnce(T) -> FromClient + Send + 'static,
) -> Settle {
    let (settle, settled) = oneshot::channel::<oneshot::Sender<()>>();
    tokio::spawn(async move {
        let said = tokio::select! {
            biased;
            got = &mut answered => match got {
                Ok(value) => say(value),
                Err(_) => FromClient::Unanswered { ask },
            },
            closed = settled => {
                drop(answered);
                if let Ok(closed) = closed {
                    let _ = closed.send(());
                }
                return;
            }
        };
        // Gone once the client is: a window that left answered nothing.
        if let Some(out) = out.upgrade() {
            let _ = out.send(said);
        }
    });
    settle
}

async fn send_line(write: &mut (impl AsyncWrite + Unpin), value: &impl Serialize) -> Result<()> {
    write.write_all(&line_of(value)?).await?;
    write.flush().await?;
    Ok(())
}

fn line_of(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut line = serde_json::to_vec(value).context("writing a line for the socket")?;
    line.push(b'\n');
    Ok(line)
}

/// The next line's value; none at the stream's end.
async fn next_line<T: serde::de::DeserializeOwned>(
    read: &mut (impl AsyncBufRead + Unpin),
) -> Result<Option<T>> {
    let mut line = Vec::new();
    let length = read.take(MAX_LINE).read_until(b'\n', &mut line).await?;
    if length == 0 {
        return Ok(None);
    }
    if line.last() != Some(&b'\n') {
        bail!("a line on the socket was cut short");
    }
    serde_json::from_slice(&line)
        .map(Some)
        .context("reading a line from the socket")
}
