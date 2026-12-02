//! Making an environment: the one path, and the names it uses.
//!
//! An environment is created by a person — Start on an issue, or the
//! backlog's New environment — or by the coordinator — `issue_start`, or
//! `environment_create` — and all four come through here. One started for
//! an issue takes the issue's id; one made without an issue takes a fresh
//! `e-` id ([`fresh_id`]). What every path must agree on is that the clone
//! never runs on the GTK thread.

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

/// An id for an environment made without an issue: `e-` and a random
/// slug the registry does not already hold
/// (`EnvironmentRegistry::fresh_id`).
pub fn fresh_id(registry: &EnvironmentRegistry) -> anyhow::Result<EnvironmentId> {
    registry.fresh_id()
}

/// The environment an issue gets when it is started: the issue's own id,
/// which is a valid environment id by construction (`i-0007`).
pub fn for_issue(issue_id: &str) -> anyhow::Result<EnvironmentId> {
    EnvironmentId::parse(issue_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_issue_id_is_an_environment_id() {
        let env = for_issue("i-0007").unwrap();
        assert_eq!(env.as_str(), "i-0007");
        assert!(!env.is_primary());
    }
}
