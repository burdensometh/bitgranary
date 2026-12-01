//! An embedded database for exact filtering of immutable column segments.
#![forbid(unsafe_code)]

pub mod bitmap;
pub mod cache;
pub mod catalog;
pub mod cursor;
pub mod maintenance;
pub mod predicate;
pub mod segments;

mod wire;

use std::fmt;
use std::io;

pub use cache::{CacheConfig, CacheStats, DEFAULT_CACHE_BYTES};
pub use catalog::{Engine, Fault, Snapshot};
pub use cursor::{Cursor, CursorPage, ResumeToken};
pub use predicate::{Bound, Comparison, Expr, Mode, QueryResult, Truth};
pub use segments::{Column, Kind, Schema, Value};

pub type Result<T> = std::result::Result<T, Error>;
pub type RowId = u64;
pub type Generation = u64;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Invalid(String),
    Corrupt(String),
    Unsupported(String),
    Busy,
    MissingGeneration(Generation),
    Interrupted(catalog::Checkpoint),
    CommitUncertain {
        generation: Generation,
        source: io::Error,
    },
}

impl Error {
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    pub(crate) fn corrupt(message: impl Into<String>) -> Self {
        Self::Corrupt(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(output, "{err}"),
            Self::Invalid(message) => write!(output, "invalid input: {message}"),
            Self::Corrupt(message) => write!(output, "invalid v1 data: {message}"),
            Self::Unsupported(message) => write!(output, "unsupported format: {message}"),
            Self::Busy => output.write_str("database is already open by another engine"),
            Self::MissingGeneration(generation) => {
                write!(output, "generation {generation} is unavailable")
            }
            Self::Interrupted(point) => write!(output, "controlled interruption at {point}"),
            Self::CommitUncertain { generation, source } => {
                write!(
                    output,
                    "generation {generation} is visible but its final sync failed: {source}"
                )
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) | Self::CommitUncertain { source: err, .. } => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
