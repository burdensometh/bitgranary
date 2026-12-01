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
fn detached_rewrite_keeps_visible_generation_and_lets_foreground_commit() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), Some("score"));
    let pending = db.rewrite_detached(1, Fault::None).unwrap();
    let pending_generation = pending.generation();
    // The artifact exists, but nothing is published until the rewrite resolves.
    assert_eq!(pending.segment(), 1);
    assert_eq!(db.snapshot().unwrap().generation(), 1);
    assert_eq!(
        db.snapshot().unwrap().layout().unwrap()[0].index_generation,
        Some(1)
    );

    // An unrelated segment can append while the rewrite is still unpublished. The reservation
    // for the rewrite's artifact is already allocated, so the append lands on the next one.
    let appended = db
        .append(vec![vec![4.into(), "west".into()]], None, Fault::None)
        .unwrap();
    assert!(appended.generation > 1);

    let report = pending.publish(Fault::None).unwrap();
    assert_eq!(report.segment, 1);
    let view = db.snapshot().unwrap();
    assert_eq!(view.generation(), report.generation);
    assert!(report.generation > appended.generation);
    // Both the concurrent append and the rewritten index survive publication.
    let segments = view.layout().unwrap();
    assert_eq!(segments.len(), 2);
    assert_eq!(segments[1].segment, 2);
    assert_eq!(segments[0].index_generation, Some(pending_generation));
    assert_eq!(
        view.query(&Expr::parse("score >= 4").unwrap(), Mode::Scan)
            .unwrap()
            .ids,
        vec![3, 4, 7]
    );
}

#[test]
fn rewrite_must_not_revive_rows_deleted_while_it_was_building() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), Some("score"));
    let pending = db.rewrite_detached(1, Fault::None).unwrap();
    // Rows die after the posting was built but before it is published.
    db.delete(&[4, 6], Fault::None).unwrap();
    let report = pending.publish(Fault::None).unwrap();
    let view = db.snapshot().unwrap();
    assert_eq!(view.generation(), report.generation);
    // The index file still names the deleted rows physically, but liveness wins.
    assert_eq!(view.layout().unwrap()[0].live.cardinality, 4);
    assert_eq!(view.row(4).unwrap(), None);
    assert_eq!(view.row(6).unwrap(), None);
    assert_eq!(view.verify().unwrap().live_rows, 4);
    assert_eq!(
        view.query(&Expr::parse("score = 9").unwrap(), Mode::RequireIndex)
            .unwrap()
            .ids,
        Vec::<u64>::new()
    );
    assert_eq!(
        view.query(&Expr::parse("score = 2").unwrap(), Mode::RequireIndex)
            .unwrap()
            .ids,
        vec![1, 5]
    );
}

#[test]
fn conflicting_rewrite_can_be_abandoned_and_retried() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), Some("score"));
    // Start a rewrite of the score index, then move the segment's index onto another column.
    let stale = db.rewrite_detached(1, Fault::None).unwrap();
    db.build_index(1, "city", Fault::None).unwrap();
    assert!(stale.conflict().is_err());
    stale.abandon().unwrap();
    assert_eq!(
        db.snapshot().unwrap().layout().unwrap()[0]
            .index_column
            .as_deref(),
        Some("city")
    );
    assert!(db.snapshot().unwrap().verify().is_ok());
    // A rewrite refuses to clobber a different column, but an explicit rebuild is free to target
    // any column; a fresh rewrite against the current layout publishes cleanly.
    let pending = db.rewrite_detached(1, Fault::None).unwrap();
    assert!(pending.conflict().is_ok());
    let report = pending.publish(Fault::None).unwrap();
    assert_eq!(db.snapshot().unwrap().generation(), report.generation);
}

#[test]
fn abandoned_rewrite_removes_its_orphan_object_and_is_idempotent() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = fixture(&path, Some("score"));
    let pending = db.rewrite_detached(1, Fault::None).unwrap();
    let generation = pending.generation();
    let orphan = path
        .join("objects")
        .join(format!("index-00000000000000000001-{generation:020}-00.v1"));
    assert!(orphan.is_file());
    pending.abandon().unwrap();
    // The unpublished object is gone; only the originally published index remains.
    assert!(!orphan.is_file());
    let indexes = fs::read_dir(path.join("objects"))
        .unwrap()
        .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
        .filter(|name| name.starts_with("index-"))
        .count();
    assert_eq!(indexes, 1);
    assert!(db.snapshot().unwrap().generation() < generation);
    assert!(db.snapshot().unwrap().verify().is_ok());
}

#[test]
fn sweep_keeps_the_object_of_an_unpublished_rewrite() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = fixture(&path, Some("score"));
    let pending = db.rewrite_detached(1, Fault::None).unwrap();
    let generation = pending.generation();
    // A sweep of an unrelated history must not reclaim the pending index object.
    db.sweep(1, Fault::None).unwrap();
    assert!(
        path.join("objects")
            .join(format!("index-00000000000000000001-{generation:020}-00.v1"))
            .is_file()
    );
    // It still publishes after the sweep.
    pending.publish(Fault::None).unwrap();
    assert_eq!(
        db.snapshot().unwrap().layout().unwrap()[0].index_generation,
        Some(generation)
    );
}

#[test]
fn old_snapshot_reads_old_index_and_new_snapshot_keeps_later_appends() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), Some("score"));
    let old = db.snapshot().unwrap();
    let pending = db.rewrite_detached(1, Fault::None).unwrap();
    let pending_generation = pending.generation();
    db.append(
        vec![
            vec![Value::Null, "east".into()],
            vec![8.into(), "west".into()],
        ],
        Some("score"),
        Fault::None,
    )
    .unwrap();
    let report = pending.publish(Fault::None).unwrap();
    let new = db.snapshot().unwrap();
    assert_eq!(new.generation(), report.generation);

    // The old lease still reads the original index generation and its original rows.
    let expr = Expr::parse("score = 9").unwrap();
    assert_eq!(old.query(&expr, Mode::RequireIndex).unwrap().ids, vec![4]);
    assert_eq!(old.generation(), 1);
    assert_eq!(old.layout().unwrap()[0].index_generation, Some(1));
    assert_eq!(old.verify().unwrap().indexes, 1);
    // The published snapshot sees every concurrent append and the new index.
    assert_eq!(new.query(&expr, Mode::RequireIndex).unwrap().ids, vec![4]);
    assert_eq!(
        new.layout().unwrap()[0].index_generation,
        Some(pending_generation)
    );
    assert_eq!(
        new.query(&Expr::parse("score = 8").unwrap(), Mode::RequireIndex)
            .unwrap()
            .ids,
        vec![8]
    );
    assert_eq!(new.verify().unwrap().segments, 2);
    // Sweeping away the old generation does not disturb the pinned old lease until it is dropped.
    db.sweep(1, Fault::None).unwrap();
    assert_eq!(old.query(&expr, Mode::RequireIndex).unwrap().ids, vec![4]);
    assert_eq!(new.query(&expr, Mode::RequireIndex).unwrap().ids, vec![4]);
}

#[test]
fn detached_root_index_build_preserves_unrelated_appends() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), None);
    db.delete(&[1, 2], Fault::None).unwrap();
    let pending = db.build_index_detached(1, "city", Fault::None).unwrap();
    db.append(vec![vec![5.into(), "east".into()]], None, Fault::None)
        .unwrap();
    let report = pending.publish(Fault::None).unwrap();
    let view = db.snapshot().unwrap();
    assert_eq!(view.layout().unwrap().len(), 2);
    assert_eq!(view.layout().unwrap()[0].index.unwrap().cardinality, 4);
    assert_eq!(view.generation(), report.generation);
    // Segment 2 is unindexed, so `auto` mixes the rewritten index with a row scan.
    assert_eq!(
        view.query(&Expr::parse("city = 'east'").unwrap(), Mode::Auto)
            .unwrap()
            .ids,
        vec![7]
    );
    // The rewrite's own column is fully index-served inside segment 1.
    let plan = view
        .explain(&Expr::parse("city = 'east'").unwrap(), Mode::Auto)
        .unwrap();
    assert_eq!(
        plan[0].columns,
        vec![("city".to_owned(), bitgranary::predicate::Access::Bitmap)]
    );
}

#[test]
fn pending_rewrite_survives_reopen_and_publishes_across_processes() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = fixture(&path, Some("score"));
    let pending = db.rewrite_detached(1, Fault::None).unwrap();
    let generation = pending.generation();
    // Dropping the handle without publishing models a process exit: the durable journal keeps
    // the build and its object.
    drop(pending);
    drop(db);

    let db = Engine::open(&path).unwrap();
    let pending = db.pending_rewrites().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].generation, generation);
    assert_eq!(pending[0].segment, 1);
    assert_eq!(pending[0].column.as_deref(), Some("score"));

    // Foreground work commits while the build is merely adopted.
    let appended = db
        .append(vec![vec![3.into(), "west".into()]], None, Fault::None)
        .unwrap();
    assert!(appended.generation > generation);

    let report = db.publish_pending(generation, Fault::None).unwrap();
    let view = db.snapshot().unwrap();
    assert_eq!(view.generation(), report.generation);
    assert_eq!(view.layout().unwrap().len(), 2);
    assert_eq!(view.layout().unwrap()[0].index_generation, Some(generation));
    assert!(db.pending_rewrites().unwrap().is_empty());
    assert_eq!(
        db.snapshot()
            .unwrap()
            .query(&Expr::parse("score = 3").unwrap(), Mode::Scan)
            .unwrap()
            .ids,
        vec![7]
    );
}

#[test]
fn abandoned_pending_rewrite_clears_the_durable_journal() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = fixture(&path, Some("score"));
    let generation = db.rewrite_detached(1, Fault::None).unwrap().generation();
    db.abandon_pending(generation).unwrap();
    assert!(db.pending_rewrites().unwrap().is_empty());
    assert!(!path.join("PENDING").exists());
    // Reopening does not resurrect the abandoned build.
    drop(db);
    let db = Engine::open(path).unwrap();
    assert!(db.pending_rewrites().unwrap().is_empty());
}

#[test]
fn conflicting_publish_auto_abandons_and_survives_reopen() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = fixture(&path, Some("score"));
    let stale = db.rewrite_detached(1, Fault::None).unwrap();
    let generation = stale.generation();
    db.build_index(1, "city", Fault::None).unwrap();
    // Publishing the stale build fails and, because its column no longer matches, discards it.
    assert!(db.publish_pending(generation, Fault::None).is_err());
    assert!(db.pending_rewrites().unwrap().is_empty());
    drop(stale);

    // The durable journal was cleared with it; reopening must not resurrect the dead build.
    // The prior engine must release the directory lock before a new one opens it.
    drop(db);
    let db = Engine::open(path).unwrap();
    assert!(db.pending_rewrites().unwrap().is_empty());
    // Abandoning an already-resolved build is a harmless no-op.
    assert!(db.abandon_pending(generation).is_ok());
    assert_eq!(
        db.snapshot().unwrap().layout().unwrap()[0]
            .index_column
            .as_deref(),
        Some("city")
    );
    assert!(db.snapshot().unwrap().verify().is_ok());
}

#[test]
fn detached_rewrite_under_interrupt_stays_pending_and_publishes_later() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = fixture(&path, Some("score"));
    let pending = db.rewrite_detached(1, Fault::None).unwrap();
    let generation = pending.generation();
    // A crash while publishing leaves the build intact and the old generation visible.
    let result = pending.publish(Fault::Interrupt(Checkpoint::BeforePublish));
    assert!(matches!(
        result,
        Err(Error::Interrupted(Checkpoint::BeforePublish))
    ));
    assert_eq!(db.snapshot().unwrap().generation(), 1);
    // The reservation survives, so this engine can retry the publish. Its object was already
    // written under the reserved generation.
    assert_eq!(db.pending_rewrites().unwrap().len(), 1);
    let report = db.publish_pending(generation, Fault::None).unwrap();
    assert_eq!(db.snapshot().unwrap().generation(), report.generation);
    assert!(db.pending_rewrites().unwrap().is_empty());
}

#[test]
fn sweep_after_reopen_keeps_the_pending_object() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = fixture(&path, Some("score"));
    let generation = db.rewrite_detached(1, Fault::None).unwrap().generation();
    drop(db);

    let db = Engine::open(&path).unwrap();
    // The re-adopted build protects its object; a sweep of the older history must not reclaim it.
    db.sweep(1, Fault::None).unwrap();
    assert!(db.snapshot().unwrap().verify().is_ok());
    let report = db.publish_pending(generation, Fault::None).unwrap();
    assert_eq!(
        db.snapshot().unwrap().layout().unwrap()[0].index_generation,
        Some(report.generation)
    );
}

#[test]
fn interrupted_publish_after_visibility_clears_the_reservation() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = fixture(&path, Some("score"));
    let pending = db.rewrite_detached(1, Fault::None).unwrap();
    let generation = pending.generation();
    // The manifest becomes visible, then the hook fires. The build must not be left pending or
    // a later publish would write a second manifest that points at the same object.
    let result = pending.publish(Fault::Interrupt(Checkpoint::AfterPublish));
    assert!(matches!(
        result,
        Err(Error::Interrupted(Checkpoint::AfterPublish))
    ));
    {
        let view = db.snapshot().unwrap();
        assert_eq!(view.generation(), generation);
        assert_eq!(view.layout().unwrap()[0].index_generation, Some(generation));
    }
    assert!(db.pending_rewrites().unwrap().is_empty());
    drop(db);

    let db = Engine::open(path).unwrap();
    assert!(db.pending_rewrites().unwrap().is_empty());
    assert!(db.snapshot().unwrap().verify().is_ok());
}

#[test]
fn two_pending_builds_on_different_segments_publish_independently() {
    let tmp = Temp::new();
    let db = fixture(&tmp.db(), Some("score"));
    db.append(vec![vec![6.into(), "north".into()]], None, Fault::None)
        .unwrap();
    let first = db.rewrite_detached(1, Fault::None).unwrap();
    let first_generation = first.generation();
    let second_segment = db.build_index_detached(2, "city", Fault::None).unwrap();
    let second_generation = second_segment.generation();
    // A delete on segment 1 races only the first build.
    db.delete(&[1], Fault::None).unwrap();
    let first_report = first.publish(Fault::None).unwrap();
    let second_report = second_segment.publish(Fault::None).unwrap();
    assert!(second_report.generation > first_report.generation);
    let view = db.snapshot().unwrap();
    assert!(db.pending_rewrites().unwrap().is_empty());
    // Each build's object is named by its own reserved generation, regardless of publish order.
    assert_eq!(
        view.layout().unwrap()[0].index_generation,
        Some(first_generation)
    );
    assert_eq!(
        view.layout().unwrap()[1].index_generation,
        Some(second_generation)
    );
    assert_eq!(view.row(1).unwrap(), None);
    assert!(view.verify().is_ok());
}
