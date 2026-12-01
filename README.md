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
"$bin" "$db" rewrite 1 --detach        # build now, publish later
"$bin" "$db" pending                  # shows the pending build's generation
"$bin" "$db" append fixtures/demo.tsv  # foreground work commits while it is pending
"$bin" "$db" publish-index <generation-from-pending>
"$bin" "$db" layout
"$bin" "$db" posting 1 8
"$bin" "$db" dictionary 1 city
"$bin" "$db" verify
"$bin" "$db" sweep-plan --keep 2
"$bin" "$db" sweep --keep 2
~~~

TSV input is headerless and follows schema order. `append -` reads standard input. An unescaped `\\N` is NULL. Text supports escaped tab, line feed, carriage return and backslash. Column identifiers are ASCII and case-sensitive. SQL keywords are case-insensitive. Text literals use single quotes, with doubled quotes for a literal quote. Text comparison uses Rust's UTF-8 string order. Predicates support `= != <> < <= > >=`, inclusive `BETWEEN`, `IS [NOT] NULL`, parentheses and `NOT`, `AND`, `OR` in decreasing precedence.

Only TRUE rows enter a `query` result. `classify` prints the sorted row IDs in all three truth groups. Deleted rows are excluded from all groups. In `auto` mode an indexed leaf can use postings alongside other leaves that scan. `scan` evaluates the whole expression per live row. `index` requires every leaf in each segment to have index coverage. Execution metrics count actual artifact bytes loaded, containers decoded, dictionary entries examined, live row evaluations and result IDs produced. `posting` reports physical and live cardinalities for a single index value and shows the width and encoding of each occupied block.

## Generations and read views

A writer synchronizes new immutable artifacts and a manifest before replacing `CURRENT`. One process at a time owns a database directory. Within that process, cloned `Engine` handles share one writer and can serve independent `Snapshot` leases. A snapshot refers to one manifest throughout its lifetime. A row ID is assigned at append and never changes when postings are rewritten. `delete` operates on one segment per call. Duplicate positive IDs in that segment are harmless and an already-dead row produces no new generation.

Use `--generation <n>` on read commands to read a retained generation. A CLI cursor continuation has the form `v1:<generation>:<last-row>`. Use the same expression and pass the received token with `--from`. In-process cursors hold their snapshot open. A serialized token identifies a position in a retained generation. `sweep --keep <n>` preserves the latest generation, the requested recent history and active in-process leases.

The public library entry points are `Engine::create`, `Engine::open`, `append`, `ingest`, `build_index`, `delete`, `rewrite` and `sweep`. Read via `snapshot` or `snapshot_at`, then use `query`, `classify`, `explain`, `row`, `cursor`, `verify` or layout inspection. `Engine::resume` reloads a retained cursor position.

## Background index builds

A single-segment index build can run detached from the writer. `Engine::build_index_detached` and `Engine::rewrite_detached` (CLI `build-index --detach` and `rewrite --detach`) write the immutable index object under a reserved generation but leave the visible manifest untouched. Every other command — `append`, `ingest`, `delete`, another segment's rewrite — commits normally while the build is outstanding. The build is recorded in a durable `PENDING` journal, so a later process can `publish-index <gen>` it or `abandon-index <gen>` it; `pending` lists the outstanding builds. `Engine::pending_rewrites` and `Engine::publish_pending`/`abandon_pending` expose the same operations in-process, and a `PendingRewrite` handle can be published or abandoned directly.

Publication rebases onto the manifest current at that moment: concurrent appends are kept, and the segment keeps its **latest live revision**, so rows deleted while the build was running stay deleted — the posting never revives them. Publishing a build whose target segment changed identity, or whose indexed column moved, fails with an explicit conflict and discards the stale object; callers may retry against the new layout. An outstanding build's object is protected from `sweep` until it is published or abandoned.

## Controlled interruption

Write commands accept `--interrupt` to return 75 or `--stop` for a controlled process exit 86. Publication checkpoints are `before-index` where applicable, `after-artifacts`, `before-publish` and `after-publish`. A process exit before publication leaves the previous generation visible. A process exit after publication leaves the new generation visible. An interrupted publish of a detached build leaves the build pending and publishable again. Sweep offers `before-sweep` and `during-sweep`; repeating sweep handles leftover unreferenced files.

See [the v1 format](docs/v1-format.md) for layouts and publication boundaries.
