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

fn enum_schema() -> Schema {
    Schema::new(vec![
        Column::new("id", Kind::Integer, false).unwrap(),
        Column::enumeration("city", false, ["east".to_owned(), "west".to_owned()]).unwrap(),
    ])
    .unwrap()
}

fn enum_db(path: &Path) -> Engine {
    let db = Engine::create(path, enum_schema()).unwrap();
    db.ingest(Input::new(b"1\teast\n2\twest\n"), Some("city"), Fault::None)
        .unwrap();
    db.ingest(
        Input::new(b"3\twest\n4\teast\n5\teast\n"),
        Some("city"),
        Fault::None,
    )
    .unwrap();
    db
}

#[test]
fn extend_enum_admits_labels_and_keeps_text_equality_per_segment() {
    let tmp = Temp::new();
    let db = enum_db(&tmp.db());
    // Segments assign local codes in first-appearance order, so 'east' is code 0 in
    // segment 1 and code 1 in segment 2. Equality must still resolve by text globally.
    assert_eq!(
        db.snapshot()
            .unwrap()
            .query(&Expr::parse("city = 'east'").unwrap(), Mode::RequireIndex)
            .unwrap()
            .ids,
        vec![1, 4, 5]
    );
    let report = db
        .extend_enum("city", ["north".to_owned(), "south".to_owned()])
        .unwrap();
    assert_eq!(report.generation, 3);
    assert_eq!(report.added, vec!["north".to_owned(), "south".to_owned()]);
    assert_eq!(
        report.labels,
        vec![
            "east".to_owned(),
            "north".to_owned(),
            "south".to_owned(),
            "west".to_owned()
        ]
    );
    let appended = db
        .ingest(
            Input::new(b"6\tnorth\n7\tsouth\n8\teast\n"),
            Some("city"),
            Fault::None,
        )
        .unwrap();
    assert_eq!(appended.first_row, 6);
    let view = db.snapshot().unwrap();
    let expr = Expr::parse("city = 'east'").unwrap();
    assert_eq!(
        view.query(&expr, Mode::RequireIndex).unwrap().ids,
        vec![1, 4, 5, 8]
    );
    assert_eq!(
        view.query(&Expr::parse("city = 'north'").unwrap(), Mode::RequireIndex)
            .unwrap()
            .ids,
        vec![6]
    );
}

#[test]
fn retained_generation_keeps_the_original_enum_domain_and_results() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = enum_db(&path);
    let old = db.snapshot().unwrap();
    let old_labels: Vec<_> = old.schema().columns()[1]
        .enum_values()
        .unwrap()
        .iter()
        .cloned()
        .collect();
    assert_eq!(old_labels, vec!["east".to_owned(), "west".to_owned()]);
    db.delete(&[4], Fault::None).unwrap();
    db.extend_enum("city", ["north".to_owned()]).unwrap();
    // The pinned snapshot still reports the old domain and the pre-delete results.
    assert_eq!(old.generation(), 2);
    assert_eq!(
        old.schema().columns()[1]
            .enum_values()
            .unwrap()
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        vec!["east".to_owned(), "west".to_owned()]
    );
    assert_eq!(
        old.query(&Expr::eq("city", "east"), Mode::Auto)
            .unwrap()
            .ids,
        vec![1, 4, 5]
    );
    drop(old);
    drop(db);
    // Reopening at a retained generation also shows the original label set.
    let db = Engine::open(path).unwrap();
    let retained = db.snapshot_at(2).unwrap();
    assert_eq!(
        retained.schema().columns()[1]
            .enum_values()
            .unwrap()
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        vec!["east".to_owned(), "west".to_owned()]
    );
    assert_eq!(
        retained
            .query(&Expr::eq("city", "east"), Mode::Auto)
            .unwrap()
            .ids,
        vec![1, 4, 5]
    );
    assert!(
        retained.schema().columns()[1]
            .enum_values()
            .unwrap()
            .get("north")
            .is_none()
    );
}

#[test]
fn out_of_domain_batch_after_extension_is_rejected_atomically() {
    let tmp = Temp::new();
    let db = enum_db(&tmp.db());
    let before = db.snapshot().unwrap();
    let next_row = before.next_row();
    drop(before);
    db.extend_enum("city", ["north".to_owned()]).unwrap();
    let after_extend = db.snapshot().unwrap();
    let extended_generation = after_extend.generation();
    let extended_row = after_extend.next_row();
    drop(after_extend);
    // A batch mixing an admitted label with an out-of-domain value must be rejected whole.
    let refused = db.ingest(
        Input::new(b"6\tnorth\n7\teast\n8\tsouth\n9\teast\n"),
        Some("city"),
        Fault::None,
    );
    assert!(refused.is_err());
    let after_fail = db.snapshot().unwrap();
    assert_eq!(after_fail.generation(), extended_generation);
    assert_eq!(after_fail.next_row(), extended_row);
    assert_eq!(next_row, extended_row);
    assert!(
        after_fail
            .query(&Expr::eq("city", "north"), Mode::Auto)
            .unwrap()
            .ids
            .is_empty()
    );
}

#[test]
fn extending_a_non_enum_or_repeating_labels_is_stable() {
    let tmp = Temp::new();
    let db = enum_db(&tmp.db());
    assert!(db.extend_enum("id", ["north".to_owned()]).is_err());
    assert!(db.extend_enum("missing", ["north".to_owned()]).is_err());
    let first = db.extend_enum("city", ["north".to_owned()]).unwrap();
    let repeat = db
        .extend_enum("city", ["north".to_owned(), "east".to_owned()])
        .unwrap();
    assert!(repeat.added.is_empty());
    assert_eq!(repeat.generation, first.generation);
    assert_eq!(first.added, vec!["north".to_owned()]);
}
