use super::{Kind, MAX_ROWS, Schema, Value};
use crate::{Error, Result};
use std::io::BufRead;

const NULL: &str = r"\N";
const MAX_LINE_BYTES: usize = 3 * 1024 * 1024;
const MAX_BATCH_BYTES: usize = 128 * 1024 * 1024;

/// Reads a headerless TSV batch. Backslash escapes preserve tabs, newlines and literal NULL markers.
pub fn read_rows(mut input: impl BufRead, schema: &Schema) -> Result<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    let mut line = Vec::new();
    let mut bytes = 0;
    while read_line(&mut input, &mut line)? {
        bytes += line.len() + 1;
        if bytes > MAX_BATCH_BYTES {
            return Err(Error::invalid("TSV batch exceeds v1 ingestion limit"));
        }
        let line_no = rows.len() + 1;
        if line_no > MAX_ROWS as usize {
            return Err(Error::invalid("too many rows for one v1 segment"));
        }
        let text = std::str::from_utf8(&line)
            .map_err(|_| Error::invalid(format!("line {line_no}: input is not UTF-8")))?;
        let fields: Vec<_> = text.splitn(schema.columns().len() + 1, '\t').collect();
        if fields.len() != schema.columns().len() {
            return Err(Error::invalid(format!(
                "line {line_no}: incorrect field count"
            )));
        }
        let row = fields
            .iter()
            .zip(schema.columns())
            .map(|(field, column)| {
                parse_field(field, column.kind()).map_err(|err| {
                    Error::invalid(format!("line {line_no}, column {}: {err}", column.name()))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        schema
            .validate_row(&row)
            .map_err(|err| Error::invalid(format!("line {line_no}: {err}")))?;
        rows.push(row);
    }
    Ok(rows)
}

fn read_line(input: &mut impl BufRead, line: &mut Vec<u8>) -> Result<bool> {
    line.clear();
    loop {
        let available = input.fill_buf()?;
        if available.is_empty() {
            return Ok(!line.is_empty());
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let length = newline.unwrap_or(available.len());
        if line.len() + length > MAX_LINE_BYTES {
            return Err(Error::invalid("TSV record exceeds v1 bound"));
        }
        line.extend_from_slice(&available[..length]);
        input.consume(length + usize::from(newline.is_some()));
        if newline.is_some() {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(true);
        }
    }
}

fn parse_field(field: &str, kind: Kind) -> Result<Value> {
    if field == NULL {
        return Ok(Value::Null);
    }
    match kind {
        Kind::Integer => {
            let value = field
                .parse::<i64>()
                .map_err(|_| Error::invalid("expected a signed 64-bit integer"))?;
            Ok(Value::Integer(value))
        }
        Kind::Text => {
            let mut value = String::with_capacity(field.len());
            let mut input = field.chars();
            while let Some(character) = input.next() {
                if character != '\\' {
                    value.push(character);
                    continue;
                }
                value.push(match input.next() {
                    Some('t') => '\t',
                    Some('n') => '\n',
                    Some('r') => '\r',
                    Some('\\') => '\\',
                    _ => return Err(Error::invalid("unknown TSV escape")),
                });
            }
            Ok(Value::Text(value))
        }
    }
}
