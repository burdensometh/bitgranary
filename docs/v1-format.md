# v1 on-disk format

BitGranary owns `CURRENT`, `LOCK`, the `objects/` directory and the `generations/` directory in each database. Numeric path fields use zero-padded decimal. Object names include the segment ID and the generation that created that specific artifact. The index name also includes the zero-based column ordinal.

| File | Name | v1 payload |
|---|---|---|
| Active head | `CURRENT` | Visible generation and sorted committed generations still addressable |
| Manifest | `generations/manifest-{generation}.v1` | Generation, next available row ID, schema and ordered segment references |
| Segment | `objects/segment-{segment}-{generation}.v1` | Segment ID, first logical row ID, row count and column payloads |
| Live mask | `objects/live-{segment}-{generation}.v1` | Segment ID, revision generation and a bitmap |
| Column index | `objects/index-{segment}-{generation}-{column}.v1` | Segment ID, revision generation, column and kind, and either a full NULL bitmap plus ordered value postings or a shared-block overlay on an earlier revision |

Integer fields use little-endian encoding. Each file above has a 14-byte frame with a four-byte signature, a 16-bit version, a 32-bit payload length and a 32-bit CRC-32/ISO-HDLC of the payload. Signatures in table order are `BGHD`, `BGMF`, `BGSG`, `BGLV`, and `BGBM`. Variable-length text uses a 32-bit byte length followed by UTF-8. Vector counts use 32 bits. The segment and live generation in each manifest reference identify the exact paths to read; an index reference also names its column, its generation and `shared_since`.

Integer columns encode a one-byte presence tag followed by an i32 for present values. Text columns encode a per-segment dictionary in first appearance order, then one 32-bit code per row. The reserved text code `0xffffffff` represents NULL. Posting keys are signed values for integer indexes and local dictionary codes for text indexes. A NULL posting is explicit even when its bitmap is empty. Numeric order for integer keys and code order for text keys determine physical posting order.

A bitmap carries a 32-bit row limit and an ordered directory with entries keyed by the upper chunk number. Every chunk covers 1,024 logical positions. Each entry encodes its 32-bit chunk number, a one-byte layout tag and a 16-bit cardinality. Sparse layout stores up to 64 ascending 16-bit offsets. Dense layout stores 16 little-endian 64-bit words. Padding in the last chunk is always clear.

A column index is either a full image or a shared-block overlay. A one-byte encoding tag follows the column kind: `0` is a full image (NULL bitmap then ordered value postings); `1` is an overlay that names its base generation and, for the NULL bitmap and for every value posting, lists only the 1,024-position blocks that differ from that base revision. Each overlay block is either a cleared block (tag `0`) or a stored container (tag `1` plus length and bytes). Reusing every unchanged block this way is what makes a rewrite after a one-block deletion write a small fraction of the full postings. A posting that the compaction emptied is removed; postings whose blocks all match the base are omitted. Readers resolve an overlay by loading its base generation, which may itself be an overlay, back to a full image; a manifest's `shared_since` names the oldest artifact this chain still reads.

The published head lists which manifests can be opened. A manifest file prepared before publication may still exist on disk with its objects. Reclamation starts by durably dropping obsolete generations from the head, then unlinks unreachable manifests and objects. Objects with live references may be shared by multiple retained generations. A retained generation's index reference keeps every artifact from its own revision back to `shared_since`, so a swept base stays on disk while any retained overlay still reads it and is reclaimed once the last such reference is collected. The row page keeps its original logical range when an index is rewritten. Index postings may omit rows that were dead when the index was rebuilt, so liveness always comes from the corresponding live bitmap.

Readers check frames, bounds and references when opening artifacts. The `verify` command reads the whole selected generation and additionally checks posting identity against the corresponding stored values and live mask.
