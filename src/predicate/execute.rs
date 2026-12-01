use super::expression::{Prepared, Test};
use super::{Expr, Truth};
use crate::bitmap::{Bitmap, ColumnIndex, Key, LazyIndex};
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
                    IndexFile::read_lazy(root, files, reference, &page.columns[reference.column])?;
                execution.metrics.index_reads += 1;
                execution.metrics.index_bytes += index_bytes;
                // A predicate can skip posting containers only when every leaf
                // references the indexed column. A leaf on any other column
                // needs the generic bitmap path and the complete index.
                if lazy_safe(&prepared, reference.column) {
                    let mut evaluator = LazyEvaluation {
                        columns: &page.columns,
                        live: &live,
                        index_column: reference.column,
                        held: HeldIndex::Lazy(index),
                        metrics: &mut execution.metrics,
                    };
                    let truth = evaluator.evaluate(&prepared)?;
                    // Point lookups decoded postings on demand; surface the
                    // exact number of containers they touched. After a fallback
                    // this is the full index's block count, counted once.
                    execution.metrics.index_blocks_decoded += evaluator.decoded_blocks();
                    truth
                } else {
                    let materialized = index.materialize()?;
                    execution.metrics.index_blocks_decoded += materialized.stats().blocks();
                    let mut evaluator = BitmapEvaluation {
                        columns: &page.columns,
                        live: &live,
                        index_column: reference.column,
                        index_ref: &materialized,
                        metrics: &mut execution.metrics,
                    };
                    evaluator.evaluate(&prepared)?
                }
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

/// Returns true only when every leaf of the prepared predicate references the
/// indexed column. Such predicates can be served from the posting directory
/// and decode just the postings they touch; anything else falls back to the
/// generic path over a fully materialized index.
fn lazy_safe(expr: &Prepared<'_>, index_column: usize) -> bool {
    match expr {
        Prepared::Leaf { column, .. } => *column == index_column,
        Prepared::Not(node) => lazy_safe(node, index_column),
        Prepared::And(left, right) | Prepared::Or(left, right) => {
            lazy_safe(left, index_column) && lazy_safe(right, index_column)
        }
    }
}

/// A same-column leaf can skip unrelated postings when it is an exact equality
/// match (including a comparison against the NULL literal, which is UNKNOWN for
/// every row and needs no posting) or an `IS NULL` test (just the NULL bitmap).
/// Ranges, ordering comparisons and `<>` require the whole value universe and
/// trigger a one-time materialization.
fn is_point_lookup(test: Test<'_>) -> bool {
    matches!(test, Test::IsNull) || matches!(test, Test::Compare(crate::Comparison::Eq, _))
}

/// True only when every leaf in the subtree is a point lookup (exact equality
/// or `IS NULL`). Such a subtree can be evaluated without decoding any posting
/// outside the values it names; a single range or ordering leaf invalidates
/// the optimization and the caller falls back to a fully materialized index.
fn subtree_is_point_lookups(expr: &Prepared<'_>) -> bool {
    match expr {
        Prepared::Leaf { test, .. } => is_point_lookup(*test),
        Prepared::Not(node) => subtree_is_point_lookups(node),
        Prepared::And(left, right) | Prepared::Or(left, right) => {
            subtree_is_point_lookups(left) && subtree_is_point_lookups(right)
        }
    }
}

/// Holds either the still-lazy index or, after a fallback, the materialized
/// index handed to the generic evaluator.
enum HeldIndex {
    Lazy(LazyIndex),
    Materialized(ColumnIndex),
}

/// Evaluates a predicate whose leaves all reference the indexed column while
/// keeping value postings encoded. Point lookups decode one posting at a time;
/// the first leaf that needs the value universe materializes the full index
/// once and delegates to [`BitmapEvaluation`].
struct LazyEvaluation<'a> {
    columns: &'a [ColumnData],
    live: &'a Bitmap,
    index_column: usize,
    held: HeldIndex,
    metrics: &'a mut QueryMetrics,
}

impl LazyEvaluation<'_> {
    /// Number of containers decoded so far, regardless of whether the index is
    /// still lazy or has been fully materialized.
    fn decoded_blocks(&self) -> u64 {
        match &self.held {
            HeldIndex::Lazy(index) => index.decoded_blocks(),
            HeldIndex::Materialized(index) => index.stats().blocks(),
        }
    }

    fn evaluate(&mut self, expr: &Prepared<'_>) -> Result<TruthBits> {
        // Once any leaf forced full materialization, every subsequent node uses
        // the generic evaluator over the complete index.
        if matches!(self.held, HeldIndex::Materialized(_)) {
            return self.run_materialized(expr);
        }
        match expr {
            Prepared::Leaf { column, test }
                if *column == self.index_column && is_point_lookup(*test) =>
            {
                self.point_leaf(*test)
            }
            // A leaf on the indexed column that is a range, ordering test or
            // <> needs the whole value universe: materialize once and fall back.
            Prepared::Leaf { .. } => self.materialize_and_run(expr),
            // NOT, AND and OR keep full three-valued semantics. As long as
            // every descendant is a point lookup the lazy path applies; a
            // single non-point leaf forces a one-time materialization.
            Prepared::Not(node) => {
                if subtree_is_point_lookups(node) {
                    Ok(self.evaluate(node)?.negate())
                } else {
                    self.materialize_and_run(expr)
                }
            }
            Prepared::And(left, right) => {
                if subtree_is_point_lookups(expr) {
                    self.evaluate(left)?.and(&self.evaluate(right)?)
                } else {
                    self.materialize_and_run(expr)
                }
            }
            Prepared::Or(left, right) => {
                if subtree_is_point_lookups(expr) {
                    self.evaluate(left)?.or(&self.evaluate(right)?)
                } else {
                    self.materialize_and_run(expr)
                }
            }
        }
    }

    /// Decodes every still-encoded posting exactly once and switches to the
    /// generic evaluator. Postings already decoded by point lookups are kept,
    /// so each container is decoded a single time and counted once.
    fn materialize_and_run(&mut self, expr: &Prepared<'_>) -> Result<TruthBits> {
        let held = std::mem::replace(
            &mut self.held,
            HeldIndex::Lazy(LazyIndex::empty_placeholder(0)),
        );
        let HeldIndex::Lazy(index) = held else {
            unreachable!("materialize_and_run only runs while the index is lazy")
        };
        self.held = HeldIndex::Materialized(index.materialize()?);
        self.run_materialized(expr)
    }

    fn run_materialized(&mut self, expr: &Prepared<'_>) -> Result<TruthBits> {
        let HeldIndex::Materialized(index) = &self.held else {
            unreachable!("run_materialized requires a materialized index")
        };
        let mut evaluator = BitmapEvaluation {
            columns: self.columns,
            live: self.live,
            index_column: self.index_column,
            index_ref: index,
            metrics: self.metrics,
        };
        evaluator.evaluate(expr)
    }

    fn point_leaf(&mut self, test: Test<'_>) -> Result<TruthBits> {
        let HeldIndex::Lazy(_) = &self.held else {
            unreachable!("point_leaf requires a lazy index")
        };
        let nulls = match &self.held {
            HeldIndex::Lazy(index) => self.live.intersection(index.nulls())?,
            HeldIndex::Materialized(_) => unreachable!(),
        };
        if matches!(test, Test::IsNull) {
            let no = self.live.difference(&nulls)?;
            return Ok(TruthBits { yes: nulls, no });
        }
        if matches!(test, Test::Compare(_, crate::Value::Null)) {
            return Ok(TruthBits::unknown(self.live.limit()));
        }
        let Test::Compare(crate::Comparison::Eq, literal) = test else {
            unreachable!("point lookup is IS NULL or non-NULL equality")
        };
        // Resolve the key first: text resolution mutates metrics and must not
        // overlap the mutable borrow of the lazy index used by lookup.
        let key = match literal {
            crate::Value::Integer(value) => Some(Key::Integer(*value)),
            crate::Value::Text(value) => self.text_key(value),
            crate::Value::Null => unreachable!("NULL handled before lookups"),
        };
        let yes = match key {
            Some(key) => {
                let HeldIndex::Lazy(index) = &mut self.held else {
                    unreachable!("point_leaf requires a lazy index")
                };
                match index.lookup(key)? {
                    Some(posting) => self.live.intersection(posting)?,
                    None => Bitmap::empty(self.live.limit()),
                }
            }
            None => Bitmap::empty(self.live.limit()),
        };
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

/// Generic bitmap evaluator over a fully decoded index. This is the original
/// execution path and remains the safe fallback whenever container skipping
/// cannot prove it has all required postings.
struct BitmapEvaluation<'a> {
    columns: &'a [ColumnData],
    live: &'a Bitmap,
    index_column: usize,
    index_ref: &'a ColumnIndex,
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
        let nulls = self.live.intersection(&self.index_ref.nulls)?;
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
            let yes = match key.and_then(|key| self.index_ref.entries.get(&key)) {
                Some(posting) => self.live.intersection(posting)?,
                None => Bitmap::empty(self.live.limit()),
            };
            let no = self.live.difference(&nulls)?.difference(&yes)?;
            return Ok(TruthBits { yes, no });
        }

        let mut yes = Bitmap::empty(self.live.limit());
        let dictionary = self.columns[self.index_column].dictionary();
        for (key, posting) in &self.index_ref.entries {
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
