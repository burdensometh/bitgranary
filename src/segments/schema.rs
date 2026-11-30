use crate::wire::{Decoder, Encoder, MAX_TEXT_BYTES};
use crate::{Error, Result};
use std::collections::BTreeSet;
use std::fmt;

pub(crate) const MAX_COLUMNS: usize = 64;
const MAX_COLUMN_BYTES: usize = 64;
const MAX_ENUM_VALUES: usize = 4096;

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
    Integer(i32),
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
    domain: Option<BTreeSet<String>>,
}

impl Column {
    pub fn new(name: impl Into<String>, kind: Kind, nullable: bool) -> Result<Self> {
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

    pub fn enum_values(&self) -> Option<&BTreeSet<String>> {
        self.domain.as_ref()
    }

    /// Adds labels to the domain of an enum column, returning the newly admitted ones.
    ///
    /// Labels that are already part of the domain are ignored so that a repeated
    /// extension is a no-op. The domain is left untouched when any label is invalid.
    pub(crate) fn extend_domain<I, S>(&mut self, labels: I) -> Result<Vec<String>>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let Some(domain) = self.domain.as_ref() else {
            return Err(Error::invalid(format!(
                "column {} is not an enum column",
                self.name
            )));
        };
        let mut candidate = domain.clone();
        for label in labels {
            let label = label.into();
            if label.len() > MAX_TEXT_BYTES {
                return Err(Error::invalid("invalid enum label"));
            }
            if !candidate.contains(&label) && candidate.len() == MAX_ENUM_VALUES {
                return Err(Error::invalid("enum domain exceeds v1 label limit"));
            }
            candidate.insert(label);
        }
        let added: Vec<String> = candidate.difference(domain).cloned().collect();
        self.domain = Some(candidate);
        Ok(added)
    }

    pub(crate) fn check(&self, value: &Value) -> Result<()> {
        match value {
            Value::Null if self.nullable => Ok(()),
            _ if value.kind() != Some(self.kind) => Err(Error::invalid(format!(
                "unexpected type or NULL in column {}",
                self.name
            ))),
            Value::Text(text) => self.check_text(text),
            _ => Ok(()),
        }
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

    pub fn resolve(&self, name: &str) -> Result<usize> {
        self.columns
            .iter()
            .position(|column| column.name == name)
            .ok_or_else(|| Error::invalid(format!("unknown column {name:?}")))
    }

    /// Admits new labels into one enum column and reports the labels that became available.
    pub(crate) fn extend_enum<I, S>(&mut self, column: &str, labels: I) -> Result<Vec<String>>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let index = self.resolve(column)?;
        self.columns[index].extend_domain(labels.into_iter().map(Into::into))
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
        columns.push(column.map_err(|err| input.error(&err.to_string()))?);
    }
    Schema::new(columns).map_err(|err| input.error(&err.to_string()))
}
