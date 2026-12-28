# 03 — Cryptographic Integrity, Hybrid Storage & FBL

Implemented in `crates/foc-core` (`piece_cid`, `car`, `fbl`, `cbor`) and
`crates/foc-cache` (`block_map`, `store`). Behavior matches
`foc-local-first-android` (`PieceCidVerifier`, `LogicalBlockMap`, `LocalStore`, `CarV1`, `FblManifest`, `FblReader`).

## FRC-0069 PieceCIDv2

- CIDv1 + `0x55` raw + `0x1011` `fr32-sha256-trunc254-padbintree`; digest is
  `[uvarint padding][uint8 height][32-byte root]` with minimal-varint and
  minimal-height enforcement (`H == 2 -> P <= 127`; `H > 2 -> P < 2^(H-3) * 127`).
- `PieceTreeHasher` expands each 127-byte quad into four Fr32 leaves, folds
  height-2 subtrees inline, and pads with precomputed `ZERO_TREE_HASHES`.
  `compute_aligned_subtree_root` + `hash_pair` let `LogicalBlockMap` verify
  striped downloads without re-reading disk (`reconstruct_piece_root`).
- Fail-closed taxonomy: malformed vs unsupported-commitment vs integrity-mismatch
  (`PieceCidError`), mapped to `FocError` / C ABI status in `foc-ffi`.

## Hybrid storage

- `DiskStore`: `pieces/` + `tmp/` with a pure-Rust JSON snapshot meta store
  (CRC/WAL design in doc 01 is represented by atomic tmp+rename snapshots here),
  3-tier-aware LRU + TTL eviction, monotonic access timestamps.
- `SparseArenaStore`: bounded (`ram_arena_max_bytes`, 64 MiB TV preset) sparse
  block pool for pieces over `StoragePolicy::Hybrid.max_disk_piece_bytes`.
- `LogicalBlockMap`: `127 * 2^shift`-byte blocks (default 1,040,384 B, height-15
  subtree), atomic `Unclaimed -> InFlight -> Committing -> Committed` claims,
  suffix transfer, duplicate-byte accounting, single-writer commits.

## CARv1 & FBL

- `CarV1::parse` / `unwrap_payload` (single-allocation root unwrap) and the
  `is_fbl_manifest_candidate_prefix` fast-path gate.
- `FblManifest`: `haven_fbl_piece_index` extraction + `NestedByteList` flattening
  with depth (10) and leaf-count (1,000,000) bomb guards; declared lengths are
  hints verified per leaf, never used for quota or accounting.
- `fbl::flatten` / `read_at`: transport-agnostic reader over a whole-block fetcher.
