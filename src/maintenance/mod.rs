//! Logical deletion, index layout inspection, compaction and reclamation.
use crate::bitmap::{Bitmap, BitmapStats, BlockLayout, Key};
use crate::segments::{IndexFile, IndexFileRef, LiveFile, SegmentFiles, read_segment};
use crate::{Error, Generation, Result, RowId, Schema, Snapshot, Value};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeleteReport {
    pub generation: Generation,
    pub removed: u64,
    pub live_bytes_written: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RewriteReport {
    pub generation: Generation,
    pub segment: u64,
    pub previous_bytes: u64,
    pub artifact_bytes: u64,
    pub layout: BitmapStats,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SweepReport {
    pub generation: Generation,
    pub retained: Vec<Generation>,
    pub manifests_removed: u64,
    pub artifacts_removed: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SweepPlan {
    pub generation: Generation,
    pub retained: Vec<Generation>,
    pub files: Vec<ReclaimableFile>,
}

impl SweepPlan {
    pub fn reclaimable_bytes(&self) -> u128 {
        self.files.iter().map(|file| u128::from(file.bytes)).sum()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileRole {
    Manifest,
    Object,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReclaimableFile {
    pub role: FileRole,
    pub generation: Generation,
    pub name: PathBuf,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentLayout {
    pub segment: u64,
    pub first_row: RowId,
    pub data_generation: Generation,
    pub live_generation: Generation,
    pub index_generation: Option<Generation>,
    pub index_column: Option<String>,
    pub physical_rows: u32,
    pub live: BitmapStats,
    pub index: Option<BitmapStats>,
    pub index_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostingLayout {
    pub segment: u64,
    pub first_row: RowId,
    pub index_generation: Generation,
    pub column: String,
    pub physical_bits: u64,
    pub visible_bits: u64,
    pub blocks: Vec<BlockLayout>,
}

impl Snapshot {
    /// Reports the physical blocks and visible cardinality for one value posting.
    pub fn posting_layout(&self, segment: u64, value: &Value) -> Result<PostingLayout> {
        let (_, files) = self.manifest().segment(segment)?;
        let reference = files
            .index
            .ok_or_else(|| Error::invalid("segment has no index"))?;
        let column = &self.schema().columns()[reference.column];
        if value.kind().is_some_and(|kind| kind != column.kind()) {
            return Err(Error::invalid(
                "posting value type differs from indexed column",
            ));
        }
        let (page, _) = read_segment(self.artifacts(), files, self.schema())?;
        let (live, _) = LiveFile::read(self.artifacts(), files)?;
        let data = &page.columns[reference.column];
        let index = IndexFile::resolve_chain(self.artifacts(), files, reference, data)?;
        let posting = match value {
            Value::Null => Some(&index.nulls),
            Value::Integer(value) => index.entries.get(&Key::Integer(*value)),
            Value::Text(value) => data
                .dictionary()
                .iter()
                .position(|item| item == value)
                .and_then(|position| index.entries.get(&Key::Text(position as u32))),
        };
        let (physical_bits, visible_bits, blocks) = if let Some(posting) = posting {
            (
                posting.cardinality(),
                posting.intersection(&live)?.cardinality(),
                posting.block_layout().collect(),
            )
        } else {
            (0, 0, Vec::new())
        };
        Ok(PostingLayout {
            segment,
            first_row: files.first_row,
            index_generation: reference.generation,
            column: column.name().to_owned(),
            physical_bits,
            visible_bits,
            blocks,
        })
    }

    /// Describes physical posting density and current liveness for every segment.
    pub fn layout(&self) -> Result<Vec<SegmentLayout>> {
        let mut layout = Vec::new();
        for files in &self.manifest().segments {
            let (live, _) = LiveFile::read(self.artifacts(), files)?;
            let mut entry = SegmentLayout {
                segment: files.id,
                first_row: files.first_row,
                data_generation: files.created,
                live_generation: files.live,
                index_generation: None,
                index_column: None,
                physical_rows: files.count,
                live: live.stats(),
                index: None,
                index_bytes: 0,
            };
            if let Some(reference) = files.index {
                let (page, _) = read_segment(self.artifacts(), files, self.schema())?;
                let (index, bytes) = IndexFile::read(
                    self.artifacts(),
                    files,
                    reference,
                    &page.columns[reference.column],
                )?;
                entry.index_generation = Some(reference.generation);
                entry.index_column =
                    Some(self.schema().columns()[reference.column].name().to_owned());
                entry.index = Some(index.stats());
                entry.index_bytes = bytes;
            }
            layout.push(entry);
        }
        Ok(layout)
    }
}

pub(crate) fn delete_rows(
    files: &SegmentFiles,
    mut live: Bitmap,
    rows: &[RowId],
) -> Result<(Bitmap, u64)> {
    let mut removed = 0;
    for row in rows {
        let position = files.position(*row).ok_or_else(|| {
            Error::invalid(format!("logical row {row} lies outside the target segment"))
        })?;
        removed += u64::from(live.remove(position)?);
    }
    Ok((live, removed))
}

pub(crate) fn rewrite_index(
    root: &Path,
    schema: &Schema,
    files: &SegmentFiles,
    generation: Generation,
) -> Result<(IndexFileRef, RewriteReport)> {
    let existing = files
        .index
        .ok_or_else(|| Error::invalid("segment has no index to rewrite"))?;
    let (page, _) = read_segment(root, files, schema)?;
    let (live, _) = LiveFile::read(root, files)?;
    let column = &page.columns[existing.column];
    let (index, previous_bytes) = IndexFile::read(root, files, existing, column)?;
    let compacted = index.compact(&live)?;
    compacted.verify(column, &live)?;

    // Share every unchanged 1,024-position block with the prior revision instead
    // of rewriting the whole postings file. The new artifact only carries blocks
    // that the compaction changed, and stays readable while the base is retained.
    let delta = compacted.delta(&index)?;
    let (reference, artifact_bytes) = if delta.is_empty() {
        // Nothing changed; keep pointing at the existing artifact. A retained
        // generation still resolves it without a fresh copy.
        (existing, 0)
    } else {
        let reference = IndexFileRef {
            generation,
            column: existing.column,
            // The base is whatever the previous reference resolved back to.
            shared_since: existing.shared_since,
        };
        let bytes = IndexFile::write_delta(
            &root.join(files.index_path_for(reference)),
            files.id,
            reference,
            existing.generation,
            column,
            &delta,
        )?;
        (reference, bytes)
    };
    let report = RewriteReport {
        generation,
        segment: files.id,
        previous_bytes,
        artifact_bytes,
        layout: compacted.stats(),
    };
    Ok((reference, report))
}

pub(crate) fn remove_obsolete<'a>(
    root: &Path,
    files: impl Iterator<Item = &'a ReclaimableFile>,
    during_removal: impl Fn() -> Result<()>,
) -> Result<u64> {
    let mut removed = 0;
    for file in files {
        match fs::remove_file(root.join(&file.name)) {
            Ok(()) => {
                removed += 1;
                during_removal()?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(removed)
}
