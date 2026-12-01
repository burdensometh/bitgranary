use super::{Bitmap, BitmapStats, EncodingPolicy};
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

    pub fn stats_as(&self, policy: EncodingPolicy) -> BitmapStats {
        let mut stats = self.nulls.stats_as(policy);
        for bitmap in self.entries.values() {
            stats.accumulate(bitmap.stats_as(policy));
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

    pub fn encode(&self, output: &mut Encoder, policy: EncodingPolicy) -> Result<()> {
        self.nulls.encode(output, policy)?;
        output.count(self.entries.len())?;
        for (key, bitmap) in &self.entries {
            match key {
                Key::Integer(value) => output.i32(*value),
                Key::Text(code) => output.u32(*code),
            }
            bitmap.encode(output, policy)?;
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
