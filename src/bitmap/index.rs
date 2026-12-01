use super::{Bitmap, BitmapStats};
use crate::segments::{Cell, ColumnData, Kind};
use crate::wire::{Decoder, Encoder};
use crate::{Error, Result};
use std::collections::BTreeMap;
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Key {
    Integer(i32),
    Text(u32),
}

impl Key {
    fn from_column(data: &ColumnData, position: u32) -> Result<Option<Self>> {
        Ok(match data.value(position)? {
            Cell::Null => None,
            Cell::Integer(value) => Some(Self::Integer(value)),
            Cell::Text(_) => {
                Some(Self::Text(data.text_code(position).ok_or_else(|| {
                    Error::corrupt("text value without a code")
                })?))
            }
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ColumnIndex {
    pub nulls: Bitmap,
    pub entries: BTreeMap<Key, Bitmap>,
}

impl ColumnIndex {
    pub fn build(column: &ColumnData, domain: &Bitmap) -> Result<Self> {
        let mut index = Self {
            nulls: Bitmap::empty(domain.limit()),
            entries: BTreeMap::new(),
        };
        for position in domain.positions() {
            match Key::from_column(column, position)? {
                None => {
                    index.nulls.insert(position)?;
                }
                Some(key) => {
                    index
                        .entries
                        .entry(key)
                        .or_insert_with(|| Bitmap::empty(domain.limit()))
                        .insert(position)?;
                }
            }
        }
        Ok(index)
    }

    pub fn compact(&self, live: &Bitmap) -> Result<Self> {
        let nulls = self.nulls.intersection(live)?;
        let mut entries = BTreeMap::new();
        for (key, bitmap) in &self.entries {
            let bitmap = bitmap.intersection(live)?;
            if !bitmap.is_empty() {
                entries.insert(*key, bitmap);
            }
        }
        Ok(Self { nulls, entries })
    }

    pub fn stats(&self) -> BitmapStats {
        let mut stats = self.nulls.stats();
        for bitmap in self.entries.values() {
            stats.accumulate(bitmap.stats());
        }
        stats
    }

    pub fn verify(&self, column: &ColumnData, live: &Bitmap) -> Result<()> {
        let mut covered = self.nulls.clone();
        for position in self.nulls.positions() {
            if Key::from_column(column, position)?.is_some() {
                return Err(Error::corrupt("NULL posting includes a non-NULL row"));
            }
        }
        for (key, posting) in &self.entries {
            if covered.intersects(posting)? {
                return Err(Error::corrupt("same row appears in multiple postings"));
            }
            for position in posting.positions() {
                if Key::from_column(column, position)? != Some(*key) {
                    return Err(Error::corrupt("posting does not match column value"));
                }
                covered.insert(position)?;
            }
        }
        if !live.difference(&covered)?.is_empty() {
            return Err(Error::corrupt("missing index entries for live rows"));
        }
        Ok(())
    }

    pub fn encode(&self, output: &mut Encoder) -> Result<()> {
        self.nulls.encode(output)?;
        output.count(self.entries.len())?;
        for (key, bitmap) in &self.entries {
            match key {
                Key::Integer(value) => output.i32(*value),
                Key::Text(code) => output.u32(*code),
            }
            bitmap.encode(output)?;
        }
        Ok(())
    }

    pub fn decode(
        input: &mut Decoder<'_>,
        kind: Kind,
        limit: u32,
        dictionary_len: usize,
    ) -> Result<Self> {
        let nulls = Bitmap::decode(input, limit)?;
        let max_keys = match kind {
            Kind::Integer => limit as usize,
            Kind::Text => dictionary_len,
        };
        let number = input.count(max_keys, 12)?;
        let mut entries = BTreeMap::new();
        for _ in 0..number {
            let key = match kind {
                Kind::Integer => Key::Integer(input.i32()?),
                Kind::Text => {
                    let code = input.u32()?;
                    if code as usize >= dictionary_len {
                        return Err(input.error("posting key outside text dictionary"));
                    }
                    Key::Text(code)
                }
            };
            if entries
                .last_key_value()
                .is_some_and(|(last, _)| key <= *last)
            {
                return Err(input.error("unordered or repeated posting key"));
            }
            let bitmap = Bitmap::decode(input, limit)?;
            if bitmap.is_empty() {
                return Err(input.error("empty value posting"));
            }
            entries.insert(key, bitmap);
        }
        Ok(Self { nulls, entries })
    }
}

/// Entry of a lazily read posting: the key plus the exact byte slice holding
/// its still-encoded bitmap inside the index payload.
#[derive(Clone, Copy, Debug)]
struct LazyEntry {
    offset: usize,
    length: usize,
}

/// Index reader that keeps value postings encoded until a predicate asks for
/// them.
///
/// Opening the artifact decodes only the NULL bitmap and walks each posting's
/// structural frame to build an ordered key directory. Equality leaves decode
/// one posting on demand; the complement path (`NOT`, ranges, non-equality
/// comparisons, mixed-column fallbacks) calls [`Self::materialize`] once to
/// decode every still-pending posting. Either way every container is decoded
/// at most once, so [`Self::decoded_blocks`] matches the real work performed.
pub(crate) struct LazyIndex {
    limit: u32,
    nulls: Bitmap,
    payload: Vec<u8>,
    directory: Vec<(Key, LazyEntry)>,
    decoded: BTreeMap<Key, Bitmap>,
    decoded_blocks: u64,
}

impl LazyIndex {
    /// Builds a transient empty holder used as the destination of a
    /// [`std::mem::replace`] when ownership of a lazy index is moved into
    /// full materialization. It is never read before being overwritten.
    pub(crate) fn empty_placeholder(limit: u32) -> Self {
        Self {
            limit,
            nulls: Bitmap::empty(limit),
            payload: Vec::new(),
            directory: Vec::new(),
            decoded: BTreeMap::new(),
            decoded_blocks: 0,
        }
    }

    pub fn decode(
        mut input: Decoder<'_>,
        kind: Kind,
        limit: u32,
        dictionary_len: usize,
    ) -> Result<Self> {
        let nulls = Bitmap::decode(&mut input, limit)?;
        let max_keys = match kind {
            Kind::Integer => limit as usize,
            Kind::Text => dictionary_len,
        };
        let number = input.count(max_keys, 12)?;
        // Retain every remaining byte (the encoded value postings) so the
        // reader can decode individual postings after the artifact buffer has
        // been released. Offsets below are relative to this slice's start.
        let payload = input.take_remaining().to_vec();
        let mut postings = Decoder::new(&payload, "column index");
        let mut directory = Vec::with_capacity(number);
        let mut previous: Option<Key> = None;
        for _ in 0..number {
            let key = match kind {
                Kind::Integer => Key::Integer(postings.i32()?),
                Kind::Text => {
                    let code = postings.u32()?;
                    if code as usize >= dictionary_len {
                        return Err(postings.error("posting key outside text dictionary"));
                    }
                    Key::Text(code)
                }
            };
            if previous.is_some_and(|last| key <= last) {
                return Err(postings.error("unordered or repeated posting key"));
            }
            // Absolute position of the bitmap bytes (immediately after the
            // 4-byte key) within the retained payload slice.
            let offset = postings.consumed();
            let length = Bitmap::skip_encoded(&mut postings, limit)?;
            directory.push((key, LazyEntry { offset, length }));
            previous = Some(key);
        }
        postings.finish()?;
        let decoded_blocks = nulls.stats().blocks();
        Ok(Self {
            limit,
            nulls,
            payload,
            directory,
            decoded: BTreeMap::new(),
            decoded_blocks,
        })
    }

    pub fn nulls(&self) -> &Bitmap {
        &self.nulls
    }

    pub fn decoded_blocks(&self) -> u64 {
        self.decoded_blocks
    }

    /// Decodes the posting for `key` if the directory contains it. A missing
    /// key resolves to `None` without decoding any container.
    pub fn lookup(&mut self, key: Key) -> Result<Option<&Bitmap>> {
        if let Ok(position) = self
            .directory
            .binary_search_by_key(&key, |(candidate, _)| *candidate)
        {
            self.decode_at(position)?;
        }
        Ok(self.decoded.get(&key))
    }

    /// Decodes every posting that has not been touched yet and returns a fully
    /// materialized index sharing the already-decoded NULL bitmap and postings.
    pub fn materialize(mut self) -> Result<ColumnIndex> {
        for position in 0..self.directory.len() {
            self.decode_at(position)?;
        }
        Ok(ColumnIndex {
            nulls: self.nulls,
            entries: self.decoded,
        })
    }

    fn decode_at(&mut self, position: usize) -> Result<()> {
        let (key, entry) = self.directory[position];
        if self.decoded.contains_key(&key) {
            return Ok(());
        }
        let mut slice = Decoder::new(
            &self.payload[entry.offset..entry.offset + entry.length],
            "column index",
        );
        let bitmap = Bitmap::decode(&mut slice, self.limit)?;
        slice.finish()?;
        self.decoded_blocks += bitmap.stats().blocks();
        self.decoded.insert(key, bitmap);
        Ok(())
    }
}
