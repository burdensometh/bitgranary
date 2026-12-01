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

fn city_entries(view: &bitgranary::Snapshot, segment: u64) -> Vec<(u32, String)> {
    view.dictionary(segment, "city")
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| (entry.code, entry.value))
        .collect()
}

#[test]
fn migrate_sorts_text_dictionary_and_keeps_rows_index_and_scan_aligned() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), Some("city"));
    let expr = Expr::parse("city = 'west' OR city = 'east' OR city IS NULL").unwrap();
    let before = db.snapshot().unwrap();
    let before_dict = city_entries(&before, 1);
    // First-appearance order: east then west, matching the v1 encoding.
    assert_eq!(
        before_dict,
        vec![(0, "east".to_owned()), (1, "west".to_owned())]
    );
    let before_rows: Vec<_> = (1..=6).map(|row| before.row(row).unwrap()).collect();
    let before_query = before.query(&expr, Mode::RequireIndex).unwrap();

    let report = db.migrate(1, Fault::None).unwrap();
    assert!(report.changed);
    assert!(report.index_rebuilt);

    let after = db.snapshot().unwrap();
    let after_dict = city_entries(&after, 1);
    // Sorted UTF-8 order: east still precedes west here, so exercise a set that
    // differs from appearance order in the next test.
    assert_eq!(
        after_dict,
        vec![(0, "east".to_owned()), (1, "west".to_owned())]
    );
    assert_eq!(
        after.dictionary(1, "city").unwrap().order.to_string(),
        "sorted-utf8"
    );
    assert_eq!(after.verify().unwrap().indexes, 1);

    let after_rows: Vec<_> = (1..=6).map(|row| after.row(row).unwrap()).collect();
    assert_eq!(before_rows, after_rows);
    let after_index = after.query(&expr, Mode::RequireIndex).unwrap();
    let after_scan = after.query(&expr, Mode::Scan).unwrap();
    assert_eq!(before_query.ids, after_index.ids);
    assert_eq!(after_index.ids, after_scan.ids);
    assert_eq!(before_query.counts, after_index.counts);
}

#[test]
fn migrated_codes_follow_utf8_order_despite_first_appearance() {
    let tmp = Temp::new();
    let db = Engine::create(tmp.db(), schema()).unwrap();
    db.append(
        vec![
            vec![1.into(), "omega".into()],
            vec![2.into(), "alpha".into()],
            vec![3.into(), "mu".into()],
            vec![Value::Null, Value::Null],
        ],
        Some("city"),
        Fault::None,
    )
    .unwrap();
    let before = db.snapshot().unwrap();
    assert_eq!(
        city_entries(&before, 1),
        vec![
            (0, "omega".to_owned()),
            (1, "alpha".to_owned()),
            (2, "mu".to_owned())
        ]
    );
    let rows_before: Vec<_> = (1..=4).map(|row| before.row(row).unwrap()).collect();

    db.migrate(1, Fault::None).unwrap();
    let after = db.snapshot().unwrap();
    assert_eq!(
        city_entries(&after, 1),
        vec![
            (0, "alpha".to_owned()),
            (1, "mu".to_owned()),
            (2, "omega".to_owned())
        ]
    );
    let rows_after: Vec<_> = (1..=4).map(|row| after.row(row).unwrap()).collect();
    assert_eq!(rows_before, rows_after);
    assert_eq!(rows_after[3], Some(vec![Value::Null, Value::Null]));

    let expr = Expr::parse("city = 'omega' OR city = 'alpha' OR city IS NULL").unwrap();
    let indexed = after.query(&expr, Mode::RequireIndex).unwrap();
    let scan = after.query(&expr, Mode::Scan).unwrap();
    assert_eq!(indexed.ids, vec![1, 2, 4]);
    assert_eq!(indexed.ids, scan.ids);
    assert_eq!(indexed.counts, scan.counts);
}

#[test]
fn migration_is_per_segment_and_legacy_generation_still_reads_first_appearance() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), Some("city"));
    db.ingest(
        Input::new(b"4\tzulu\n5\talpha\n"),
        Some("city"),
        Fault::None,
    )
    .unwrap();
    let legacy = db.snapshot().unwrap();
    let legacy_gen = legacy.generation();
    assert_eq!(
        legacy.dictionary(2, "city").unwrap().order.to_string(),
        "first-appearance"
    );

    // Migrate only the first segment.
    db.migrate(1, Fault::None).unwrap();
    let current = db.snapshot().unwrap();
    assert_eq!(
        current.dictionary(1, "city").unwrap().order.to_string(),
        "sorted-utf8"
    );
    assert_eq!(
        current.dictionary(2, "city").unwrap().order.to_string(),
        "first-appearance"
    );
    // Unmigrated segment keeps its original first-appearance codes.
    assert_eq!(
        city_entries(&current, 2),
        vec![(0, "zulu".to_owned()), (1, "alpha".to_owned())]
    );
    // The retained legacy generation is still the original v1 view.
    assert_eq!(
        city_entries(&legacy, 2),
        vec![(0, "zulu".to_owned()), (1, "alpha".to_owned())]
    );
    assert_eq!(
        city_entries(&legacy, 1),
        vec![(0, "east".to_owned()), (1, "west".to_owned())]
    );
    assert!(db.snapshot_at(legacy_gen).is_ok());
}

#[test]
fn interrupted_migration_keeps_old_pair_then_retry_switches() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = fixture(&path, Some("city"));
    // The segment is written, but the index is interrupted before publication.
    let failure = db.migrate(1, Fault::Interrupt(Checkpoint::BeforeIndex));
    assert!(matches!(
        failure,
        Err(Error::Interrupted(Checkpoint::BeforeIndex))
    ));
    assert_eq!(db.snapshot().unwrap().generation(), 1);
    assert_eq!(
        db.snapshot()
            .unwrap()
            .dictionary(1, "city")
            .unwrap()
            .order
            .to_string(),
        "first-appearance"
    );
    drop(db);

    // Reopen: the published generation still pairs the v1 page with its index.
    let db = Engine::open(path).unwrap();
    let view = db.snapshot().unwrap();
    assert_eq!(view.verify().unwrap().indexes, 1);
    assert_eq!(
        view.query(&Expr::parse("city = 'west'").unwrap(), Mode::RequireIndex)
            .unwrap()
            .ids,
        vec![4, 5]
    );
    assert_eq!(
        view.dictionary(1, "city").unwrap().order.to_string(),
        "first-appearance"
    );

    // Retry completes the migration and the pairing switches atomically.
    let report = db.migrate(1, Fault::None).unwrap();
    assert!(report.changed && report.index_rebuilt);
    let view = db.snapshot().unwrap();
    assert_eq!(
        view.dictionary(1, "city").unwrap().order.to_string(),
        "sorted-utf8"
    );
    assert_eq!(view.verify().unwrap().indexes, 1);
    assert_eq!(
        view.query(&Expr::parse("city = 'west'").unwrap(), Mode::RequireIndex)
            .unwrap()
            .ids,
        vec![4, 5]
    );
}

#[test]
fn migrate_is_idempotent_and_survives_reopen() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = fixture(&path, Some("city"));
    let first = db.migrate(1, Fault::None).unwrap();
    let second = db.migrate(1, Fault::None).unwrap();
    assert!(!second.changed);
    assert_eq!(second.generation, first.generation);
    drop(db);
    let db = Engine::open(path).unwrap();
    let view = db.snapshot().unwrap();
    assert_eq!(
        view.dictionary(1, "city").unwrap().order.to_string(),
        "sorted-utf8"
    );
    assert_eq!(view.verify().unwrap().indexes, 1);
    assert_eq!(view.row(1).unwrap(), Some(vec![2.into(), "east".into()]));
}

#[test]
fn migrated_codes_depend_only_on_the_value_set_not_arrival_order() {
    let rows_a = vec![
        vec![1.into(), "pear".into()],
        vec![2.into(), "apple".into()],
        vec![3.into(), "fig".into()],
    ];
    let rows_b = vec![
        vec![1.into(), "fig".into()],
        vec![2.into(), "pear".into()],
        vec![3.into(), "apple".into()],
    ];
    let mut codes = Vec::new();
    for rows in [rows_a, rows_b] {
        let tmp = Temp::new();
        let db = Engine::create(tmp.db(), schema()).unwrap();
        db.append(rows, None, Fault::None).unwrap();
        db.migrate(1, Fault::None).unwrap();
        codes.push(city_entries(&db.snapshot().unwrap(), 1));
    }
    let expected = vec![
        (0, "apple".to_owned()),
        (1, "fig".to_owned()),
        (2, "pear".to_owned()),
    ];
    assert_eq!(codes[0], expected);
    assert_eq!(codes[1], expected);
}
