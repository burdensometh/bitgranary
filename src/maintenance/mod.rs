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
    pub physical_rows: u32,
    pub live: BitmapStats,
    pub indexes: Vec<IndexLayout>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexLayout {
    pub generation: Generation,
    pub column: String,
    pub stats: BitmapStats,
    pub bytes: u64,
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
    /// Reports the physical blocks and visible cardinality for a posting on any
    /// indexed column. The column must be named when more than one index exists.
    pub fn posting_layout(
        &self,
        segment: u64,
        column: Option<&str>,
        value: &Value,
    ) -> Result<PostingLayout> {
        let (_, files) = self.manifest().segment(segment)?;
        let reference = match column {
            Some(name) => {
                let ordinal = self.schema().resolve(name)?;
                files
                    .index_for(ordinal)
                    .ok_or_else(|| Error::invalid(format!("column {name:?} is not indexed")))?
            }
            None => match files.indexes.as_slice() {
                [] => return Err(Error::invalid("segment has no index")),
                [only] => *only,
                _ => {
                    return Err(Error::invalid(
                        "segment has several indexes; name the column to inspect",
                    ));
                }
            },
        };
        let column = &self.schema().columns()[reference.column];
        if value.kind().is_some_and(|kind| kind != column.kind()) {
            return Err(Error::invalid(
                "posting value type differs from indexed column",
            ));
        }
        let (page, _) = read_segment(self.artifacts(), files, self.schema())?;
        let (live, _) = LiveFile::read(self.artifacts(), files)?;
        let data = &page.columns[reference.column];
        let (index, _) = IndexFile::read(self.artifacts(), files, reference, data)?;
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
                physical_rows: files.count,
                live: live.stats(),
                indexes: Vec::new(),
            };
            if !files.indexes.is_empty() {
                let (page, _) = read_segment(self.artifacts(), files, self.schema())?;
                for reference in &files.indexes {
                    let (index, bytes) = IndexFile::read(
                        self.artifacts(),
                        files,
                        *reference,
                        &page.columns[reference.column],
                    )?;
                    entry.indexes.push(IndexLayout {
                        generation: reference.generation,
                        column: self.schema().columns()[reference.column].name().to_owned(),
                        stats: index.stats(),
                        bytes,
                    });
                }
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

pub(crate) fn rewrite_indexes(
    root: &Path,
    schema: &Schema,
    files: &SegmentFiles,
    generation: Generation,
) -> Result<(Vec<IndexFileRef>, RewriteReport)> {
    if files.indexes.is_empty() {
        return Err(Error::invalid("segment has no index to rewrite"));
    }
    let (page, _) = read_segment(root, files, schema)?;
    let (live, _) = LiveFile::read(root, files)?;
    // Recompress every index in the same generation so the segment keeps one
    // consistent set of postings over its unchanged logical row interval.
    let mut references = Vec::with_capacity(files.indexes.len());
    let mut previous_bytes = 0;
    let mut artifact_bytes = 0;
    let mut layout = BitmapStats::default();
    for existing in &files.indexes {
        let column = &page.columns[existing.column];
        let (index, index_bytes) = IndexFile::read(root, files, *existing, column)?;
        let compacted = index.compact(&live)?;
        compacted.verify(column, &live)?;
        let reference = IndexFileRef {
            generation,
            column: existing.column,
        };
        let bytes = IndexFile::write(
            &root.join(files.index_path_for(reference)),
            files.id,
            reference,
            column,
            &compacted,
        )?;
        previous_bytes += index_bytes;
        artifact_bytes += bytes;
        layout.accumulate(compacted.stats());
        references.push(reference);
    }
    let report = RewriteReport {
        generation,
        segment: files.id,
        previous_bytes,
        artifact_bytes,
        layout,
    };
    Ok((references, report))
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
