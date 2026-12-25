//! Save points, the moments when the world on disk changes.
//!
//! The dirty chunks of every dimension are copied while the world is stopped, then written
//! and synced. A marker with the point number goes to the world folder only after that, so a
//! plugin can tell which of its own records match what is on disk. Between points, unloaded
//! chunks wait in memory.
//!
//! Outside the tick, console and RCON commands and player leaves wait for the copy. A plugin
//! task only waits before it starts: what it does after its first `await` is not held, so a
//! plugin must not move items between the world and a player outside the tick. A crash in the
//! middle of a write can still leave part of a point on disk.

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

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
    worlds: Vec<Arc<crate::world::World>>,
    error: Option<String>,
    /// `level.dat` as it was at the copy, so the world age never falls behind the chunks.
    level: pumpkin_world::world_info::LevelData,
}

/// Writes `level.dat` and syncs it.
fn write_level(
    server: &Server,
    level: &pumpkin_world::world_info::LevelData,
) -> Result<(), String> {
    server
        .write_world_info(level)
        .map_err(|err| err.to_string())?;
    let path = server.basic_config.get_world_path().join("level.dat");
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.sync_all())
        .map_err(|err| err.to_string())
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
        let started = Instant::now();
        server
            .plugin_manager
            .fire(server, SavePointStartedEvent::new(number, nonce))
            .await;
        let handlers = started.elapsed();
        let mut entities = Duration::ZERO;
        let (mut terrain_chunks, mut entity_chunks) = (0, 0);
        let mut point = Point {
            number,
            nonce,
            worlds: Vec::new(),
            error: None,
            level: server.world_info_snapshot(),
        };
        for world in server.worlds.load().iter() {
            match world.copy_for_save_point().await {
                Ok((terrain, chunks, took)) => {
                    terrain_chunks += terrain;
                    entity_chunks += chunks;
                    entities += took;
                    point.worlds.push(world.clone());
                }
                Err(err) => point.error = Some(err),
            }
        }
        let pause = started.elapsed();
        info!(
            "Save point {number}: paused {pause:?} (handlers {handlers:?}, entities {entities:?}, \
             chunk copy {:?}), {terrain_chunks} block chunks, {entity_chunks} entity chunks",
            pause.saturating_sub(handlers + entities)
        );
        point
    }

    async fn write(server: &Arc<Server>, point: Point) {
        let started = Instant::now();
        let Point {
            number,
            nonce,
            worlds,
            mut error,
            level,
        } = point;
        for world in worlds {
            if let Err(err) = world.level.commit_save_point().await {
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
            let writer = server.clone();
            error = match tokio::task::spawn_blocking(move || write_level(&writer, &level)).await {
                Ok(result) => result.err(),
                Err(err) => Some(err.to_string()),
            };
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
            info!("Save point {number} on disk after {:?}", started.elapsed());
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
    use std::sync::atomic::Ordering;
    use crate::{
        entity::ai::test_support,
        plugin::{BoxFuture, EventPriority, EventRwHandler},
    };
    use pumpkin_nbt::tag::NbtTag;
    use pumpkin_util::math::vector2::Vector2;
    use pumpkin_world::chunk::ChunkData;

    const CHILD: &str = "PUMPKIN_SAVE_POINT_CHILD";
    const CHUNK: Vector2<i32> = Vector2::new(0, 0);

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

    fn note(chunk: &ChunkData, value: &str) {
        chunk.set_custom_data("test", "note", NbtTag::String(value.into()));
    }

    fn loaded_chunk(server: &Arc<Server>) -> Arc<ChunkData> {
        let world = server.worlds.load()[0].clone();
        let chunk = ChunkData::empty_sync(CHUNK.x, CHUNK.y);
        world.level.loaded_chunks.insert(CHUNK, chunk.clone());
        chunk
    }

    /// What unloading does with a dirty chunk, plus the periodic region flush. A later
    /// load has to see the chunk as it left.
    async fn unload(server: &Arc<Server>, chunk: Arc<ChunkData>) {
        let level = server.worlds.load()[0].level.clone();
        level.loaded_chunks.remove(&CHUNK);
        let left = chunk.get_custom_data("test", "note");
        level.write_chunks(vec![(CHUNK, chunk)]).await;
        level.flush_due_regions().await;
        level.flush_all_regions().await;
        let loaded = level
            .get_or_fetch_chunk(CHUNK, |chunk| chunk.get_custom_data("test", "note"))
            .await;
        assert_eq!(loaded, left);
    }

    /// Saves "one", then dies before, during or after the point that carries "two".
    async fn die_at(stage: &str, folder: &Path) {
        let server = test_support::server_at(folder).await.unwrap();
        let chunk = loaded_chunk(&server);
        note(&chunk, "one");
        let point = SavePoints::copy(&server).await;
        SavePoints::write(&server, point).await;
        note(&chunk, "two");
        if stage == "unload" {
            unload(&server, chunk.clone()).await;
        }
        if stage == "before" || stage == "unload" {
            std::process::abort();
        }
        let point = SavePoints::copy(&server).await;
        if stage == "during" {
            std::process::abort();
        }
        note(&chunk, "three");
        // Unloaded after the copy: it waits for the next point.
        unload(&server, chunk).await;
        SavePoints::write(&server, point).await;
        std::process::abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn killing_the_process_keeps_the_last_whole_point() {
        if let Ok(spec) = std::env::var(CHILD) {
            let (stage, path) = spec.split_once(' ').unwrap();
            // The parent owns the folder.
            die_at(stage, Path::new(path)).await;
            return;
        }
        for (stage, number, expected) in [
            ("before", 1, "one"),
            ("unload", 1, "one"),
            ("during", 1, "one"),
            ("after", 2, "two"),
        ] {
            let folder = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "server::save_point::tests::killing_the_process_keeps_the_last_whole_point",
                    "--exact",
                ])
                .env(CHILD, format!("{stage} {}", folder.path().display()))
                .status()
                .unwrap();
            // An assert in the child also fails it, with the test harness exit code.
            assert!(!status.success(), "{stage}: the child must die");
            assert_ne!(status.code(), Some(101), "{stage}: the child failed a check");
            assert_eq!(read_marker(folder.path()).0, number, "{stage}");

            let server = test_support::server(&folder).await.unwrap();
            let world = server.worlds.load()[0].clone();
            let note = world
                .level
                .get_or_fetch_chunk(CHUNK, |chunk| chunk.get_custom_data("test", "note"))
                .await;
            assert_eq!(note, Some(NbtTag::String(expected.into())), "{stage}");
            server.shutdown().await;
        }
    }

    struct Finished(Arc<Mutex<Vec<(u64, bool)>>>);

    impl EventRwHandler<SavePointFinishedEvent> for Finished {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut SavePointFinishedEvent,
        ) -> BoxFuture<'a, ()> {
            self.0
                .lock()
                .unwrap()
                .push((event.number, event.error.is_none()));
            Box::pin(std::future::ready(()))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_write_keeps_the_old_marker_and_the_next_point_has_the_change() {
        let folder = tempfile::tempdir().unwrap();
        let server = test_support::server(&folder).await.unwrap();
        let finished = Arc::new(Mutex::new(Vec::new()));
        server
            .plugin_manager
            .register_blocking::<SavePointFinishedEvent, _>(
                Arc::new(Finished(finished.clone())),
                EventPriority::Normal,
                None,
            );
        let chunk = loaded_chunk(&server);
        note(&chunk, "one");
        let region = server.worlds.load()[0]
            .level
            .level_folder
            .region_folder
            .clone();
        // A file where the region folder was: nothing can be written there.
        std::fs::remove_dir_all(&region).unwrap();
        std::fs::write(&region, b"full disk").unwrap();

        assert_eq!(server.save_points.request(), 1);
        assert_eq!(server.save_points.request(), 1);
        let point = SavePoints::copy(&server).await;
        SavePoints::write(&server, point).await;
        assert_eq!(server.save_points.last(), (0, 0));

        std::fs::remove_file(&region).unwrap();
        std::fs::create_dir(&region).unwrap();
        let point = SavePoints::copy(&server).await;
        SavePoints::write(&server, point).await;
        assert_eq!(server.save_points.last().0, 2);
        assert_eq!(*finished.lock().unwrap(), [(1, false), (2, true)]);
        assert!(std::fs::read_dir(&region).unwrap().next().is_some());
        server.shutdown().await;
    }

    /// Whether the tick count stood still while this handler held the point open.
    struct Held(Arc<Mutex<Option<bool>>>);

    impl EventRwHandler<SavePointStartedEvent> for Held {
        fn handle<'a>(
            &'a self,
            server: &'a Arc<Server>,
            _event: &'a mut SavePointStartedEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                let before = server.tick_count.load(Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(500)).await;
                let after = server.tick_count.load(Ordering::Relaxed);
                *self.0.lock().unwrap() = Some(before == after);
            })
        }
    }

    /// Player packets are only handled inside the tick, so none is handled during a copy.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_ticker_does_not_tick_while_a_point_copies() {
        let folder = tempfile::tempdir().unwrap();
        let server = test_support::server(&folder).await.unwrap();
        let held = Arc::new(Mutex::new(None));
        server
            .plugin_manager
            .register_blocking::<SavePointStartedEvent, _>(
                Arc::new(Held(held.clone())),
                EventPriority::Normal,
                None,
            );
        server.save_points.request();
        crate::server::ticker::Ticker::spawn(server.clone()).unwrap();
        while server.save_points.last().0 == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(*held.lock().unwrap(), Some(true));
        let ticks = server.tick_count.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(server.tick_count.load(Ordering::Relaxed) > ticks);
        server.shutdown().await;
    }
}
