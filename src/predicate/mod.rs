//! Parsing, planning and exact SQL three-valued predicate evaluation.
mod execute;
mod expression;
mod parser;

pub use execute::{Access, Mode, QueryMetrics, QueryResult, SegmentPlan, TruthCounts, TruthResult};
pub use expression::{Bound, Comparison, Expr, Truth};

pub(crate) use execute::{classify, execute, explain, materialize};

/// Parses one SQL literal with the same rules as predicate input.
pub fn parse_literal(input: &str) -> crate::Result<crate::Value> {
    parser::parse_literal(input)
}
