//! A session whose agent runs under its container's agent host
//! (docs/spikes/agent-continuity.md, phase 2), against the real host
//! program, run on this machine with node — skipped where there is none —
//! and the deterministic fake agent the host's own tests run
//! (`taste-devcontainer/tests/fixtures/fake-acp-agent.js`), so a turn lived
//! across a lost attachment can be compared with the same turn lived
//! attached.
//!
//! What is proven is the session's half: the line pump, the attach path
//! beside resume and load, and the chat record's numbers. The same paths
//! against a real container, and in a VM, are `tests/relocation.rs` and
//! `taste-devcontainer`'s `tests/provision.rs`.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::v1::schema::{ContentBlock, SessionUpdate};
use taste_acp::{AgentClient, AgentHome, AgentSpec, HostAgent, Relocation, Restore, SessionEvent};
use taste_core::agent_host::{HostLink, HostService, Opening};
use taste_core::chatarchive::{ChatArchive, Entry, Numbered};
use taste_core::environment::{self, EnvironmentId};
use taste_devcontainer::channel::{ChannelServices, ChannelStream, EnvChannel, Service};

const FAKE_AGENT: &str = include_str!("../../taste-devcontainer/tests/fixtures/fake-acp-agent.js");

fn node_here() -> bool {
    std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Nothing is served down these channels: the fake agent asks the IDE for
/// nothing but its own ACP.
struct Nothing;

impl ChannelServices for Nothing {
    fn serves(&self, _: Service) -> bool {
        true
    }
    fn accept(&self, _: &EnvironmentId, _: Service, _: ChannelStream) {}
}

/// A link that attaches again when its attachment has gone, as the
/// supervisor's does.
#[derive(Clone)]
struct Reattaching(Arc<Inner>);

struct Inner {
    env: EnvironmentId,
    current: tokio::sync::Mutex<Option<Arc<EnvChannel>>>,
    attaches: std::sync::atomic::AtomicUsize,
}

impl Reattaching {
    fn new(env: EnvironmentId) -> Self {
        Self(Arc::new(Inner {
            env,
            current: tokio::sync::Mutex::new(None),
            attaches: Default::default(),
        }))
    }

    async fn channel(&self) -> Arc<EnvChannel> {
        let mut current = self.0.current.lock().await;
        if let Some(channel) = current.as_ref().filter(|c| c.alive()) {
            return channel.clone();
        }
        let channel = EnvChannel::start_here_for_tests(self.0.env.clone(), Arc::new(Nothing))
            .await
            .expect("the agent host on this machine");
        self.0
            .attaches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *current = Some(channel.clone());
        channel
    }

    /// Kill the attachment, as a closed IDE's or a dead bridge's goes.
    async fn kill(&self) {
        self.0.current.lock().await.take();
    }
}

impl HostLink for Reattaching {
    fn open(&self, service: HostService) -> Opening {
        let link = self.clone();
        Box::pin(async move {
            let channel = link.channel().await;
            channel.open_stream(service.into()).await
        })
    }
}

fn fresh(name: &str) -> EnvironmentId {
    let env = EnvironmentId::parse(format!("{name}{}", std::process::id())).unwrap();
    let _ = std::fs::remove_dir_all(environment::container_channel_dir(&env));
    env
}

fn spec() -> AgentSpec {
    AgentSpec::new("fake", "Fake", "node", &["-e", FAKE_AGENT], &[])
}

fn relocation(env: &EnvironmentId, link: Arc<dyn HostLink>) -> Relocation {
    Relocation {
        container: "unused-here".into(),
        user: None,
        podman: taste_core::PodmanTarget::local(false),
        mcp_socket: environment::container_mcp_socket(env),
        auth: None,
        node_bin: None,
        task_dir: None,
        task_wrapper: None,
        host: Some(HostAgent {
            link,
            name: "chat".into(),
        }),
    }
}

fn spawn(
    env: &EnvironmentId,
    dir: &Path,
    link: Arc<dyn HostLink>,
    restore: Option<Restore>,
) -> AgentClient {
    AgentClient::spawn(
        spec(),
        dir.to_path_buf(),
        taste_core::files::Files::Local,
        dir.to_path_buf(),
        None,
        None,
        AgentHome {
            environment: env.to_string(),
            volume: format!("taste-hosted-test-{}", std::process::id()),
        },
        Some(relocation(env, link)),
        None,
        restore,
        None,
    )
    .expect("spawning the hosted agent")
}

async fn next(client: &AgentClient) -> SessionEvent {
    tokio::time::timeout(Duration::from_secs(20), client.events.recv())
        .await
        .expect("an event within 20s")
        .expect("the event channel open")
}

/// The record a chat keeps, as the chat keeps it: each update with its
/// number, appended as it comes.
struct Record {
    archive: ChatArchive,
    env: EnvironmentId,
}

impl Record {
    fn keep(&self, update: &SessionUpdate, numbered: Option<Numbered>) {
        self.archive
            .append_all(
                &self.env,
                vec![Entry {
                    update: serde_json::to_value(update).unwrap(),
                    seq: numbered,
                }],
            )
            .unwrap();
    }

    /// The numbered records after the `skip`th, as (number, text).
    fn numbered(&self) -> Vec<(u64, String)> {
        self.archive
            .load(&self.env)
            .updates
            .into_iter()
            .filter_map(|r| {
                let text = r.update["content"]["text"].as_str()?.to_string();
                Some((r.seq?, text))
            })
            .collect()
    }
}

fn text(update: &SessionUpdate) -> Option<String> {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
            ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// Live one turn to its end, recording its updates: their texts.
async fn turn(client: &AgentClient, record: &Record, prompt: &str) -> Vec<String> {
    client.prompt(prompt).unwrap();
    let mut said = Vec::new();
    loop {
        match next(client).await {
            SessionEvent::Update(update, numbered) => {
                assert!(
                    numbered.is_some(),
                    "every update the host relays is numbered"
                );
                record.keep(&update, numbered);
                said.extend(text(&update));
            }
            SessionEvent::TurnEnded { .. } => return said,
            SessionEvent::Closed(e) => panic!("the session closed: {e:?}"),
            _ => {}
        }
    }
}

fn parts(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("part {i} ")).collect()
}

/// What Claude Code says of a subagent, which its adapter passes on beside
/// ACP, is an update of the launch, numbered as every update is.
#[tokio::test(flavor = "multi_thread")]
async fn a_subagents_beginning_and_end_are_updates_of_its_launch() {
    if !node_here() {
        println!("no node here — skipped");
        return;
    }
    let env = fresh("subagent");
    let dir = tempfile::tempdir().unwrap();
    let client = spawn(
        &env,
        dir.path(),
        Arc::new(Reattaching::new(env.clone())),
        None,
    );
    client.prompt("/subagent").unwrap();
    let mut told = Vec::new();
    loop {
        match next(&client).await {
            SessionEvent::Update(SessionUpdate::ToolCallUpdate(update), numbered) => {
                assert_eq!(update.tool_call_id.to_string(), "L1");
                let facts = &update.meta.as_ref().unwrap()["tasteSubagent"];
                told.push((numbered.expect("a number").seq, facts.clone()));
            }
            SessionEvent::TurnEnded { .. } => break,
            SessionEvent::Closed(e) => panic!("the session closed: {e:?}"),
            _ => {}
        }
    }
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told[0].0 < told[1].0);
    assert_eq!(told[0].1["state"], "running");
    assert_eq!(told[1].1["state"], "idle");
    assert_eq!(told[1].1["durationMs"], 1500);
    client.stop();
    end_host(&env).await;
}

/// The attachment lost mid-turn under a live session: the session attaches
/// again on its own, the turn goes on and ends where it began, nothing
/// reaches the chat twice, and nothing is missing — the record of it is
/// the record of the same turn lived attached, number for number.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_lived_across_a_lost_attachment_is_recorded_once() {
    if !node_here() {
        println!("no node here — skipped");
        return;
    }
    let env = fresh("pump");
    let dir = tempfile::tempdir().unwrap();
    let link = Reattaching::new(env.clone());
    let client = spawn(&env, dir.path(), Arc::new(link.clone()), None);
    let SessionEvent::Ready { restored, .. } = next(&client).await else {
        panic!("ready first");
    };
    assert!(!restored);
    let record = Record {
        archive: ChatArchive::at(dir.path().join("chats")),
        env: env.clone(),
    };
    let lived = turn(&client, &record, "/slow 12 10").await;
    assert_eq!(lived, parts(12));
    let before = record.numbered().len();

    client.prompt("/slow 12 150").unwrap();
    let mut said = Vec::new();
    let mut killed = false;
    loop {
        match next(&client).await {
            SessionEvent::Update(update, numbered) => {
                record.keep(&update, numbered);
                said.extend(text(&update));
                if said.len() == 3 && !killed {
                    link.kill().await;
                    killed = true;
                }
            }
            SessionEvent::TurnEnded { reason, .. } => {
                assert_eq!(
                    serde_json::to_value(reason).unwrap(),
                    serde_json::json!("end_turn")
                );
                break;
            }
            SessionEvent::Closed(e) => panic!("the session must not see the attachment go: {e:?}"),
            _ => {}
        }
    }
    assert_eq!(said, lived, "the same turn, lived across the loss");
    assert_eq!(
        link.0.attaches.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "attached again, once"
    );
    let numbered = record.numbered();
    let across: Vec<u64> = numbered[before..].iter().map(|(seq, _)| *seq).collect();
    let first = across[0];
    assert_eq!(
        across,
        (first..first + 12).collect::<Vec<_>>(),
        "once each, in order"
    );
    // ...and the session still works through the new attachment.
    assert_eq!(turn(&client, &record, "hello").await, ["echo: hello"]);
    client.stop();
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(client);
    end_host(&env).await;
}

/// A new session — another IDE, or this one after its client went — that
/// finds the agent still running under the host attaches to it: never
/// initialized again, its conversation, modes, and the turn in progress
/// taken from the host, and exactly what lies above the record's highest
/// number replayed, so the record holds each update once and none is
/// missing. A stop ends it, by its epoch.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_session_attaches_without_initializing_and_records_only_what_it_missed() {
    if !node_here() {
        println!("no node here — skipped");
        return;
    }
    let env = fresh("attach");
    let dir = tempfile::tempdir().unwrap();
    let record = Record {
        archive: ChatArchive::at(dir.path().join("chats")),
        env: env.clone(),
    };
    let a = EnvChannel::start_here_for_tests(env.clone(), Arc::new(Nothing))
        .await
        .unwrap();
    let pid = a.host_pid();
    let first = spawn(&env, dir.path(), a.link(), None);
    let SessionEvent::Ready { session_id, .. } = next(&first).await else {
        panic!("ready first");
    };
    first.prompt("/slow 12 150").unwrap();
    let mut said = Vec::new();
    while said.len() < 4 {
        if let SessionEvent::Update(update, numbered) = next(&first).await {
            record.keep(&update, numbered);
            said.extend(text(&update));
        }
    }
    // The IDE goes: its client dropped — which detaches and leaves the
    // agent working — and its attachment killed.
    drop(first);
    drop(a);
    tokio::time::sleep(Duration::from_millis(600)).await;

    let have = record
        .archive
        .recorded_seq(&env)
        .expect("a number recorded");
    let b = EnvChannel::start_here_for_tests(env.clone(), Arc::new(Nothing))
        .await
        .unwrap();
    assert_eq!(b.host_pid(), pid, "the same host");
    let second = spawn(
        &env,
        dir.path(),
        b.link(),
        Some(Restore {
            session: session_id.clone(),
            history_here: true,
            have: Some(have.clone()),
            attach_only: false,
        }),
    );
    let SessionEvent::Reattaching { through } = next(&second).await else {
        panic!("reattaching first");
    };
    assert!(through > have.seq, "the journal runs past the record");
    let SessionEvent::Ready {
        session_id: attached,
        restored,
        replayed,
        modes,
        ..
    } = next(&second).await
    else {
        panic!("ready first");
    };
    assert_eq!(attached, session_id);
    assert!(
        restored && !replayed,
        "the history is the record's, as for a resume"
    );
    assert_eq!(
        modes.map(|m| m.current_mode_id.to_string()).as_deref(),
        Some("default")
    );
    assert!(
        matches!(next(&second).await, SessionEvent::TurnRunning { .. }),
        "the turn in progress, taken over"
    );
    loop {
        match next(&second).await {
            SessionEvent::Update(update, numbered) => {
                let n = numbered.as_ref().expect("numbered").seq;
                assert!(n > have.seq, "nothing at or below what was recorded: {n}");
                record.keep(&update, numbered);
                said.extend(text(&update));
            }
            SessionEvent::TurnEnded { .. } => break,
            SessionEvent::Closed(e) => panic!("closed: {e:?}"),
            _ => {}
        }
    }
    assert_eq!(said, parts(12), "the turn as it streams attached");
    let seqs: Vec<u64> = record.numbered().iter().map(|(seq, _)| *seq).collect();
    assert_eq!(
        seqs,
        (seqs[0]..seqs[0] + 12).collect::<Vec<_>>(),
        "the record holds each update once, none missing"
    );
    // Initialized once, by the session that started it.
    let journal = std::fs::read_to_string(
        environment::container_channel_dir(&env).join("agents/chat.journal"),
    )
    .unwrap();
    let initialized = journal
        .lines()
        .filter(|l| l.contains(r#""method":"initialize""#))
        .count();
    assert_eq!(initialized, 1, "a running agent is never initialized again");
    // The attached session's own turns are its own.
    assert_eq!(turn(&second, &record, "after").await, ["echo: after"]);
    // Stopped on purpose: the agent ends, and the session says how.
    second.stop();
    loop {
        if let SessionEvent::Closed(why) = next(&second).await {
            assert!(why.is_some(), "the exit is said");
            break;
        }
    }
    drop(second);
    drop(b);
    end_host(&env).await;
}

/// A turn lived to its end, the IDE gone, and a new session attached: the
/// turn's end is journaled past the last number the chat records (a turn's
/// end is no update, so it carries none), so the host says that turn ended
/// after what the session has. That is history, not a turn to follow: no
/// `TurnRunning` comes, so the chat is never busy for a moment, which took
/// the suggested replies the turn ended on (2026-12-06), and the session's
/// own next turn is its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_ended_is_not_followed_by_the_next_attachment() {
    if !node_here() {
        println!("no node here — skipped");
        return;
    }
    let env = fresh("ended");
    let dir = tempfile::tempdir().unwrap();
    let record = Record {
        archive: ChatArchive::at(dir.path().join("chats")),
        env: env.clone(),
    };
    let a = EnvChannel::start_here_for_tests(env.clone(), Arc::new(Nothing))
        .await
        .unwrap();
    let first = spawn(&env, dir.path(), a.link(), None);
    let SessionEvent::Ready { session_id, .. } = next(&first).await else {
        panic!("ready first");
    };
    assert_eq!(turn(&first, &record, "done").await, ["echo: done"]);
    drop(first);
    drop(a);
    tokio::time::sleep(Duration::from_millis(600)).await;

    let have = record
        .archive
        .recorded_seq(&env)
        .expect("a number recorded");
    let b = EnvChannel::start_here_for_tests(env.clone(), Arc::new(Nothing))
        .await
        .unwrap();
    let second = spawn(
        &env,
        dir.path(),
        b.link(),
        Some(Restore {
            session: session_id.clone(),
            history_here: true,
            have: Some(have),
            attach_only: false,
        }),
    );
    let SessionEvent::Reattaching { .. } = next(&second).await else {
        panic!("reattaching first");
    };
    let SessionEvent::Ready { .. } = next(&second).await else {
        panic!("ready");
    };
    // Whatever the catch-up brings in a second, none of it is a turn.
    let quiet = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            match next(&second).await {
                SessionEvent::TurnRunning { since } => {
                    panic!("an ended turn was followed (since {since})")
                }
                SessionEvent::TurnEnded { .. } => panic!("an ended turn ended again"),
                SessionEvent::Closed(e) => panic!("closed: {e:?}"),
                _ => {}
            }
        }
    })
    .await;
    assert!(quiet.is_err(), "the catch-up is followed by nothing");
    assert_eq!(turn(&second, &record, "after").await, ["echo: after"]);
    second.stop();
    loop {
        if let SessionEvent::Closed(_) = next(&second).await {
            break;
        }
    }
    drop(second);
    drop(b);
    end_host(&env).await;
}

/// A second client takes the agent over mid-turn while the first is still
/// attached, as the keeper does from a closing window: the first is told it
/// was superseded and ends its session the way any close does, stop
/// included, and the agent goes on under the second. The first's stop once
/// named the agent's epoch, which a takeover does not change, and killed it
/// under the keeper that had just taken it (2026-12-06).
#[tokio::test(flavor = "multi_thread")]
async fn a_client_superseded_mid_turn_does_not_stop_the_agent_it_lost() {
    if !node_here() {
        println!("no node here — skipped");
        return;
    }
    let env = fresh("superseded");
    let dir = tempfile::tempdir().unwrap();
    let record = Record {
        archive: ChatArchive::at(dir.path().join("chats")),
        env: env.clone(),
    };
    let a = EnvChannel::start_here_for_tests(env.clone(), Arc::new(Nothing))
        .await
        .unwrap();
    let first = spawn(&env, dir.path(), a.link(), None);
    let SessionEvent::Ready { session_id, .. } = next(&first).await else {
        panic!("ready first");
    };
    first.prompt("/slow 12 150").unwrap();
    let mut said = Vec::new();
    // By the journal's number: what the first heard after `have` was read
    // and before the second took over, the second is sent again, and the
    // record keeps it once, as this does.
    let mut seen = std::collections::BTreeSet::new();
    while said.len() < 2 {
        if let SessionEvent::Update(update, numbered) = next(&first).await {
            let fresh = numbered.as_ref().is_none_or(|n| seen.insert(n.seq));
            record.keep(&update, numbered);
            if fresh {
                said.extend(text(&update));
            }
        }
    }
    let have = record
        .archive
        .recorded_seq(&env)
        .expect("a number recorded");
    // The second attaches while the first is still attached.
    let b = EnvChannel::start_here_for_tests(env.clone(), Arc::new(Nothing))
        .await
        .unwrap();
    let second = spawn(
        &env,
        dir.path(),
        b.link(),
        Some(Restore {
            session: session_id.clone(),
            history_here: true,
            have: Some(have),
            attach_only: false,
        }),
    );
    let SessionEvent::Reattaching { .. } = next(&second).await else {
        panic!("reattaching first");
    };
    // The first hears it lost the agent, and ends as a close ends it.
    loop {
        match next(&first).await {
            SessionEvent::Closed(why) => {
                assert_eq!(why.as_deref(), Some(taste_acp::SUPERSEDED));
                break;
            }
            SessionEvent::Update(update, numbered) => {
                let fresh = numbered.as_ref().is_none_or(|n| seen.insert(n.seq));
                record.keep(&update, numbered);
                if fresh {
                    said.extend(text(&update));
                }
            }
            _ => {}
        }
    }
    first.stop();
    drop(first);
    // The turn goes on to its end under the second.
    loop {
        match next(&second).await {
            SessionEvent::Update(update, numbered) => {
                let fresh = numbered.as_ref().is_none_or(|n| seen.insert(n.seq));
                record.keep(&update, numbered);
                if fresh {
                    said.extend(text(&update));
                }
            }
            SessionEvent::TurnEnded { .. } => break,
            SessionEvent::Closed(e) => panic!("the agent ended under the second: {e:?}"),
            _ => {}
        }
    }
    assert_eq!(said, parts(12), "the whole turn, across the takeover");
    second.stop();
    loop {
        if let SessionEvent::Closed(_) = next(&second).await {
            break;
        }
    }
    drop(second);
    drop(a);
    drop(b);
    end_host(&env).await;
}

/// A client that only keeps what runs (the keeper) asks to attach only if
/// the agent is free, and is refused while another client has it: it never
/// takes an agent from a window, and the window's turn goes on untouched.
#[tokio::test(flavor = "multi_thread")]
async fn a_keeper_is_refused_an_agent_another_client_has() {
    if !node_here() {
        println!("no node here — skipped");
        return;
    }
    let env = fresh("iffree");
    let dir = tempfile::tempdir().unwrap();
    let record = Record {
        archive: ChatArchive::at(dir.path().join("chats")),
        env: env.clone(),
    };
    let a = EnvChannel::start_here_for_tests(env.clone(), Arc::new(Nothing))
        .await
        .unwrap();
    let window = spawn(&env, dir.path(), a.link(), None);
    let SessionEvent::Ready { session_id, .. } = next(&window).await else {
        panic!("ready first");
    };
    window.prompt("/slow 8 150").unwrap();
    let mut said = Vec::new();
    while said.len() < 2 {
        if let SessionEvent::Update(update, numbered) = next(&window).await {
            record.keep(&update, numbered);
            said.extend(text(&update));
        }
    }
    let b = EnvChannel::start_here_for_tests(env.clone(), Arc::new(Nothing))
        .await
        .unwrap();
    let keeper = spawn(
        &env,
        dir.path(),
        b.link(),
        Some(Restore {
            session: session_id.clone(),
            history_here: true,
            have: None,
            attach_only: true,
        }),
    );
    loop {
        match next(&keeper).await {
            SessionEvent::Closed(why) => {
                assert_eq!(
                    why.as_deref(),
                    Some(taste_core::agent_host::HELD_ELSEWHERE),
                    "refused, not attached"
                );
                break;
            }
            SessionEvent::Ready { .. } => panic!("the keeper attached to an agent a window has"),
            _ => {}
        }
    }
    drop(keeper);
    // The window still has it: its turn goes on to its end.
    loop {
        match next(&window).await {
            SessionEvent::Update(update, numbered) => {
                record.keep(&update, numbered);
                said.extend(text(&update));
            }
            SessionEvent::TurnEnded { .. } => break,
            SessionEvent::Closed(e) => panic!("the window lost its agent: {e:?}"),
            _ => {}
        }
    }
    assert_eq!(said, parts(8), "the whole turn, under the window");
    window.stop();
    loop {
        if let SessionEvent::Closed(_) = next(&window).await {
            break;
        }
    }
    drop(window);
    drop(a);
    drop(b);
    end_host(&env).await;
}

/// Kill the host this machine ran for `env`, and its directory.
async fn end_host(env: &EnvironmentId) {
    let dir = environment::container_channel_dir(env);
    if let Ok(channel) = EnvChannel::start_here_for_tests(env.clone(), Arc::new(Nothing)).await {
        let pid = channel.host_pid();
        drop(channel);
        let _ = std::process::Command::new("kill")
            .arg(pid.to_string())
            .status();
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = std::fs::remove_dir_all(dir);
}
