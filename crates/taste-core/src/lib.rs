//! Shared state and events for taste-ide.
//!
//! Everything here is UI-free. The GTK layer (`taste-app`) subscribes to the
//! [`EventBus`] and renders; tokio-side services publish to it. No GTK object
//! ever crosses this boundary.

pub mod activity;
pub mod agent_host;
pub mod agent_runtime;
pub mod agentedit;
pub mod anchor;
pub mod app_log;
pub mod busy;
pub mod calls;
pub mod capped;
pub mod chatarchive;
pub mod configprint;
pub mod conventions;
pub mod discovery;
pub mod environment;
pub mod eta;
pub mod event;
pub mod exec;
pub mod files;
pub mod git_log;
pub mod ide_state;
pub mod imageless;
pub mod instance;
pub mod kernel_task;
pub mod logfile;
pub mod mcp;
pub mod memory;
pub mod models;
pub mod network;
pub mod nudge;
pub mod oom;
pub mod orchestration;
pub mod passkeys;
pub mod podman;
pub mod policy;
pub mod power;
pub mod presenting;
pub mod program;
pub mod queued;
pub mod quota;
pub mod redraw;
pub mod search;
pub mod shells;
pub mod standing;
pub mod state;
pub mod tasks;
pub mod templates;
pub mod textfile;
pub mod ui_probe;
pub mod watcher;
pub mod workspace;

pub use activity::Activity;
pub use capped::CappedOutput;
pub use environment::{Checkout, EnvironmentId};
pub use event::{
    ControllerButton, Event, EventBus, FolderSync, GuestImageFetch, GuestImagePhase,
    MigrationAudience, Reply, RoomHolder, RoomVm, StartupStage, SyncFile,
};
pub use exec::{CommandSpec, ConfigAuthority, ExecContext};
pub use files::Files;
pub use podman::PodmanTarget;
pub use quota::QuotaSnapshot;
pub use shells::{ShellEntry, ShellId, ShellKind, ShellRoster, ShellSink, ShellState, ShellUpdate};
pub use standing::{StandingAnswer, StandingAnswers, StandingRecord};
pub use workspace::Workspace;
