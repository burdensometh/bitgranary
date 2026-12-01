use super::{Engine, Manifest, State};
use crate::bitmap::{Bitmap, ColumnIndex};
use crate::maintenance::{
    self, DeleteReport, FileRole, MigrateReport, ReclaimableFile, RewriteReport, SweepPlan,
    SweepReport,
};
use crate::segments::{
    ColumnPage, IndexFile, IndexFileRef, LiveFile, MAX_SEGMENTS, SegmentFiles, TextOrder,
    read_rows, read_segment, write_segment,
};
use crate::{Error, Generation, Result, RowId, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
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
        let mut state = self.state()?;
        let column = state.latest.schema.resolve(column)?;
        let (offset, files) = state.latest.segment(segment)?;
        let files = files.clone();
        let root = self.storage.artifacts();
        let (page, _) = read_segment(root, &files, &state.latest.schema)?;
        let (live, _) = LiveFile::read(root, &files)?;
        let data = &page.columns[column];
        let index = ColumnIndex::build(data, &live)?;
        let mut manifest = next_manifest(&mut state)?;
        let generation = manifest.generation;
        let reference = IndexFileRef { column, generation };
        fault.reach(Checkpoint::BeforeIndex)?;
        let artifact_bytes = IndexFile::write(
            &root.join(files.index_path_for(reference)),
            files.id,
            reference,
            data,
            &index,
        )?;
        manifest.segments[offset].index = Some(reference);
        self.publish(&mut state, manifest, fault)?;
        Ok(RewriteReport {
            generation,
            segment,
            previous_bytes: 0,
            artifact_bytes,
            layout: index.stats(),
        })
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

    /// Rewrites one segment's indexed postings without changing its row data or live revision.
    pub fn rewrite(&self, segment: u64, fault: Fault<'_>) -> Result<RewriteReport> {
        let mut state = self.state()?;
        let (offset, files) = state.latest.segment(segment)?;
        let files = files.clone();
        let mut manifest = next_manifest(&mut state)?;
        let generation = manifest.generation;
        fault.reach(Checkpoint::BeforeIndex)?;
        let (reference, report) = maintenance::rewrite_index(
            self.storage.artifacts(),
            &manifest.schema,
            &files,
            generation,
        )?;
        manifest.segments[offset].index = Some(reference);
        self.publish(&mut state, manifest, fault)?;
        Ok(report)
    }

    /// Rewrites one segment so its text dictionaries are sorted by UTF-8 bytes.
    /// Row IDs, live bits and NULLs are preserved. A text index on the segment
    /// is rebuilt against the reordered codes in the same generation, so a
    /// reader observes either the old page/index pair or the new pair.
    pub fn migrate(&self, segment: u64, fault: Fault<'_>) -> Result<MigrateReport> {
        let mut state = self.state()?;
        let (offset, files) = state.latest.segment(segment)?;
        let files = files.clone();
        let root = self.storage.artifacts();
        let (page, previous_bytes) = read_segment(root, &files, &state.latest.schema)?;
        if page.order() == TextOrder::Sorted {
            return Ok(MigrateReport {
                generation: state.latest.generation,
                segment,
                previous_bytes,
                artifact_bytes: 0,
                changed: false,
                index_rebuilt: false,
                layout: None,
            });
        }
        let (live, _) = LiveFile::read(root, &files)?;
        let migrated = page.sorted()?;
        // Repoint the segment at a fresh artifact generation while keeping the
        // existing live bitmap; `created` names the new path and deliberately
        // no longer equals the live generation.
        let mut manifest = next_manifest(&mut state)?;
        let generation = manifest.generation;
        let mut migrated_files = files.clone();
        migrated_files.created = generation;
        let artifact_bytes = write_segment(&root.join(migrated_files.row_path()), &migrated)?;
        let mut layout = None;
        let index_rebuilt = match files.index {
            Some(existing) => {
                fault.reach(Checkpoint::BeforeIndex)?;
                let data = &migrated.columns[existing.column];
                let posting = ColumnIndex::build(data, &live)?;
                let reference = IndexFileRef {
                    column: existing.column,
                    generation,
                };
                IndexFile::write(
                    &root.join(migrated_files.index_path_for(reference)),
                    migrated_files.id,
                    reference,
                    data,
                    &posting,
                )?;
                migrated_files.index = Some(reference);
                layout = Some(posting.stats());
                true
            }
            None => false,
        };
        manifest.segments[offset] = migrated_files;
        self.publish(&mut state, manifest, fault)?;
        Ok(MigrateReport {
            generation,
            segment,
            previous_bytes,
            artifact_bytes,
            changed: true,
            index_rebuilt,
            layout,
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

fn reclaimable(role: FileRole, stored: super::disk::StoredFile) -> ReclaimableFile {
    ReclaimableFile {
        role,
        generation: stored.generation,
        name: stored.name,
        bytes: stored.bytes,
    }
}
