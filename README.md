# foc-local-first-rs

## Native sealed playback (foc-cache 0.4.0)

Use the scoped constructors for FEE ciphertext. The legacy piece constructor
does not select a LAN retrieval policy. Supply trusted offline metadata before
opening the session; a failed probe is not treated as a plaintext file.

```rust,ignore
let session = ContentSession::prepare_multipart(
    cache.clone(), &manifest, &root, RetrievalPolicy::LocalOnly,
    &gateways, max_leaf_bytes, mime.clone(),
).await?;
session.unlock(&key).await?;
session.warmup(Some(0), 4096, None, file_id).await?;
server.publish(file_id, session.clone(), &mime);
// Use server.url_of(file_id) with the local player. On teardown:
server.withdraw(file_id);
session.close();
```

For a single raw block use `ContentSession::prepare_raw(cache.clone(),
&content, policy, &gateways, mime.clone()).await?` instead. Multipart warmup
can fetch one additional verified ciphertext leaf. Partial raw LAN ranges
are authenticated by FEE on demand, not reported as durable or buffered
blocks. RemoteOnly skips lookahead and plaintext retention; each independent
read checks the provider again. After a network change, notify the cache
and reopen network-dependent sessions with newly authorized gateways.

## Multipart ciphertext (foc-cache 0.3.0)

Use `cache.open_multipart(&manifest, &root, policy, &gateways, max_leaf_bytes).await?`
with a `RawContentRef` for the inner manifest CAR payload, the expected binary
FBL root CID, and a positive per-leaf byte limit. Supply the wrapping CAR
piece metadata for device or provider access. The reader requires declared
leaf lengths and a piece index. It checks the full raw manifest and every
requested leaf before returning ciphertext. Pass the reader in an `Arc` to
`FeeRangeSource::open` for authenticated plaintext reads.

`prefetch_at(ciphertext_offset)` warms one verified leaf under the same
policy. Two recent leaves can remain in session memory, never as installed
pieces. RemoteOnly skips prefetch and retention. Reopen network-dependent
readers after calling `cache.on_network_changed()`.

## Trusted LAN discovery (Linux, raw ciphertext reader)

Capture `let scope = cache.lan_scope();` before evaluating the current
network. On an approved LAN call
`cache.enable_lan_discovery(&scope, interface, local_ipv4, discovery_window, http_timeout)?`
with the assigned interface address and two positive durations. Use
`cache.open_raw_content(&content, policy, &gateways)` on the same cache.
Only LocalOnly and LocalFirst query after a device and configured-gateway
miss. DeviceOnly and RemoteOnly do not discover. Binding failure never
falls back to an unbound LAN request. On network changes call
`cache.on_network_changed()`, reauthorize the new network and reopen
cancelled readers under the same policy.

The browser sends a PTR query for `_haven-ipfs._tcp.local.` from an
ephemeral UDP port on the selected interface. The Vault responder must
echo the transaction ID via unicast from port 5353 and include PTR, SRV,
TXT (`v=1`, `path=/ipfs/`, `range=bytes`) and a matching local A record
in one response. The advertised IPv4 address must match the sender.
No public DNS or inventory lookup is used. Positive hints expire at the
shortest record TTL or ten seconds, whichever comes first. This is not a
general DNS-SD browser: split records and IPv6-only endpoints are not
supported. Advertisements are not proof of local-only Kubo operation.

A pure-Rust, local-first retrieval, multi-provider HTTP `Range` multiplexing, cryptographic verification, and caching engine for **Filecoin Onchain Cloud (FOC)** content uploaded via `synapse-sdk` and **Haven-AOL** (`CARv1`, `FBL`, `FEE`).

`foc-local-first-rs` brings the battle-tested architecture of [`foc-local-first-android`](https://github.com/Haven-hvn/foc-local-first-android) (`foc-cache` v0.11.1) — modeled after `logos-storage-nim`'s `NetworkStore` + `RepoStore` — to Rust, with first-class support for:

1. **Constrained embedded targets** — specifically **Haven for LG TV** (`webos-openfilebot`, 32-bit soft-float `armv7-unknown-linux-gnueabi`, NDK 11.4.0, limited per-app eMMC flash).
2. **Cross-platform FFI consumers** — C ABI (`cdylib` / `staticlib`) for Dart/Flutter (`dart:ffi`), Swift/iOS, desktop apps, and CLI tools.
3. **Native Rust applications** — async Tokio API with zero C/OpenSSL/SQLite system library dependencies.

---

## Why This Exists

Today, thin clients such as the LG webOS app (`webos-openfilebot`) over-rely on **FilBeam CDN** and degrade badly on direct Storage Provider (SP) retrieval because:

- **Writer-independent index records** (e.g., Arkiv entities) intentionally carry only `(pieceCid, rootCid, owner, network)` without a baked-in SP URL list.
- **Naive chain discovery** (`getApprovedProviders` + $N$ separate `getProviderWithProduct` `eth_call`s) times out on slow RPC links, returning zero SPs.
- **Unprobed serial failover** walks ~50 registry SPs sequentially (waiting up to 10s per dead host) instead of probing `HEAD /piece/{pieceCid}` in parallel to find the 2–13 SPs that actually hold the piece.
- **Single-host pinning** locks an entire download onto whichever host answered first instead of multiplexing sub-ranges across all serving SPs.
- **FilBeam EIP-55 mismatch** (`400 Invalid address`) occurs whenever a client formats `https://<lowercased_owner>.filbeam.io/<pieceCid>` without EIP-55 checksumming, while unconditional FilBeam-first ordering burns metered CDN egress even when fast, free Curio SP endpoints are available.
- **Lack of cryptographic piece verification** prevents safely combining byte ranges from multiple untrusted SPs without risking silent corruption or HTML/JSON proxy cache poisoning.

`foc-local-first-rs` solves all six problems in a single embeddable Rust engine.

---

## Three FOC Retrieval Paths

Matching the [FOC Retrieval Architecture](https://docs.filecoin.cloud/core-concepts/retrieval/) and `foc-local-first-android`:

| Path | Endpoint Shape | Egress Cost | Role in `foc-local-first-rs` |
|---|---|---|---|
| **1. Direct SP `/piece`** | `GET {serviceUrl}/piece/{pieceCid}` | Free | **Primary.** Discovered on-chain + `HEAD`-probed; adaptive multi-SP HTTP `Range` striping across 2–12 concurrent streams for pieces $\ge 1.04\text{ MiB}$. |
| **2. FilBeam CDN `/piece`** | `GET https://{eip55Owner}.[calibration.]filbeam.io/{pieceCid}` | Metered | **Policy-governed (`CdnPolicy`).** Never contacted unless `cdn_enabled = true`; defaults to `FallbackOnly` (or `LatencyAssist` on interactive foreground reads). |
| **3. IPFS `/ipfs`** | `GET {spOrGateway}/ipfs/{rootCid}?format=raw` | Free / Public | **Opt-in (`ipfs_indexed`) or clear-root fallback.** Discovers origins via SP `/ipfs`, explicit Trustless Gateways, and IPFS Delegated Routing v1 (`Amino DHT` + `IPNI`). |

Every byte retrieved from **any** path passes HTTP representation validation (`Content-Type` poison rejection, `Content-Encoding: identity`, exact `206 Content-Range` bounds) and **FRC-0069 `PieceCIDv2`** (`fr32-sha256-trunc254-padbintree`) Merkle verification.

---

## Planned Workspace Layout

```text
foc-local-first-rs/
├── Cargo.toml                      # Workspace root (edition 2021, pure-Rust deps)
├── README.md                       # Project overview & document index (this file)
├── docs/
│   ├── 01-architecture.md          # Crate graph, pure-Rust constraints, config, error model
│   ├── 02-discovery-and-striping.md# FilecoinRegistry, ABI, EndpointStats, ExtentCoordinator
│   ├── 03-integrity-storage-and-fbl.md # PieceCIDv2 Fr32 Merkle, Hybrid Store, CARv1 & FBL
│   ├── 04-ffi-and-webos-integration.md # C ABI, haven_native linkage, webos-openfilebot modes
│   └── 05-implementation-roadmap.md# Phased milestones, test vectors, chaos & live benchmarks
└── crates/
    ├── foc-core/                   # Pure synchronous primitives (no network/async runtime):
    │                               #   PieceCIDv2 Fr32 Merkle, EIP-55, Filecoin ABI, DAG-CBOR,
    │                               #   CARv1, FBL manifest/tree, FEE envelope metadata
    ├── foc-cache/                  # Async Tokio engine:
    │                               #   FocCache, NetworkStore, Hybrid BackingStore (Disk + Sparse RAM),
    │                               #   RemoteStore, ExtentCoordinator, LogicalBlockMap, EndpointStats,
    │                               #   FilecoinRegistry, ProviderResolver, SeekablePiece, FblSession
    ├── foc-ffi/                    # Panic-safe C ABI (rlib + optional cdylib/staticlib) for
    │                               #   haven_native (Dart FFI on LG webOS / Linux) and other hosts
    └── foc-cli/                    # CLI & live calibration/mainnet benchmark harness
```

---

## Feature Parity & Evolution vs. `foc-local-first-android` (`v0.11.1`)

| Capability | `foc-local-first-android` (Kotlin) | `foc-local-first-rs` (Rust Plan) |
|---|---|---|
| On-chain SP discovery (`0x6ba44226`) | `FilecoinRegistry` + `FilecoinAbi` (7-day cache) | Full parity + persistent disk snapshot of registry & decayed `EndpointStats` |
| Reactive streaming `HEAD` prober | `discoverProviders` `Flow<Provider>` | `tokio::sync::mpsc` / `Stream` feeding `ExtentCoordinator` at $t = 0$ |
| Multi-SP `Range` striping | `ExtentCoordinator` + `LogicalBlockMap` (`1,040,384` B Fr32 blocks) | Full parity: marginal-goodput scaling, pace-based suffix splits, urgent seek preemption, selective stall/endgame hedging |
| FRC-0069 `PieceCIDv2` verification | `PieceCidVerifier` + `PieceTreeHasher` | Zero-allocation Fr32 quad expander + inline height-15 block subtree folding |
| Local storage backend | `LocalStore` (Filesystem + Android SQLite) | **Hybrid Store**: Pure-Rust WAL+snapshot `DiskStore` (no C SQLite) **+** bounded `SparseArenaStore` (RAM sliding window for 1 GiB pieces on flash-limited TVs) |
| Random-access live streaming | `SeekablePiece` (`RandomAccessFile` + demand tickets) | `SeekablePiece` over `DiskStore` or `SparseArenaStore` with race-free temp $\to$ installed handle switch |
| Multi-piece large files (>1 GiB) | `CarV1` + `FblManifest` + `FblReader` + `FblSession` | Full parity (2-leaf MRU cache, 3-tier LRU pinning, `FblResidency`, orphan leaf GC) + UnixFS `dag-pb` CAR tail indexer |
| Optional native media data-plane | Consumer-side (ExoPlayer / Media3 `DataSource`) | Optional `foc-media` / `foc-ffi` loopback `127.0.0.1` HTTP `Range` server + FRC-0120 FEE AES-256-GCM chunk decryption |

---

## Planning Documents Index

1. [**01 — Architecture, Crates & Constraints**](docs/01-architecture.md)
   Crate boundaries, pure-Rust dependency choices for `armv7-unknown-linux-gnueabi`, `Config` parameters, `CdnPolicy`, and error taxonomy.
2. [**02 — Provider Discovery, Scoring & Multi-SP Striping**](docs/02-discovery-and-striping.md)
   Solidity ABI decoding for `ServiceProviderRegistry`, parallel piece probing, Delegated Routing v1, `EndpointStats` math, `TransferScheduler`, and `ExtentCoordinator` state machines.
3. [**03 — Cryptographic Integrity, Hybrid Storage & FBL**](docs/03-integrity-storage-and-fbl.md)
   FRC-0069 `PieceCIDv2` Fr32 Merkle algorithm, pure-Rust `DiskStore` + TV-safe `SparseArenaStore`, `SeekablePiece`, `CarV1`, and `FblSession`.
4. [**04 — C FFI & LG webOS (`webos-openfilebot`) Integration**](docs/04-ffi-and-webos-integration.md)
   Handle-based C ABI, linking into `libhaven_native.so`, Mode A (`FocByteSource`) vs. Mode B (full native decrypt + loopback HTTP server), and WSLC `webos-dev` cross-compilation.
5. [**05 — Phased Implementation Roadmap & Verification**](docs/05-implementation-roadmap.md)
   Step-by-step milestones (`M0`–`M6`), shared test vectors, adversarial chaos tests, and live Calibration multi-SP benchmark targets.
