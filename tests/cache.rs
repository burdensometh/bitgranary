use bitgranary::cache::CacheConfig;
use bitgranary::{Column, Engine, Expr, Fault, Kind, Mode, Schema, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        loop {
            let path = std::env::temp_dir().join(format!(
                "bitgranary-cache-test-{}-{}",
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

fn fixture(path: PathBuf, cache: CacheConfig) -> Engine {
    let db = Engine::create_with_cache(path, schema(), cache).unwrap();
    db.append(rows(), Some("score"), Fault::None).unwrap();
    db
}

#[test]
fn repeated_queries_reuse_loaded_index_without_rereading() {
    let tmp = Temp::new();
    let db = fixture(tmp.db(), CacheConfig::default());
    let view = db.snapshot().unwrap();
    let expr = Expr::parse("score >= 5").unwrap();

    let first = view.query(&expr, Mode::RequireIndex).unwrap();
    assert!(first.metrics.index_bytes > 0);
    assert!(first.metrics.index_blocks_decoded > 0);
    assert_eq!(first.metrics.index_cache_hits, 0);

    let second = view.query(&expr, Mode::RequireIndex).unwrap();
    assert_eq!(second.ids, first.ids);
    assert_eq!(second.counts, first.counts);
    // The whole artifact set was served from the shared cache.
    assert_eq!(second.metrics.index_cache_hits, 1);
    assert_eq!(second.metrics.segment_cache_hits, 1);
    assert_eq!(second.metrics.live_cache_hits, 1);
    assert_eq!(second.metrics.index_bytes, 0);
    assert_eq!(second.metrics.data_bytes, 0);
    assert_eq!(second.metrics.live_bytes, 0);
    assert_eq!(second.metrics.index_blocks_decoded, 0);

    // A second snapshot shares the same cache as the first.
    let other = db.snapshot().unwrap();
    let third = other.query(&expr, Mode::Auto).unwrap();
    assert_eq!(third.ids, first.ids);
    assert_eq!(third.metrics.index_cache_hits, 1);
}

#[test]
fn cursor_pages_share_cached_artifacts_across_pages() {
    let tmp = Temp::new();
    let db = fixture(tmp.db(), CacheConfig::default());
    let expr = Expr::parse("score >= 2").unwrap();
    let mut cursor = db
        .snapshot()
        .unwrap()
        .cursor(expr, Mode::RequireIndex)
        .unwrap();
    let first = cursor.next_page(2).unwrap();
    assert_eq!(first.metrics.index_cache_hits, 0);
    let second = cursor.next_page(2).unwrap();
    assert!(second.metrics.index_cache_hits >= 1);
    assert_eq!(second.metrics.index_bytes, 0);
    assert_eq!(first.ids, vec![1, 3]);
    assert_eq!(second.ids, vec![4, 5]);
}

#[test]
fn eviction_keeps_live_readers_correct() {
    let tmp = Temp::new();
    // Room for a couple of small artifacts: reading all three evicts an earlier one.
    let db = fixture(tmp.db(), CacheConfig::new(150));
    let expr = Expr::parse("score >= 2").unwrap();
    let mut cursor = db
        .snapshot()
        .unwrap()
        .cursor(expr, Mode::RequireIndex)
        .unwrap();
    let first = cursor.next_page(1).unwrap();
    assert_eq!(first.ids, vec![1]);
    let after_first = db.cache_stats();
    assert!(after_first.evictions >= 1);
    assert!(after_first.used_bytes <= 150);
    // Chunked reading across evictions still yields every matching row exactly once.
    let mut ids = first.ids.clone();
    loop {
        let page = cursor.next_page(2).unwrap();
        let done = page.next.is_none();
        ids.extend(page.ids);
        if done {
            break;
        }
    }
    assert_eq!(ids, vec![1, 3, 4, 5]);
}

#[test]
fn capacity_is_configurable_and_bounds_resident_bytes() {
    let tmp = Temp::new();
    let db = fixture(tmp.db(), CacheConfig::default());
    let expr = Expr::parse("score >= 0").unwrap();
    db.snapshot().unwrap().query(&expr, Mode::Auto).unwrap();
    let used = db.cache_stats().used_bytes;
    assert!(used > 0);

    // Shrink below current usage: everything larger than the new cap is evicted.
    db.set_cache_capacity(1);
    let stats = db.cache_stats();
    assert_eq!(stats.capacity_bytes, 1);
    assert_eq!(stats.used_bytes, 0);
    assert_eq!(db.cache_capacity(), 1);

    // Queries stay correct with the cache effectively disabled.
    let result = db.snapshot().unwrap().query(&expr, Mode::Auto).unwrap();
    assert_eq!(result.ids, vec![1, 3, 4, 5]);
    assert_eq!(db.cache_stats().used_bytes, 0);
    assert!(db.cache_stats().misses > 0);
}

#[test]
fn distinct_generations_keep_their_own_index_and_liveness() {
    let tmp = Temp::new();
    let db = fixture(tmp.db(), CacheConfig::default());
    let old = db.snapshot().unwrap();
    let expr = Expr::parse("score >= 2").unwrap();
    // Warm the cache against generation 1.
    assert_eq!(
        old.query(&expr, Mode::RequireIndex).unwrap().ids,
        [1, 3, 4, 5]
    );

    db.delete(&[3], Fault::None).unwrap();
    let after_delete = db.rewrite(1, Fault::None).unwrap();
    assert!(after_delete.generation > 1);

    // The pinned old view still sees its own index version and live rows.
    let old_again = old.query(&expr, Mode::RequireIndex).unwrap();
    assert_eq!(old_again.ids, vec![1, 3, 4, 5]);
    assert_eq!(old.generation(), 1);

    // The new view reads the rewritten index and the shrunken live mask.
    let new_view = db.snapshot().unwrap();
    assert_eq!(
        new_view.query(&expr, Mode::RequireIndex).unwrap().ids,
        vec![1, 4, 5]
    );
    assert_eq!(new_view.layout().unwrap()[0].live.cardinality, 5);

    // Switching the index column replaces the reference in the live view only.
    db.build_index(1, "city", Fault::None).unwrap();
    let reindexed = db.snapshot().unwrap();
    let city_expr = Expr::parse("city = 'west'").unwrap();
    assert_eq!(
        reindexed.query(&city_expr, Mode::RequireIndex).unwrap().ids,
        vec![4, 5]
    );
    // The pinned old view is unaffected by the column change.
    assert_eq!(
        old.query(&expr, Mode::RequireIndex).unwrap().ids,
        vec![1, 3, 4, 5]
    );
    assert_eq!(
        old.layout().unwrap()[0].index_column.as_deref(),
        Some("score")
    );
    assert_eq!(
        reindexed.layout().unwrap()[0].index_column.as_deref(),
        Some("city")
    );
}

#[test]
fn disabled_cache_still_answers_correctly() {
    let tmp = Temp::new();
    let db = fixture(tmp.db(), CacheConfig::disabled());
    let expr = Expr::parse("score >= 2").unwrap();
    let view = db.snapshot().unwrap();
    assert_eq!(
        view.query(&expr, Mode::RequireIndex).unwrap().ids,
        vec![1, 3, 4, 5]
    );
    assert_eq!(db.cache_stats().used_bytes, 0);
    assert_eq!(db.cache_stats().capacity_bytes, 0);
    // With no cache, repeated queries keep reading bytes.
    let again = view.query(&expr, Mode::RequireIndex).unwrap();
    assert!(again.metrics.index_bytes > 0);
}

#[test]
fn dropping_one_cursor_leaves_another_paging_correctly() {
    let tmp = Temp::new();
    let db = fixture(tmp.db(), CacheConfig::default());
    let expr = Expr::parse("score >= 2").unwrap();
    let view = db.snapshot().unwrap();
    let mut left = view.cursor(expr.clone(), Mode::RequireIndex).unwrap();
    let mut right = view.cursor(expr, Mode::RequireIndex).unwrap();
    assert_eq!(left.next_page(1).unwrap().ids, vec![1]);
    // Drop the first cursor after it warmed the shared artifacts.
    drop(left);
    // The surviving cursor still pages through every row exactly once.
    let mut ids = Vec::new();
    loop {
        let page = right.next_page(2).unwrap();
        let done = page.next.is_none();
        ids.extend(page.ids);
        if done {
            break;
        }
    }
    assert_eq!(ids, vec![1, 3, 4, 5]);
}

#[test]
fn cache_is_shared_across_cloned_handles_and_threads() {
    let tmp = Temp::new();
    let db = fixture(tmp.db(), CacheConfig::default());
    let expr = Expr::parse("score >= 2").unwrap();
    let base = db.snapshot().unwrap();
    // Warm the cache once, then read concurrently from cloned views.
    base.query(&expr, Mode::RequireIndex).unwrap();

    let handles: Vec<_> = (0..4)
        .map(|_| {
            let view = base.clone();
            let expr = expr.clone();
            std::thread::spawn(move || {
                let result = view.query(&expr, Mode::RequireIndex).unwrap();
                (result.ids, result.metrics.index_cache_hits)
            })
        })
        .collect();
    for handle in handles {
        let (ids, hits) = handle.join().unwrap();
        assert_eq!(ids, vec![1, 3, 4, 5]);
        assert_eq!(hits, 1);
    }
    // Four lookups hit the one shared index artifact.
    assert!(db.cache_stats().hits >= 4);
}

#[test]
fn resumed_cursor_reads_its_generation_after_writes() {
    let tmp = Temp::new();
    let db = fixture(tmp.db(), CacheConfig::default());
    let expr = Expr::parse("score >= 2").unwrap();
    let page = db
        .snapshot()
        .unwrap()
        .page(&expr, Mode::RequireIndex, 0, 1)
        .unwrap();
    let token = page.next.unwrap();
    // Change the live view and index version; the old generation stays readable.
    db.delete(&[4], Fault::None).unwrap();
    db.rewrite(1, Fault::None).unwrap();
    let mut resumed = db.resume(token, expr.clone(), Mode::RequireIndex).unwrap();
    let mut ids = page.ids;
    loop {
        let page = resumed.next_page(2).unwrap();
        let done = page.next.is_none();
        ids.extend(page.ids);
        if done {
            break;
        }
    }
    assert_eq!(ids, vec![1, 3, 4, 5]);
    // The current view reflects the delete.
    assert_eq!(
        db.snapshot()
            .unwrap()
            .query(&expr, Mode::RequireIndex)
            .unwrap()
            .ids,
        vec![1, 3, 5]
    );
}
