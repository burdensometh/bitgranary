use super::{ColumnData, ColumnPage, Schema};
use crate::bitmap::{Bitmap, ColumnIndex, LazyIndex};
use crate::wire::{Encoder, frame, read, unframe, write_new};
use crate::{Error, Generation, Result, RowId};
use std::path::{Path, PathBuf};

const LIVE: [u8; 4] = *b"BGLV";
const INDEX: [u8; 4] = *b"BGBM";
pub(crate) const MAX_SEGMENTS: usize = 65_536;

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
        PathBuf::from(format!(
            "index-{:020}-{:020}-{:02}.v1",
            self.id, reference.generation, reference.column
        ))
    }

    pub fn paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        [self.row_path(), self.live_path()]
            .into_iter()
            .chain(self.index.map(|reference| self.index_path_for(reference)))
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

impl IndexFile {
    pub fn read(
        root: &Path,
        files: &SegmentFiles,
        reference: IndexFileRef,
        column: &ColumnData,
    ) -> Result<(ColumnIndex, u64)> {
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
        let index = ColumnIndex::decode(
            &mut input,
            column.kind(),
            files.count,
            column.dictionary().len(),
        )?;
        input.finish()?;
        Ok((index, bytes.len() as u64))
    }

    /// Opens an index lazily: the NULL bitmap and the posting key directory are
    /// read immediately, while value posting bitmaps stay encoded until the
    /// predicate path asks for them. The whole artifact is still loaded, so the
    /// reported byte count matches [`Self::read`]; only container decoding is
    /// deferred.
    pub fn read_lazy(
        root: &Path,
        files: &SegmentFiles,
        reference: IndexFileRef,
        column: &ColumnData,
    ) -> Result<(LazyIndex, u64)> {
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
        let index =
            LazyIndex::decode(input, column.kind(), files.count, column.dictionary().len())?;
        Ok((index, bytes.len() as u64))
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
        index.encode(&mut output)?;
        let bytes = frame(INDEX, output)?;
        write_new(path, &bytes)?;
        Ok(bytes.len() as u64)
    }
}
