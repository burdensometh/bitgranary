use bitgranary::catalog::Checkpoint;
use bitgranary::predicate::TruthCounts;
use bitgranary::{Column, Engine, Error, Expr, Fault, Kind, Mode, ResumeToken, RowId, Schema, Value};
use std::fs;
use std::io::Cursor as Input;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        loop {
            let path = std::env::temp_dir().join(format!(
                "bitgranary-test-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("could not create test directory: {err}"),
            }
        }
    }

    fn db(&self) -> PathBuf {
        self.0.join("db")
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("clean test directory");
    }
}

fn schema() -> Schema {
    Schema::new(vec![
        Column::new("score", Kind::Integer, true).unwrap(),
        Column::new("city", Kind::Text, true).unwrap(),
    ])
    .unwrap()
}

fn rows() -> Vec<Vec<Value>> {
    vec![
        vec![2.into(), "east".into()],
        vec![Value::Null, "east".into()],
        vec![5.into(), Value::Null],
        vec![9.into(), "west".into()],
        vec![2.into(), "west".into()],
        vec![Value::Null, Value::Null],
    ]
}

fn fixture(path: &Path, indexed: Option<&str>) -> Engine {
    let db = Engine::create(path, schema()).unwrap();
    let appended = db.append(rows(), indexed, Fault::None).unwrap();
    assert_eq!(
        (
            appended.generation,
            appended.segment,
            appended.first_row,
            appended.row_count
        ),
        (1, 1, 1, 6)
    );
    db
}

#[test]
fn index_and_scan_agree_on_nested_nulls_and_fallback() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), Some("score"));
    db.append(
        vec![vec![2.into(), "east".into()], vec![7.into(), Value::Null]],
        None,
        Fault::None,
    )
    .unwrap();
    let view = db.snapshot().unwrap();
    let expr =
        Expr::parse("NOT (score = 2 OR city = 'west') OR (score >= 5 AND city IS NULL)").unwrap();
    let indexed = view.query(&expr, Mode::Auto).unwrap();
    let scan = view.query(&expr, Mode::Scan).unwrap();
    assert_eq!(indexed.ids, vec![3, 8]);
    assert_eq!(
        indexed.counts,
        TruthCounts {
            matched: 2,
            rejected: 4,
            unknown: 2
        }
    );
    assert_eq!(indexed.ids, scan.ids);
    assert_eq!(indexed.counts, scan.counts);
    assert_eq!(indexed.metrics.index_reads, 1);
    assert_eq!(scan.metrics.index_reads, 0);
    assert!(view.query(&expr, Mode::RequireIndex).is_err());
}

#[test]
fn queries_set_exact_boundary_values_and_explicit_bounds() {
    let tmp = Temp::new();
    let db = Engine::create(tmp.db(), schema()).unwrap();
    db.append(
        vec![
            vec![i32::MIN.into(), "a".into()],
            vec![(-1).into(), "a".into()],
            vec![i32::MAX.into(), "b".into()],
            vec![Value::Null, "b".into()],
        ],
        Some("score"),
        Fault::None,
    )
    .unwrap();
    let view = db.snapshot().unwrap();
    let expr = Expr::Range {
        column: "score".to_owned(),
        lower: Some(bitgranary::Bound::exclusive(i32::MIN)),
        upper: Some(bitgranary::Bound::inclusive(i32::MAX)),
    };
    assert_eq!(
        view.query(&expr, Mode::RequireIndex).unwrap().ids,
        vec![2, 3]
    );
    let expr = Expr::parse("score = NULL OR score = -2147483648").unwrap();
    let result = view.query(&expr, Mode::RequireIndex).unwrap();
    assert_eq!(result.ids, vec![1]);
    assert_eq!(result.counts.unknown, 3);
}

#[test]
fn separate_text_dictionary_ids_reopen_at_exact_logical_rows() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), Some("city"));
    db.ingest(Input::new(b"1\twest\n3\teast\n"), Some("city"), Fault::None)
        .unwrap();
    drop(db);
    let db = Engine::open(tmp.db()).unwrap();
    let view = db.snapshot().unwrap();
    assert_eq!(view.verify().unwrap().indexes, 2);
    let expr = Expr::parse("city = 'west'").unwrap();
    assert_eq!(
        view.query(&expr, Mode::RequireIndex).unwrap().ids,
        vec![4, 5, 7]
    );
    assert_eq!(view.row(8).unwrap(), Some(vec![3.into(), "east".into()]));
    assert_eq!(view.row(9).unwrap(), None);
}

#[test]
fn ingest_rejects_invalid_rows_without_advancing_the_catalog() {
    let tmp = Temp::new();
    let schema = Schema::new(vec![
        Column::new("score", Kind::Integer, true).unwrap(),
        Column::enumeration("city", false, ["east".to_owned(), "west".to_owned()]).unwrap(),
    ])
    .unwrap();
    let db = Engine::create(tmp.db(), schema).unwrap();
    assert!(
        db.ingest(
            Input::new(b"0\teast\n2\tnorth\n"),
            Some("city"),
            Fault::None
        )
        .is_err()
    );
    assert_eq!(db.snapshot().unwrap().next_row(), 1);
    assert_eq!(db.retained_generations().unwrap(), vec![0]);
    let appended = db
        .ingest(Input::new(b"\\N\twest\r\n"), Some("city"), Fault::None)
        .unwrap();
    assert_eq!(appended.first_row, 1);
    assert_eq!(
        db.snapshot().unwrap().row(1).unwrap(),
        Some(vec![Value::Null, "west".into()])
    );
}

#[test]
fn immutable_pinned_view_survives_delete_and_sweep() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), Some("score"));
    let old = db.snapshot().unwrap();
    let expr = Expr::parse("NOT (score = 9) OR city = 'west'").unwrap();
    let mut cursor = old.cursor(expr.clone(), Mode::Auto).unwrap();
    let first = cursor.next_page(2).unwrap();
    assert_eq!(first.ids, vec![1, 3]);
    let token = first.next.unwrap();
    assert_eq!(token.to_string(), "v1:1:3");
    assert_eq!(token.to_string().parse::<ResumeToken>().unwrap(), token);
    let deleted = db.delete(&[3, 3, 5], Fault::None).unwrap();
    assert_eq!(deleted.removed, 2);
    assert_eq!(
        db.delete(&[3], Fault::None).unwrap().generation,
        deleted.generation
    );
    let rewritten = db.rewrite(1, Fault::None).unwrap();
    assert_eq!(rewritten.layout.cardinality, 4);
    assert_eq!(db.sweep(1, Fault::None).unwrap().retained, vec![1, 3]);
    assert_eq!(cursor.next_page(10).unwrap().ids, vec![4, 5]);
    assert_eq!(old.query(&expr, Mode::Auto).unwrap().ids, vec![1, 3, 4, 5]);
    assert_eq!(
        db.snapshot().unwrap().query(&expr, Mode::Auto).unwrap().ids,
        vec![1, 4]
    );
    drop(cursor);
    drop(old);
    assert_eq!(db.sweep(1, Fault::None).unwrap().retained, vec![3]);
    assert!(matches!(
        db.snapshot_at(1),
        Err(Error::MissingGeneration(1))
    ));
}

#[test]
fn resume_from_disk_uses_retained_generation_and_keeps_positions_isolated() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = fixture(&path, Some("score"));
    let expr = Expr::parse("score >= 2").unwrap();
    let page = db
        .snapshot()
        .unwrap()
        .page(&expr, Mode::Auto, 0, 1)
        .unwrap();
    let token = page.next.unwrap();
    db.delete(&[3, 5], Fault::None).unwrap();
    drop(db);
    let db = Engine::open(path).unwrap();
    let mut old = db.resume(token, expr.clone(), Mode::Auto).unwrap();
    let mut new = db
        .snapshot()
        .unwrap()
        .cursor(expr.clone(), Mode::Auto)
        .unwrap();
    assert!(old.next_page(0).is_err());
    assert_eq!(old.position(), token);
    assert_eq!(new.next_page(1).unwrap().ids, vec![1]);
    assert_eq!(old.next_page(2).unwrap().ids, vec![3, 4]);
    assert!(
        db.resume(ResumeToken::new(1, 1000), expr, Mode::Auto)
            .is_err()
    );
    assert_eq!(new.next_page(10).unwrap().ids, vec![4]);
    assert_eq!(old.next_page(10).unwrap().ids, vec![5]);
    assert!(old.next_page(10).unwrap().ids.is_empty());
}

#[test]
fn unpublished_artifacts_never_become_a_later_snapshot() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = fixture(&path, Some("score"));
    let failure = db.delete(&[1], Fault::Interrupt(Checkpoint::BeforePublish));
    assert!(matches!(
        failure,
        Err(Error::Interrupted(Checkpoint::BeforePublish))
    ));
    assert_eq!(db.snapshot().unwrap().generation(), 1);
    drop(db);
    let db = Engine::open(path).unwrap();
    assert!(db.snapshot().unwrap().row(1).unwrap().is_some());
    assert_eq!(db.delete(&[1], Fault::None).unwrap().generation, 3);
    assert!(matches!(
        db.snapshot_at(2),
        Err(Error::MissingGeneration(2))
    ));
    assert!(db.snapshot().unwrap().row(1).unwrap().is_none());
    assert!(db.sweep(1, Fault::None).unwrap().artifacts_removed >= 2);
}

#[test]
fn stops_after_publish_are_committed_and_sweep_can_resume() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = fixture(&path, Some("score"));
    let failure = db.delete(&[4], Fault::Interrupt(Checkpoint::AfterPublish));
    assert!(matches!(
        failure,
        Err(Error::Interrupted(Checkpoint::AfterPublish))
    ));
    assert_eq!(db.snapshot().unwrap().generation(), 2);
    db.rewrite(1, Fault::None).unwrap();
    let failure = db.sweep(1, Fault::Interrupt(Checkpoint::DuringSweep));
    assert!(matches!(
        failure,
        Err(Error::Interrupted(Checkpoint::DuringSweep))
    ));
    drop(db);
    let db = Engine::open(path).unwrap();
    let view = db.snapshot().unwrap();
    assert!(view.row(4).unwrap().is_none());
    assert_eq!(view.verify().unwrap().live_rows, 5);
    let swept = db.sweep(1, Fault::None).unwrap();
    assert!(swept.artifacts_removed > 0);
    assert_eq!(db.sweep(1, Fault::None).unwrap().artifacts_removed, 0);
}

#[test]
fn engine_lock_outlives_engine_when_snapshot_is_live() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = fixture(&path, None);
    let snapshot = db.snapshot().unwrap();
    assert!(matches!(Engine::open(&path), Err(Error::Busy)));
    drop(db);
    assert!(matches!(Engine::open(&path), Err(Error::Busy)));
    drop(snapshot);
    assert!(Engine::open(&path).is_ok());
}

#[test]
fn building_index_on_existing_rows_uses_current_live_mask() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), None);
    db.delete(&[1, 2], Fault::None).unwrap();
    let snapshot = db.snapshot().unwrap();
    assert_eq!(snapshot.verify().unwrap().indexes, 0);
    db.build_index(1, "city", Fault::None).unwrap();
    let view = db.snapshot().unwrap();
    assert_eq!(view.layout().unwrap()[0].index.unwrap().cardinality, 4);
    let expr = Expr::parse("city IS NULL OR city = 'east'").unwrap();
    assert_eq!(
        view.query(&expr, Mode::RequireIndex).unwrap().ids,
        vec![3, 6]
    );
    assert_eq!(snapshot.query(&expr, Mode::Scan).unwrap().ids, vec![3, 6]);
}

const I32_MAX_PLUS: i64 = 2_147_483_648;
const I32_MIN_MINUS: i64 = -2_147_483_649;
const I64_EDGE_HIGH: i64 = i64::MAX;
const I64_EDGE_LOW: i64 = i64::MIN;

fn integer_schema() -> Schema {
    Schema::new(vec![Column::new("score", Kind::Integer, true).unwrap()]).unwrap()
}

#[test]
fn widened_column_mixes_i32_and_i64_segments_without_rewriting_history() {
    let tmp = Temp::new();
    let db = Engine::create(tmp.db(), integer_schema()).unwrap();
    // Legacy i32 segment, written before the column was widened.
    db.append(
        vec![
            vec![i32::MIN.into()],
            vec![(-1).into()],
            vec![i32::MAX.into()],
            vec![Value::Null],
        ],
        Some("score"),
        Fault::None,
    )
    .unwrap();
    let before = db.snapshot().unwrap().generation();
    let widened = db.expand_integer("score", Fault::None).unwrap();
    assert_eq!(widened, before + 1);
    let view = db.snapshot().unwrap();
    assert_eq!(view.schema().columns()[0].int_width(), bitgranary::IntWidth::I64);
    // A new i64 segment spanning both sides of the i32 boundary, including NULL.
    db.append(
        vec![
            vec![I32_MIN_MINUS.into()],
            vec![I32_MAX_PLUS.into()],
            vec![I64_EDGE_HIGH.into()],
            vec![I64_EDGE_LOW.into()],
            vec![Value::Null],
            vec![0.into()],
        ],
        Some("score"),
        Fault::None,
    )
    .unwrap();
    let view = db.snapshot().unwrap();
    assert_eq!(view.verify().unwrap().segments, 2);
    assert_eq!(view.verify().unwrap().indexes, 2);

    // Every predicate must classify identically via scan, auto and index paths.
    let predicates = [
        "score >= 2147483647",
        "score < -2147483648",
        "score = 2147483648",
        "score <> 0",
        "score BETWEEN -2147483649 AND 2147483648",
        "score > 9223372036854775806",
        "score = -9223372036854775808",
        "score IS NULL",
        "NOT (score IS NULL)",
        "score = NULL",
        "score >= 2147483648 OR score <= -2147483649",
    ];
    for predicate in predicates {
        let expr = Expr::parse(predicate).unwrap();
        let scan = view.classify(&expr, Mode::Scan).unwrap();
        let auto = view.classify(&expr, Mode::Auto).unwrap();
        let indexed = view.classify(&expr, Mode::RequireIndex).unwrap();
        assert_eq!(scan.matched, auto.matched, "true group differs: {predicate}");
        assert_eq!(scan.rejected, auto.rejected, "false group differs: {predicate}");
        assert_eq!(scan.unknown, auto.unknown, "unknown group differs: {predicate}");
        assert_eq!(scan.matched, indexed.matched, "index true group differs: {predicate}");
        assert_eq!(scan.rejected, indexed.rejected, "index false group differs: {predicate}");
        assert_eq!(scan.unknown, indexed.unknown, "index unknown group differs: {predicate}");
    }

    // Spot-check concrete groups across the i32 boundary, negatives and NULL.
    let expr = Expr::parse("score >= 2147483647").unwrap();
    let report = view.classify(&expr, Mode::RequireIndex).unwrap();
    // Rows 3 (i32::MAX), 6 (i32::MAX+1), 7 (i64::MAX); NULLs (4, 9) are unknown.
    assert_eq!(report.matched, vec![3, 6, 7]);
    assert_eq!(report.rejected, vec![1, 2, 5, 8, 10]);
    assert_eq!(report.unknown, vec![4, 9]);

    let expr = Expr::parse("score < -2147483648").unwrap();
    let report = view.classify(&expr, Mode::RequireIndex).unwrap();
    assert_eq!(report.matched, vec![5, 8]);
    assert_eq!(report.unknown, vec![4, 9]);
}

#[test]
fn out_of_range_writes_to_a_32_bit_column_are_rejected_as_a_batch() {
    let tmp = Temp::new();
    let db = Engine::create(tmp.db(), integer_schema()).unwrap();
    db.append(
        vec![vec![1.into()], vec![2.into()]],
        Some("score"),
        Fault::None,
    )
    .unwrap();
    // The offending value appears after a valid row: the whole batch must fail.
    let rejected = db.append(
        vec![vec![3.into()], vec![I32_MAX_PLUS.into()]],
        None,
        Fault::None,
    );
    assert!(rejected.is_err());
    let rejected = db.append(
        vec![vec![I32_MIN_MINUS.into()]],
        Some("score"),
        Fault::None,
    );
    assert!(rejected.is_err());
    let snapshot = db.snapshot().unwrap();
    assert_eq!(snapshot.generation(), 1);
    assert_eq!(snapshot.next_row(), 3);
    assert_eq!(db.retained_generations().unwrap(), vec![0, 1]);
    // The database remains writable after the rejected batch.
    let report = db
        .append(vec![vec![i32::MAX.into()]], None, Fault::None)
        .unwrap();
    assert_eq!(report.first_row, 3);
    assert_eq!(report.row_count, 1);

    // The same value rejected through the programmatic API is rejected via TSV too.
    let rejected = db.ingest(
        Input::new(b"2147483648\n"),
        None,
        Fault::None,
    );
    assert!(rejected.is_err());
    assert_eq!(db.snapshot().unwrap().next_row(), 4);
}

#[test]
fn retained_generation_keeps_the_original_32_bit_contract_after_widening() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = Engine::create(&path, integer_schema()).unwrap();
    db.append(vec![vec![7.into()]], Some("score"), Fault::None)
        .unwrap();
    let old_generation = db.snapshot().unwrap().generation();
    db.expand_integer("score", Fault::None).unwrap();
    db.append(
        vec![vec![I32_MAX_PLUS.into()]],
        Some("score"),
        Fault::None,
    )
    .unwrap();

    // The old retained generation still decodes its i32 page under the i32 contract.
    let old = db.snapshot_at(old_generation).unwrap();
    assert_eq!(old.schema().columns()[0].int_width(), bitgranary::IntWidth::I32);
    assert_eq!(old.row(1).unwrap(), Some(vec![7.into()]));
    let expr = Expr::parse("score >= 2147483648").unwrap();
    let legacy = old.query(&expr, Mode::RequireIndex).unwrap();
    assert!(legacy.ids.is_empty());
    assert_eq!(legacy.counts.rejected, 1);
    drop(old);

    // Reopening from disk preserves both manifests and their width features.
    drop(db);
    let db = Engine::open(&path).unwrap();
    let old = db.snapshot_at(old_generation).unwrap();
    assert_eq!(old.row(1).unwrap(), Some(vec![7.into()]));
    assert!(old.verify().is_ok());
    drop(old);
    let view = db.snapshot().unwrap();
    assert_eq!(view.schema().columns()[0].int_width(), bitgranary::IntWidth::I64);
    assert_eq!(view.row(2).unwrap(), Some(vec![I32_MAX_PLUS.into()]));
    assert!(view.verify().is_ok());
}

#[test]
fn widening_is_rejected_for_text_or_already_wide_columns() {
    let tmp = Temp::new();
    let schema = Schema::new(vec![
        Column::new("score", Kind::Integer, true).unwrap(),
        Column::new("city", Kind::Text, true).unwrap(),
    ])
    .unwrap();
    let db = Engine::create(tmp.db(), schema).unwrap();
    assert!(db.expand_integer("city", Fault::None).is_err());
    assert!(db.expand_integer("missing", Fault::None).is_err());
    db.expand_integer("score", Fault::None).unwrap();
    assert!(db.expand_integer("score", Fault::None).is_err());
    // The failed attempts never advanced the visible generation.
    assert_eq!(db.snapshot().unwrap().generation(), 1);
}

#[test]
fn full_i64_extremes_round_trip_through_pages_and_indexes() {
    let tmp = Temp::new();
    let db = Engine::create(tmp.db(), integer_schema()).unwrap();
    db.expand_integer("score", Fault::None).unwrap();
    db.append(
        vec![
            vec![I64_EDGE_LOW.into()],
            vec![I64_EDGE_HIGH.into()],
            vec![Value::Null],
        ],
        Some("score"),
        Fault::None,
    )
    .unwrap();
    let view = db.snapshot().unwrap();
    assert_eq!(view.row(1).unwrap(), Some(vec![I64_EDGE_LOW.into()]));
    assert_eq!(view.row(2).unwrap(), Some(vec![I64_EDGE_HIGH.into()]));
    assert_eq!(view.row(3).unwrap(), Some(vec![Value::Null]));
    let expr = Expr::parse("score = -9223372036854775808 OR score = 9223372036854775807").unwrap();
    let indexed = view.query(&expr, Mode::RequireIndex).unwrap();
    let scan = view.query(&expr, Mode::Scan).unwrap();
    assert_eq!(indexed.ids, vec![1, 2]);
    assert_eq!(indexed.ids, scan.ids);
    assert_eq!(indexed.counts.unknown, 1);
}

#[test]
fn row_by_row_truth_matches_numeric_comparison_for_every_operator() {
    let tmp = Temp::new();
    let db = Engine::create(tmp.db(), integer_schema()).unwrap();
    // Legacy i32 segment with duplicates and a NULL.
    db.append(
        vec![
            vec![(-2).into()],
            vec![2.into()],
            vec![2.into()],
            vec![Value::Null],
        ],
        Some("score"),
        Fault::None,
    )
    .unwrap();
    db.expand_integer("score", Fault::None).unwrap();
    // New i64 segment straddling the i32 boundary, again with duplicates and NULL.
    let big: i64 = 5_000_000_000;
    db.append(
        vec![
            vec![big.into()],
            vec![big.into()],
            vec![(-big).into()],
            vec![I64_EDGE_HIGH.into()],
            vec![Value::Null],
        ],
        Some("score"),
        Fault::None,
    )
    .unwrap();
    let view = db.snapshot().unwrap();

    // Independent row-by-row reference over the actual stored cells.
    let stored: Vec<Option<i64>> = (1..=9)
        .map(|row| match view.row(row).unwrap().unwrap()[0] {
            Value::Null => None,
            Value::Integer(number) => Some(number),
            Value::Text(_) => unreachable!(),
        })
        .collect();
    let literals = [
        i64::from(i32::MIN),
        -2,
        0,
        2,
        i64::from(i32::MAX),
        I32_MAX_PLUS,
        big,
        I64_EDGE_LOW,
        I64_EDGE_HIGH,
    ];
    let operators: [(&str, fn(i64, i64) -> bool); 6] = [
        ("=", |c, l| c == l),
        ("<>", |c, l| c != l),
        ("<", |c, l| c < l),
        ("<=", |c, l| c <= l),
        (">", |c, l| c > l),
        (">=", |c, l| c >= l),
    ];
    for literal in literals {
        for (symbol, cmp) in operators {
            let predicate = format!("score {symbol} {literal}");
            let expr = Expr::parse(&predicate).unwrap();
            let scan = view.classify(&expr, Mode::Scan).unwrap();
            let indexed = view.classify(&expr, Mode::RequireIndex).unwrap();
            let auto = view.classify(&expr, Mode::Auto).unwrap();
            let mut expect_true = Vec::new();
            let mut expect_false = Vec::new();
            let mut expect_unknown = Vec::new();
            for (offset, cell) in stored.iter().enumerate() {
                let row = offset as RowId + 1;
                match cell {
                    None => expect_unknown.push(row),
                    Some(number) => {
                        if cmp(*number, literal) {
                            expect_true.push(row);
                        } else {
                            expect_false.push(row);
                        }
                    }
                }
            }
            assert_eq!(scan.matched, expect_true, "scan true: {predicate}");
            assert_eq!(scan.rejected, expect_false, "scan false: {predicate}");
            assert_eq!(scan.unknown, expect_unknown, "scan unknown: {predicate}");
            assert_eq!(indexed.matched, expect_true, "index true: {predicate}");
            assert_eq!(indexed.rejected, expect_false, "index false: {predicate}");
            assert_eq!(indexed.unknown, expect_unknown, "index unknown: {predicate}");
            assert_eq!(auto.matched, expect_true, "auto true: {predicate}");
            assert_eq!(auto.unknown, expect_unknown, "auto unknown: {predicate}");
        }
    }

    // NULL comparisons propagate UNKNOWN for every live row, not only NULL cells.
    for predicate in ["score = NULL", "score <> NULL", "score > NULL"] {
        let expr = Expr::parse(predicate).unwrap();
        let scan = view.classify(&expr, Mode::Scan).unwrap();
        let indexed = view.classify(&expr, Mode::RequireIndex).unwrap();
        assert!(scan.matched.is_empty(), "{predicate}");
        assert!(scan.rejected.is_empty(), "{predicate}");
        assert_eq!(scan.unknown, vec![1, 2, 3, 4, 5, 6, 7, 8, 9], "{predicate}");
        assert_eq!(indexed.unknown, scan.unknown, "{predicate}");
    }
    let expr = Expr::parse("score IS NULL").unwrap();
    assert_eq!(
        view.classify(&expr, Mode::RequireIndex).unwrap().matched,
        vec![4, 9]
    );
}



