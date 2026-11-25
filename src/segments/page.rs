use crate::wire::{Decoder, Encoder, MAX_PAYLOAD_BYTES, frame, unframe};
use crate::{Error, Result, RowId};
use std::collections::{BTreeMap, BTreeSet};

use super::{Column, Kind, Schema, Value};

const MAGIC: [u8; 4] = *b"BGSG";
const MISSING: u32 = u32::MAX;
pub(crate) const MAX_ROWS: u32 = 262_144;

#[derive(Clone, Debug)]
pub(crate) struct ColumnPage {
    pub id: u64,
    pub first_row: RowId,
    pub count: u32,
    pub columns: Vec<ColumnData>,
}

impl ColumnPage {
    pub fn from_rows(
        id: u64,
        first_row: RowId,
        schema: &Schema,
        rows: Vec<Vec<Value>>,
    ) -> Result<Self> {
        if rows.len() > MAX_ROWS as usize {
            return Err(Error::invalid("too many rows for one v1 segment"));
        }
        first_row
            .checked_add(rows.len() as u64)
            .ok_or_else(|| Error::invalid("logical row range overflow"))?;
        let count = rows.len() as u32;
        let mut builders: Vec<_> = schema
            .columns()
            .iter()
            .map(|column| match column.kind() {
                Kind::Integer => Builder::Integer(Vec::with_capacity(rows.len())),
                Kind::Text => Builder::Text {
                    dictionary: Vec::new(),
                    ids: BTreeMap::new(),
                    codes: Vec::with_capacity(rows.len()),
                },
            })
            .collect();
        // Account for the segment header, type tags and text dictionary lengths.
        let mut payload_bytes = 24 + builders.iter().map(Builder::header_size).sum::<usize>();
        for row in rows {
            schema.validate_row(&row)?;
            for (builder, value) in builders.iter_mut().zip(row) {
                payload_bytes += builder.push(value);
                if payload_bytes > MAX_PAYLOAD_BYTES {
                    return Err(Error::invalid("column page exceeds v1 payload limit"));
                }
            }
        }
        let columns = builders.into_iter().map(Builder::finish).collect();
        Ok(Self {
            id,
            first_row,
            count,
            columns,
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut output = Encoder::default();
        output.u64(self.id);
        output.u64(self.first_row);
        output.u32(self.count);
        output.count(self.columns.len())?;
        for column in &self.columns {
            column.encode(&mut output)?;
        }
        frame(MAGIC, output)
    }

    pub fn decode(bytes: &[u8], schema: &Schema) -> Result<Self> {
        let mut input = unframe(bytes, MAGIC, "segment")?;
        let id = input.u64()?;
        let first_row = input.u64()?;
        let count = input.u32()?;
        if id == 0
            || first_row == 0
            || count > MAX_ROWS
            || first_row.checked_add(u64::from(count)).is_none()
        {
            return Err(input.error("invalid logical row interval"));
        }
        let number = input.count(schema.columns().len(), 1)?;
        if number != schema.columns().len() {
            return Err(input.error("column count differs from schema"));
        }
        let mut columns = Vec::with_capacity(number);
        for schema_column in schema.columns() {
            columns.push(ColumnData::decode(&mut input, schema_column, count)?);
        }
        input.finish()?;
        Ok(Self {
            id,
            first_row,
            count,
            columns,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cell<'a> {
    Null,
    Integer(i32),
    Text(&'a str),
}

impl Cell<'_> {
    pub fn into_value(self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Integer(value) => Value::Integer(value),
            Self::Text(value) => Value::Text(value.to_owned()),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ColumnData {
    Integer(Vec<Option<i32>>),
    Text {
        dictionary: Vec<String>,
        codes: Vec<u32>,
    },
}

impl ColumnData {
    pub fn kind(&self) -> Kind {
        match self {
            Self::Integer(_) => Kind::Integer,
            Self::Text { .. } => Kind::Text,
        }
    }

    pub fn value(&self, position: u32) -> Result<Cell<'_>> {
        let position = position as usize;
        match self {
            Self::Integer(values) => match values.get(position) {
                Some(Some(value)) => Ok(Cell::Integer(*value)),
                Some(None) => Ok(Cell::Null),
                None => Err(Error::corrupt("integer row position outside column")),
            },
            Self::Text { dictionary, codes } => match codes.get(position) {
                Some(&MISSING) => Ok(Cell::Null),
                Some(code) => dictionary
                    .get(*code as usize)
                    .map(|text| Cell::Text(text))
                    .ok_or_else(|| Error::corrupt("dictionary code outside column domain")),
                None => Err(Error::corrupt("text row position outside column")),
            },
        }
    }

    pub fn text_code(&self, position: u32) -> Option<u32> {
        match self {
            Self::Text { codes, .. } => codes
                .get(position as usize)
                .copied()
                .filter(|code| *code != MISSING),
            Self::Integer(_) => None,
        }
    }

    pub fn dictionary(&self) -> &[String] {
        match self {
            Self::Text { dictionary, .. } => dictionary,
            Self::Integer(_) => &[],
        }
    }

    fn encode(&self, output: &mut Encoder) -> Result<()> {
        output.u8(self.kind().tag());
        match self {
            Self::Integer(values) => {
                for value in values {
                    output.u8(u8::from(value.is_some()));
                    if let Some(number) = value {
                        output.i32(*number);
                    }
                }
            }
            Self::Text { dictionary, codes } => {
                output.count(dictionary.len())?;
                for text in dictionary {
                    output.text(text)?;
                }
                for code in codes {
                    output.u32(*code);
                }
            }
        }
        Ok(())
    }

    fn decode(input: &mut Decoder<'_>, schema: &Column, count: u32) -> Result<Self> {
        let kind = Kind::from_tag(input.u8()?, input)?;
        if kind != schema.kind() {
            return Err(input.error("column type differs from schema"));
        }
        match kind {
            Kind::Integer => {
                if input.remaining() < count as usize {
                    return Err(input.error("truncated integer column"));
                }
                let mut values = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    values.push(match input.u8()? {
                        0 if schema.nullable() => None,
                        1 => Some(input.i32()?),
                        _ => return Err(input.error("invalid integer presence tag")),
                    });
                }
                Ok(Self::Integer(values))
            }
            Kind::Text => {
                let count_dictionary = input.count(count as usize, 4)?;
                let mut raw_dictionary = Vec::with_capacity(count_dictionary);
                let mut unique = BTreeSet::new();
                for _ in 0..count_dictionary {
                    let text = input.text()?;
                    schema
                        .check_text(text)
                        .map_err(|err| input.error(&err.to_string()))?;
                    if !unique.insert(text) {
                        return Err(input.error("duplicate v1 dictionary value"));
                    }
                    raw_dictionary.push(text);
                }
                if input.remaining() < count as usize * 4 {
                    return Err(input.error("truncated text column"));
                }
                let mut codes = Vec::with_capacity(count as usize);
                let mut next_new = 0;
                for _ in 0..count {
                    let code = input.u32()?;
                    if code == MISSING && schema.nullable() {
                        codes.push(code);
                        continue;
                    }
                    if code as usize >= count_dictionary || code > next_new {
                        return Err(
                            input.error("invalid dictionary code or first appearance order")
                        );
                    }
                    if code == next_new {
                        next_new += 1;
                    }
                    codes.push(code);
                }
                if next_new as usize != count_dictionary {
                    return Err(input.error("unused v1 dictionary entry"));
                }
                let dictionary = raw_dictionary.into_iter().map(str::to_owned).collect();
                Ok(Self::Text { dictionary, codes })
            }
        }
    }
}

enum Builder {
    Integer(Vec<Option<i32>>),
    Text {
        dictionary: Vec<String>,
        ids: BTreeMap<String, u32>,
        codes: Vec<u32>,
    },
}

impl Builder {
    fn header_size(&self) -> usize {
        match self {
            Self::Integer(_) => 1,
            Self::Text { .. } => 5,
        }
    }

    fn push(&mut self, value: Value) -> usize {
        match (self, value) {
            (Self::Integer(values), Value::Null) => {
                values.push(None);
                1
            }
            (Self::Integer(values), Value::Integer(value)) => {
                values.push(Some(value));
                5
            }
            (Self::Text { codes, .. }, Value::Null) => {
                codes.push(MISSING);
                4
            }
            (
                Self::Text {
                    dictionary,
                    ids,
                    codes,
                },
                Value::Text(text),
            ) => {
                let mut added = 4;
                let code = ids.entry(text).or_insert_with_key(|key| {
                    let code = dictionary.len() as u32;
                    added += 4 + key.len();
                    dictionary.push(key.clone());
                    code
                });
                codes.push(*code);
                added
            }
            _ => unreachable!("row validated before encoding"),
        }
    }

    fn finish(self) -> ColumnData {
        match self {
            Self::Integer(values) => ColumnData::Integer(values),
            Self::Text {
                dictionary, codes, ..
            } => ColumnData::Text { dictionary, codes },
        }
    }
}
