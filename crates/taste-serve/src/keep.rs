//! The keeper's work, with no window: attached to each agent that runs a
//! conversation, it answers what can be answered without the user, holds
//! the rest for a while, and then declines it once and keeps it for them
//! (docs/spikes/agent-continuity.md, phase 5).
//!
//! The keeper is a client of the agents like the IDE is, and attaches the
//! same way — through the agent host in each container, as an attach-only
//! session ([`taste_acp::Restore::attach_only`]) that starts nothing. What
//! the agents say meanwhile is in their hosts' journals, which the
//! returning chat attaches to, so the keeper writes no transcript. What it
//! does serve is what a turn needs to go on: the agent's file reads and
//! writes (`fs/*`), its permission requests and questions, and — through
//! the server it is given — its MCP calls, of which those that need the
//! window are held and then refused ([`taste_mcp::Detached`]).
//!
//! Its end is one of two. Every attachment over and none for
//! [`Timing::idle`]: it exits. Or a newer client is taking over
//! ([`Keep::drain`]): it stops taking anything new and exits once nothing
//! it serves is in flight and every agent it had is the newer client's,
//! or after [`Timing::drain`] whatever is.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use agent_client_protocol::v1::schema::{
    CreateElicitationResponse, ElicitationAction, RequestPermissionOutcome, SessionUpdate,
};
use taste_acp::{AgentClient, AgentHome, AgentSpec, Relocation, Restore, SessionEvent};
use taste_core::environment::EnvironmentId;
use taste_core::StandingAnswers;
use taste_mcp::{Detached, DetachedSink, McpServer};
use tokio::sync::watch;
use tracing_mutex::stdsync::Mutex;

use crate::queue::{Event, KeptKind, Queue};

/// How long the keeper waits on things.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// A request that needs the user, or a call that needs the window, is
    /// held this long for an IDE to come back before it is answered.
    pub hold: Duration,
    /// With no attachment left, the keeper exits after this.
    pub idle: Duration,
    /// Taken over, the keeper waits at most this for what is in flight.
    pub drain: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            hold: Duration::from_secs(10),
            idle: Duration::from_secs(5 * 60),
            drain: Duration::from_secs(10 * 60),
        }
    }
}

/// One agent to attach to: an environment's conversation, and where its
/// agent runs.
pub struct Target {
    pub env: EnvironmentId,
    /// The conversation's ACP session id, as the chat kept it.
    pub session: String,
    pub spec: AgentSpec,
    /// The environment's checkout, which the agent's `fs/*` requests are
    /// served from, through `files`.
    pub cwd: PathBuf,
    pub files: taste_core::files::Files,
    pub workspace_root: PathBuf,
    pub home_volume: String,
    /// The agent's container and its host.
    pub relocation: Relocation,
    pub safe_mode: bool,
    /// The chat's own auto-approve, as it was left.
    pub auto_approve: bool,
}

/// Builds an environment's [`Target`] again, its channel opened anew: what
/// a keeper whose attachment went, with the host unreachable, attaches
/// with once it can ([`Keep::set_retarget`]).
pub type Retarget = Arc<
    dyn Fn(
            EnvironmentId,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Target, String>> + Send>>
        + Send
        + Sync,
>;

/// How long a keeper goes on trying to attach again to an agent whose host
/// it lost, from the loss: past it, the agent is left to the next window.
const AGAIN_FOR: Duration = Duration::from_secs(10 * 60);

/// How one attachment's session ended, as [`Keep::serve`] tells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionEnd {
    /// Another client has the agent now.
    Superseded,
    /// The host could not be reached again after the attachment went: the
    /// agent may be running still. `ready` when the session had opened.
    HostAway { ready: bool },
    /// The agent ended, or the session did for a reason of its own.
    Other,
}

/// How the keeper ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// Nothing was attached for [`Timing::idle`].
    Idle,
    /// Taken over, and nothing was left in flight.
    Drained,
    /// Taken over, and the drain's bound ran out first.
    DrainTimedOut,
}

/// Where the keeper puts what a window would have shown: the queue, and
/// the notes each environment's agent is told on its next tool result.
pub struct QueueSink {
    queue: Queue,
    notes: Mutex<HashMap<String, Vec<String>>>,
}

impl QueueSink {
    pub fn new(queue: Queue) -> Arc<Self> {
        Arc::new(Self {
            queue,
            notes: Mutex::new(HashMap::new()),
        })
    }

    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    fn append(&self, env: &EnvironmentId, event: Event) {
        if let Err(e) = self.queue.append(env.as_str(), event) {
            tracing::warn!("keeping an event for the IDE that comes back: {e}");
        }
    }

    /// Something `env`'s agent is told on the end of its next tool result.
    pub fn note(&self, env: &EnvironmentId, text: String) {
        self.notes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(env.as_str().to_string())
            .or_default()
            .push(text);
    }
}

impl DetachedSink for QueueSink {
    fn refused(&self, env: &EnvironmentId, tool: &str) {
        self.append(env, Event::Refused { tool: tool.into() });
    }

    fn wrote(&self, env: &EnvironmentId, path: &str) {
        self.append(env, Event::Wrote { path: path.into() });
    }

    fn memory(&self, env: &EnvironmentId, tool: &str, name: &str) {
        self.append(
            env,
            Event::Memory {
                tool: tool.into(),
                name: name.into(),
            },
        );
    }

    fn take_notes(&self, env: &EnvironmentId) -> Vec<String> {
        self.notes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(env.as_str())
            .unwrap_or_default()
    }
}

/// A workspace's keeper.
pub struct Keep {
    timing: Timing,
    standing: StandingAnswers,
    sink: Arc<QueueSink>,
    draining: watch::Sender<bool>,
    /// Sessions attached now.
    live: Arc<AtomicUsize>,
    /// When the last of them ended, while none is.
    alone_since: Mutex<Option<Instant>>,
    /// When it began serving, RFC 3339: the stretch's start.
    since: String,
    /// The environments it attached to, and how many turns ran in each
    /// while it served: written down as each one's stretch when it stops
    /// serving ([`Event::Away`]).
    served: Mutex<HashMap<String, u32>>,
    /// The stretch is written once.
    stretch_written: std::sync::atomic::AtomicBool,
    /// How an environment's target is built again, when the keeper was
    /// given a way; without one, an attachment lost is not tried again.
    retarget: Mutex<Option<Retarget>>,
}

impl Keep {
    /// A keeper for the workspace whose queue is `queue`, answering from
    /// `standing`, and putting `server` in its detached mode: since now,
    /// with the keeper's hold.
    pub fn new(
        queue: Queue,
        standing: StandingAnswers,
        server: &McpServer,
        timing: Timing,
    ) -> Arc<Self> {
        let sink = QueueSink::new(queue);
        let (draining, watching) = watch::channel(false);
        server.set_detached(Detached {
            since: SystemTime::now(),
            hold: timing.hold,
            draining: watching,
            sink: sink.clone(),
        });
        Arc::new(Self {
            timing,
            standing,
            sink,
            draining,
            live: Arc::default(),
            alone_since: Mutex::new(Some(Instant::now())),
            since: taste_core::state::now_rfc3339(),
            served: Mutex::new(HashMap::new()),
            stretch_written: std::sync::atomic::AtomicBool::new(false),
            retarget: Mutex::new(None),
        })
    }

    /// How to build an environment's target again, for an attachment lost
    /// with its host unreachable (a VM paused and going on, an ssh blip):
    /// the keeper attaches again once it can, rather than leaving the
    /// agent working with no client until a window returns — its
    /// permission requests declined and its questions cancelled by the host
    /// meanwhile (2026-12-06).
    pub fn set_retarget(&self, retarget: Retarget) {
        *self.retarget.lock().unwrap_or_else(|e| e.into_inner()) = Some(retarget);
    }

    pub fn sink(&self) -> &Arc<QueueSink> {
        &self.sink
    }

    /// Sessions attached now.
    pub fn attached(&self) -> usize {
        self.live.load(Ordering::SeqCst)
    }

    /// Whether a newer client is taking over.
    pub fn draining(&self) -> bool {
        *self.draining.borrow()
    }

    /// A newer client is taking over: nothing new is taken on, a call that
    /// needs the window is handed back to the agent host for it, and the
    /// keeper ends once what it serves is done ([`Self::run`]).
    pub fn drain(&self) {
        self.draining.send_replace(true);
    }

    /// Attach to `target`'s agent, on the current runtime. Starts nothing:
    /// if no agent runs that conversation, it says so and is done. An
    /// attachment lost with the host unreachable is made again, while the
    /// keeper is not being taken over ([`Self::attach_again`]).
    pub fn attach(self: &Arc<Self>, target: Target) {
        let env = target.env.clone();
        let auto_approve = target.auto_approve;
        let Some(client) = Self::client_for(target) else {
            return;
        };
        self.live.fetch_add(1, Ordering::SeqCst);
        let keep = self.clone();
        tokio::spawn(async move {
            let mut next = Some((client, auto_approve));
            let mut lost: Option<Instant> = None;
            while let Some((client, auto_approve)) = next.take() {
                match keep.serve(&env, client, auto_approve).await {
                    SessionEnd::HostAway { ready } => {
                        // Counted from the first loss since the agent was
                        // last reached, so a later blip has its own bound.
                        let since = match lost {
                            Some(since) if !ready => since,
                            _ => Instant::now(),
                        };
                        lost = Some(since);
                        next = keep.attach_again(&env, since).await;
                    }
                    SessionEnd::Superseded | SessionEnd::Other => {}
                }
            }
            if keep.live.fetch_sub(1, Ordering::SeqCst) == 1 {
                *keep.alone_since.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            }
        });
    }

    /// The client attached to `target`'s agent, or `None`, said, when it
    /// could not be made.
    fn client_for(target: Target) -> Option<AgentClient> {
        let restore = Restore {
            session: target.session.clone(),
            history_here: true,
            have: None,
            attach_only: true,
        };
        let bridge = taste_acp::sandbox::mcp_bridge_command(&target.relocation.mcp_socket);
        match AgentClient::spawn(
            target.spec,
            target.cwd,
            target.files,
            target.workspace_root,
            Some(bridge),
            Some(target.relocation.mcp_socket.clone()),
            AgentHome {
                environment: target.env.to_string(),
                volume: target.home_volume,
            },
            Some(target.relocation),
            None,
            target.safe_mode,
            Some(restore),
            None,
        ) {
            Ok(client) => Some(client),
            Err(e) => {
                tracing::warn!("keeper: {}: {e}", target.env);
                None
            }
        }
    }

    /// Wait, then build `env`'s target again and attach, with a growing
    /// wait between tries, until one does, the keeper is taken over, or
    /// [`AGAIN_FOR`] has passed since `since`. `None` when it gave up.
    async fn attach_again(
        self: &Arc<Self>,
        env: &EnvironmentId,
        since: Instant,
    ) -> Option<(AgentClient, bool)> {
        let retarget = self
            .retarget
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        let mut draining = self.draining.subscribe();
        let mut wait = Duration::from_secs(5);
        loop {
            if *draining.borrow() {
                return None;
            }
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                changed = draining.changed() => {
                    if changed.is_err() || *draining.borrow() {
                        return None;
                    }
                }
            }
            match retarget(env.clone()).await {
                Ok(target) => {
                    tracing::info!("keeper: {env}: attaching to its agent again");
                    let auto_approve = target.auto_approve;
                    return Self::client_for(target).map(|client| (client, auto_approve));
                }
                Err(why) if since.elapsed() >= AGAIN_FOR => {
                    tracing::info!(
                        "keeper: {env}: gave up attaching to its agent again after {} min ({why})",
                        AGAIN_FOR.as_secs() / 60
                    );
                    return None;
                }
                Err(why) => tracing::info!("keeper: {env}: cannot attach again yet ({why})"),
            }
            wait = (wait * 2).min(Duration::from_secs(30));
        }
    }

    /// One attachment's life: until its session ends.
    async fn serve(
        self: &Arc<Self>,
        env: &EnvironmentId,
        client: AgentClient,
        auto_approve: bool,
    ) -> SessionEnd {
        // What ends the requests this session holds: its own end.
        let (over_tx, over) = watch::channel(false);
        let mut mode: Option<String> = None;
        let mut ready = false;
        let mut end = SessionEnd::Other;
        while let Ok(event) = client.events.recv().await {
            match event {
                SessionEvent::Ready {
                    session_id, modes, ..
                } => {
                    mode = modes.map(|m| m.current_mode_id.to_string());
                    ready = true;
                    tracing::info!("keeper: attached to {env}'s agent, session {session_id}");
                    self.served
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .entry(env.as_str().to_string())
                        .or_insert(0);
                }
                // A turn this keeper follows: one running when it attached,
                // or one the agent's host began with a message handed over.
                SessionEvent::TurnRunning { .. } => {
                    *self
                        .served
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .entry(env.as_str().to_string())
                        .or_insert(0) += 1;
                }
                SessionEvent::Update(SessionUpdate::CurrentModeUpdate(update), _) => {
                    mode = Some(update.current_mode_id.to_string());
                }
                SessionEvent::Permission { request, reply } => {
                    let edits_unasked = mode
                        .as_deref()
                        .is_some_and(|m| ["acceptEdits", "auto", "bypassPermissions"].contains(&m));
                    if let Some((why, option)) = crate::permission::settle(
                        &request,
                        &self.standing,
                        edits_unasked,
                        auto_approve,
                    ) {
                        tracing::info!(
                            "keeper: {env}: answered “{}” without asking ({why:?})",
                            option.name
                        );
                        let _ = reply.send(taste_acp::session::outcome_for(option));
                        continue;
                    }
                    let title = request
                        .tool_call
                        .fields
                        .title
                        .clone()
                        .or_else(|| crate::permission::request_key(&request))
                        .unwrap_or_else(|| "a tool call".into());
                    let decline = taste_acp::session::reject_option(&request.options).cloned();
                    let asked = serde_json::to_value(&request).unwrap_or_default();
                    self.hold(
                        env,
                        over.clone(),
                        reply,
                        (KeptKind::Permission, title, asked),
                        move || match &decline {
                            Some(option) => (
                                taste_acp::session::outcome_for(option),
                                format!("“{}”", option.name),
                            ),
                            None => (RequestPermissionOutcome::Cancelled, "cancelled".into()),
                        },
                    );
                }
                SessionEvent::Elicitation { request, reply } => {
                    let title = request.message.clone();
                    let asked = serde_json::to_value(&request).unwrap_or_default();
                    let kept = (KeptKind::Question, title, asked);
                    self.hold(env, over.clone(), reply, kept, || {
                        (
                            CreateElicitationResponse::new(ElicitationAction::Cancel),
                            "cancel".into(),
                        )
                    });
                }
                SessionEvent::Closed(reason) => {
                    end = match reason.as_deref() {
                        Some(taste_acp::SUPERSEDED) => {
                            tracing::info!(
                                "keeper: {env}'s agent was taken over by another client"
                            );
                            SessionEnd::Superseded
                        }
                        // Not an end of the agent: kept as none, since the
                        // agent may well be working still.
                        // ...nor is another client holding it as this one
                        // first attaches: the window it takes over from,
                        // until that window goes.
                        Some(why)
                            if why.starts_with(taste_acp::HOST_AWAY)
                                || why == taste_core::agent_host::HELD_ELSEWHERE =>
                        {
                            tracing::info!("keeper: {env}: {why}");
                            SessionEnd::HostAway { ready }
                        }
                        why => {
                            let why = why.unwrap_or("it exited").to_string();
                            tracing::info!("keeper: {env}'s session ended: {why}");
                            self.sink.append(env, Event::Stopped { why });
                            SessionEnd::Other
                        }
                    };
                    break;
                }
                _ => {}
            }
        }
        over_tx.send_replace(true);
        end
    }

    /// Hold a request that needs the user for the hold, then answer it
    /// once — unless the session ends first (another client has it now)
    /// or the agent takes it back, or the keeper is being taken over, in
    /// which case it is held on, unanswered, until the session ends: the
    /// client taking over is asked it again by the agent host. An answer
    /// dropped would be a cancel, so the reply is kept until then.
    fn hold<T: Send + 'static>(
        self: &Arc<Self>,
        env: &EnvironmentId,
        mut over: watch::Receiver<bool>,
        mut reply: tokio::sync::oneshot::Sender<T>,
        (kind, title, asked): (KeptKind, String, serde_json::Value),
        answer: impl FnOnce() -> (T, String) + Send + 'static,
    ) {
        let keep = self.clone();
        let env = env.clone();
        let mut draining = self.draining.subscribe();
        tokio::spawn(async move {
            let deadline = tokio::time::sleep(keep.timing.hold);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    () = &mut deadline, if !*draining.borrow() => break,
                    _ = over.wait_for(|over| *over) => return,
                    () = reply.closed() => return,
                    changed = draining.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                }
            }
            let (outcome, said) = answer();
            if reply.send(outcome).is_err() {
                return;
            }
            tracing::info!("keeper: {env}: “{title}” answered {said}: no IDE is attached");
            let what = match kind {
                KeptKind::Permission => "A permission request",
                KeptKind::Question => "A question",
            };
            keep.sink.note(
                &env,
                format!(
                    "{what} (“{title}”) was answered {said} because no IDE is attached. \
                     The user is shown it when an IDE returns."
                ),
            );
            keep.sink.append(
                &env,
                Event::Kept {
                    request: kind,
                    title,
                    answer: said,
                    asked,
                },
            );
        });
    }

    /// Write down each environment's stretch — from when this keeper began
    /// serving until now, and the turns that ran — once, as it stops
    /// serving: taken over, or idle.
    fn write_stretch(&self) {
        if self.stretch_written.swap(true, Ordering::SeqCst) {
            return;
        }
        let until = taste_core::state::now_rfc3339();
        let served = self
            .served
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for (env, turns) in served {
            let Ok(env) = EnvironmentId::parse(&env) else {
                continue;
            };
            self.sink.append(
                &env,
                Event::Away {
                    from: self.since.clone(),
                    until: until.clone(),
                    turns,
                },
            );
        }
    }

    /// Run until the keeper's end, and say which: `in_flight` counts what
    /// it serves that a drain waits on — model requests through its
    /// proxy, tool calls through its server.
    pub async fn run(&self, in_flight: impl Fn() -> usize) -> Ending {
        let mut draining = self.draining.subscribe();
        loop {
            if *draining.borrow() {
                break;
            }
            let alone = *self.alone_since.lock().unwrap_or_else(|e| e.into_inner());
            if self.attached() == 0 {
                if let Some(since) = alone {
                    if since.elapsed() >= self.timing.idle {
                        self.write_stretch();
                        return Ending::Idle;
                    }
                }
            }
            tokio::select! {
                _ = draining.changed() => {}
                () = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
        // Taken over: the stretch ends here, whatever the drain still waits
        // on — the returning IDE has the agents from now.
        self.write_stretch();
        let began = Instant::now();
        loop {
            // Done once nothing is in flight and every agent it had is
            // another client's: until then a turn still leans on it — its
            // next model request would wait on nobody.
            if in_flight() == 0 && self.attached() == 0 {
                return Ending::Drained;
            }
            if began.elapsed() >= self.timing.drain {
                return Ending::DrainTimedOut;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quick() -> Timing {
        Timing {
            hold: Duration::from_millis(200),
            idle: Duration::from_millis(400),
            drain: Duration::from_millis(600),
        }
    }

    fn keeper(dir: &std::path::Path) -> (Arc<Keep>, Queue) {
        let queue = Queue::at(dir.join("state"));
        let standing = StandingAnswers::with_base_for_tests(dir, dir);
        let workspace = taste_core::Workspace::open(dir.to_path_buf());
        let registry = taste_devcontainer::EnvironmentRegistry::new_for_tests(
            dir.to_path_buf(),
            workspace.events.clone(),
            workspace.exec.clone(),
            dir.join("registry"),
        );
        let packager = taste_flatpak::Packager::new(dir.to_path_buf(), workspace.events.clone());
        let server = McpServer::new(registry, packager, workspace);
        (Keep::new(queue.clone(), standing, &server, quick()), queue)
    }

    /// With nothing attached the keeper waits out the idle time and ends;
    /// taken over, it waits for what is in flight, and no longer than the
    /// drain's bound.
    #[tokio::test]
    async fn the_keeper_ends_idle_or_drained() {
        let dir = tempfile::tempdir().unwrap();
        let (keep, _) = keeper(dir.path());
        let began = Instant::now();
        assert_eq!(keep.run(|| 0).await, Ending::Idle);
        assert!(began.elapsed() >= Duration::from_millis(400));

        let left = Arc::new(AtomicUsize::new(1));
        keep.drain();
        let counting = left.clone();
        let finishing = left.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            finishing.store(0, Ordering::SeqCst);
        });
        let began = Instant::now();
        assert_eq!(
            keep.run(move || counting.load(Ordering::SeqCst)).await,
            Ending::Drained
        );
        assert!(began.elapsed() >= Duration::from_millis(250));
        assert_eq!(keep.run(|| 1).await, Ending::DrainTimedOut);
    }

    fn rm() -> (KeptKind, String, serde_json::Value) {
        (KeptKind::Permission, "rm".into(), serde_json::Value::Null)
    }

    /// Each environment it attached to has its stretch written once, as
    /// it stops serving, with the turns that ran there.
    #[tokio::test]
    async fn a_stretch_is_written_once_as_it_stops_serving() {
        let dir = tempfile::tempdir().unwrap();
        let (keep, queue) = keeper(dir.path());
        keep.served
            .lock()
            .unwrap()
            .extend([("e-keep01".to_string(), 3), ("e-keep02".to_string(), 0)]);
        assert_eq!(keep.run(|| 0).await, Ending::Idle);
        keep.drain();
        assert_eq!(keep.run(|| 0).await, Ending::Drained);
        let mut away: Vec<(String, u32)> = queue
            .pending()
            .unwrap()
            .into_iter()
            .filter_map(|entry| match entry.event {
                Event::Away { from, until, turns } => {
                    assert!(from <= until, "{from} {until}");
                    Some((entry.env, turns))
                }
                _ => None,
            })
            .collect();
        away.sort();
        assert_eq!(
            away,
            [("e-keep01".to_string(), 3), ("e-keep02".to_string(), 0)],
            "once each"
        );
    }

    /// A request that needs the user is held for the hold, then answered
    /// once and kept, and the agent is told why on its next tool result;
    /// one whose session ends first, or that comes while the keeper is
    /// being taken over, is held on unanswered and kept by nobody.
    #[tokio::test]
    async fn a_request_is_held_then_declined_once_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (keep, queue) = keeper(dir.path());
        let env = EnvironmentId::parse("e-keep01").unwrap();
        let (_over_tx, over) = watch::channel(false);
        let (reply, answered) = tokio::sync::oneshot::channel::<&'static str>();
        let began = Instant::now();
        let asked = serde_json::json!({"message": "Which parser?"});
        keep.hold(
            &env,
            over,
            reply,
            (KeptKind::Question, "Which parser?".into(), asked.clone()),
            || ("cancel", "cancel".into()),
        );
        assert_eq!(answered.await.unwrap(), "cancel");
        assert!(began.elapsed() >= Duration::from_millis(200));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let pending = queue.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].event,
            Event::Kept {
                request: KeptKind::Question,
                title: "Which parser?".into(),
                answer: "cancel".into(),
                asked,
            }
        );
        let notes = keep.sink.take_notes(&env);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("no IDE is attached"), "{notes:?}");
        assert!(!notes[0].contains("restart"), "{notes:?}");
        assert!(keep.sink.take_notes(&env).is_empty(), "told once");

        // Its session over first: never answered, never kept.
        let (over_tx, over) = watch::channel(false);
        let (reply, mut unanswered) = tokio::sync::oneshot::channel::<&'static str>();
        keep.hold(&env, over, reply, rm(), || ("no", "no".into()));
        over_tx.send_replace(true);
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert!(matches!(
            unanswered.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));

        // Taken over: held on past the hold, unanswered.
        keep.drain();
        let (_over_tx, over) = watch::channel(false);
        let (reply, mut held) = tokio::sync::oneshot::channel::<&'static str>();
        keep.hold(&env, over, reply, rm(), || ("no", "no".into()));
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert!(matches!(
            held.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(queue.pending().unwrap().len(), 1, "nothing more kept");
    }
}
