# 01 — System Architecture, Crate Graph & Platform Constraints

## 1. Design Goals

1. **Eliminate single-CDN / single-SP bottlenecks:** Discover every active Filecoin Onchain Cloud (FOC) PDP Storage Provider serving a piece and multiplex Fr32-aligned HTTP `Range` extents across them concurrently, starting playback at $t = 0$ from the fastest responder while slower probes are still completing.
2. **Fail-closed cryptographic integrity:** Never trust raw HTTP `200`/`206` statuses from untrusted SPs, reverse proxies, or CDNs. Reject HTML/JSON error pages on headers, validate `Content-Range` byte offsets, and verify FRC-0069 `PieceCIDv2` (`fr32-sha256-trunc254-padbintree`) commitments inline.
3. **Zero C library dependencies (100% pure Rust):** Cross-compile cleanly to `armv7-unknown-linux-gnueabi` (32-bit ARM soft-float against LG webOS Starfish NDK 11.4.0 / older glibc) without compiling C `OpenSSL`, `libcurl`, or `libsqlite3`.
4. **Flash-safe operation on smart TVs and set-top boxes:** Support full persistent local-first disk caching where storage is plentiful (desktop, mobile, CLI) *and* bounded sparse-RAM arena streaming where per-app flash is small (~100–500 MB on LG webOS TVs) and multi-gigabyte media must not cause `ENOSPC` or eMMC wear.
5. **Clean layered crates:** Separate deterministic synchronous codecs/verifiers (`foc-core`) from async network/storage orchestration (`foc-cache`) and C ABI bindings (`foc-ffi`).

---

## 2. High-Level Architecture

```mermaid
flowchart TD
    subgraph Consumers["Host Consumers"]
        Dart["Haven LG TV (Dart Isolate / dart:ffi)"]
        RustApp["Native Rust / foc-cli"]
    end

    subgraph FFI["crates/foc-ffi (Optional C ABI + Loopback Server)"]
        Handles["Handle Registry + catch_unwind + Thread-Local Error"]
        Loopback["Optional Native Media Pipeline (FEE AES-256-GCM + 127.0.0.1 Range Server)"]
    end

    subgraph Cache["crates/foc-cache (Async Tokio Engine)"]
        FocCache["FocCache (Public API)"]
        FblSess["FblSession (2-Leaf MRU + 3-Tier Pinning + Prefetch)"]
        Seek["SeekablePiece (Random-Access Reader + Urgent Demand Tickets)"]
        NetStore["NetworkStore (Local-First Coalescing + Priority Promotion)"]
        Sched["TransferScheduler (Global Stream Cap + Reserved Foreground Permits)"]

        subgraph Backing["Hybrid BackingStore"]
            Disk["DiskStore (pieces/ + tmp/ + Pure-Rust CRC32 WAL/Snapshot Meta)"]
            Arena["SparseArenaStore (Bounded 1.04 MiB Block Pool for Oversized Pieces)"]
        end

        subgraph Remote["RemoteStore"]
            Coord["ExtentCoordinator (Adaptive Multi-SP Range Striping + Hedging)"]
            Single["Reactive Single-Stream Race (Small Pieces / Non-Range / IPFS / CDN)"]
            Reg["FilecoinRegistry (Chain ABI 0x6ba44226 + Streaming HEAD Prober)"]
            Stats["EndpointStats (Cold/Warm TTFB, Decaying Goodput, 206 Cap, Backoff)"]
            IPNI["ProviderResolver (IPFS Delegated Routing v1)"]
        end
    end

    subgraph Core["crates/foc-core (Pure Sync Primitives)"]
        CidV2["PieceCidV2 + PieceTreeHasher (FRC-0069 Fr32 Merkle)"]
        Abi["FilecoinAbi + EIP-55 ChecksumAddress"]
        Formats["DagCbor + CarV1 (Raw & UnixFS DAG-PB) + FblManifest / FblReader"]
    end

    Dart --> Handles
    Handles --> Loopback
    Handles --> FocCache
    Loopback --> FocCache
    RustApp --> FocCache

    FocCache --> FblSess
    FocCache --> Seek
    FocCache --> NetStore
    FblSess --> NetStore
    Seek --> NetStore

    NetStore --> Disk
    NetStore --> Arena
    NetStore --> Remote
    Remote --> Sched
    Remote --> Coord
    Remote --> Single
    Coord --> Reg
    Coord --> Stats
    Single --> Reg
    Single --> IPNI
    Single --> Stats

    Cache --> Core
```

---

## 3. Crate Breakdown

### 3.1 `crates/foc-core` (Synchronous, `no_unsafe`, Zero I/O)
Contains all deterministic protocol math, wire formats, and verifiers. Testable in milliseconds with zero network mocks or async runtime:
- `piece_cid`: FRC-0069 `PieceCIDv2` parser, minimal-varint & minimal-height validator, precomputed `ZERO_TREE_HASHES[0..58]`, zero-inner-allocation `PieceTreeHasher` (`127 -> 128` byte Fr32 quad bit-unpacking + height-2 SHA-256-trunc254 stack), and `compute_aligned_subtree_root` / `hash_pair`.
- `eip55`: Keccak-256 EIP-55 `to_checksum_address` (required by FilBeam per-wallet subdomains).
- `abi`: Minimal Solidity ABI encoder/decoder for `ServiceProviderRegistry.getProvidersByProductType(uint8,bool,uint256,uint256)` (`0x6ba44226`).
- `http_validation`: Pure header validators (`validate_piece_response_headers`, `validate_piece_range_headers`, `parse_content_range`, HTML/JSON `Content-Type` poison rejection).
- `cbor`: Strict deterministic `DagCbor` decoder (shortest-form integers, byte/text strings, lists, maps, tag-42 CID links, bounded recursion depth).
- `car`: `CarV1` parser, single-allocation raw block unwrapper, `is_fbl_manifest_candidate_prefix`, **and** UnixFS `dag-pb` CAR extent indexer (tail-window arithmetic fast-path + full-walk fallback so single-piece multi-block CARs can be range-addressed without unwrapping to a second file).
- `fbl`: `FblCids`, `FblManifest` (`haven_fbl_piece_index`), and transport-agnostic `FblTree` / `FblSegment` flattener with depth (`10`) and leaf-count (`1,000,000`) bomb guards.

### 3.2 `crates/foc-cache` (Async Tokio Retrieval & Caching Engine)
Owns concurrency, sockets, timers, persistence, and caching:
- `config`: `Config`, `CdnPolicy`, `PieceVerificationMode`, `StoragePolicy`, `AutoQuota`, `FocChain`, `PieceRef`, `SpaceInfo`.
- `stats`: `EndpointStats` (thread-safe per-origin profiler + optional JSON snapshot persistence).
- `registry`: `FilecoinRegistry` (JSON-RPC `eth_call` paginator, 7-day registry cache, coalesced per-piece `HEAD` probe fanout, streaming `mpsc::Receiver<Provider>`).
- `routing`: `ProviderResolver` (IPFS Delegated Routing v1 `/routing/v1/providers/{cid}`, JSON + NDJSON parser, multiaddr HTTP/HTTPS origin extractor).
- `scheduler`: `TransferPriority` (`Background`, `Foreground`), `TransferControl` (demand tickets, cursor tracking, priority/block-commit/prefix watch channels), `TransferScheduler` (global concurrency gate with reserved foreground permits and live promotion).
- `block_map`: `LogicalBlockMap` (lock-free / fine-grained atomic block state array, Fr32 subtree hashing, duplicate byte accounting, root reconstruction).
- `extent_coordinator`: `ExtentCoordinator` (50 ms event-driven control loop: urgent demand preemption, marginal-goodput stream scaling, pace-based suffix splitting, stall & endgame straggler hedging).
- `remote_store`: `RemoteStore` (3-pool orchestration: raw SP `/piece` multi-source or single-stream $\to$ `/ipfs` fallback $\to$ FilBeam CDN fallback, plus Stage 3.4 solo corruption recovery).
- `store`:
  - `DiskStore`: `pieces/`, `tmp/`, pure-Rust CRC32 append-only WAL + compacted snapshot metadata store, 3-tier soft pinning, LRU + TTL eviction.
  - `SparseArenaStore`: Bounded in-memory logical-block slab pool for streaming pieces that exceed disk quota / flash limits.
- `network_store`: `NetworkStore` (cache-owned `InflightTransfer` per `piece_cid`, multi-consumer attach/detach, cancellation isolation, priority promotion, installation verification gate).
- `seekable`: `SeekablePiece` (random-access async & blocking `read_at(offset, len)` over cached, in-flight disk, or sparse-arena transfers).
- `fbl_session`: `FblSession` & `FblResidency` (`ManifestOnly`, `Partial`, `Complete`, 2-leaf MRU unwrapped cache, background cursor-following leaf prefetch, orphan leaf cleanup on `remove`).

### 3.3 `crates/foc-ffi` (Embeddable C ABI + Optional Native Media Pipeline)
Designed to link directly into `haven_native` (producing a single `libhaven_native.so` on webOS/Linux/Android) or build standalone as `libfoc_ffi.{so,dylib,dll,a}`:
- Owns a lazy/configured Tokio runtime internally so C/Dart callers never deal with async FFI callbacks unless desired.
- Exposes integer/opaque handle IDs (`u64`), caller-allocated buffers, `catch_unwind` panic guards, and thread-local `foc_last_error`.
- Optional feature `media-server`: embeds FRC-0120 `FEE` chunked AES-256-GCM decryption (`aes-gcm` + `zeroize`) and a `127.0.0.1:0` random-token HTTP `Range` server so TV media players stream directly from Rust with zero FFI/Dart isolate copies.

### 3.4 `crates/foc-cli` (Developer & Benchmark Tooling)
Command-line binary for:
- Probing on-chain `ServiceProviderRegistry` and testing per-piece SP availability.
- Running the multi-provider calibration/mainnet benchmark matrix (`1-SP`, `4-SP`, `8-SP`, `13-SP` cold/warm, adverse ordering) and outputting JSON reports directly comparable to `foc-local-first-android/benchmarks/`.

---

## 4. Target Platform & Dependency Rules (32-Bit ARMv7 webOS Safe)

Building for LG webOS (`WSLC.md` / `tool/build_native.sh`) imposes strict rules:

| Constraint | Impact & Design Rule |
|---|---|
| **32-bit `usize` (`armv7-unknown-linux-gnueabi`)** | Piece sizes (up to ~1 GiB) and multi-piece FBL file offsets (20+ GiB 4K films!) exceed `u32::MAX` / `isize::MAX` (`2 GiB`). **Rule:** All file sizes, byte offsets, quotas, and timestamps MUST be `u64` (never `usize`). Only single-read buffer lengths and single logical block sizes (`1,040,384` bytes) use `usize`. |
| **64-bit Atomics on ARMv7** | `armv7-unknown-linux-gnueabi` supports `AtomicU64` (`ldrexd`/`strexd` on ARMv7), or counters can track block indices (`AtomicU32`) / wrap `parking_lot::Mutex` for cold stats. Verify with `cargo check --target armv7-unknown-linux-gnueabi` in CI from day 1. |
| **No System OpenSSL** | TV firmware ships old/non-standard OpenSSL builds, and NDK 11.4.0 sysroot lacks headers matching modern crates. **Rule:** Use `reqwest` with `default-features = false` + `rustls-tls-webpki-roots` (`ring` or `aws-lc-rs`? **Use `rustls` with `ring` or `rustls-crypto` pure/assembly provider tested on `armv7-unknown-linux-gnueabi`** — avoid `aws-lc-rs` CMake cross-compile fragility under qemu-wrapped NDK!). Even simpler: `rustls` with `ring` (which has battle-tested pre-packaged ARMv7 assembly and builds cleanly with `${CROSS_COMPILE}gcc`) or `rustls-rustcrypto` fallback feature if zero-C/ASM is needed. |
| **No C `libsqlite3`** | Cross-compiling `rusqlite` (`bundled`) invokes `cc` under qemu-wrapped Starfish NDK and bloats binary size by ~1 MB. **Rule:** Implement `PieceMetaStore` in pure Rust (in-memory `HashMap`/`BTreeMap` backed by an append-only CRC32-framed binary WAL + atomic compacted snapshot). |
| **Align Crypto Crates with `haven_native`** | `haven_native` already locks `sha2 = "0.10"`, `sha3 = "0.10"`, `aes = "0.8"`, `aes-gcm = "0.10"`, `zeroize = "1.9"`, `serde_json = "1.0"`, `base64 = "0.23"`. Matching these major versions avoids duplicate crypto implementations in `libhaven_native.so` and enables LTO deduplication. |
| **`panic = "unwind"` at FFI Boundary** | `haven_native` sets `panic = "unwind"` so `std::panic::catch_unwind` catches panics before crossing `extern "C"`. All `foc-ffi` entry points must follow the exact same `guard(|| ...)` pattern. |

---

## 5. Configuration Model (`Config`)

Defaults mirror `foc-local-first-android` (`Config.kt`), extended with `StoragePolicy` for flash-constrained TVs:

```rust
pub struct Config {
    // --- Storage & Quota ---
    pub cache_dir: Option<PathBuf>,          // None => pure SparseArenaStore (RAM-only mode)
    pub storage_policy: StoragePolicy,       // DiskFirst, Hybrid { max_disk_piece_bytes }, MemoryOnly
    pub disk_quota_bytes: u64,               // Default: 20 GiB desktop/mobile; 128 MiB webOS TV preset
    pub auto_quota: Option<AutoQuota>,       // 1/2 free + used, clamped [min_bytes, max_bytes]
    pub ram_arena_max_bytes: usize,          // Default: 64 MiB per-cache sparse block pool
    pub block_ttl: Duration,                 // Default: 30 days (Duration::ZERO => never expire)

    // --- Timeouts & Single-Stream Hedging ---
    pub chunk_size: usize,                   // Default: 64 KiB
    pub connect_timeout: Duration,           // Default: 12 s
    pub read_idle_timeout: Duration,         // Default: 20 s (inactivity per TCP read, safe at 512 Kbps)
    pub max_parallel_fetches: usize,         // Default: 3 (single-stream header race concurrency)
    pub hedge_delay: Duration,               // Default: 200 ms

    // --- Discovery (Chain Registry & Delegated Routing) ---
    pub enable_chain_provider_resolution: bool, // Default: true
    pub registry_cache_ttl: Duration,        // Default: 7 days (persisted across restarts if cache_dir set)
    pub probe_timeout: Duration,             // Default: 8 s hard call timeout for HEAD probes
    pub probe_concurrency: usize,            // Default: 16 concurrent HEAD probes
    pub piece_resolution_ttl: Duration,      // Default: 5 min
    pub negative_piece_resolution_ttl: Duration, // Default: 30 s
    pub enable_provider_lookup: bool,        // Default: true (IPFS Delegated Routing v1)
    pub routing_endpoint: String,            // Default: "https://delegated-ipfs.dev"
    pub routing_timeout: Duration,           // Default: 10 s

    // --- Integrity & CDN Policy ---
    pub verification_mode: PieceVerificationMode, // Strict | WhenPieceCidV2 | Off
    pub cdn_policy: CdnPolicy,               // Disabled | FallbackOnly | LatencyAssist | BulkAllowed
    pub cdn_latency_assist_delay: Duration,  // Default: 500 ms

    // --- Global Concurrency & Multi-SP Striping ---
    pub max_global_streams: usize,           // Default: 12 (8 on TV preset)
    pub reserved_foreground_streams: usize,  // Default: 2
    pub enable_multi_source: bool,           // Default: true
    pub min_stripe_bytes: u64,               // Default: 1_040_384 (1 logical Fr32 block)
    pub logical_block_shift: u8,             // Default: 13 => 127 * 2^13 = 1_040_384 B (height-15 subtree)
    pub initial_active_streams: usize,       // Default: 4
    pub max_streams_per_piece: usize,        // Default: 12 (8 on TV preset)
    pub max_streams_per_provider: usize,     // Default: 3
    pub split_benefit_margin: Duration,      // Default: 100 ms
    pub stall_timeout: Duration,             // Default: 2 s
    pub max_duplicate_byte_fraction: f64,    // Default: 0.05 (5%, floor 1 logical block)
}
```

### Presets
- `Config::desktop_or_mobile(cache_dir)`: 20 GiB disk quota, `StoragePolicy::DiskFirst`, `max_global_streams = 12`, `verification_mode = Strict`, `cdn_policy = FallbackOnly`.
- `Config::smart_tv(cache_dir)`: 128 MiB disk quota, `StoragePolicy::Hybrid { max_disk_piece_bytes: 16 * 1024 * 1024 }` (caches all FBL manifests, 8.32 MiB FBL leaves, images, audio, and PDFs on disk; streams >16 MiB single-piece videos through the 64 MiB `SparseArenaStore` without touching flash), `ram_arena_max_bytes = 64 * 1024 * 1024`, `verification_mode = WhenPieceCidV2` (supports both `PieceCIDv2` sealed pieces and unsealed `rootCid` IPFS items), `cdn_policy = FallbackOnly` (or `LatencyAssist` configurable).

---

## 6. Structured Error Taxonomy (`FocError`)

Every failure maps cleanly to `webos-openfilebot`'s `HavenErrorCode` and C ABI integer status codes:

| `FocError` Variant | Meaning | `HavenErrorCode` Mapping |
|---|---|---|
| `MalformedPieceCid(String)` | Syntactically invalid CID or non-minimal FRC-0069 varint/height | `UnsupportedFormat` |
| `UnsupportedCommitment(String)` | Valid CID (e.g. CIDv0 / CommPv1) rejected under `Strict` mode | `UnsupportedFormat` |
| `IntegrityMismatch { cid, detail }` | `PieceCIDv2` Fr32 Merkle root, size, or FBL leaf SHA-256 mismatch | `DecryptFailed` / `BadResponse` |
| `PieceUnavailable { cid, attempts }` | Zero candidate endpoints or all SP/IPFS/CDN attempts failed | `PieceUnavailable` |
| `RateLimited { retry_after: Option<Duration> }` | All viable endpoints answered `429 Too Many Requests` | `RateLimited` |
| `InvalidCar(String)` / `InvalidFbl(FblError)` | Malformed CARv1 framing or FBL manifest/tree/length violation | `UnsupportedFormat` |
| `RangeOutOfBounds { offset, len, size }` | Positional read outside `[0, total_bytes)` | `BadResponse` |
| `QuotaExceeded { needed, quota }` | Piece cannot fit in `DiskStore` (triggers `Uncached` / `SparseArena` fallback internally) | Handled internally |
| `Io(std::io::Error)` | Local filesystem failure | `StorageFull` / `BadResponse` |
| `Cancelled` | Consumer detached, handle closed, or cache shut down | `Cancelled` |
