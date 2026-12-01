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

Integer columns encode a one-byte physical tag followed, for each row, by a one-byte presence tag and a signed value for present cells. Tag `1` is the original 32-bit layout (`i32` per present value, five bytes per present row); tag `3` is the signed 64-bit layout (`i64` per present value, nine bytes per present row). A single logical column may therefore have tag-1 pages in older segments and tag-3 pages in newer segments; readers dispatch on the per-column physical tag and never rewrite historical segments. Text columns keep tag `2`. The schema's declared width gates writes: a column still on the 32-bit contract rejects any value outside `i32::MIN..=i32::MAX` before a new generation is published. Text columns encode a per-segment dictionary in first appearance order, then one 32-bit code per row. The reserved text code `0xffffffff` represents NULL. Posting keys are signed values for integer indexes and local dictionary codes for text indexes. A NULL posting is explicit even when its bitmap is empty. Numeric order for integer keys and code order for text keys determine physical posting order.

Column indexes mirror the segment tags: index payloads begin with a key-encoding byte of `1` (i32 keys), `3` (i64 keys) or `2` (text codes). An i32 index stores four-byte signed keys and an i64 index stores eight-byte signed keys; both preserve the same signed numeric ordering. The key encoding must match the physical tag of the indexed segment column.

Manifests carry the schema as before and, for widened databases, append a trailing width feature section. The section begins with the four-byte little-endian magic `0x46574936`, followed by a 32-bit count equal to the column count and one width byte per column (`4` for a 32-bit integer, `8` for a 64-bit integer, `0` for text columns). Readers identify the section by peeking for the magic immediately after the column list; manifests written before widening have no feature section, and every integer column in such a manifest is interpreted under the original 32-bit contract, so retained generations keep their historical interpretation. Because the magic check never consumes bytes, the segment references that follow the schema in a manifest are read unchanged. Widening a column publishes a new manifest with the feature section but creates no segment objects.

A bitmap carries a 32-bit row limit and an ordered directory with entries keyed by the upper chunk number. Every chunk covers 1,024 logical positions. Each entry encodes its 32-bit chunk number, a one-byte layout tag and a 16-bit cardinality. Sparse layout stores up to 64 ascending 16-bit offsets. Dense layout stores 16 little-endian 64-bit words. Padding in the last chunk is always clear.

The published head lists which manifests can be opened. A manifest file prepared before publication may still exist on disk with its objects. Reclamation starts by durably dropping obsolete generations from the head, then unlinks unreachable manifests and objects. Objects with live references may be shared by multiple retained generations. The row page keeps its original logical range when an index is rewritten. Index postings may omit rows that were dead when the index was rebuilt, so liveness always comes from the corresponding live bitmap.

Readers check frames, bounds and references when opening artifacts. The `verify` command reads the whole selected generation and additionally checks posting identity against the corresponding stored values and live mask.
