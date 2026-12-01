//! Schema, column pages, typed row ingestion and segment artifacts.
mod artifact;
mod dictionary;
mod fetch;
mod page;
mod schema;
mod text;

pub use dictionary::{DictionaryEntry, DictionaryLayout};
pub use fetch::{FetchMetrics, FetchResult, FetchedRow};
pub use schema::{Column, Kind, Schema, Value};
pub use text::read_rows;

pub(crate) use artifact::{
    IndexFile, IndexFileRef, LiveFile, MAX_SEGMENTS, SegmentFiles, read_segment, write_segment,
};
pub(crate) use page::{Cell, ColumnData, ColumnPage, MAX_ROWS};
pub(crate) use schema::{decode_schema, encode_schema};
