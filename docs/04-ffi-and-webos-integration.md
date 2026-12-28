# 04 — C FFI & LG webOS (`webos-openfilebot`) Integration

Implemented in `crates/foc-ffi` (links into `haven_native` as one
`libhaven_native.so`, or standalone `libfoc_ffi.{so,a}`).

## C ABI & Single-Runtime Architecture

- Opaque `u64` handles: `foc_cache_new(dir, smart_tv)`, `foc_cache_get`,
  `foc_cache_get_ex`, `foc_cache_stream_spill_bytes`, `foc_free_bytes`,
  `foc_cache_free`, `foc_abi_version`, `foc_last_error`, `foc_last_error_code`
  (thread-local). Every entry point runs under `catch_unwind`
  (`panic = "unwind"` in the workspace release profile).
- **Single Shared Tokio Runtime per `FocCache`**: `foc_cache_new` creates one
  `Arc<tokio::runtime::Runtime>` (`2` worker threads and `4` max blocking
  threads on `smart_tv` to cap thread stacks and glibc `ptmalloc2` arenas).
  Every stream, media server, and file session created from that cache shares
  the same runtime, and global handle maps are never held across `block_on`.
- **Cancellable Unified File Sessions (`foc_file_*`)**:
  `foc_file_reserve`, `foc_file_prepare`, `foc_file_unlock`, `foc_file_serve`,
  `foc_file_warmup`, `foc_file_buffer_status`, `foc_file_trouble`,
  `foc_file_length`, `foc_file_read`, `foc_file_close`.

## webOS Unified Native Data-Plane (Primary TV Path)

- **Zero-Dart-Isolate Media Hot Path**: `webos-openfilebot`'s `contentWorker`
  is a thin non-blocking control plane over `foc_file_*`:
  - `ContentSession` (`foc-cache::content`) unwraps `StreamingPiece` $\to$
    `CarRangeSource` (single raw `0x55` + UnixFS `dag-pb` `0x70` tail-indexed
    or walked) $\to$ `FblRangeSource` (SHA-256 verified `dag-cbor` `0x71`
    manifest + lazy MRU leaves) $\to$ `FeeRangeSource` (FRC-0120 COSE tag
    16/96 AES-256-GCM STREAM chunks, RFC 3394 A256KW unwrap).
  - `foc-cache::media::MediaServer` serves unlocked `ContentSession`s directly
    to LG's `video_player` over `127.0.0.1:0` (`TCP_NODELAY`, max 3 active
    streams per file so abandoned seek sockets abort immediately, structured
    `MediaTrouble` error reporting).
  - Potentially network-bound control calls (`prepare`, `unlock`, `warmup`,
    `read`) run via `Isolate.run` against plain `u64` file handles while fast
    $O(1)$ calls (`foc_file_buffer_status`, `foc_file_trouble`,
    `foc_file_serve`, `foc_file_close`) execute in `< 5 µs`, so `AskBuffer`,
    `AskTrouble`, and `CloseFile` cancellation never stall even on dead SPs.
- **Two-Zone Paced Sealed Prefetcher & Cursor-Aware Memory Bounds**:
  - **Global `SharedStreamPool`** (`64 MiB` total across all open pieces/leaves
    on `smart_tv`, zero-copy `Arc<[u8]>`) protects `[cursor - 3, cursor + 24]`
    Hot RAM blocks ahead of the playhead instead of FIFO-evicting them.
  - **Zone 1 (Hot RAM, `24 MiB` ahead of `cursor`)**: fetched across up to `4`
    serving SPs with zero-barrier `LiveDiscovery` ($t = 0$ startup as soon as
    the fastest SP passes `HEAD` validation).
  - **Zone 2 (Direct-to-Spill Flash Lead, up to `256 MiB` ahead of `cursor`)**:
    fetches **sealed** `1.04 MiB` blocks directly into the shared `SpillCache`
    (`1/4` free TV flash, capped at `4 GiB`) without touching or evicting Hot
    RAM and **without decrypting ahead of the playhead**. Yields immediately
    whenever any foreground read is active, paces inter-block writes, and
    sleeps at `0% CPU` once the `256 MiB` sliding lead or EOF is banked.
  - `smart_tv` sets `CdnPolicy::Disabled` and builds no FilBeam/gateway URL.
- **Low-level `StreamingPiece` ABI (Mode A compatibility)**:
  `foc_stream_open_piece`, `foc_stream_open_ipfs`, `foc_stream_length`,
  `foc_stream_read`, `foc_stream_close`, plus standalone `foc_media_*` remain
  exported for CLI and custom host integrations.
- Cross-compile gate: `cargo check -p foc-core --target armv7-unknown-linux-gnueabi`
  and `tool/build_native.sh arm` (`libhaven_native.so` against Starfish NDK
  11.4.0) must stay green.
