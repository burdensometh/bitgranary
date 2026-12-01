use super::disk::PendingRecord;
use super::{Engine, Manifest, State};
use crate::bitmap::{Bitmap, ColumnIndex};
use crate::maintenance::{
    self, DeleteReport, FileRole, ReclaimableFile, RewriteReport, SweepPlan, SweepReport,
};
use crate::segments::{
    ColumnPage, IndexFile, IndexFileRef, LiveFile, MAX_SEGMENTS, SegmentFiles, read_rows,
    read_segment, write_segment,
};
use crate::{Error, Generation, Result, RowId, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::BufRead;
use std::str::FromStr;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checkpoint {
    BeforeIndex,
    AfterArtifacts,
    BeforePublish,
    AfterPublish,
    BeforeSweep,
    DuringSweep,
}

impl Checkpoint {
    pub fn name(self) -> &'static str {
        match self {
            Self::BeforeIndex => "before-index",
            Self::AfterArtifacts => "after-artifacts",
            Self::BeforePublish => "before-publish",
            Self::AfterPublish => "after-publish",
            Self::BeforeSweep => "before-sweep",
            Self::DuringSweep => "during-sweep",
        }
    }
}

impl fmt::Display for Checkpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for Checkpoint {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        [
            Self::BeforeIndex,
            Self::AfterArtifacts,
            Self::BeforePublish,
            Self::AfterPublish,
            Self::BeforeSweep,
            Self::DuringSweep,
        ]
        .into_iter()
        .find(|point| point.name() == value)
        .ok_or_else(|| Error::invalid(format!("unknown checkpoint {value:?}")))
    }
}

/// A deterministic write boundary. Hooks run under the writer lock and must not reenter the engine.
#[derive(Clone, Copy, Default)]
pub enum Fault<'a> {
    #[default]
    None,
    Interrupt(Checkpoint),
    Hook(&'a dyn Fn(Checkpoint) -> Result<()>),
}

impl Fault<'_> {
    fn reach(self, point: Checkpoint) -> Result<()> {
        match self {
            Self::Interrupt(target) if target == point => Err(Error::Interrupted(point)),
            Self::Hook(hook) => hook(point),
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppendReport {
    pub generation: Generation,
    pub segment: u64,
    pub first_row: RowId,
    pub row_count: u32,
    pub total_bytes_written: u64,
}

impl Engine {
    pub fn append(
        &self,
        rows: Vec<Vec<Value>>,
        index: Option<&str>,
        fault: Fault<'_>,
    ) -> Result<AppendReport> {
        self.append_with(rows, index, fault)
    }

    pub fn ingest(
        &self,
        input: impl BufRead,
        index: Option<&str>,
        fault: Fault<'_>,
    ) -> Result<AppendReport> {
        let schema = self.snapshot()?.schema().clone();
        self.append_with(read_rows(input, &schema)?, index, fault)
    }

    fn append_with(
        &self,
        rows: Vec<Vec<Value>>,
        index: Option<&str>,
        fault: Fault<'_>,
    ) -> Result<AppendReport> {
        let mut state = self.state()?;
        if state.latest.segments.len() == MAX_SEGMENTS {
            return Err(Error::invalid("database has reached the v1 segment limit"));
        }
        let column = index
            .map(|name| state.latest.schema.resolve(name))
            .transpose()?;
        let segment_id = match state.latest.segments.last() {
            Some(last) => last
                .id
                .checked_add(1)
                .ok_or_else(|| Error::invalid("segment space exhausted"))?,
            None => 1,
        };
        let page = ColumnPage::from_rows(
            segment_id,
            state.latest.next_row,
            &state.latest.schema,
            rows,
        )?;
        let mut manifest = next_manifest(&mut state)?;
        let generation = manifest.generation;
        let reference = column.map(|column| IndexFileRef { column, generation });
        let files = SegmentFiles {
            id: segment_id,
            first_row: page.first_row,
            count: page.count,
            created: generation,
            live: generation,
            index: reference,
        };
        let root = self.storage.artifacts();
        let mut written = write_segment(&root.join(files.row_path()), &page)?;
        let live = Bitmap::full(page.count);
        written += LiveFile::write(&root.join(files.live_path()), files.id, generation, &live)?;
        if let Some(reference) = reference {
            fault.reach(Checkpoint::BeforeIndex)?;
            let data = &page.columns[reference.column];
            let posting = ColumnIndex::build(data, &live)?;
            written += IndexFile::write(
                &root.join(files.index_path_for(reference)),
                files.id,
                reference,
                data,
                &posting,
            )?;
        }
        manifest.next_row = files.end();
        manifest.segments.push(files);
        self.publish(&mut state, manifest, fault)?;
        Ok(AppendReport {
            generation,
            segment: segment_id,
            first_row: page.first_row,
            row_count: page.count,
            total_bytes_written: written,
        })
    }

    /// Builds or replaces the optional single v1 index on an existing segment.
    pub fn build_index(
        &self,
        segment: u64,
        column: &str,
        fault: Fault<'_>,
    ) -> Result<RewriteReport> {
        self.build_index_detached(segment, column, fault)?
            .publish(fault)
    }

    /// Starts a single-segment index build that runs while foreground writes continue.
    ///
    /// The immutable index object is prepared under the reserved generation without changing the
    /// visible manifest, so `append`, `ingest`, `delete` and unrelated rewrites may commit in the
    /// meantime. The returned [`PendingRewrite`] must be published or abandoned. A published
    /// rewrite rebases onto the current manifest: it keeps every concurrent append and carries the
    /// segment's current live revision, so rows deleted during the build stay deleted.
    pub fn build_index_detached(
        &self,
        segment: u64,
        column: &str,
        fault: Fault<'_>,
    ) -> Result<PendingRewrite> {
        self.start_index_build(segment, column, None, fault)
    }

    /// Shared detached build. `rewrites` names the column a `rewrite` requires the segment to
    /// still index; `None` is an explicit `build_index` that may target any column.
    fn start_index_build(
        &self,
        segment: u64,
        column: &str,
        rewrites: Option<usize>,
        fault: Fault<'_>,
    ) -> Result<PendingRewrite> {
        let state = self.state()?;
        let (_, files) = state.latest.segment(segment)?;
        let files = files.clone();
        let column = state.latest.schema.resolve(column)?;
        let schema = state.latest.schema.clone();
        drop(state);

        let page = read_segment(self.storage.artifacts(), &files, &schema)?.0;
        let (live, _) = LiveFile::read(self.storage.artifacts(), &files)?;
        let data = &page.columns[column];
        let index = ColumnIndex::build(data, &live)?;
        let previous_bytes = match files.index {
            Some(existing) => fs::metadata(
                self.storage
                    .artifacts()
                    .join(files.index_path_for(existing)),
            )
            .map(|meta| meta.len())
            .unwrap_or(0),
            None => 0,
        };
        fault.reach(Checkpoint::BeforeIndex)?;

        let mut state = self.state()?;
        let reserve = reserve(&mut state)?;
        let generation = reserve.generation;
        let reference = IndexFileRef { column, generation };
        let path = files.index_path_for(reference);
        state.pending.insert(
            generation,
            PendingRecord {
                generation,
                segment: files.id,
                segment_created: files.created,
                column,
            },
        );
        self.persist_pending(&state)?;
        drop(state);
        // Write and sync the object while the catalog lock is free. A catalog change since the
        // build only surfaces when the rewrite is published or queried through `conflict`.
        let artifact_bytes = IndexFile::write(
            &self.storage.artifacts().join(&path),
            files.id,
            reference,
            data,
            &index,
        )?;
        self.storage.sync_artifacts()?;
        Ok(PendingRewrite {
            engine: self.clone(),
            generation,
            segment: files.id,
            created: files.created,
            column,
            expects_column: rewrites,
            reference,
            artifact_bytes,
            previous_bytes,
            layout: index.stats(),
            active: true,
        })
    }

    /// Rewrites one segment's indexed postings without changing its row data.
    ///
    /// This borrows the detached single-segment index build, so it also runs beside other
    /// foreground commits. The live revision is resolved at publication, not at build time.
    pub fn rewrite(&self, segment: u64, fault: Fault<'_>) -> Result<RewriteReport> {
        self.rewrite_detached(segment, fault)?.publish(fault)
    }

    /// Starts a detached rewrite of one segment's posted index. Uses the segment's current
    /// indexed column; see [`Engine::build_index_detached`] for the publication contract.
    pub fn rewrite_detached(&self, segment: u64, fault: Fault<'_>) -> Result<PendingRewrite> {
        let state = self.state()?;
        let (_, files) = state.latest.segment(segment)?;
        let existing = files
            .index
            .ok_or_else(|| Error::invalid("segment has no index to rewrite"))?;
        let column = state.latest.schema.columns()[existing.column]
            .name()
            .to_owned();
        drop(state);
        self.start_index_build(segment, &column, Some(existing.column), fault)
    }

    /// Marks logical rows dead in one segment. A repeated delete is a no-op.
    pub fn delete(&self, rows: &[RowId], fault: Fault<'_>) -> Result<DeleteReport> {
        let mut state = self.state()?;
        if rows.is_empty() {
            return Ok(DeleteReport {
                generation: state.latest.generation,
                removed: 0,
                live_bytes_written: 0,
            });
        }
        let files = state
            .latest
            .segment_for(rows[0])
            .ok_or_else(|| Error::invalid(format!("unknown logical row {}", rows[0])))?
            .clone();
        let (offset, _) = state.latest.segment(files.id)?;
        let root = self.storage.artifacts();
        let (live, _) = LiveFile::read(root, &files)?;
        let (live, removed) = maintenance::delete_rows(&files, live, rows)?;
        if removed == 0 {
            return Ok(DeleteReport {
                generation: state.latest.generation,
                removed,
                live_bytes_written: 0,
            });
        }
        let mut manifest = next_manifest(&mut state)?;
        let generation = manifest.generation;
        let live_bytes_written = LiveFile::write(
            &root.join(files.live_path_for(generation)),
            files.id,
            generation,
            &live,
        )?;
        manifest.segments[offset].live = generation;
        self.publish(&mut state, manifest, fault)?;
        Ok(DeleteReport {
            generation,
            removed,
            live_bytes_written,
        })
    }

    fn publish(&self, state: &mut State, manifest: Manifest, fault: Fault<'_>) -> Result<()> {
        let head = state.head.advance(manifest.generation)?;
        self.storage.sync_artifacts()?;
        fault.reach(Checkpoint::AfterArtifacts)?;
        self.storage.write_manifest(&manifest)?;
        fault.reach(Checkpoint::BeforePublish)?;
        let result = self.storage.replace_head(&head);
        if result.is_ok() || matches!(result, Err(Error::CommitUncertain { .. })) {
            state.latest = Arc::new(manifest);
            state.head = head;
        }
        result?;
        fault.reach(Checkpoint::AfterPublish)?;
        Ok(())
    }

    /// Reclaims this rewrite's reservation in the in-memory catalog. Its object is unlinked by
    /// the caller, which owns the handle. Infallible with respect to logical state: a second
    /// abandon is a no-op.
    fn discard_pending(&self, generation: Generation) -> Result<()> {
        let mut state = self.state()?;
        discard(&mut state, generation);
        self.persist_pending(&state)
    }

    fn persist_pending(&self, state: &State) -> Result<()> {
        let records: Vec<_> = state.pending.values().cloned().collect();
        self.storage.write_pending(&records)
    }

    /// Lists detached index builds that are written but not yet published, oldest first.
    pub fn pending_rewrites(&self) -> Result<Vec<PendingRewriteInfo>> {
        let state = self.state()?;
        Ok(state
            .pending
            .values()
            .map(|record| PendingRewriteInfo {
                generation: record.generation,
                segment: record.segment,
                column: state
                    .latest
                    .schema
                    .columns()
                    .get(record.column)
                    .map(|column| column.name().to_owned()),
            })
            .collect())
    }

    /// Publishes a detached build left behind by an earlier process. The build was adopted from
    /// the durable journal when this engine opened, so its indexed column is read from that
    /// journal rather than from the current manifest.
    pub fn publish_pending(
        &self,
        generation: Generation,
        fault: Fault<'_>,
    ) -> Result<RewriteReport> {
        let pending = self.reopen_pending(generation)?;
        pending.publish(fault)
    }

    /// Abandons a detached build left behind by an earlier process, unlinking its object. A
    /// generation that was already published or auto-abandoned is a no-op, so this is always
    /// safe to call after a conflict.
    pub fn abandon_pending(&self, generation: Generation) -> Result<()> {
        if !self.state()?.pending.contains_key(&generation) {
            return Ok(());
        }
        self.reopen_pending(generation)?.abandon()
    }

    /// Reconstitutes a durable pending build as a handle that [`publish`] or [`abandon`] accepts.
    /// The object is never rewritten; only the in-memory handle is reconstructed.
    ///
    /// [`publish`]: PendingRewrite::publish
    /// [`abandon`]: PendingRewrite::abandon
    pub fn reopen_pending(&self, generation: Generation) -> Result<PendingRewrite> {
        let state = self.state()?;
        let record = state.pending.get(&generation).cloned().ok_or_else(|| {
            Error::invalid(format!("generation {generation} has no pending rewrite"))
        })?;
        let path = record.path();
        let bytes = match fs::metadata(self.storage.artifacts().join(&path)) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // A prior interruption left a journal entry whose object never landed. Treat the
                // record as abandoned so the journal and disk converge.
                let mut state = self.state()?;
                state.pending.remove(&generation);
                self.persist_pending(&state)?;
                return Err(Error::invalid(format!(
                    "pending rewrite object {path:?} is missing; it has been abandoned"
                )));
            }
            Err(err) => return Err(err.into()),
        };
        let column = state.latest.schema.columns().get(record.column);
        let (files, schema) = match state.latest.segment(record.segment) {
            Ok((_, files)) => (files.clone(), state.latest.schema.clone()),
            Err(_) => (
                SegmentFiles {
                    id: record.segment,
                    first_row: 0,
                    count: 0,
                    created: record.segment_created,
                    live: record.segment_created,
                    index: None,
                },
                state.latest.schema.clone(),
            ),
        };
        let layout = match column {
            Some(_) if files.count > 0 => self
                .artifact_layout(&files, &schema, record.column, generation)
                .unwrap_or_default(),
            _ => crate::bitmap::BitmapStats::default(),
        };
        let previous_bytes = match files.index {
            Some(existing) => fs::metadata(
                self.storage
                    .artifacts()
                    .join(files.index_path_for(existing)),
            )
            .map(|meta| meta.len())
            .unwrap_or(0),
            None => 0,
        };
        drop(state);
        Ok(PendingRewrite {
            engine: self.clone(),
            generation,
            segment: record.segment,
            created: record.segment_created,
            column: record.column,
            expects_column: Some(record.column),
            reference: IndexFileRef {
                column: record.column,
                generation,
            },
            artifact_bytes: bytes.len(),
            previous_bytes,
            layout,
            active: true,
        })
    }

    fn artifact_layout(
        &self,
        files: &SegmentFiles,
        schema: &crate::Schema,
        column: usize,
        generation: Generation,
    ) -> Result<crate::bitmap::BitmapStats> {
        let (page, _) = read_segment(self.storage.artifacts(), files, schema)?;
        let data = &page.columns[column];
        let (index, _) = IndexFile::read(
            self.storage.artifacts(),
            files,
            IndexFileRef { column, generation },
            data,
        )?;
        Ok(index.stats())
    }

    /// Publishes a detached rewrite onto the manifest current at publication time.
    ///
    /// Concurrent appends are preserved, and the segment keeps its latest live revision, so this
    /// never revives rows deleted while the artifact was building. If the target segment changed
    /// in a way the rewrite cannot safely carry (it disappeared, or its indexed column moved) the
    /// rewrite is abandoned and the caller may retry against the new layout.
    fn publish_reserved(
        &self,
        pending: &mut PendingRewrite,
        fault: Fault<'_>,
    ) -> Result<RewriteReport> {
        let mut state = self.state()?;
        if let Err(err) = pending.check_current(&state) {
            discard(&mut state, pending.generation);
            self.persist_pending(&state)?;
            drop(state);
            unlink(self.storage.artifacts(), &[pending.path()]);
            pending.active = false;
            return Err(err);
        }
        let (offset, _) = state.latest.segment(pending.segment)?;
        // When nothing committed between reserving the artifact and now, the reservation can also
        // serve as the published generation, so a rewrite still advances the catalog by one
        // generation exactly as a synchronous one would. Under concurrency the reservation is
        // already behind the log and a fresh generation is allocated instead.
        let mut manifest = if state.next_generation == pending.generation.saturating_add(1)
            && pending.generation > state.latest.generation
        {
            let mut manifest = (*state.latest).clone();
            manifest.generation = pending.generation;
            manifest
        } else {
            next_manifest(&mut state)?
        };
        let generation = manifest.generation;
        manifest.segments[offset].index = Some(pending.reference);
        let result = self.publish(&mut state, manifest, fault);
        // The reservation is dropped once the publishing manifest is visible. An `AfterPublish`
        // interruption or an uncertain final sync still leaves the manifest visible, so it must
        // clear the reservation too; only a publish that never became visible keeps the build.
        if state.latest.generation == generation {
            state.pending.remove(&pending.generation);
            pending.active = false;
            self.persist_pending(&state)?;
        }
        result?;
        Ok(RewriteReport {
            generation,
            segment: pending.segment,
            previous_bytes: pending.previous_bytes,
            artifact_bytes: pending.artifact_bytes,
            layout: pending.layout,
        })
    }

    /// Retains at least the current generation and all in-process snapshots, then deletes unreachable files.
    pub fn sweep(&self, keep_recent: usize, fault: Fault<'_>) -> Result<SweepReport> {
        let mut state = self.state()?;
        let plan = plan_sweep(&state, keep_recent, &self.storage)?;
        fault.reach(Checkpoint::BeforeSweep)?;
        let mut head = state.head.clone();
        head.retained = plan.retained.iter().copied().collect();
        if head.retained != state.head.retained {
            let result = self.storage.replace_head(&head);
            if result.is_ok() || matches!(result, Err(Error::CommitUncertain { .. })) {
                state.head = head;
            }
            result?;
        } else {
            // A prior rename can be visible after a failed directory sync. Reconfirm
            // durability before removing any files the older head might name.
            self.storage.sync_root()?;
        }
        state
            .leases
            .retain(|generation, _| plan.retained.binary_search(generation).is_ok());
        let hook = || fault.reach(Checkpoint::DuringSweep);
        let manifests_removed = maintenance::remove_obsolete(
            self.storage.manifests(),
            plan.files
                .iter()
                .filter(|file| file.role == FileRole::Manifest),
            hook,
        )?;
        self.storage.sync_manifests()?;
        let artifacts_removed = maintenance::remove_obsolete(
            self.storage.artifacts(),
            plan.files
                .iter()
                .filter(|file| file.role == FileRole::Object),
            hook,
        )?;
        self.storage.sync_artifacts()?;
        Ok(SweepReport {
            generation: state.latest.generation,
            retained: state.head.retained.iter().copied().collect(),
            manifests_removed,
            artifacts_removed,
        })
    }

    /// Reports what a sweep would reclaim based on the current leases and retention request.
    pub fn preview_sweep(&self, keep_recent: usize) -> Result<SweepPlan> {
        let state = self.state()?;
        plan_sweep(&state, keep_recent, &self.storage)
    }
}

/// Summary of one detached index build that is awaiting publication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRewriteInfo {
    pub generation: Generation,
    pub segment: u64,
    pub column: Option<String>,
}

/// A single-segment index build whose artifact exists on disk but whose manifest reference is
/// not published. Foreground writes continue against the previous manifest until [`publish`] or
/// [`abandon`] resolves it; dropping it without either leaves a sweepable orphan.
///
/// [`publish`]: PendingRewrite::publish
/// [`abandon`]: PendingRewrite::abandon
pub struct PendingRewrite {
    engine: Engine,
    generation: Generation,
    segment: u64,
    column: usize,
    expects_column: Option<usize>,
    reference: IndexFileRef,
    artifact_bytes: u64,
    previous_bytes: u64,
    layout: crate::bitmap::BitmapStats,
    active: bool,
    created: u64,
}

impl PendingRewrite {
    /// The reserved generation naming this build's object. It never becomes visible unless the
    /// rewrite is published.
    pub fn generation(&self) -> Generation {
        self.generation
    }

    pub fn segment(&self) -> u64 {
        self.segment
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Reports what would prevent this build from publishing onto the current catalog, without
    /// changing anything. A conflicting build can be [`abandon`]ed and retried against the new
    /// layout.
    ///
    /// [`abandon`]: PendingRewrite::abandon
    pub fn conflict(&self) -> Result<()> {
        let state = self.engine.state()?;
        if !state.pending.contains_key(&self.generation) {
            return Err(Error::invalid(
                "rewrite has already been published or abandoned",
            ));
        }
        self.check_current(&state)
    }

    /// Publishes the built index onto the manifest current now, preserving concurrent appends
    /// and the segment's current live revision. If the write is interrupted the rewrite stays
    /// pending and can be published again.
    pub fn publish(mut self, fault: Fault<'_>) -> Result<RewriteReport> {
        let engine = self.engine.clone();
        engine.publish_reserved(&mut self, fault)
    }

    /// Drops the build without publishing it and removes its unpublished object. The visible
    /// generation is unchanged. Abandoning a rewrite that was already published or abandoned is
    /// a no-op, so an explicit abandon is always safe after a conflict.
    pub fn abandon(mut self) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        self.engine.discard_pending(self.generation)?;
        unlink(self.engine.storage.artifacts(), &[self.path()]);
        self.engine.storage.sync_artifacts()?;
        Ok(())
    }

    fn path(&self) -> std::path::PathBuf {
        crate::segments::index_path(self.segment, self.generation, self.column)
    }

    fn check_current(&self, state: &State) -> Result<()> {
        let (_, files) = state.latest.segment(self.segment)?;
        if files.created != self.created || self.column >= state.latest.schema.columns().len() {
            return Err(Error::invalid(format!(
                "segment {} changed identity during the rewrite; retry",
                self.segment
            )));
        }
        if let (Some(expected), Some(existing)) = (self.expects_column, files.index) {
            if existing.column != expected {
                return Err(Error::invalid(format!(
                    "segment {} now indexes a different column; retry the rewrite",
                    self.segment
                )));
            }
        }
        Ok(())
    }
}

impl fmt::Debug for PendingRewrite {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output
            .debug_struct("PendingRewrite")
            .field("generation", &self.generation)
            .field("segment", &self.segment)
            .field("column", &self.column)
            .field("active", &self.active)
            .finish()
    }
}

fn next_manifest(state: &mut State) -> Result<Manifest> {
    let mut manifest = (*state.latest).clone();
    manifest.generation = state.next_generation;
    state.next_generation = state
        .next_generation
        .checked_add(1)
        .ok_or_else(|| Error::invalid("generation space exhausted"))?;
    Ok(manifest)
}

fn retained_manifests(
    state: &State,
    keep_recent: usize,
    storage: &super::Storage,
) -> Result<BTreeMap<Generation, Arc<Manifest>>> {
    let mut retained = BTreeMap::from([(state.latest.generation, Arc::clone(&state.latest))]);
    for (generation, lease) in &state.leases {
        if let Some(manifest) = lease.upgrade() {
            retained.insert(*generation, manifest);
        }
    }
    for generation in state.head.retained.iter().rev().take(keep_recent.max(1)) {
        if let std::collections::btree_map::Entry::Vacant(entry) = retained.entry(*generation) {
            entry.insert(Arc::new(storage.load_manifest(*generation)?));
        }
    }
    Ok(retained)
}

fn plan_sweep(state: &State, keep_recent: usize, storage: &super::Storage) -> Result<SweepPlan> {
    let retained = retained_manifests(state, keep_recent, storage)?;
    let mut reachable = BTreeSet::new();
    for manifest in retained.values() {
        reachable.extend(manifest.segments.iter().flat_map(SegmentFiles::paths));
    }
    // A detached rewrite may have written objects that no published manifest names yet. Keep
    // them until the rewrite is published or abandoned so a sweep cannot pull the build out.
    for pending in state.pending.values() {
        reachable.insert(pending.path());
    }
    let mut files = Vec::new();
    for file in storage.manifest_inventory()? {
        if !retained.contains_key(&file.generation) {
            files.push(reclaimable(FileRole::Manifest, file));
        }
    }
    for file in storage.object_inventory()? {
        if !reachable.contains(&file.name) {
            files.push(reclaimable(FileRole::Object, file));
        }
    }
    Ok(SweepPlan {
        generation: state.latest.generation,
        retained: retained.keys().copied().collect(),
        files,
    })
}

/// Allocates an unpublished generation and keeps it out of sweep until it is resolved.
fn reserve(state: &mut State) -> Result<Reserved> {
    let generation = state.next_generation;
    state.next_generation = state
        .next_generation
        .checked_add(1)
        .ok_or_else(|| Error::invalid("generation space exhausted"))?;
    Ok(Reserved { generation })
}

/// Removes a reservation. Its object is unlinked by the caller.
fn discard(state: &mut State, generation: Generation) -> PendingRecord {
    state.pending.remove(&generation).unwrap_or(PendingRecord {
        generation,
        segment: 0,
        segment_created: 0,
        column: 0,
    })
}

/// Best-effort removal of abandoned objects. A leftover file is an unreferenced orphan that the
/// next sweep reclaims, so this never fails the logical abandon.
fn unlink(root: &std::path::Path, paths: &[std::path::PathBuf]) {
    for path in paths {
        match fs::remove_file(root.join(path)) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {}
        }
    }
}

struct Reserved {
    generation: Generation,
}

fn reclaimable(role: FileRole, stored: super::disk::StoredFile) -> ReclaimableFile {
    ReclaimableFile {
        role,
        generation: stored.generation,
        name: stored.name,
        bytes: stored.bytes,
    }
}
