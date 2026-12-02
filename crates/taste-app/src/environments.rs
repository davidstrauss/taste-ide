//! Making an environment: the one path, and the names it uses.
//!
//! An environment is created by a person — the Environments panel's New
//! environment — or by the coordinator's `environment_create`, and both
//! come through here, under a fresh `e-` id ([`fresh_id`]). Environments
//! made for issues, before the issue system was dropped, keep the issue's
//! `i-` id. What every path must agree on is that the clone never runs on
//! the GTK thread.

use std::sync::Arc;

use gtk::glib;
use taste_core::environment::EnvironmentId;
use taste_devcontainer::EnvironmentRegistry;

pub fn create(
    registry: Arc<EnvironmentRegistry>,
    id: EnvironmentId,
    host: taste_core::environment::Host,
    then: Box<dyn FnOnce(Result<EnvironmentId, String>)>,
) {
    glib::spawn_future_local(async move {
        let for_worker = id.clone();
        // Never on the GTK thread: this is a git clone, and for the cloud
        // a host made or started.
        let handle = crate::runtime::runtime()
            .spawn_blocking(move || registry.create_on(for_worker, host).map(|_| ()));
        match handle.await {
            Ok(Ok(())) => then(Ok(id)),
            Ok(Err(e)) => then(Err(format!("{e:#}"))),
            Err(e) => then(Err(format!("the clone task did not finish: {e}"))),
        }
    });
}

/// An id for a new environment: `e-` and a random slug the registry does
/// not already hold (`EnvironmentRegistry::fresh_id`).
pub fn fresh_id(registry: &EnvironmentRegistry) -> anyhow::Result<EnvironmentId> {
    registry.fresh_id()
}
