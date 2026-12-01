use super::container::Container;
use super::{BLOCK_BITS, Bitmap, BitmapStats};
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

    /// Compresses this index against an identical earlier revision.
    ///
    /// Every 1,024-position block whose bytes are unchanged is recorded as a
    /// reuse of the base artifact; changed or newly written blocks carry their
    /// bytes inline. The result encodes far less than a full postings rewrite
    /// when a small number of rows changed.
    pub fn delta(&self, base: &Self) -> Result<IndexDelta> {
        let mut delta = IndexDelta {
            nulls: BitmapDelta::compare(&self.nulls, &base.nulls)?,
            entries: BTreeMap::new(),
        };
        let mut keys: std::collections::BTreeSet<Key> = self.entries.keys().copied().collect();
        keys.extend(base.entries.keys().copied());
        for key in keys {
            let left = self.entries.get(&key);
            let right = base.entries.get(&key);
            match (left, right) {
                (None, Some(_)) => {
                    delta.entries.insert(key, None);
                }
                (Some(bitmap), prior) => {
                    let encoded = match prior {
                        Some(prior) => BitmapDelta::compare(bitmap, prior)?,
                        None => BitmapDelta::full(bitmap)?,
                    };
                    if encoded.blocks.is_empty() {
                        continue;
                    }
                    delta.entries.insert(key, Some(encoded));
                }
                (None, None) => unreachable!("key came from one side"),
            }
        }
        Ok(delta)
    }

    /// Applies a delta over this resolved index, sharing unchanged blocks.
    pub fn apply(mut self, delta: &IndexDelta) -> Result<Self> {
        self.nulls = delta.nulls.apply(self.nulls)?;
        for (key, change) in &delta.entries {
            match change {
                None => {
                    self.entries.remove(key);
                }
                Some(encoded) => {
                    let base = self
                        .entries
                        .get(key)
                        .cloned()
                        .unwrap_or_else(|| Bitmap::empty(encoded.limit));
                    let bitmap = encoded.apply(base)?;
                    if bitmap.is_empty() {
                        return Err(Error::corrupt("delta produced an empty posting"));
                    }
                    self.entries.insert(*key, bitmap);
                }
            }
        }
        Ok(self)
    }
}

/// One column index expressed as an overlay on a base revision.
#[derive(Clone, Debug)]
pub(crate) struct IndexDelta {
    pub nulls: BitmapDelta,
    /// `None` removes a posting; `Some` replaces or adds it.
    pub entries: BTreeMap<Key, Option<BitmapDelta>>,
}

impl IndexDelta {
    pub fn is_empty(&self) -> bool {
        self.nulls.blocks.is_empty() && self.entries.is_empty()
    }

    pub fn encode(&self, output: &mut Encoder) -> Result<()> {
        self.nulls.encode(output)?;
        output.count(self.entries.len())?;
        for (key, change) in &self.entries {
            match key {
                Key::Integer(value) => output.i32(*value),
                Key::Text(code) => output.u32(*code),
            }
            match change {
                None => output.u8(0),
                Some(delta) => {
                    output.u8(1);
                    delta.encode(output)?;
                }
            }
        }
        Ok(())
    }

    pub fn decode(
        input: &mut Decoder<'_>,
        kind: Kind,
        limit: u32,
        dictionary_len: usize,
    ) -> Result<Self> {
        let nulls = BitmapDelta::decode(input, limit)?;
        let max_keys = match kind {
            Kind::Integer => limit as usize,
            Kind::Text => dictionary_len,
        };
        // Minimal entry is a 4-byte key plus a 1-byte change tag; block payloads vary.
        let number = input.count(max_keys, 5)?;
        let mut entries = BTreeMap::new();
        for _ in 0..number {
            let key = match kind {
                Kind::Integer => Key::Integer(input.i32()?),
                Kind::Text => {
                    let code = input.u32()?;
                    if code as usize >= dictionary_len {
                        return Err(input.error("delta key outside text dictionary"));
                    }
                    Key::Text(code)
                }
            };
            if entries
                .last_key_value()
                .is_some_and(|(last, _)| key <= *last)
            {
                return Err(input.error("unordered or repeated delta key"));
            }
            let change = match input.u8()? {
                0 => None,
                1 => Some(BitmapDelta::decode(input, limit)?),
                _ => return Err(input.error("unknown delta entry tag")),
            };
            entries.insert(key, change);
        }
        Ok(Self { nulls, entries })
    }
}

/// Inline containers for the blocks that differ from a base bitmap.
///
/// A block maps to `None` when it was cleared and to `Some(bytes)` when it was
/// written; blocks absent from the map are reused verbatim from the base.
#[derive(Clone, Debug)]
pub(crate) struct BitmapDelta {
    pub limit: u32,
    blocks: BTreeMap<u32, Option<Vec<u8>>>,
}

impl BitmapDelta {
    fn full(bitmap: &Bitmap) -> Result<Self> {
        let mut blocks = BTreeMap::new();
        for block in bitmap.blocks() {
            let container = bitmap
                .block(block)
                .expect("block iterator yields stored blocks");
            blocks.insert(block, Some(Bitmap::encode_block(container)));
        }
        Ok(Self {
            limit: bitmap.limit(),
            blocks,
        })
    }

    fn compare(bitmap: &Bitmap, base: &Bitmap) -> Result<Self> {
        if bitmap.limit() != base.limit() {
            return Err(Error::invalid("bitmap domain mismatch"));
        }
        let mut blocks = BTreeMap::new();
        for block in bitmap.blocks() {
            let container = bitmap
                .block(block)
                .expect("block iterator yields stored blocks");
            let encoded = Bitmap::encode_block(container);
            if base.block(block).map(Bitmap::encode_block).as_deref() != Some(&encoded) {
                blocks.insert(block, Some(encoded));
            }
        }
        for block in base.blocks() {
            if bitmap.block(block).is_none() {
                blocks.insert(block, None);
            }
        }
        Ok(Self {
            limit: bitmap.limit(),
            blocks,
        })
    }

    /// Reconstructs the bitmap by taking every block from `base` except the
    /// blocks this delta overwrites or clears.
    pub fn apply(&self, base: Bitmap) -> Result<Bitmap> {
        if base.limit() != self.limit {
            return Err(Error::corrupt("delta row limit differs from base posting"));
        }
        let mut bitmap = Bitmap::empty(self.limit);
        for block in base.blocks() {
            if !self.blocks.contains_key(&block) {
                let container = base
                    .block(block)
                    .expect("block iterator yields stored blocks");
                bitmap.insert_block(block, container.clone());
            }
        }
        for (block, bytes) in &self.blocks {
            if let Some(bytes) = bytes {
                let container = Container::decode_bytes(bytes, self.block_width(*block))?;
                bitmap.insert_block(*block, container);
            }
        }
        Ok(bitmap)
    }

    fn block_width(&self, block: u32) -> u16 {
        let first = block * BLOCK_BITS;
        (self.limit - first).min(BLOCK_BITS) as u16
    }

    pub fn encode(&self, output: &mut Encoder) -> Result<()> {
        output.u32(self.limit);
        output.count(self.blocks.len())?;
        for (block, bytes) in &self.blocks {
            output.u32(*block);
            match bytes {
                None => output.u8(0),
                Some(bytes) => {
                    output.u8(1);
                    output.count(bytes.len())?;
                    output.extend(bytes);
                }
            }
        }
        Ok(())
    }

    pub fn decode(input: &mut Decoder<'_>, limit: u32) -> Result<Self> {
        let stored = input.u32()?;
        if stored != limit {
            return Err(input.error("delta row limit differs from segment"));
        }
        let max_blocks = limit.div_ceil(BLOCK_BITS);
        let count = input.count(max_blocks as usize, 5)?;
        let mut blocks = BTreeMap::new();
        let mut previous = None;
        for _ in 0..count {
            let block = input.u32()?;
            if block >= max_blocks || previous.is_some_and(|last: u32| block <= last) {
                return Err(input.error("unordered or out-of-range delta block"));
            }
            let bytes = match input.u8()? {
                0 => None,
                1 => {
                    let length = input.count(crate::wire::MAX_PAYLOAD_BYTES, 1)?;
                    Some(input.take(length)?.to_vec())
                }
                _ => return Err(input.error("unknown delta block tag")),
            };
            blocks.insert(block, bytes);
            previous = Some(block);
        }
        Ok(Self { limit, blocks })
    }
}
