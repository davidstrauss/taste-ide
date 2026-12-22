//! End-to-end ACP client test against a scripted agent (fake_agent.py).
//!
//! This exercises the real wire path — subprocess spawn, newline-delimited
//! JSON-RPC framing, initialize → session/new → session/prompt, streamed
//! session/update notifications, set_mode — with no network and no real
//! agent credentials.

use std::time::Duration;

use agent_client_protocol::v1::schema::{ContentBlock, SessionUpdate, StopReason};
use taste_acp::remote::{connect, Connected, Hub, Mark};
use taste_acp::{AgentClient, AgentSpec, SessionEvent};

fn fake_agent_spec() -> AgentSpec {
    let script = format!("{}/tests/fake_agent.py", env!("CARGO_MANIFEST_DIR"));
    AgentSpec::new("fake", "Fake Agent", "python3", &[&script], &[])
}

/// How a test reaches its agent: as the process that runs the session, or
/// as a client of that process over a socket (`taste_acp::remote`). Every
/// test here runs both ways, since a chat must not be able to tell.
#[derive(Clone, Copy)]
enum Way {
    Direct,
    Socket,
}

impl Way {
    async fn reach(self, client: AgentClient) -> AgentClient {
        match self {
            Way::Direct => client,
            Way::Socket => {
                let spec = client.spec.clone();
                let hub = Hub::new(client);
                let (here, there) = tokio::net::UnixStream::pair().unwrap();
                tokio::spawn(async move { hub.serve(there).await });
                connect(here, spec, None).await.unwrap().client
            }
        }
    }
}

macro_rules! both_ways {
    ($($name:ident),* $(,)?) => {
        mod direct {
            $(#[tokio::test(flavor = "multi_thread")]
            async fn $name() {
                super::$name(super::Way::Direct).await;
            })*
        }
        mod over_a_socket {
            $(#[tokio::test(flavor = "multi_thread")]
            async fn $name() {
                super::$name(super::Way::Socket).await;
            })*
        }
    };
}

both_ways!(
    full_session_roundtrip,
    a_session_the_agent_lost_is_resumed_and_the_prompt_sent_again,
    agent_file_reads_come_from_the_editor_then_the_disk,
    agent_file_writes_go_through_the_client,
    a_resumed_session_replays_its_history_and_keeps_its_id,
    a_session_with_its_history_here_resumes_without_a_replay,
    an_unresolvable_session_falls_back_and_admits_it,
    the_agents_questions_come_to_the_chat_and_the_answer_goes_back,
    a_question_the_agent_takes_back_is_withdrawn,
    a_prompt_sent_during_a_turn_goes_after_it_with_a_note,
    a_waiting_prompt_is_withdrawn_or_sent_next_alone,
    a_cancelled_turn_says_so,
    a_prompt_sent_during_a_turn_goes_into_it_when_the_agent_steers,
    a_steer_the_agent_declines_goes_after_the_turn,
    a_command_sent_during_a_turn_waits_even_when_the_agent_steers,
);

async fn next_event(client: &AgentClient) -> SessionEvent {
    tokio::time::timeout(Duration::from_secs(10), client.events.recv())
        .await
        .expect("timed out waiting for session event")
        .expect("event channel closed unexpectedly")
}

async fn full_session_roundtrip(way: Way) {
    let workspace = tempfile::tempdir().unwrap();
    let client = way
        .reach(AgentClient::spawn_unconfined_for_tests(
            fake_agent_spec(),
            workspace.path().to_path_buf(),
        ))
        .await;

    // Session comes up and reports the agent's modes.
    let ready = next_event(&client).await;
    let SessionEvent::Ready { modes, .. } = ready else {
        let what = match &ready {
            SessionEvent::AuthRequired { .. } => "AuthRequired".to_string(),
            SessionEvent::Closed(e) => format!("Closed({e:?})"),
            SessionEvent::Update(_, _) => "Update".to_string(),
            SessionEvent::TurnEnded { .. } => "TurnEnded".to_string(),
            SessionEvent::TurnRunning { .. } => "TurnRunning".to_string(),
            SessionEvent::Reattaching { .. } => "Reattaching".to_string(),
            SessionEvent::QueuedJoined { count } => format!("QueuedJoined({count})"),
            SessionEvent::QueuedDropped { count } => format!("QueuedDropped({count})"),
            SessionEvent::TurnCancelled => "TurnCancelled".to_string(),
            SessionEvent::QueuedWithdrawn { ids } => format!("QueuedWithdrawn({ids:?})"),
            SessionEvent::Steered { id } => format!("Steered({id:?})"),
            SessionEvent::SteerDeclined { id } => format!("SteerDeclined({id:?})"),
            SessionEvent::QueuedHandedOver { ids } => format!("QueuedHandedOver({ids:?})"),
            SessionEvent::Ready { .. } => unreachable!(),
            SessionEvent::Permission { .. } => "Permission".to_string(),
            SessionEvent::Elicitation { .. } => "Elicitation".to_string(),
            SessionEvent::Withdrawn => "Withdrawn".to_string(),
            SessionEvent::ModeChangeFailed { message, .. } => {
                format!("ModeChangeFailed({message})")
            }
            SessionEvent::CommandFailed { message } => format!("CommandFailed({message})"),
            SessionEvent::ConfigSet(_) => "ConfigSet".into(),
            SessionEvent::PromptFailed { message } => format!("PromptFailed({message})"),
            SessionEvent::SessionLost { why, .. } => format!("SessionLost({why})"),
        };
        panic!("expected Ready first, got {what}");
    };
    let modes = modes.expect("fake agent advertises modes");
    assert_eq!(modes.available_modes.len(), 2);
    assert_eq!(modes.current_mode_id.to_string(), "normal");

    // A prompt streams a chunk and ends the turn.
    client.prompt("hi").unwrap();
    let update = next_event(&client).await;
    let SessionEvent::Update(SessionUpdate::AgentMessageChunk(chunk), _) = update else {
        panic!("expected an agent message chunk");
    };
    let ContentBlock::Text(text) = &chunk.content else {
        panic!("expected text content");
    };
    assert_eq!(text.text, "hello from fake agent");

    let ended = next_event(&client).await;
    let SessionEvent::TurnEnded { reason, .. } = ended else {
        panic!("expected TurnEnded");
    };
    assert_eq!(reason, StopReason::EndTurn);

    // Mode switching round-trips without error.
    let mode_id = modes.available_modes[1].id.clone();
    client.set_mode(mode_id).unwrap();
    // A second prompt after set_mode proves the connection is still healthy.
    client.prompt("again").unwrap();
    loop {
        match next_event(&client).await {
            SessionEvent::TurnEnded { .. } => break,
            SessionEvent::Update(_, _) => {}
            SessionEvent::Closed(error) => panic!("connection closed early: {error:?}"),
            _ => {}
        }
    }
}

/// A session the agent loses is asked back rather than every prompt after
/// it refused: the turn the agent's process died under ends, delivered,
/// and the next prompt reaches the resumed session; a prompt that met the
/// loss before reaching anything is sent again once the session is back
/// (2026-12-08: thirteen prompts to zanjero's agent refused one after
/// another, "Resource not found", its Claude process killed mid-turn).
async fn a_session_the_agent_lost_is_resumed_and_the_prompt_sent_again(way: Way) {
    let workspace = tempfile::tempdir().unwrap();
    let client = way
        .reach(AgentClient::spawn_unconfined_for_tests(
            fake_agent_spec(),
            workspace.path().to_path_buf(),
        ))
        .await;
    assert!(matches!(
        next_event(&client).await,
        SessionEvent::Ready { .. }
    ));

    // Everything up to the turn's end, or the first event that is not one
    // of its updates.
    async fn turn(client: &AgentClient) -> (Vec<String>, SessionEvent) {
        let mut said = Vec::new();
        loop {
            match next_event(client).await {
                SessionEvent::Update(SessionUpdate::AgentMessageChunk(chunk), _) => {
                    if let ContentBlock::Text(text) = chunk.content {
                        said.push(text.text);
                    }
                }
                SessionEvent::Update(..) => {}
                other => return (said, other),
            }
        }
    }

    // Under the turn: it ends, delivered, and the session comes back.
    client.prompt("/die").unwrap();
    let (_, event) = turn(&client).await;
    let SessionEvent::SessionLost {
        cut_turn, resumed, ..
    } = event
    else {
        panic!("expected SessionLost for the turn the agent died under");
    };
    assert!(cut_turn);
    assert_eq!(resumed, Ok(()));
    client.prompt("/echo after").unwrap();
    let (said, event) = turn(&client).await;
    assert!(matches!(event, SessionEvent::TurnEnded { .. }));
    assert_eq!(said, ["echo /echo after"]);

    // Before the prompt: asked back, and the prompt goes again.
    client.prompt("/forget").unwrap();
    let (_, event) = turn(&client).await;
    assert!(matches!(event, SessionEvent::TurnEnded { .. }));
    client.prompt("/echo again").unwrap();
    let (_, event) = turn(&client).await;
    let SessionEvent::SessionLost {
        cut_turn, resumed, ..
    } = event
    else {
        panic!("expected SessionLost for the prompt that met the loss");
    };
    assert!(!cut_turn);
    assert_eq!(resumed, Ok(()));
    let (said, event) = turn(&client).await;
    assert!(matches!(event, SessionEvent::TurnEnded { .. }));
    assert_eq!(said, ["echo /echo again"]);
}

/// The agent asks the CLIENT for file contents (fs/read_text_file), and the
/// client answers from the editor: an open buffer outranks the disk, and a
/// file the editor knows nothing about falls back to it. The other half of
/// what this proves is that the exchange COMPLETES — an unanswered client
/// request is an agent that hangs mid-tool-call, forever.
async fn agent_file_reads_come_from_the_editor_then_the_disk(way: Way) {
    use taste_core::ui_probe::{UiProbe, UiReply, UiRequest};

    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().canonicalize().unwrap();
    std::fs::write(root.join("open.md"), "what the disk has\n").unwrap();
    std::fs::write(root.join("closed.md"), "only on disk\n").unwrap();

    // Stand in for the editor: one file is open with unsaved edits, and
    // nothing else is.
    let probe = UiProbe::new();
    let requests = probe.requests();
    let responder = std::thread::spawn(move || {
        while let Ok((request, reply)) = requests.recv_blocking() {
            let UiRequest::BufferText { path } = request else {
                let _ = reply.send_blocking(UiReply::Error("unexpected request".into()));
                continue;
            };
            let answer = path
                .ends_with("open.md")
                .then(|| "what the user is looking at\n".to_string());
            let _ = reply.send_blocking(UiReply::BufferText(answer));
        }
    });

    let client = way
        .reach(AgentClient::spawn_unconfined_with_ui_for_tests(
            fake_agent_spec(),
            root.clone(),
            probe.clone(),
        ))
        .await;
    assert!(matches!(
        next_event(&client).await,
        SessionEvent::Ready { .. }
    ));

    async fn read(client: &AgentClient, path: &std::path::Path) -> String {
        client.prompt(format!("/read {}", path.display())).unwrap();
        loop {
            match next_event(client).await {
                SessionEvent::Update(SessionUpdate::AgentMessageChunk(chunk), _) => {
                    let ContentBlock::Text(text) = &chunk.content else {
                        panic!("expected text content");
                    };
                    return text.text.clone();
                }
                SessionEvent::Closed(error) => panic!("connection closed early: {error:?}"),
                _ => {}
            }
        }
    }

    // The open buffer wins; the unopened file comes off the disk.
    assert_eq!(
        read(&client, &root.join("open.md")).await,
        "what the user is looking at\n"
    );
    assert_eq!(
        read(&client, &root.join("closed.md")).await,
        "only on disk\n"
    );
    // Outside the workspace is refused, not served — this handler runs
    // unconfined, so the boundary is its own to enforce.
    let escape = read(&client, std::path::Path::new("/etc/hostname")).await;
    assert!(escape.contains("outside the workspace"), "{escape}");

    drop(client);
    drop(probe);
    let _ = responder.join();
}

/// The other direction: the agent hands the CLIENT the new contents
/// (fs/write_text_file) and the IDE applies them. Beyond what the unit
/// tests cover, this proves the exchange completes on the wire and that a
/// refusal comes back as an error the agent can read — a write that
/// silently no-ops is how an agent ends up confidently reporting work it
/// never did.
async fn agent_file_writes_go_through_the_client(way: Way) {
    use taste_core::ui_probe::{UiProbe, UiReply, UiRequest};

    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().canonicalize().unwrap();

    // Stand in for the editor: apply the write, the way Editor::buffer_write
    // does for a file with no open tab.
    let probe = UiProbe::new();
    let requests = probe.requests();
    let responder = std::thread::spawn(move || {
        while let Ok((request, reply)) = requests.recv_blocking() {
            let UiRequest::BufferWrite { path, content, .. } = request else {
                let _ = reply.send_blocking(UiReply::Error("unexpected request".into()));
                continue;
            };
            let applied = std::fs::write(&path, &content).map_err(|e| e.to_string());
            let _ = reply.send_blocking(UiReply::BufferWrite(applied));
        }
    });

    let client = way
        .reach(AgentClient::spawn_unconfined_with_ui_for_tests(
            fake_agent_spec(),
            root.clone(),
            probe.clone(),
        ))
        .await;
    assert!(matches!(
        next_event(&client).await,
        SessionEvent::Ready { .. }
    ));

    async fn write(client: &AgentClient, path: &std::path::Path, text: &str) -> String {
        client
            .prompt(format!("/write {} {text}", path.display()))
            .unwrap();
        loop {
            match next_event(client).await {
                SessionEvent::Update(SessionUpdate::AgentMessageChunk(chunk), _) => {
                    let ContentBlock::Text(text) = &chunk.content else {
                        panic!("expected text content");
                    };
                    return text.text.clone();
                }
                SessionEvent::Closed(error) => panic!("connection closed early: {error:?}"),
                _ => {}
            }
        }
    }

    let target = root.join("written.md");
    assert_eq!(write(&client, &target, "from the agent").await, "OK");
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "from the agent",
        "the client applied the agent's write"
    );

    // The mount that used to refuse this is gone; the policy check is what
    // refuses it now, and the agent is told so in words.
    let escape = write(&client, std::path::Path::new("/tmp/escaped.md"), "no").await;
    assert!(
        escape.contains("outside the writable workspace"),
        "{escape}"
    );
    assert!(
        !std::path::Path::new("/tmp/escaped.md").exists(),
        "a refused write must not have happened"
    );

    drop(client);
    drop(probe);
    let _ = responder.join();
}

/// The continuity guarantee, exercised rather than assumed. The agent
/// process is mortal — an IDE relaunch ends it today, and a devcontainer
/// rebuild would if agents ever moved in there. What must survive is the
/// CONVERSATION, and it does because the session id is persisted by the
/// IDE while the history lives with the agent, keyed by cwd under its own
/// home. `session/load` is the seam that puts them back together.
async fn a_resumed_session_replays_its_history_and_keeps_its_id(way: Way) {
    let workspace = tempfile::tempdir().unwrap();
    let client = way
        .reach(AgentClient::spawn_unconfined_resuming_for_tests(
            fake_agent_spec(),
            workspace.path().to_path_buf(),
            "sess-1".to_string(),
        ))
        .await;

    // History replays as ordinary updates, and arrives BEFORE Ready — the
    // pane draws the old conversation, then goes live.
    let mut replayed = Vec::new();
    loop {
        match next_event(&client).await {
            SessionEvent::Update(SessionUpdate::AgentMessageChunk(chunk), _) => {
                let ContentBlock::Text(text) = &chunk.content else {
                    panic!("expected text content");
                };
                replayed.push(text.text.clone());
            }
            SessionEvent::Ready {
                session_id,
                restored,
                replayed,
                restore_failed,
                ..
            } => {
                assert!(restored, "a resumed session must report itself restored");
                assert!(replayed, "without its history here, a session is loaded");
                assert!(!restore_failed);
                // Reused, not reissued: the id the IDE persisted still names
                // this conversation, so the next restart can find it too.
                assert_eq!(session_id, "sess-1");
                break;
            }
            SessionEvent::Closed(e) => panic!("connection closed early: {e:?}"),
            _ => {}
        }
    }
    assert_eq!(replayed, vec!["replayed: earlier answer"]);

    // Restored, not merely replayed: the session takes a new prompt.
    client.prompt("still there?").unwrap();
    loop {
        match next_event(&client).await {
            SessionEvent::TurnEnded { .. } => break,
            SessionEvent::Closed(e) => panic!("closed after resume: {e:?}"),
            _ => {}
        }
    }
}

/// A session whose history the IDE holds is resumed rather than loaded:
/// nothing replays, `Ready` says so, and the session goes on taking
/// prompts. One it cannot resume is loaded instead, history and all.
async fn a_session_with_its_history_here_resumes_without_a_replay(way: Way) {
    use taste_acp::Restore;
    let workspace = tempfile::tempdir().unwrap();
    let client = way
        .reach(AgentClient::spawn_unconfined_resuming_for_tests(
            fake_agent_spec(),
            workspace.path().to_path_buf(),
            Restore {
                session: "sess-1".into(),
                history_here: true,
                have: None,
                attach_only: false,
            },
        ))
        .await;
    loop {
        match next_event(&client).await {
            SessionEvent::Update(update, _) => panic!("a resume replays nothing: {update:?}"),
            SessionEvent::Ready {
                session_id,
                restored,
                replayed,
                restore_failed,
                ..
            } => {
                assert!(restored && !replayed && !restore_failed);
                assert_eq!(session_id, "sess-1");
                break;
            }
            SessionEvent::Closed(e) => panic!("connection closed early: {e:?}"),
            _ => {}
        }
    }
    client.prompt("still there?").unwrap();
    loop {
        match next_event(&client).await {
            SessionEvent::TurnEnded { .. } => break,
            SessionEvent::Closed(e) => panic!("closed after resume: {e:?}"),
            _ => {}
        }
    }
}

/// A session id that no longer resolves must not cost the user their pane.
/// The client falls back to a fresh session and SAYS the old one did not
/// come back — silently presenting a blank would read as amnesia.
async fn an_unresolvable_session_falls_back_and_admits_it(way: Way) {
    let workspace = tempfile::tempdir().unwrap();
    let client = way
        .reach(AgentClient::spawn_unconfined_resuming_for_tests(
            fake_agent_spec(),
            workspace.path().to_path_buf(),
            "expired-session".to_string(),
        ))
        .await;
    loop {
        match next_event(&client).await {
            SessionEvent::Ready {
                restored,
                restore_failed,
                session_id,
                ..
            } => {
                assert!(!restored);
                assert!(
                    restore_failed,
                    "the UI must be able to say it did not come back"
                );
                assert_eq!(session_id, "sess-1", "a fresh session, freshly issued");
                break;
            }
            SessionEvent::Closed(e) => panic!("a failed restore must not close the pane: {e:?}"),
            _ => {}
        }
    }
}

/// The agent's questions reach the chat as an elicitation, and the user's
/// answer goes back as the agent reads it: the client says it takes forms
/// (or the adapter switches AskUserQuestion off), forwards the request, and
/// returns what the reply carries — `cancel` when nobody answers.
async fn the_agents_questions_come_to_the_chat_and_the_answer_goes_back(way: Way) {
    use agent_client_protocol::v1::schema::{
        CreateElicitationResponse, ElicitationAcceptAction, ElicitationAction,
    };
    let workspace = tempfile::tempdir().unwrap();
    let client = way
        .reach(AgentClient::spawn_unconfined_for_tests(
            fake_agent_spec(),
            workspace.path().to_path_buf(),
        ))
        .await;
    assert!(matches!(
        next_event(&client).await,
        SessionEvent::Ready { .. }
    ));
    async fn ask(client: &AgentClient, answer: Option<CreateElicitationResponse>) -> String {
        client.prompt("/ask").unwrap();
        let mut answer = answer;
        loop {
            match next_event(client).await {
                SessionEvent::Elicitation { request, reply } => {
                    assert_eq!(request.message, "Which install?");
                    match answer.take() {
                        Some(response) => {
                            let _ = reply.send(response);
                        }
                        None => drop(reply),
                    }
                }
                SessionEvent::Update(SessionUpdate::AgentMessageChunk(chunk), _) => {
                    let ContentBlock::Text(text) = &chunk.content else {
                        panic!("expected text content");
                    };
                    return text.text.clone();
                }
                SessionEvent::Closed(error) => panic!("connection closed early: {error:?}"),
                _ => {}
            }
        }
    }
    let content = std::collections::BTreeMap::from([("question_0".to_string(), "Separate".into())]);
    let accepted = ask(
        &client,
        Some(CreateElicitationResponse::new(ElicitationAction::Accept(
            ElicitationAcceptAction::new().content(content),
        ))),
    )
    .await;
    assert_eq!(
        accepted,
        r#"ask {"action": "accept", "content": {"question_0": "Separate"}}"#
    );
    assert_eq!(ask(&client, None).await, r#"ask {"action": "cancel"}"#);
}

/// A question the agent takes back (`$/cancel_request`) is withdrawn from
/// the chat: the client says so, the reply it was holding is closed — which
/// is how the pane tells which card to take down — and the agent is
/// answered `cancelled` without anybody having refused it.
async fn a_question_the_agent_takes_back_is_withdrawn(way: Way) {
    let workspace = tempfile::tempdir().unwrap();
    let client = way
        .reach(AgentClient::spawn_unconfined_for_tests(
            fake_agent_spec(),
            workspace.path().to_path_buf(),
        ))
        .await;
    assert!(matches!(
        next_event(&client).await,
        SessionEvent::Ready { .. }
    ));
    client.prompt("/takeback").unwrap();
    let mut held = None;
    let mut withdrawn = false;
    let answered = loop {
        match next_event(&client).await {
            SessionEvent::Permission { request, reply } => {
                assert_eq!(request.tool_call.tool_call_id.to_string(), "toolu_takeback");
                held = Some(reply);
            }
            SessionEvent::Withdrawn => {
                let reply = held.as_ref().expect("withdrawn before it was asked");
                assert!(
                    reply.is_closed(),
                    "the withdrawn question's reply is closed"
                );
                withdrawn = true;
            }
            SessionEvent::Update(SessionUpdate::AgentMessageChunk(chunk), _) => {
                let ContentBlock::Text(text) = &chunk.content else {
                    panic!("expected text content");
                };
                break text.text.clone();
            }
            SessionEvent::Closed(error) => panic!("connection closed early: {error:?}"),
            _ => {}
        }
    };
    assert!(
        withdrawn,
        "the client never said the question was withdrawn"
    );
    assert_eq!(
        answered,
        r#"takeback {"outcome": {"outcome": "cancelled"}}"#
    );
}

/// A prompt sent while a turn runs waits behind it and goes out after the
/// client's note — how long it waited, and where in the conversation it was
/// written — in the order it was sent; one sent to an idle session goes as
/// it is.
async fn a_prompt_sent_during_a_turn_goes_after_it_with_a_note(way: Way) {
    let workspace = tempfile::tempdir().unwrap();
    let client = way
        .reach(AgentClient::spawn_unconfined_for_tests(
            fake_agent_spec(),
            workspace.path().to_path_buf(),
        ))
        .await;
    assert!(matches!(
        next_event(&client).await,
        SessionEvent::Ready { .. }
    ));
    // An agent that does not steer: what is sent during a turn waits.
    assert!(!client.steers());

    async fn replies(client: &AgentClient, turns: usize) -> Vec<String> {
        let mut said = Vec::new();
        let mut ended = 0;
        while ended < turns {
            match next_event(client).await {
                SessionEvent::Update(SessionUpdate::AgentMessageChunk(chunk), _) => {
                    if let ContentBlock::Text(text) = chunk.content {
                        said.push(text.text);
                    }
                }
                SessionEvent::TurnEnded { .. } => ended += 1,
                SessionEvent::Closed(error) => panic!("closed: {error:?}"),
                _ => {}
            }
        }
        said
    }
    let written = |after: &str| {
        taste_core::queued::Queued::new(
            taste_core::queued::Reference::Message(after.into()),
            &Default::default(),
        )
    };
    let text = |t: &str| {
        vec![ContentBlock::Text(
            agent_client_protocol::v1::schema::TextContent::new(t.to_string()),
        )]
    };

    client.prompt("/slow 1.2").unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    client
        .prompt_blocks_queued(
            text("look at the tests first"),
            written("Moving the cache next."),
            None,
        )
        .unwrap();
    client
        .prompt_blocks_queued(
            text("and then the docs"),
            written("Moving the cache next."),
            None,
        )
        .unwrap();
    // Both waited behind the slow turn, so they go out together, in one
    // turn: each after its own note, in the order written.
    let said = replies(&client, 2).await;
    assert_eq!(said[0], "slow done");
    let reply = &said[1];
    let parts: Vec<&str> = reply.trim_start_matches("noted ").split(" | ").collect();
    assert_eq!(parts.len(), 4, "{reply}");
    for (pair, message) in parts
        .chunks(2)
        .zip(["look at the tests first", "and then the docs"])
    {
        assert!(pair[0].starts_with("[Queued for "), "{reply}");
        assert!(
            pair[0].contains("s. Written after your message ending \"Moving the cache next.\","),
            "{reply}"
        );
        assert_eq!(pair[1], message, "{reply}");
    }

    // Idle: nothing to wait behind, so no note.
    client
        .prompt_blocks_queued(text("/echo plain"), written("slow done"), None)
        .unwrap();
    assert_eq!(replies(&client, 1).await, ["echo /echo plain"]);
}

/// A prompt waiting behind a turn can be withdrawn before the agent sees
/// it, or sent next on its own, every other waiting prompt dropped.
async fn a_waiting_prompt_is_withdrawn_or_sent_next_alone(way: Way) {
    let workspace = tempfile::tempdir().unwrap();
    let client = way
        .reach(AgentClient::spawn_unconfined_for_tests(
            fake_agent_spec(),
            workspace.path().to_path_buf(),
        ))
        .await;
    assert!(matches!(
        next_event(&client).await,
        SessionEvent::Ready { .. }
    ));
    let written = taste_core::queued::Queued::new(
        taste_core::queued::Reference::Message("slow".into()),
        &Default::default(),
    );
    let text = |t: &str| {
        vec![ContentBlock::Text(
            agent_client_protocol::v1::schema::TextContent::new(t.to_string()),
        )]
    };
    client.prompt("/slow 1.2").unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    for (id, words) in [("a", "first"), ("b", "second"), ("c", "third")] {
        client
            .prompt_blocks_queued(text(words), written.clone(), Some(id.to_string()))
            .unwrap();
    }
    client.withdraw("b").unwrap();
    client.expedite("c").unwrap();

    let mut withdrawn: Vec<String> = Vec::new();
    let mut said: Vec<String> = Vec::new();
    let mut ended = 0;
    while ended < 2 {
        match next_event(&client).await {
            SessionEvent::QueuedWithdrawn { ids } => withdrawn.extend(ids),
            SessionEvent::Update(SessionUpdate::AgentMessageChunk(chunk), _) => {
                if let ContentBlock::Text(text) = chunk.content {
                    said.push(text.text);
                }
            }
            SessionEvent::TurnEnded { .. } => ended += 1,
            SessionEvent::Closed(error) => panic!("closed: {error:?}"),
            _ => {}
        }
    }
    assert_eq!(withdrawn, ["b", "a"]);
    assert_eq!(said[0], "slow done");
    assert!(said[1].contains("third"), "{said:?}");
    assert!(
        !said[1].contains("first") && !said[1].contains("second"),
        "{said:?}"
    );
}

/// Every way a turn is cancelled says so to the chat (`TurnCancelled`),
/// which is what ends the turn's IDE tool calls with it: Stop, Ctrl+Stop,
/// and a message fast-forwarded past it. Nothing in flight, nothing said.
async fn a_cancelled_turn_says_so(way: Way) {
    let workspace = tempfile::tempdir().unwrap();
    let client = way
        .reach(AgentClient::spawn_unconfined_for_tests(
            fake_agent_spec(),
            workspace.path().to_path_buf(),
        ))
        .await;
    assert!(matches!(
        next_event(&client).await,
        SessionEvent::Ready { .. }
    ));
    // Not mid-turn: a cancel goes nowhere and is not reported.
    client.cancel().unwrap();

    async fn cancels_in_turn(client: &AgentClient) -> usize {
        let mut cancelled = 0;
        loop {
            match next_event(client).await {
                SessionEvent::TurnCancelled => cancelled += 1,
                SessionEvent::TurnEnded { .. } => return cancelled,
                SessionEvent::Closed(error) => panic!("closed: {error:?}"),
                _ => {}
            }
        }
    }
    for cancel in ["stop", "stop everything", "fast-forward"] {
        client.prompt("/slow 0.8").unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        match cancel {
            "stop" => client.cancel().unwrap(),
            "stop everything" => client.cancel_all().unwrap(),
            _ => {
                let written = taste_core::queued::Queued::new(
                    taste_core::queued::Reference::TurnStart,
                    &Default::default(),
                );
                client
                    .prompt_blocks_queued(
                        vec![ContentBlock::Text(
                            agent_client_protocol::v1::schema::TextContent::new("next"),
                        )],
                        written,
                        Some("n".into()),
                    )
                    .unwrap();
                client.expedite("n").unwrap();
            }
        }
        assert_eq!(cancels_in_turn(&client).await, 1, "{cancel}");
        if cancel == "fast-forward" {
            // The message brought forward has its own turn.
            assert_eq!(cancels_in_turn(&client).await, 0);
        }
    }
}

/// The fake agent as one that advertises steering (`_session/steering`),
/// as the pinned Claude adapter does.
fn steering_agent_spec() -> AgentSpec {
    let mut spec = fake_agent_spec();
    spec.env.push(("FAKE_AGENT_STEERING".into(), "1".into()));
    spec
}

/// What a turn said and what became of the messages offered to it, up to
/// `turns` turn ends.
#[derive(Debug, Default)]
struct Heard {
    said: Vec<String>,
    steered: Vec<String>,
    declined: Vec<String>,
    /// How many turns had ended when each message was steered.
    steered_after: Vec<usize>,
}

async fn hear(client: &AgentClient, turns: usize) -> Heard {
    let mut heard = Heard::default();
    let mut ended = 0;
    while ended < turns {
        match next_event(client).await {
            SessionEvent::Update(SessionUpdate::AgentMessageChunk(chunk), _) => {
                if let ContentBlock::Text(text) = chunk.content {
                    heard.said.push(text.text);
                }
            }
            SessionEvent::Steered { id } => {
                heard.steered.push(id.unwrap_or_default());
                heard.steered_after.push(ended);
            }
            SessionEvent::SteerDeclined { id } => heard.declined.push(id.unwrap_or_default()),
            SessionEvent::TurnEnded { .. } => ended += 1,
            SessionEvent::Closed(error) => panic!("closed: {error:?}"),
            _ => {}
        }
    }
    heard
}

fn text(t: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text(
        agent_client_protocol::v1::schema::TextContent::new(t.to_string()),
    )]
}

fn written() -> taste_core::queued::Queued {
    taste_core::queued::Queued::new(
        taste_core::queued::Reference::TurnStart,
        &Default::default(),
    )
}

/// A message sent during a turn of an agent that steers goes INTO that turn
/// (`_session/steering`): the agent takes it and answers it in the same
/// turn, the chat hears it was taken before the turn ends, and nothing is
/// left to go after the turn. This is the turn the adapter holds open for
/// background subagents, which a steer resumes.
async fn a_prompt_sent_during_a_turn_goes_into_it_when_the_agent_steers(way: Way) {
    let workspace = tempfile::tempdir().unwrap();
    let client = way
        .reach(AgentClient::spawn_unconfined_for_tests(
            steering_agent_spec(),
            workspace.path().to_path_buf(),
        ))
        .await;
    assert!(matches!(
        next_event(&client).await,
        SessionEvent::Ready { .. }
    ));
    assert!(client.steers());

    client.prompt("/hold").unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    client
        .prompt_blocks_queued(text("look at the tests first"), written(), Some("s".into()))
        .unwrap();
    let heard = hear(&client, 1).await;
    assert_eq!(heard.steered, ["s"], "{heard:?}");
    assert_eq!(heard.steered_after, [0], "{heard:?}");
    assert!(heard.declined.is_empty(), "{heard:?}");
    assert_eq!(heard.said, ["steered look at the tests first"]);

    // Nothing waited behind the turn: the next prompt is the next turn,
    // and goes without a note.
    client.prompt("/echo after").unwrap();
    assert_eq!(hear(&client, 1).await.said, ["echo /echo after"]);
}

/// A steer that finds the turn already over (`promptRequired`, the opt-in
/// the client asks for) is the queue's again: the message goes after the
/// turn, with its note, as it would to an agent that does not steer.
async fn a_steer_the_agent_declines_goes_after_the_turn(way: Way) {
    let workspace = tempfile::tempdir().unwrap();
    let client = way
        .reach(AgentClient::spawn_unconfined_for_tests(
            steering_agent_spec(),
            workspace.path().to_path_buf(),
        ))
        .await;
    assert!(matches!(
        next_event(&client).await,
        SessionEvent::Ready { .. }
    ));
    client.prompt("/norun").unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    client
        .prompt_blocks_queued(text("and then the docs"), written(), Some("n".into()))
        .unwrap();
    let heard = hear(&client, 2).await;
    assert_eq!(heard.declined, ["n"], "{heard:?}");
    assert!(heard.steered.is_empty(), "{heard:?}");
    assert_eq!(heard.said[0], "norun done");
    assert!(heard.said[1].starts_with("noted [Queued for "), "{heard:?}");
    assert!(heard.said[1].ends_with(" | and then the docs"), "{heard:?}");
}

/// A command is never steered, since the adapter runs one only as a turn
/// of its own: it waits behind the turn even when the agent steers, and a
/// message steered after it does not jump it.
async fn a_command_sent_during_a_turn_waits_even_when_the_agent_steers(way: Way) {
    let workspace = tempfile::tempdir().unwrap();
    let client = way
        .reach(AgentClient::spawn_unconfined_for_tests(
            steering_agent_spec(),
            workspace.path().to_path_buf(),
        ))
        .await;
    assert!(matches!(
        next_event(&client).await,
        SessionEvent::Ready { .. }
    ));
    client.prompt("/hold").unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    client
        .prompt_blocks_queued(text("/echo later"), written(), Some("c".into()))
        .unwrap();
    client
        .prompt_blocks_queued(text("go on"), written(), Some("g".into()))
        .unwrap();
    let heard = hear(&client, 2).await;
    assert_eq!(heard.steered, ["g"], "{heard:?}");
    assert_eq!(heard.said[0], "steered go on");
    assert!(heard.said[1].starts_with("noted [Queued for "), "{heard:?}");
    assert!(heard.said[1].ends_with(" | /echo later"), "{heard:?}");
}

/// Another client of `hub`'s session, which last heard event `have`.
async fn join(hub: &Hub, have: Option<Mark>) -> Connected {
    let (here, there) = tokio::net::UnixStream::pair().unwrap();
    let serving = hub.clone();
    tokio::spawn(async move { serving.serve(there).await });
    connect(here, fake_agent_spec(), have).await.unwrap()
}

/// The fake agent behind a hub, and a first client of it, ready.
async fn served(workspace: &tempfile::TempDir) -> (Hub, Connected) {
    let hub = Hub::new(AgentClient::spawn_unconfined_for_tests(
        fake_agent_spec(),
        workspace.path().to_path_buf(),
    ));
    let first = join(&hub, None).await;
    assert!(matches!(
        next_event(&first.client).await,
        SessionEvent::Ready { .. }
    ));
    (hub, first)
}

/// The agent's questions, as this client is asked them.
async fn asked(client: &AgentClient) -> taste_acp::ElicitationReply {
    loop {
        match next_event(client).await {
            SessionEvent::Elicitation { reply, .. } => return reply,
            SessionEvent::Closed(error) => panic!("closed: {error:?}"),
            _ => {}
        }
    }
}

fn choose(what: &str) -> agent_client_protocol::v1::schema::CreateElicitationResponse {
    use agent_client_protocol::v1::schema::{
        CreateElicitationResponse, ElicitationAcceptAction, ElicitationAction,
    };
    let content = std::collections::BTreeMap::from([("question_0".to_string(), what.into())]);
    CreateElicitationResponse::new(ElicitationAction::Accept(
        ElicitationAcceptAction::new().content(content),
    ))
}

/// A window that closes drops every reply it holds, and that is no answer:
/// the question stays open, and the next window is asked it.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_leaves_answers_nothing() {
    let workspace = tempfile::tempdir().unwrap();
    let (hub, first) = served(&workspace).await;
    first.client.prompt("/ask").unwrap();
    let reply = asked(&first.client).await;
    let heard = first.heard();
    drop(reply);
    drop(first);
    // Well past the grace a dropped reply is given.
    tokio::time::sleep(Duration::from_millis(600)).await;

    let second = join(&hub, Some(heard)).await;
    assert_eq!(second.behind, None);
    let _ = asked(&second.client).await.send(choose("Separate"));
    assert_eq!(
        hear(&second.client, 1).await.said,
        [r#"ask {"action": "accept", "content": {"question_0": "Separate"}}"#]
    );
}

/// Two clients are asked the same question. The first answer is the answer,
/// the other client's card comes down, and an answer it sends anyway
/// changes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_answer_is_the_answer() {
    let workspace = tempfile::tempdir().unwrap();
    let (hub, first) = served(&workspace).await;
    let second = join(&hub, None).await;
    first.client.prompt("/ask").unwrap();
    let mine = asked(&first.client).await;
    let theirs = asked(&second.client).await;
    let _ = mine.send(choose("Separate"));
    let answered = [r#"ask {"action": "accept", "content": {"question_0": "Separate"}}"#];
    assert_eq!(hear(&first.client, 1).await.said, answered);
    assert!(matches!(
        next_event(&second.client).await,
        SessionEvent::Withdrawn
    ));
    assert!(theirs.is_closed(), "the other client's reply is closed");
    assert!(theirs.send(choose("Replace")).is_err());
    assert_eq!(hear(&second.client, 1).await.said, answered);

    // One that starts now is not asked what is settled.
    let third = join(&hub, None).await;
    loop {
        match next_event(&third.client).await {
            SessionEvent::Elicitation { .. } => panic!("asked a settled question"),
            SessionEvent::TurnEnded { .. } => break,
            _ => {}
        }
    }
}

/// A client that comes back is told what it missed once, in order, and that
/// a turn is running when one is.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_returns_hears_what_it_missed() {
    let workspace = tempfile::tempdir().unwrap();
    let (hub, first) = served(&workspace).await;
    first.client.prompt("/echo one").unwrap();
    assert_eq!(hear(&first.client, 1).await.said, ["echo /echo one"]);
    let heard = first.heard();
    first.client.prompt("/echo two").unwrap();
    first.client.prompt("/slow 1").unwrap();
    // The prompts are on their way before the client goes.
    assert_eq!(hear(&first.client, 1).await.said, ["echo /echo two"]);
    drop(first);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let second = join(&hub, Some(heard)).await;
    let mut told = Vec::new();
    while told.last().map(String::as_str) != Some("ended: slow") {
        match next_event(&second.client).await {
            SessionEvent::Ready { .. } => told.push("ready".to_string()),
            SessionEvent::TurnRunning { .. } => told.push("running".into()),
            SessionEvent::Update(SessionUpdate::AgentMessageChunk(chunk), _) => {
                if let ContentBlock::Text(text) = chunk.content {
                    told.push(text.text);
                }
            }
            SessionEvent::TurnEnded { .. } => {
                let which = if told.iter().any(|t| t == "slow done") {
                    "ended: slow"
                } else {
                    "ended: two"
                };
                told.push(which.into());
            }
            SessionEvent::Closed(error) => panic!("closed: {error:?}"),
            _ => {}
        }
    }
    assert_eq!(
        told,
        [
            "ready",
            "echo /echo two",
            "ended: two",
            "running",
            "slow done",
            "ended: slow"
        ]
    );
}

/// A client further behind than is kept is told where its events start,
/// so it knows to read the rest from the record.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_too_far_behind_is_told_so() {
    let workspace = tempfile::tempdir().unwrap();
    let hub = Hub::keeping(
        AgentClient::spawn_unconfined_for_tests(fake_agent_spec(), workspace.path().to_path_buf()),
        600,
    );
    let first = join(&hub, None).await;
    for _ in 0..8 {
        first.client.prompt("/echo again").unwrap();
    }
    hear(&first.client, 8).await;
    let early = Mark {
        n: 1,
        ..first.heard()
    };
    let second = join(&hub, Some(early)).await;
    assert!(second.behind.is_some_and(|from| from > 2));
    // What it is, it is told all the same.
    assert!(matches!(
        next_event(&second.client).await,
        SessionEvent::Ready { .. }
    ));
}

/// The keeper started again numbers its events from the start: a client that
/// heard many from the one before is told everything this one has, and that
/// it is not the whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_of_the_keeper_before_starts_over() {
    let workspace = tempfile::tempdir().unwrap();
    let (_before, first) = served(&workspace).await;
    for _ in 0..4 {
        first.client.prompt("/echo again").unwrap();
    }
    hear(&first.client, 4).await;
    let heard = first.heard();

    let (hub, other) = served(&workspace).await;
    let second = join(&hub, Some(heard)).await;
    assert_eq!(second.behind, Some(1));
    assert!(matches!(
        next_event(&second.client).await,
        SessionEvent::Ready { .. }
    ));
    other.client.prompt("/echo now").unwrap();
    assert_eq!(hear(&second.client, 1).await.said, ["echo /echo now"]);
}

/// A waiting message's note counts what the agent did since it was written,
/// though the chat that wrote it is another process, or gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_queued_message_is_placed_by_the_hub() {
    let workspace = tempfile::tempdir().unwrap();
    let (hub, first) = served(&workspace).await;
    first.client.prompt("/echo one").unwrap();
    hear(&first.client, 1).await;
    first.client.prompt("/slow 0.5").unwrap();
    first.client.prompt("/echo between").unwrap();
    let after = taste_core::queued::Reference::Message("echo /echo one".into());
    first
        .client
        .prompt_blocks_queued(
            text("then this"),
            taste_core::queued::Queued::new(after.clone(), &Default::default()),
            None,
        )
        .unwrap();
    let heard = first.heard();
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(first);
    let second = join(&hub, Some(heard)).await;
    let said = hear(&second.client, 3).await.said;
    // "slow done" and "echo /echo between" came since.
    let since = taste_core::queued::note(Duration::ZERO, &after, 2);
    let since = since.split_once(". ").unwrap().1;
    assert!(said[2].contains(since), "{since:?} in {said:?}");
}

/// A client of another version is refused, saying why.
#[tokio::test(flavor = "multi_thread")]
async fn another_version_is_refused() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let workspace = tempfile::tempdir().unwrap();
    let (hub, _first) = served(&workspace).await;
    let (mut here, there) = tokio::net::UnixStream::pair().unwrap();
    tokio::spawn(async move { hub.serve(there).await });
    here.write_all(b"{\"hello\":{\"protocol\":0,\"have\":null}}\n")
        .await
        .unwrap();
    let mut answer = String::new();
    here.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("{\"refused\":"), "{answer}");
}
