//! taste-ide's MCP server: the IDE as a tool surface for agents.
//!
//! This is what lets the chat-pane agent *supervise the IDE's devcontainer*:
//! see the pending-config-changes flag, read the failing build log, and
//! initiate the reload — the core loop the project exists for.
//!
//! Transport: newline-delimited JSON-RPC 2.0 (MCP's stdio framing) served on
//! a unix socket in `$XDG_RUNTIME_DIR`. Agents connect through the stdio
//! bridge (`taste-ide --mcp-bridge <socket>`), which the IDE registers in
//! every agent session's MCP server list. The protocol surface is small and
//! fixed, so it is implemented directly rather than through an SDK: both
//! revisions a client may speak, 2025-06-18 (an `initialize` handshake) and
//! 2026-07-28 (stateless, each request saying its version), and on the
//! second the tasks extension (`tasks.rs`).

mod exec;
mod lsp;
mod orchestration;
mod protocol;
mod readfilter;
mod server;
mod tasks;

pub use server::{
    guidance, guidance_without_memory, hhmm_utc, not_attached, socket_path, stdio_bridge, Detached,
    DetachedSink, GitFetchOutcome, GitFetcher, McpServer, GUIDANCE_REVISION,
};

/// What the chat pane needs from the tool table to decide whether a
/// permission question can be settled once and for all: whether a call
/// names one of ours, and whether the IDE may keep a standing yes about
/// it. Two functions rather than the module, because the rest of it is
/// this server's own business (see `protocol::effect`, which is the
/// judgement these two are derived from).
pub use protocol::{asks_nobody, is_ide_tool, may_stand, never_refused, reach, Reach};
