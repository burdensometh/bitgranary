use super::expression::{Prepared, Test};
use super::{Expr, Truth};
use crate::bitmap::{Bitmap, ColumnIndex, Key};
use crate::segments::{Cell, ColumnData, IndexFile, LiveFile, read_segment};
use crate::{Error, Generation, Result, RowId, Snapshot};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Auto,
    Scan,
    RequireIndex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Bitmap,
    Scan,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentPlan {
    pub segment: u64,
    pub first_row: RowId,
    pub row_count: u32,
    pub columns: Vec<(String, Access)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueryMetrics {
    pub segments_read: u64,
    pub data_bytes: u64,
    pub live_bytes: u64,
    pub index_bytes: u64,
    pub index_reads: u64,
    pub index_blocks_decoded: u64,
    pub dictionary_entries_examined: u64,
    pub row_evaluations: u64,
    pub result_ids_enumerated: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TruthCounts {
    pub matched: u64,
    pub rejected: u64,
    pub unknown: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryResult {
    pub generation: Generation,
    pub ids: Vec<RowId>,
    pub counts: TruthCounts,
    pub metrics: QueryMetrics,
}

/// Exhaustive truth groups for the live logical rows in a snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TruthResult {
    pub generation: Generation,
    pub matched: Vec<RowId>,
    pub rejected: Vec<RowId>,
    pub unknown: Vec<RowId>,
    pub metrics: QueryMetrics,
}

pub(crate) fn explain(view: &Snapshot, expr: &Expr, mode: Mode) -> Result<Vec<SegmentPlan>> {
    let schema = view.schema();
    let prepared = expr.prepare(schema)?;
    let requirements = prepared.summarize(schema.columns().len());
    let mut plans = Vec::new();
    for segment in &view.manifest().segments {
        let mut columns = Vec::new();
        for (column, leaves) in requirements.iter().enumerate() {
            if *leaves == 0 {
                continue;
            }
            let name = schema.columns()[column].name();
            let access = if mode != Mode::Scan
                && segment.index.is_some_and(|index| index.column == column)
            {
                Access::Bitmap
            } else if mode == Mode::RequireIndex {
                return Err(Error::invalid(format!(
                    "segment {} has no index for {name}",
                    segment.id
                )));
            } else {
                Access::Scan
            };
            columns.push((name.to_owned(), access));
        }
        plans.push(SegmentPlan {
            segment: segment.id,
            first_row: segment.first_row,
            row_count: segment.count,
            columns,
        });
    }
    Ok(plans)
}

pub(crate) struct Execution {
    pub generation: Generation,
    pub segments: Vec<SegmentMatches>,
    pub counts: TruthCounts,
    pub metrics: QueryMetrics,
}

pub(crate) struct SegmentMatches {
    pub first_row: RowId,
    pub matched: Bitmap,
    unmatched: Option<Unmatched>,
}

struct Unmatched {
    rejected: Bitmap,
    unknown: Bitmap,
}

pub(crate) fn execute(view: &Snapshot, expr: &Expr, mode: Mode) -> Result<Execution> {
    run(view, expr, mode, false)
}

pub(crate) fn classify(view: &Snapshot, expr: &Expr, mode: Mode) -> Result<TruthResult> {
    let execution = run(view, expr, mode, true)?;
    let mut report = TruthResult {
        generation: execution.generation,
        matched: Vec::new(),
        rejected: Vec::new(),
        unknown: Vec::new(),
        metrics: execution.metrics,
    };
    for segment in execution.segments {
        let other = segment.unmatched.expect("truth capture enabled");
        add_rows(&mut report.matched, segment.first_row, &segment.matched);
        add_rows(&mut report.rejected, segment.first_row, &other.rejected);
        add_rows(&mut report.unknown, segment.first_row, &other.unknown);
    }
    report.metrics.result_ids_enumerated =
        execution.counts.matched + execution.counts.rejected + execution.counts.unknown;
    Ok(report)
}

fn run(view: &Snapshot, expr: &Expr, mode: Mode, capture_truth: bool) -> Result<Execution> {
    let schema = view.schema();
    let prepared = expr.prepare(schema)?;
    let requirements = prepared.summarize(schema.columns().len());
    let mut execution = Execution {
        generation: view.generation(),
        segments: Vec::new(),
        counts: TruthCounts::default(),
        metrics: QueryMetrics::default(),
    };
    let root = view.artifacts();
    for files in &view.manifest().segments {
        let reference = files
            .index
            .filter(|index| mode != Mode::Scan && requirements[index.column] > 0);
        if mode == Mode::RequireIndex
            && requirements.iter().enumerate().any(|(index, count)| {
                *count > 0 && reference.is_none_or(|reference| reference.column != index)
            })
        {
            return Err(Error::invalid(format!(
                "segment {} cannot execute all terms by index",
                files.id
            )));
        }
        let (page, data_bytes) = read_segment(root, files, schema)?;
        let (live, live_bytes) = LiveFile::read(root, files)?;
        execution.metrics.segments_read += 1;
        execution.metrics.data_bytes += data_bytes;
        execution.metrics.live_bytes += live_bytes;
        let truth = match reference {
            Some(reference) => {
                let (index, index_bytes) =
                    IndexFile::read(root, files, reference, &page.columns[reference.column])?;
                execution.metrics.index_reads += 1;
                execution.metrics.index_bytes += index_bytes;
                execution.metrics.index_blocks_decoded += index.stats().blocks();
                let mut evaluator = BitmapEvaluation {
                    columns: &page.columns,
                    live: &live,
                    index_column: reference.column,
                    index: &index,
                    metrics: &mut execution.metrics,
                };
                evaluator.evaluate(&prepared)?
            }
            None => scan(&prepared, &page.columns, &live, &mut execution.metrics)?,
        };
        let matched = truth.yes.cardinality();
        let rejected = truth.no.cardinality();
        execution.counts.matched += matched;
        execution.counts.rejected += rejected;
        execution.counts.unknown += live.cardinality() - matched - rejected;
        let unmatched = if capture_truth {
            let unknown = live.difference(&truth.yes)?.difference(&truth.no)?;
            Some(Unmatched {
                rejected: truth.no,
                unknown,
            })
        } else {
            None
        };
        execution.segments.push(SegmentMatches {
            first_row: files.first_row,
            matched: truth.yes,
            unmatched,
        });
    }
    Ok(execution)
}

pub(crate) fn materialize(execution: &mut Execution) -> Vec<RowId> {
    let mut rows = Vec::new();
    for segment in &execution.segments {
        add_rows(&mut rows, segment.first_row, &segment.matched);
    }
    execution.metrics.result_ids_enumerated = rows.len() as u64;
    rows
}

fn add_rows(rows: &mut Vec<RowId>, first_row: RowId, bitmap: &Bitmap) {
    rows.extend(bitmap.positions().map(|bit| first_row + u64::from(bit)));
}

struct TruthBits {
    yes: Bitmap,
    no: Bitmap,
}

impl TruthBits {
    fn unknown(limit: u32) -> Self {
        Self {
            yes: Bitmap::empty(limit),
            no: Bitmap::empty(limit),
        }
    }

    fn record(&mut self, position: u32, truth: Truth) -> Result<()> {
        match truth {
            Truth::True => self.yes.insert(position)?,
            Truth::False => self.no.insert(position)?,
            Truth::Unknown => false,
        };
        Ok(())
    }

    fn negate(self) -> Self {
        Self {
            yes: self.no,
            no: self.yes,
        }
    }

    fn and(&self, other: &Self) -> Result<Self> {
        Ok(Self {
            yes: self.yes.intersection(&other.yes)?,
            no: self.no.union(&other.no)?,
        })
    }

    fn or(&self, other: &Self) -> Result<Self> {
        Ok(Self {
            yes: self.yes.union(&other.yes)?,
            no: self.no.intersection(&other.no)?,
        })
    }
}

fn scan(
    expr: &Prepared<'_>,
    columns: &[ColumnData],
    live: &Bitmap,
    metrics: &mut QueryMetrics,
) -> Result<TruthBits> {
    let mut truth = TruthBits::unknown(live.limit());
    for position in live.positions() {
        metrics.row_evaluations += 1;
        truth.record(position, expr.evaluate(columns, position)?)?;
    }
    Ok(truth)
}

struct BitmapEvaluation<'a> {
    columns: &'a [ColumnData],
    live: &'a Bitmap,
    index_column: usize,
    index: &'a ColumnIndex,
    metrics: &'a mut QueryMetrics,
}

impl BitmapEvaluation<'_> {
    fn evaluate(&mut self, expr: &Prepared<'_>) -> Result<TruthBits> {
        match expr {
            Prepared::Leaf { column, test } if *column == self.index_column => {
                self.index_leaf(*test)
            }
            Prepared::Leaf { .. } => scan(expr, self.columns, self.live, self.metrics),
            Prepared::Not(node) => Ok(self.evaluate(node)?.negate()),
            Prepared::And(left, right) => self.evaluate(left)?.and(&self.evaluate(right)?),
            Prepared::Or(left, right) => self.evaluate(left)?.or(&self.evaluate(right)?),
        }
    }

    fn index_leaf(&mut self, test: Test<'_>) -> Result<TruthBits> {
        let nulls = self.live.intersection(&self.index.nulls)?;
        if matches!(test, Test::IsNull) {
            let no = self.live.difference(&nulls)?;
            return Ok(TruthBits { yes: nulls, no });
        }
        if matches!(test, Test::Compare(_, crate::Value::Null)) {
            return Ok(TruthBits::unknown(self.live.limit()));
        }
        if let Test::Compare(crate::Comparison::Eq, literal) = test {
            let key = match literal {
                crate::Value::Integer(value) => Some(Key::Integer(*value)),
                crate::Value::Text(value) => self.text_key(value),
                crate::Value::Null => unreachable!("NULL handled before lookups"),
            };
            let yes = match key.and_then(|key| self.index.entries.get(&key)) {
                Some(posting) => self.live.intersection(posting)?,
                None => Bitmap::empty(self.live.limit()),
            };
            let no = self.live.difference(&nulls)?.difference(&yes)?;
            return Ok(TruthBits { yes, no });
        }
        if let Test::InList { values, negate } = test {
            let present = self.live.difference(&nulls)?;
            let mut yes = Bitmap::empty(self.live.limit());
            let mut contains_null = false;
            for literal in values {
                match literal {
                    crate::Value::Null => contains_null = true,
                    crate::Value::Integer(value) => {
                        if let Some(posting) =
                            self.index.entries.get(&Key::Integer(*value))
                        {
                            yes = yes.union(posting)?;
                        }
                    }
                    crate::Value::Text(value) => {
                        if let Some(key) = self.text_key(value) {
                            if let Some(posting) = self.index.entries.get(&key) {
                                yes = yes.union(posting)?;
                            }
                        }
                    }
                }
            }
            let yes = yes.intersection(self.live)?;
            // A list NULL leaves every non-null miss UNKNOWN, so only a list
            // without NULL can put non-null misses into the rejected group.
            let no = if contains_null {
                Bitmap::empty(self.live.limit())
            } else {
                present.difference(&yes)?
            };
            let bits = TruthBits { yes, no };
            return Ok(if negate { bits.negate() } else { bits });
        }

        let mut yes = Bitmap::empty(self.live.limit());
        let dictionary = self.columns[self.index_column].dictionary();
        for (key, posting) in &self.index.entries {
            self.metrics.dictionary_entries_examined += 1;
            let cell = match key {
                Key::Integer(value) => Cell::Integer(*value),
                Key::Text(code) => Cell::Text(&dictionary[*code as usize]),
            };
            if test.evaluate(cell) == Truth::True {
                yes = yes.union(posting)?;
            }
        }
        let yes = yes.intersection(self.live)?;
        let no = self.live.difference(&nulls)?.difference(&yes)?;
        Ok(TruthBits { yes, no })
    }

    fn text_key(&mut self, value: &str) -> Option<Key> {
        for (index, entry) in self.columns[self.index_column]
            .dictionary()
            .iter()
            .enumerate()
        {
            self.metrics.dictionary_entries_examined += 1;
            if entry == value {
                return Some(Key::Text(index as u32));
            }
        }
        None
    }
}
