//! The keeper, live (docs/spikes/agent-continuity.md, phase 5): an IDE
//! killed mid-turn, the turn finished through a keeper that stood by for
//! it as a transient systemd user unit, and a fresh IDE that stands the
//! keeper down, attaches, and applies what it kept, once — the stretch it
//! served among it.
//!
//! Three processes play the IDE twice and the keeper once, each this test
//! binary under a role, against a container started the way
//! `Supervisor::ide_mounts` starts one, on this host's podman
//! (`Substrate::host_for_tests`). Everything is scratch: the project under
//! `CARGO_TARGET_TMPDIR`, its state (`XDG_STATE_HOME`, which scopes the
//! keeper's unit name too), and a mock model API on loopback. Nothing is
//! read from the machine's credentials: the project's credential is a file
//! this test writes into its scratch state.
//!
//! Run by a person, alone — it starts a container and a user unit:
//!
//! ```sh
//! cargo test -p taste-serve --test keeper -- --ignored --nocapture --test-threads=1
//! ```
//!
//! A binary built in the devcontainer and run on the host is told where
//! its scratch goes, under `target/`, with `TASTE_TEST_SCRATCH`:
//!
//! ```sh
//! TASTE_TEST_SCRATCH=$PWD/target/keep-scratch target/debug/…/keeper-… --ignored --nocapture --test-threads=1
//! ```

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_client_protocol::schema::v1::{ContentBlock, SessionUpdate};
use bytes::Bytes;
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use taste_acp::{AgentClient, AgentHome, AgentSpec, AuthForward, Relocation, SessionEvent};
use taste_core::environment::EnvironmentId;
use taste_devcontainer::channel::{ChannelServices, ChannelStream, EnvChannel, Service};
use taste_devcontainer::Substrate;
use taste_serve::keep::{Target, Timing};
use taste_serve::queue::{Event, KeptKind, Queue};

const ROLE: &str = "TASTE_KEEPER_ROLE";
const TEST: &str = "an_ide_killed_mid_turn_is_kept_for_and_the_next_one_applies_what_was_kept";
const NODE_AGENT: &str = include_str!("../../taste-devcontainer/tests/fixtures/fake-acp-agent.js");
/// The turn: a few parts, then more, slowly — the IDE is killed among
/// them — then a model request, a permission nobody is there to answer, a
/// tool that needs the window, and a last part.
const SCRIPT: &str =
    "/script slow 3 50; slow 10 400; model; ask rm -rf build; mcp ide_open_files; slow 2 50";
const CREDENTIAL: &str = "sk-test-keeper-credential";

fn substrate() -> Arc<Substrate> {
    Substrate::host_for_tests()
}

fn podman(args: &[&str]) -> std::process::Output {
    let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    substrate()
        .std_command(&owned)
        .output()
        .unwrap_or_else(|e| panic!("running `podman {}`: {e}", args.join(" ")))
}

fn podman_ok(args: &[&str]) -> String {
    let out = podman(args);
    assert!(
        out.status.success(),
        "podman {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A container as `Supervisor::ide_mounts` mounts one: the checkout at its
/// host path, the agent home on a volume. Removed when dropped.
struct TestEnvironment {
    container: String,
    volume: String,
}

impl Drop for TestEnvironment {
    fn drop(&mut self) {
        let _ = podman(&["rm", "-f", "-t", "1", &self.container]);
        let _ = podman(&["volume", "rm", "-f", &self.volume]);
    }
}

impl TestEnvironment {
    fn start(root: &Path) -> Self {
        let unique = std::process::id();
        let container = format!("taste-keeper-test-{unique}");
        let volume = format!("taste-keeper-test-{unique}-home");
        let root = root.display().to_string();
        let home = taste_core::policy::AGENT_HOME_IN_DEVCONTAINER;
        let image =
            std::env::var("TASTE_TEST_IMAGE").unwrap_or_else(|_| "taste-ide-devcontainer".into());
        podman_ok(&[
            "run",
            "-d",
            "--name",
            &container,
            "--userns=keep-id:uid=1000,gid=1000",
            "-v",
            &format!("{root}:{root}:Z"),
            "-v",
            &format!("{volume}:{home}"),
            "-w",
            &root,
            &image,
            "sleep",
            "infinity",
        ]);
        let owner = podman_ok(&["exec", &container, "sh", "-c", "id -u; id -g"]);
        let owner: Vec<&str> = owner.split_whitespace().collect();
        podman_ok(&[
            "exec",
            "--user",
            "root",
            &container,
            "sh",
            "-c",
            &format!(
                "mkdir -p {home} && chown -R {}:{} {home}",
                owner[0], owner[1]
            ),
        ]);
        Self { container, volume }
    }
}

/// A mock model API: it says which credential it was given, and keeps
/// each request's method and path.
async fn mock_upstream(seen: Arc<tracing_mutex::stdsync::Mutex<Vec<String>>>) -> String {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<Incoming>| {
                    let seen = seen.clone();
                    async move {
                        seen.lock()
                            .unwrap()
                            .push(format!("{} {}", req.method(), req.uri().path()));
                        let key = req
                            .headers()
                            .get("x-api-key")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("<none>")
                            .to_string();
                        Ok::<_, Infallible>(Response::new(BodyExt::boxed(Full::new(Bytes::from(
                            format!(r#"{{"upstream_saw":"{key}","usage":{{"input_tokens":7}}}}"#),
                        )))))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    format!("http://{addr}")
}

/// What an IDE, or the keeper, serves down a channel: its MCP server and
/// its proxy, as `taste_serve::channel::IdeChannelServices` routes them.
struct TestServices {
    mcp: Arc<taste_mcp::McpServer>,
    proxy: taste_authproxy::Handle,
}

impl ChannelServices for TestServices {
    fn serves(&self, _: Service) -> bool {
        true
    }

    fn accept(&self, env: &EnvironmentId, service: Service, stream: ChannelStream) {
        match service {
            Service::Mcp => self.mcp.clone().serve_stream(env.clone(), stream),
            Service::Auth => self.proxy.serve_stream(stream),
            Service::Tasks | Service::Acp | Service::Control => {}
        }
    }
}

fn server(root: &Path) -> Arc<taste_mcp::McpServer> {
    let workspace = taste_core::Workspace::open(root.to_path_buf());
    let registry = taste_devcontainer::EnvironmentRegistry::new_for_tests(
        root.to_path_buf(),
        workspace.events.clone(),
        workspace.exec.clone(),
        root.parent()
            .unwrap_or(root)
            .join(format!("registry-{}", std::process::id())),
    );
    let packager = taste_flatpak::Packager::new(root.to_path_buf(), workspace.events.clone());
    taste_mcp::McpServer::new(registry, packager, workspace)
}

/// This process's proxy, and a channel to the container through which
/// the agent reaches it and `mcp`.
async fn channel(
    root: &Path,
    container: &str,
    env: &EnvironmentId,
    mcp: Arc<taste_mcp::McpServer>,
) -> Arc<EnvChannel> {
    let proxy = taste_acp::authproxy::start(&tokio::runtime::Handle::current(), root)
        .expect("the auth proxy")
        .clone();
    EnvChannel::start(
        env.clone(),
        container,
        None,
        "node",
        &substrate(),
        Arc::new(TestServices { mcp, proxy }),
    )
    .await
    .expect("the channel")
}

fn spec() -> AgentSpec {
    // Claude Code's id, so its start carries a placeholder as Claude
    // Code's does; the deterministic agent's command.
    AgentSpec::new(
        taste_acp::CLAUDE_CODE,
        "Claude Code",
        "node",
        &["-e", NODE_AGENT],
        &[],
    )
}

fn relocation(container: &str, channel: &Arc<EnvChannel>) -> Relocation {
    Relocation {
        podman: substrate().target().clone(),
        container: container.into(),
        user: None,
        mcp_socket: channel.paths().mcp.clone(),
        auth: Some(AuthForward {
            socket: channel.paths().auth.clone(),
        }),
        node_bin: None,
        task_dir: None,
        task_wrapper: None,
        host: Some(taste_acp::HostAgent {
            link: channel.link(),
            name: taste_core::agent_host::CHAT_AGENT.into(),
        }),
    }
}

fn spawn(
    root: &Path,
    env: &EnvironmentId,
    volume: &str,
    relocation: Relocation,
    restore: Option<taste_acp::Restore>,
) -> AgentClient {
    let bridge = taste_acp::sandbox::mcp_bridge_command(&relocation.mcp_socket);
    AgentClient::spawn(
        spec(),
        root.to_path_buf(),
        taste_core::files::Files::Local,
        root.to_path_buf(),
        Some(bridge),
        None,
        AgentHome {
            environment: env.to_string(),
            volume: volume.into(),
        },
        Some(relocation),
        None,
        false,
        restore,
        None,
    )
    .expect("spawning the hosted agent")
}

async fn next_event(client: &AgentClient) -> SessionEvent {
    tokio::time::timeout(Duration::from_secs(90), client.events.recv())
        .await
        .expect("timed out waiting for a session event")
        .expect("event channel closed")
}

fn chunk_text(update: &SessionUpdate) -> Option<String> {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
            ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn env_id() -> EnvironmentId {
    EnvironmentId::parse("keeper").unwrap()
}

/// Kills a role's process group if the test ends early: the IDE halves
/// this test started, and nothing else.
struct GroupGuard(u32);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", self.0)])
            .status();
    }
}

/// Stops the keeper's unit if the test ends early — that unit, by its own
/// name, and nothing else.
struct UnitGuard(String);

impl Drop for UnitGuard {
    fn drop(&mut self) {
        // Killed rather than stopped: a stop drains, for up to ten minutes.
        let _ = Command::new("systemctl")
            .args(["--user", "kill", "--signal=SIGKILL", &self.0])
            .status();
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "live: needs podman, a systemd user manager, and the devcontainer image"]
async fn an_ide_killed_mid_turn_is_kept_for_and_the_next_one_applies_what_was_kept() {
    if let Ok(role) = std::env::var(ROLE) {
        return role_of(&role).await;
    }
    // Under `target/`: CARGO_TARGET_TMPDIR, or TASTE_TEST_SCRATCH for a
    // binary built in the devcontainer and run on the host, where the
    // path it was built with means nothing.
    let scratch = std::env::var("TASTE_TEST_SCRATCH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_TARGET_TMPDIR")))
        .join(format!("keeper-live-{}", std::process::id()));
    let root = scratch.join("project");
    let state = scratch.join("state");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(root.join("hello.txt"), "hello from the checkout\n").unwrap();
    let root = root.canonicalize().unwrap();
    // This process reads the keeper's hello, queue, and units as the IDE
    // does, so it sees the scratch state as they do.
    std::env::set_var("XDG_STATE_HOME", &state);
    let environment = TestEnvironment::start(&root);
    let seen = Arc::new(tracing_mutex::stdsync::Mutex::new(Vec::new()));
    let upstream = mock_upstream(seen.clone()).await;
    let messages = |seen: &tracing_mutex::stdsync::Mutex<Vec<String>>| {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.as_str() == "POST /v1/messages")
            .count()
    };

    let child = |role: &str, info: &str| {
        use std::os::unix::process::CommandExt;
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                TEST,
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ROLE, role)
            .env("TASTE_KEEPER_ROOT", &root)
            .env("TASTE_KEEPER_CONTAINER", &environment.container)
            .env("TASTE_KEEPER_VOLUME", &environment.volume)
            .env("TASTE_KEEPER_INFO", info)
            .env("XDG_STATE_HOME", &state)
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env_remove("TASTE_ANTHROPIC_CREDENTIALS")
            .env_remove("TASTE_AUTH_PROXY")
            .env("TASTE_AUTH_PROXY_UPSTREAM", &upstream)
            .stdout(std::process::Stdio::piped())
            .process_group(0);
        command.spawn().unwrap()
    };

    // The first IDE: it holds the folder, starts the agent, and is partway
    // into the turn when it says so.
    let mut first = child("ide-1", "");
    let first_guard = GroupGuard(first.id());
    let ready = {
        use std::io::BufRead;
        let stdout = first.stdout.take().unwrap();
        let mut lines = std::io::BufReader::new(stdout).lines();
        loop {
            let line = lines
                .next()
                .expect("the first IDE said it was ready")
                .unwrap();
            println!("ide-1: {line}");
            if let Some((_, info)) = line.split_once("KEEPER-READY ") {
                break info.to_string();
            }
        }
    };

    // The keeper, standing by as a transient user unit: waiting on the
    // folder's lock while the IDE has it.
    let unit = format!(
        "{}-{}-test",
        taste_serve::keeper::unit_prefix(&root),
        std::process::id()
    );
    let mut run = Command::new("systemd-run");
    run.args([
        "--user",
        "--quiet",
        "--collect",
        &format!("--unit={unit}"),
        "-p",
        "KillMode=mixed",
        "-p",
        "TimeoutStopSec=660",
    ]);
    for (name, value) in [
        (ROLE, "keeper".into()),
        ("TASTE_KEEPER_ROOT", root.display().to_string()),
        ("TASTE_KEEPER_CONTAINER", environment.container.clone()),
        ("TASTE_KEEPER_VOLUME", environment.volume.clone()),
        ("TASTE_KEEPER_INFO", ready.clone()),
        (
            "TASTE_KEEPER_REPORT",
            scratch.join("keeper.json").display().to_string(),
        ),
        ("XDG_STATE_HOME", state.display().to_string()),
        ("TASTE_AUTH_PROXY_UPSTREAM", upstream.clone()),
        ("PATH", std::env::var("PATH").unwrap_or_default()),
        ("RUST_LOG", "taste=info".into()),
    ] {
        run.arg(format!("--setenv={name}={value}"));
    }
    run.arg(std::env::current_exe().unwrap()).args([
        TEST,
        "--exact",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ]);
    assert!(run.status().unwrap().success(), "systemd-run");
    let guard = UnitGuard(unit.clone());
    let began = Instant::now();
    while taste_serve::keeper::hello(&root).is_none_or(|h| h.phase != taste_serve::keeper::WAITING)
    {
        assert!(
            began.elapsed() < Duration::from_secs(30),
            "the keeper stood by"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        taste_serve::keeper::units(&root).contains(&unit),
        "the unit is found by the workspace's prefix"
    );
    println!("the keeper stands by as {unit}");

    // The IDE killed, as a crash leaves it.
    let killed = Instant::now();
    let status = Command::new("kill")
        .args(["-KILL", "--", &format!("-{}", first.id())])
        .status()
        .unwrap();
    assert!(status.success());
    let _ = first.wait();
    std::mem::forget(first_guard);
    while taste_serve::keeper::hello(&root).is_none_or(|h| h.phase != taste_serve::keeper::SERVING)
    {
        assert!(
            killed.elapsed() < Duration::from_secs(30),
            "the keeper took over"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let serving = killed.elapsed();
    println!("the keeper was serving {serving:.1?} after the IDE was killed");

    // The turn goes on through it: the model request, the permission held
    // and declined, the tool refused — the last two kept.
    let queue = Queue::for_workspace(&root);
    let mut kept_at = None;
    loop {
        let pending = queue.pending().unwrap();
        if kept_at.is_none()
            && pending
                .iter()
                .any(|e| matches!(e.event, Event::Kept { .. }))
        {
            kept_at = Some(killed.elapsed());
        }
        if pending
            .iter()
            .any(|e| matches!(e.event, Event::Refused { .. }))
        {
            break;
        }
        assert!(killed.elapsed() < Duration::from_secs(90), "{pending:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let refused_at = killed.elapsed();
    println!(
        "kept a permission at {:.1?} and refused a window tool at {refused_at:.1?} after the kill; \
         the upstream had {:?}",
        kept_at.unwrap(),
        seen.lock().unwrap()
    );
    // The turn's last part, then nothing in flight.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(messages(&seen), 1, "one model request, through the keeper");

    // The next IDE: stands the keeper down, attaches, applies.
    let second = child("ide-2", &ready);
    let second_guard = GroupGuard(second.id());
    let out = second.wait_with_output().unwrap();
    std::mem::forget(second_guard);
    let said = String::from_utf8_lossy(&out.stdout);
    for line in said.lines() {
        println!("ide-2: {line}");
    }
    assert!(out.status.success(), "the second IDE failed");
    assert!(said.contains("KEEPER-APPLIED"), "{said}");

    // The keeper, drained, is gone.
    let began = Instant::now();
    assert!(
        taste_serve::keeper::wait_gone(std::slice::from_ref(&unit), Duration::from_secs(60)),
        "the keeper's unit went"
    );
    println!(
        "the keeper's unit was gone {:.1?} after the second IDE finished",
        began.elapsed()
    );
    let report = std::fs::read_to_string(scratch.join("keeper.json")).expect("the keeper's report");
    println!("keeper: {report}");
    assert!(report.contains("Drained"), "{report}");
    std::mem::forget(guard);
    drop(environment);
    let _ = std::fs::remove_dir_all(&scratch);
}

async fn role_of(role: &str) {
    let root = PathBuf::from(std::env::var("TASTE_KEEPER_ROOT").unwrap());
    let container = std::env::var("TASTE_KEEPER_CONTAINER").unwrap();
    let volume = std::env::var("TASTE_KEEPER_VOLUME").unwrap();
    let env = env_id();
    let state = PathBuf::from(std::env::var("XDG_STATE_HOME").unwrap());
    let archive = taste_core::chatarchive::ChatArchive::at(state.join("chats"));
    match role {
        "ide-1" => {
            let taste_core::instance::Supervision::Granted(_lock) =
                taste_core::instance::claim(&root)
            else {
                panic!("the first IDE supervises the folder");
            };
            // The project's own credential, in its own state.
            let dir = taste_core::state::workspace_state_dir(&root);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("anthropic.json"),
                format!(r#"{{"kind":"api_key","token":"{CREDENTIAL}"}}"#),
            )
            .unwrap();
            let channel = channel(&root, &container, &env, server(&root)).await;
            let client = spawn(&root, &env, &volume, relocation(&container, &channel), None);
            let SessionEvent::Ready { session_id, .. } = next_event(&client).await else {
                panic!("ready first");
            };
            client.prompt(SCRIPT).unwrap();
            let mut said = Vec::new();
            while said.len() < 5 {
                if let SessionEvent::Update(update, numbered) = next_event(&client).await {
                    archive
                        .append_all(
                            &env,
                            vec![taste_core::chatarchive::Entry {
                                update: serde_json::to_value(&update).unwrap(),
                                seq: numbered,
                            }],
                        )
                        .unwrap();
                    said.extend(chunk_text(&update));
                }
            }
            let info = serde_json::json!({ "session": session_id.to_string(), "said": said });
            println!("KEEPER-READY {info}");
            // Killed here, by the test, as a crashed IDE is.
            std::future::pending::<()>().await;
        }
        "keeper" => {
            let info: serde_json::Value =
                serde_json::from_str(&std::env::var("TASTE_KEEPER_INFO").unwrap()).unwrap();
            let session = info["session"].as_str().unwrap().to_string();
            let prepare = {
                let (root, container, volume, env) =
                    (root.clone(), container.clone(), volume.clone(), env.clone());
                async move {
                    // The keeper's proxy has no port, as `keeper::run`
                    // starts it: the model request below can come only
                    // down the channel.
                    let proxy = taste_acp::authproxy::start_streams_only(
                        &tokio::runtime::Handle::current(),
                        &root,
                    )
                    .expect("the auth proxy");
                    assert_eq!(proxy.addr().port(), 0, "no port");
                    let server = server(&root);
                    let channel = channel(&root, &container, &env, server.clone()).await;
                    let target = Target {
                        env: env.clone(),
                        session,
                        spec: spec(),
                        cwd: root.clone(),
                        files: taste_core::files::Files::Local,
                        workspace_root: root.clone(),
                        home_volume: volume,
                        relocation: relocation(&container, &channel),
                        safe_mode: false,
                        auto_approve: false,
                    };
                    // The channel lives as long as the keeper does.
                    std::mem::forget(channel);
                    (server, vec![target])
                }
            };
            let exit =
                taste_serve::keeper::run_with_targets(root.clone(), Timing::default(), prepare)
                    .await;
            std::fs::write(
                std::env::var("TASTE_KEEPER_REPORT").unwrap(),
                format!("{exit:?}"),
            )
            .unwrap();
        }
        "ide-2" => {
            let info: serde_json::Value =
                serde_json::from_str(&std::env::var("TASTE_KEEPER_INFO").unwrap()).unwrap();
            let asked = Instant::now();
            let stood = taste_serve::keeper::stand_down(&root, Duration::from_secs(15));
            let taste_core::instance::Supervision::Granted(_lock) =
                taste_core::instance::claim(&root)
            else {
                panic!("the keeper let the folder go");
            };
            println!(
                "stood down {stood:?}; the folder was this IDE's {:.1?} after it asked",
                asked.elapsed()
            );
            assert_eq!(stood.units.len(), 1, "{stood:?}");
            // Asked through its request file and let go by itself: no stop
            // through systemd, which under the Flatpak may not reach it.
            assert!(!stood.stopped, "{stood:?}");
            let channel = channel(&root, &container, &env, server(&root)).await;
            let have = archive.recorded_seq(&env).expect("numbers recorded");
            let client = spawn(
                &root,
                &env,
                &volume,
                relocation(&container, &channel),
                Some(taste_acp::Restore {
                    session: info["session"].as_str().unwrap().to_string(),
                    history_here: true,
                    have: Some(have),
                    attach_only: false,
                }),
            );
            loop {
                match next_event(&client).await {
                    SessionEvent::Ready {
                        restored, replayed, ..
                    } => {
                        assert!(restored && !replayed, "attached, not resumed");
                        break;
                    }
                    SessionEvent::Closed(e) => panic!("closed before ready: {e:?}"),
                    SessionEvent::PromptFailed { message } => panic!("failed: {message}"),
                    SessionEvent::CommandFailed { message } => println!("before ready: {message}"),
                    SessionEvent::Update(update, _) => println!("before ready: {update:?}"),
                    _ => println!("before ready: another event"),
                }
            }
            let mut said: Vec<String> = serde_json::from_value(info["said"].clone()).unwrap();
            loop {
                match next_event(&client).await {
                    SessionEvent::Update(update, _) => said.extend(chunk_text(&update)),
                    SessionEvent::TurnEnded { .. } => break,
                    SessionEvent::Closed(e) => panic!("closed: {e:?}"),
                    _ => {}
                }
            }
            let parts = said.iter().filter(|s| s.starts_with("part ")).count();
            assert_eq!(parts, 15, "every part once, across the kill: {said:?}");
            let line = |prefix: &str| {
                said.iter()
                    .find(|s| s.starts_with(prefix))
                    .unwrap_or_else(|| panic!("no {prefix} in {said:?}"))
                    .clone()
            };
            let model = line("model: ");
            assert!(model.starts_with("model: 200 "), "{model}");
            assert!(
                model.contains(CREDENTIAL),
                "the keeper's proxy spent the project's credential: {model}"
            );
            let permission = line("permission: ");
            assert!(
                permission.contains(r#""optionId":"reject""#),
                "{permission}"
            );
            let refused = line("mcp: ");
            assert!(refused.contains("No IDE is attached (since "), "{refused}");
            assert!(refused.contains("This request was not run."), "{refused}");
            assert!(
                refused.contains("A permission request (“rm -rf build”) was answered “Reject”"),
                "the agent was told why: {refused}"
            );
            assert!(!refused.contains("restart"), "{refused}");
            println!("the turn, across the kill: {said:?}");

            // What was kept, applied once.
            let queue = Queue::for_workspace(&root);
            let mut applied = Vec::new();
            queue.drain(|entry| applied.push(entry.clone())).unwrap();
            assert_eq!(applied.len(), 3, "{applied:?}");
            let Event::Kept {
                request,
                title,
                answer,
                asked,
            } = &applied[0].event
            else {
                panic!("a kept request first: {applied:?}");
            };
            assert_eq!(
                (request, title.as_str(), answer.as_str()),
                (&KeptKind::Permission, "rm -rf build", "“Reject”")
            );
            assert_eq!(
                asked["toolCall"]["title"], "rm -rf build",
                "the request kept whole, to be asked again: {asked}"
            );
            assert_eq!(
                applied[1].event,
                Event::Refused {
                    tool: "ide_open_files".into()
                }
            );
            // The stretch, written as the keeper stopped serving: the turn
            // it attached to in the middle of.
            assert!(
                matches!(applied[2].event, Event::Away { turns: 1, .. }),
                "{applied:?}"
            );
            assert_eq!(queue.drain(|_| panic!("applied twice")).unwrap(), 0);
            for entry in &applied {
                println!("applied: {}", entry.describe());
            }
            println!("KEEPER-APPLIED {}", applied.len());
        }
        other => panic!("no role {other}"),
    }
}
