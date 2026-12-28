# 05 — Phased Implementation Roadmap & Verification

## Status

- **M0** Workspace scaffold + `foc-core` (`piece_cid`, `eip55`, `abi`,
  `http_validation`, `cbor`, `car`, `fbl`) — done. FRC-0069 official vectors,
  live ABI fixtures, CBOR/CAR/FBL unit tests pass.
- **M1** `foc-cache` engine (`Config`, `EndpointStats`, `FilecoinRegistry`,
  `TransferScheduler`, `LogicalBlockMap`, `DiskStore` + `SparseArenaStore`,
  hedged single-stream + multi-SP Range striping, `CdnPolicy`, local-first
  `FocCache`) — done, incl. localhost integration test (cache-hit = zero network).
- **M2** `foc-ffi` C ABI + `foc-cli` (`piece-cid`, `verify`, `probe`, `fetch`) — done.
- **M3** `SeekablePiece` (demand tickets, bounds, tail seeks), `FblSession`
  (2-leaf MRU, per-leaf SHA-256, prefetch, residency, `openFblSessionOrNull`),
  Stage 3.4 solo recovery (non-contributors first, solo-corruption isolation),
  chaos tests (corrupt/poison/Range-200/slow SPs) — done.
- **M4** webOS Mode B media server + `haven_native` linkage.

## Verification

- `cargo test --workspace` (38 tests) must pass on host and
  `cargo check -p foc-core --target armv7-unknown-linux-gnueabi` on the TV target.
- Live benchmark JSON stays comparable with
  `foc-local-first-android/benchmarks/calibration-multi-provider-benchmark.json`.
