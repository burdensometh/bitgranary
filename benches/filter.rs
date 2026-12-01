use bitgranary::{Column, Engine, Expr, Fault, Kind, Mode, Schema, Value};
use std::fs;
use std::hint::black_box;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ROWS: i32 = 24_576;
const ITERATIONS: usize = 15;

fn median(
    view: &bitgranary::Snapshot,
    expr: &Expr,
    mode: Mode,
) -> (Duration, bitgranary::QueryResult) {
    let result = view.query(expr, mode).unwrap();
    let mut runs = Vec::with_capacity(ITERATIONS);
    for _ in 0..ITERATIONS {
        let start = Instant::now();
        black_box(view.query(black_box(expr), mode).unwrap());
        runs.push(start.elapsed());
    }
    runs.sort_unstable();
    (runs[ITERATIONS / 2], result)
}

fn main() {
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("bitgranary-bench-{}-{id}", std::process::id()));
    let schema = Schema::new(vec![Column::new("bucket", Kind::Integer, true).unwrap()]).unwrap();
    let db = Engine::create(&root, schema).unwrap();
    for offset in 0..3 {
        let batch = (0..ROWS)
            .map(|row| {
                vec![if row % 157 == 0 {
                    Value::Null
                } else {
                    ((row * 7 + offset) % 41).into()
                }]
            })
            .collect();
        db.append(batch, Some("bucket"), Fault::None).unwrap();
    }
    db.delete(&[1, 2, 3, 4_096, 24_576], Fault::None).unwrap();
    let view = db.snapshot().unwrap();
    let expr =
        Expr::parse("bucket = 3 OR (bucket >= 8 AND bucket <= 13 AND NOT (bucket = 10))").unwrap();
    let (indexed_time, indexed) = median(&view, &expr, Mode::RequireIndex);
    let (scan_time, scan) = median(&view, &expr, Mode::Scan);
    assert_eq!(indexed.ids, scan.ids);
    assert_eq!(indexed.counts, scan.counts);
    let stats = db.cache_stats();
    println!(
        "rows={} matched={} unknown={} iterations={ITERATIONS} cache_hits={} cache_evictions={}",
        ROWS * 3,
        indexed.ids.len(),
        indexed.counts.unknown,
        stats.hits,
        stats.evictions,
    );
    for (name, duration, result) in [
        ("indexed", indexed_time, indexed),
        ("scan", scan_time, scan),
    ] {
        println!(
            "{name} median_us={} row_evaluations={} index_blocks={} index_bytes={} cache_hits={} dictionary_entries={} ids_enumerated={}",
            duration.as_micros(),
            result.metrics.row_evaluations,
            result.metrics.index_blocks_decoded,
            result.metrics.index_bytes,
            result.metrics.segment_cache_hits
                + result.metrics.live_cache_hits
                + result.metrics.index_cache_hits,
            result.metrics.dictionary_entries_examined,
            result.metrics.result_ids_enumerated,
        );
    }
    drop(view);
    drop(db);
    fs::remove_dir_all(root).unwrap();
}
