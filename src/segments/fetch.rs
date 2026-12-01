//! Batched logical row lookups against one immutable snapshot.
use super::{LiveFile, read_segment};
use crate::{Generation, Result, RowId, Snapshot, Value};
use std::collections::BTreeMap;

/// Requested-field values for one logical row, or `None` when the row is absent.
///
/// `Some(values)` always carries exactly one value per requested field, in request
/// order. A field that is present but NULL is `Some(Value::Null)`; `None` always
/// means the logical row itself is missing or dead in this snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedRow {
    pub row: RowId,
    pub values: Option<Vec<Value>>,
}

/// A batch of point lookups sharing one generation and one read pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchResult {
    pub generation: Generation,
    pub rows: Vec<FetchedRow>,
    pub metrics: FetchMetrics,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FetchMetrics {
    /// Segments that hold at least one requested row.
    pub segments_touched: u64,
    /// Segments whose data page was loaded because at least one row was live.
    pub segments_read: u64,
    pub live_bytes: u64,
    pub data_bytes: u64,
    pub rows_requested: u64,
    pub rows_found: u64,
    pub rows_absent: u64,
}

impl Snapshot {
    /// Reads a batch of logical rows and a subset of columns from this snapshot.
    ///
    /// The reply keeps one entry per requested row, in request order, with
    /// duplicates preserved. Values per row follow the requested field order.
    /// Every touched segment reads its live mask at most once and its data page
    /// at most once; a segment with no live requested row never loads the page.
    /// All reads use this snapshot's manifest, so deletions, rewrites and sweeps
    /// that become visible later cannot change the reply.
    pub fn fetch(&self, rows: &[RowId], fields: &[&str]) -> Result<FetchResult> {
        let schema = self.schema();
        let mut requested = Vec::with_capacity(fields.len());
        for field in fields {
            requested.push(schema.resolve(field)?);
        }

        let mut wanted: BTreeMap<u64, Vec<(usize, u32)>> = BTreeMap::new();
        for (slot, row) in rows.iter().copied().enumerate() {
            if let Some(files) = self.manifest().segment_for(row) {
                let position = files
                    .position(row)
                    .expect("segment_for only returns a containing interval");
                wanted.entry(files.id).or_default().push((slot, position));
            }
        }

        let mut values: Vec<Option<Vec<Value>>> = vec![None; rows.len()];
        let mut metrics = FetchMetrics {
            rows_requested: rows.len() as u64,
            ..FetchMetrics::default()
        };
        for (segment, requests) in &wanted {
            let (_, files) = self.manifest().segment(*segment)?;
            metrics.segments_touched += 1;
            let (live, live_bytes) = LiveFile::read(self.artifacts(), files)?;
            metrics.live_bytes += live_bytes;
            let live_requests: Vec<(usize, u32)> = requests
                .iter()
                .copied()
                .filter(|(_, position)| live.contains(*position))
                .collect();
            if live_requests.is_empty() {
                continue;
            }
            let (page, data_bytes) = read_segment(self.artifacts(), files, schema)?;
            metrics.segments_read += 1;
            metrics.data_bytes += data_bytes;
            for (slot, position) in live_requests {
                let mut row = Vec::with_capacity(requested.len());
                for column in &requested {
                    row.push(page.columns[*column].value(position)?.into_value());
                }
                values[slot] = Some(row);
                metrics.rows_found += 1;
            }
        }
        metrics.rows_absent = metrics.rows_requested - metrics.rows_found;
        let rows = rows
            .iter()
            .copied()
            .zip(values)
            .map(|(row, values)| FetchedRow { row, values })
            .collect();
        Ok(FetchResult {
            generation: self.generation(),
            rows,
            metrics,
        })
    }
}
