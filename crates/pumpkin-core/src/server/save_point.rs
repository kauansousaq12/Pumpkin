//! Save point: the dirty chunks of every dimension are copied while the world is stopped, then
//! written and synced. A marker with the point number goes to the world folder only after that,
//! so a plugin can tell which of its own records match what is on disk.

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::error;

use crate::{
    plugin::api::events::server::{
        save_point_finished::SavePointFinishedEvent, save_point_started::SavePointStartedEvent,
    },
    server::Server,
};

const MARKER: &str = "pumpkin_save_point";
/// Requests closer to the previous point than this wait and share the next one.
const MIN_INTERVAL: Duration = Duration::from_secs(5);

struct State {
    requested: bool,
    /// Number the next point will have. Only grows while the server runs.
    next: u64,
    /// Number and nonce of the marker on disk.
    written: (u64, u64),
    writing: bool,
    last_start: Option<Instant>,
}

pub struct SavePoints {
    folder: PathBuf,
    state: Mutex<State>,
    written_changed: Notify,
    /// Held for writing while a point copies the world.
    world_gate: tokio::sync::RwLock<()>,
    /// Cancelled by the ticker when it exits.
    pub(crate) ticker_stopped: CancellationToken,
}

struct Point {
    number: u64,
    nonce: u64,
    worlds: Vec<(
        Arc<crate::world::World>,
        Vec<pumpkin_util::math::vector2::Vector2<i32>>,
    )>,
    error: Option<String>,
}

fn read_marker(folder: &Path) -> (u64, u64) {
    let Ok(text) = std::fs::read_to_string(folder.join(MARKER)) else {
        return (0, 0);
    };
    let mut parts = text.split_whitespace().map(str::parse);
    match (parts.next(), parts.next()) {
        (Some(Ok(number)), Some(Ok(nonce))) => (number, nonce),
        _ => (0, 0),
    }
}

fn write_marker(folder: &Path, number: u64, nonce: u64) -> std::io::Result<()> {
    let temporary = folder.join(format!("{MARKER}.tmp"));
    let mut file = std::fs::File::create(&temporary)?;
    writeln!(file, "{number} {nonce}")?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(temporary, folder.join(MARKER))?;
    // Windows cannot open a directory to sync it; the rename is journaled there.
    #[cfg(unix)]
    std::fs::File::open(folder)?.sync_all()?;
    Ok(())
}

impl SavePoints {
    #[must_use]
    pub fn new(folder: PathBuf) -> Self {
        let written = read_marker(&folder);
        Self {
            folder,
            state: Mutex::new(State {
                requested: false,
                next: written.0 + 1,
                written,
                writing: false,
                last_start: None,
            }),
            written_changed: Notify::new(),
            world_gate: tokio::sync::RwLock::new(()),
            ticker_stopped: CancellationToken::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Waits for a copy in progress. Work that changes the world outside the tick holds this
    /// while it runs, so it cannot fall in the middle of a point.
    pub async fn between_points(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.world_gate.read().await
    }

    /// Asks for a point and returns its number.
    pub fn request(&self) -> u64 {
        let mut state = self.state();
        state.requested = true;
        state.next
    }

    /// Number and nonce of the last point that is on disk, `(0, 0)` before the first.
    pub fn last(&self) -> (u64, u64) {
        self.state().written
    }

    /// Whether the ticker must run a point now.
    pub fn is_due(&self) -> bool {
        let state = self.state();
        state.requested
            && !state.writing
            && state
                .last_start
                .is_none_or(|start| start.elapsed() >= MIN_INTERVAL)
    }

    /// Copies the world and leaves the writing to a task. Nothing may tick the world until
    /// this returns.
    pub async fn run(server: &Arc<Server>) {
        let point = Self::copy(server).await;
        let writer = server.clone();
        server.spawn_task(async move { Self::write(&writer, point).await });
    }

    /// The last point, on shutdown: waits for the ticker to stop and for a point still being
    /// written, then copies and writes.
    pub async fn run_last(server: &Arc<Server>) {
        server.save_points.ticker_stopped.cancelled().await;
        loop {
            let notified = server.save_points.written_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !server.save_points.state().writing {
                break;
            }
            notified.await;
        }
        let point = Self::copy(server).await;
        Self::write(server, point).await;
    }

    async fn copy(server: &Arc<Server>) -> Point {
        let number = {
            let mut state = server.save_points.state();
            state.requested = false;
            state.writing = true;
            state.last_start = Some(Instant::now());
            state.next += 1;
            state.next - 1
        };
        let _stopped = server.save_points.world_gate.write().await;
        // Tells a failed point from a later one that reuses its number after a restart.
        let nonce = rand::random();
        server
            .plugin_manager
            .fire(server, SavePointStartedEvent::new(number, nonce))
            .await;
        let mut point = Point {
            number,
            nonce,
            worlds: Vec::new(),
            error: None,
        };
        for world in server.worlds.load().iter() {
            match world.copy_for_save_point().await {
                Ok(in_flight) => point.worlds.push((world.clone(), in_flight)),
                Err(err) => point.error = Some(err),
            }
        }
        point
    }

    async fn write(server: &Arc<Server>, point: Point) {
        let Point {
            number,
            nonce,
            worlds,
            mut error,
        } = point;
        for (world, in_flight) in worlds {
            if let Err(err) = world.level.commit_save_point(in_flight).await {
                error = Some(err.to_string());
            }
        }
        // The scoreboard is not part of the point; it is saved with it, as with autosave before.
        let overworld =
            server.get_world_from_dimension(&pumpkin_data::dimension::Dimension::OVERWORLD);
        if let Ok(Err(err)) = tokio::task::spawn_blocking(move || overworld.save_scoreboard()).await
        {
            error!("Failed to save scoreboard: {err}");
        }
        if error.is_none() {
            let folder = server.save_points.folder.clone();
            error = match tokio::task::spawn_blocking(move || write_marker(&folder, number, nonce))
                .await
            {
                Ok(Ok(())) => None,
                Ok(Err(err)) => Some(err.to_string()),
                Err(err) => Some(err.to_string()),
            };
        }
        if let Some(err) = &error {
            error!("Save point {number} failed: {err}");
        } else {
            server.save_points.state().written = (number, nonce);
        }
        server
            .plugin_manager
            .fire(server, SavePointFinishedEvent::new(number, nonce, error))
            .await;
        server.save_points.state().writing = false;
        server.save_points.written_changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marker_survives_a_restart_and_numbers_only_grow() {
        let folder = tempfile::tempdir().unwrap();
        let points = SavePoints::new(folder.path().to_path_buf());
        assert_eq!(points.last(), (0, 0));
        assert_eq!(points.request(), 1);
        write_marker(folder.path(), 7, 99).unwrap();
        let points = SavePoints::new(folder.path().to_path_buf());
        assert_eq!(points.last(), (7, 99));
        assert_eq!(points.request(), 8);
    }
}
