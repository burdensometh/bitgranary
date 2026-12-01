use bitgranary::catalog::Checkpoint;
use bitgranary::predicate::TruthCounts;
use bitgranary::predicate::Access;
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
    assert_eq!(view.layout().unwrap()[0].indexes[0].stats.cardinality, 4);
    let expr = Expr::parse("city IS NULL OR city = 'east'").unwrap();
    assert_eq!(
        view.query(&expr, Mode::RequireIndex).unwrap().ids,
        vec![3, 6]
    );
    assert_eq!(snapshot.query(&expr, Mode::Scan).unwrap().ids, vec![3, 6]);
}

#[test]
fn one_append_publishes_several_indexes_over_the_same_row_interval() {
    let tmp = Temp::new();
    let db = Engine::create(tmp.db(), schema()).unwrap();
    let appended = db
        .append(rows(), &["score", "city"], Fault::None)
        .unwrap();
    assert_eq!(appended.generation, 1);
    assert_eq!(appended.segment, 1);
    assert_eq!(appended.first_row, 1);
    assert_eq!(appended.row_count, 6);
    assert_eq!(appended.indexed_columns, vec![0, 1]);

    let view = db.snapshot().unwrap();
    let layout = &view.layout().unwrap()[0];
    assert_eq!(layout.indexes.len(), 2);
    assert_eq!(layout.indexes[0].column, "score");
    assert_eq!(layout.indexes[1].column, "city");
    assert_eq!(layout.indexes[0].generation, 1);
    assert_eq!(layout.indexes[1].generation, 1);
    assert_eq!(view.verify().unwrap().indexes, 2);

    // A two-column predicate resolves every leaf to a bitmap on this segment.
    let expr = Expr::parse("score >= 5 AND city = 'west'").unwrap();
    let indexed = view.query(&expr, Mode::RequireIndex).unwrap();
    let scan = view.query(&expr, Mode::Scan).unwrap();
    assert_eq!(indexed.ids, vec![4]);
    assert_eq!(indexed.ids, scan.ids);
    assert_eq!(indexed.counts, scan.counts);
    assert_eq!(indexed.metrics.index_reads, 2);
    assert_eq!(indexed.metrics.row_evaluations, 0);
    for plan in view.explain(&expr, Mode::RequireIndex).unwrap() {
        assert!(plan.columns.iter().all(|(_, access)| *access == Access::Bitmap));
    }
}

#[test]
fn multi_index_query_covers_each_predicate_and_scan_still_agrees() {
    let tmp = Temp::new();
    let db = Engine::create(tmp.db(), schema()).unwrap();
    db.append(rows(), &["score", "city"], Fault::None).unwrap();
    // Second batch has no index; old single-column segments keep working too.
    db.append(
        vec![vec![8.into(), "west".into()], vec![Value::Null, "east".into()]],
        &["score"],
        Fault::None,
    )
    .unwrap();
    db.append(
        vec![vec![7.into(), "west".into()], vec![1.into(), Value::Null]],
        None,
        Fault::None,
    )
    .unwrap();
    let view = db.snapshot().unwrap();
    let layout = view.layout().unwrap();
    assert_eq!(layout[0].indexes.len(), 2);
    assert_eq!(layout[1].indexes.len(), 1);
    assert_eq!(layout[2].indexes.len(), 0);

    // Rows: 1 (2,east) 2 (NULL,east) 3 (5,NULL) 4 (9,west) 5 (2,west) 6 (NULL,NULL),
    // then 7 (8,west) 8 (NULL,east), then 9 (7,west) 10 (1,NULL).
    let expr = Expr::parse("score >= 5 AND city = 'west'").unwrap();
    let indexed = view.query(&expr, Mode::Auto).unwrap();
    let scan = view.query(&expr, Mode::Scan).unwrap();
    assert_eq!(indexed.ids, vec![4, 7, 9]);
    assert_eq!(indexed.ids, scan.ids);
    assert_eq!(indexed.counts, scan.counts);
    // Segment 1 reads both indexes; segment 2 its single index; segment 3 scans.
    assert_eq!(indexed.metrics.index_reads, 3);
    assert!(indexed.metrics.row_evaluations > 0);
    assert!(view.query(&expr, Mode::RequireIndex).is_err());
}

#[test]
fn interrupted_multi_index_append_keeps_old_snapshot_and_no_half_segment() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = fixture(&path, Some("score"));

    // Interrupt exactly between the two index artifacts: the first (score)
    // index for the unpublished segment is already on disk, the second (city)
    // one is not, and no manifest has been published.
    let objects = path.join("objects");
    let seen = std::cell::Cell::new(0);
    let hook = |point: Checkpoint| {
        if point != Checkpoint::BeforeIndex {
            return Ok(());
        }
        let count = seen.get() + 1;
        seen.set(count);
        if count == 2 {
            let names: Vec<String> = fs::read_dir(&objects)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                names.iter().any(|name| name.starts_with("index-")
                    && name.contains("-00000000000000000002-00000000000000000002-00.v1")),
                "first index artifact should exist: {names:?}"
            );
            assert!(
                !names.iter().any(|name| name.starts_with("index-")
                    && name.contains("-00000000000000000002-00000000000000000002-01.v1")),
                "second index artifact must not exist yet: {names:?}"
            );
            return Err(Error::Interrupted(Checkpoint::BeforeIndex));
        }
        Ok(())
    };
    let failure = db.append(rows(), &["score", "city"], Fault::Hook(&hook));
    assert!(matches!(
        failure,
        Err(Error::Interrupted(Checkpoint::BeforeIndex))
    ));
    assert_eq!(seen.get(), 2);

    // The in-process snapshot still shows only generation 1 and one index.
    let view = db.snapshot().unwrap();
    assert_eq!(view.generation(), 1);
    assert_eq!(view.layout().unwrap()[0].indexes.len(), 1);
    drop(view);

    // Reopening sees only the last published snapshot; the half-written
    // segment never appears, and a clean retry publishes it at its row range.
    drop(db);
    let db = Engine::open(&path).unwrap();
    let view = db.snapshot().unwrap();
    assert_eq!(view.generation(), 1);
    assert_eq!(view.next_row(), 7);
    assert_eq!(view.verify().unwrap().indexes, 1);
    let appended = db.append(rows(), &["score", "city"], Fault::None).unwrap();
    assert_eq!(appended.first_row, 7);
    let view = db.snapshot().unwrap();
    assert_eq!(view.generation(), 3);
    assert_eq!(view.verify().unwrap().indexes, 3);
    // Segment 1 predates the city index, so Auto falls back to a scan there
    // while still using both bitmaps on the new segment.
    let expr = Expr::parse("score >= 5 AND city = 'west'").unwrap();
    assert_eq!(
        view.query(&expr, Mode::Auto).unwrap().ids,
        view.query(&expr, Mode::Scan).unwrap().ids
    );
}

#[test]
fn multi_index_rewrite_and_dictionary_survive_reopen() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = Engine::create(&path, schema()).unwrap();
    db.append(rows(), &["score", "city"], Fault::None).unwrap();
    db.delete(&[1, 6], Fault::None).unwrap();
    drop(db);
    let db = Engine::open(&path).unwrap();
    let view = db.snapshot().unwrap();
    assert_eq!(view.verify().unwrap().indexes, 2);
    db.rewrite(1, Fault::None).unwrap();
    let view = db.snapshot().unwrap();
    assert_eq!(view.verify().unwrap().indexes, 2);
    let expr = Expr::parse("score >= 5 AND city = 'west'").unwrap();
    assert_eq!(view.query(&expr, Mode::RequireIndex).unwrap().ids, vec![4]);
    assert_eq!(
        view.query(&expr, Mode::Scan).unwrap().ids,
        view.query(&expr, Mode::Auto).unwrap().ids
    );
}
