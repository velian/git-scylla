//! Starting the filesystem watcher, and keeping its index current. See
//! `docs/README.md`.

use crate::state::{App, WatcherSlot};
use git_scylla_engine::{EngineHandle, Event};
use git_scylla_watch::{Invalidation, Watcher, DEBOUNCE};
use std::path::PathBuf;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

/// Watch these roots, replacing whatever was being watched. A failure is
/// logged, not surfaced: the grid still works, driven by Refresh.
pub async fn restart(app: &App, roots: &[PathBuf]) {
    // Held throughout, so no reindex can land between filling the new
    // watcher's index and putting the watcher in place.
    let mut slot = app.watcher.lock().await;

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Invalidation>(256);
    let watcher = match Watcher::start(roots, tx, DEBOUNCE) {
        Ok(w) => w,
        Err(e) => {
            tracing::warn!(%e, "could not watch the roots; the grid will need Refresh");
            *slot = None;
            reindex(&app.engine, None).await;
            return;
        }
    };

    let forwarding = app.engine.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(what) = rx.recv().await {
            if forwarding.invalidate(what).await.is_err() {
                return;
            }
        }
    });

    reindex(&app.engine, Some(&watcher)).await;
    // Dropping the previous watcher happens here, at the assignment, so there
    // is no window in which nothing is watched.
    *slot = Some(watcher);
}

/// Keep the watcher's index in step with the engine's working set.
/// Subscribed once, for the life of the application, since the watcher itself
/// may be replaced.
pub fn follow_working_set(engine: EngineHandle, watcher: WatcherSlot) {
    tauri::async_runtime::spawn(async move {
        let mut events = engine.subscribe();
        loop {
            let due = match events.recv().await {
                Ok(event) => moves_the_index(&event),
                // The missed event may have been one that mattered.
                Err(RecvError::Lagged(_)) => true,
                Err(RecvError::Closed) => return,
            };
            if !due {
                continue;
            }
            // A scan probes repositories in bursts. Whatever else has already
            // arrived is answered by the same reindex.
            loop {
                match events.try_recv() {
                    Ok(_) | Err(TryRecvError::Lagged(_)) => continue,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Closed) => return,
                }
            }
            let held = watcher.lock().await;
            reindex(&engine, held.as_ref()).await;
        }
    });
}

/// Can this event mean the index no longer matches the working set?
///
/// An unwatched snapshot is a repository the index does not hold yet:
/// found by a scan, or discovered after one, the engine probes it before the
/// watcher has heard of it.
fn moves_the_index(event: &Event) -> bool {
    match event {
        Event::ReposRemoved(_) => true,
        Event::ReposUpserted(snaps) => snaps.iter().any(|s| !s.watched),
        _ => false,
    }
}

/// Fill the index from what the engine holds right now, and tell the engine
/// that exactly the repositories it took are watched: those under a root the
/// watcher watches, not one left from earlier roots or served from the cache
/// under a root it does not. Called with the slot locked, so two reindexes
/// cannot cross and leave the engine trusting a repository the index has since
/// lost.
async fn reindex(engine: &EngineHandle, watcher: Option<&Watcher>) {
    let covered = match watcher {
        Some(w) => {
            let Ok(held) = engine.watched().await else { return };
            w.reindex(held)
        }
        None => Vec::new(),
    };
    let _ = engine.set_watched(covered).await;
}
