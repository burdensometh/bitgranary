//! Durable generations, exclusive database handles and read leases.
mod disk;
mod manifest;
mod write;

pub use write::{AppendReport, Checkpoint, Fault};

use crate::bitmap::Bitmap;
use crate::cache::{ArtifactCache, CacheConfig, CacheStats};
use crate::predicate::{self, SegmentPlan, TruthResult};
use crate::segments::{ColumnPage, IndexFile, LiveFile, read_segment};
use crate::{Error, Expr, Generation, Mode, QueryResult, Result, RowId, Schema, Value};
use disk::{Head, Storage};
use manifest::Manifest;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

#[derive(Clone)]
pub struct Engine {
    storage: Arc<Storage>,
    cache: Arc<ArtifactCache>,
    state: Arc<Mutex<State>>,
}

struct State {
    head: Head,
    latest: Arc<Manifest>,
    leases: BTreeMap<Generation, Weak<Manifest>>,
    next_generation: Generation,
}

impl Engine {
    /// Initializes a database location and writes an empty v1 generation.
    /// The cache capacity comes from `BITGRANARY_CACHE_BYTES` when set.
    pub fn create(path: impl AsRef<Path>, schema: Schema) -> Result<Self> {
        Self::create_with_cache(path, schema, CacheConfig::from_env())
    }

    /// Initializes a database location with an explicit artifact cache configuration.
    pub fn create_with_cache(
        path: impl AsRef<Path>,
        schema: Schema,
        cache: CacheConfig,
    ) -> Result<Self> {
        let storage = Storage::create(path.as_ref())?;
        let initial = Manifest::empty(schema);
        storage.write_manifest(&initial)?;
        let head = Head::initial();
        storage.replace_head(&head)?;
        Self::from_storage(storage, head, initial, Arc::new(ArtifactCache::new(cache)))
    }

    /// Opens the generation named by CURRENT and acquires this database's engine lock.
    /// The cache capacity comes from `BITGRANARY_CACHE_BYTES` when set.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_cache(path, CacheConfig::from_env())
    }

    /// Opens a database with an explicit artifact cache configuration.
    pub fn open_with_cache(path: impl AsRef<Path>, cache: CacheConfig) -> Result<Self> {
        let storage = Storage::open(path.as_ref())?;
        let head = storage.read_head()?;
        let latest = storage.load_manifest(head.visible)?;
        Self::from_storage(storage, head, latest, Arc::new(ArtifactCache::new(cache)))
    }

    fn from_storage(
        storage: Storage,
        head: Head,
        latest: Manifest,
        cache: Arc<ArtifactCache>,
    ) -> Result<Self> {
        let next_generation = storage.next_after(head.visible)?;
        Ok(Self {
            storage: Arc::new(storage),
            cache,
            state: Arc::new(Mutex::new(State {
                head,
                latest: Arc::new(latest),
                leases: BTreeMap::new(),
                next_generation,
            })),
        })
    }

    fn state(&self) -> Result<MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| Error::invalid("database state lock is poisoned"))
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        let mut state = self.state()?;
        let manifest = Arc::clone(&state.latest);
        Ok(self.lease(&mut state, manifest))
    }

    pub fn snapshot_at(&self, generation: Generation) -> Result<Snapshot> {
        let mut state = self.state()?;
        let manifest = if generation == state.latest.generation {
            Arc::clone(&state.latest)
        } else if !state.head.retained.contains(&generation) {
            return Err(Error::MissingGeneration(generation));
        } else if let Some(existing) = state.leases.get(&generation).and_then(Weak::upgrade) {
            existing
        } else {
            Arc::new(self.storage.load_manifest(generation)?)
        };
        Ok(self.lease(&mut state, manifest))
    }

    fn lease(&self, state: &mut State, manifest: Arc<Manifest>) -> Snapshot {
        state
            .leases
            .insert(manifest.generation, Arc::downgrade(&manifest));
        Snapshot {
            storage: Arc::clone(&self.storage),
            cache: Arc::clone(&self.cache),
            manifest,
        }
    }

    pub fn retained_generations(&self) -> Result<Vec<Generation>> {
        Ok(self.state()?.head.retained.iter().copied().collect())
    }

    /// Reports how the shared artifact cache is currently used.
    pub fn cache_stats(&self) -> CacheStats {
        self.cache.stats()
    }

    /// Replaces the shared cache capacity in encoded artifact bytes. Lowering it
    /// evicts least-recently-used artifacts immediately; readers that already
    /// hold an artifact keep using it.
    pub fn set_cache_capacity(&self, max_bytes: usize) {
        self.cache.set_capacity(max_bytes);
    }

    pub fn cache_capacity(&self) -> usize {
        self.cache.capacity()
    }

    /// Drops every cached artifact without affecting in-flight readers.
    pub fn clear_cache(&self) {
        self.cache.clear();
    }
}

#[derive(Clone)]
pub struct Snapshot {
    storage: Arc<Storage>,
    cache: Arc<ArtifactCache>,
    manifest: Arc<Manifest>,
}

impl Snapshot {
    pub fn generation(&self) -> Generation {
        self.manifest.generation
    }

    pub fn schema(&self) -> &Schema {
        &self.manifest.schema
    }

    pub fn next_row(&self) -> RowId {
        self.manifest.next_row
    }

    pub(crate) fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub(crate) fn artifacts(&self) -> &Path {
        self.storage.artifacts()
    }

    pub(crate) fn cache(&self) -> &ArtifactCache {
        &self.cache
    }

    /// Reads a segment page through the shared cache, reporting bytes only on a
    /// cache miss.
    pub(crate) fn cached_page(
        &self,
        files: &crate::segments::SegmentFiles,
    ) -> Result<Arc<ColumnPage>> {
        Ok(self.cache.page(self.artifacts(), files, self.schema())?.0)
    }

    /// Reads a live mask through the shared cache.
    pub(crate) fn cached_live(&self, files: &crate::segments::SegmentFiles) -> Result<Arc<Bitmap>> {
        Ok(self.cache.live(self.artifacts(), files)?.0)
    }

    pub fn query(&self, expr: &Expr, mode: Mode) -> Result<QueryResult> {
        let mut report = predicate::execute(self, expr, mode)?;
        let ids = predicate::materialize(&mut report);
        Ok(QueryResult {
            generation: report.generation,
            ids,
            counts: report.counts,
            metrics: report.metrics,
        })
    }

    pub fn explain(&self, expr: &Expr, mode: Mode) -> Result<Vec<SegmentPlan>> {
        predicate::explain(self, expr, mode)
    }

    pub fn classify(&self, expr: &Expr, mode: Mode) -> Result<TruthResult> {
        predicate::classify(self, expr, mode)
    }

    /// Reads a visible row by logical ID. A deleted row has the same visibility as a missing row.
    pub fn row(&self, row: RowId) -> Result<Option<Vec<Value>>> {
        let Some(files) = self.manifest.segment_for(row) else {
            return Ok(None);
        };
        let position = files.position(row).expect("manifest located the interval");
        let live = self.cached_live(files)?;
        if !live.contains(position) {
            return Ok(None);
        }
        let page = self.cached_page(files)?;
        let values = page
            .columns
            .iter()
            .map(|column| column.value(position).map(|cell| cell.into_value()))
            .collect::<Result<_>>()?;
        Ok(Some(values))
    }

    /// Checks data and index semantics in addition to v1 frame and manifest integrity.
    pub fn verify(&self) -> Result<Verification> {
        let mut report = Verification {
            generation: self.generation(),
            ..Verification::default()
        };
        for files in &self.manifest.segments {
            let (page, segment_bytes) = read_segment(self.artifacts(), files, self.schema())?;
            let (live, live_bytes) = LiveFile::read(self.artifacts(), files)?;
            report.segments += 1;
            report.physical_rows += u64::from(files.count);
            report.live_rows += live.cardinality();
            report.segment_bytes += segment_bytes;
            report.live_bytes += live_bytes;
            if let Some(reference) = files.index {
                let column = &page.columns[reference.column];
                let (index, index_bytes) =
                    IndexFile::read(self.artifacts(), files, reference, column)?;
                index.verify(column, &live)?;
                report.indexes += 1;
                report.index_bytes += index_bytes;
                report.index_blocks += index.stats().blocks();
            }
        }
        Ok(report)
    }

    /// Reports how the shared artifact cache is currently used.
    pub fn cache_stats(&self) -> CacheStats {
        self.cache.stats()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Verification {
    pub generation: Generation,
    pub segments: u64,
    pub physical_rows: u64,
    pub live_rows: u64,
    pub indexes: u64,
    pub segment_bytes: u64,
    pub live_bytes: u64,
    pub index_bytes: u64,
    pub index_blocks: u64,
}
