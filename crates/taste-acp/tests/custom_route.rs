//! `environment_create` with `agent: "claude-code-custom"` produces a chat whose
//! placeholder is routed customly.
//!
//! The sentence is the gate's, and this is as much of it as a headless
//! test can hold. What `environment_create` does with an `agent` is hand it to
//! the chat strip, which selects that registry entry on the pane, whose
//! spawn calls [`taste_acp::authproxy::spawn_env`] with the spec — and
//! that mints the placeholder for the upstream the spec names
//! ([`taste_acp::AgentSpec::upstream`]). So this stands a real proxy up in
//! front of two mock upstreams, mints a placeholder exactly as the spawn
//! does for each Claude Code, and asks the one question that matters:
//! where did the turn go.
//!
//! The widget hop is the only thing not covered, and it is covered by
//! construction: the pane has no route logic of its own any more. Which
//! agent a chat was opened as is the whole of the decision, and the
//! proxy reads it off the placeholder.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tracing_mutex::stdsync::Mutex;

use bytes::Bytes;
use http::{Request, Response, StatusCode, Uri};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use taste_acp::authproxy::Route;
use taste_acp::{builtin_agents, AgentSpec, CLAUDE_CODE, CLAUDE_CODE_CUSTOM};
use taste_authproxy::{AuthProxy, FileCustomUpstream, StaticKey};

fn agent(id: &str) -> AgentSpec {
    builtin_agents()
        .into_iter()
        .find(|spec| spec.id == id)
        .unwrap_or_else(|| panic!("the registry ships {id}"))
}

/// One mock Messages API, remembering the auth header of the last request.
#[derive(Clone)]
struct Server {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<(String, String)>>>,
    hits: Arc<AtomicU64>,
}

impl Server {
    fn uri(&self) -> Uri {
        format!("http://{}", self.addr).parse().unwrap()
    }

    fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    fn header(&self, name: &str) -> Option<String> {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    }
}

async fn start_server() -> Server {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let hits = Arc::new(AtomicU64::new(0));
    let accept_seen = seen.clone();
    let accept_hits = hits.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seen = accept_seen.clone();
            let hits = accept_hits.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<Incoming>| {
                    let seen = seen.clone();
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);
                        let mut recorded = seen.lock().unwrap();
                        for (name, value) in req.headers() {
                            recorded.push((
                                name.as_str().to_string(),
                                value.to_str().unwrap_or_default().to_string(),
                            ));
                        }
                        let body: BoxBody<Bytes, Infallible> =
                            BodyExt::boxed(Full::new(Bytes::from_static(
                                br#"{"type":"message","usage":{"output_tokens":1}}"#,
                            )));
                        Ok::<_, Infallible>(Response::new(body))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    Server { addr, seen, hits }
}

#[tokio::test]
async fn a_chat_started_on_the_custom_claude_code_spends_on_the_custom_server() {
    let anthropic = start_server().await;
    let custom_server = start_server().await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("custom-model.json");
    std::fs::write(
        &file,
        format!(
            r#"{{"base_url":"{}","token":"llama-key","model":"gpt-oss-20b"}}"#,
            custom_server.uri()
        ),
    )
    .unwrap();

    let proxy =
        AuthProxy::spawn(anthropic.uri(), Arc::new(StaticKey::oauth("account-token"))).unwrap();
    proxy.set_custom_upstream(Some(Arc::new(FileCustomUpstream::new(&file))));

    // What `issue_start {"issue": "i-0028", "agent": "claude-code-custom"}`
    // amounts to by the time it reaches the proxy: one environment, one
    // placeholder, minted for the upstream that agent names.
    let environment = "i-0028";
    let placeholder = proxy.issue_placeholder_for(environment, agent(CLAUDE_CODE_CUSTOM).upstream);

    let response = Client::builder(TokioExecutor::new())
        .build(HttpConnector::new())
        .request(
            Request::builder()
                .method("POST")
                .uri(format!("{}/v1/messages", proxy.base_url()))
                .header("authorization", format!("Bearer {placeholder}"))
                .body(Full::new(Bytes::from_static(br#"{"model":"claude"}"#)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.into_body().collect().await.unwrap();

    assert_eq!(custom_server.hits(), 1, "the turn went to the custom model");
    assert_eq!(anthropic.hits(), 0, "and nowhere near the API");
    assert_eq!(
        custom_server.header("x-api-key").as_deref(),
        Some("llama-key"),
        "the custom endpoint's own key, in the header its file named"
    );
    assert_eq!(
        custom_server.header("authorization"),
        None,
        "the account's token must not reach a host that is not Anthropic's"
    );
    // The chat is still that environment's, and its spend is still filed
    // under it — the free rung is a different upstream, not a different
    // spender.
    assert_eq!(proxy.spend(environment).requests, 1);
}

/// The other half of the same rule: every other agent — plain Claude Code
/// above all, which is the default and what `environment_create` starts when no
/// agent is named — stays on the API. A chat reaches the user's hardware
/// because somebody opened it as the agent that does.
#[test]
fn every_other_agent_stays_on_the_api() {
    assert_eq!(agent(CLAUDE_CODE_CUSTOM).upstream, Route::Custom);
    for spec in builtin_agents() {
        if spec.id != CLAUDE_CODE_CUSTOM {
            assert_eq!(spec.upstream, Route::Anthropic, "{}", spec.id);
        }
    }
    assert_eq!(
        builtin_agents()[0].id,
        CLAUDE_CODE,
        "the default is the real one"
    );
}
