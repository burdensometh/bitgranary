use super::{Bitmap, BitmapStats};
use crate::segments::{Cell, ColumnData, IntWidth, Kind};
use crate::wire::{Decoder, Encoder};
use crate::{Error, Result};
use std::collections::BTreeMap;

/// Physical key encoding of an integer index, matching the segment page tags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyEncoding {
    I32,
    I64,
    Text,
}

impl KeyEncoding {
    pub(crate) fn from_column(column: &ColumnData) -> Self {
        match column {
            ColumnData::Integer { width, .. } => match width {
                IntWidth::I32 => Self::I32,
                IntWidth::I64 => Self::I64,
            },
            ColumnData::Text { .. } => Self::Text,
        }
    }

    pub(crate) fn tag(self) -> u8 {
        match self {
            Self::I32 => Kind::Integer.tag(),
            Self::I64 => 3,
            Self::Text => Kind::Text.tag(),
        }
    }

    pub(crate) fn from_tag(tag: u8, input: &Decoder<'_>) -> Result<Self> {
        match tag {
            1 => Ok(Self::I32),
            2 => Ok(Self::Text),
            3 => Ok(Self::I64),
            _ => Err(input.error("unknown index key encoding")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Key {
    Integer(i64),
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
    encoding: KeyEncoding,
}

impl ColumnIndex {
    pub fn build(column: &ColumnData, domain: &Bitmap) -> Result<Self> {
        let mut index = Self {
            nulls: Bitmap::empty(domain.limit()),
            entries: BTreeMap::new(),
            encoding: KeyEncoding::from_column(column),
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
        Ok(Self {
            nulls,
            entries,
            encoding: self.encoding,
        })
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

    pub fn encoding(&self) -> KeyEncoding {
        self.encoding
    }

    pub fn encode(&self, output: &mut Encoder) -> Result<()> {
        self.nulls.encode(output)?;
        output.count(self.entries.len())?;
        for (key, bitmap) in &self.entries {
            match (key, self.encoding) {
                (Key::Integer(value), KeyEncoding::I32) => {
                    output.i32(i32::try_from(*value).map_err(|_| {
                        Error::corrupt("i32 index holds a key outside its domain")
                    })?)
                }
                (Key::Integer(value), KeyEncoding::I64) => output.i64(*value),
                (Key::Text(code), KeyEncoding::Text) => output.u32(*code),
                _ => return Err(Error::corrupt("index key does not match its encoding")),
            }
            bitmap.encode(output)?;
        }
        Ok(())
    }

    pub fn decode(
        input: &mut Decoder<'_>,
        encoding: KeyEncoding,
        limit: u32,
        dictionary_len: usize,
    ) -> Result<Self> {
        let nulls = Bitmap::decode(input, limit)?;
        let max_keys = match encoding {
            KeyEncoding::Text => dictionary_len,
            KeyEncoding::I32 | KeyEncoding::I64 => limit as usize,
        };
        let key_width = match encoding {
            KeyEncoding::I32 | KeyEncoding::Text => 4,
            KeyEncoding::I64 => 8,
        };
        let number = input.count(max_keys, 8 + key_width)?;
        let mut entries = BTreeMap::new();
        for _ in 0..number {
            let key = match encoding {
                KeyEncoding::I32 => Key::Integer(i64::from(input.i32()?)),
                KeyEncoding::I64 => Key::Integer(input.i64()?),
                KeyEncoding::Text => {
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
        Ok(Self {
            nulls,
            entries,
            encoding,
        })
    }
}
