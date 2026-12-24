//! Point an agent's Anthropic client at the IDE's auth proxy instead of
//! at the API — on by default, `TASTE_AUTH_PROXY=0` to opt out.
//!
//! Claude Code spawns get `ANTHROPIC_BASE_URL` (the proxy's loopback
//! port) and `ANTHROPIC_AUTH_TOKEN` (a placeholder the proxy issued).
//! Both head the pinned adapter's `PROVIDER_ROUTING_ENV_VARS`, so this is
//! the mechanism it already expects rather than a trick played on it.
//!
//! On by default since both preconditions were met live (2026-08-31): a
//! user-provisioned `claude setup-token` credential, and a real turn
//! whose tokens were counted by the proxy itself — the adapter routes
//! everything through the base URL. A missing credential now fails the
//! chat's first request with an error naming the provisioning step,
//! which is the honest failure: the fix is one command, and silently
//! bypassing the proxy would un-verify everything this module is for.
//!
//! Loopback reaches the agent in all three outside-confined topologies:
//! the agent container runs `--network=host`, bwrap shares the host netns,
//! and the self-hosting direct spawn is in the IDE's own container. A
//! **relocated** agent is the exception — its environment's devcontainer
//! has a network namespace of the repo's choosing — and the answer there
//! is the proxy's second door, `taste_authproxy::Handle::serve_stream`,
//! fed by connections that environment's channel carried out of the
//! container and turned back into a loopback endpoint in there by the
//! forwarder in `crate::relocate`.
//!
//! **Which upstream a spawn ends up on is the agent's.** The placeholder
//! minted below is bound to an environment AND to the upstream the agent
//! spec names (`AgentSpec::upstream`): "Claude Code" gets one for the API,
//! "Claude Code (Custom)" one for the endpoint configured for the project, and the proxy
//! reads the route off the placeholder per request. What the spawn carries
//! is otherwise identical — same adapter, same home, same two variables —
//! and no lost conversation.
//!
//! Sign-in deliberately does not go through here. The credential the proxy
//! substitutes is one the *user* provisioned to the IDE — an API key, or a
//! `claude setup-token` token — held in the IDE's own state
//! (`taste_authproxy::credentials`). `login_command` remains the agent's
//! own affair, and the IDE never reads what it writes.

use std::sync::{Arc, OnceLock};

use taste_authproxy::{AuthProxy, Handle, IdeCredentials, ANTHROPIC_UPSTREAM};

/// The custom upstream's vocabulary, re-exported for the app: `taste-app`
/// reaches the proxy through this module and depends on no other part of
/// `taste-authproxy`.
pub use taste_authproxy::{
    stored_custom_key, AccountProbe, CredentialKind, CustomFacts, CustomProbe, Producing, Route,
    StoredCredential, StoredCustomModel, Traffic,
};

use crate::registry::{AgentSpec, CLAUDE_CODE, CLAUDE_CODE_CUSTOM};

/// Agents whose client honours `ANTHROPIC_BASE_URL`: both Claude Codes,
/// which are one adapter handed placeholders for different hosts. Gemini
/// and Copilot each have their own auth and their own provider; a proxy
/// for them is separate machinery, and until it exists they keep their
/// credentials.
const PROXIED_AGENTS: &[&str] = &[CLAUDE_CODE, CLAUDE_CODE_CUSTOM];

/// Whether a relocated spawn of this agent needs the in-container
/// forwarder — i.e. whether [`spawn_env`] would give it a base URL that
/// only means something on the IDE's own loopback.
pub fn proxies(spec: &AgentSpec) -> bool {
    enabled() && PROXIED_AGENTS.contains(&spec.id.as_str()) && handle().is_some()
}

/// On by default since the live round-trip proved the pinned adapter
/// routes everything through the base URL with the real credential
/// injected and every token counted (2026-08-31: EndTurn, 713 in / 18
/// out through the proxy, zero unrecognized credentials).
/// `TASTE_AUTH_PROXY=0` opts out — the escape hatch for debugging the
/// proxy itself, not a supported mode.
fn enabled() -> bool {
    enabled_from(std::env::var("TASTE_AUTH_PROXY").ok().as_deref())
}

fn enabled_from(var: Option<&str>) -> bool {
    var != Some("0")
}

static PROXY: OnceLock<Option<Handle>> = OnceLock::new();

/// Start the workspace's proxy, once, on `rt`, for the project at
/// `workspace_root`.
///
/// One per process, which today is one per workspace. Credential discovery
/// runs a podman command and is therefore deferred inside the proxy to the
/// first request — the caller never waits on a process.
///
/// **The root is an argument because the credential is the project's.**
/// Everything this proxy reads off disk — the Anthropic credential, the
/// custom model, the account's model listing — is keyed by it
/// (`taste_authproxy::credentials`), and nothing falls back to a
/// machine-wide file, so authenticating one project never authenticates
/// another. One process per folder means the root is known once, here,
/// and nothing downstream carries it.
///
/// **The runtime is an argument because it has to be.** `AuthProxy::spawn`
/// needs a tokio runtime context, and almost everyone who wants the proxy
/// asks from the GTK main thread, which does not have one: a panel drawing
/// spend, the hosting probe, a chat composing a spawn. When starting was
/// something [`handle`] did lazily, whichever of those asked first decided
/// the answer for the whole process — a `OnceLock` caches the failure as
/// hard as it caches success, so one console tick at startup meant no proxy
/// until the app was restarted. Taking a `tokio::runtime::Handle` moves
/// that from a thing to remember to a thing to type: a caller without a
/// runtime cannot name one, and every other entry point can only *read*
/// what this started.
///
/// Idempotent, and returns the same handle every later call does.
pub fn start(
    rt: &tokio::runtime::Handle,
    workspace_root: &std::path::Path,
) -> Option<&'static Handle> {
    start_with(rt, workspace_root, true)
}

/// [`start`] with no port: the proxy is served only down the environment
/// channels' streams (`AuthProxy::spawn_streams_only`). The keeper's
/// (`taste_serve::keeper`), which starts no agent and so needs no base URL
/// (David, 2026-12-02: credentials stay with a client, reached only
/// through the channels).
pub fn start_streams_only(
    rt: &tokio::runtime::Handle,
    workspace_root: &std::path::Path,
) -> Option<&'static Handle> {
    start_with(rt, workspace_root, false)
}

fn start_with(
    rt: &tokio::runtime::Handle,
    workspace_root: &std::path::Path,
    port: bool,
) -> Option<&'static Handle> {
    PROXY
        .get_or_init(|| {
            // Off means off: nothing binds, and `serves` tells the channel
            // probe there is no door here rather than opening one.
            if !enabled() {
                tracing::info!("auth proxy is off (TASTE_AUTH_PROXY=0)");
                return None;
            }
            let upstream = std::env::var("TASTE_AUTH_PROXY_UPSTREAM")
                .unwrap_or_else(|_| ANTHROPIC_UPSTREAM.to_string());
            let upstream = match upstream.parse() {
                Ok(uri) => uri,
                Err(e) => {
                    tracing::error!("auth proxy upstream {upstream} is not a URI: {e}");
                    return None;
                }
            };
            let _guard = rt.enter();
            let credentials = Arc::new(IdeCredentials::new(workspace_root));
            let spawned = if port {
                AuthProxy::spawn(upstream, credentials)
            } else {
                AuthProxy::spawn_streams_only(upstream, credentials)
            };
            match spawned {
                Ok(handle) => {
                    if port {
                        tracing::info!("auth proxy listening on {}", handle.addr());
                    } else {
                        tracing::info!("auth proxy serving the channels' streams only");
                    }
                    // What the account can run, for the picker row below
                    // (`top_tier_picker_row`): the cache answers the first
                    // spawn, the API the ones after — and both land off
                    // this thread.
                    handle
                        .refresh_models(Some(taste_authproxy::models::cache_path(workspace_root)));
                    // The credential itself, read once now so the chat
                    // header can name the identity in force before any
                    // turn has happened. Off this thread, like the rest.
                    handle.warm_credentials();
                    // ...and the other upstream, if the user provisioned
                    // one. Installed here rather than in `AuthProxy::spawn`
                    // because "none" is the ordinary case and a proxy with
                    // one upstream is what most workspaces want. The warm
                    // read is so the first chat pane to build its model
                    // drop-down has a row to put in it; every read after
                    // that happens on the request path, where the file is
                    // re-read whenever it changes.
                    handle.set_custom_upstream(
                        taste_authproxy::custom::discover(workspace_root).map(std::sync::Arc::new),
                    );
                    handle.warm_custom_upstream();
                    // The placeholders it issues kept in this project's
                    // state, so an agent still running under its
                    // container's host when the next IDE comes spends,
                    // and is attached to, with the one it was started
                    // with (`taste_authproxy::placeholders`).
                    handle
                        .keep_placeholders(taste_authproxy::placeholders::path_for(workspace_root));
                    Some(handle)
                }
                Err(e) => {
                    // Not fatal: without the proxy the agent uses its own
                    // credential, which is exactly today's behaviour.
                    tracing::error!("auth proxy failed to start: {e}");
                    None
                }
            }
        })
        .as_ref()
}

/// The running proxy, if [`start`] brought one up.
///
/// A pure read — it never starts anything, which is what makes it safe to
/// call from the GTK main thread, and what keeps a main-thread caller from
/// deciding the process's answer. `None` here means "not started, or off",
/// and every caller already has an honest thing to do with that.
///
/// Public because the placeholder's whole point is attribution: whoever
/// renders per-environment spend reads it from here, and so does the live
/// routing test, whose assertion *is* that these counters moved.
pub fn handle() -> Option<&'static Handle> {
    PROXY.get().and_then(|proxy| proxy.as_ref())
}

/// Whether this process's proxy honours placeholder `token` — one it, or a
/// proxy before it for this project, issued and has not revoked
/// (`taste_authproxy::placeholders`). An agent started with a placeholder
/// the proxy does not know cannot spend, so it is not attached to.
pub fn honours(token: &str) -> bool {
    handle().is_some_and(|handle| handle.honours(token))
}

/// Give back placeholder `token`, minted for a spawn that attached to an
/// agent already running rather than starting one
/// (`taste_authproxy::Handle::withdraw_placeholder`).
pub fn withdraw(token: &str) {
    if let Some(handle) = handle() {
        handle.withdraw_placeholder(token);
    }
}

/// The custom model this project was provisioned with, if it was.
///
/// A pure read, safe from the GTK thread, and free of the server's key —
/// what comes back is a label, an endpoint, and a context window, which is
/// everything the settings row and the header need. `None` means no
/// custom model: a "Claude Code (Custom)" chat can still be opened, and
/// its settings row says what is missing, but its first request fails at
/// the proxy rather than reaching anything.
pub fn custom_model() -> Option<CustomFacts> {
    handle()?.custom_model()
}

/// Store the custom model the user configured, and make it what every
/// "Claude Code (Custom)" chat reaches from its next request on.
///
/// The write is project-scoped IDE state. Replacing the proxy's source with
/// one already holding the value makes the facts readable at once — no
/// restart of the IDE, the proxy, or any agent session; the placeholders
/// those sessions hold were minted for the custom upstream, whatever is
/// behind it.
pub async fn provision_custom_model(
    workspace_root: &std::path::Path,
    stored: StoredCustomModel,
) -> anyhow::Result<CustomFacts> {
    let (stored, facts) = taste_authproxy::store_custom_model(workspace_root, stored).await?;
    let source = Arc::new(taste_authproxy::FileCustomUpstream::provisioned(
        taste_authproxy::custom_model_path(workspace_root),
        &stored,
    )?);
    if let Some(handle) = handle() {
        handle.set_custom_upstream(Some(source));
    }
    Ok(facts)
}

/// What the settings shade's "Save and Test Connection" comes to for the
/// account: the identity's label, if the user named one, and what the
/// API said when asked with the saved credential — or why it could not
/// be asked. The save itself succeeding is the `Ok`; the test's outcome
/// is inside it, because a token that does not work is still stored, and
/// the row should say both.
pub struct CredentialVerdict {
    pub label: Option<String>,
    pub probe: anyhow::Result<AccountProbe>,
}

/// Store this project's Anthropic credential — the settings shade's Save
/// — and put it to work at once: the proxy reads the file (so the header
/// can name the identity), then asks the Models API with it. That read is
/// the connection test AND the listing every Claude Code picker follows
/// (`Handle::set_models_listener` → the panes respawn), so a passing test
/// is what puts the top tier in the pickers. Must run on a tokio runtime.
pub async fn provision_credential(
    workspace_root: &std::path::Path,
    stored: StoredCredential,
) -> anyhow::Result<CredentialVerdict> {
    let stored = taste_authproxy::store_credential(workspace_root, stored).await?;
    let Some(handle) = handle() else {
        return Ok(CredentialVerdict {
            label: stored.label,
            probe: Err(anyhow::anyhow!(
                "the auth proxy is off, so nothing here can be tested"
            )),
        });
    };
    handle.set_models_cache(Some(taste_authproxy::models::cache_path(workspace_root)));
    let probe = match handle.read_credentials().await {
        Ok(()) => handle.probe_account().await,
        Err(e) => Err(e),
    };
    Ok(CredentialVerdict {
        label: handle.credential_label().or(stored.label),
        probe,
    })
}

/// What this project's credential file holds, for the settings rows.
pub async fn stored_credential(workspace_root: &std::path::Path) -> Option<StoredCredential> {
    taste_authproxy::stored_credential(workspace_root).await
}

/// Speak to the custom endpoint once, the way an agent's turn would, and
/// say what answered (`Handle::probe_custom`). Must run on a tokio
/// runtime. Fails, naming the reason, when the proxy is off, nothing is
/// provisioned, or the server refuses or does not answer.
pub async fn test_custom_model() -> anyhow::Result<CustomProbe> {
    let handle = handle().ok_or_else(|| {
        anyhow::anyhow!(
            "the auth proxy is off (TASTE_AUTH_PROXY=0), so there is nothing to test through"
        )
    })?;
    handle.probe_custom().await
}

/// What the user calls the identity this project is provisioned with —
/// "work", "personal" — if they named it.
///
/// A pure read, safe from the GTK thread, and free of the token: what
/// comes back is the `label` off the project's credential file and
/// nothing derived from what is beside it. `None` covers three states
/// that look the same and should: an unlabelled credential, one from an
/// environment variable (which names no identity), and a file nothing has
/// read yet — though `start` warms it, so the last is a first-frame
/// affair at most.
pub fn credential_label() -> Option<String> {
    handle()?.credential_label()
}

/// Whether the proxy has looked for this project's credential and found
/// none usable: an agent behind it is unconfigured, whatever its session
/// says. False with no proxy, and before the first read. A pure read, for
/// the GTK thread.
pub fn credential_missing() -> bool {
    handle().and_then(Handle::credential_present) == Some(false)
}

/// The id of the picker row a spawn would add right now — the account's
/// top tier as the proxy last read it (`top_tier_picker_row`), or `None`
/// for no row. A pane records this at its spawn and compares it when the
/// proxy says the listing changed: a difference is a picker missing a
/// model the account has, and a respawn is what puts the row in.
///
/// A pure read, for the GTK thread.
pub fn top_tier_model_id() -> Option<String> {
    handle()?.top_tier_model().map(|model| model.id)
}

/// Be told, off the GTK thread, when that row changes — the listing read
/// for the first time after the project was provisioned, or read again
/// for another account. What arrives is the new row's id, or `None` for
/// no row. Nothing without a running proxy.
pub fn set_models_listener(listener: impl Fn(Option<String>) + Send + Sync + 'static) {
    if let Some(handle) = handle() {
        handle.set_models_listener(std::sync::Arc::new(move |model| {
            listener(model.map(|model| model.id))
        }));
    }
}

/// Environment to add to one agent spawn. Empty unless the proxy is turned
/// on, running, and fronting a provider this agent speaks.
///
/// `environment` is the id of the environment this chat is bound to. The
/// placeholder is minted against it, which is what makes the spend counters
/// and `revoke` per environment rather than per process — and against the
/// upstream the agent spec names, which is what makes "Claude Code
/// (Custom)" spend on the endpoint configured for the project and nothing else.
///
/// The `ANTHROPIC_BASE_URL` here is the IDE's own loopback address, and it
/// is correct for every topology but one: a relocated agent's container may
/// have its own network namespace, where that address means nothing. The
/// in-container forwarder overwrites it with a port it is actually
/// listening on — see `crate::relocate`.
///
/// `workspace_root` is here only for the case this call is the one that
/// starts the proxy (below): whose credential it would hold is not a
/// question a spawn may leave open. A proxy already started ignores it,
/// because the first start decides the process's answer.
pub fn spawn_env(
    spec: &AgentSpec,
    environment: &str,
    workspace_root: &std::path::Path,
) -> Vec<(String, String)> {
    if !enabled() || !PROXIED_AGENTS.contains(&spec.id.as_str()) {
        return Vec::new();
    }
    // A spawn is the one caller that can start the proxy as well as read
    // it: `AgentClient::spawn` runs under the runtime (the app enters it,
    // and a library user is already inside one), so the handle is there for
    // the asking. Nothing is started from a thread without one — that is
    // the whole point of `start` taking the runtime — so a proxy-less
    // process here just spawns the agent without a base URL, exactly as an
    // opted-out one does.
    let handle = match handle() {
        Some(handle) => handle,
        None => match tokio::runtime::Handle::try_current() {
            Ok(rt) => match start(&rt, workspace_root) {
                Some(handle) => handle,
                None => return Vec::new(),
            },
            Err(_) => {
                tracing::warn!("auth proxy was never started; this agent keeps its own credential");
                return Vec::new();
            }
        },
    };
    let mut env = vec![
        ("ANTHROPIC_BASE_URL".to_string(), handle.base_url()),
        (
            "ANTHROPIC_AUTH_TOKEN".to_string(),
            handle.issue_placeholder_for(environment, spec.upstream),
        ),
    ];
    // The account's top tier is the account's, so it is no row on the
    // custom endpoint; there, the model the settings name is every model
    // Claude Code asks for.
    if spec.is_custom() {
        if let Some(model) = handle
            .custom_model_for_spawn()
            .and_then(|facts| facts.model)
        {
            env.extend(custom_model_env(&model));
        }
    } else {
        env.extend(top_tier_picker_row(handle.top_tier_model().as_ref()));
    }
    env
}

/// The custom endpoint's model as every name Claude Code sends, through
/// its documented model variables: the main loop, each alias tier (the
/// background calls go to the small one), and subagents. A server that
/// loaded one model serves it whatever the name; a hosted provider routes
/// by it and refuses a Claude name it does not serve.
fn custom_model_env(model: &str) -> Vec<(String, String)> {
    [
        "ANTHROPIC_MODEL",
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_SMALL_FAST_MODEL",
        "CLAUDE_CODE_SUBAGENT_MODEL",
    ]
    .into_iter()
    .map(|name| (name.to_string(), model.to_string()))
    .collect()
}

/// The models the custom endpoint lists, for the settings form's chooser,
/// asked with what the form holds — and with the key on file when the
/// form's is blank, as a save would keep it. Must run on a tokio runtime.
pub async fn list_custom_models(
    workspace_root: &std::path::Path,
    mut stored: StoredCustomModel,
) -> anyhow::Result<Vec<String>> {
    if stored.token.trim().is_empty() {
        stored.token = taste_authproxy::stored_custom_key(workspace_root)
            .await
            .ok_or_else(|| anyhow::anyhow!("enter the endpoint's key to list its models"))?;
    }
    taste_authproxy::list_custom_models(&stored).await
}

/// The one picker row the proxy costs the agent, given back.
///
/// Claude Code's `/model` list is the built-in aliases plus what the server
/// reports for the ACCOUNT — and a subscription's Fable row is reported
/// only to a Claude Code that holds the account's login. Behind the proxy
/// it holds a placeholder, so it never asks, and its picker — which is the
/// adapter's `model` option, which is the pane's slider — stops at Opus for
/// an account that has Fable. The cache of a login-era agent home shows the
/// row that was lost: `claude-fable-5[1m]`, "Fable".
///
/// Claude Code documents a way to add one picker entry from the
/// environment, without replacing the built-in aliases and without
/// validating the id ("any string your API endpoint accepts"). That is the
/// row. WHICH model is the proxy's to know, not the IDE's to remember: it
/// holds the credential, and the documented Models API lists what that
/// credential can run — so the row is the newest model above Opus the
/// account has (`taste_authproxy::models::top_tier`), spelled as the API
/// spells it, with the `[1m]` hint Claude Code uses when the window is a
/// million tokens. No listing yet (first launch, before the cache exists)
/// or nothing above Opus in it means no row — Claude Code's own picker is
/// complete for that account. Only the capability list is the IDE's word:
/// the whole tier takes effort levels and adaptive thinking.
fn top_tier_picker_row(model: Option<&taste_authproxy::ModelListing>) -> Vec<(String, String)> {
    let Some(model) = model else {
        return Vec::new();
    };
    let value = if model.has_1m_context() {
        format!("{}[1m]", model.id)
    } else {
        model.id.clone()
    };
    // The slider's tick reads "Fable" beside "Opus", not "Claude Fable 5.1";
    // the long name goes where the picker shows descriptions.
    let name = ["Mythos", "Fable"]
        .into_iter()
        .find(|family| {
            model.display_name.contains(family) || model.id.contains(&family.to_lowercase())
        })
        .map(str::to_string)
        .unwrap_or_else(|| model.display_name.clone());
    let display = if model.display_name.is_empty() {
        model.id.clone()
    } else {
        model.display_name.clone()
    };
    let description = if model.has_1m_context() {
        format!("{display} · 1M context · the most capable model this account can run")
    } else {
        format!("{display} · the most capable model this account can run")
    };
    vec![
        ("ANTHROPIC_CUSTOM_MODEL_OPTION".to_string(), value),
        ("ANTHROPIC_CUSTOM_MODEL_OPTION_NAME".to_string(), name),
        (
            "ANTHROPIC_CUSTOM_MODEL_OPTION_DESCRIPTION".to_string(),
            description,
        ),
        (
            "ANTHROPIC_CUSTOM_MODEL_OPTION_SUPPORTED_CAPABILITIES".to_string(),
            "effort,xhigh_effort,max_effort,thinking,adaptive_thinking,interleaved_thinking"
                .to_string(),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::builtin_agents;

    /// The row rides on Claude Code's documented picker variables, by their
    /// exact names, and spells the model the API's way plus the hint the
    /// pane's slider reads the window off (`model_rank` finds the family in
    /// the value, so a full id ranks above Opus like the alias would).
    #[test]
    fn the_custom_model_is_every_name_claude_code_sends() {
        let env = custom_model_env("accounts/fireworks/models/glm-5p3");
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert!(names.contains(&"ANTHROPIC_MODEL"));
        assert!(names.contains(&"ANTHROPIC_DEFAULT_HAIKU_MODEL"));
        assert!(env
            .iter()
            .all(|(_, v)| v == "accounts/fireworks/models/glm-5p3"));
    }

    #[test]
    fn the_top_tier_row_is_claude_codes_own_custom_option() {
        let fable = taste_authproxy::ModelListing {
            id: "claude-fable-5-1".into(),
            display_name: "Claude Fable 5.1".into(),
            created_at: "2026-08-25T00:00:00Z".into(),
            max_input_tokens: Some(1_000_000),
        };
        let row = top_tier_picker_row(Some(&fable));
        let keys: Vec<&str> = row.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            [
                "ANTHROPIC_CUSTOM_MODEL_OPTION",
                "ANTHROPIC_CUSTOM_MODEL_OPTION_NAME",
                "ANTHROPIC_CUSTOM_MODEL_OPTION_DESCRIPTION",
                "ANTHROPIC_CUSTOM_MODEL_OPTION_SUPPORTED_CAPABILITIES",
            ]
        );
        assert_eq!(row[0].1, "claude-fable-5-1[1m]");
        // A tick-sized name beside "Opus"; the long one in the description.
        assert_eq!(row[1].1, "Fable");
        assert!(row[2].1.starts_with("Claude Fable 5.1 · 1M context"));
        assert!(row[3].1.split(',').any(|c| c == "effort"));
        // Nothing known, nothing added: Claude Code's own picker stands.
        assert!(top_tier_picker_row(None).is_empty());
    }

    #[test]
    fn the_proxy_defaults_on_and_zero_refuses() {
        assert!(enabled_from(None));
        assert!(enabled_from(Some("1")));
        assert!(!enabled_from(Some("0")));
    }

    #[test]
    fn non_anthropic_agents_are_never_proxied() {
        // Whatever the gate says, only the agents whose provider the proxy
        // fronts get their env rewritten — and only they need the
        // in-container forwarder when they relocate. Both Claude Codes are
        // in that set: the custom one reaches its server through the
        // proxy and nothing else, so a build that dropped it from the list
        // would spawn it against the API with the agent's own credential.
        assert!(PROXIED_AGENTS.contains(&CLAUDE_CODE));
        assert!(PROXIED_AGENTS.contains(&CLAUDE_CODE_CUSTOM));
        let root = std::path::Path::new("/work/project");
        for spec in builtin_agents() {
            if !PROXIED_AGENTS.contains(&spec.id.as_str()) {
                assert!(spawn_env(&spec, "primary", root).is_empty(), "{}", spec.id);
                assert!(!proxies(&spec), "{}", spec.id);
            }
        }
    }

    /// The regression this module shipped with: a reader on a thread with
    /// no runtime used to *attempt* the start, fail, and cache the failure
    /// in the `OnceLock` — after which the process had no proxy at all. The
    /// only starter now takes a runtime handle, so a reader cannot decide
    /// anything, and `handle()` before a start is simply "not yet".
    ///
    /// This is the whole PROXY static, so it is deliberately the only test
    /// in here that touches it.
    #[test]
    fn a_reader_never_starts_the_proxy() {
        assert!(
            handle().is_none(),
            "nothing has started the proxy, so reading it must not either"
        );
        // Leaked on purpose: the proxy's task outlives this scope the same
        // way the app's does, and a handle to a dropped runtime would be a
        // worse thing to leave in a static than a live one.
        let rt = Box::leak(Box::new(tokio::runtime::Runtime::new().unwrap()));
        let started = start(rt.handle(), std::path::Path::new("/work/project")).map(|h| h.addr());
        assert_eq!(
            handle().map(|h| h.addr()),
            started,
            "the reader sees exactly what the starter started"
        );
        if enabled() {
            assert!(
                started.is_some(),
                "the gate is on, so the proxy should be up"
            );
        }
    }

    #[test]
    fn only_the_anthropic_agent_is_proxied() {
        assert!(PROXIED_AGENTS.contains(&"claude-code"));
        assert!(!PROXIED_AGENTS.contains(&"gemini"));
        assert!(!PROXIED_AGENTS.contains(&"copilot"));
    }
}
