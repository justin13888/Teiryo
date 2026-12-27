//! Daemon internals, exposed as a library so integration tests can drive the
//! server without exec'ing the binary. `main.rs` is a thin wrapper.

pub mod account;
pub mod bridge;
pub mod config;
pub mod paths;
pub mod scheduler;
pub mod server;
pub mod state;
pub mod watch;

use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use teiryo_core::{ProviderAdapter, Storage};
use tokio::net::UnixListener;

pub use config::Config;
pub use state::Daemon;

/// How long stopping waits for what may not be cut off. A little over what one
/// request may take, and under what everything that stops a daemon gives it
/// before killing it: 35 s in `replace_daemon`, `scripts/install.sh` and
/// `mise run uninstall`, 45 s in the systemd unit.
const SETTLE_LIMIT: Duration = Duration::from_secs(32);

/// Let every adapter finish what must not be cut off, within a limit.
pub async fn settle(adapters: &[Rc<dyn ProviderAdapter>]) {
    let all = async {
        for adapter in adapters {
            adapter.settle().await;
        }
    };
    if tokio::time::timeout(SETTLE_LIMIT, all).await.is_err() {
        tracing::warn!("stopping although a login may be being renewed");
    }
}

/// Run the daemon: load config, discover accounts, spawn pollers, watch
/// `config.toml`, and serve the socket until a `Shutdown` request or an
/// external `daemon.shutdown_tx.send(true)`.
///
/// Must be awaited inside a `tokio::task::LocalSet` on a `current_thread`
/// runtime — poll tasks and connection handlers use `spawn_local`.
pub async fn run(
    listener: UnixListener,
    storage: Storage,
    adapters: Vec<Rc<dyn ProviderAdapter>>,
    config_path: PathBuf,
) -> Daemon {
    let known: Vec<_> = adapters.iter().map(|a| a.id()).collect();
    let daemon = Daemon::new(storage, config_path.clone(), known);
    let applied = watch::load_initial(&daemon, &config_path);

    for adapter in adapters {
        let provider = adapter.id();
        // Discovery runs even for a provider disabled in config: it is a local
        // credential read, and skipping it would leave the provider with no
        // accounts and no poll task, so enabling it later could not take
        // effect without a daemon restart. Polling — not discovery — is what
        // `enabled` gates, in the poll task itself.
        if !daemon.state.borrow().config.provider_enabled(&provider) {
            tracing::info!(provider, "provider disabled in config; not polling");
        }
        let found = adapter.discover_accounts().await;
        scheduler::reconcile(&daemon, &adapter, found);
        // Accounts added or removed later must be picked up too.
        scheduler::spawn_rediscovery(&daemon, adapter);
    }

    tokio::task::spawn_local(watch::watch_config(daemon.clone(), config_path, applied));
    server::serve(listener, daemon.clone()).await;
    daemon
}
