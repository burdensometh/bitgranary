//! Differential tests for lazy same-column equality evaluation.
//!
//! Every predicate is executed both through the bitmap path (`RequireIndex`
//! or `Auto`) and through a full row scan; matched IDs, rejected IDs, unknown
//! IDs and all truth counts must be identical. The tests also assert that rare
//! equality combinations decode substantially fewer index containers than a
//! fully materialized read of the same index.
use bitgranary::{Column, Engine, Expr, Fault, Kind, Mode, Schema, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "bitgranary-lazy-test-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const BLOCK: i32 = 1_024;

/// One segment of 32 blocks; each whole block shares a value so each named
/// value's posting occupies exactly one block. NULLs are clustered in one block
/// so the NULL bitmap itself stays a single sparse container.
fn clustered_rows(seed: i32) -> Vec<Vec<Value>> {
    (0..32 * BLOCK)
        .map(|row| {
            let block = row / BLOCK;
            let value = match block {
                0 => 7,
                1 => 11,
                2 => 42,
                _ => 100 + ((block + seed) % 25),
            };
            // Cluster NULLs inside block 3 (a "common" value block), with one
            // NULL in a rare-value block too to exercise liveness there.
            if (block == 3 && row % 64 == 0) || row == BLOCK + 2 {
                vec![Value::Null]
            } else {
                vec![value.into()]
            }
        })
        .collect()
}

fn index_block_total(db: &Engine) -> u64 {
    db.snapshot()
        .unwrap()
        .layout()
        .unwrap()
        .iter()
        .filter_map(|segment| segment.index)
        .map(|stats| stats.blocks())
        .sum()
}

#[test]
fn rare_equality_combinations_match_scan_and_decode_far_fewer_blocks() {
    let tmp = Temp::new();
    let schema = Schema::new(vec![Column::new("bucket", Kind::Integer, true).unwrap()]).unwrap();
    let db = Engine::create(&tmp.0, schema).unwrap();
    db.append(clustered_rows(0), Some("bucket"), Fault::None)
        .unwrap();
    // Delete rows from several blocks, including the rare-value blocks, to
    // prove liveness always comes from the live mask.
    db.delete(
        &[
            3,
            5,
            BLOCK as u64 + 1,
            2 * BLOCK as u64 + 9,
            17 * BLOCK as u64,
        ],
        Fault::None,
    )
    .unwrap();

    let total_blocks = index_block_total(&db);
    // 32 value-posting blocks plus the blocks occupied by the NULL bitmap,
    // which every query (and the frozen baseline) decodes up front.
    assert!((32..=40).contains(&total_blocks));

    let expressions = [
        "bucket = 7",
        "bucket = 11",
        "bucket = 7 OR bucket = 11",
        "bucket = 7 OR bucket = 11 OR bucket = 42",
        "bucket = 7 AND bucket = 11",
        "NOT (bucket = 7)",
        "NOT (bucket = 7 OR bucket = 11)",
        "bucket = 7 OR (NOT (bucket = 11))",
        "(bucket = 7 OR bucket = 11) AND NOT (bucket = 42)",
        "bucket IS NULL OR bucket = 7",
        "bucket IS NULL",
        "NOT (bucket IS NULL)",
        "bucket = NULL",
        "NOT (bucket = NULL)",
        "bucket = 7 OR bucket = NULL",
        "bucket = 999999",
        "NOT (bucket = 999999)",
        "bucket <> 7",
        "bucket >= 8 AND bucket <= 13",
        "bucket = 7 OR bucket >= 500",
    ];

    let view = db.snapshot().unwrap();
    let mut saw_skipping = false;
    for raw in expressions {
        let expr = Expr::parse(raw).unwrap();

        let indexed = view.classify(&expr, Mode::RequireIndex).unwrap();
        let scan = view.classify(&expr, Mode::Scan).unwrap();

        assert_eq!(indexed.matched, scan.matched, "matched differ: {raw}");
        assert_eq!(indexed.rejected, scan.rejected, "rejected differ: {raw}");
        assert_eq!(indexed.unknown, scan.unknown, "unknown differ: {raw}");

        let query_index = view.query(&expr, Mode::Auto).unwrap();
        let query_scan = view.query(&expr, Mode::Scan).unwrap();
        assert_eq!(query_index.ids, query_scan.ids, "ids differ: {raw}");
        assert_eq!(
            query_index.counts, query_scan.counts,
            "counts differ: {raw}"
        );
        assert_eq!(
            query_index.ids, indexed.matched,
            "query/classify drift: {raw}"
        );

        let decoded = query_index.metrics.index_blocks_decoded;
        let pure_points = !raw.contains(">")
            && !raw.contains("<")
            && !raw.contains("<>")
            && !raw.contains("BETWEEN");
        if pure_points {
            // Every pure point-lookup predicate must decode strictly fewer
            // containers than the whole index; the two/three-value ORs that the
            // optimization targets decode only their named postings, and a
            // literal-NULL comparison decodes no value posting at all.
            assert!(
                decoded < total_blocks,
                "{raw} decoded {decoded} of {total_blocks} blocks"
            );
            saw_skipping = true;
        } else {
            // Unsafe shapes fall back and decode the complete index.
            assert_eq!(decoded, total_blocks, "{raw} should fall back fully");
        }
    }
    assert!(saw_skipping, "workload exercised the skipping path");
}

#[test]
fn block_saving_beats_half_against_frozen_baseline() {
    let tmp = Temp::new();
    let schema = Schema::new(vec![Column::new("bucket", Kind::Integer, true).unwrap()]).unwrap();
    let db = Engine::create(&tmp.0, schema).unwrap();
    db.append(clustered_rows(1), Some("bucket"), Fault::None)
        .unwrap();

    let total_blocks = index_block_total(&db);
    let view = db.snapshot().unwrap();

    // The frozen baseline eagerly decoded every posting container for any
    // query: that count is exactly the index's full block total (value
    // postings plus the always-decoded NULL bitmap).
    for raw in [
        "bucket = 7 OR bucket = 11",
        "bucket = 7 OR bucket = 11 OR bucket = 42",
    ] {
        let result = view
            .query(&Expr::parse(raw).unwrap(), Mode::RequireIndex)
            .unwrap();
        let decoded = result.metrics.index_blocks_decoded;
        assert!(
            decoded * 2 < total_blocks,
            "{raw}: decoded {decoded} is not less than half of baseline {total_blocks}"
        );
    }
}

#[test]
fn text_index_equality_skips_unrelated_postings() {
    let tmp = Temp::new();
    let schema = Schema::new(vec![Column::new("city", Kind::Text, true).unwrap()]).unwrap();
    let db = Engine::create(&tmp.0, schema).unwrap();
    let rows: Vec<Vec<Value>> = (0..32 * BLOCK)
        .map(|row| {
            let block = row / BLOCK;
            let city = match block {
                0 => "rome",
                1 => "lima",
                2 => "oslo",
                _ => "common",
            };
            if row == 2 * BLOCK + 4 {
                vec![Value::Null]
            } else {
                vec![city.into()]
            }
        })
        .collect();
    db.append(rows, Some("city"), Fault::None).unwrap();
    db.delete(&[7, BLOCK as u64 + 3], Fault::None).unwrap();

    let total = index_block_total(&db);
    let view = db.snapshot().unwrap();
    for raw in [
        "city = 'rome'",
        "city = 'rome' OR city = 'lima'",
        "NOT (city = 'oslo')",
        "city = 'missing'",
        "city IS NULL OR city = 'rome'",
    ] {
        let expr = Expr::parse(raw).unwrap();
        let indexed = view.classify(&expr, Mode::RequireIndex).unwrap();
        let scan = view.classify(&expr, Mode::Scan).unwrap();
        assert_eq!(indexed.matched, scan.matched, "matched: {raw}");
        assert_eq!(indexed.rejected, scan.rejected, "rejected: {raw}");
        assert_eq!(indexed.unknown, scan.unknown, "unknown: {raw}");
    }
    let decoded = view
        .query(
            &Expr::parse("city = 'rome' OR city = 'lima'").unwrap(),
            Mode::RequireIndex,
        )
        .unwrap()
        .metrics
        .index_blocks_decoded;
    assert!(decoded * 2 < total, "text decoded {decoded} of {total}");
}

#[test]
fn multi_segment_and_mixed_column_fallback_stay_correct() {
    let tmp = Temp::new();
    let schema = Schema::new(vec![
        Column::new("bucket", Kind::Integer, true).unwrap(),
        Column::new("other", Kind::Integer, true).unwrap(),
    ])
    .unwrap();
    let db = Engine::create(&tmp.0, schema).unwrap();
    for seed in 0..3 {
        let rows = clustered_rows(seed)
            .into_iter()
            .enumerate()
            .map(|(index, mut row)| {
                row.push(if index % 500 == 0 {
                    Value::Null
                } else {
                    (index as i32 % 7).into()
                });
                row
            })
            .collect();
        db.append(rows, Some("bucket"), Fault::None).unwrap();
    }
    // delete operates on one segment per call; pick rows inside segment 1.
    db.delete(&[1, 20], Fault::None).unwrap();

    let view = db.snapshot().unwrap();
    let expressions = [
        // Same-column rare combinations stay lazy across all segments.
        "bucket = 7 OR bucket = 11",
        "NOT (bucket = 42)",
        // A leaf on the unindexed column forces the generic fallback path.
        "bucket = 7 OR other = 3",
        "bucket = 7 AND other IS NULL",
        "NOT (bucket = 7) OR other = 2",
    ];
    for raw in expressions {
        let expr = Expr::parse(raw).unwrap();
        let indexed = view.classify(&expr, Mode::Auto).unwrap();
        let scan = view.classify(&expr, Mode::Scan).unwrap();
        assert_eq!(indexed.matched, scan.matched, "matched: {raw}");
        assert_eq!(indexed.rejected, scan.rejected, "rejected: {raw}");
        assert_eq!(indexed.unknown, scan.unknown, "unknown: {raw}");

        let required = view.query(&expr, Mode::RequireIndex);
        if raw.contains("other") {
            assert!(
                required.is_err(),
                "RequireIndex must reject mixed coverage: {raw}"
            );
        } else {
            assert!(
                required.is_ok(),
                "same-column query should be index-only: {raw}"
            );
        }
    }

    // The same-column OR still skips most containers across every segment.
    let total = index_block_total(&db);
    let decoded = view
        .query(
            &Expr::parse("bucket = 7 OR bucket = 11").unwrap(),
            Mode::RequireIndex,
        )
        .unwrap()
        .metrics
        .index_blocks_decoded;
    assert!(decoded * 2 < total, "decoded {decoded} of {total}");
}

/// Deterministic LCG so the randomized shapes are reproducible without any
/// third-party dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn pick<'t>(&mut self, choices: &'t [&'t str]) -> &'t str {
        let index = (self.next() as usize) % choices.len();
        choices[index]
    }
}

fn random_predicate(rng: &mut Rng, depth: usize) -> String {
    if depth == 0 {
        // Leaves mix point lookups (rare + common + absent values), NULL tests
        // and non-point shapes that must trigger the safe fallback.
        rng.pick(&[
            "bucket = 7",
            "bucket = 11",
            "bucket = 42",
            "bucket = 103",
            "bucket = 999999",
            "bucket = NULL",
            "bucket IS NULL",
            "bucket <> 7",
            "bucket >= 100",
            "bucket < 12",
        ])
        .to_owned()
    } else {
        let left = random_predicate(rng, depth - 1);
        let right = random_predicate(rng, depth - 1);
        match rng.next() % 3 {
            0 => format!("NOT ({left})"),
            1 => format!("({left}) AND ({right})"),
            _ => format!("({left}) OR ({right})"),
        }
    }
}

#[test]
fn randomized_same_column_predicates_never_diverge_from_scan() {
    let tmp = Temp::new();
    let schema = Schema::new(vec![Column::new("bucket", Kind::Integer, true).unwrap()]).unwrap();
    let db = Engine::create(&tmp.0, schema).unwrap();
    db.append(clustered_rows(4), Some("bucket"), Fault::None)
        .unwrap();
    db.delete(
        &[2, 9, BLOCK as u64 + 4, 30 * BLOCK as u64 + 1],
        Fault::None,
    )
    .unwrap();

    let view = db.snapshot().unwrap();
    let mut rng = Rng(0x1234_5678_9abc_def0);
    for _ in 0..200 {
        let raw = random_predicate(&mut rng, 3);
        let expr = Expr::parse(&raw).unwrap();

        let indexed = view.classify(&expr, Mode::RequireIndex).unwrap();
        let scan = view.classify(&expr, Mode::Scan).unwrap();
        assert_eq!(indexed.matched, scan.matched, "matched diverge: {raw}");
        assert_eq!(indexed.rejected, scan.rejected, "rejected diverge: {raw}");
        assert_eq!(indexed.unknown, scan.unknown, "unknown diverge: {raw}");

        // The query path (matched only) must agree as well, including counts.
        let qi = view.query(&expr, Mode::Auto).unwrap();
        let qs = view.query(&expr, Mode::Scan).unwrap();
        assert_eq!(qi.ids, qs.ids, "ids diverge: {raw}");
        assert_eq!(qi.counts, qs.counts, "query counts diverge: {raw}");
        assert_eq!(qi.ids, indexed.matched, "query/classify drift: {raw}");
    }
}
