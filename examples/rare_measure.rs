//! Ad-hoc measurement for rare same-column equality combinations.
//!
//! Builds a fixed workload where each indexed value's posting occupies only a
//! couple of 1,024-position blocks, then runs boolean combinations of equality
//! predicates and reports how many index containers the engine actually
//! decodes versus a fully materialized (frozen baseline) read.
use bitgranary::{Column, Engine, Expr, Fault, Kind, Mode, Schema, Value};
use std::fs;

const ROWS: i32 = 32_768; // 32 blocks of 1,024 per segment
const BLOCK: i32 = 1_024;
// Each whole 1,024-row block shares one value, so a value's posting occupies
// exactly one (dense) block. Values repeat across a few blocks at most; the
// queried rare values therefore live in only a handful of containers.
const RARE: [i32; 3] = [7, 11, 42];

fn main() {
    let root = std::env::temp_dir().join(format!(
        "bitgranary-rare-{}-{}",
        std::process::id(),
        std::line!()
    ));
    let schema = Schema::new(vec![Column::new("bucket", Kind::Integer, true).unwrap()]).unwrap();
    let db = Engine::create(&root, schema).unwrap();

    // block 0 -> value 7, block 1 -> value 11, block 2 -> value 42, every
    // later block cycles through common values (>=100) that queries never name.
    let rows: Vec<Vec<Value>> = (0..ROWS)
        .map(|row| {
            let block = row / BLOCK;
            let value = match block {
                0 => RARE[0],
                1 => RARE[1],
                2 => RARE[2],
                _ => 100 + (block % 25),
            };
            vec![value.into()]
        })
        .collect();
    db.append(rows, Some("bucket"), Fault::None).unwrap();
    db.delete(
        &[
            3,
            u64::try_from(BLOCK + 5).unwrap(),
            u64::try_from(20 * BLOCK + 7).unwrap(),
        ],
        Fault::None,
    )
    .unwrap();

    let view = db.snapshot().unwrap();

    let cases = [
        "bucket = 7",
        "bucket = 7 OR bucket = 11",
        "bucket = 7 OR bucket = 11 OR bucket = 42",
        "bucket = 7 AND bucket = 11",
        "NOT (bucket = 7)",
        "bucket = 7 OR bucket >= 500",
        "bucket IS NULL OR bucket = 7",
        "bucket = 999999",
    ];

    println!("rows={} blocks={}", ROWS, ROWS / BLOCK);
    for raw in cases {
        let expr = Expr::parse(raw).unwrap();
        let indexed = view.query(&expr, Mode::RequireIndex).unwrap();
        let scan = view.query(&expr, Mode::Scan).unwrap();
        assert_eq!(indexed.ids, scan.ids, "id mismatch on {raw}");
        assert_eq!(indexed.counts, scan.counts, "count mismatch on {raw}");
        println!(
            "{raw:<40} blocks={:<5} reads={} matches={} unknown={} ids_ok",
            indexed.metrics.index_blocks_decoded,
            indexed.metrics.index_reads,
            indexed.counts.matched,
            indexed.counts.unknown,
        );
    }

    drop(view);
    drop(db);
    fs::remove_dir_all(root).unwrap();
}
