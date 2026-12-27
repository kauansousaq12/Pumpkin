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
    collections::{BTreeMap, BTreeSet},
    io::Cursor,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use pumpkin_config::chunk::ChunkConfig;
use pumpkin_world::{
    chunk::io::journal::{self, Journal, SavedData},
    level::replay_save_point,
    poi::PoiRegionCopy,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::{
    plugin::api::events::server::{
        save_point_finished::SavePointFinishedEvent, save_point_started::SavePointStartedEvent,
    },
    server::Server,
};

const MARKER: &str = "pumpkin_save_point";
const JOURNAL: &str = "pumpkin_save_journal";
/// Requests closer to the previous point than this wait and share the next one.
const MIN_INTERVAL: Duration = Duration::from_secs(5);
/// Tries for the point taken on shutdown.
const LAST_POINT_TRIES: u32 = 3;

struct State {
    requested: bool,
    /// Number the next point will have. Only grows while the server runs.
    next: u64,
    /// Number and nonce of the marker on disk.
    written: (u64, u64),
    writing: bool,
    last_start: Option<Instant>,
    awaiting: Option<Awaiting>,
    /// When the last point that is on disk was copied; the server start before the first.
    written_at: Instant,
    warned_player_data: bool,
    last_move_warning: Option<Instant>,
}

/// Plugins the point in progress still needs before it may touch the region files.
struct Awaiting {
    number: u64,
    nonce: u64,
    plugins: BTreeSet<String>,
    refused: Option<String>,
}

pub struct SavePoints {
    folder: PathBuf,
    state: Mutex<State>,
    written_changed: Notify,
    confirmed: Notify,
    confirm_timeout: Duration,
    /// Held for writing while a point copies the world.
    world_gate: tokio::sync::RwLock<()>,
    /// Who holds `world_gate` for reading, to name them when a point is kept waiting.
    holders: Mutex<Holders>,
    /// Cancelled by the ticker when it exits.
    pub(crate) ticker_stopped: CancellationToken,
}

/// What a move to another world does when a save point has the gate.
#[derive(Clone, Copy)]
pub enum PointGate<'a> {
    /// For a task of its own, which nothing waits for.
    Wait,
    /// For a caller that may be running inside the point's own event: waiting would deadlock.
    Try { plugin: Option<&'a str> },
}

/// A point that waits longer than this for the world says who has it.
const SLOW_GATE: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Holders {
    next: u64,
    named: BTreeMap<u64, String>,
}

/// Keeps points off while it lives, and keeps its holder's name on the list until then.
pub struct Between<'a> {
    holders: &'a Mutex<Holders>,
    id: u64,
    _gate: tokio::sync::RwLockReadGuard<'a, ()>,
}

impl Drop for Between<'_> {
    fn drop(&mut self) {
        self.holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .named
            .remove(&self.id);
    }
}

struct Point {
    number: u64,
    nonce: u64,
    worlds: Vec<Arc<crate::world::World>>,
    /// Dragon fights as of the copy, written once the chunks are.
    fights: Vec<(Arc<crate::world::World>, u64, SavedData)>,
    /// POI regions changed up to the copy, written once the chunks are.
    pois: Vec<(Arc<crate::world::World>, PoiRegionCopy)>,
    error: Option<String>,
    copied_at: Instant,
    /// `level.dat` as it was at the copy, so the world age never falls behind the chunks.
    level: pumpkin_world::world_info::LevelData,
}

/// For crash tests: while the file named by `PUMPKIN_TEST_HOLD_SAVE` exists, a point stops
/// here, with its regions written and its marker not.
async fn hold_for_crash_test(number: u64) {
    let Some(path) = std::env::var_os("PUMPKIN_TEST_HOLD_SAVE").map(PathBuf::from) else {
        return;
    };
    if !path.exists() {
        return;
    }
    info!("save point {number}: holding");
    while path.exists() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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

const fn format_name(config: &ChunkConfig) -> &'static str {
    match config {
        ChunkConfig::Anvil(_) => "anvil",
        ChunkConfig::Linear => "linear",
        ChunkConfig::Pump => "pump",
    }
}

fn write_saved_files(files: &[SavedData]) -> Result<(), String> {
    for file in files {
        let data = pumpkin_nbt::nbt_compress::read_gzip_compound_tag(Cursor::new(&file.nbt))
            .map_err(|err| format!("Failed to read {} of the point: {err}", file.name))?;
        pumpkin_world::world_info::data_files::write_saved_data(
            &file.dimension_folder,
            &file.name,
            data,
        )
        .map_err(|err| format!("Failed to save {}: {err}", file.name))?;
    }
    Ok(())
}

/// Finishes a point that a crash interrupted after its journal was in place. Runs before
/// anything loads a chunk or asks for the last point.
pub async fn replay_journal(root: &Path, config: &ChunkConfig) -> std::io::Result<()> {
    let path = root.join(JOURNAL);
    let Some(journal) = journal::read(&path, root)? else {
        if path.exists() {
            // Renaming into place is atomic, so this is damage, not an unfinished write.
            let seconds = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs());
            let kept = root.join(format!("{JOURNAL}.broken-{seconds}"));
            std::fs::rename(&path, &kept)?;
            warn!(
                "THE SAVE POINT JOURNAL IS DAMAGED and was not applied. The region files may \
                 hold part of that point. The journal was kept as {} to investigate.",
                kept.display()
            );
        }
        return Ok(());
    };
    let format = format_name(config);
    if journal.format != format {
        return Err(std::io::Error::other(format!(
            "Save point {number} is only in its journal, taken with the {old} region format, \
             and the config says {format}. Set type = \"{old}\" under [world.chunk], start the \
             server once so the journal is applied, stop it, then change the format.",
            number = journal.number,
            old = journal.format,
        )));
    }
    let started = Instant::now();
    info!(
        "Finishing save point {} from its journal, the server stopped while writing it",
        journal.number
    );
    replay_save_point(root, config, &journal.worlds)
        .await
        .map_err(std::io::Error::other)?;
    write_saved_files(&journal.saved_data).map_err(std::io::Error::other)?;
    write_marker(root, journal.number, journal.nonce)?;
    std::fs::remove_file(path)?;
    info!(
        "Save point {} applied from its journal in {:?}",
        journal.number,
        started.elapsed()
    );
    Ok(())
}

/// From this rename on the point counts, whatever happens to the server.
fn write_journal(folder: &Path, journal: &Journal) -> Result<(), String> {
    let started = Instant::now();
    let (size, compressing) =
        journal::write(&folder.join(JOURNAL), journal, folder).map_err(|e| e.to_string())?;
    info!(
        "Save point {} journal: {size} bytes, compressed in {compressing:?}, written in {:?}",
        journal.number,
        started.elapsed().saturating_sub(compressing)
    );
    Ok(())
}

/// Writes the POI copies of a point whose chunks are on disk. A failure here does not fail
/// the point, loading a chunk rescans its POIs. The others wait for the next point.
async fn write_pois(pois: Vec<(Arc<crate::world::World>, PoiRegionCopy)>, applied: bool) {
    if pois.is_empty() {
        return;
    }
    let writing = tokio::task::spawn_blocking(move || {
        for (world, mut poi) in pois {
            if applied {
                let Err(err) = poi.write() else { continue };
                error!("Failed to save POI: {err}");
            }
            world
                .portal_poi
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .restore_dirty(&poi);
        }
    });
    if let Err(err) = writing.await {
        error!("Failed to join the POI write: {err}");
    }
}

/// Writes the regions and saved data files from the journal, then the marker, and drops the
/// journal.
async fn apply(
    server: &Arc<Server>,
    worlds: &[Arc<crate::world::World>],
    journal: Arc<Journal>,
) -> Result<(), String> {
    let started = Instant::now();
    for (world, chunks) in worlds.iter().zip(&journal.worlds) {
        world
            .level
            .apply_save_point(chunks)
            .await
            .map_err(|e| e.to_string())?;
    }
    let files = journal.clone();
    tokio::task::spawn_blocking(move || write_saved_files(&files.saved_data))
        .await
        .map_err(|e| e.to_string())??;
    info!(
        "Save point {} applied in {:?}",
        journal.number,
        started.elapsed()
    );
    hold_for_crash_test(journal.number).await;
    let folder = server.save_points.folder.clone();
    let (number, nonce) = (journal.number, journal.nonce);
    tokio::task::spawn_blocking(move || {
        write_marker(&folder, number, nonce)?;
        std::fs::remove_file(folder.join(JOURNAL))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

impl SavePoints {
    #[must_use]
    pub fn new(folder: PathBuf, confirm_timeout: Duration) -> Self {
        let written = read_marker(&folder);
        Self {
            folder,
            state: Mutex::new(State {
                requested: false,
                next: written.0 + 1,
                written,
                writing: false,
                last_start: None,
                awaiting: None,
                written_at: Instant::now(),
                warned_player_data: false,
                last_move_warning: None,
            }),
            written_changed: Notify::new(),
            confirmed: Notify::new(),
            confirm_timeout,
            world_gate: tokio::sync::RwLock::new(()),
            holders: Mutex::default(),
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
    pub async fn between_points(&self, who: impl Into<String>) -> Between<'_> {
        let gate = self.world_gate.read().await;
        self.hold(gate, who.into())
    }

    fn hold<'a>(&'a self, gate: tokio::sync::RwLockReadGuard<'a, ()>, who: String) -> Between<'a> {
        let mut holders = self
            .holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = holders.next;
        holders.next += 1;
        holders.named.insert(id, who);
        Between {
            holders: &self.holders,
            id,
            _gate: gate,
        }
    }

    /// Takes the world for a point, warning once if someone keeps it for too long.
    async fn stop_world(&self, number: u64) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        // Pinned, so the warning does not lose the point its place in the queue.
        let mut gate = std::pin::pin!(self.world_gate.write());
        if let Ok(stopped) = tokio::time::timeout(SLOW_GATE, gate.as_mut()).await {
            return stopped;
        }
        let names: Vec<String> = self
            .holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .named
            .values()
            .cloned()
            .collect();
        warn!(
            "Save point {number} has waited {SLOW_GATE:?} for the world, held by: {}",
            names.join(", ")
        );
        gate.await
    }

    /// Holds points off while `player` is between two worlds, in neither player list.
    pub async fn hold_for_move(&self, gate: PointGate<'_>, player: &str) -> Option<Between<'_>> {
        let who = format!("{player} changing worlds");
        // Test build only: the same executable without the gate.
        if std::env::var_os("PROVA_SEM_TRAVA").is_some() {
            return None;
        }
        match gate {
            PointGate::Wait => Some(self.between_points(who).await),
            PointGate::Try { plugin } => {
                let held = self.try_between_points(who);
                if held.is_none() {
                    self.warn_unprotected_move(player, plugin.unwrap_or("?"));
                }
                held
            }
        }
    }

    fn warn_unprotected_move(&self, player: &str, plugin: &str) {
        let mut state = self.state();
        if state
            .last_move_warning
            .is_some_and(|last| last.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        state.last_move_warning = Some(Instant::now());
        drop(state);
        warn!(
            "Plugin {plugin} moved {player} to another world during a save point: the move is \
             not protected"
        );
    }

    /// The same without waiting, for code that may be running inside the point's own event and
    /// would wait for itself. `None` while a point copies or waits to.
    pub fn try_between_points(&self, who: impl Into<String>) -> Option<Between<'_>> {
        let gate = self.world_gate.try_read().ok()?;
        Some(self.hold(gate, who.into()))
    }

    /// Asks for a point and returns its number.
    pub fn request(&self) -> u64 {
        let mut state = self.state();
        state.requested = true;
        state.next
    }

    /// A plugin that registered for save points says whether its own records of this point
    /// are on disk. Late answers to an earlier point are ignored.
    pub fn confirm(&self, plugin: &str, number: u64, nonce: u64, ok: bool) {
        let mut state = self.state();
        let Some(awaiting) = state
            .awaiting
            .as_mut()
            .filter(|awaiting| (awaiting.number, awaiting.nonce) == (number, nonce))
        else {
            return;
        };
        if awaiting.plugins.remove(plugin) && !ok {
            awaiting.refused = Some(format!("plugin {plugin} could not save its records"));
        }
        drop(state);
        self.confirmed.notify_waiters();
    }

    /// Waits until every plugin of the point confirmed. Writing the regions before that could
    /// leave a new world beside old plugin records.
    async fn wait_confirmations(server: &Arc<Server>) -> Result<(), String> {
        let points = &server.save_points;
        let deadline = Instant::now() + points.confirm_timeout;
        loop {
            let notified = points.confirmed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = points.state();
                let Some(awaiting) = state.awaiting.as_ref() else {
                    return Ok(());
                };
                if let Some(refused) = &awaiting.refused {
                    return Err(refused.clone());
                }
                if awaiting.plugins.is_empty() {
                    return Ok(());
                }
                let loaded = server
                    .plugin_manager
                    .handler_sources::<SavePointStartedEvent>();
                if let Some(gone) = awaiting.plugins.difference(&loaded).next() {
                    return Err(format!("plugin {gone} was unloaded before confirming"));
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "no confirmation from {:?} in {:?}",
                        awaiting.plugins, points.confirm_timeout
                    ));
                }
            }
            // An unload does not notify, so look again now and then.
            let _ = tokio::time::timeout(Duration::from_millis(100), notified).await;
        }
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
        let sources = || {
            server
                .plugin_manager
                .handler_sources::<SavePointStartedEvent>()
        };
        let plugins = sources();
        for attempt in 1..=LAST_POINT_TRIES {
            let point = Self::copy(server).await;
            // With no plugin to disagree with, shutdown writes what it can, as always.
            if Self::write(server, point).await || plugins.is_empty() {
                return;
            }
            warn!("The last save point failed, try {attempt} of {LAST_POINT_TRIES}");
            // Without one of them a new try would write a world its records do not match.
            if !plugins.is_subset(&sources()) {
                break;
            }
        }
        let (number, lost) = {
            let state = server.save_points.state();
            (state.written.0, state.written_at.elapsed())
        };
        error!(
            "THE LAST SAVE POINT FAILED. Chunk changes waiting in memory are NOT written, so the \
             world and the plugin records stay at save point {number}: about {lost:?} of play is lost."
        );
        for world in server.worlds.load().iter() {
            world.level.abandon_queued_writes();
        }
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
        let _stopped = server.save_points.stop_world(number).await;
        // Tells a failed point from a later one that reuses its number after a restart.
        let nonce = rand::random();
        let started = Instant::now();
        let plugins = server
            .plugin_manager
            .handler_sources::<SavePointStartedEvent>();
        if !plugins.is_empty()
            && server.player_data_storage.is_save_enabled()
            && !server.get_all_players().is_empty()
            && !std::mem::replace(&mut server.save_points.state().warned_player_data, true)
        {
            warn!(
                "Vanilla player data is written outside save points and can end up ahead of or \
                 behind the plugin records. Set save_player_data = false if plugins own it."
            );
        }
        server.save_points.state().awaiting = Some(Awaiting {
            number,
            nonce,
            plugins,
            refused: None,
        });
        server
            .plugin_manager
            .fire(server, SavePointStartedEvent::new(number, nonce))
            .await;
        let handlers = started.elapsed();
        let mut entities = Duration::ZERO;
        let mut poi_copy = Duration::ZERO;
        let (mut terrain_chunks, mut entity_chunks) = (0, 0);
        let mut point = Point {
            number,
            nonce,
            worlds: Vec::new(),
            fights: Vec::new(),
            pois: Vec::new(),
            error: None,
            copied_at: started,
            level: server.world_info_snapshot(),
        };
        for world in server.worlds.load().iter() {
            let copying = Instant::now();
            let pois = world
                .portal_poi
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take_dirty();
            point
                .pois
                .extend(pois.into_iter().map(|poi| (world.clone(), poi)));
            poi_copy += copying.elapsed();
            match world.copy_for_save_point().await {
                Ok((terrain, chunks, took)) => {
                    match world.dragon_fight_for_save_point() {
                        Ok(Some((revision, file))) => {
                            point.fights.push((world.clone(), revision, file));
                        }
                        Ok(None) => {}
                        Err(err) => point.error = Some(err),
                    }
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
             POI copy {poi_copy:?}, chunk copy {:?}), {terrain_chunks} block chunks, \
             {entity_chunks} entity chunks",
            pause.saturating_sub(handlers + entities + poi_copy)
        );
        point
    }

    async fn write(server: &Arc<Server>, point: Point) -> bool {
        let started = Instant::now();
        let Point {
            number,
            nonce,
            worlds,
            fights,
            pois,
            mut error,
            copied_at,
            level,
        } = point;
        if error.is_none() {
            error = Self::wait_confirmations(server).await.err();
        }
        server.save_points.state().awaiting = None;
        // The scoreboard is not part of the point; it is saved with it, as with autosave before.
        let overworld =
            server.get_world_from_dimension(&pumpkin_data::dimension::Dimension::OVERWORLD);
        if let Ok(Err(err)) = tokio::task::spawn_blocking(move || overworld.save_scoreboard()).await
        {
            error!("Failed to save scoreboard: {err}");
        }
        let (fights, saved_data): (Vec<_>, Vec<_>) = fights
            .into_iter()
            .map(|(world, revision, file)| ((world, revision), file))
            .unzip();
        let mut journal = Journal {
            format: format_name(&server.advanced_config.world.chunk).into(),
            number,
            nonce,
            worlds: Vec::new(),
            saved_data,
        };
        // A failed point leaves the region files alone: its chunks stay queued and the next
        // point writes the newest copy of each.
        if error.is_none() {
            for world in &worlds {
                match world.level.prepare_save_point().await {
                    Ok(chunks) => journal.worlds.push(chunks),
                    Err(err) => error = Some(err.to_string()),
                }
            }
        }
        // Before the journal: a world age ahead of the chunks is harmless, one behind is not.
        if error.is_none() {
            let writer = server.clone();
            error = match tokio::task::spawn_blocking(move || write_level(&writer, &level)).await {
                Ok(result) => result.err(),
                Err(err) => Some(err.to_string()),
            };
        }
        let journal = Arc::new(journal);
        if error.is_none() {
            let folder = server.save_points.folder.clone();
            let writing = journal.clone();
            error =
                match tokio::task::spawn_blocking(move || write_journal(&folder, &writing)).await {
                    Ok(result) => result.err(),
                    Err(err) => Some(err.to_string()),
                };
        }
        // The point counts from here: a failure to apply is finished on the next start, and
        // the next point writes these chunks again.
        let mut applied = false;
        if error.is_none() {
            if let Err(err) = apply(server, &worlds, journal).await {
                error!("Save point {number} is journaled but not applied yet: {err}");
            } else {
                applied = true;
                for (world, revision) in fights {
                    world.dragon_fight_saved(revision);
                }
            }
        }
        write_pois(pois, applied).await;
        if let Some(err) = &error {
            error!("Save point {number} failed: {err}");
        } else {
            let mut state = server.save_points.state();
            state.written = (number, nonce);
            state.written_at = copied_at;
            drop(state);
            info!("Save point {number} on disk after {:?}", started.elapsed());
        }
        let written = error.is_none();
        server
            .plugin_manager
            .fire(server, SavePointFinishedEvent::new(number, nonce, error))
            .await;
        server.save_points.state().writing = false;
        server.save_points.written_changed.notify_waiters();
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::api::events::player::player_bed::PlayerBedLeaveEvent;
    use crate::world::portal::TeleportTransition;
    use crate::{
        entity::ai::test_support,
        plugin::{BoxFuture, EventPriority, EventRwHandler},
    };
    use crate::{
        plugin::api::events::player::{
            player_change_world::PlayerChangeWorldEvent, player_teleport::TeleportCause,
        },
        world::World,
    };
    use pumpkin_nbt::compound::NbtCompound;
    use pumpkin_nbt::tag::NbtTag;
    use pumpkin_util::math::{vector2::Vector2, vector3::Vector3};
    use pumpkin_world::chunk::ChunkData;
    use std::sync::atomic::Ordering;
    use tracing::instrument::WithSubscriber;

    const CHILD: &str = "PUMPKIN_SAVE_POINT_CHILD";
    const CHUNK: Vector2<i32> = Vector2::new(0, 0);

    #[test]
    fn the_marker_survives_a_restart_and_numbers_only_grow() {
        let folder = tempfile::tempdir().unwrap();
        let points = SavePoints::new(folder.path().to_path_buf(), Duration::ZERO);
        assert_eq!(points.last(), (0, 0));
        assert_eq!(points.request(), 1);
        write_marker(folder.path(), 7, 99).unwrap();
        let points = SavePoints::new(folder.path().to_path_buf(), Duration::ZERO);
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

    #[tokio::test(flavor = "multi_thread")]
    async fn only_entity_chunks_whose_records_changed_are_written() {
        let folder = tempfile::tempdir().unwrap();
        let server = test_support::server(&folder).await.unwrap();
        let world = server.worlds.load()[0].clone();
        let chunk = world.level.get_entity_chunk(CHUNK).await;
        chunk.live.store(true, Ordering::Release);
        assert_eq!(world.copy_for_save_point().await.unwrap().1, 0);

        // The record of an entity that has left: the emptied chunk must be written.
        chunk.data.lock().unwrap().push(NbtCompound::new());
        assert_eq!(world.copy_for_save_point().await.unwrap().1, 1);
        assert!(chunk.data.lock().unwrap().is_empty());
        server.shutdown().await;
    }

    #[tokio::test]
    async fn a_damaged_journal_is_kept_aside_and_another_format_stops_the_start() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(JOURNAL);
        std::fs::write(&path, b"damaged").unwrap();
        replay_journal(folder.path(), &ChunkConfig::Pump)
            .await
            .unwrap();
        assert!(!path.exists());
        let kept = std::fs::read_dir(folder.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .next()
            .unwrap();
        assert_eq!(std::fs::read(kept).unwrap(), b"damaged");

        let journal = Journal {
            format: "linear".into(),
            number: 4,
            nonce: 1,
            worlds: Vec::new(),
            saved_data: Vec::new(),
        };
        write_journal(folder.path(), &journal).unwrap();
        let refused = replay_journal(folder.path(), &ChunkConfig::Pump)
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("linear"), "{refused}");
        assert!(path.exists());
        assert_eq!(read_marker(folder.path()), (0, 0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_entity_that_changes_chunk_is_in_one_place_after_a_crash() {
        use crate::entity::r#type::from_type;
        use pumpkin_data::entity::EntityType;
        use pumpkin_util::math::vector3::Vector3;

        const NEXT: Vector2<i32> = Vector2::new(1, 0);
        const VAR: &str = "PUMPKIN_SAVE_POINT_WALKER";
        if let Ok(path) = std::env::var(VAR) {
            let server = test_support::server_at(Path::new(&path)).await.unwrap();
            let world = server.worlds.load()[0].clone();
            for pos in [CHUNK, NEXT] {
                let chunk = world.level.get_entity_chunk(pos).await;
                world.activate_entity_chunk(&chunk);
            }
            let start = Vector3::new(8.5, 64.0, 8.5);
            let cow = from_type(&EntityType::COW, start, &world, uuid::Uuid::new_v4());
            assert!(world.spawn_entity(cow.clone()));
            let point = SavePoints::copy(&server).await;
            SavePoints::write(&server, point).await;
            // Both chunks change and go in the same point.
            cow.get_entity().set_pos(Vector3::new(24.5, 64.0, 8.5));
            let point = SavePoints::copy(&server).await;
            SavePoints::write(&server, point).await;
            std::process::abort();
        }
        let folder = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "server::save_point::tests::an_entity_that_changes_chunk_is_in_one_place_after_a_crash",
                "--exact",
            ])
            .env(VAR, folder.path())
            .status()
            .unwrap();
        assert!(!status.success(), "the child must die");
        assert_ne!(status.code(), Some(101), "the child failed a check");

        let server = test_support::server(&folder).await.unwrap();
        assert_eq!(server.save_points.last().0, 2);
        let world = server.worlds.load()[0].clone();
        let mut records = Vec::new();
        for pos in [CHUNK, NEXT] {
            let chunk = world.level.get_entity_chunk(pos).await;
            records.push(chunk.data.lock().unwrap().len());
        }
        assert_eq!(records, [0, 1]);
        server.shutdown().await;
    }

    fn set_world_age(server: &Arc<Server>, age: i64) {
        server.worlds.load()[0].level_time.lock().unwrap().world_age = age;
    }

    /// Saves "one", then dies before, during or after the point that carries "two".
    async fn die_at(stage: &str, folder: &Path) {
        let server = test_support::server_at(folder).await.unwrap();
        let chunk = loaded_chunk(&server);
        note(&chunk, "one");
        set_world_age(&server, 1000);
        let point = SavePoints::copy(&server).await;
        SavePoints::write(&server, point).await;
        note(&chunk, "two");
        set_world_age(&server, 2000);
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
        if stage == "journaled" || stage == "committed" {
            // The journal is in place; in "committed" the regions are written too.
            let level = server.worlds.load()[0].level.clone();
            let journal = Journal {
                format: "pump".into(),
                saved_data: Vec::new(),
                number: point.number,
                nonce: point.nonce,
                worlds: vec![level.prepare_save_point().await.unwrap()],
            };
            // The point writes `level.dat` before its journal.
            write_level(&server, &point.level).unwrap();
            write_journal(folder, &journal).unwrap();
            if stage == "committed" {
                level.apply_save_point(&journal.worlds[0]).await.unwrap();
            }
            std::process::abort();
        }
        if stage == "held" {
            // The real write, killed as soon as its journal is in place. The held file keeps
            // the journal there.
            std::fs::write(std::env::var_os("PUMPKIN_TEST_HOLD_SAVE").unwrap(), "").unwrap();
            let journaled = async {
                while !folder.join(JOURNAL).exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                _ = SavePoints::write(&server, point) => panic!("the point was not held"),
                () = journaled => std::process::abort(),
            }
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
            // The journal is in place, so the point counts and the start finishes it.
            ("journaled", 2, "two"),
            ("committed", 2, "two"),
            ("held", 2, "two"),
        ] {
            let folder = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "server::save_point::tests::killing_the_process_keeps_the_last_whole_point",
                    "--exact",
                ])
                .env(CHILD, format!("{stage} {}", folder.path().display()))
                .env("PUMPKIN_TEST_HOLD_SAVE", folder.path().join("hold"))
                .status()
                .unwrap();
            // An assert in the child also fails it, with the test harness exit code.
            assert!(!status.success(), "{stage}: the child must die");
            assert_ne!(
                status.code(),
                Some(101),
                "{stage}: the child failed a check"
            );

            let server = test_support::server(&folder).await.unwrap();
            assert_eq!(server.save_points.last().0, number, "{stage}");
            assert!(!folder.path().join(JOURNAL).exists(), "{stage}");
            let world = server.worlds.load()[0].clone();
            let note = world
                .level
                .get_or_fetch_chunk(CHUNK, |chunk| chunk.get_custom_data("test", "note"))
                .await;
            assert_eq!(note, Some(NbtTag::String(expected.into())), "{stage}");
            // Ahead of the point is harmless, behind it is not.
            let age = world.get_world_age();
            assert!(age >= 1000 * number as i64, "{stage}: {age}");
            server.shutdown().await;
        }
    }

    /// `level.dat` comes before the journal: without it there is no point at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_point_that_cannot_write_level_dat_has_no_journal() {
        let folder = tempfile::tempdir().unwrap();
        let server = test_support::server(&folder).await.unwrap();
        let level_dat = server.basic_config.get_world_path().join("level.dat");
        let _ = std::fs::remove_file(&level_dat);
        // A directory with something in it cannot be read or renamed over.
        std::fs::create_dir_all(level_dat.join("in the way")).unwrap();
        let point = SavePoints::copy(&server).await;
        SavePoints::write(&server, point).await;
        assert_eq!(server.save_points.last(), (0, 0));
        assert!(!server.save_points.folder.join(JOURNAL).exists());
        std::fs::remove_dir_all(level_dat).unwrap();
        server.shutdown().await;
    }

    struct Started;

    impl EventRwHandler<SavePointStartedEvent> for Started {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            _event: &'a mut SavePointStartedEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(std::future::ready(()))
        }
    }

    /// What the plugin does about point 1: `Some(ok)` answers after a while.
    #[tokio::test(flavor = "multi_thread")]
    async fn regions_are_written_only_after_every_plugin_confirms() {
        for answer in [Some(true), Some(false), None] {
            let folder = tempfile::tempdir().unwrap();
            let server = test_support::server(&folder).await.unwrap();
            server
                .plugin_manager
                .register_blocking::<SavePointStartedEvent, _>(
                    Arc::new(Started),
                    EventPriority::Normal,
                    Some("fichas".into()),
                );
            let chunk = loaded_chunk(&server);
            note(&chunk, "one");
            let region = server.worlds.load()[0]
                .level
                .level_folder
                .region_folder
                .clone();
            let empty = || std::fs::read_dir(&region).unwrap().next().is_none();

            server.save_points.request();
            let point = SavePoints::copy(&server).await;
            let nonce = point.nonce;
            let writer = server.clone();
            let writing = tokio::spawn(async move {
                SavePoints::write(&writer, point).await;
            });
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(empty(), "{answer:?}: written before the answer");
            assert_eq!(server.save_points.last(), (0, 0));
            // Another plugin, or another point, changes nothing.
            server.save_points.confirm("other", 1, nonce, true);
            server
                .save_points
                .confirm("fichas", 1, nonce.wrapping_add(1), true);
            if let Some(ok) = answer {
                server.save_points.confirm("fichas", 1, nonce, ok);
            }
            // With no answer the point gives up after the default 10 seconds.
            writing.await.unwrap();

            if answer == Some(true) {
                assert!(!empty());
                assert_eq!(server.save_points.last(), (1, nonce));
            } else {
                assert!(empty(), "{answer:?}: a failed point wrote");
                assert_eq!(server.save_points.last(), (0, 0));
                // The next point carries the chunk the failed one kept.
                server.save_points.request();
                let point = SavePoints::copy(&server).await;
                server.save_points.confirm("fichas", 2, point.nonce, true);
                SavePoints::write(&server, point).await;
                assert!(!empty());
                assert_eq!(server.save_points.last().0, 2);
            }
            server.plugin_manager.unregister_handlers("fichas");
            server.shutdown().await;
        }
    }

    /// Confirms every point from the started handler, with the answer in the flag.
    struct Answers(Arc<std::sync::atomic::AtomicBool>);

    impl EventRwHandler<SavePointStartedEvent> for Answers {
        fn handle<'a>(
            &'a self,
            server: &'a Arc<Server>,
            event: &'a mut SavePointStartedEvent,
        ) -> BoxFuture<'a, ()> {
            let ok = self.0.load(Ordering::Relaxed);
            server
                .save_points
                .confirm("fichas", event.number, event.nonce, ok);
            Box::pin(std::future::ready(()))
        }
    }

    /// A plugin that refuses the last point must find the world of its last good records.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_last_point_leaves_the_world_at_the_previous_one() {
        let folder = tempfile::tempdir().unwrap();
        let server = test_support::server(&folder).await.unwrap();
        let ok = Arc::new(std::sync::atomic::AtomicBool::new(true));
        server
            .plugin_manager
            .register_blocking::<SavePointStartedEvent, _>(
                Arc::new(Answers(ok.clone())),
                EventPriority::Normal,
                Some("fichas".into()),
            );
        let level = server.worlds.load()[0].level.clone();
        let chunk = loaded_chunk(&server);
        note(&chunk, "one");
        let point = SavePoints::copy(&server).await;
        assert!(SavePoints::write(&server, point).await);

        ok.store(false, Ordering::Relaxed);
        note(&chunk, "two");
        level.loaded_chunks.remove(&CHUNK);
        level.write_chunks(vec![(CHUNK, chunk)]).await;
        server.save_points.ticker_stopped.cancel();
        SavePoints::run_last(&server).await;
        assert_eq!(server.save_points.last().0, 1);
        server.plugin_manager.unregister_handlers("fichas");
        server.shutdown().await;
        drop((level, server));

        let server = test_support::server(&folder).await.unwrap();
        let note = server.worlds.load()[0]
            .level
            .get_or_fetch_chunk(CHUNK, |chunk| chunk.get_custom_data("test", "note"))
            .await;
        assert_eq!(note, Some(NbtTag::String("one".into())));
        server.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_plugin_unloaded_before_confirming_fails_the_point() {
        let folder = tempfile::tempdir().unwrap();
        let server = test_support::server(&folder).await.unwrap();
        server
            .plugin_manager
            .register_blocking::<SavePointStartedEvent, _>(
                Arc::new(Started),
                EventPriority::Normal,
                Some("fichas".into()),
            );
        server.save_points.request();
        let point = SavePoints::copy(&server).await;
        server.plugin_manager.unregister_handlers("fichas");
        SavePoints::write(&server, point).await;
        assert_eq!(server.save_points.last(), (0, 0));
        server.shutdown().await;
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
    async fn a_point_that_fails_before_or_after_the_journal_loses_no_change() {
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
        let journal = folder.path().join(JOURNAL);
        // A folder where the journal goes: the point cannot be committed.
        let blocked = journal.with_extension("tmp");
        std::fs::create_dir(&blocked).unwrap();

        assert_eq!(server.save_points.request(), 1);
        assert_eq!(server.save_points.request(), 1);
        let point = SavePoints::copy(&server).await;
        SavePoints::write(&server, point).await;
        assert_eq!(server.save_points.last(), (0, 0));

        std::fs::remove_dir(&blocked).unwrap();
        let region = server.worlds.load()[0]
            .level
            .level_folder
            .region_folder
            .clone();
        // A file where the region folder was: journaled, but nothing reaches the regions.
        std::fs::remove_dir_all(&region).unwrap();
        std::fs::write(&region, b"full disk").unwrap();
        let point = SavePoints::copy(&server).await;
        SavePoints::write(&server, point).await;
        assert_eq!(server.save_points.last().0, 2);
        assert_eq!(read_marker(folder.path()), (0, 0));
        assert!(journal.exists());

        std::fs::remove_file(&region).unwrap();
        std::fs::create_dir(&region).unwrap();
        let point = SavePoints::copy(&server).await;
        SavePoints::write(&server, point).await;
        assert_eq!(read_marker(folder.path()).0, 3);
        assert!(!journal.exists());
        assert_eq!(
            *finished.lock().unwrap(),
            [(1, false), (2, true), (3, true)]
        );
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

    /// Counts, at each point, the world lists the player is in.
    #[derive(Default)]
    struct Census {
        counts: std::sync::Mutex<Vec<usize>>,
        /// Where the handler itself sends the player, inside the point.
        send_to: std::sync::Mutex<Option<(Arc<crate::entity::player::Player>, Arc<World>)>>,
    }

    fn lists_holding(server: &Server, id: uuid::Uuid) -> usize {
        server
            .worlds
            .load()
            .iter()
            .flat_map(|world| world.players.load().iter().cloned().collect::<Vec<_>>())
            .filter(|player| player.gameprofile.id == id)
            .count()
    }

    impl EventRwHandler<SavePointStartedEvent> for Census {
        fn handle<'a>(
            &'a self,
            server: &'a Arc<Server>,
            _event: &'a mut SavePointStartedEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                let send_to = self
                    .send_to
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some((player, world)) = send_to {
                    Box::pin(player.teleport_world_for_plugin(
                        world,
                        TARGET,
                        None,
                        None,
                        TeleportCause::Plugin,
                        Some("census"),
                    ))
                    .await;
                }
                if let Some(player) = server.get_all_players().first() {
                    let id = player.gameprofile.id;
                    self.counts
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(lists_holding(server, id));
                }
            })
        }
    }

    const TARGET: Vector3<f64> = Vector3::new(0.5, 80.0, 0.5);

    async fn two_worlds(
        folder: &tempfile::TempDir,
    ) -> Result<(Arc<Server>, Arc<World>, Arc<World>, Arc<Census>), Box<dyn std::error::Error>>
    {
        let server = test_support::server(folder).await?;
        let first = server.worlds.load()[0].clone();
        let second = server.create_world("arena".into(), first.dimension.clone());
        for world in [&first, &second] {
            world
                .level
                .loaded_chunks
                .insert(CHUNK, ChunkData::empty_sync(CHUNK.x, CHUNK.y));
        }
        let census = Arc::new(Census::default());
        server
            .plugin_manager
            .register_blocking::<SavePointStartedEvent, _>(
                census.clone(),
                EventPriority::Normal,
                None,
            );
        Ok((server, first, second, census))
    }

    fn transfer(
        player: &Arc<crate::entity::player::Player>,
        world: &Arc<World>,
    ) -> tokio::task::JoinHandle<bool> {
        let (player, world) = (player.clone(), world.clone());
        tokio::spawn(async move {
            player
                .teleport_world_with_vehicle(
                    TeleportTransition::absolute(world, TARGET, None, None),
                    TeleportCause::Plugin,
                    None,
                    PointGate::Wait,
                )
                .await
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_point_always_finds_a_moving_player_in_one_world()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (server, first, second, census) = two_worlds(&folder).await?;
        let (player, mut peer) = test_support::java_sound_recipient(&server, &first, "Mover")?;

        // A full pipe would hold the move back after the point lets go of it.
        tokio::spawn(async move { tokio::io::copy(&mut peer, &mut tokio::io::sink()).await });

        for turn in 0..100 {
            let moving = transfer(&player, if turn % 2 == 0 { &second } else { &first });
            server.save_points.request();
            let point = SavePoints::copy(&server).await;
            drop(point);
            moving.await?;
        }

        let counts = census
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(counts.len(), 100);
        assert!(counts.iter().all(|count| *count == 1), "{counts:?}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_teleport_from_inside_a_point_does_not_wait_for_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (server, first, second, census) = two_worlds(&folder).await?;
        let (player, _peer) = test_support::java_sound_recipient(&server, &first, "Inside")?;
        *census
            .send_to
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((player.clone(), second.clone()));

        server.save_points.request();
        tokio::time::timeout(Duration::from_secs(30), SavePoints::copy(&server)).await?;

        assert!(Arc::ptr_eq(&player.world(), &second));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn leaving_in_the_middle_of_a_transfer_leaves_no_world_holding_the_player()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (server, first, second, _census) = two_worlds(&folder).await?;

        for turn in 0..50 {
            let (player, _peer) = test_support::java_sound_recipient(&server, &first, "Quitter")?;
            let moving = transfer(&player, &second);
            if turn % 2 == 0 {
                tokio::task::yield_now().await;
            }
            let between = server.save_points.between_points("Leaver").await;
            player.remove().await;
            drop(between);
            moving.await?;
            assert_eq!(lists_holding(&server, player.gameprofile.id), 0, "{turn}");
        }
        Ok(())
    }

    /// Answers the bed event with another move of the same player.
    struct MoveAgain(Arc<World>);

    impl EventRwHandler<PlayerBedLeaveEvent> for MoveAgain {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut PlayerBedLeaveEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                Box::pin(event.player.teleport_world_with_vehicle(
                    TeleportTransition::absolute(self.0.clone(), TARGET, None, None),
                    TeleportCause::Plugin,
                    None,
                    PointGate::Try { plugin: None },
                ))
                .await;
            })
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_from_inside_its_own_bed_event_does_not_lock_up()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (server, first, second, _census) = two_worlds(&folder).await?;
        server
            .plugin_manager
            .register_blocking::<PlayerBedLeaveEvent, _>(
                Arc::new(MoveAgain(second.clone())),
                EventPriority::Normal,
                None,
            );
        let (player, mut peer) = test_support::java_sound_recipient(&server, &first, "Sleeper")?;
        tokio::spawn(async move { tokio::io::copy(&mut peer, &mut tokio::io::sink()).await });
        player
            .sleeping_bed_pos
            .store(Some(pumpkin_util::math::position::BlockPos::new(0, 64, 0)));

        tokio::time::timeout(Duration::from_secs(30), transfer(&player, &second)).await??;

        assert!(Arc::ptr_eq(&player.world(), &second));
        assert_eq!(lists_holding(&server, player.gameprofile.id), 1);
        Ok(())
    }

    /// A world a player respawns from into the first one.
    fn nether(server: &Arc<Server>) -> Arc<World> {
        let world = server.create_world(
            "hell".into(),
            pumpkin_data::dimension::Dimension::THE_NETHER,
        );
        world
            .level
            .loaded_chunks
            .insert(CHUNK, ChunkData::empty_sync(CHUNK.x, CHUNK.y));
        world
    }

    fn respawn(
        player: &Arc<crate::entity::player::Player>,
        from: &Arc<World>,
    ) -> tokio::task::JoinHandle<()> {
        let (player, from) = (player.clone(), from.clone());
        tokio::spawn(async move {
            from.respawn_player(&player, false, PointGate::Wait).await;
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn leaving_in_the_middle_of_a_respawn_leaves_the_player_free_to_come_back()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (server, _first, _second, _census) = two_worlds(&folder).await?;
        let hell = nether(&server);

        for turn in 0..50 {
            let (player, _peer) = test_support::java_sound_recipient(&server, &hell, "Dead")?;
            let dying = respawn(&player, &hell);
            for _ in 0..turn % 8 {
                tokio::task::yield_now().await;
            }
            let between = server.save_points.between_points("Leaver").await;
            player.remove().await;
            drop(between);
            tokio::time::timeout(Duration::from_secs(30), dying).await??;
            assert_eq!(lists_holding(&server, player.gameprofile.id), 0, "{turn}");
            assert!(server.get_player_by_uuid(player.gameprofile.id).is_none());
        }
        Ok(())
    }

    /// Repeats a move with a client that never reads until one is left waiting on it, and
    /// takes a point after each.
    async fn points_end_beside_a_client_that_does_not_read(
        server: &Arc<Server>,
        mut next: impl FnMut() -> tokio::task::JoinHandle<()>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        for _ in 0..400 {
            let moving = next();
            server.save_points.request();
            drop(tokio::time::timeout(Duration::from_secs(10), SavePoints::copy(server)).await?);
            if tokio::time::timeout(Duration::from_secs(5), moving)
                .await
                .is_err()
            {
                server.save_points.request();
                drop(
                    tokio::time::timeout(Duration::from_secs(10), SavePoints::copy(server)).await?,
                );
                return Ok(());
            }
        }
        Err("the pipe to the client never filled".into())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_client_that_does_not_read_holds_no_point_in_a_transfer()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (server, first, second, _census) = two_worlds(&folder).await?;
        let (player, _peer) = test_support::java_sound_recipient(&server, &first, "Deaf")?;
        let mut turn = 0;
        points_end_beside_a_client_that_does_not_read(&server, || {
            turn += 1;
            let moving = transfer(&player, if turn % 2 == 1 { &second } else { &first });
            tokio::spawn(async move {
                let _ = moving.await;
            })
        })
        .await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_client_that_does_not_read_holds_no_point_in_a_respawn()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (server, _first, _second, _census) = two_worlds(&folder).await?;
        let hell = nether(&server);
        let (player, _peer) = test_support::java_sound_recipient(&server, &hell, "Deaf")?;
        points_end_beside_a_client_that_does_not_read(&server, || {
            let (player, hell) = (player.clone(), hell.clone());
            tokio::spawn(async move {
                if !Arc::ptr_eq(&player.world(), &hell) {
                    player
                        .teleport_world_with_vehicle(
                            TeleportTransition::absolute(hell.clone(), TARGET, None, None),
                            TeleportCause::Plugin,
                            None,
                            PointGate::Wait,
                        )
                        .await;
                }
                hell.respawn_player(&player, false, PointGate::Wait).await;
            })
        })
        .await
    }

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_point_kept_waiting_names_the_holder_once_and_still_runs()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (server, _first, _second, _census) = two_worlds(&folder).await?;
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();

        let held = server
            .save_points
            .between_points("Slowpoke changing worlds")
            .await;
        let gone = server.save_points.between_points("Gone").await;
        drop(gone);
        server.save_points.request();
        let release = async {
            tokio::time::sleep(SLOW_GATE * 2 + Duration::from_millis(500)).await;
            drop(held);
        };
        let point = SavePoints::copy(&server).with_subscriber(subscriber);
        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(point, release)
        })
        .await?;

        let text = String::from_utf8(
            log.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )?;
        let warnings: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("has waited"))
            .collect();
        assert_eq!(warnings.len(), 1, "{text}");
        assert!(
            warnings[0].ends_with("held by: Slowpoke changing worlds"),
            "{text}"
        );
        Ok(())
    }

    /// A plugin that thinks about a change of world for two seconds.
    struct Slow;

    impl EventRwHandler<PlayerChangeWorldEvent> for Slow {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            _event: &'a mut PlayerChangeWorldEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(tokio::time::sleep(Duration::from_secs(2)))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_plugin_does_not_hold_the_point() -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (server, first, second, _census) = two_worlds(&folder).await?;
        server
            .plugin_manager
            .register_blocking::<PlayerChangeWorldEvent, _>(
                Arc::new(Slow),
                EventPriority::Normal,
                None,
            );
        let (player, _peer) = test_support::java_sound_recipient(&server, &first, "Waited")?;

        let moving = transfer(&player, &second);
        tokio::time::sleep(Duration::from_millis(200)).await;
        server.save_points.request();
        tokio::time::timeout(Duration::from_secs(1), SavePoints::copy(&server)).await?;

        assert!(!moving.is_finished());
        assert!(moving.await?);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn terrain_still_to_be_made_does_not_hold_the_point()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (server, first, second, _census) = two_worlds(&folder).await?;
        let (player, _peer) = test_support::java_sound_recipient(&server, &first, "Explorer")?;

        let (moved, far) = (player.clone(), second.clone());
        let moving = tokio::spawn(async move {
            moved
                .teleport_world_with_vehicle(
                    TeleportTransition::absolute(
                        far,
                        Vector3::new(10_000.5, 80.0, 10_000.5),
                        None,
                        None,
                    ),
                    TeleportCause::Plugin,
                    None,
                    PointGate::Wait,
                )
                .await
        });
        tokio::task::yield_now().await;
        server.save_points.request();
        tokio::time::timeout(Duration::from_secs(1), SavePoints::copy(&server)).await?;

        assert!(moving.await?);
        Ok(())
    }
}
