pub mod block_map;
pub mod config;
pub mod registry;
pub mod remote;
pub mod routing;
pub mod scheduler;
pub mod stats;
pub mod store;

use config::{Config, PieceRef, SpaceInfo, StoragePolicy};
use registry::FilecoinRegistry;
use remote::{FetchError, RemoteStore};
use scheduler::{TransferControl, TransferScheduler};
use stats::EndpointStats;
use std::sync::Arc;
use store::{DiskStore, SparseArenaStore};

// Re-export priority under config path used by docs
pub use scheduler::TransferPriority;

pub struct FocCache {
    config: Config,
    stats: Arc<EndpointStats>,
    registry: Arc<FilecoinRegistry>,
    scheduler: Arc<TransferScheduler>,
    remote: RemoteStore,
    disk: Option<DiskStore>,
    arena: Arc<SparseArenaStore>,
}

impl FocCache {
    pub fn new(config: Config) -> Result<Self, String> {
        config.validate()?;
        let stats = Arc::new(EndpointStats::new());
        let registry = Arc::new(FilecoinRegistry::new(config.clone(), stats.clone()));
        let scheduler = Arc::new(TransferScheduler::new(config.max_global_streams, config.reserved_foreground_streams)?);
        let remote = RemoteStore::new(config.clone(), stats.clone(), registry.clone(), scheduler.clone());
        let disk = match (&config.cache_dir, config.storage_policy) {
            (_, StoragePolicy::MemoryOnly) => None,
            (Some(dir), _) => Some(DiskStore::open(dir, config.disk_quota_bytes, config.block_ttl)?),
            (None, _) => None,
        };
        let arena = Arc::new(SparseArenaStore::new(config.ram_arena_max_bytes));
        Ok(Self { config, stats, registry, scheduler, remote, disk, arena })
    }

    pub fn stats(&self) -> &Arc<EndpointStats> {
        &self.stats
    }
    pub fn registry(&self) -> &Arc<FilecoinRegistry> {
        &self.registry
    }

    fn use_arena_for(&self, size: u64) -> bool {
        match self.config.storage_policy {
            StoragePolicy::MemoryOnly => true,
            StoragePolicy::Hybrid { max_disk_piece_bytes } => size > max_disk_piece_bytes || self.disk.is_none(),
            StoragePolicy::DiskFirst => self.disk.is_none(),
        }
    }

    pub fn exists(&self, piece_cid: &str) -> bool {
        self.disk.as_ref().map(|d| d.has_block(piece_cid)).unwrap_or(false)
    }

    pub fn cached_piece_cids(&self) -> Vec<String> {
        self.disk.as_ref().map(|d| d.cached_cids()).unwrap_or_default()
    }

    pub fn space(&self) -> SpaceInfo {
        self.disk
            .as_ref()
            .map(|d| d.space())
            .unwrap_or(SpaceInfo { total_pieces: 0, quota_max_bytes: self.config.disk_quota_bytes, quota_used_bytes: 0 })
    }

    pub fn remove(&self, piece_cid: &str) -> bool {
        self.arena.remove(piece_cid);
        self.disk.as_ref().map(|d| d.remove(piece_cid)).unwrap_or(false)
    }

    pub fn clear(&self) {
        if let Some(d) = &self.disk {
            d.clear();
        }
    }

    pub fn on_network_changed(&self) {
        self.stats.on_network_changed();
        self.registry.on_network_changed();
    }

    /// True when the piece is already fully cached locally.
    pub fn has_complete_content(&self, piece_cid: &str) -> bool {
        self.exists(piece_cid)
    }

    /// Local-first get: disk hit returns immediately; otherwise fetch, verify, install.
    pub async fn get(&self, piece_ref: &PieceRef) -> Result<Vec<u8>, FetchError> {
        self.get_with_priority(piece_ref, TransferPriority::Foreground).await
    }

    /// Background warm-up (same path, Background priority).
    pub async fn fetch(&self, piece_ref: &PieceRef) -> Result<(), FetchError> {
        let _ = self.get_with_priority(piece_ref, TransferPriority::Background).await?;
        Ok(())
    }

    async fn get_with_priority(
        &self,
        piece_ref: &PieceRef,
        priority: TransferPriority,
    ) -> Result<Vec<u8>, FetchError> {
        // Local-first
        if let Some(disk) = &self.disk {
            if !self.use_arena_for(piece_ref.size) {
                if let Some(bytes) = disk.get(&piece_ref.piece_cid) {
                    // Verify cached bytes when required (fail-closed: corrupt cache is dropped)
                    if self.verify_cached(piece_ref, &bytes) {
                        return Ok(bytes);
                    } else {
                        disk.remove(&piece_ref.piece_cid);
                    }
                }
            }
        }
        let bytes = self.remote.fetch_piece(piece_ref, priority).await?;
        // Install
        if self.use_arena_for(bytes.len() as u64) {
            let block_size = self.config.logical_block_bytes() as usize;
            let nblocks = (bytes.len() + block_size - 1) / block_size.max(1);
            for i in 0..nblocks {
                let off = i * block_size;
                let end = (off + block_size).min(bytes.len());
                let _ = self.arena.put_block(&piece_ref.piece_cid, i, bytes[off..end].to_vec());
            }
        } else if let Some(disk) = &self.disk {
            disk.put(&piece_ref.piece_cid, &bytes).map_err(|e| FetchError::Http(e))?;
        }
        Ok(bytes)
    }

    fn verify_cached(&self, piece_ref: &PieceRef, bytes: &[u8]) -> bool {
        use config::PieceVerificationMode::*;
        match self.config.verification_mode {
            Off => true,
            Strict | WhenPieceCidV2 => match foc_core::piece_cid::parse_piece_cid_v2_or_null(&piece_ref.piece_cid) {
                Some(_) => foc_core::piece_cid::verify_bytes(&piece_ref.piece_cid, bytes).is_ok(),
                None => self.config.verification_mode == WhenPieceCidV2,
            },
        }
    }

    /// Positional read over local cache (SeekablePiece equivalent for cached pieces).
    pub async fn read_at(&self, piece_ref: &PieceRef, offset: u64, len: usize) -> Result<Vec<u8>, FetchError> {
        let all = self.get(piece_ref).await?;
        if offset as usize + len > all.len() {
            return Err(FetchError::Http(format!(
                "RangeOutOfBounds offset={offset} len={len} size={}",
                all.len()
            )));
        }
        Ok(all[offset as usize..offset as usize + len].to_vec())
    }

    /// Availability probe without downloading the body.
    pub async fn is_available(&self, piece_ref: &PieceRef) -> bool {
        if self.exists(&piece_ref.piece_cid) {
            return true;
        }
        if !piece_ref.provider_service_urls.is_empty() {
            return true;
        }
        self.registry
            .find_any_provider(piece_ref.chain, &piece_ref.piece_cid)
            .await
            .is_some()
    }

    pub fn new_control(&self, priority: TransferPriority) -> Arc<TransferControl> {
        TransferControl::new(priority)
    }
}
