//! An HTTP proxy so agent processes never hold a usable Anthropic
//! credential.
//!
//! The IDE runs the proxy, holds the real credential, and hands each agent
//! spawn `ANTHROPIC_BASE_URL` (pointing here) plus `ANTHROPIC_AUTH_TOKEN`
//! (a per-environment placeholder this proxy issued). On the way out the
//! placeholder is stripped and the real credential header substituted.
//! Responses stream back chunk by chunk; SSE is the normal case, not an
//! exception.
//!
//! **Two doors, one proxy.** Loopback for agents that share the IDE's
//! network namespace, and [`Handle::serve_stream`] for agents relocated
//! into a devcontainer, whose namespace has no route to it — their requests
//! arrive as connections their environment's channel carried out of the
//! container. Same state behind both: a placeholder is valid on whichever
//! transport its spawn ends up using, and spend lands in one set of
//! counters however it arrived.
//!
//! **Two upstreams, chosen per request from the placeholder.** The API is
//! one; a custom, Anthropic-compatible endpoint the user configured is the other
//! ([`custom`]). A placeholder is minted for one or the other
//! ([`Handle::issue_placeholder_for`]) by the spawn that hands it to the
//! agent, so the choice is per chat — "Claude Code" and "Claude Code
//! (Custom)" are the same agent handed placeholders for different hosts,
//! and two chats in one environment can be on different hosts at once.
//! [`Route::Anthropic`] is the default and the custom endpoint is reached
//! only by a placeholder deliberately minted for it; the credential
//! follows the route, so neither key is ever sent to the other host.
//!
//! **One proxy per workspace, holding that workspace's credential.** The
//! IDE runs one process per folder and one proxy in it, so the credential
//! the substitution uses is the *project's*, read from a file keyed by the
//! checkout's root ([`credentials::credential_path`]) with no machine-wide
//! fallback anywhere. Authenticating one project does not authenticate
//! another, and an environment's clone needs no file of its own: the
//! clone's proxy is the workspace's proxy, and the clone only ever holds a
//! placeholder.
//!
//! Both of those variables are Anthropic's documented mechanism rather
//! than a trick played on the adapter: `ANTHROPIC_BASE_URL` is how you
//! "route requests through a custom API endpoint", and `ANTHROPIC_AUTH_TOKEN`
//! is documented for "routing through an LLM gateway or proxy that
//! authenticates with bearer tokens". The IDE is that gateway. What the
//! IDE holds is likewise a credential the user provisioned *to it* — see
//! [`credentials`], which deliberately reads no other program's storage.
//!
//! # Threat model
//!
//! **What this protects against.** The credential the IDE holds is valid
//! everywhere and long-lived — an API key, or a `claude setup-token` token
//! good for a year. Anything running beside the agent could walk off with
//! one: a prompt injection talking the agent into `cat`ing a file, a
//! compromised transitive dependency of the pinned adapter, repo-supplied
//! build code once the agent relocates into the devcontainer (ENVIRONMENTS
//! → Relocation). So the agent is never given one. The only secret on that
//! side of the line is a placeholder, bound to one environment, revocable
//! in isolation, worthless anywhere but this process's loopback port, and
//! gone when the IDE exits.
//!
//! **What this deliberately does not protect against.** It is not a wall
//! between the agent and the model. A placeholder still buys inference on
//! the user's account: an agent that wants to burn tokens, or to ask the
//! model something the user would not have asked, can. Attribution
//! (per-environment counters) and, later, limits are the answer to that —
//! not the header swap. Nor does the proxy separate the agent from the
//! code it writes; per CLAUDE.md those are one principal inside an
//! environment, and mediation is user experience, not a gate. The line
//! being defended here is narrow and real: **a credential that outlives
//! the session and works off this machine must not be readable by code
//! running beside the agent.**
//!
//! Bodies are never logged. The response stream is scanned for the
//! Messages API's `usage` counters — in memory, for attribution — and the
//! response *headers* for the account's rate-limit state, which is what
//! [`quota`] makes of them. The one thing read out of a body beyond the
//! usage counters is the API's own `error.message` on a quota refusal, so
//! the UI can say which window closed. Nothing else is inspected or
//! retained.

pub mod credentials;
pub mod custom;
pub mod models;
pub mod placeholders;
pub mod proxy;
pub mod quota;
pub mod sse;
pub mod wake;

pub use models::ModelListing;

pub use credentials::{
    credential_path, discover, store as store_credential, stored as stored_credential, Credential,
    CredentialFuture, CredentialKind, CredentialSource, FileCredentials, IdeCredentials, StaticKey,
    StoredCredential,
};
pub use custom::{
    custom_model_path, list_models as list_custom_models, store as store_custom_model,
    stored_key as stored_custom_key, CustomFacts, CustomUpstream, FileCustomUpstream,
    StoredCustomModel,
};
pub use proxy::{
    AccountProbe, AuthProxy, CustomProbe, Handle, ModelsListener, Producing, Route, Spend, Traffic,
    ANTHROPIC_UPSTREAM,
};
pub use taste_core::quota::QuotaSnapshot;
