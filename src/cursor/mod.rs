//! Stable pages and resumable logical row positions for retained snapshots.
use crate::predicate::{QueryMetrics, execute, materialize};
use crate::wire::{Encoder, frame, unframe};
use crate::{Engine, Error, Expr, Generation, Mode, Result, RowId, Snapshot};
use std::fmt;
use std::str::FromStr;

const MAX_PAGE_SIZE: usize = 65_536;
const RETENTION: [u8; 4] = *b"BGRT";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResumeToken {
    generation: Generation,
    after: RowId,
}

impl ResumeToken {
    pub fn new(generation: Generation, after: RowId) -> Self {
        Self { generation, after }
    }

    pub fn generation(self) -> Generation {
        self.generation
    }

    pub fn after(self) -> RowId {
        self.after
    }
}

impl fmt::Display for ResumeToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v1:{}:{}", self.generation, self.after)
    }
}

impl FromStr for ResumeToken {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let mut fields = text.split(':');
        if fields.next() != Some("v1") {
            return Err(Error::invalid("unknown cursor token format"));
        }
        let generation = parse_number(fields.next())?;
        let after = parse_number(fields.next())?;
        if fields.next().is_some() {
            return Err(Error::invalid("unexpected field in cursor token"));
        }
        Ok(Self { generation, after })
    }
}

fn parse_number(field: Option<&str>) -> Result<u64> {
    let field = field.ok_or_else(|| Error::invalid("missing cursor token field"))?;
    if field.is_empty() || field.len() > 20 || !field.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Error::invalid(
            "invalid cursor token position or generation",
        ));
    }
    field
        .parse()
        .map_err(|_| Error::invalid("cursor token number overflows"))
}

/// A durable, explicitly released retention that keeps a cursor's generation resumable.
///
/// Unlike an in-process snapshot lease, a retention is recorded on disk and survives
/// closing and reopening the database. Sweep preserves the retained generation while at
/// least one retention names it, so several offline cursors can protect the same
/// generation independently. Releasing one retention never disturbs the others, and
/// releasing an already-released retention is a harmless no-op.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retention {
    id: u64,
    generation: Generation,
    after: RowId,
}

impl Retention {
    pub(crate) fn new(id: u64, generation: Generation, after: RowId) -> Self {
        Self {
            id,
            generation,
            after,
        }
    }

    /// The stable identifier used to release this retention.
    pub fn id(self) -> u64 {
        self.id
    }

    /// The generation kept resumable by this retention.
    pub fn generation(self) -> Generation {
        self.generation
    }

    /// The logical row position the originating cursor had reached.
    pub fn after(self) -> RowId {
        self.after
    }

    /// The resume token this retention was created from.
    pub fn token(self) -> ResumeToken {
        ResumeToken::new(self.generation, self.after)
    }

    pub(crate) fn encode(self) -> Result<Vec<u8>> {
        let mut output = Encoder::default();
        output.u64(self.id);
        output.u64(self.generation);
        output.u64(self.after);
        frame(RETENTION, output)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let mut input = unframe(bytes, RETENTION, "retention")?;
        let id = input.u64()?;
        if id == 0 {
            return Err(input.error("retention id must be positive"));
        }
        let generation = input.u64()?;
        let after = input.u64()?;
        input.finish()?;
        Ok(Self::new(id, generation, after))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorPage {
    pub generation: Generation,
    pub ids: Vec<RowId>,
    pub next: Option<ResumeToken>,
    pub metrics: QueryMetrics,
}

pub struct Cursor {
    view: Snapshot,
    expr: Expr,
    mode: Mode,
    after: RowId,
    exhausted: bool,
}

impl Cursor {
    pub fn generation(&self) -> Generation {
        self.view.generation()
    }

    pub fn position(&self) -> ResumeToken {
        ResumeToken::new(self.generation(), self.after)
    }

    pub fn next_page(&mut self, limit: usize) -> Result<CursorPage> {
        check_limit(limit)?;
        if self.exhausted {
            return Ok(CursorPage {
                generation: self.generation(),
                ids: Vec::new(),
                next: None,
                metrics: QueryMetrics::default(),
            });
        }
        let page = read_page(&self.view, &self.expr, self.mode, self.after, limit)?;
        if let Some(last) = page.ids.last() {
            self.after = *last;
        }
        self.exhausted = page.next.is_none();
        Ok(page)
    }
}

impl Snapshot {
    pub fn cursor(&self, expr: Expr, mode: Mode) -> Result<Cursor> {
        expr.validate(self.schema())?;
        Ok(Cursor {
            view: self.clone(),
            expr,
            mode,
            after: 0,
            exhausted: false,
        })
    }

    pub fn page(&self, expr: &Expr, mode: Mode, after: RowId, limit: usize) -> Result<CursorPage> {
        check_limit(limit)?;
        check_position(self, after)?;
        read_page(self, expr, mode, after, limit)
    }
}

impl Engine {
    /// Reopens a retained generation. The caller supplies the original expression for v1 tokens.
    pub fn resume(&self, token: ResumeToken, expr: Expr, mode: Mode) -> Result<Cursor> {
        let view = self.snapshot_at(token.generation)?;
        check_position(&view, token.after)?;
        expr.validate(view.schema())?;
        Ok(Cursor {
            view,
            expr,
            mode,
            after: token.after,
            exhausted: false,
        })
    }
}

fn check_position(view: &Snapshot, after: RowId) -> Result<()> {
    if after >= view.next_row() {
        return Err(Error::invalid(
            "cursor position is outside the visible logical row range",
        ));
    }
    Ok(())
}

fn check_limit(limit: usize) -> Result<()> {
    if !(1..=MAX_PAGE_SIZE).contains(&limit) {
        return Err(Error::invalid("page size outside v1 bounds"));
    }
    Ok(())
}

fn read_page(
    view: &Snapshot,
    expr: &Expr,
    mode: Mode,
    after: RowId,
    limit: usize,
) -> Result<CursorPage> {
    let mut execution = execute(view, expr, mode)?;
    let all = materialize(&mut execution);
    let first = all.partition_point(|row| *row <= after);
    let end = (first + limit).min(all.len());
    let ids = all[first..end].to_vec();
    let next = if end < all.len() {
        Some(ResumeToken::new(view.generation(), all[end - 1]))
    } else {
        None
    };
    Ok(CursorPage {
        generation: view.generation(),
        ids,
        next,
        metrics: execution.metrics,
    })
}
