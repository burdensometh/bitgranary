use super::parser;
use crate::segments::{Cell, Kind, Schema, Value};
use crate::{Error, Result};

pub(crate) const MAX_DEPTH: usize = 64;
pub(crate) const MAX_TERMS: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Truth {
    True,
    False,
    Unknown,
}

impl Truth {
    pub fn negate(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }

    pub fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            _ => Self::Unknown,
        }
    }

    pub fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::True, _) | (_, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comparison {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Comparison {
    fn matches(self, order: std::cmp::Ordering) -> bool {
        use std::cmp::Ordering::{Equal, Greater, Less};
        match self {
            Self::Eq => order == Equal,
            Self::Ne => order != Equal,
            Self::Lt => order == Less,
            Self::Le => order != Greater,
            Self::Gt => order == Greater,
            Self::Ge => order != Less,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bound {
    pub value: Value,
    pub inclusive: bool,
}

impl Bound {
    pub fn inclusive(value: impl Into<Value>) -> Self {
        Self {
            value: value.into(),
            inclusive: true,
        }
    }

    pub fn exclusive(value: impl Into<Value>) -> Self {
        Self {
            value: value.into(),
            inclusive: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expr {
    Compare {
        column: String,
        op: Comparison,
        value: Value,
    },
    Range {
        column: String,
        lower: Option<Bound>,
        upper: Option<Bound>,
    },
    IsNull(String),
    InList {
        column: String,
        values: Vec<Value>,
        negate: bool,
    },
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
}

impl Expr {
    pub fn parse(input: &str) -> Result<Self> {
        parser::parse(input)
    }

    pub fn eq(column: impl Into<String>, value: impl Into<Value>) -> Self {
        Self::Compare {
            column: column.into(),
            op: Comparison::Eq,
            value: value.into(),
        }
    }

    /// SQL `column IN (values, ...)` over a non-empty literal list.
    pub fn in_list(
        column: impl Into<String>,
        values: impl IntoIterator<Item = impl Into<Value>>,
    ) -> Result<Self> {
        Self::make_in_list(column, values, false)
    }

    /// SQL `column NOT IN (values, ...)` over a non-empty literal list.
    pub fn not_in_list(
        column: impl Into<String>,
        values: impl IntoIterator<Item = impl Into<Value>>,
    ) -> Result<Self> {
        Self::make_in_list(column, values, true)
    }

    fn make_in_list(
        column: impl Into<String>,
        values: impl IntoIterator<Item = impl Into<Value>>,
        negate: bool,
    ) -> Result<Self> {
        let values: Vec<Value> = values.into_iter().map(Into::into).collect();
        if values.is_empty() {
            return Err(Error::invalid("IN list must contain at least one literal"));
        }
        Ok(Self::InList {
            column: column.into(),
            values,
            negate,
        })
    }

    pub fn and(self, other: Self) -> Self {
        Self::And(Box::new(self), Box::new(other))
    }

    pub fn or(self, other: Self) -> Self {
        Self::Or(Box::new(self), Box::new(other))
    }

    pub fn negate(self) -> Self {
        Self::Not(Box::new(self))
    }

    pub fn validate(&self, schema: &Schema) -> Result<()> {
        self.prepare(schema).map(|_| ())
    }

    pub(super) fn prepare(&self, schema: &Schema) -> Result<Prepared<'_>> {
        prepare(self, schema, 0, &mut 0)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Test<'a> {
    Compare(Comparison, &'a Value),
    Range {
        lower: Option<&'a Bound>,
        upper: Option<&'a Bound>,
    },
    IsNull,
    InList {
        values: &'a [Value],
        negate: bool,
    },
}

impl Test<'_> {
    pub fn evaluate(self, cell: Cell<'_>) -> Truth {
        match self {
            Self::IsNull => truth(cell == Cell::Null),
            _ if cell == Cell::Null => Truth::Unknown,
            Self::Compare(op, value) => compare(cell, value)
                .map(|ordering| truth(op.matches(ordering)))
                .unwrap_or(Truth::Unknown),
            Self::Range { lower, upper } => truth(
                lower.is_none_or(|bound| {
                    compare(cell, &bound.value).is_some_and(|o| {
                        let op = if bound.inclusive {
                            Comparison::Ge
                        } else {
                            Comparison::Gt
                        };
                        op.matches(o)
                    })
                }) && upper.is_none_or(|bound| {
                    compare(cell, &bound.value).is_some_and(|o| {
                        let op = if bound.inclusive {
                            Comparison::Le
                        } else {
                            Comparison::Lt
                        };
                        op.matches(o)
                    })
                }),
            ),
            Self::InList { values, negate } => {
                let mut contains_null = false;
                let mut matched = false;
                for literal in values {
                    match literal {
                        Value::Null => contains_null = true,
                        literal => {
                            if compare(cell, literal) == Some(std::cmp::Ordering::Equal) {
                                matched = true;
                                break;
                            }
                        }
                    }
                }
                // SQL: a hit is always decisive; a miss against a list that
                // contains NULL is UNKNOWN rather than FALSE.
                let result = if matched {
                    Truth::True
                } else if contains_null {
                    Truth::Unknown
                } else {
                    Truth::False
                };
                if negate {
                    result.negate()
                } else {
                    result
                }
            }
        }
    }

    fn validate(self, kind: Kind) -> Result<()> {
        match self {
            Self::IsNull => Ok(()),
            Self::Compare(_, Value::Null) => Ok(()),
            Self::Compare(_, literal) => literal_for_kind(literal, kind),
            Self::Range { lower, upper } => {
                if lower.is_none() && upper.is_none() {
                    return Err(Error::invalid("range has no bounds"));
                }
                for bound in lower.into_iter().chain(upper) {
                    literal_for_kind(&bound.value, kind)?;
                }
                Ok(())
            }
            Self::InList { values, .. } => {
                if values.is_empty() {
                    return Err(Error::invalid("IN list must contain at least one literal"));
                }
                for literal in values {
                    if !matches!(literal, Value::Null) {
                        literal_for_kind(literal, kind)?;
                    }
                }
                Ok(())
            }
        }
    }
}

fn truth(condition: bool) -> Truth {
    if condition { Truth::True } else { Truth::False }
}

fn compare(cell: Cell<'_>, literal: &Value) -> Option<std::cmp::Ordering> {
    match (cell, literal) {
        (Cell::Integer(left), Value::Integer(right)) => Some(left.cmp(right)),
        (Cell::Text(left), Value::Text(right)) => Some(left.cmp(right.as_str())),
        _ => None,
    }
}

fn literal_for_kind(literal: &Value, kind: Kind) -> Result<()> {
    if literal.kind() != Some(kind) {
        return Err(Error::invalid(
            "literal type differs from query column type",
        ));
    }
    if let Value::Text(text) = literal {
        if text.len() > crate::wire::MAX_TEXT_BYTES {
            return Err(Error::invalid("query text literal exceeds v1 bound"));
        }
    }
    Ok(())
}

pub(super) enum Prepared<'a> {
    Leaf { column: usize, test: Test<'a> },
    Not(Box<Prepared<'a>>),
    And(Box<Prepared<'a>>, Box<Prepared<'a>>),
    Or(Box<Prepared<'a>>, Box<Prepared<'a>>),
}

impl Prepared<'_> {
    pub fn evaluate(
        &self,
        columns: &[crate::segments::ColumnData],
        position: u32,
    ) -> Result<Truth> {
        match self {
            Self::Leaf { column, test } => Ok(test.evaluate(columns[*column].value(position)?)),
            Self::Not(expr) => Ok(expr.evaluate(columns, position)?.negate()),
            Self::And(lhs, rhs) => {
                let left = lhs.evaluate(columns, position)?;
                if left == Truth::False {
                    return Ok(Truth::False);
                }
                Ok(left.and(rhs.evaluate(columns, position)?))
            }
            Self::Or(lhs, rhs) => {
                let left = lhs.evaluate(columns, position)?;
                if left == Truth::True {
                    return Ok(Truth::True);
                }
                Ok(left.or(rhs.evaluate(columns, position)?))
            }
        }
    }

    pub fn summarize(&self, column_count: usize) -> Vec<u32> {
        fn walk(expr: &Prepared<'_>, counts: &mut [u32]) {
            match expr {
                Prepared::Leaf { column, .. } => counts[*column] += 1,
                Prepared::Not(inner) => walk(inner, counts),
                Prepared::And(left, right) | Prepared::Or(left, right) => {
                    walk(left, counts);
                    walk(right, counts);
                }
            }
        }
        let mut counts = vec![0; column_count];
        walk(self, &mut counts);
        counts
    }
}

fn prepare<'a>(
    expr: &'a Expr,
    schema: &Schema,
    depth: usize,
    terms: &mut usize,
) -> Result<Prepared<'a>> {
    *terms += 1;
    if depth >= MAX_DEPTH || *terms > MAX_TERMS {
        return Err(Error::invalid(
            "predicate exceeds expression complexity bound",
        ));
    }
    let (column, test) = match expr {
        Expr::Compare { column, op, value } => (column, Test::Compare(*op, value)),
        Expr::Range {
            column,
            lower,
            upper,
        } => (
            column,
            Test::Range {
                lower: lower.as_ref(),
                upper: upper.as_ref(),
            },
        ),
        Expr::IsNull(column) => (column, Test::IsNull),
        Expr::InList {
            column,
            values,
            negate,
        } => (
            column,
            Test::InList {
                values: values.as_slice(),
                negate: *negate,
            },
        ),
        Expr::Not(node) => {
            return Ok(Prepared::Not(Box::new(prepare(
                node,
                schema,
                depth + 1,
                terms,
            )?)));
        }
        Expr::And(left, right) => {
            let left = prepare(left, schema, depth + 1, terms)?;
            let right = prepare(right, schema, depth + 1, terms)?;
            return Ok(Prepared::And(Box::new(left), Box::new(right)));
        }
        Expr::Or(left, right) => {
            let left = prepare(left, schema, depth + 1, terms)?;
            let right = prepare(right, schema, depth + 1, terms)?;
            return Ok(Prepared::Or(Box::new(left), Box::new(right)));
        }
    };
    let column = schema.resolve(column)?;
    test.validate(schema.columns()[column].kind())?;
    Ok(Prepared::Leaf { column, test })
}
