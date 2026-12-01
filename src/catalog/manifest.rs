use crate::segments::{
    IndexFileRef, MAX_ROWS, MAX_SEGMENTS, SegmentFiles, decode_schema, encode_schema,
};
use crate::wire::{Encoder, frame, unframe};
use crate::{Error, Generation, Result, RowId, Schema};

pub(super) const MANIFEST: [u8; 4] = *b"BGMF";

#[derive(Clone, Debug)]
pub(crate) struct Manifest {
    pub generation: Generation,
    pub next_row: RowId,
    pub schema: Schema,
    pub segments: Vec<SegmentFiles>,
}

impl Manifest {
    pub fn empty(schema: Schema) -> Self {
        Self {
            generation: 0,
            next_row: 1,
            schema,
            segments: Vec::new(),
        }
    }

    pub fn segment_for(&self, row: RowId) -> Option<&SegmentFiles> {
        let index = self.segments.partition_point(|files| files.end() <= row);
        self.segments
            .get(index)
            .filter(|files| files.position(row).is_some())
    }

    pub(crate) fn segment(&self, id: u64) -> Result<(usize, &SegmentFiles)> {
        let offset = self
            .segments
            .binary_search_by_key(&id, |files| files.id)
            .map_err(|_| Error::invalid(format!("unknown segment {id}")))?;
        Ok((offset, &self.segments[offset]))
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let mut output = Encoder::default();
        output.u64(self.generation);
        output.u64(self.next_row);
        encode_schema(&mut output, &self.schema)?;
        output.count(self.segments.len())?;
        for segment in &self.segments {
            output.u64(segment.id);
            output.u64(segment.first_row);
            output.u32(segment.count);
            output.u64(segment.created);
            output.u64(segment.live);
            // Tag 0/1 matches the original single-index layout so older
            // manifests stay readable; tag 2 carries a full list.
            match segment.indexes.as_slice() {
                [] => output.u8(0),
                [only] => {
                    output.u8(1);
                    output.u16(only.column as u16);
                    output.u64(only.generation);
                }
                indexes => {
                    output.u8(2);
                    output.count(indexes.len())?;
                    for reference in indexes {
                        output.u16(reference.column as u16);
                        output.u64(reference.generation);
                    }
                }
            }
        }
        frame(MANIFEST, output)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut input = unframe(bytes, MANIFEST, "manifest")?;
        let generation = input.u64()?;
        let next_row = input.u64()?;
        let schema = decode_schema(&mut input)?;
        let count = input.count(MAX_SEGMENTS, 37)?;
        let mut segments = Vec::with_capacity(count);
        for _ in 0..count {
            let id = input.u64()?;
            let first_row = input.u64()?;
            let count = input.u32()?;
            let created = input.u64()?;
            let live = input.u64()?;
            let indexes = match input.u8()? {
                0 => Vec::new(),
                1 => vec![IndexFileRef {
                    column: input.u16()? as usize,
                    generation: input.u64()?,
                }],
                2 => {
                    let index_count = input.count(schema.columns().len(), 10)?;
                    let mut indexes = Vec::with_capacity(index_count);
                    for _ in 0..index_count {
                        indexes.push(IndexFileRef {
                            column: input.u16()? as usize,
                            generation: input.u64()?,
                        });
                    }
                    indexes
                }
                _ => return Err(input.error("invalid index presence tag")),
            };
            segments.push(SegmentFiles {
                id,
                first_row,
                count,
                created,
                live,
                indexes,
            });
        }
        input.finish()?;
        let manifest = Self {
            generation,
            next_row,
            schema,
            segments,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    fn validate(&self) -> Result<()> {
        if self.segments.len() > MAX_SEGMENTS {
            return Err(Error::corrupt("too many referenced v1 segments"));
        }
        let mut expected_row = 1u64;
        let mut previous_id = 0;
        for segment in &self.segments {
            if segment.first_row != expected_row || segment.count > MAX_ROWS {
                return Err(Error::corrupt("segment interval overlaps or leaves a hole"));
            }
            expected_row = expected_row
                .checked_add(u64::from(segment.count))
                .ok_or_else(|| Error::corrupt("segment interval overflow"))?;
            if segment.id <= previous_id || segment.created == 0 {
                return Err(Error::corrupt("invalid segment identity ordering"));
            }
            previous_id = segment.id;
            if segment.live < segment.created || segment.live > self.generation {
                return Err(Error::corrupt("invalid segment live generation"));
            }
            let mut previous_column = None;
            for reference in &segment.indexes {
                if reference.column >= self.schema.columns().len()
                    || reference.generation < segment.created
                    || reference.generation > self.generation
                    || previous_column.is_some_and(|column| reference.column <= column)
                {
                    return Err(Error::corrupt("invalid index manifest reference"));
                }
                previous_column = Some(reference.column);
            }
        }
        if self.next_row != expected_row {
            return Err(Error::corrupt("row high water differs from segment ranges"));
        }
        Ok(())
    }
}
