# BitGranary

BitGranary is an embedded Rust database for exact filtering of immutable column segments. Each segment contains signed 32-bit integers, dictionary-encoded UTF-8 text and NULLs. A segment can carry one v1 bitmap index. Queries can combine indexed and unindexed terms, while a full row scan provides a second execution path over the same snapshot.

## Run on Linux

Rust and Cargo 1.90 or later, a C linker, and a local filesystem with directory synchronization and advisory file locks suffice. The crate has no third-party dependencies.

~~~sh
cargo build --offline --locked
cargo test --offline --locked --all-targets
bash scripts/demo.sh
cargo bench --offline --locked --bench filter
~~~

~~~sh
bin=target/debug/bitgranary
db=$(mktemp -d)/demo
"$bin" "$db" init 'score:int?' 'city:enum?=east,west'
"$bin" "$db" append fixtures/demo.tsv --index score
"$bin" "$db" explain "score >= 8 AND city = 'west'"
"$bin" "$db" query "score >= 8 AND city = 'west'"
"$bin" "$db" classify "score >= 8 AND city = 'west'" --mode scan
"$bin" "$db" cursor "score >= 8" 2
"$bin" "$db" delete 2,4
"$bin" "$db" rewrite 1
"$bin" "$db" layout
"$bin" "$db" posting 1 8
"$bin" "$db" dictionary 1 city
"$bin" "$db" verify
"$bin" "$db" sweep-plan --keep 2
"$bin" "$db" sweep --keep 2
"$bin" "$db" export 1 "$(dirname "$db")/snapshot"
~~~

TSV input is headerless and follows schema order. `append -` reads standard input. An unescaped `\\N` is NULL. Text supports escaped tab, line feed, carriage return and backslash. Column identifiers are ASCII and case-sensitive. SQL keywords are case-insensitive. Text literals use single quotes, with doubled quotes for a literal quote. Text comparison uses Rust's UTF-8 string order. Predicates support `= != <> < <= > >=`, inclusive `BETWEEN`, `IS [NOT] NULL`, parentheses and `NOT`, `AND`, `OR` in decreasing precedence.

Only TRUE rows enter a `query` result. `classify` prints the sorted row IDs in all three truth groups. Deleted rows are excluded from all groups. In `auto` mode an indexed leaf can use postings alongside other leaves that scan. `scan` evaluates the whole expression per live row. `index` requires every leaf in each segment to have index coverage. Execution metrics count actual artifact bytes loaded, containers decoded, dictionary entries examined, live row evaluations and result IDs produced. `posting` reports physical and live cardinalities for a single index value and shows the width and encoding of each occupied block.

## Generations and read views

A writer synchronizes new immutable artifacts and a manifest before replacing `CURRENT`. One process at a time owns a database directory. Within that process, cloned `Engine` handles share one writer and can serve independent `Snapshot` leases. A snapshot refers to one manifest throughout its lifetime. A row ID is assigned at append and never changes when postings are rewritten. `delete` operates on one segment per call. Duplicate positive IDs in that segment are harmless and an already-dead row produces no new generation.

Use `--generation <n>` on read commands to read a retained generation. A CLI cursor continuation has the form `v1:<generation>:<last-row>`. Use the same expression and pass the received token with `--from`. In-process cursors hold their snapshot open. A serialized token identifies a position in a retained generation. `sweep --keep <n>` preserves the latest generation, the requested recent history and active in-process leases.

The public library entry points are `Engine::create`, `Engine::open`, `append`, `ingest`, `build_index`, `delete`, `rewrite`, `sweep` and `export`. Read via `snapshot` or `snapshot_at`, then use `query`, `classify`, `explain`, `row`, `cursor`, `verify` or layout inspection. `Engine::resume` reloads a retained cursor position.

## Exporting a generation

`export <generation> <directory>` copies one readable retained generation into a new, independent database directory that another process can open with the normal entry points. The exported manifest is the source generation's own, so it keeps that generation's logical row numbering, live bitmap, column data, index results and next available row ID. The selected artifacts are leased for the whole export, so appends, deletes and sweeps in the source engine do not change what the target contains. Only artifacts reachable from the chosen manifest are copied; nothing from a newer generation leaks in.

The target is openable only once its `CURRENT` head is published last. A process exit before publication leaves a partial directory that reports `No such file or directory` when opened; running the same export again resumes it, completing any missing files and leaving existing identical copies in place, then publishes. An existing target that is not this export's own partial output is never overwritten: a completed database and any unrelated non-empty directory are both refused. Publication checkpoints `after-artifacts`, `before-publish` and `after-publish` apply to export.


## Controlled interruption

Write commands accept `--interrupt` to return 75 or `--stop` for a controlled process exit 86. Publication checkpoints are `before-index` where applicable, `after-artifacts`, `before-publish` and `after-publish`. A process exit before publication leaves the previous generation visible. A process exit after publication leaves the new generation visible. Sweep offers `before-sweep` and `during-sweep`; repeating sweep handles leftover unreferenced files.

See [the v1 format](docs/v1-format.md) for layouts and publication boundaries.
