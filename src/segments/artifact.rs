use super::{ColumnData, ColumnPage, Schema};
use crate::bitmap::{Bitmap, ColumnIndex};
use crate::wire::{Encoder, frame, read, unframe, write_new};
use crate::{Error, Generation, Result, RowId};
use std::path::{Path, PathBuf};

const LIVE: [u8; 4] = *b"BGLV";
const INDEX: [u8; 4] = *b"BGBM";
pub(crate) const MAX_SEGMENTS: usize = 65_536;

fn index_path(id: u64, generation: Generation, column: usize) -> PathBuf {
    PathBuf::from(format!("index-{id:020}-{generation:020}-{column:02}.v1"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SegmentFiles {
    pub id: u64,
    pub first_row: RowId,
    pub count: u32,
    pub created: Generation,
    pub live: Generation,
    pub index: Option<IndexFileRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IndexFileRef {
    pub column: usize,
    pub generation: Generation,
    /// Earliest revision whose own artifact references this one (transitive reuse).
    /// Equal to `generation` when this artifact shares no base blocks.
    pub shared_since: Generation,
}

impl SegmentFiles {
    pub fn end(&self) -> RowId {
        self.first_row + u64::from(self.count)
    }

    pub fn position(&self, row: RowId) -> Option<u32> {
        (self.first_row..self.end())
            .contains(&row)
            .then(|| (row - self.first_row) as u32)
    }

    pub fn row_path(&self) -> PathBuf {
        PathBuf::from(format!("segment-{:020}-{:020}.v1", self.id, self.created))
    }

    pub fn live_path_for(&self, generation: Generation) -> PathBuf {
        PathBuf::from(format!("live-{:020}-{generation:020}.v1", self.id))
    }

    pub fn live_path(&self) -> PathBuf {
        self.live_path_for(self.live)
    }

    pub fn index_path_for(&self, reference: IndexFileRef) -> PathBuf {
        index_path(self.id, reference.generation, reference.column)
    }

    pub fn paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        [self.row_path(), self.live_path()]
            .into_iter()
            .chain(self.index.map(|reference| self.index_path_for(reference)))
    }

    /// Every index artifact this segment's posted index depends on, newest first.
    ///
    /// A rewritten index shares unchanged blocks with its immediate predecessor,
    /// so a retained generation must keep each artifact from its own revision back
    /// to the earliest shared base (`shared_since`).
    pub fn index_chain(&self) -> impl Iterator<Item = PathBuf> + '_ {
        let id = self.id;
        let chain = self
            .index
            .filter(|reference| reference.generation > reference.shared_since);
        chain.into_iter().flat_map(move |reference| {
            (reference.shared_since..=reference.generation)
                .rev()
                .map(move |generation| index_path(id, generation, reference.column))
        })
    }

    fn check_page(&self, page: &ColumnPage) -> Result<()> {
        if (page.id, page.first_row, page.count) != (self.id, self.first_row, self.count) {
            return Err(Error::corrupt("segment identity differs from manifest"));
        }
        Ok(())
    }
}

pub(crate) fn read_segment(
    root: &Path,
    files: &SegmentFiles,
    schema: &Schema,
) -> Result<(ColumnPage, u64)> {
    let bytes = read(&root.join(files.row_path()))?;
    let page = ColumnPage::decode(&bytes, schema)?;
    files.check_page(&page)?;
    Ok((page, bytes.len() as u64))
}

pub(crate) fn write_segment(path: &Path, page: &ColumnPage) -> Result<u64> {
    let bytes = page.encode()?;
    write_new(path, &bytes)?;
    Ok(bytes.len() as u64)
}

pub(crate) struct LiveFile;

impl LiveFile {
    pub fn read(root: &Path, files: &SegmentFiles) -> Result<(Bitmap, u64)> {
        let bytes = read(&root.join(files.live_path()))?;
        let mut input = unframe(&bytes, LIVE, "live bitmap")?;
        if input.u64()? != files.id || input.u64()? != files.live {
            return Err(input.error("identity differs from manifest"));
        }
        let live = Bitmap::decode(&mut input, files.count)?;
        input.finish()?;
        Ok((live, bytes.len() as u64))
    }

    pub fn write(path: &Path, id: u64, generation: Generation, live: &Bitmap) -> Result<u64> {
        let mut output = Encoder::default();
        output.u64(id);
        output.u64(generation);
        live.encode(&mut output)?;
        let bytes = frame(LIVE, output)?;
        write_new(path, &bytes)?;
        Ok(bytes.len() as u64)
    }
}

pub(crate) struct IndexFile;

/// One decoded index artifact, either a full postings image or a shared-block
/// overlay on an earlier revision of the same column.
pub(crate) enum StoredIndex {
    Full(ColumnIndex),
    Delta {
        base_generation: Generation,
        delta: crate::bitmap::IndexDelta,
    },
}

impl IndexFile {
    /// Reads the artifact at `reference`, returning the fully resolved index and
    /// the total on-disk bytes of every shared-block artifact the chain loaded.
    pub fn read(
        root: &Path,
        files: &SegmentFiles,
        reference: IndexFileRef,
        column: &ColumnData,
    ) -> Result<(ColumnIndex, u64)> {
        let (stored, bytes) = Self::read_stored(root, files, reference, column)?;
        let (index, chained) = Self::resolve(root, files, reference, column, stored)?;
        Ok((index, bytes + chained))
    }

    /// Resolves the full posted index for `reference`, applying any chain of
    /// shared-block overlays back to a full image.
    pub fn resolve_chain(
        root: &Path,
        files: &SegmentFiles,
        reference: IndexFileRef,
        column: &ColumnData,
    ) -> Result<ColumnIndex> {
        let (stored, _) = Self::read_stored(root, files, reference, column)?;
        Self::resolve(root, files, reference, column, stored).map(|(index, _)| index)
    }

    fn resolve(
        root: &Path,
        files: &SegmentFiles,
        reference: IndexFileRef,
        column: &ColumnData,
        stored: StoredIndex,
    ) -> Result<(ColumnIndex, u64)> {
        match stored {
            StoredIndex::Full(index) => Ok((index, 0)),
            StoredIndex::Delta {
                base_generation,
                delta,
            } => {
                let base_reference = IndexFileRef {
                    column: reference.column,
                    generation: base_generation,
                    shared_since: base_generation,
                };
                let (base, bytes) = Self::read_stored(root, files, base_reference, column)?;
                let (base, chained) = Self::resolve(root, files, base_reference, column, base)?;
                let index = base.apply(&delta)?;
                Ok((index, bytes + chained))
            }
        }
    }

    fn read_stored(
        root: &Path,
        files: &SegmentFiles,
        reference: IndexFileRef,
        column: &ColumnData,
    ) -> Result<(StoredIndex, u64)> {
        let bytes = read(&root.join(files.index_path_for(reference)))?;
        let mut input = unframe(&bytes, INDEX, "column index")?;
        if input.u64()? != files.id
            || input.u64()? != reference.generation
            || input.u16()? as usize != reference.column
        {
            return Err(input.error("identity differs from manifest"));
        }
        if input.u8()? != column.kind().tag() {
            return Err(input.error("column type differs from segment"));
        }
        let stored = match input.u8()? {
            0 => StoredIndex::Full(ColumnIndex::decode(
                &mut input,
                column.kind(),
                files.count,
                column.dictionary().len(),
            )?),
            1 => {
                let base_generation = input.u64()?;
                if base_generation >= reference.generation {
                    return Err(input.error("index base generation is not older"));
                }
                StoredIndex::Delta {
                    base_generation,
                    delta: crate::bitmap::IndexDelta::decode(
                        &mut input,
                        column.kind(),
                        files.count,
                        column.dictionary().len(),
                    )?,
                }
            }
            _ => return Err(input.error("unknown index encoding tag")),
        };
        input.finish()?;
        Ok((stored, bytes.len() as u64))
    }

    pub fn write(
        path: &Path,
        id: u64,
        reference: IndexFileRef,
        column: &ColumnData,
        index: &ColumnIndex,
    ) -> Result<u64> {
        let mut output = Encoder::default();
        output.u64(id);
        output.u64(reference.generation);
        output.u16(reference.column as u16);
        output.u8(column.kind().tag());
        output.u8(0);
        index.encode(&mut output)?;
        let bytes = frame(INDEX, output)?;
        write_new(path, &bytes)?;
        Ok(bytes.len() as u64)
    }

    /// Writes an overlay artifact that shares unchanged blocks with `base_generation`.
    pub fn write_delta(
        path: &Path,
        id: u64,
        reference: IndexFileRef,
        base_generation: Generation,
        column: &ColumnData,
        delta: &crate::bitmap::IndexDelta,
    ) -> Result<u64> {
        let mut output = Encoder::default();
        output.u64(id);
        output.u64(reference.generation);
        output.u16(reference.column as u16);
        output.u8(column.kind().tag());
        output.u8(1);
        output.u64(base_generation);
        delta.encode(&mut output)?;
        let bytes = frame(INDEX, output)?;
        write_new(path, &bytes)?;
        Ok(bytes.len() as u64)
    }
}
