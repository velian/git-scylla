//! What the app owns for its lifetime.

use crate::config::Config;
use git_scylla_engine::{Engine, EngineHandle};
use git_scylla_watch::Watcher;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// Where the watcher lives. Shared, so a background task can refill its index.
///
/// A `tokio` mutex, unlike `config`: refilling the index holds it across
/// asking the engine, so that what the index holds and what the engine is
/// told is watched are always the same list.
pub type WatcherSlot = Arc<tokio::sync::Mutex<Option<Watcher>>>;

/// Managed state: a handle to the one engine, and the persisted configuration.
pub struct App {
    pub engine: EngineHandle,
    /// A `std::sync::Mutex`: nothing is held across an `.await`.
    pub config: Mutex<Config>,
    /// `None` until the first scan; replaced wholesale on every `start_scan`,
    /// since `notify` has no cheap "watch this set instead".
    pub watcher: WatcherSlot,
    /// The engine itself, which only `shut_down` uses. Dropping it does not
    /// stop the actor, and the app never drops it anyway: Tauri ends the
    /// process without dropping managed state. `None` once shut down.
    owner: Mutex<Option<Engine>>,
}

impl App {
    /// The persisted configuration.
    pub fn config(&self) -> MutexGuard<'_, Config> {
        self.config.lock().expect("config poisoned")
    }

    pub fn new(engine: Engine, config: Config) -> Self {
        Self {
            engine: engine.handle(),
            config: Mutex::new(config),
            watcher: Arc::new(tokio::sync::Mutex::new(None)),
            owner: Mutex::new(Some(engine)),
        }
    }

    /// Stop the engine for good: cancel every job, so that no `git` outlives
    /// the app, and every scan, so that a long walk does not hold the quit,
    /// and write the startup cache. A second call does nothing.
    ///
    /// Waits at most `limit`. Cancelling is bounded already, since a process
    /// group that ignores `SIGTERM` is sent `SIGKILL`, but the engine also
    /// waits for things nothing can cancel — a cleanup step, a probe, a walk
    /// stuck in one read of a slow disk — and none of those is worth holding a
    /// quit for. The
    /// cache is written before the wait starts, so giving up loses only what
    /// the cancelled jobs would have changed.
    pub async fn shut_down(&self, limit: Duration) {
        let Some(engine) = self.owner.lock().expect("engine poisoned").take() else { return };
        if tokio::time::timeout(limit, engine.cancel_and_shutdown()).await.is_err() {
            tracing::warn!(?limit, "the engine did not stop in time; quitting anyway");
        }
    }
}
