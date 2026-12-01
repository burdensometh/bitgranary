# v1 on-disk format

BitGranary owns `CURRENT`, `LOCK`, the `objects/` directory and the `generations/` directory in each database. Numeric path fields use zero-padded decimal. Object names include the segment ID and the generation that created that specific artifact. The index name also includes the zero-based column ordinal.

| File | Name | v1 payload |
|---|---|---|
| Active head | `CURRENT` | Visible generation and sorted committed generations still addressable |
| Manifest | `generations/manifest-{generation}.v1` | Generation, next available row ID, schema and ordered segment references |
| Segment | `objects/segment-{segment}-{generation}.v1` | Segment ID, first logical row ID, row count and column payloads |
| Live mask | `objects/live-{segment}-{generation}.v1` | Segment ID, revision generation and a bitmap |
| Column index | `objects/index-{segment}-{generation}-{column}.v1` | Segment ID, revision generation, column and kind, NULL bitmap and ordered value postings |

Integer fields use little-endian encoding. Each file above has a 14-byte frame with a four-byte signature, a 16-bit version, a 32-bit payload length and a 32-bit CRC-32/ISO-HDLC of the payload. Signatures in table order are `BGHD`, `BGMF`, `BGSG`, `BGLV`, and `BGBM`. Variable-length text uses a 32-bit byte length followed by UTF-8. Vector counts use 32 bits. The segment and live generation in each manifest reference identify the exact paths to read.

Integer columns encode a one-byte presence tag followed by an i32 for present values. Text columns encode a per-segment dictionary in first appearance order, then one 32-bit code per row. The reserved text code `0xffffffff` represents NULL. Posting keys are signed values for integer indexes and local dictionary codes for text indexes. A NULL posting is explicit even when its bitmap is empty. Numeric order for integer keys and code order for text keys determine physical posting order.

A bitmap carries a 32-bit row limit and an ordered directory with entries keyed by the upper chunk number. Every chunk covers 1,024 logical positions. Each entry encodes its 32-bit chunk number, a one-byte layout tag and a 16-bit cardinality. Layout tag 0 is sparse: up to 64 ascending 16-bit offsets. Layout tag 1 is dense: 16 little-endian 64-bit words. Layout tag 2 is run: a 16-bit run count followed by ascending `(start, length)` pairs of 16-bit half-open intervals that are neither overlapping nor adjacent, where `length` is at least one. Padding in the last chunk is always clear.

Readers accept all three tags in every bitmap, so a directory may hold un-migrated sparse and dense chunks alongside run chunks. Writers choose one of two policies. `Legacy` emits only tags 0 and 1 and is used by append and by build-index. `Compact` emits the smallest canonical encoding of each chunk and is used only by `rewrite`, which is the index migration step. A run chunk is written only when it is strictly smaller than the sparse or dense alternative, so the compact encoding never grows a posting. Migrating a segment rewrites only that segment's index artifact and manifest reference, leaves its row page and live bitmap untouched, and preserves every block boundary, logical position, deleted hole and partial trailing block.

The published head lists which manifests can be opened. A manifest file prepared before publication may still exist on disk with its objects. Reclamation starts by durably dropping obsolete generations from the head, then unlinks unreachable manifests and objects. Objects with live references may be shared by multiple retained generations. The row page keeps its original logical range when an index is rewritten. Index postings may omit rows that were dead when the index was rebuilt, so liveness always comes from the corresponding live bitmap.

A migration is a normal publish: `rewrite` writes the new index artifact under the new generation, then replaces `CURRENT`. An interruption at `before-index` or `before-publish` leaves the previous generation visible and its index artifact referenced, so the old layout and its deletions remain in force. Retrying `rewrite` produces the new generation, and only then does a cold start observe run-encoded chunks.

Readers check frames, bounds and references when opening artifacts. The `verify` command reads the whole selected generation and additionally checks posting identity against the corresponding stored values and live mask.
