use super::{BLOCK_BITS, SPARSE_MAX};
use crate::Result;
use crate::wire::{Decoder, Encoder};

const WORD_BITS: usize = 64;
const WORDS: usize = BLOCK_BITS as usize / WORD_BITS;
type Words = [u64; WORDS];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Container {
    Sparse(Vec<u16>),
    Dense { words: Box<Words>, len: u16 },
}

impl Container {
    pub fn empty() -> Self {
        Self::Sparse(Vec::new())
    }

    pub fn prefix(end: u16) -> Self {
        Self::range(0, end)
    }

    pub fn range(start: u16, end: u16) -> Self {
        if usize::from(end - start) <= SPARSE_MAX {
            return Self::Sparse((start..end).collect());
        }
        let mut words = [0; WORDS];
        for (index, word) in words.iter_mut().enumerate() {
            let origin = (index * WORD_BITS) as u16;
            let from = start.saturating_sub(origin).min(64);
            let to = end.saturating_sub(origin).min(64);
            *word = low_bits(to) & !low_bits(from);
        }
        Self::Dense {
            words: Box::new(words),
            len: end - start,
        }
    }

    pub fn len(&self) -> u16 {
        match self {
            Self::Sparse(bits) => bits.len() as u16,
            Self::Dense { len, .. } => *len,
        }
    }

    pub fn is_dense(&self) -> bool {
        matches!(self, Self::Dense { .. })
    }

    pub fn encoded_bytes(&self) -> u64 {
        3 + match self {
            Self::Sparse(bits) => (bits.len() * 2) as u64,
            Self::Dense { .. } => (WORDS * 8) as u64,
        }
    }

    pub fn contains(&self, bit: u16) -> bool {
        match self {
            Self::Sparse(bits) => bits.binary_search(&bit).is_ok(),
            Self::Dense { words, .. } => {
                let (index, mask) = word_location(bit);
                words[index] & mask != 0
            }
        }
    }

    pub fn insert(&mut self, bit: u16) -> bool {
        match self {
            Self::Sparse(bits) => {
                let Err(index) = bits.binary_search(&bit) else {
                    return false;
                };
                bits.insert(index, bit);
                if bits.len() > SPARSE_MAX {
                    *self = Self::from_words(Self::words_for(bits));
                }
            }
            Self::Dense { words, len } => {
                let (index, mask) = word_location(bit);
                if words[index] & mask != 0 {
                    return false;
                }
                words[index] |= mask;
                *len += 1;
            }
        }
        true
    }

    pub fn remove(&mut self, bit: u16) -> bool {
        match self {
            Self::Sparse(bits) => {
                let Ok(index) = bits.binary_search(&bit) else {
                    return false;
                };
                bits.remove(index);
            }
            Self::Dense { words, len } => {
                let (index, mask) = word_location(bit);
                if words[index] & mask == 0 {
                    return false;
                }
                words[index] &= !mask;
                *len -= 1;
                if usize::from(*len) <= SPARSE_MAX {
                    *self = Self::Sparse(DensePositions::new(words).collect());
                }
            }
        }
        true
    }

    pub fn positions(&self) -> Positions<'_> {
        match self {
            Self::Sparse(bits) => Positions::Sparse(bits.iter().copied()),
            Self::Dense { words, .. } => Positions::Dense(DensePositions::new(words)),
        }
    }

    pub fn union(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Sparse(lhs), Self::Sparse(rhs)) => {
                let mut merged = Vec::with_capacity(lhs.len() + rhs.len());
                let (mut left, mut right) = (lhs.iter().peekable(), rhs.iter().peekable());
                while let (Some(a), Some(b)) = (left.peek(), right.peek()) {
                    match a.cmp(b) {
                        std::cmp::Ordering::Less => merged.extend(left.next().copied()),
                        std::cmp::Ordering::Greater => merged.extend(right.next().copied()),
                        std::cmp::Ordering::Equal => {
                            merged.extend(left.next().copied());
                            right.next();
                        }
                    }
                }
                merged.extend(left.copied());
                merged.extend(right.copied());
                if merged.len() <= SPARSE_MAX {
                    Self::Sparse(merged)
                } else {
                    Self::from_words(Self::words_for(&merged))
                }
            }
            (Self::Dense { words, .. }, Self::Sparse(bits))
            | (Self::Sparse(bits), Self::Dense { words, .. }) => {
                let mut merged = **words;
                for bit in bits {
                    let (index, mask) = word_location(*bit);
                    merged[index] |= mask;
                }
                Self::from_words(merged)
            }
            (Self::Dense { words: lhs, .. }, Self::Dense { words: rhs, .. }) => {
                Self::from_words(std::array::from_fn(|index| lhs[index] | rhs[index]))
            }
        }
    }

    pub fn intersection(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Sparse(bits), right) | (right, Self::Sparse(bits)) => Self::Sparse(
                bits.iter()
                    .copied()
                    .filter(|bit| right.contains(*bit))
                    .collect(),
            ),
            (Self::Dense { words: lhs, .. }, Self::Dense { words: rhs, .. }) => {
                Self::from_words(std::array::from_fn(|index| lhs[index] & rhs[index]))
            }
        }
    }

    pub fn difference(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Sparse(bits), right) => Self::Sparse(
                bits.iter()
                    .copied()
                    .filter(|bit| !right.contains(*bit))
                    .collect(),
            ),
            (Self::Dense { words, .. }, Self::Sparse(bits)) => {
                let mut remaining = **words;
                for bit in bits {
                    let (index, mask) = word_location(*bit);
                    remaining[index] &= !mask;
                }
                Self::from_words(remaining)
            }
            (Self::Dense { words: lhs, .. }, Self::Dense { words: rhs, .. }) => {
                Self::from_words(std::array::from_fn(|index| lhs[index] & !rhs[index]))
            }
        }
    }

    pub fn intersects(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Sparse(bits), right) | (right, Self::Sparse(bits)) => {
                bits.iter().any(|bit| right.contains(*bit))
            }
            (Self::Dense { words: lhs, .. }, Self::Dense { words: rhs, .. }) => {
                lhs.iter().zip(rhs.iter()).any(|(a, b)| a & b != 0)
            }
        }
    }

    fn from_words(words: Words) -> Self {
        let len = words
            .iter()
            .map(|word| word.count_ones() as u16)
            .sum::<u16>();
        if usize::from(len) <= SPARSE_MAX {
            Self::Sparse(DensePositions::new(&words).collect())
        } else {
            Self::Dense {
                words: Box::new(words),
                len,
            }
        }
    }

    fn words_for(bits: &[u16]) -> Words {
        let mut words = [0; WORDS];
        for bit in bits {
            let (index, mask) = word_location(*bit);
            words[index] |= mask;
        }
        words
    }

    pub fn encode(&self, output: &mut Encoder) {
        output.u8(u8::from(self.is_dense()));
        output.u16(self.len());
        match self {
            Self::Sparse(bits) => {
                for bit in bits {
                    output.u16(*bit);
                }
            }
            Self::Dense { words, .. } => {
                for word in words.iter() {
                    output.u64(*word);
                }
            }
        }
    }

    pub fn decode(input: &mut Decoder<'_>, valid_end: u16) -> Result<Self> {
        let tag = input.u8()?;
        let len = input.u16()?;
        if len == 0 || len > valid_end {
            return Err(input.error("invalid container cardinality"));
        }
        match tag {
            0 if usize::from(len) <= SPARSE_MAX => {
                let mut bits = Vec::with_capacity(usize::from(len));
                for _ in 0..len {
                    let position = input.u16()?;
                    if position >= valid_end || bits.last().is_some_and(|last| position <= *last) {
                        return Err(input.error("unordered or out-of-range sparse position"));
                    }
                    bits.push(position);
                }
                Ok(Self::Sparse(bits))
            }
            1 if usize::from(len) > SPARSE_MAX => {
                let mut words = [0; WORDS];
                for (index, word) in words.iter_mut().enumerate() {
                    *word = input.u64()?;
                    let remaining = valid_end.saturating_sub((index * WORD_BITS) as u16).min(64);
                    if *word & !low_bits(remaining) != 0 {
                        return Err(input.error("dense tail includes padding bits"));
                    }
                }
                let actual: u16 = words.iter().map(|word| word.count_ones() as u16).sum();
                if len != actual {
                    return Err(input.error("dense cardinality does not match payload"));
                }
                Ok(Self::Dense {
                    words: Box::new(words),
                    len,
                })
            }
            _ => Err(input.error("unknown or noncanonical container tag")),
        }
    }

    /// Decodes one container from a standalone byte slice, requiring it to be consumed exactly.
    pub fn decode_bytes(bytes: &[u8], valid_end: u16) -> Result<Self> {
        let mut input = Decoder::new(bytes, "shared block");
        let container = Self::decode(&mut input, valid_end)?;
        input.finish()?;
        Ok(container)
    }
}

fn word_location(bit: u16) -> (usize, u64) {
    let bit = usize::from(bit);
    (bit / WORD_BITS, 1u64 << (bit % WORD_BITS))
}

fn low_bits(count: u16) -> u64 {
    if count == 64 {
        u64::MAX
    } else {
        (1u64 << count) - 1
    }
}

pub(super) enum Positions<'a> {
    Sparse(std::iter::Copied<std::slice::Iter<'a, u16>>),
    Dense(DensePositions<'a>),
}

impl Iterator for Positions<'_> {
    type Item = u16;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Sparse(iter) => iter.next(),
            Self::Dense(iter) => iter.next(),
        }
    }
}

pub(super) struct DensePositions<'a> {
    words: &'a Words,
    word_index: usize,
    pending: u64,
}

impl<'a> DensePositions<'a> {
    fn new(words: &'a Words) -> Self {
        Self {
            words,
            word_index: 0,
            pending: words[0],
        }
    }
}

impl Iterator for DensePositions<'_> {
    type Item = u16;

    fn next(&mut self) -> Option<Self::Item> {
        while self.pending == 0 {
            if self.word_index + 1 >= WORDS {
                return None;
            }
            self.word_index += 1;
            self.pending = self.words[self.word_index];
        }
        let offset = self.pending.trailing_zeros() as usize;
        self.pending &= self.pending - 1;
        Some((self.word_index * WORD_BITS + offset) as u16)
    }
}
