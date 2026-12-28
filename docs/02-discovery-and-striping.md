# 02 — Provider Discovery, Endpoint Scoring & Multi-SP Striping

This document specifies the network discovery, endpoint profiling, concurrency scheduling, and adaptive multi-provider HTTP `Range` striping algorithms in `foc-core` and `foc-cache`.

---

## 1. Writer-Independent On-Chain SP Discovery (`FilecoinRegistry` + `FilecoinAbi`)

### 1.1 Why Paginated `getProvidersByProductType` Replaces N+1 `eth_call`s
In `webos-openfilebot` today, `StorageHosts` calls `getApprovedProviders(0, 100)` on a view contract and then fires ~50 separate `getProviderWithProduct(id, 0)` JSON-RPC requests in parallel, timing out after 8 seconds on high-latency links and falling back to an empty SP list (FilBeam only).

Instead, matching `@filoz/synapse-core` and `foc-local-first-android`, `foc-local-first-rs` queries **`ServiceProviderRegistry.getProvidersByProductType(uint8 productType, bool onlyActive, uint256 offset, uint256 limit)`** directly:

| Parameter / Constant | Value |
|---|---|
| Function signature | `getProvidersByProductType(uint8,bool,uint256,uint256)` |
| 4-byte selector | `0x6ba44226` |
| `productType` | `0` (`PDP` — Proof of Data Possession) |
| `onlyActive` | `true` (`1`) |
| `limit` (page size) | `50` (loop until `hasMore == false`, typically 1–2 RPC calls total!) |
| Mainnet RPC & Registry | `https://api.node.glif.io/rpc/v1` — `0xf55dDbf63F1b55c3F1D4FA7e339a68AB7b64A5eB` |
| Calibration RPC & Registry | `https://api.calibration.node.glif.io/rpc/v1` — `0x839e5c9988e4e9977d40708d0094103c0839Ac9D` |

### 1.2 Exact Return Tuple Layout (`FilecoinAbi`)
The `eth_call` returns a single dynamic ABI tuple `(ProviderWithProduct[] providers, bool hasMore)` where each `ProviderWithProduct` is:
```solidity
struct ProviderWithProduct {
    uint256 providerId;
    ProviderInfo providerInfo;        // (address serviceProvider, address payee, string name, string description, bool isActive)
    Product product;                  // (uint8 productType, string[] capabilityKeys, bool isActive)
    bytes[] productCapabilityValues;  // parallel to capabilityKeys; "serviceURL" -> UTF-8 bytes of "https://..."
}
```
Decoding rules in `foc-core::abi`:
1. Enforce hard bounds (`MAX_ITEMS = 1_000_000`, `MAX_OFFSET = 1_000_000_000`, strict slice bounds checks, no `unwrap()` panics on malformed RPC data).
2. Zip `product.capabilityKeys` with `productCapabilityValues`; extract `"serviceURL"` as UTF-8, trim trailing `/`, reject blank URLs, non-`http(s)://` schemes, `localhost`, and `127.0.0.1`.
3. Cache the decoded `Vec<Provider>` per `FocChain` in memory **and** persist a timestamped JSON cache file (`{cache_dir}/registry-{chain}.json`) with `registry_cache_ttl` (default **7 days**). On startup or RPC failure, stale-if-error fallback uses the last persisted registry snapshot rather than returning `[]`.

---

## 2. Reactive Per-Piece SP Probing (`FilecoinRegistry::discover_providers`)

Given `(chain, piece_cid)` when `PieceRef.provider_service_urls` is empty:

1. **Resolution Cache (`piece_cache`):**
   - Keyed by `(chain, piece_cid)`.
   - Positive hits (`providers.len() > 0`) live for `piece_resolution_ttl` (**5 minutes**), ordered by `EndpointStats::rank_urls`.
   - Negative hits (`providers.is_empty()`) live for `negative_piece_resolution_ttl` (**30 seconds**) and are recorded **only** if probes ran to normal completion or timeout — **never** if the downstream consumer cancelled early (preventing negative-cache poisoning).
   - **Partial vs. Complete flag:** An availability probe (`target_providers = 1`) stops at the first `200 OK` and caches `complete = false`. A later download (`target_providers >= 2`) ignores an incomplete 1-SP cache entry and runs a full fanout so multi-SP striping gets all serving copies.

2. **Streaming `HEAD` Fanout (`discover_providers`):**
   - Pre-ranks all active registry SPs via `EndpointStats::rank_urls` so historically fast, warm SPs are probed in the first semaphore wave (`probe_concurrency = 16`).
   - Sends `HEAD {service_url}/piece/{piece_cid}` with `Accept-Encoding: identity` using a dedicated probe HTTP client capped to `probe_timeout` (**8 seconds** connect + read + total call deadline).
   - Validates headers via `validate_piece_response_headers`:
     - Status `2xx` (`200 OK`).
     - `Content-Type` NOT in `text/html`, `text/plain`, `text/xml`, `application/xhtml+xml`, `application/json`, `application/xml` (defeating parked domains and misconfigured reverse proxies that answer `200 text/html` in 20 ms!).
     - `Content-Encoding` absent or `identity`.
     - If `piece_cid` is `PieceCIDv2` and `Content-Length` is present, `Content-Length == parsed_cid.raw_size`.
   - **Zero-Barrier Streaming Emission:** The instant SP #1 passes validation, `EndpointStats::record_header_success` updates its RTT and emits it over an `mpsc::Receiver<String>` to `ExtentCoordinator`. Downloading begins at **$t = 0$** while SPs #2..#50 continue probing in the background and dynamically join the active stripe pool as they answer!
   - Non-serving statuses: `404`/`410` are silently ignored (normal — that SP does not store this piece); `429` records rate-limit backoff; `5xx` or network timeout records transient failure backoff.

---

## 3. FilBeam EIP-55 Subdomain & `CdnPolicy`

### 3.1 EIP-55 Checksummed Subdomain (`foc-core::eip55`)
FilBeam addresses pieces by the uploading wallet's per-account subdomain:
- Mainnet: `https://{eip55_wallet}.filbeam.io/{piece_cid}`
- Calibration: `https://{eip55_wallet}.calibration.filbeam.io/{piece_cid}`

FilBeam rejects all-lowercase addresses with `HTTP 400 Invalid address`. `foc-core::eip55::to_checksum_address` validates `^0x[0-9a-fA-F]{40}$`, hashes the lowercase 40-char ASCII hex with `sha3::Keccak256`, and uppercases hex nibble `i` iff nibble `i` of the Keccak digest is $\ge 8$.

### 3.2 `CdnPolicy` Scheduling Rules
If `PieceRef.cdn_enabled == false` or `wallet_address == None`, FilBeam is **never** contacted. When `cdn_enabled == true`:
- `CdnPolicy::Disabled`: Never contact FilBeam.
- `CdnPolicy::FallbackOnly` (**Default**): Try Direct SP `/piece` (and `/ipfs` if `ipfs_indexed`) first; contact FilBeam only if all free endpoints fail or none exist.
- `CdnPolicy::LatencyAssist`: For interactive `Foreground` small-piece single-stream reads, race FilBeam after `cdn_latency_assist_delay` (**500 ms**) if no SP has answered headers yet; keep FilBeam out of bulk multi-SP striping and background prefetches.
- `CdnPolicy::BulkAllowed`: Include FilBeam immediately in both probes and multi-SP striping.

---

## 4. IPFS Delegated Routing v1 (`ProviderResolver`)

For unsealed `rootCid`-only items or `ipfs_indexed` datasets:
1. Candidate pool combines:
   - Explicit SP `/ipfs/{root_cid}?format=raw` endpoints (if `provider_service_urls` known).
   - Configured `trustless_gateways` (`https://trustless-gateway.link`, `https://ipfs.io`).
   - Dynamic origins from `GET {routing_endpoint}/routing/v1/providers/{cid}` (`Accept: application/json`), handling both `{"Providers": [...]}` JSON and newline-delimited JSON, filtering to `transport-ipfs-gateway-http` / `transport-http`, and parsing multiaddrs (`/dns4/.../tcp/443/https`, `/ip4/.../tcp/8080/http`) into clean origins.
2. Note on raw vs. `dag-pb` roots: when retrieving a raw block or CAR via `/ipfs/`, append `?format=raw` for `0x55` raw roots (or `Accept: application/vnd.ipld.car` when fetching full UnixFS DAGs for local CAR indexing/verification). IPFS gateway responses are single-streamed (never byte-range-striped against `/piece/` CAR endpoints because gateway framing bytes can differ from padded Curio piece CARs).

---

## 5. Per-Origin Profiler (`EndpointStats`)

Keyed by normalized origin (`scheme://host[:non_default_port]`):

### 5.1 Tracked Metrics & Priors
| Metric | Initial Prior | Update Rule |
|---|---|---|
| `cold_header_ms` | `220.0 ms` | EWMA ($\alpha = 0.35$) when connection is cold |
| `warm_header_ms` | `75.0 ms` (or `0.45 * cold`) | EWMA ($\alpha = 0.35$) when active HTTP/2+ stream or idle $\le 30\text{ s}$ |
| `goodput_bps` | `2.0 MiB/s` | Size-weighted EWMA ($\alpha = 0.40 \times \text{clamp}(\text{bytes} / 128\text{ KiB}, 0.08, 1.0)$) with idle exponential decay ($\tau = 120\text{ s}$) back toward `2.0 MiB/s` |
| `range_capability` | `Unknown` | `Verified206` on valid `206`; `Unsupported200` (10 min TTL) if server answers sub-range `Range:` with `200 OK` |
| `protocol_hint` | `Unknown` | `Http1_1` vs `Http2Plus` from HTTP response version |
| `backoff_until_ms` | `0` | `429` (`Retry-After` or $1\text{ s} \cdot 2^k \le 60\text{ s}$); `5xx`/timeout ($400\text{ ms} \cdot 2^k \le 20\text{ s}$); solo corruption ($120\text{ s}$ probation) |

### 5.2 Selection Score
Lower score wins for reference size $B$ (default `1,040,384` bytes):
$$\text{score}(u, B) = T_{\text{start}}(u) + \frac{1000 \cdot B}{\hat{G}(u)} + I_{\text{backoff}}(60{,}000 + T_{\text{backoff\_rem}}) + 500 \cdot N_{\text{fail}} + 1{,}500 \cdot N_{\text{suspect}} + 50{,}000 \cdot N_{\text{corrupt}}$$
When `ExtentCoordinator` chooses among origins during striping, it adds a concurrency spread penalty of `+450.0 * active_streams_on_origin` so distinct idle SPs are preferred before opening a 2nd or 3rd stream (`max_streams_per_provider = 3`) on the same origin, and **never** opens a 2nd stream on an origin until `range_capability == Verified206`.

---

## 6. Global Concurrency & Priority Preemption (`TransferScheduler`)

- Enforces `max_global_streams` across all concurrent piece transfers in a `FocCache` instance, reserving `reserved_foreground_streams` exclusively for `TransferPriority::Foreground` (interactive playback, seeking, `PrepareFile`).
- `TransferPriority::Background` (e.g., `FblSession` background leaf prefetch or `cache.fetch()` warm-up) can use at most `max_global_streams - reserved_foreground_streams` permits.
- **Live Priority Promotion:** If a background leaf prefetch is already queued or running when the TV player crosses into that leaf (`Foreground`), `NetworkStore` attaches the foreground caller to the existing `InflightTransfer` and promotes `TransferControl` to `Foreground` in place — immediately moving any queued waiters into the foreground queue and upgrading active permits without restarting or duplicating HTTP connections.
- **Primary vs. Opportunistic Permits:** `RemoteStore` acquires **1 guaranteed primary permit** via `scheduler.acquire(control).await`; `ExtentCoordinator` acquires streams `2..K` non-blockingly via `scheduler.try_acquire(priority)` so multi-SP fanout scales elastically when capacity is free and yields gracefully under load.

---

## 7. Adaptive Multi-Source Striping (`LogicalBlockMap` & `ExtentCoordinator`)

Activated when `enable_multi_source == true` and `known_piece_bytes >= min_stripe_bytes` (`1,040,384` bytes).

### 7.1 `LogicalBlockMap` Invariants
- **Fr32 Subtree Alignment:** Each logical block has size:
  $$S_{\text{block}} = 127 \times 2^{\text{logical\_block\_shift}} \text{ bytes}$$
  At default `logical_block_shift = 13`, $S_{\text{block}} = 127 \times 8{,}192 = 1{,}040{,}384\text{ bytes}$ ($\approx 1.04\text{ MiB}$), which equals $32{,}768$ Fr32 32-byte leaves — an **exact height-15 binary Merkle subtree** in FRC-0069 `PieceCIDv2`.
- **Atomic Block State Machine:**
  ```mermaid
  stateDiagram-v2
      [*] --> Unclaimed
      Unclaimed --> InFlight : claim_unclaimed_run / transfer_suffix
      InFlight --> Unclaimed : release_worker_blocks (abort / stall tail release)
      InFlight --> Committing : try_commit_block (subtree hashed outside lock)
      Unclaimed --> Committing : hedge worker wins race
      Committing --> Committed : positional write succeeded
      Committing --> Unclaimed : I/O error
  ```
- **Single-Writer Guarantee:** Only the worker winning the CAS transition into `Committing` writes `[block_offset, block_offset + block_len)` to the backing store. Any losing hedge or overlap stream drops its bytes in RAM and increments `duplicate_bytes`.

### 7.2 `ExtentCoordinator` 50 ms Event-Driven Control Loop
Wakes immediately on worker progress/completion, newly discovered SPs from `FilecoinRegistry`, priority promotions, or `SeekablePiece` urgent demand tickets (with a 50 ms fallback tick):

1. **Abort Redundant Workers:** Any worker whose remaining `[current_block, assigned_end)` is already `Committed` aborts its HTTP stream immediately.
2. **Empirical Marginal-Goodput Scaling:**
   - Starts at `target_streams = initial_active_streams` (default `4`).
   - Every `200 ms` window, measures aggregate goodput across active workers. When all `target_streams` slots are busy and `target_streams < max_streams_per_piece`, increments `target_streams` by 1 and checks the next window: if aggregate goodput rises by $\ge 12\%$ (`MIN_MARGINAL_GOODPUT_GAIN`), keeps scaling; otherwise marks the downlink `goodput_saturated = true` and stops opening extra streams.
3. **Urgent Seek / Reader Demand Preemption (`SeekablePiece`):**
   - Collects uncommitted blocks overlapping `TransferControl::snapshot_demands()` (e.g. MP4 `moov` atom at the end of a file, CAR DAG-PB tail directory, or user timeline scrub).
   - Allows up to `+2` extra demand stream slots (`<= max_streams_per_piece`), truncates unstarted worker tails covering the demanded block (`compare_exchange` on `assigned_end_exclusive` + `release_worker_blocks` with **zero wasted bytes**), and launches a nimble `2-block` extent starting right at `demand_block`.
   - Also caps block `0`'s initial extent to `2` blocks (`~2.08 MiB`) when interactive demand is active so a slow initial SP never monopolizes blocks `0..11`.
4. **Unclaimed Run Assignment & Transport-Aware Extent Sizing:**
   - Biases block claiming forward from `demand_cursor_byte` (wrapping around to `0` once the tail ahead of the playhead is claimed).
   - Caps extent size to `fair_share = ceil(remaining_blocks / target_streams)` bounded by `12` blocks on HTTP/1.1 (`~12.5 MiB`, keeping range lifetimes short) or `24` blocks on HTTP/2+.
5. **Completion-Time-Aware Suffix Splitting (No Unclaimed Blocks Left):**
   - When an idle/newly-discovered fast SP $j$ is available and all blocks are `InFlight`, evaluates active workers $w$ using **harmonic pace blending** (`s/byte` blending live stream rate with `EndpointStats` prior so a fast prior never masks a slow live socket).
   - Solves the continuous equal-completion split point balancing remaining time on $w$ against startup + transfer time on $j$:
     $$x^* = \frac{R_w \cdot (B_{\text{rem}} + R_j \cdot T_{\text{start}, j})}{R_w + R_j}$$
   - Tests candidate block boundaries around $x^*$ and midpoint; if $\max(T_w, T_j) < T_{\text{keep}} - \text{split\_benefit\_margin}$ (`100 ms`), atomically shrinks $w$'s `assigned_end_exclusive` and transfers `[split_block, old_end)` to worker $j$ via `LogicalBlockMap::transfer_suffix`. When $w$ finishes `split_block - 1`, $w$ closes its stream cleanly.
6. **Selective Hedging (Bounded by `max_duplicate_byte_fraction = 5%`, floor 1 block):**
   - **Urgent Demand Hedge:** If an interactive reader is blocked on `demand_block` for $\ge 400\text{ ms}$ with either no progress or $> 400\text{ ms}$ predicted remaining time, launches a 1-block hedge on a distinct healthy SP immediately.
   - **Stall Hedge:** If a worker makes zero byte progress for `stall_timeout` (`2 s` foreground, `3 s` background), releases its unstarted tail `[cur + 1, end)` back to `Unclaimed` (0 duplicate bytes), launches a 1-block hedge for `cur` on a different origin, and aborts the stuck socket if frozen for $\ge 2 \times \text{stall\_timeout}$.
   - **Endgame Straggler Hedge:** When `0` unclaimed blocks remain and a straggler on its final block has predicted remaining time $> 1.5 \times T_{\text{alt}}$ (foreground) saving $> 100\text{ ms}$, hedges that final block on the fast alternate SP.

### 7.3 Stage 3.4 Multi-Source Integrity Mismatch Recovery
When all blocks commit, `LogicalBlockMap::reconstruct_piece_root` folds the inline block subtree hashes into the whole-piece Fr32 root in $< 1\text{ ms}$ without re-reading disk:
- If it matches `ParsedPieceCidV2.expected_root`: download succeeds (`verified_by_retriever = true`).
- If it mismatches:
  - **1 contributor:** Attributable corruption! Calls `EndpointStats::record_solo_corruption(culprit)` (120 s probation + `+50,000` score penalty) and falls back to remaining SPs.
  - **$\ge 2$ contributors:** Unattributed mismatch (do **not** falsely ban honest SPs!). Marks contributors mildly suspect (`+1,500`), ranks non-contributors first followed by contributors one-by-one, and runs single-provider whole-piece verified recovery (`download_single_stream_reactive`) so the first honest SP recovers the piece cleanly while any corrupt SP fails solo verification and is isolated.
- **Range-Unsupported (`200 OK`) Fallback:** If every serving SP ignored `Range:` with `200 OK`, `ExtentCoordinator` marks them `Unsupported200` and exits cleanly to `RemoteStore`, which immediately downloads and verifies the whole `200 OK` body via `download_single_stream_reactive` before touching metered FilBeam CDN.
