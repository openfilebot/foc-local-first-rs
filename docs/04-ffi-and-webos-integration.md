# 04 — C FFI & LG webOS (`webos-openfilebot`) Integration

Implemented in `crates/foc-ffi` (links into `haven_native` as one
`libhaven_native.so`, or standalone `libfoc_ffi.{so,a}`).

## C ABI

- Opaque `u64` handles: `foc_cache_new(dir, smart_tv)`, `foc_cache_get`,
  `foc_free_bytes`, `foc_cache_free`, `foc_abi_version`, `foc_last_error`
  (thread-local). Every entry point runs under `catch_unwind`
  (`panic = "unwind"` in the workspace release profile).
- The FFI layer owns a Tokio runtime per handle so Dart/Swift callers never
  manage async callbacks; `foc_cache_get` returns a heap buffer freed only via
  `foc_free_bytes`.

## webOS modes

- **Mode A (`FocByteSource`)**: Dart calls `foc_cache_get` / range reads and
  feeds bytes to the player — zero native media changes.
- **Mode B (native data plane)**: future `media-server` feature (FRC-0120 FEE
  AES-256-GCM + `127.0.0.1` Range server). Not yet implemented; Mode A ships first.
- Cross-compile gate: `cargo check -p foc-core --target armv7-unknown-linux-gnueabi`
  must stay green (pure-Rust deps only: `sha2`/`sha3`/`rustls`+`ring`).
