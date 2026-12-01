use bitgranary::bitmap::{BLOCK_BITS, Encoding};
use bitgranary::catalog::Checkpoint;
use bitgranary::{Column, Engine, Error, Expr, Fault, Kind, Mode, Schema, Snapshot, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        loop {
            let path = std::env::temp_dir().join(format!(
                "bitgranary-migrate-{}-{}",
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
    Schema::new(vec![Column::new("score", Kind::Integer, true).unwrap()]).unwrap()
}

/// Segment one is a long contiguous range that crosses two block boundaries, with
/// sentinel values at both ends and NULLs before and after the range.
fn first_segment_rows(count: u32) -> Vec<Vec<Value>> {
    (0..count)
        .map(|position| {
            let value = if (100..count - 10).contains(&position) {
                Value::Integer(7)
            } else if position == 0 || position == count - 1 {
                Value::Integer(9)
            } else {
                Value::Null
            };
            vec![value]
        })
        .collect()
}

fn ids(view: &Snapshot, text: &str) -> Vec<u64> {
    view.query(&Expr::parse(text).unwrap(), Mode::Auto)
        .unwrap()
        .ids
}

fn prepared_db(path: &Path) -> Engine {
    let db = Engine::create(path, schema()).unwrap();
    db.append(first_segment_rows(2_500), Some("score"), Fault::None)
        .unwrap();
    // A second, deliberately un-migrated segment whose postings are dense.
    db.append(
        (0..1_500).map(|_| vec![Value::Integer(5)]).collect(),
        Some("score"),
        Fault::None,
    )
    .unwrap();
    // A third, un-migrated segment whose postings are sparse: one in fifty rows
    // carries the value 1, so each block has only a handful of bits set.
    db.append(
        (0..300)
            .map(|position| {
                if position % 50 == 0 {
                    vec![Value::Integer(1)]
                } else {
                    vec![Value::Null]
                }
            })
            .collect(),
        Some("score"),
        Fault::None,
    )
    .unwrap();
    // Positions 700..=710 of the first segment become holes inside the run.
    let holes: Vec<u64> = (701..=711).collect();
    assert_eq!(db.delete(&holes, Fault::None).unwrap().removed, 11);
    db
}

#[test]
fn rewrite_migrates_one_segment_and_keeps_layouts_mixed() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = prepared_db(&path);
    let before = db.snapshot().unwrap();
    let before_seven = ids(&before, "score = 7");
    let before_null = ids(&before, "score IS NULL");
    let before_five = ids(&before, "score = 5");
    let before_verify = before.verify().unwrap();
    let legacy_layout = before.layout().unwrap();
    assert_eq!(legacy_layout[0].index.unwrap().run_blocks, 0);
    assert_eq!(legacy_layout[1].index.unwrap().run_blocks, 0);

    let report = db.rewrite(1, Fault::None).unwrap();
    assert!(report.layout.run_blocks > 0);

    let after = db.snapshot().unwrap();
    let migrated = after.layout().unwrap();
    assert!(migrated[0].index.unwrap().run_blocks > 0);
    assert_eq!(migrated[1].index.unwrap().run_blocks, 0);
    assert!(migrated[1].index.unwrap().blocks() > 0);
    assert_eq!(migrated[0].physical_rows, legacy_layout[0].physical_rows);

    // Every logical position and NULL keeps its meaning across the migration.
    assert_eq!(ids(&after, "score = 7"), before_seven);
    assert_eq!(ids(&after, "score IS NULL"), before_null);
    assert_eq!(ids(&after, "score = 5"), before_five);
    assert!(
        !ids(&after, "score = 7")
            .iter()
            .any(|id| (701..=711).contains(id))
    );
    for text in [
        "score = 7",
        "score IS NULL",
        "score = 9",
        "score != 7",
        "score BETWEEN 7 AND 9",
    ] {
        let expr = Expr::parse(text).unwrap();
        let indexed = after.query(&expr, Mode::RequireIndex).unwrap();
        let scan = after.query(&expr, Mode::Scan).unwrap();
        assert_eq!(indexed.ids, scan.ids, "{text}");
        assert_eq!(indexed.counts, scan.counts, "{text}");
    }
    let verified = after.verify().unwrap();
    assert_eq!(verified.live_rows, before_verify.live_rows);
    let layout_blocks: u64 = migrated
        .iter()
        .map(|entry| entry.index.unwrap().blocks())
        .sum();
    assert_eq!(verified.index_blocks, layout_blocks);

    // The migrated posting spans three blocks; the last one is a partial tail.
    let posting = after.posting_layout(1, &Value::Integer(7)).unwrap();
    assert_eq!(posting.physical_bits, posting.visible_bits);
    assert_eq!(posting.physical_bits, before_seven.len() as u64);
    assert_eq!(posting.blocks.len(), 3);
    assert!(
        posting
            .blocks
            .iter()
            .all(|block| block.encoding == Encoding::Run)
    );
    let tail = posting.blocks.last().unwrap();
    assert_eq!(tail.block, 2);
    assert_eq!(tail.valid_positions, 2_500 - 2 * BLOCK_BITS);
    // Values 7 stop ten rows before the segment end, so those padding positions stay
    // clear and cannot be confused with logical rows.
    assert_eq!(tail.cardinality, (2_490 - 2 * BLOCK_BITS) as u16);
    assert!(
        tail.first_position + u32::from(tail.cardinality)
            < tail.first_position + tail.valid_positions
    );

    drop(before);
    drop(after);
    drop(db);

    // A cold start reads the mixed directory: one run-encoded index, one v1 one.
    let db = Engine::open(&path).unwrap();
    let view = db.snapshot().unwrap();
    let cold = view.layout().unwrap();
    assert!(cold[0].index.unwrap().run_blocks > 0);
    assert_eq!(cold[1].index.unwrap().run_blocks, 0);
    assert_eq!(ids(&view, "score = 7"), before_seven);
    assert_eq!(ids(&view, "score IS NULL"), before_null);
    assert_eq!(ids(&view, "score = 5"), before_five);
    assert!(view.row(701).unwrap().is_none());
    assert_eq!(view.verify().unwrap().live_rows, before_verify.live_rows);
}

#[test]
fn migration_interrupted_before_publish_keeps_old_layout_and_deletions() {
    let tmp = Temp::new();
    let path = tmp.db();
    let db = prepared_db(&path);
    let before = db.snapshot().unwrap();
    let old_generation = before.generation();
    let old_index_generation = before.layout().unwrap()[0].index_generation.unwrap();
    let before_seven = ids(&before, "score = 7");
    let before_verify = before.verify().unwrap();
    drop(before);

    for point in [Checkpoint::BeforeIndex, Checkpoint::BeforePublish] {
        let failure = db.rewrite(1, Fault::Interrupt(point));
        assert!(matches!(failure, Err(Error::Interrupted(found)) if found == point));
        let view = db.snapshot().unwrap();
        assert_eq!(view.generation(), old_generation);
        assert_eq!(
            view.layout().unwrap()[0].index_generation,
            Some(old_index_generation)
        );
        assert_eq!(view.layout().unwrap()[0].index.unwrap().run_blocks, 0);
        assert_eq!(ids(&view, "score = 7"), before_seven);
        assert!(view.row(701).unwrap().is_none());
        assert_eq!(view.verify().unwrap().live_rows, before_verify.live_rows);
    }

    // The interruption leaves no half-published generation, even after a cold start.
    drop(db);
    let db = Engine::open(&path).unwrap();
    let view = db.snapshot().unwrap();
    assert_eq!(view.generation(), old_generation);
    assert_eq!(view.layout().unwrap()[0].index.unwrap().run_blocks, 0);
    assert_eq!(ids(&view, "score = 7"), before_seven);
    assert!(view.row(701).unwrap().is_none());
    drop(view);

    // Only the retry exposes the new layout, and the deletions stay applied.
    let report = db.rewrite(1, Fault::None).unwrap();
    assert!(report.generation > old_generation);
    assert!(report.layout.run_blocks > 0);
    let view = db.snapshot().unwrap();
    assert_eq!(
        view.layout().unwrap()[0].index.unwrap().run_blocks > 0,
        true
    );
    assert_eq!(ids(&view, "score = 7"), before_seven);
    assert!(view.row(701).unwrap().is_none());
    assert_eq!(view.verify().unwrap().live_rows, before_verify.live_rows);

    // Retrying again is idempotent for query results and remains run-encoded.
    let report = db.rewrite(1, Fault::None).unwrap();
    assert!(report.layout.run_blocks > 0);
    assert_eq!(ids(&db.snapshot().unwrap(), "score = 7"), before_seven);
}

#[test]
fn retained_generation_keeps_old_layout_after_migration_and_sweep() {
    let tmp = Temp::new();
    let db = prepared_db(&tmp.db());
    let old = db.snapshot().unwrap();
    let old_generation = old.generation();
    let old_seven = ids(&old, "score = 7");
    let old_blocks = old.layout().unwrap()[0].index.unwrap();
    assert_eq!(old_blocks.run_blocks, 0);

    db.rewrite(1, Fault::None).unwrap();

    // The retained lease and the on-disk generation both keep the pre-migration bytes.
    assert_eq!(old.layout().unwrap()[0].index.unwrap().run_blocks, 0);
    let retained = db.snapshot_at(old_generation).unwrap();
    assert_eq!(retained.layout().unwrap()[0].index.unwrap().run_blocks, 0);
    assert_eq!(ids(&retained, "score = 7"), old_seven);
    assert!(retained.verify().is_ok());
    assert!(
        db.snapshot().unwrap().layout().unwrap()[0]
            .index
            .unwrap()
            .run_blocks
            > 0
    );

    drop(retained);
    drop(old);
    let swept = db.sweep(1, Fault::None).unwrap();
    assert!(swept.artifacts_removed >= 1);
    let live = db.snapshot().unwrap();
    assert!(live.layout().unwrap()[0].index.unwrap().run_blocks > 0);
    assert_eq!(ids(&live, "score = 7"), old_seven);
    assert!(live.verify().is_ok());
    assert!(matches!(
        db.snapshot_at(old_generation),
        Err(Error::MissingGeneration(_))
    ));
}

#[test]
fn rewrite_can_migrate_segments_one_at_a_time() {
    let tmp = Temp::new();
    let db = prepared_db(&tmp.db());
    let before = ids(&db.snapshot().unwrap(), "score = 5");
    let before_small = ids(&db.snapshot().unwrap(), "score = 1");

    db.rewrite(2, Fault::None).unwrap();
    let layouts = db.snapshot().unwrap().layout().unwrap();
    assert_eq!(layouts[0].index.unwrap().run_blocks, 0);
    assert!(layouts[1].index.unwrap().run_blocks > 0);
    assert_eq!(layouts[2].index.unwrap().run_blocks, 0);
    assert!(layouts[2].index.unwrap().sparse_blocks > 0);

    db.rewrite(1, Fault::None).unwrap();
    let layouts = db.snapshot().unwrap().layout().unwrap();
    assert!(layouts[0].index.unwrap().run_blocks > 0);
    assert!(layouts[1].index.unwrap().run_blocks > 0);
    assert!(layouts[2].index.unwrap().sparse_blocks > 0);
    assert_eq!(ids(&db.snapshot().unwrap(), "score = 5"), before);
    assert_eq!(ids(&db.snapshot().unwrap(), "score = 1"), before_small);
    assert!(db.snapshot().unwrap().verify().is_ok());
}
