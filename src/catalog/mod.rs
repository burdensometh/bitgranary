//! Durable generations, exclusive database handles and read leases.
mod disk;
mod manifest;
mod write;

pub use write::{AppendReport, Checkpoint, Fault};

use crate::cursor::Retention;
use crate::predicate::{self, SegmentPlan, TruthResult};
use crate::segments::{IndexFile, LiveFile, read_segment};
use crate::{Error, Expr, Generation, Mode, QueryResult, Result, RowId, Schema, Value};
use disk::{Head, Storage};
use manifest::Manifest;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

#[derive(Clone)]
pub struct Engine {
    storage: Arc<Storage>,
    state: Arc<Mutex<State>>,
}

struct State {
    head: Head,
    latest: Arc<Manifest>,
    leases: BTreeMap<Generation, Weak<Manifest>>,
    retentions: BTreeMap<u64, Retention>,
    next_generation: Generation,
}

impl Engine {
    /// Initializes a database location and writes an empty v1 generation.
    pub fn create(path: impl AsRef<Path>, schema: Schema) -> Result<Self> {
        let storage = Storage::create(path.as_ref())?;
        let initial = Manifest::empty(schema);
        storage.write_manifest(&initial)?;
        let head = Head::initial();
        storage.replace_head(&head)?;
        Self::from_storage(storage, head, initial)
    }

    /// Opens the generation named by CURRENT and acquires this database's engine lock.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let storage = Storage::open(path.as_ref())?;
        let head = storage.read_head()?;
        let latest = storage.load_manifest(head.visible)?;
        Self::from_storage(storage, head, latest)
    }

    fn from_storage(storage: Storage, head: Head, latest: Manifest) -> Result<Self> {
        let next_generation = storage.next_after(head.visible)?;
        let retentions = storage
            .retention_inventory()?
            .into_iter()
            .map(|retention| (retention.id(), retention))
            .collect();
        Ok(Self {
            storage: Arc::new(storage),
            state: Arc::new(Mutex::new(State {
                head,
                latest: Arc::new(latest),
                leases: BTreeMap::new(),
                retentions,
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
        let manifest = self.resolve_manifest(&state, generation)?;
        Ok(self.lease(&mut state, manifest))
    }

    fn resolve_manifest(&self, state: &State, generation: Generation) -> Result<Arc<Manifest>> {
        if generation == state.latest.generation {
            Ok(Arc::clone(&state.latest))
        } else if !state.head.retained.contains(&generation) {
            Err(Error::MissingGeneration(generation))
        } else if let Some(existing) = state.leases.get(&generation).and_then(Weak::upgrade) {
            Ok(existing)
        } else {
            Ok(Arc::new(self.storage.load_manifest(generation)?))
        }
    }

    fn lease(&self, state: &mut State, manifest: Arc<Manifest>) -> Snapshot {
        state
            .leases
            .insert(manifest.generation, Arc::downgrade(&manifest));
        Snapshot {
            storage: Arc::clone(&self.storage),
            manifest,
        }
    }

    pub fn retained_generations(&self) -> Result<Vec<Generation>> {
        Ok(self.state()?.head.retained.iter().copied().collect())
    }

    /// Lists the live durable cursor retentions in identifier order.
    pub fn retentions(&self) -> Result<Vec<Retention>> {
        Ok(self.state()?.retentions.values().copied().collect())
    }
}

#[derive(Clone)]
pub struct Snapshot {
    storage: Arc<Storage>,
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
        let (live, _) = LiveFile::read(self.artifacts(), files)?;
        if !live.contains(position) {
            return Ok(None);
        }
        let (page, _) = read_segment(self.artifacts(), files, self.schema())?;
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
