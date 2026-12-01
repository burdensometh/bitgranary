//! Bounded sparse and dense bitmaps used for postings, visibility and query results.
mod container;
mod index;

use crate::wire::{Decoder, Encoder};
use crate::{Error, Result};
use container::Container;
use std::collections::BTreeMap;
use std::ops::Range;

pub(crate) use index::{ColumnIndex, Key, LazyIndex};

pub const BLOCK_BITS: u32 = 1024;
pub const SPARSE_MAX: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Sparse,
    Dense,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockLayout {
    pub block: u32,
    pub first_position: u32,
    pub valid_positions: u32,
    pub cardinality: u16,
    pub encoding: Encoding,
    pub encoded_bytes: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BitmapStats {
    pub cardinality: u64,
    pub sparse_blocks: u64,
    pub dense_blocks: u64,
    pub encoded_bytes: u64,
}

impl BitmapStats {
    pub(crate) fn accumulate(&mut self, other: Self) {
        self.cardinality += other.cardinality;
        self.sparse_blocks += other.sparse_blocks;
        self.dense_blocks += other.dense_blocks;
        self.encoded_bytes += other.encoded_bytes;
    }

    pub fn blocks(self) -> u64 {
        self.sparse_blocks + self.dense_blocks
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bitmap {
    limit: u32,
    blocks: BTreeMap<u32, Container>,
}

impl Bitmap {
    pub fn empty(limit: u32) -> Self {
        Self {
            limit,
            blocks: BTreeMap::new(),
        }
    }

    pub fn full(limit: u32) -> Self {
        let blocks = (0..limit.div_ceil(BLOCK_BITS))
            .map(|block| {
                let len = (limit - block * BLOCK_BITS).min(BLOCK_BITS);
                (block, Container::prefix(len as u16))
            })
            .collect();
        Self { limit, blocks }
    }

    pub fn from_positions(limit: u32, positions: impl IntoIterator<Item = u32>) -> Result<Self> {
        let mut bitmap = Self::empty(limit);
        for position in positions {
            bitmap.insert(position)?;
        }
        Ok(bitmap)
    }

    pub fn from_range(limit: u32, range: Range<u32>) -> Result<Self> {
        if range.start > range.end || range.end > limit {
            return Err(Error::invalid("bit range outside bitmap domain"));
        }
        let mut bitmap = Self::empty(limit);
        if range.is_empty() {
            return Ok(bitmap);
        }
        for block in range.start / BLOCK_BITS..=(range.end - 1) / BLOCK_BITS {
            let origin = block * BLOCK_BITS;
            let start = range.start.saturating_sub(origin);
            let end = (range.end - origin).min(BLOCK_BITS);
            bitmap
                .blocks
                .insert(block, Container::range(start as u16, end as u16));
        }
        Ok(bitmap)
    }

    pub fn limit(&self) -> u32 {
        self.limit
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub fn cardinality(&self) -> u64 {
        self.blocks
            .values()
            .map(|container| container.len() as u64)
            .sum()
    }

    pub fn stats(&self) -> BitmapStats {
        let mut stats = BitmapStats {
            encoded_bytes: 8,
            ..BitmapStats::default()
        };
        for container in self.blocks.values() {
            if container.is_dense() {
                stats.dense_blocks += 1;
            } else {
                stats.sparse_blocks += 1;
            }
            stats.encoded_bytes += 4 + container.encoded_bytes();
            stats.cardinality += container.len() as u64;
        }
        stats
    }

    pub fn block_layout(&self) -> impl Iterator<Item = BlockLayout> + '_ {
        self.blocks.iter().map(|(block, container)| {
            let first_position = block * BLOCK_BITS;
            let encoding = if container.is_dense() {
                Encoding::Dense
            } else {
                Encoding::Sparse
            };
            BlockLayout {
                block: *block,
                first_position,
                valid_positions: (self.limit - first_position).min(BLOCK_BITS),
                cardinality: container.len(),
                encoding,
                encoded_bytes: 4 + container.encoded_bytes(),
            }
        })
    }

    pub fn contains(&self, bit: u32) -> bool {
        if bit >= self.limit {
            return false;
        }
        self.blocks
            .get(&(bit / BLOCK_BITS))
            .is_some_and(|container| container.contains((bit % BLOCK_BITS) as u16))
    }

    pub fn insert(&mut self, bit: u32) -> Result<bool> {
        if bit >= self.limit {
            return Err(Error::invalid("bit outside bitmap domain"));
        }
        Ok(self
            .blocks
            .entry(bit / BLOCK_BITS)
            .or_insert_with(Container::empty)
            .insert((bit % BLOCK_BITS) as u16))
    }

    pub fn remove(&mut self, bit: u32) -> Result<bool> {
        if bit >= self.limit {
            return Err(Error::invalid("bit outside bitmap domain"));
        }
        let block = bit / BLOCK_BITS;
        let Some(container) = self.blocks.get_mut(&block) else {
            return Ok(false);
        };
        let removed = container.remove((bit % BLOCK_BITS) as u16);
        if container.len() == 0 {
            self.blocks.remove(&block);
        }
        Ok(removed)
    }

    pub fn positions(&self) -> impl Iterator<Item = u32> + '_ {
        self.blocks.iter().flat_map(|(block, container)| {
            let origin = block * BLOCK_BITS;
            container
                .positions()
                .map(move |bit| origin + u32::from(bit))
        })
    }

    pub fn union(&self, other: &Self) -> Result<Self> {
        self.check_domain(other)?;
        let (large, small) = if self.blocks.len() < other.blocks.len() {
            (other, self)
        } else {
            (self, other)
        };
        let mut merged = large.clone();
        for (block, rhs) in &small.blocks {
            let lhs = merged.blocks.entry(*block).or_insert_with(Container::empty);
            *lhs = lhs.union(rhs);
        }
        Ok(merged)
    }

    pub fn intersection(&self, other: &Self) -> Result<Self> {
        self.check_domain(other)?;
        let (small, large) = if self.blocks.len() <= other.blocks.len() {
            (self, other)
        } else {
            (other, self)
        };
        let mut intersection = Self::empty(self.limit);
        for (block, lhs) in &small.blocks {
            let Some(rhs) = large.blocks.get(block) else {
                continue;
            };
            let result = lhs.intersection(rhs);
            if result.len() > 0 {
                intersection.blocks.insert(*block, result);
            }
        }
        Ok(intersection)
    }

    pub fn difference(&self, other: &Self) -> Result<Self> {
        self.check_domain(other)?;
        let mut result = Self::empty(self.limit);
        for (block, lhs) in &self.blocks {
            let remaining = match other.blocks.get(block) {
                Some(rhs) => lhs.difference(rhs),
                None => lhs.clone(),
            };
            if remaining.len() > 0 {
                result.blocks.insert(*block, remaining);
            }
        }
        Ok(result)
    }

    pub fn intersects(&self, other: &Self) -> Result<bool> {
        self.check_domain(other)?;
        let (small, large) = if self.blocks.len() <= other.blocks.len() {
            (self, other)
        } else {
            (other, self)
        };
        Ok(small.blocks.iter().any(|(block, left)| {
            large
                .blocks
                .get(block)
                .is_some_and(|right| left.intersects(right))
        }))
    }

    fn check_domain(&self, other: &Self) -> Result<()> {
        if self.limit != other.limit {
            return Err(Error::invalid("bitmap domain mismatch"));
        }
        Ok(())
    }

    pub(crate) fn encode(&self, output: &mut Encoder) -> Result<()> {
        output.u32(self.limit);
        output.count(self.blocks.len())?;
        for (key, container) in &self.blocks {
            output.u32(*key);
            container.encode(output);
        }
        Ok(())
    }

    pub(crate) fn decode(input: &mut Decoder<'_>, limit: u32) -> Result<Self> {
        let stored_limit = input.u32()?;
        if stored_limit != limit {
            return Err(input.error("bitmap row limit does not match the containing artifact"));
        }
        let max_blocks = limit.div_ceil(BLOCK_BITS);
        let count = input.count(max_blocks as usize, 7)?;
        let mut blocks = BTreeMap::new();
        let mut previous = None;
        for _ in 0..count {
            let key = input.u32()?;
            if key >= max_blocks || previous.is_some_and(|last| key <= last) {
                return Err(input.error("unordered or out-of-range block key"));
            }
            let remaining = (limit - key * BLOCK_BITS).min(BLOCK_BITS);
            let container = Container::decode(input, remaining as u16)?;
            blocks.insert(key, container);
            previous = Some(key);
        }
        Ok(Self { limit, blocks })
    }

    /// Walks an encoded bitmap without materializing its containers.
    ///
    /// Only the structural frame (row limit, block directory and each
    /// container's layout header) is validated; the sparse offset and dense
    /// word payloads are skipped byte-wise. This lets a reader build a
    /// directory over postings that stay encoded until a predicate actually
    /// needs them. The returned length is the exact number of payload bytes
    /// the bitmap occupies, so the caller can slice it out of the buffer.
    pub(crate) fn skip_encoded(input: &mut Decoder<'_>, limit: u32) -> Result<usize> {
        // Capture the start before consuming the bitmap's own row-limit word so
        // the returned length covers the complete encoded bitmap.
        let start = input.remaining();
        let stored_limit = input.u32()?;
        if stored_limit != limit {
            return Err(input.error("bitmap row limit does not match the containing artifact"));
        }
        let max_blocks = limit.div_ceil(BLOCK_BITS);
        let count = input.count(max_blocks as usize, 7)?;
        let mut previous = None;
        for _ in 0..count {
            let key = input.u32()?;
            if key >= max_blocks || previous.is_some_and(|last| key <= last) {
                return Err(input.error("unordered or out-of-range block key"));
            }
            let valid_end = (limit - key * BLOCK_BITS).min(BLOCK_BITS) as u16;
            let dense = input.u8()?;
            let len = input.u16()?;
            if len == 0 || len > valid_end {
                return Err(input.error("invalid container cardinality"));
            }
            let payload = match dense {
                0 if usize::from(len) <= SPARSE_MAX => usize::from(len) * 2,
                1 if usize::from(len) > SPARSE_MAX => 16 * 8,
                _ => return Err(input.error("unknown or noncanonical container tag")),
            };
            input.take(payload)?;
            previous = Some(key);
        }
        Ok(start - input.remaining())
    }
}
