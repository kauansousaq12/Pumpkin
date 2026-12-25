use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures::future::join_all;
use pumpkin_util::math::vector2::Vector2;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use tokio::sync::{OnceCell, mpsc};
use tracing::error;
use xxhash_rust::xxh64::xxh64;

use crate::{
    chunk::{
        ChunkReadingError, ChunkWritingError,
        format::{
            anvil::{AnvilRegion, CHUNK_COUNT, SingleChunkDataSerializer},
            linear::LinearV2File,
            pump::PumpFile,
        },
    },
    level::LevelFolder,
};

use super::{FileIO, LoadedData, RegionFile, region_chunk_index, region_of, run_cpu, run_io};

/// A region nobody touched for this long is closed, once its staged chunks are written.
const REGION_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

pub trait PathFromLevelFolder {
    fn file_path(folder: &LevelFolder, file_name: &str) -> PathBuf;
}

type Queue<'a, D> = std::sync::MutexGuard<'a, FxHashMap<usize, Arc<D>>>;

struct RegionState<R> {
    file: R,
    staged_since: Option<Instant>,
    /// Set on a save or deletion and cleared only by a successful syncing flush.
    needs_sync: bool,
}

struct RegionEntry<R, D> {
    path: PathBuf,
    region: Vector2<i32>,
    pending: Mutex<FxHashMap<usize, Arc<D>>>,
    /// What the running save point writes: queued chunks as they were at its copy.
    sealed: Mutex<FxHashMap<usize, Arc<D>>>,
    save_lock: tokio::sync::Mutex<()>,
    state: OnceCell<RwLock<RegionState<R>>>,
    /// xxh64 of the NBT last read or staged for each chunk, 0 when unknown. Saving a chunk whose
    /// NBT hashes the same is skipped, which catches chunks marked dirty without a real change.
    hashes: Box<[AtomicU64]>,
    /// Milliseconds since the manager was created.
    last_used: AtomicU64,
}

impl<R: RegionFile, D> RegionEntry<R, D> {
    fn new(now: u64, path: PathBuf, region: Vector2<i32>) -> Self {
        Self {
            path,
            region,
            pending: Mutex::new(FxHashMap::default()),
            sealed: Mutex::new(FxHashMap::default()),
            save_lock: tokio::sync::Mutex::new(()),
            state: OnceCell::new(),
            hashes: (0..CHUNK_COUNT).map(|_| AtomicU64::new(0)).collect(),
            last_used: AtomicU64::new(now),
        }
    }

    async fn open(&self) -> Result<(), ChunkReadingError> {
        self.state
            .get_or_try_init(|| async {
                let path = self.path.clone();
                let region = self.region;
                let file = run_io(move || R::open(&path, region)).await.map_err(|_| {
                    ChunkReadingError::IoError(std::io::Error::other("region open task failed"))
                })??;
                Ok(RwLock::new(RegionState {
                    file,
                    staged_since: None,
                    needs_sync: false,
                }))
            })
            .await
            .map(|_| ())
    }

    /// Only valid after `open` succeeded.
    fn state(&self) -> Option<&RwLock<RegionState<R>>> {
        self.state.get()
    }

    /// The two queues, always locked in this order. `pending` is newer than `sealed`.
    fn queues(&self) -> (Queue<'_, D>, Queue<'_, D>) {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sealed = self
            .sealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (pending, sealed)
    }

    fn queued(&self, index: usize) -> Option<Arc<D>> {
        let (pending, sealed) = self.queues();
        pending.get(&index).or_else(|| sealed.get(&index)).cloned()
    }

    /// Moves everything queued into the set the save point writes.
    fn seal(&self) {
        let (mut pending, mut sealed) = self.queues();
        sealed.extend(pending.drain());
    }

    fn has_pending_writes(&self, include_unsynced: bool) -> bool {
        let queued = {
            let (pending, sealed) = self.queues();
            !pending.is_empty() || !sealed.is_empty()
        };
        queued
            || self.state().is_some_and(|state| {
                let state = state
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.file.has_staged() || (include_unsynced && state.needs_sync)
            })
    }

    fn flush(&self, sync: bool, only_due: bool) -> std::io::Result<()> {
        let Some(state) = self.state() else {
            return Ok(());
        };
        let mut state = state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if only_due
            && state
                .staged_since
                .is_none_or(|since| since.elapsed() < R::FLUSH_DELAY)
        {
            return Ok(());
        }
        state.file.flush(sync)?;
        if sync {
            state.needs_sync = false;
        }
        state.staged_since = None;
        Ok(())
    }
}

impl<R: RegionFile, D: SingleChunkDataSerializer> RegionEntry<R, D> {
    async fn read_pending(
        &self,
        chunks: &mut Vec<Vector2<i32>>,
    ) -> Vec<LoadedData<Arc<D>, ChunkReadingError>> {
        let mut pending_chunks = Vec::new();
        chunks.retain(|pos| {
            self.queued(region_chunk_index(*pos)).is_none_or(|chunk| {
                pending_chunks.push((*pos, chunk));
                false
            })
        });
        if pending_chunks.is_empty() {
            return Vec::new();
        }
        let positions: Vec<_> = pending_chunks.iter().map(|(pos, _)| *pos).collect();
        run_cpu(move || {
            pending_chunks
                .into_par_iter()
                .map(|(pos, chunk)| {
                    // Loading consumes entity and block-entity NBT; keep the retry source intact.
                    let loaded = R::serialize_chunk(&*chunk)
                        .map_err(|err| {
                            ChunkReadingError::IoError(std::io::Error::other(err.to_string()))
                        })
                        .and_then(|nbt| D::from_bytes(&nbt, pos));
                    match loaded {
                        Ok(chunk) => LoadedData::Loaded(Arc::new(chunk)),
                        Err(err) => LoadedData::Error((pos, err)),
                    }
                })
                .collect()
        })
        .await
        .unwrap_or_else(|err| {
            positions
                .into_iter()
                .map(|pos| {
                    LoadedData::Error((
                        pos,
                        ChunkReadingError::IoError(std::io::Error::other(err.to_string())),
                    ))
                })
                .collect()
        })
    }

    /// Writes everything queued, sealed or not.
    async fn save_pending(self: &Arc<Self>, config: R::Config) -> Result<(), ChunkWritingError> {
        let _save = self.save_lock.lock().await;
        {
            let (mut pending, mut sealed) = self.queues();
            for (index, chunk) in sealed.drain() {
                pending.entry(index).or_insert(chunk);
            }
        }
        let queue = &self.pending;
        if queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
        {
            return Ok(());
        }
        self.open().await.map_err(|err| match err {
            ChunkReadingError::IoError(err) => ChunkWritingError::IoError(err),
            err => ChunkWritingError::IoError(std::io::Error::other(err.to_string())),
        })?;
        let chunks = std::mem::take(
            &mut *queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let retry = chunks.clone();
        let entry = self.clone();
        let encoded = run_cpu(move || {
            chunks
                .into_par_iter()
                .map(|(index, chunk)| {
                    // A mutation during serialization must mark the chunk dirty again.
                    chunk.mark_dirty(false);
                    let nbt = R::serialize_chunk(&*chunk)
                        .map_err(|err| ChunkWritingError::ChunkSerializingError(err.to_string()))?;
                    let hash = xxh64(&nbt, 0);
                    if entry.hashes[index].load(Ordering::Relaxed) == hash {
                        return Ok(None);
                    }
                    R::encode_chunk(nbt, &config).map(|chunk| Some((index, hash, chunk)))
                })
                .collect::<Vec<_>>()
        })
        .await;
        let entry = self.clone();
        let staged = match encoded {
            Ok(encoded) => {
                run_io(move || {
                    let Some(state) = entry.state() else {
                        return Ok(());
                    };
                    let mut state = state
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let mut error = None;
                    for chunk in encoded {
                        match chunk {
                            Ok(Some((index, hash, chunk))) => {
                                state.file.stage_chunk(index, chunk);
                                entry.hashes[index].store(hash, Ordering::Relaxed);
                            }
                            Ok(None) => {}
                            Err(err) => {
                                error.get_or_insert(err);
                            }
                        }
                    }
                    // A failed flush leaves staged chunks even if every retry hash matched.
                    if state.file.has_staged() {
                        state.needs_sync = true;
                        state.staged_since.get_or_insert_with(Instant::now);
                        if R::FLUSH_DELAY.is_zero() {
                            state
                                .file
                                .flush(false)
                                .map_err(ChunkWritingError::IoError)?;
                            state.staged_since = None;
                        }
                    }
                    error.map_or(Ok(()), Err)
                })
                .await
            }
            Err(err) => Err(err),
        };
        let result = staged.unwrap_or_else(|_| {
            Err(ChunkWritingError::IoError(std::io::Error::other(
                "chunk save task failed",
            )))
        });
        if result.is_err() {
            let mut pending = queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (index, chunk) in retry {
                chunk.mark_dirty(true);
                // A later save may already have queued a newer chunk at this position.
                pending.entry(index).or_insert(chunk);
            }
        }
        result
    }
}

/// Loads and saves chunks of one storage (block chunks or entity chunks) through a cache of open
/// region files.
///
/// Saving only touches the chunks that changed: the region stays open between saves, chunks
/// whose NBT did not change are skipped, and the region format decides how much of the file a
/// flush rewrites. All file access and compression runs on blocking or Rayon threads.
pub struct ChunkFileManager<R: RegionFile, D> {
    regions: Mutex<RegionCache<R, D>>,
    config: R::Config,
    created: Instant,
    /// Saves only queue; the files change at save points alone.
    hold: AtomicBool,
}

type RegionCache<R, D> = FxHashMap<Vector2<i32>, Arc<RegionEntry<R, D>>>;

impl<R: RegionFile, D: SingleChunkDataSerializer> ChunkFileManager<R, D> {
    pub fn new(config: R::Config) -> Self {
        Self {
            regions: Mutex::new(FxHashMap::default()),
            config,
            created: Instant::now(),
            hold: AtomicBool::new(false),
        }
    }

    fn now(&self) -> u64 {
        self.created.elapsed().as_millis() as u64
    }

    fn entry(&self, region: Vector2<i32>, path: PathBuf) -> Arc<RegionEntry<R, D>> {
        let now = self.now();
        let mut regions = self
            .regions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = regions
            .entry(region)
            .or_insert_with(|| Arc::new(RegionEntry::new(now, path, region)));
        entry.last_used.store(now, Ordering::Relaxed);
        entry.clone()
    }

    fn entries(&self) -> Vec<Arc<RegionEntry<R, D>>> {
        self.regions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// Idle or over-capacity regions with no staged chunks or operation in flight.
    fn eviction_candidates(&self) -> Vec<Arc<RegionEntry<R, D>>> {
        let now = self.now();
        let idle_ms = REGION_IDLE_TIMEOUT.as_millis() as u64;
        let regions = self
            .regions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // The map holds the only reference while nothing uses the entry, and new references are
        // only handed out under this lock.
        let mut closable: Vec<_> = regions
            .values()
            .filter(|entry| Arc::strong_count(entry) == 1 && !entry.has_pending_writes(false))
            .map(|entry| (entry, entry.last_used.load(Ordering::Relaxed)))
            .collect();
        closable.sort_unstable_by_key(|(_, last_used)| *last_used);

        let over_capacity = regions.len().saturating_sub(R::CACHE_CAPACITY);
        closable
            .into_iter()
            .enumerate()
            .take_while(|(i, (_, last_used))| {
                *i < over_capacity || now.saturating_sub(*last_used) >= idle_ms
            })
            .map(|(_, (entry, _))| entry.clone())
            .collect()
    }

    fn close_flushed(&self, flushed: Vec<Arc<RegionEntry<R, D>>>) {
        let mut regions = self
            .regions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for entry in flushed {
            // A save may have finished after the sync and released its reference.
            if Arc::strong_count(&entry) == 2 && !entry.has_pending_writes(true) {
                regions.remove(&entry.region);
            }
        }
    }

    fn held(&self) -> bool {
        self.hold.load(Ordering::Acquire)
    }

    fn set_hold(&self, hold: bool) {
        self.hold.store(hold, Ordering::Release);
    }

    /// Whether a save of this chunk is waiting in memory.
    fn is_queued(&self, pos: Vector2<i32>) -> bool {
        let entry = self
            .regions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&region_of(pos))
            .cloned();
        entry.is_some_and(|entry| entry.queued(region_chunk_index(pos)).is_some())
    }

    /// Adds the copies and seals everything queued as the next save point, without
    /// touching the disk. Returns how many chunks that point will write.
    fn stage(&self, folder: &LevelFolder, chunks: Vec<(Vector2<i32>, Arc<D>)>) -> usize
    where
        D: PathFromLevelFolder,
    {
        let held: usize = self.entries().iter().map(|e| e.queues().0.len()).sum();
        tracing::info!("MEDIR held={held} dirty_loaded={}", chunks.len());
        for (pos, chunk) in chunks {
            let region = region_of(pos);
            let entry = self.entry(region, D::file_path(folder, &R::file_name(region)));
            entry
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(region_chunk_index(pos), chunk);
        }
        self.entries()
            .iter()
            .map(|entry| {
                entry.seal();
                entry.queues().1.len()
            })
            .sum()
    }

    /// The NBT of every sealed chunk that differs from what is on disk. The chunks stay
    /// sealed until [`Self::apply`] has written them.
    async fn prepare(&self) -> Result<Vec<(Vector2<i32>, Bytes)>, ChunkWritingError> {
        let mut records = Vec::new();
        for entry in self.entries() {
            let _save = entry.save_lock.lock().await;
            let sealed: Vec<_> = entry
                .queues()
                .1
                .iter()
                .map(|(index, chunk)| (*index, chunk.clone()))
                .collect();
            if sealed.is_empty() {
                continue;
            }
            let hashes = entry.clone();
            let changed = run_cpu(move || {
                sealed
                    .into_par_iter()
                    .map(|(index, chunk)| {
                        let nbt = R::serialize_chunk(&*chunk).map_err(|err| {
                            ChunkWritingError::ChunkSerializingError(err.to_string())
                        })?;
                        let same = hashes.hashes[index].load(Ordering::Relaxed) == xxh64(&nbt, 0);
                        let pos = Vector2::new(
                            hashes.region.x * 32 + (index % 32) as i32,
                            hashes.region.y * 32 + (index / 32) as i32,
                        );
                        Ok((!same).then_some((pos, nbt)))
                    })
                    .collect::<Result<Vec<_>, ChunkWritingError>>()
            })
            .await
            .map_err(|err| ChunkWritingError::IoError(std::io::Error::other(err.to_string())))??;
            records.extend(changed.into_iter().flatten());
        }
        Ok(records)
    }

    /// Writes and syncs `records`, then drops the sealed chunks. Applying twice is harmless.
    async fn apply(
        &self,
        folder: &LevelFolder,
        records: &[(Vector2<i32>, Bytes)],
    ) -> Result<(), ChunkWritingError>
    where
        D: PathFromLevelFolder,
    {
        let mut regions: FxHashMap<Vector2<i32>, Vec<(usize, Bytes)>> = FxHashMap::default();
        for (pos, nbt) in records {
            regions
                .entry(region_of(*pos))
                .or_default()
                .push((region_chunk_index(*pos), nbt.clone()));
        }
        let writes = regions.into_iter().map(|(region, chunks)| {
            let entry = self.entry(region, D::file_path(folder, &R::file_name(region)));
            let config = self.config.clone();
            async move {
                let _save = entry.save_lock.lock().await;
                entry.open().await.map_err(|err| {
                    ChunkWritingError::IoError(std::io::Error::other(err.to_string()))
                })?;
                let writer = entry.clone();
                run_cpu(move || {
                    let encoded = chunks
                        .into_par_iter()
                        .map(|(index, nbt)| {
                            let hash = xxh64(&nbt, 0);
                            R::encode_chunk(nbt, &config).map(|chunk| (index, hash, chunk))
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    let Some(state) = writer.state() else {
                        return Ok(());
                    };
                    let mut state = state
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let mut hashes = Vec::with_capacity(encoded.len());
                    for (index, hash, chunk) in encoded {
                        state.file.stage_chunk(index, chunk);
                        hashes.push((index, hash));
                    }
                    state.needs_sync = true;
                    state.file.flush(true).map_err(ChunkWritingError::IoError)?;
                    state.needs_sync = false;
                    state.staged_since = None;
                    for (index, hash) in hashes {
                        writer.hashes[index].store(hash, Ordering::Relaxed);
                    }
                    Ok(())
                })
                .await
                .map_err(|err| ChunkWritingError::IoError(std::io::Error::other(err.to_string())))?
            }
        });
        join_all(writes)
            .await
            .into_iter()
            .collect::<Result<(), _>>()?;
        // Writes that happened outside the point, explicit ones, still need their sync.
        let entries = self.entries();
        for entry in &entries {
            entry.queues().1.clear();
        }
        run_io(move || {
            entries
                .iter()
                .try_for_each(|entry| entry.flush(true, false))
        })
        .await
        .map_err(|err| ChunkWritingError::IoError(std::io::Error::other(err.to_string())))?
        .map_err(ChunkWritingError::IoError)
    }

    async fn sync_regions(&self, positions: &[Vector2<i32>]) -> Result<(), ChunkWritingError> {
        let regions: rustc_hash::FxHashSet<_> = positions.iter().copied().map(region_of).collect();
        let entries: Vec<_> = self
            .entries()
            .into_iter()
            .filter(|entry| regions.contains(&entry.region))
            .collect();
        for entry in &entries {
            // An explicit durable save writes even while saves are held.
            entry.save_pending(self.config.clone()).await?;
        }
        run_io(move || {
            entries
                .iter()
                .try_for_each(|entry| entry.flush(true, false))
        })
        .await
        .map_err(|err| ChunkWritingError::IoError(std::io::Error::other(err.to_string())))?
        .map_err(ChunkWritingError::IoError)
    }

    async fn flush_entries(
        &self,
        mut entries: Vec<Arc<RegionEntry<R, D>>>,
        sync: bool,
    ) -> Vec<Arc<RegionEntry<R, D>>> {
        if entries.is_empty() {
            return entries;
        }
        join_all(entries.iter().map(|entry| async {
            if let Err(err) = entry.save_pending(self.config.clone()).await {
                error!("Failed saving pending chunks: {err}");
            }
        }))
        .await;
        run_io(move || {
            entries.retain(|entry| match entry.flush(sync, !sync) {
                Ok(()) => sync,
                Err(err) => {
                    error!("Failed writing region file: {err}");
                    false
                }
            });
            entries
        })
        .await
        .unwrap_or_else(|_| {
            error!("Region flush task failed");
            Vec::new()
        })
    }
}

impl<R, D> FileIO for ChunkFileManager<R, D>
where
    R: RegionFile,
    D: SingleChunkDataSerializer + PathFromLevelFolder,
{
    type Data = Arc<D>;

    async fn fetch_chunks<'a>(
        &'a self,
        folder: &'a LevelFolder,
        chunk_coords: &'a [Vector2<i32>],
        stream: mpsc::Sender<LoadedData<Self::Data, ChunkReadingError>>,
    ) {
        let mut regions_chunks: FxHashMap<Vector2<i32>, Vec<Vector2<i32>>> = FxHashMap::default();
        for at in chunk_coords {
            regions_chunks.entry(region_of(*at)).or_default().push(*at);
        }

        let region_tasks = regions_chunks.into_iter().map(|(region, chunks)| {
            let stream = stream.clone();
            async move {
                let path = D::file_path(folder, &R::file_name(region));
                let entry = self.entry(region, path.clone());
                let save = entry.save_lock.lock().await;
                let mut disk_chunks = chunks;
                for loaded in entry.read_pending(&mut disk_chunks).await {
                    if stream.send(loaded).await.is_err() {
                        return;
                    }
                }
                if disk_chunks.is_empty() {
                    return;
                }
                if let Err(err) = entry.open().await {
                    error!("Failed to open region file {}: {err}", path.display());
                    for pos in disk_chunks {
                        let err = ChunkReadingError::IoError(std::io::Error::other(
                            "region file could not be opened",
                        ));
                        if stream.send(LoadedData::Error((pos, err))).await.is_err() {
                            return;
                        }
                    }
                    return;
                }

                let read_entry = entry.clone();
                let Ok(raw_chunks) = run_io(move || {
                    let Some(state) = read_entry.state() else {
                        return Vec::new();
                    };
                    let state = state
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    disk_chunks
                        .into_iter()
                        .map(|pos| (pos, state.file.read_chunk(region_chunk_index(pos))))
                        .collect::<Vec<_>>()
                })
                .await
                else {
                    error!("Region read task failed for {}", path.display());
                    return;
                };
                drop(save);

                let (tx, mut rx) = mpsc::channel(raw_chunks.len().max(1));
                rayon::spawn(move || {
                    raw_chunks.into_par_iter().for_each(|(pos, nbt)| {
                        let loaded = match nbt {
                            Ok(None) => LoadedData::Missing(pos),
                            Ok(Some(raw)) => match R::decode_chunk(raw) {
                                Err(err) => LoadedData::Error((pos, err)),
                                Ok(nbt) => {
                                    // Keep a hash a concurrent save already recorded.
                                    let _ = entry.hashes[region_chunk_index(pos)].compare_exchange(
                                        0,
                                        xxh64(&nbt, 0),
                                        Ordering::Relaxed,
                                        Ordering::Relaxed,
                                    );
                                    match D::from_bytes(&nbt, pos) {
                                        Ok(chunk) => LoadedData::Loaded(Arc::new(chunk)),
                                        Err(err) => LoadedData::Error((pos, err)),
                                    }
                                }
                            },
                            Err(err) => LoadedData::Error((pos, err)),
                        };
                        let _ = tx.blocking_send(loaded);
                    });
                });

                while let Some(item) = rx.recv().await {
                    if stream.send(item).await.is_err() {
                        return;
                    }
                }
            }
        });

        join_all(region_tasks).await;
    }

    async fn save_chunks<'a>(
        &'a self,
        folder: &'a LevelFolder,
        chunks_data: Vec<(Vector2<i32>, Self::Data)>,
    ) -> Result<(), ChunkWritingError> {
        let mut entries = FxHashMap::default();
        for (pos, chunk) in chunks_data {
            if chunk.is_dirty() {
                let region = region_of(pos);
                let entry = entries.entry(region).or_insert_with(|| {
                    self.entry(region, D::file_path(folder, &R::file_name(region)))
                });
                entry
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(region_chunk_index(pos), chunk);
            }
        }

        if self.held() {
            // Queued counts as saved. The save point copies every queued chunk still loaded,
            // so a change that races with this is not lost.
            for entry in entries.values() {
                for chunk in entry.queues().0.values() {
                    chunk.mark_dirty(false);
                }
            }
            return Ok(());
        }
        let results = join_all(
            entries
                .values()
                .map(|entry| entry.save_pending(self.config.clone())),
        )
        .await;
        results.into_iter().find(Result::is_err).unwrap_or(Ok(()))
    }

    async fn flush_due(&self) {
        if self.held() {
            // Only closes regions with nothing to write.
            self.close_flushed(self.eviction_candidates());
            return;
        }
        self.flush_entries(self.entries(), false).await;
        let flushed = self.flush_entries(self.eviction_candidates(), true).await;
        self.close_flushed(flushed);
    }

    async fn flush_all(&self) {
        if self.held() {
            return;
        }
        let flushed = self.flush_entries(self.entries(), true).await;
        self.close_flushed(flushed);
    }

    async fn is_chunk_generated(&self, folder: &LevelFolder, coord: Vector2<i32>) -> bool {
        let region = region_of(coord);
        let index = region_chunk_index(coord);
        let path = D::file_path(folder, &R::file_name(region));

        let cached = self
            .regions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&region)
            .cloned();

        let entry = if let Some(entry) = cached {
            if entry.queued(index).is_some() {
                return true;
            }
            if entry.state().is_none() && !path.exists() {
                return false;
            }
            entry
        } else {
            if !path.exists() {
                return false;
            }
            self.entry(region, path)
        };

        let _save = entry.save_lock.lock().await;
        if entry
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&index)
        {
            return true;
        }
        if entry.open().await.is_err() {
            return false;
        }
        entry.state().is_some_and(|state| {
            state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .file
                .has_chunk(index)
        })
    }

    async fn delete_chunk(&self, folder: &LevelFolder, coord: Vector2<i32>) -> bool {
        let region = region_of(coord);
        let index = region_chunk_index(coord);
        let path = D::file_path(folder, &R::file_name(region));

        let cached = self
            .regions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&region)
            .cloned();

        let entry = if let Some(entry) = cached {
            entry
        } else {
            if !path.exists() {
                return false;
            }
            self.entry(region, path.clone())
        };

        let _save = entry.save_lock.lock().await;
        let removed_pending = entry
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&index)
            .is_some();
        entry.hashes[index].store(0, Ordering::Relaxed);

        if entry.state().is_none() && !path.exists() {
            return removed_pending;
        }
        if let Err(err) = entry.open().await {
            error!("Failed to open region file {}: {err}", path.display());
            return removed_pending;
        }

        let delete_entry = entry.clone();
        let deleted_from_file = run_io(move || {
            let Some(state) = delete_entry.state() else {
                return false;
            };
            let mut state = state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let result = state.file.delete_chunk(index);
            state.needs_sync |= !matches!(result, Ok(false));
            match result {
                Ok(deleted) => {
                    if deleted && state.file.has_staged() {
                        state.staged_since.get_or_insert_with(Instant::now);
                    }
                    deleted
                }
                Err(err) => {
                    error!("Failed deleting chunk at index {index}: {err}");
                    false
                }
            }
        })
        .await
        .unwrap_or(false);

        removed_pending || deleted_from_file
    }
}

pub enum LevelFileIO<D> {
    Linear(ChunkFileManager<LinearV2File, D>),
    Anvil(ChunkFileManager<AnvilRegion, D>),
    Pump(ChunkFileManager<PumpFile, D>),
}

impl<D: SingleChunkDataSerializer + PathFromLevelFolder> LevelFileIO<D> {
    pub(crate) fn set_hold(&self, hold: bool) {
        match self {
            Self::Linear(io) => io.set_hold(hold),
            Self::Anvil(io) => io.set_hold(hold),
            Self::Pump(io) => io.set_hold(hold),
        }
    }

    pub(crate) fn is_held(&self) -> bool {
        match self {
            Self::Linear(io) => io.held(),
            Self::Anvil(io) => io.held(),
            Self::Pump(io) => io.held(),
        }
    }

    pub(crate) fn is_queued(&self, pos: Vector2<i32>) -> bool {
        match self {
            Self::Linear(io) => io.is_queued(pos),
            Self::Anvil(io) => io.is_queued(pos),
            Self::Pump(io) => io.is_queued(pos),
        }
    }

    pub(crate) fn stage(&self, folder: &LevelFolder, chunks: Vec<(Vector2<i32>, Arc<D>)>) -> usize {
        match self {
            Self::Linear(io) => io.stage(folder, chunks),
            Self::Anvil(io) => io.stage(folder, chunks),
            Self::Pump(io) => io.stage(folder, chunks),
        }
    }

    pub(crate) async fn prepare(&self) -> Result<Vec<(Vector2<i32>, Bytes)>, ChunkWritingError> {
        match self {
            Self::Linear(io) => io.prepare().await,
            Self::Anvil(io) => io.prepare().await,
            Self::Pump(io) => io.prepare().await,
        }
    }

    pub(crate) async fn apply(
        &self,
        folder: &LevelFolder,
        records: &[(Vector2<i32>, Bytes)],
    ) -> Result<(), ChunkWritingError> {
        match self {
            Self::Linear(io) => io.apply(folder, records).await,
            Self::Anvil(io) => io.apply(folder, records).await,
            Self::Pump(io) => io.apply(folder, records).await,
        }
    }

    pub(crate) async fn sync_regions(
        &self,
        positions: &[Vector2<i32>],
    ) -> Result<(), ChunkWritingError> {
        match self {
            Self::Linear(io) => io.sync_regions(positions).await,
            Self::Anvil(io) => io.sync_regions(positions).await,
            Self::Pump(io) => io.sync_regions(positions).await,
        }
    }
}

impl<D> FileIO for LevelFileIO<D>
where
    D: SingleChunkDataSerializer + PathFromLevelFolder,
{
    type Data = Arc<D>;

    async fn fetch_chunks<'a>(
        &'a self,
        folder: &'a LevelFolder,
        chunk_coords: &'a [Vector2<i32>],
        stream: mpsc::Sender<LoadedData<Self::Data, ChunkReadingError>>,
    ) {
        match self {
            Self::Linear(io) => io.fetch_chunks(folder, chunk_coords, stream).await,
            Self::Anvil(io) => io.fetch_chunks(folder, chunk_coords, stream).await,
            Self::Pump(io) => io.fetch_chunks(folder, chunk_coords, stream).await,
        }
    }

    async fn save_chunks<'a>(
        &'a self,
        folder: &'a LevelFolder,
        chunks_data: Vec<(Vector2<i32>, Self::Data)>,
    ) -> Result<(), ChunkWritingError> {
        match self {
            Self::Linear(io) => io.save_chunks(folder, chunks_data).await,
            Self::Anvil(io) => io.save_chunks(folder, chunks_data).await,
            Self::Pump(io) => io.save_chunks(folder, chunks_data).await,
        }
    }

    async fn flush_due(&self) {
        match self {
            Self::Linear(io) => io.flush_due().await,
            Self::Anvil(io) => io.flush_due().await,
            Self::Pump(io) => io.flush_due().await,
        }
    }

    async fn flush_all(&self) {
        match self {
            Self::Linear(io) => io.flush_all().await,
            Self::Anvil(io) => io.flush_all().await,
            Self::Pump(io) => io.flush_all().await,
        }
    }

    async fn is_chunk_generated(&self, folder: &LevelFolder, coord: Vector2<i32>) -> bool {
        match self {
            Self::Linear(io) => io.is_chunk_generated(folder, coord).await,
            Self::Anvil(io) => io.is_chunk_generated(folder, coord).await,
            Self::Pump(io) => io.is_chunk_generated(folder, coord).await,
        }
    }

    async fn delete_chunk(&self, folder: &LevelFolder, coord: Vector2<i32>) -> bool {
        match self {
            Self::Linear(io) => io.delete_chunk(folder, coord).await,
            Self::Anvil(io) => io.delete_chunk(folder, coord).await,
            Self::Pump(io) => io.delete_chunk(folder, coord).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::{ChunkEntityData, ChunkSerializingError, io::Dirtiable};
    use bytes::Bytes;
    use pumpkin_config::chunk::AnvilChunkConfig;
    use std::{path::Path, sync::atomic::AtomicBool};

    fn folder(root: &Path) -> LevelFolder {
        LevelFolder {
            root_folder: root.into(),
            dim_folder: root.into(),
            region_folder: root.join("region"),
            entities_folder: root.join("entities"),
            poi_folder: root.join("poi"),
        }
    }

    fn entity_chunk(x: i32) -> ChunkEntityData {
        ChunkEntityData {
            x,
            z: 0,
            data: Mutex::new(Vec::new()),
            live: AtomicBool::new(false),
            taken: false.into(),
            dirty: AtomicBool::new(true),
            read_failed: AtomicBool::new(false),
        }
    }

    struct FallibleChunk {
        chunk: ChunkEntityData,
        bytes: Bytes,
        fail: AtomicBool,
    }

    impl FallibleChunk {
        fn new(x: i32, fail: bool) -> Self {
            let chunk = entity_chunk(x);
            Self {
                // Reuse identical bytes across retries regardless of NBT compound key order.
                bytes: chunk.to_bytes().unwrap(),
                chunk,
                fail: AtomicBool::new(fail),
            }
        }
    }

    impl Dirtiable for FallibleChunk {
        fn is_dirty(&self) -> bool {
            self.chunk.is_dirty()
        }

        fn mark_dirty(&self, flag: bool) {
            self.chunk.mark_dirty(flag);
        }
    }

    impl PathFromLevelFolder for FallibleChunk {
        fn file_path(folder: &LevelFolder, file_name: &str) -> PathBuf {
            ChunkEntityData::file_path(folder, file_name)
        }
    }

    impl SingleChunkDataSerializer for FallibleChunk {
        fn to_bytes(&self) -> Result<Bytes, ChunkSerializingError> {
            if self.fail.load(Ordering::Relaxed) {
                return Err(ChunkSerializingError::ErrorSerializingChunk(
                    pumpkin_nbt::Error::SerdeError("serialization failed".into()),
                ));
            }
            Ok(self.bytes.clone())
        }

        fn from_bytes(bytes: &Bytes, pos: Vector2<i32>) -> Result<Self, ChunkReadingError> {
            Ok(Self {
                chunk: ChunkEntityData::from_bytes(bytes, pos)?,
                bytes: bytes.clone(),
                fail: AtomicBool::new(false),
            })
        }

        fn position(&self) -> (i32, i32) {
            self.chunk.position()
        }
    }

    #[tokio::test]
    async fn read_failed_entity_chunk_is_not_saved() {
        let dir = tempfile::TempDir::new().unwrap();
        let folder = folder(dir.path());
        let entities = &folder.entities_folder;
        let manager =
            ChunkFileManager::<AnvilRegion, ChunkEntityData>::new(AnvilChunkConfig::default());

        let chunk = Arc::new(entity_chunk(0));
        let mut entity = pumpkin_nbt::compound::NbtCompound::new();
        entity.put_string("id", "minecraft:item".into());
        entity.put_int("Age", 123);
        chunk.data.lock().unwrap().push(entity);
        manager
            .save_chunks(&folder, vec![(Vector2::new(0, 0), chunk)])
            .await
            .unwrap();
        manager.flush_all().await;

        let path = entities.join("r.0.0.mca");
        let stored = std::fs::read(&path).unwrap();

        let placeholder = entity_chunk(0);
        placeholder.read_failed.store(true, Ordering::Relaxed);
        manager
            .save_chunks(&folder, vec![(Vector2::new(0, 0), Arc::new(placeholder))])
            .await
            .unwrap();
        manager.flush_all().await;

        assert_eq!(std::fs::read(path).unwrap(), stored);
    }

    #[tokio::test]
    async fn writes_after_sync_keep_region_open_until_next_sync() {
        let dir = tempfile::TempDir::new().unwrap();
        let folder = folder(dir.path());
        let manager =
            ChunkFileManager::<AnvilRegion, ChunkEntityData>::new(AnvilChunkConfig::default());
        let save = |x| {
            manager.save_chunks(
                &folder,
                vec![(Vector2::new(x, 0), Arc::new(entity_chunk(x)))],
            )
        };

        save(0).await.unwrap();
        let flushed = manager.flush_entries(manager.entries(), true).await;
        save(1).await.unwrap();
        manager.close_flushed(flushed);
        assert_eq!(manager.entries().len(), 1);

        let flushed = manager.flush_entries(manager.entries(), true).await;
        assert!(manager.delete_chunk(&folder, Vector2::new(1, 0)).await);
        manager.close_flushed(flushed);
        assert_eq!(manager.entries().len(), 1);

        manager.flush_all().await;
        assert!(manager.entries().is_empty());
    }

    #[tokio::test]
    async fn failed_idle_sync_keeps_region_open_for_retry() {
        let dir = tempfile::TempDir::new().unwrap();
        let folder = folder(dir.path());
        let mut manager = ChunkFileManager::<LinearV2File, ChunkEntityData>::new(());
        let pos = Vector2::new(0, 0);
        manager
            .save_chunks(&folder, vec![(pos, Arc::new(entity_chunk(0)))])
            .await
            .unwrap();
        // Write the staged chunk, as a periodic flush would once it is due.
        manager.entries()[0].flush(false, false).unwrap();
        manager.created -= REGION_IDLE_TIMEOUT;

        let path = folder.entities_folder.join(LinearV2File::file_name(pos));
        let moved = dir.path().join("moved");
        std::fs::rename(&path, &moved).unwrap();
        manager.flush_due().await;
        assert_eq!(manager.entries().len(), 1);

        std::fs::rename(moved, path).unwrap();
        manager.flush_due().await;
        assert!(manager.entries().is_empty());
    }

    #[tokio::test]
    async fn retry_flushes_unchanged_staged_chunks() {
        let dir = tempfile::TempDir::new().unwrap();
        let folder = folder(dir.path());
        let manager =
            ChunkFileManager::<AnvilRegion, FallibleChunk>::new(AnvilChunkConfig::default());
        let pos = Vector2::new(0, 0);
        let path = folder.entities_folder.join(AnvilRegion::file_name(pos));
        // Block file creation after open so only the flush fails.
        manager.entry(pos, path.clone()).open().await.unwrap();
        std::fs::create_dir_all(&path).unwrap();
        let chunk = Arc::new(FallibleChunk::new(0, false));
        let save = || manager.save_chunks(&folder, vec![(pos, chunk.clone())]);
        assert!(save().await.is_err());
        assert!(chunk.is_dirty());
        assert!(save().await.is_err());

        std::fs::remove_dir(&path).unwrap();
        save().await.unwrap();
        assert!(!chunk.is_dirty());
        let reopened = AnvilRegion::open(&path, pos).unwrap();
        let nbt = AnvilRegion::decode_chunk(reopened.read_chunk(0).unwrap().unwrap()).unwrap();
        assert_eq!(nbt, chunk.bytes);
    }

    #[tokio::test]
    async fn failed_region_open_retries_unloaded_chunks() {
        let dir = tempfile::TempDir::new().unwrap();
        let folder = folder(dir.path());
        let entities = &folder.entities_folder;
        std::fs::write(entities, b"not a directory").unwrap();
        let manager =
            ChunkFileManager::<AnvilRegion, ChunkEntityData>::new(AnvilChunkConfig::default());
        let chunk = Arc::new(entity_chunk(0));
        let mut entity = pumpkin_nbt::compound::NbtCompound::new();
        entity.put_string("id", "minecraft:item".into());
        entity.put_int("Age", 123);
        chunk.data.lock().unwrap().push(entity.clone());
        assert!(
            manager
                .save_chunks(&folder, vec![(Vector2::new(0, 0), chunk.clone())])
                .await
                .is_err()
        );
        assert!(chunk.is_dirty());
        drop(chunk);
        std::fs::remove_file(entities).unwrap();
        std::fs::create_dir(entities).unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        manager
            .fetch_chunks(&folder, &[Vector2::new(0, 0)], tx)
            .await;
        let Some(LoadedData::Loaded(chunk)) = rx.recv().await else {
            panic!("pending chunk was not returned");
        };
        assert_eq!(
            std::mem::take(&mut *chunk.data.lock().unwrap()),
            vec![entity.clone()]
        );
        drop(chunk);
        manager.flush_all().await;

        let reopened = AnvilRegion::open(&entities.join("r.0.0.mca"), Vector2::new(0, 0)).unwrap();
        let nbt = AnvilRegion::decode_chunk(reopened.read_chunk(0).unwrap().unwrap()).unwrap();
        let chunk = ChunkEntityData::from_bytes(&nbt, Vector2::new(0, 0)).unwrap();
        assert_eq!(*chunk.data.lock().unwrap(), vec![entity]);
    }

    #[tokio::test]
    async fn serialization_failure_preserves_the_rest_of_the_batch() {
        let dir = tempfile::TempDir::new().unwrap();
        let folder = folder(dir.path());
        let manager =
            ChunkFileManager::<AnvilRegion, FallibleChunk>::new(AnvilChunkConfig::default());
        let chunks = [false, true].map(|fail| Arc::new(FallibleChunk::new(i32::from(fail), fail)));
        assert!(
            manager
                .save_chunks(
                    &folder,
                    chunks
                        .iter()
                        .enumerate()
                        .map(|(index, chunk)| (Vector2::new(index as i32, 0), chunk.clone()))
                        .collect(),
                )
                .await
                .is_err()
        );
        let path = folder.entities_folder.join("r.0.0.mca");
        let region = AnvilRegion::open(&path, Vector2::new(0, 0)).unwrap();
        assert!(region.read_chunk(0).unwrap().is_some());
        assert!(chunks[1].is_dirty());
        chunks[1].fail.store(false, Ordering::Relaxed);
        drop(chunks);
        manager.flush_all().await;
        let region = AnvilRegion::open(&path, Vector2::new(0, 0)).unwrap();
        assert!(region.read_chunk(1).unwrap().is_some());
    }

    #[tokio::test]
    async fn chunk_generated_and_deleted_across_lifecycle() {
        let dir = tempfile::TempDir::new().unwrap();
        let folder = folder(dir.path());
        let manager =
            ChunkFileManager::<AnvilRegion, ChunkEntityData>::new(AnvilChunkConfig::default());
        let pos = Vector2::new(3, 5);
        let other_pos = Vector2::new(4, 5);

        assert!(!manager.is_chunk_generated(&folder, pos).await);
        assert!(!folder.entities_folder.join("r.0.0.mca").exists());
        assert!(!manager.delete_chunk(&folder, pos).await);

        let chunk = Arc::new(ChunkEntityData {
            x: pos.x,
            z: pos.y,
            data: Mutex::new(Vec::new()),
            live: AtomicBool::new(false),
            taken: false.into(),
            dirty: AtomicBool::new(true),
            read_failed: AtomicBool::new(false),
        });
        manager
            .save_chunks(&folder, vec![(pos, chunk)])
            .await
            .unwrap();

        assert!(manager.is_chunk_generated(&folder, pos).await);
        assert!(!manager.is_chunk_generated(&folder, other_pos).await);

        assert!(manager.delete_chunk(&folder, pos).await);
        assert!(!manager.is_chunk_generated(&folder, pos).await);
        assert!(!manager.delete_chunk(&folder, pos).await);

        let reopened = AnvilRegion::open(
            &folder.entities_folder.join("r.0.0.mca"),
            Vector2::new(0, 0),
        )
        .unwrap();
        assert!(!reopened.has_chunk(region_chunk_index(pos)));
    }

    #[tokio::test]
    async fn oversized_nbt_write_preserves_existing_chunk_and_neighbor() {
        use crate::chunk::{ChunkData, format::pump::PumpFile};
        use pumpkin_nbt::tag::NbtTag;

        async fn check<R: RegionFile>(config: R::Config) {
            let dir = tempfile::TempDir::new().unwrap();
            let folder = folder(dir.path());
            let manager = ChunkFileManager::<R, ChunkData>::new(config);
            let bad_pos = Vector2::new(0, 0);
            let good_pos = Vector2::new(1, 0);

            let bad = ChunkData::empty_sync(bad_pos.x, bad_pos.y);
            bad.set_custom_data("plugin", "note", NbtTag::String("before".into()));
            let good = ChunkData::empty_sync(good_pos.x, good_pos.y);
            good.set_custom_data("plugin", "note", NbtTag::String("v1".into()));
            manager
                .save_chunks(
                    &folder,
                    vec![(bad_pos, bad.clone()), (good_pos, good.clone())],
                )
                .await
                .unwrap();
            manager.flush_all().await;

            bad.set_custom_data("plugin", "note", NbtTag::String("x".repeat(65_536).into()));
            good.set_custom_data("plugin", "note", NbtTag::String("v2".into()));
            let err = manager
                .save_chunks(
                    &folder,
                    vec![(bad_pos, bad.clone()), (good_pos, good.clone())],
                )
                .await;
            assert!(matches!(
                err,
                Err(ChunkWritingError::ChunkSerializingError(_))
            ));
            assert!(bad.is_dirty());
            manager.flush_all().await;

            let path = folder.region_folder.join(R::file_name(Vector2::new(0, 0)));
            let reopened = R::open(&path, Vector2::new(0, 0)).unwrap();
            let bad_bytes = R::decode_chunk(
                reopened
                    .read_chunk(region_chunk_index(bad_pos))
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            let reloaded_bad = ChunkData::from_bytes(&bad_bytes, bad_pos).unwrap();
            assert_eq!(
                reloaded_bad.get_custom_data("plugin", "note"),
                Some(NbtTag::String("before".into()))
            );
            let good_bytes = R::decode_chunk(
                reopened
                    .read_chunk(region_chunk_index(good_pos))
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            let reloaded_good = ChunkData::from_bytes(&good_bytes, good_pos).unwrap();
            assert_eq!(
                reloaded_good.get_custom_data("plugin", "note"),
                Some(NbtTag::String("v2".into()))
            );
        }

        check::<AnvilRegion>(AnvilChunkConfig::default()).await;
        check::<PumpFile>(()).await;
    }
}
