use bitgranary::catalog::Checkpoint;
use bitgranary::predicate::TruthCounts;
use bitgranary::{Column, Engine, Error, Expr, Fault, Kind, Mode, ResumeToken, Schema, Value};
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

#[test]
fn batch_fetch_keeps_request_order_duplicates_and_null_field_shape() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), Some("score"));
    let view = db.snapshot().unwrap();
    // Rows 1..6 from `rows()`: (2,east) (NULL,east) (5,NULL) (9,west) (2,west) (NULL,NULL).
    let result = view
        .fetch(&[4, 1, 4, 2, 6, 99], &["city", "score"])
        .unwrap();
    assert_eq!(result.generation, 1);
    let rows: Vec<_> = result
        .rows
        .iter()
        .map(|row| (row.row, row.values.clone()))
        .collect();
    assert_eq!(
        rows,
        vec![
            (4, Some(vec!["west".into(), 9.into()])),
            (1, Some(vec!["east".into(), 2.into()])),
            (4, Some(vec!["west".into(), 9.into()])),
            (2, Some(vec!["east".into(), Value::Null])),
            (6, Some(vec![Value::Null, Value::Null])),
            (99, None),
        ]
    );
    assert_eq!(result.metrics.rows_requested, 6);
    assert_eq!(result.metrics.rows_found, 5);
    assert_eq!(result.metrics.rows_absent, 1);

    let subset = view.fetch(&[3], &["city"]).unwrap();
    assert_eq!(subset.rows[0].values, Some(vec![Value::Null]));

    assert!(view.fetch(&[1], &["missing"]).is_err());
}

#[test]
fn batch_fetch_reads_each_touched_segment_at_most_once_and_skips_dead_pages() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), Some("score"));
    db.ingest(Input::new(b"4\tnorth\n"), None, Fault::None)
        .unwrap();
    db.ingest(Input::new(b"5\tsouth\n"), None, Fault::None)
        .unwrap();
    // Row 7 is the only row of segment 2, so that segment becomes fully dead.
    db.delete(&[7], Fault::None).unwrap();
    let view = db.snapshot().unwrap();
    assert_eq!(view.layout().unwrap().len(), 3);

    // Interleave rows from all three segments, including the deleted ones.
    let rows = [1, 7, 3, 8, 5, 9, 2, 6, 7, 4];
    let result = view.fetch(&rows, &["score"]).unwrap();
    assert_eq!(result.rows.len(), rows.len());
    assert_eq!(result.metrics.segments_touched, 3);
    // Segment 2 holds only the deleted row 7, so its page stays unread.
    assert_eq!(result.metrics.segments_read, 2);
    assert_eq!(result.metrics.rows_found, 7);
    assert_eq!(result.metrics.rows_absent, 3);
    let expected: Vec<Option<Vec<Value>>> = vec![
        Some(vec![2.into()]),    // 1
        None,                    // 7, deleted
        Some(vec![5.into()]),    // 3
        Some(vec![5.into()]),    // 8, segment 3
        Some(vec![2.into()]),    // 5
        None,                    // 9, past the end
        Some(vec![Value::Null]), // 2, present but NULL
        Some(vec![Value::Null]), // 6, present but NULL
        None,                    // 7 again
        Some(vec![9.into()]),    // 4
    ];
    let actual: Vec<Option<Vec<Value>>> =
        result.rows.iter().map(|row| row.values.clone()).collect();
    assert_eq!(actual, expected);
    assert!(
        result
            .rows
            .iter()
            .zip(rows)
            .all(|(row, request)| row.row == request)
    );

    // A batch touching only live rows of one segment loads only that page.
    let focused = view.fetch(&[1, 2, 1], &["city"]).unwrap();
    assert_eq!(focused.metrics.segments_touched, 1);
    assert_eq!(focused.metrics.segments_read, 1);
}

#[test]
fn batch_fetch_holds_one_generation_across_delete_rewrite_and_sweep() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), Some("score"));
    let view = db.snapshot().unwrap();
    let before = view.fetch(&[1, 5, 6], &["score", "city"]).unwrap();
    assert_eq!(before.generation, 1);

    db.delete(&[1, 6], Fault::None).unwrap();
    db.rewrite(1, Fault::None).unwrap();
    db.sweep(1, Fault::None).unwrap();

    // The pinned view still answers from generation 1 regardless of later churn.
    let after = view.fetch(&[1, 5, 6], &["score", "city"]).unwrap();
    assert_eq!(after.generation, 1);
    assert_eq!(after, before);
    assert_eq!(after.rows[0].values, Some(vec![2.into(), "east".into()]));

    // A fresh snapshot sees the deletions.
    let fresh = db.snapshot().unwrap();
    let current = fresh.fetch(&[1, 5, 6], &["score", "city"]).unwrap();
    assert_eq!(current.generation, after.generation + 2);
    assert_eq!(current.rows[0].values, None);
    assert_eq!(current.rows[1].values, Some(vec![2.into(), "west".into()]));
    assert_eq!(current.rows[2].values, None);
}

#[test]
fn batch_fetch_can_read_a_retained_generation_after_rewrite() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), Some("score"));
    db.delete(&[2], Fault::None).unwrap();
    db.rewrite(1, Fault::None).unwrap();
    // Keep recent history so generation 1 stays addressable after the rewrite.
    db.sweep(3, Fault::None).unwrap();
    let old = db.snapshot_at(1).unwrap();
    assert_eq!(
        old.fetch(&[2], &["score"]).unwrap().rows[0].values,
        Some(vec![Value::Null])
    );
    assert!(matches!(
        db.snapshot_at(0),
        Err(Error::MissingGeneration(0))
    ));
    let live = db.snapshot().unwrap();
    assert_eq!(live.generation(), 3);
    assert_eq!(live.fetch(&[2], &["score"]).unwrap().rows[0].values, None);
}
