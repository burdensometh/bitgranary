use crate::wire::{Decoder, Encoder, MAX_TEXT_BYTES};
use crate::{Error, Result};
use std::collections::BTreeSet;
use std::fmt;

pub(crate) const MAX_COLUMNS: usize = 64;
const MAX_COLUMN_BYTES: usize = 64;
const MAX_ENUM_VALUES: usize = 4096;
// Marks the optional trailing width feature section in an encoded schema.
const FEATURE_MAGIC: u32 = 0x46_57_49_36; // ASCII "FWI6", little-endian on the wire.

/// Physical width of an integer column's signed domain.
///
/// `I32` columns honor the original v1 32-bit contract: writes outside
/// `i32::MIN..=i32::MAX` are rejected. `I64` columns accept the full signed
/// 64-bit domain. The width is a schema property; existing 32-bit segments
/// remain readable after a column is widened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum IntWidth {
    I32,
    I64,
}

impl IntWidth {
    pub(crate) fn feature_tag(self) -> u8 {
        match self {
            Self::I32 => 4,
            Self::I64 => 8,
        }
    }

    pub(crate) fn from_feature_tag(tag: u8, input: &Decoder<'_>) -> Result<Self> {
        match tag {
            4 => Ok(Self::I32),
            8 => Ok(Self::I64),
            _ => Err(input.error("unknown integer width feature")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Integer,
    Text,
}

impl Kind {
    pub(crate) fn from_tag(tag: u8, input: &Decoder<'_>) -> Result<Self> {
        match tag {
            1 => Ok(Self::Integer),
            2 => Ok(Self::Text),
            _ => Err(input.error("unknown column type")),
        }
    }

    pub(crate) fn tag(self) -> u8 {
        match self {
            Self::Integer => 1,
            Self::Text => 2,
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Integer => f.write_str("int"),
            Self::Text => f.write_str("text"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Value {
    Null,
    Integer(i64),
    Text(String),
}

impl Value {
    pub fn kind(&self) -> Option<Kind> {
        match self {
            Self::Null => None,
            Self::Integer(_) => Some(Kind::Integer),
            Self::Text(_) => Some(Kind::Text),
        }
    }
}

impl From<i32> for Value {
    fn from(value: i32) -> Self {
        Self::Integer(i64::from(value))
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::Integer(value)
    }
}

impl From<&str> for Value {
    fn from(text: &str) -> Self {
        Self::Text(text.to_owned())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    name: String,
    kind: Kind,
    nullable: bool,
    width: IntWidth,
    domain: Option<BTreeSet<String>>,
}

impl Column {
    pub fn new(name: impl Into<String>, kind: Kind, nullable: bool) -> Result<Self> {
        Self::with_width(name, kind, nullable, IntWidth::I32)
    }

    /// Declares a column with an explicit integer width. Text columns always use `I32`
    /// as a placeholder; the width only governs integer columns.
    pub fn with_width(
        name: impl Into<String>,
        kind: Kind,
        nullable: bool,
        width: IntWidth,
    ) -> Result<Self> {
        let name = name.into();
        let mut bytes = name.bytes();
        if name.len() > MAX_COLUMN_BYTES
            || !bytes
                .next()
                .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
            || !bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(Error::invalid(format!("invalid column name {name:?}")));
        }
        if ["AND", "OR", "NOT", "NULL", "IS", "BETWEEN"]
            .iter()
            .any(|kw| name.eq_ignore_ascii_case(kw))
        {
            return Err(Error::invalid(format!("reserved column name {name:?}")));
        }
        Ok(Self {
            name,
            kind,
            nullable,
            width: if kind == Kind::Integer {
                width
            } else {
                IntWidth::I32
            },
            domain: None,
        })
    }

    pub fn enumeration(
        name: impl Into<String>,
        nullable: bool,
        labels: impl IntoIterator<Item = String>,
    ) -> Result<Self> {
        let mut column = Self::new(name, Kind::Text, nullable)?;
        let mut domain = BTreeSet::new();
        for label in labels {
            if label.len() > MAX_TEXT_BYTES
                || domain.len() == MAX_ENUM_VALUES
                || !domain.insert(label)
            {
                return Err(Error::invalid("invalid or duplicate enum label"));
            }
        }
        if domain.is_empty() {
            return Err(Error::invalid(
                "enum domain must contain at least one label",
            ));
        }
        column.domain = Some(domain);
        Ok(column)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn nullable(&self) -> bool {
        self.nullable
    }

    /// Signed width of an integer column. Returns `I32` for non-integer columns.
    pub fn int_width(&self) -> IntWidth {
        self.width
    }

    pub(crate) fn set_int_width(&mut self, width: IntWidth) {
        if self.kind == Kind::Integer {
            self.width = width;
        }
    }

    pub fn enum_values(&self) -> Option<&BTreeSet<String>> {
        self.domain.as_ref()
    }

    pub(crate) fn check(&self, value: &Value) -> Result<()> {
        match value {
            Value::Null if self.nullable => Ok(()),
            _ if value.kind() != Some(self.kind) => Err(Error::invalid(format!(
                "unexpected type or NULL in column {}",
                self.name
            ))),
            Value::Integer(number) => self.check_integer(*number),
            Value::Text(text) => self.check_text(text),
            Value::Null => unreachable!("NULL matched by an earlier arm"),
        }
    }

    pub(crate) fn check_integer(&self, number: i64) -> Result<()> {
        if self.width == IntWidth::I32
            && !(i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&number)
        {
            return Err(Error::invalid(format!(
                "integer is outside the 32-bit domain of column {}",
                self.name
            )));
        }
        Ok(())
    }

    pub(crate) fn check_text(&self, text: &str) -> Result<()> {
        if text.len() > MAX_TEXT_BYTES {
            return Err(Error::invalid(format!(
                "text is too long in column {}",
                self.name
            )));
        }
        if self
            .domain
            .as_ref()
            .is_some_and(|domain| !domain.contains(text))
        {
            return Err(Error::invalid(format!(
                "text is outside enum domain {}",
                self.name
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schema {
    columns: Vec<Column>,
}

impl Schema {
    pub fn new(columns: Vec<Column>) -> Result<Self> {
        if columns.is_empty() || columns.len() > MAX_COLUMNS {
            return Err(Error::invalid("schema column count outside v1 bounds"));
        }
        let mut names = BTreeSet::new();
        for column in &columns {
            if !names.insert(column.name()) {
                return Err(Error::invalid(format!(
                    "duplicate column {}",
                    column.name()
                )));
            }
        }
        Ok(Self { columns })
    }

    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    pub(crate) fn columns_mut(&mut self) -> &mut [Column] {
        &mut self.columns
    }

    pub fn resolve(&self, name: &str) -> Result<usize> {
        self.columns
            .iter()
            .position(|column| column.name == name)
            .ok_or_else(|| Error::invalid(format!("unknown column {name:?}")))
    }

    pub fn validate_row(&self, row: &[Value]) -> Result<()> {
        if row.len() != self.columns.len() {
            return Err(Error::invalid("row width differs from schema"));
        }
        for (column, value) in self.columns.iter().zip(row) {
            column.check(value)?;
        }
        Ok(())
    }
}

pub(crate) fn encode_schema(output: &mut Encoder, schema: &Schema) -> Result<()> {
    output.count(schema.columns.len())?;
    for column in &schema.columns {
        output.text(column.name())?;
        output.u8(column.kind.tag());
        output.u8(u8::from(column.nullable));
        let count = column.domain.as_ref().map_or(0, BTreeSet::len);
        output.count(count)?;
        if let Some(labels) = &column.domain {
            for label in labels {
                output.text(label)?;
            }
        }
    }
    // Trailing feature section, introduced for integer width. It starts with a
    // fixed magic so it can never be confused with legacy manifests, which end
    // immediately after the column list. Width bytes are 4 (i32), 8 (i64) or
    // 0 (text placeholder).
    output.u32(FEATURE_MAGIC);
    output.count(schema.columns.len())?;
    for column in &schema.columns {
        output.u8(match column.kind {
            Kind::Integer => column.width.feature_tag(),
            Kind::Text => 0,
        });
    }
    Ok(())
}

pub(crate) fn decode_schema(input: &mut Decoder<'_>) -> Result<Schema> {
    let count = input.count(MAX_COLUMNS, 10)?;
    let mut columns = Vec::with_capacity(count);
    for _ in 0..count {
        let name = input.text()?;
        let kind = Kind::from_tag(input.u8()?, input)?;
        let nullable = match input.u8()? {
            0 => false,
            1 => true,
            _ => return Err(input.error("invalid nullability flag")),
        };
        let labels = input.count(MAX_ENUM_VALUES, 4)?;
        let column = if labels == 0 {
            Column::new(name, kind, nullable)
        } else {
            if kind != Kind::Text {
                return Err(input.error("enum labels on an integer column"));
            }
            let mut domain = Vec::with_capacity(labels);
            for _ in 0..labels {
                let label = input.text()?;
                if domain
                    .last()
                    .is_some_and(|previous: &String| label <= previous.as_str())
                {
                    return Err(input.error("enum labels are unordered"));
                }
                domain.push(label.to_owned());
            }
            Column::enumeration(name, nullable, domain)
        };
        let column = column.map_err(|err| input.error(&err.to_string()))?;
        columns.push(column);
    }
    // The schema sits inside the manifest payload, so bytes after the column list
    // normally belong to segment references. A legacy schema ends exactly at the
    // columns; a widened schema is followed by the self-describing feature magic,
    // which we detect by peeking without consuming any segment bytes.
    if input.remaining() < 4 || input.peek_u32()? != FEATURE_MAGIC {
        return Schema::new(columns).map_err(|err| input.error(&err.to_string()));
    }
    input.u32()?; // consume the feature magic
    let features = input.count(MAX_COLUMNS, 1)?;
    if features != count {
        return Err(input.error("schema feature section width differs from columns"));
    }
    for column in &mut columns {
        let tag = input.u8()?;
        match column.kind {
            Kind::Integer => {
                let width = IntWidth::from_feature_tag(tag, input)?;
                column.set_int_width(width);
            }
            Kind::Text if tag == 0 => {}
            Kind::Text => return Err(input.error("width feature on a text column")),
        }
    }
    Schema::new(columns).map_err(|err| input.error(&err.to_string()))
}
