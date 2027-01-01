//! Logical raw ciphertext reads. Partial ranges are provisional: feed them to
//! FeeRangeSource, never install them as a verified block or a Filecoin piece.
use crate::media::{BoxFut, RangeSource};
use crate::remote::FetchError;
use crate::{config::PieceRef, scheduler::TransferPriority, FocCache};
use foc_core::fbl::FblCids;
use foc_core::http_validation::is_rejected_piece_content_type;
use foc_core::{car, piece_cid};
use reqwest::{header, Client, StatusCode};
use sha2::{Digest, Sha256};
use std::{net::SocketAddrV4, sync::Arc, time::Duration};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetrievalPolicy {
    DeviceOnly,
    LocalOnly,
    LocalFirst,
    RemoteOnly,
}

/// Offline metadata for a raw encrypted block. The optional provider piece
/// wraps that block in a single-frame CARv1; its size includes the framing.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RawContentRef {
    pub encrypted_root_cid: String,
    pub logical_size: u64,
    pub car_piece: Option<PieceRef>,
}

struct VerifiedCar {
    bytes: Vec<u8>,
    payload: usize,
}

impl VerifiedCar {
    fn parse(bytes: Vec<u8>, piece: &PieceRef, root: &[u8], size: u64) -> Result<Self, FetchError> {
        let invalid =
            || FetchError::Integrity("single-block CAR does not match content metadata".into());
        let total = bytes.len() as u64;
        if piece.size != 0 && piece.size != total {
            return Err(invalid());
        }
        piece_cid::verify_bytes(&piece.piece_cid, &bytes).map_err(|_| invalid())?;
        let header = car::read_car_header(&bytes).ok_or_else(invalid)?;
        if header.roots.len() != 1 || header.roots[0] != root {
            return Err(invalid());
        }
        let first = header.first_frame_offset;
        let frame = car::read_frame_header_at(&bytes[first as usize..], first, total)
            .ok_or_else(invalid)?;
        let payload = frame.payload_offset as usize;
        if frame.end_offset != total
            || total - frame.payload_offset != size
            || frame.cid.byte_len != root.len()
            || &bytes[payload - root.len()..payload] != root
            || Sha256::digest(&bytes[payload..])[..] != root[4..]
        {
            return Err(invalid());
        }
        Ok(Self { bytes, payload })
    }

    fn range(&self, offset: u64, len: usize) -> Vec<u8> {
        // Called only after RawContentReader validates the logical interval.
        let at = self.payload + offset as usize;
        self.bytes[at..at + len].to_vec()
    }
}

/// Lazy per-reader acquisition. Never call FocCache::get here: that would
/// let a RemoteOnly verification silently reuse local bytes.
struct ProviderCar {
    cache: Arc<FocCache>,
    piece: PieceRef,
    root: Vec<u8>,
    size: u64,
    verified: tokio::sync::OnceCell<VerifiedCar>,
}

impl RangeSource for ProviderCar {
    fn length(&self) -> BoxFut<'_, Result<u64, FetchError>> {
        Box::pin(async { Ok(self.size) })
    }

    fn read_at(&self, offset: u64, len: usize) -> BoxFut<'_, Result<Vec<u8>, FetchError>> {
        Box::pin(async move {
            let car = self
                .verified
                .get_or_try_init(|| async {
                    let bytes = self
                        .cache
                        .remote()
                        .fetch_piece(&self.piece, TransferPriority::Foreground)
                        .await?;
                    let (piece, root, size) = (self.piece.clone(), self.root.clone(), self.size);
                    tokio::task::spawn_blocking(move || {
                        VerifiedCar::parse(bytes, &piece, &root, size)
                    })
                    .await
                    .map_err(|e| FetchError::Http(e.to_string()))?
                })
                .await?;
            Ok(car.range(offset, len))
        })
    }
}

impl FocCache {
    /// Build a ciphertext RangeSource for FeeRangeSource::open. No provider
    /// discovery, size probe or gateway I/O is performed during preparation.
    pub async fn open_raw_content(
        self: &Arc<Self>,
        content: &RawContentRef,
        policy: RetrievalPolicy,
        gateways: &[LanGateway],
    ) -> Result<RawContentReader, FetchError> {
        let mut reader =
            RawContentReader::new(&content.encrypted_root_cid, content.logical_size, policy)?;
        if matches!(
            policy,
            RetrievalPolicy::LocalOnly | RetrievalPolicy::LocalFirst
        ) {
            reader.gateways.extend_from_slice(gateways);
        }
        let Some(piece) = content.car_piece.clone() else {
            return Ok(reader);
        };
        let root =
            FblCids::decode(&reader.root).map_err(|e| FetchError::Integrity(e.to_string()))?;
        let size = reader.size;
        if policy != RetrievalPolicy::RemoteOnly && self.disk.is_some() {
            let (cache, reference, expected) = (self.clone(), piece.clone(), root.clone());
            let cached = tokio::task::spawn_blocking(move || {
                let bytes = cache.disk.as_ref()?.get(&reference.piece_cid)?;
                Some(VerifiedCar::parse(bytes, &reference, &expected, size))
            })
            .await
            .map_err(|e| FetchError::Http(e.to_string()))?;
            match cached {
                Some(Ok(car)) => {
                    reader.device_car = Some(car);
                    return Ok(reader);
                }
                Some(Err(e)) => reader.local_error = Some(e.to_string()),
                None => {}
            }
        }
        if matches!(
            policy,
            RetrievalPolicy::LocalFirst | RetrievalPolicy::RemoteOnly
        ) {
            reader.provider_car = Some(ProviderCar {
                cache: self.clone(),
                piece,
                root,
                size,
                verified: Default::default(),
            });
        }
        Ok(reader)
    }
}

/// One explicitly configured trusted gateway. No hostnames, proxies or redirects.
#[derive(Clone)]
pub struct LanGateway {
    addr: SocketAddrV4,
    client: Client,
}

fn http(err: reqwest::Error) -> FetchError {
    FetchError::Http(err.without_url().to_string())
}

impl LanGateway {
    pub fn new(addr: SocketAddrV4, timeout: Duration) -> Result<Self, FetchError> {
        if !(addr.ip().is_private() || addr.ip().is_loopback())
            || addr.port() == 0
            || timeout.is_zero()
        {
            return Err(FetchError::Unavailable(
                "invalid LAN endpoint or timeout".into(),
            ));
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(http)?;
        Ok(Self { addr, client })
    }

    async fn fetch(
        &self,
        root: &str,
        size: u64,
        start: u64,
        len: usize,
    ) -> Result<Vec<u8>, FetchError> {
        // The caller checked the half-open interval, including overflow and empty reads.
        let last = start + len as u64 - 1;
        let mut response = self
            .client
            .get(format!("http://{}/ipfs/{root}?format=raw", self.addr))
            .header(header::ACCEPT, "application/vnd.ipld.raw")
            .header(header::RANGE, format!("bytes={start}-{last}"))
            .header(header::ACCEPT_ENCODING, "identity")
            .send()
            .await
            .map_err(http)?;
        let headers = response.headers();
        match response.status() {
            StatusCode::NOT_FOUND => {
                return Err(FetchError::Unavailable("LAN block absent".into()))
            }
            StatusCode::PARTIAL_CONTENT => {
                let expected = format!("bytes {start}-{last}/{size}");
                if headers.get_all(header::CONTENT_RANGE).iter().count() != 1
                    || !headers[header::CONTENT_RANGE]
                        .as_bytes()
                        .eq_ignore_ascii_case(expected.as_bytes())
                {
                    return Err(FetchError::Integrity("incorrect LAN Content-Range".into()));
                }
            }
            StatusCode::OK
                if start == 0
                    && len as u64 == size
                    && !headers.contains_key(header::CONTENT_RANGE) => {}
            status => {
                return Err(FetchError::Http(format!(
                    "unexpected LAN response {status}"
                )))
            }
        }
        if headers
            .get_all(header::CONTENT_ENCODING)
            .iter()
            .any(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"))
            || headers.get_all(header::CONTENT_TYPE).iter().any(|v| {
                v.to_str()
                    .map_or(true, |s| is_rejected_piece_content_type(Some(s)))
            })
            || response.content_length().is_some_and(|n| n != len as u64)
        {
            return Err(FetchError::Integrity("invalid LAN representation".into()));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(http)? {
            if chunk.len() > len - bytes.len() {
                return Err(FetchError::Integrity("oversized LAN range".into()));
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.len() != len {
            return Err(FetchError::Integrity("truncated LAN range".into()));
        }
        Ok(bytes)
    }
}

/// Only raw CIDv1 SHA-256 roots. Size comes from trusted offline metadata.
pub struct RawContentReader {
    root: String,
    digest: [u8; 32],
    size: u64,
    policy: RetrievalPolicy,
    device: Option<Arc<[u8]>>,
    device_car: Option<VerifiedCar>,
    provider_car: Option<ProviderCar>,
    local_error: Option<String>,
    gateways: Vec<LanGateway>,
    remote: Option<Arc<dyn RangeSource>>,
}

impl RawContentReader {
    pub fn new(root: &str, size: u64, policy: RetrievalPolicy) -> Result<Self, FetchError> {
        let invalid = || FetchError::Integrity("expected canonical raw SHA-256 CIDv1".into());
        if root.len() != 59 {
            return Err(invalid());
        }
        let cid = FblCids::decode(root).map_err(|_| invalid())?;
        if !cid.starts_with(&[1, 0x55, 0x12, 32])
            || FblCids::encode(&cid).map_err(|_| invalid())? != root
        {
            return Err(invalid());
        }
        let digest = cid[4..].try_into().map_err(|_| invalid())?;
        Ok(Self {
            root: root.into(),
            digest,
            size,
            policy,
            device: None,
            device_car: None,
            provider_car: None,
            local_error: None,
            gateways: Vec::new(),
            remote: None,
        })
    }

    pub fn with_device(mut self, bytes: Arc<[u8]>) -> Result<Self, FetchError> {
        if self.policy != RetrievalPolicy::RemoteOnly {
            self.check(&bytes, self.size)?;
            self.device = Some(bytes);
        }
        Ok(self)
    }

    pub fn with_gateway(mut self, gateway: LanGateway) -> Self {
        self.gateways.push(gateway);
        self
    }

    /// Supply a lazy, remote-only logical ciphertext source, never a CAR source.
    pub fn with_remote(mut self, remote: Arc<dyn RangeSource>) -> Self {
        if matches!(
            self.policy,
            RetrievalPolicy::LocalFirst | RetrievalPolicy::RemoteOnly
        ) {
            self.remote = Some(remote);
            self.provider_car = None;
        }
        self
    }

    fn check(&self, bytes: &[u8], expected: u64) -> Result<(), FetchError> {
        if bytes.len() as u64 != expected {
            return Err(FetchError::Integrity("wrong ciphertext length".into()));
        }
        if expected == self.size && Sha256::digest(bytes)[..] != self.digest {
            return Err(FetchError::Integrity("raw block CID mismatch".into()));
        }
        Ok(())
    }

    async fn read(&self, start: u64, len: usize) -> Result<Vec<u8>, FetchError> {
        if start > self.size || len as u64 > self.size - start {
            return Err(FetchError::Unavailable("outside ciphertext bounds".into()));
        }
        if len == 0 {
            return Ok(Vec::new());
        }
        if let Some(local) = &self.device {
            return Ok(local[start as usize..start as usize + len].to_vec());
        }
        if let Some(car) = &self.device_car {
            return Ok(car.range(start, len));
        }
        if let Some(car) = self.provider_car.as_ref().and_then(|p| p.verified.get()) {
            return Ok(car.range(start, len));
        }
        let mut last = match &self.local_error {
            Some(detail) => FetchError::Integrity(detail.clone()),
            None => FetchError::Unavailable("no eligible source has this range".into()),
        };
        if matches!(
            self.policy,
            RetrievalPolicy::LocalOnly | RetrievalPolicy::LocalFirst
        ) {
            for gateway in &self.gateways {
                match gateway.fetch(&self.root, self.size, start, len).await {
                    Ok(bytes) => match self.check(&bytes, len as u64) {
                        Ok(()) => return Ok(bytes),
                        Err(e) => last = e,
                    },
                    Err(FetchError::Cancelled) => return Err(FetchError::Cancelled),
                    Err(e) if !matches!(last, FetchError::Integrity(_)) => last = e,
                    Err(_) => {}
                }
            }
        }
        if let Some(provider) = &self.provider_car {
            return provider.read_at(start, len).await;
        }
        if let Some(remote) = &self.remote {
            let bytes = remote.read_at(start, len).await?;
            self.check(&bytes, len as u64)?;
            return Ok(bytes);
        }
        Err(last)
    }
}

impl RangeSource for RawContentReader {
    fn length(&self) -> BoxFut<'_, Result<u64, FetchError>> {
        Box::pin(async { Ok(self.size) })
    }

    fn read_at(&self, offset: u64, len: usize) -> BoxFut<'_, Result<Vec<u8>, FetchError>> {
        Box::pin(self.read(offset, len))
    }
}
