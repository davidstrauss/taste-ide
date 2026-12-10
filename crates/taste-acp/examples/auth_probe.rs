//! Live probe, signed out: does the typed client see the adapter's auth
//! methods, does a request in the session (a mode switch) come back, and
//! is a signed-out prompt refused as auth? The session ends after that
//! refusal on purpose (`drive_turn`: the adapter stops answering), so the
//! mode switch goes first. Its success is silent (the IDE reports only a
//! failed switch, within ten seconds), and commands are served in order,
//! so a PROMPT-FAILED with no MODE-FAILED before it means the switch came
//! back.

use std::time::Duration;

use taste_acp::{builtin_agents, AgentClient, SessionEvent};

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let spec = builtin_agents().into_iter().next().expect("claude first");
    let client =
        AgentClient::spawn_unconfined_for_tests(spec, std::path::PathBuf::from("/tmp/auth-probe"));
    std::fs::create_dir_all("/tmp/auth-probe").unwrap();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(90), client.events.recv())
            .await
            .expect("timeout")
            .expect("channel closed");
        match event {
            SessionEvent::Ready { restored, .. } => {
                println!("READY restored={restored}");
                client
                    .set_mode(agent_client_protocol::v1::schema::SessionModeId::new(
                        "plan",
                    ))
                    .unwrap();
                client.prompt("hi").unwrap();
            }
            SessionEvent::AuthRequired { methods } => {
                println!("AUTH-REQUIRED methods={}", methods.len());
                for method in &methods {
                    println!("  method: {:?} name={}", method.id(), method.name());
                }
            }
            SessionEvent::PromptFailed { message } => {
                println!("PROMPT-FAILED: {message}");
                break;
            }
            SessionEvent::ModeChangeFailed { message, .. } => {
                println!("MODE-FAILED: {message}");
            }
            SessionEvent::TurnEnded { .. } => println!("TURN-ENDED"),
            SessionEvent::Closed(e) => {
                println!("CLOSED: {e:?}");
                break;
            }
            _ => {}
        }
    }
}
