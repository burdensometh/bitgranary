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
"$bin" "$db" cache
"$bin" --cache-bytes 33554432 "$db" query "score >= 8"
~~~

TSV input is headerless and follows schema order. `append -` reads standard input. An unescaped `\\N` is NULL. Text supports escaped tab, line feed, carriage return and backslash. Column identifiers are ASCII and case-sensitive. SQL keywords are case-insensitive. Text literals use single quotes, with doubled quotes for a literal quote. Text comparison uses Rust's UTF-8 string order. Predicates support `= != <> < <= > >=`, inclusive `BETWEEN`, `IS [NOT] NULL`, parentheses and `NOT`, `AND`, `OR` in decreasing precedence.

Only TRUE rows enter a `query` result. `classify` prints the sorted row IDs in all three truth groups. Deleted rows are excluded from all groups. In `auto` mode an indexed leaf can use postings alongside other leaves that scan. `scan` evaluates the whole expression per live row. `index` requires every leaf in each segment to have index coverage. Execution metrics count actual artifact bytes loaded, containers decoded, dictionary entries examined, live row evaluations and result IDs produced, plus how many artifacts a shared cache served without a read. `posting` reports physical and live cardinalities for a single index value and shows the width and encoding of each occupied block.

## Generations and read views

A writer synchronizes new immutable artifacts and a manifest before replacing `CURRENT`. One process at a time owns a database directory. Within that process, cloned `Engine` handles share one writer and can serve independent `Snapshot` leases. A snapshot refers to one manifest throughout its lifetime. A row ID is assigned at append and never changes when postings are rewritten. `delete` operates on one segment per call. Duplicate positive IDs in that segment are harmless and an already-dead row produces no new generation.

## Shared artifact cache

All readers of one `Engine` share one capacity-bounded cache of decoded segment pages, live masks and column indexes. A subsequent reader of the same generation-and-segment artifact is served from memory: execution metrics report no artifact bytes read and no index blocks decoded for that segment, and `QueryMetrics` counts the reuse in `segment_cache_hits`, `live_cache_hits` and `index_cache_hits`. Parallel queries, independent snapshots and successive cursor pages all draw on the same cache.

Cache entries are keyed by the exact artifact identity — segment and creating generation for a page, segment and revision generation for a live mask, and segment, generation and column ordinal for an index. Views pinned at older generations therefore keep reading their own index version and live rows even after a rewrite, a `build-index` on a different column, or a delete publishes newer artifacts; nothing is shared between incompatible versions. Evicting an entry or dropping a cursor never invalidates a reader that is already mid-page, because entries are reference-counted.

The capacity is measured in encoded artifact bytes. It defaults to 64 MiB and can be set with `Engine::create_with_cache` / `Engine::open_with_cache` and `CacheConfig`, by the `BITGRANARY_CACHE_BYTES` environment variable, or per process with the leading `--cache-bytes <n>` CLI option. `Engine::set_cache_capacity` resizes a live cache (lowering it evicts least-recently-used artifacts immediately) and `Engine::cache_stats` reports usage. A capacity of zero disables caching without changing results. The `cache` CLI command prints the statistics and, with `--bytes` or `--clear`, resizes or empties the cache.

Use `--generation <n>` on read commands to read a retained generation. A CLI cursor continuation has the form `v1:<generation>:<last-row>`. Use the same expression and pass the received token with `--from`. In-process cursors hold their snapshot open. A serialized token identifies a position in a retained generation. `sweep --keep <n>` preserves the latest generation, the requested recent history and active in-process leases.

The public library entry points are `Engine::create`, `Engine::open`, `append`, `ingest`, `build_index`, `delete`, `rewrite` and `sweep`. `Engine::create_with_cache` and `Engine::open_with_cache` take a `CacheConfig`; `cache_stats`, `set_cache_capacity`, `cache_capacity` and `clear_cache` manage the shared cache. Read via `snapshot` or `snapshot_at`, then use `query`, `classify`, `explain`, `row`, `cursor`, `verify` or layout inspection. `Engine::resume` reloads a retained cursor position.

## Controlled interruption

Write commands accept `--interrupt` to return 75 or `--stop` for a controlled process exit 86. Publication checkpoints are `before-index` where applicable, `after-artifacts`, `before-publish` and `after-publish`. A process exit before publication leaves the previous generation visible. A process exit after publication leaves the new generation visible. Sweep offers `before-sweep` and `during-sweep`; repeating sweep handles leftover unreferenced files.

See [the v1 format](docs/v1-format.md) for layouts and publication boundaries.
