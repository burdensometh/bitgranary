use super::{BLOCK_BITS, Encoding, EncodingPolicy, SPARSE_MAX};
use crate::Result;
use crate::wire::{Decoder, Encoder};

const WORD_BITS: usize = 64;
const WORDS: usize = BLOCK_BITS as usize / WORD_BITS;
type Words = [u64; WORDS];

/// A half-open interval of logical positions inside one 1,024-bit block.
type Run = (u16, u16);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Container {
    Sparse(Vec<u16>),
    Dense { words: Box<Words>, len: u16 },
    Run(Vec<Run>),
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
        fill_run(&mut words, start, end - start);
        Self::Dense {
            words: Box::new(words),
            len: end - start,
        }
    }

    pub fn len(&self) -> u16 {
        match self {
            Self::Sparse(bits) => bits.len() as u16,
            Self::Dense { len, .. } => *len,
            Self::Run(runs) => runs.iter().map(|(_, length)| *length).sum(),
        }
    }

    pub fn encoding(&self) -> Encoding {
        match self {
            Self::Sparse(_) => Encoding::Sparse,
            Self::Dense { .. } => Encoding::Dense,
            Self::Run(_) => Encoding::Run,
        }
    }

    pub fn encoded_bytes(&self) -> u64 {
        3 + match self {
            Self::Sparse(bits) => (bits.len() * 2) as u64,
            Self::Dense { .. } => (WORDS * 8) as u64,
            Self::Run(runs) => 2 + (runs.len() * 4) as u64,
        }
    }

    /// The encoding and byte cost that `encode` would produce under `policy`.
    pub fn encoded_as(&self, policy: EncodingPolicy) -> (Encoding, u64) {
        match policy {
            EncodingPolicy::Legacy => match self {
                // Legacy expands any run container into sparse or dense bytes.
                Self::Run(_) if usize::from(self.len()) <= SPARSE_MAX => {
                    (Encoding::Sparse, 3 + u64::from(self.len()) * 2)
                }
                Self::Run(_) => (Encoding::Dense, 3 + (WORDS * 8) as u64),
                _ => (self.encoding(), self.encoded_bytes()),
            },
            // A run container is only ever produced by the compact policy, and it is
            // kept because it was strictly smaller than the canonical alternatives.
            EncodingPolicy::Compact if matches!(self, Self::Run(_)) => {
                (Encoding::Run, self.encoded_bytes())
            }
            EncodingPolicy::Compact => {
                let (tag, bytes) = self.compact_plan();
                (tag, 3 + bytes)
            }
        }
    }

    fn compact_plan(&self) -> (Encoding, u64) {
        let cardinality = self.len();
        let runs = self.runs();
        let run_bytes = 2 + (runs.len() * 4) as u64;
        let alternative = if usize::from(cardinality) <= SPARSE_MAX {
            usize::from(cardinality) * 2
        } else {
            WORDS * 8
        };
        if run_bytes < alternative as u64 {
            (Encoding::Run, run_bytes)
        } else if usize::from(cardinality) <= SPARSE_MAX {
            (Encoding::Sparse, (usize::from(cardinality) * 2) as u64)
        } else {
            (Encoding::Dense, (WORDS * 8) as u64)
        }
    }

    pub fn contains(&self, bit: u16) -> bool {
        match self {
            Self::Sparse(bits) => bits.binary_search(&bit).is_ok(),
            Self::Dense { words, .. } => {
                let (index, mask) = word_location(bit);
                words[index] & mask != 0
            }
            Self::Run(runs) => run_contains(runs, bit),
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
            Self::Run(_) => {
                let mut words = self.words();
                let (index, mask) = word_location(bit);
                if words[index] & mask != 0 {
                    return false;
                }
                words[index] |= mask;
                *self = Self::from_words(words);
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
            Self::Run(_) => {
                let mut words = self.words();
                let (index, mask) = word_location(bit);
                if words[index] & mask == 0 {
                    return false;
                }
                words[index] &= !mask;
                *self = Self::from_words(words);
            }
        }
        true
    }

    pub fn positions(&self) -> Positions<'_> {
        match self {
            Self::Sparse(bits) => Positions::Sparse(bits.iter().copied()),
            Self::Dense { words, .. } => Positions::Dense(DensePositions::new(words)),
            Self::Run(runs) => Positions::Run(RunPositions::new(runs)),
        }
    }

    pub fn union(&self, other: &Self) -> Self {
        let (left, right) = (self.words(), other.words());
        Self::from_words(std::array::from_fn(|index| left[index] | right[index]))
    }

    pub fn intersection(&self, other: &Self) -> Self {
        let (left, right) = (self.words(), other.words());
        Self::from_words(std::array::from_fn(|index| left[index] & right[index]))
    }

    pub fn difference(&self, other: &Self) -> Self {
        let (left, right) = (self.words(), other.words());
        Self::from_words(std::array::from_fn(|index| left[index] & !right[index]))
    }

    pub fn intersects(&self, other: &Self) -> bool {
        let (left, right) = (self.words(), other.words());
        left.iter().zip(right.iter()).any(|(a, b)| a & b != 0)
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

    fn words(&self) -> Words {
        match self {
            Self::Sparse(bits) => Self::words_for(bits),
            Self::Dense { words, .. } => **words,
            Self::Run(runs) => {
                let mut words = [0; WORDS];
                for (start, length) in runs {
                    fill_run(&mut words, *start, *length);
                }
                words
            }
        }
    }

    /// The canonical, ascending, max-length run decomposition of the container.
    fn runs(&self) -> Vec<Run> {
        let mut runs = Vec::new();
        let mut positions = self.positions();
        let Some(first) = positions.next() else {
            return runs;
        };
        let (mut start, mut previous) = (first, first);
        for position in positions {
            if position == previous + 1 {
                previous = position;
            } else {
                runs.push((start, previous - start + 1));
                start = position;
                previous = position;
            }
        }
        runs.push((start, previous - start + 1));
        runs
    }

    pub fn encode(&self, output: &mut Encoder, policy: EncodingPolicy) {
        match policy {
            EncodingPolicy::Legacy => self.encode_legacy(output),
            EncodingPolicy::Compact => self.encode_compact(output),
        }
    }

    /// Writes the original v1 representation. Run containers are expanded so that
    /// artifacts written by this policy stay byte-compatible with older readers.
    fn encode_legacy(&self, output: &mut Encoder) {
        match self {
            Self::Sparse(bits) => {
                output.u8(0);
                output.u16(bits.len() as u16);
                for bit in bits {
                    output.u16(*bit);
                }
            }
            Self::Dense { words, len } => {
                output.u8(1);
                output.u16(*len);
                for word in words.iter() {
                    output.u64(*word);
                }
            }
            Self::Run(_) => {
                let len = self.len();
                if usize::from(len) <= SPARSE_MAX {
                    output.u8(0);
                    output.u16(len);
                    for position in self.positions() {
                        output.u16(position);
                    }
                } else {
                    output.u8(1);
                    output.u16(len);
                    for word in self.words().iter() {
                        output.u64(*word);
                    }
                }
            }
        }
    }

    /// Chooses the smallest canonical container, including run encoding for long
    /// contiguous intervals. This is the format produced by index migration.
    fn encode_compact(&self, output: &mut Encoder) {
        let cardinality = self.len();
        match self.compact_plan() {
            (Encoding::Run, _) => {
                let runs = self.runs();
                output.u8(2);
                output.u16(cardinality);
                output.u16(runs.len() as u16);
                for (start, length) in runs {
                    output.u16(start);
                    output.u16(length);
                }
            }
            (Encoding::Sparse, _) => {
                output.u8(0);
                output.u16(cardinality);
                for position in self.positions() {
                    output.u16(position);
                }
            }
            (Encoding::Dense, _) => {
                output.u8(1);
                output.u16(cardinality);
                for word in self.words().iter() {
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
            2 => {
                let max_runs = usize::from(valid_end).div_ceil(2);
                let count = usize::from(input.u16()?);
                if count == 0 || count > max_runs {
                    return Err(input.error("invalid run count"));
                }
                let mut runs = Vec::with_capacity(count);
                let mut total = 0u32;
                let mut previous_end = 0u16;
                for index in 0..count {
                    let start = input.u16()?;
                    let length = input.u16()?;
                    if length == 0 {
                        return Err(input.error("empty run interval"));
                    }
                    let end = u32::from(start) + u32::from(length);
                    if end > u32::from(valid_end) {
                        return Err(input.error("run tail includes padding positions"));
                    }
                    if index > 0 && start <= previous_end {
                        return Err(input.error("unordered, overlapping or adjacent runs"));
                    }
                    runs.push((start, length));
                    total += u32::from(length);
                    previous_end = end as u16;
                }
                if total != u32::from(len) {
                    return Err(input.error("run cardinality does not match payload"));
                }
                let alternative = if usize::from(len) <= SPARSE_MAX {
                    usize::from(len) * 2
                } else {
                    WORDS * 8
                };
                if 2 + runs.len() * 4 >= alternative {
                    return Err(input.error("noncanonical run container"));
                }
                Ok(Self::Run(runs))
            }
            _ => Err(input.error("unknown or noncanonical container tag")),
        }
    }
}

fn run_contains(runs: &[Run], bit: u16) -> bool {
    match runs.binary_search_by(|(start, _)| start.cmp(&bit)) {
        Ok(_) => true,
        Err(0) => false,
        Err(index) => {
            let (start, length) = runs[index - 1];
            u32::from(bit) < u32::from(start) + u32::from(length)
        }
    }
}

fn fill_run(words: &mut Words, start: u16, length: u16) {
    let end = usize::from(start) + usize::from(length);
    let mut bit = usize::from(start);
    while bit < end {
        let index = bit / WORD_BITS;
        let offset = bit % WORD_BITS;
        let take = (WORD_BITS - offset).min(end - bit);
        words[index] |= low_bits(take as u16) << offset;
        bit += take;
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
    Run(RunPositions<'a>),
}

impl Iterator for Positions<'_> {
    type Item = u16;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Sparse(iter) => iter.next(),
            Self::Dense(iter) => iter.next(),
            Self::Run(iter) => iter.next(),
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

pub(super) struct RunPositions<'a> {
    runs: std::slice::Iter<'a, Run>,
    next_start: u16,
    remaining: u16,
}

impl<'a> RunPositions<'a> {
    fn new(runs: &'a [Run]) -> Self {
        Self {
            runs: runs.iter(),
            next_start: 0,
            remaining: 0,
        }
    }
}

impl Iterator for RunPositions<'_> {
    type Item = u16;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.remaining > 0 {
                let position = self.next_start;
                self.next_start += 1;
                self.remaining -= 1;
                return Some(position);
            }
            let (start, length) = *self.runs.next()?;
            self.next_start = start;
            self.remaining = length;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(container: &Container, policy: EncodingPolicy) -> Vec<u8> {
        let mut output = Encoder::default();
        container.encode(&mut output, policy);
        output.bytes()
    }

    fn decode(bytes: &[u8], valid_end: u16) -> Result<Container> {
        let mut input = Decoder::new(bytes, "container");
        let container = Container::decode(&mut input, valid_end)?;
        input.finish()?;
        Ok(container)
    }

    #[test]
    fn compact_encoding_uses_runs_for_contiguous_intervals() {
        let full = Container::range(0, BLOCK_BITS as u16);
        let bytes = encode(&full, EncodingPolicy::Compact);
        assert_eq!(bytes[0], 2);
        let decoded = decode(&bytes, BLOCK_BITS as u16).unwrap();
        assert_eq!(decoded.encoding(), Encoding::Run);
        assert_eq!(decoded.len(), BLOCK_BITS as u16);
        assert_eq!(
            decoded.positions().collect::<Vec<_>>(),
            (0..BLOCK_BITS as u16).collect::<Vec<_>>()
        );

        let tail = Container::range(0, 37);
        assert_eq!(encode(&tail, EncodingPolicy::Compact)[0], 2);
        assert_eq!(tail.encoding(), Encoding::Sparse);
        assert_eq!(encode(&tail, EncodingPolicy::Legacy)[0], 0);
    }

    #[test]
    fn decoding_rejects_malformed_run_payloads() {
        let mut valid = Encoder::default();
        valid.u8(2);
        valid.u16(6);
        valid.u16(1);
        valid.u16(4);
        valid.u16(6);
        let valid = valid.bytes();
        assert_eq!(decode(&valid, 64).unwrap().len(), 6);

        let mut padding = Encoder::default();
        padding.u8(2);
        padding.u16(10);
        padding.u16(1);
        padding.u16(60);
        padding.u16(10);
        assert!(decode(&padding.bytes(), 1).is_err());

        let mut adjacent = Encoder::default();
        adjacent.u8(2);
        adjacent.u16(10);
        adjacent.u16(2);
        adjacent.u16(1);
        adjacent.u16(4);
        adjacent.u16(5);
        adjacent.u16(5);
        assert!(decode(&adjacent.bytes(), 64).is_err());

        let mut miscount = Encoder::default();
        miscount.u8(2);
        miscount.u16(11);
        miscount.u16(1);
        miscount.u16(1);
        miscount.u16(9);
        assert!(decode(&miscount.bytes(), 64).is_err());
    }

    #[test]
    fn compact_and_legacy_agree_on_every_set_position() {
        let layouts: Vec<Vec<u16>> = vec![
            vec![0, 1, 2, 3, 500, 501, 900],
            vec![7],
            (0..BLOCK_BITS as u16).collect(),
            (0..BLOCK_BITS as u16).filter(|bit| bit % 3 != 0).collect(),
            (0..BLOCK_BITS as u16).rev().take(300).collect(),
        ];
        for positions in layouts {
            let mut bits = positions.clone();
            bits.sort_unstable();
            let mut container = Container::empty();
            for bit in &bits {
                assert!(container.insert(*bit));
            }
            let legacy = decode(
                &encode(&container, EncodingPolicy::Legacy),
                BLOCK_BITS as u16,
            )
            .unwrap();
            let compact = decode(
                &encode(&container, EncodingPolicy::Compact),
                BLOCK_BITS as u16,
            )
            .unwrap();
            assert_eq!(legacy.positions().collect::<Vec<_>>(), bits);
            assert_eq!(compact.positions().collect::<Vec<_>>(), bits);
            assert_eq!(legacy.len(), compact.len());
            for bit in 0..BLOCK_BITS as u16 {
                assert_eq!(legacy.contains(bit), compact.contains(bit));
            }
        }
    }
}
