# 04 — C FFI & LG webOS (`webos-openfilebot`) Integration

Implemented in `crates/foc-ffi` (links into `haven_native` as one
`libhaven_native.so`, or standalone `libfoc_ffi.{so,a}`).

## C ABI

- Opaque `u64` handles: `foc_cache_new(dir, smart_tv)`, `foc_cache_get`,
  `foc_cache_stream_spill_bytes`, `foc_free_bytes`, `foc_cache_free`,
  `foc_abi_version`, `foc_last_error`
  (thread-local). Every entry point runs under `catch_unwind`
  (`panic = "unwind"` in the workspace release profile).
- The FFI layer owns a Tokio runtime per handle so Dart/Swift callers never
  manage async callbacks; `foc_cache_get` returns a heap buffer freed only via
  `foc_free_bytes`.

## webOS modes

- **Mode A (`FocByteSource`, the TV's data path)**: Dart wraps
  `foc_stream_open_piece` / `foc_stream_open_ipfs` + `foc_stream_length` /
  `foc_stream_read` (`foc-cache::stream::StreamingPiece`) as a `ByteSource`;
  the proven Dart CAR/FBL/FEE layers and loopback `MediaServer` sit on top.
  Reads fetch only their covering blocks, multiplexed across SPs, into a
  bounded RAM window; overflow of sealed blocks spills to a small disk cache
  (`Config::stream_disk_cache_bytes`, 64 MiB on `smart_tv`) and is read back
  on hit instead of re-asking an SP. Decrypted plaintext never spills.
  `smart_tv` sets `CdnPolicy::Disabled` and Dart builds no FilBeam/gateway
  URL at all, so the FOC CDN is unreachable from the TV app.
- **Mode B (native data plane)**: implemented. `foc-cache::media` serves
  published `RangeSource`s (memory / `SeekablePiece` / `FblSession` /
  FEE-decrypted) from `127.0.0.1:0` under a random secret path, with
  GET/HEAD/Range (206/416) in 256 KiB steps. FEE (FRC-0120, COSE tag 16/96,
  AES-256-GCM STREAM chunks, RFC 3394 A256KW unwrap) lives in
  `foc-cache::fee` and is verified against the shared Go/TS fixtures in
  `webos-openfilebot/test/fixtures/fee`. FFI surface:
  `foc_media_server_new`, `foc_media_publish_piece`,
  `foc_media_publish_fee_piece`, `foc_media_withdraw`, `foc_media_server_free`.
- Cross-compile gate: `cargo check -p foc-core --target armv7-unknown-linux-gnueabi`
  must stay green (pure-Rust deps only: `sha2`/`sha3`/`rustls`+`ring`).
  `foc-cache` also checks on that target once an ARM cross C compiler
  (`arm-linux-gnueabi-gcc`, or the webOS NDK toolchain) is available for `ring`.
