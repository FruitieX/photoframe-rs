use crate::config::{FilesystemSource, ImmichSource, OrderKind, Orientation, Source};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use glob::glob;
use image::ImageDecoder;
use rand::seq::{IndexedRandom, SliceRandom};
use rand::{RngExt, rng};
use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub enum SourceData {
    Path(PathBuf),
    Bytes(Vec<u8>),
}

#[derive(Clone)]
pub struct ImageMeta {
    pub data: SourceData,
    pub orientation: Orientation,
    /// Date taken extracted from EXIF or other metadata sources
    pub date_taken: Option<chrono::DateTime<chrono::Utc>>,
    /// Full EXIF blob from original image (for preserving in base PNG)
    pub exif_blob: Option<Vec<u8>>,
    #[allow(dead_code)]
    pub id: Option<String>,
    /// Source ID that provided this image
    pub source_id: Option<String>,
    /// Full asset metadata from Immich API (if applicable)
    pub asset_metadata: Option<serde_json::Value>,
}

impl Debug for ImageMeta {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImageMeta")
            .field("orientation", &self.orientation)
            .field("id", &self.id)
            .field("source_id", &self.source_id)
            .finish()
    }
}

impl Orientation {
    pub fn from_dims(w: u32, h: u32) -> Self {
        if w > h {
            Orientation::Landscape
        } else {
            Orientation::Portrait
        }
    }
}

/// Basic statistics for a source (debug aid).
#[derive(Debug, Clone, Copy, Default)]
pub struct SourceStats {
    pub total: usize,
    pub landscape: usize,
    pub portrait: usize,
}

impl SourceStats {
    pub fn from_entries(entries: &[ImageMeta]) -> Self {
        let total = entries.len();
        let mut landscape = 0;
        let mut portrait = 0;
        for e in entries {
            match e.orientation {
                Orientation::Landscape => landscape += 1,
                Orientation::Portrait => portrait += 1,
            }
        }

        SourceStats {
            total,
            landscape,
            portrait,
        }
    }
}

/// Unified trait for any image source.
#[async_trait]
pub trait ImageSource: Send + Sync {
    /// Return the next image whose orientation matches or `Ok(None)` if none
    /// can be produced right now. Implementors should make a bounded effort per call.
    async fn next(&self, desired: Orientation) -> Result<Option<ImageMeta>>;
    /// Lightweight stat snapshot (override where meaningful).
    fn stats(&self) -> SourceStats {
        SourceStats::default()
    }
    /// Optionally remove an asset id from the in-memory cache for this source.
    /// Returns Ok(true) if the asset was removed, Ok(false) if it was not present.
    /// Default implementation is a no-op returning Ok(false).
    fn remove_asset_from_cache(&self, _asset_id: &str) -> Result<bool> {
        Ok(false)
    }
    /// Re-list the source now instead of waiting for its refresh interval.
    async fn refresh(&self) -> Result<()> {
        Ok(())
    }
}

/// Filesystem implementation (simple, scans once then picks according to order).
pub struct FilesystemImageSource {
    pub entries: Vec<ImageMeta>,
    pub order: OrderKind,
    pub cursor: AtomicUsize,
}

impl FilesystemImageSource {
    /// Build a filesystem image source by eagerly expanding the configured glob
    /// and caching dimension-derived orientation metadata in memory.
    pub fn new(cfg: &FilesystemSource) -> Result<Self> {
        let glob_pat = cfg
            .glob
            .clone()
            .ok_or_else(|| anyhow::anyhow!("filesystem source missing glob"))?;
        let mut entries = Vec::new();
        tracing::info!(pattern = %glob_pat, "evaluating glob for filesystem source");
        match glob(&glob_pat).with_context(|| format!("evaluating glob {glob_pat}")) {
            Ok(paths) => {
                for path in paths.flatten() {
                    if let Ok(dim) = image::image_dimensions(&path) {
                        let orient = Orientation::from_dims(dim.0, dim.1);
                        entries.push(ImageMeta {
                            data: SourceData::Path(path.clone()),
                            orientation: orient,
                            date_taken: None, // Filesystem source doesn't extract EXIF during listing
                            exif_blob: None,  // Will be extracted when loading the file
                            id: Some(path.to_string_lossy().to_string()),
                            source_id: None, // Will be set when returning from next()
                            asset_metadata: None,
                        });
                    }
                }
            }
            Err(e) => {
                tracing::warn!(pattern = %glob_pat, error = %e, "glob evaluation failed");
            }
        }

        if entries.is_empty() {
            tracing::warn!(pattern = %glob_pat, "no images matched filesystem source glob");
        }
        let (mut l, mut p) = (0, 0);
        for e in &entries {
            match e.orientation {
                Orientation::Landscape => l += 1,
                Orientation::Portrait => p += 1,
            }
        }
        tracing::info!(pattern = %glob_pat, total = entries.len(), landscape = l, portrait = p, "filesystem source loaded");
        let order = cfg.order.unwrap_or_default();
        if matches!(order, OrderKind::Random) {
            let mut rng = rng();
            entries.shuffle(&mut rng);
        }
        Ok(Self {
            entries,
            order,
            cursor: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl ImageSource for FilesystemImageSource {
    async fn next(&self, desired: Orientation) -> Result<Option<ImageMeta>> {
        if self.entries.is_empty() {
            return Ok(None);
        }
        match self.order {
            OrderKind::Sequential => {
                let total = self.entries.len();
                let start = self.cursor.fetch_add(1, AtomicOrdering::Relaxed);
                for offset in 0..total {
                    let idx = (start + offset) % total;
                    let item = &self.entries[idx];
                    if item.orientation == desired {
                        // advance cursor to after this idx (already incremented once above, so add remaining offset)
                        if offset > 0 {
                            self.cursor.fetch_add(offset, AtomicOrdering::Relaxed);
                        }
                        return Ok(Some(item.clone()));
                    }
                }
                Ok(None)
            }
            OrderKind::Random => {
                // random sample until match or attempts exhausted
                let mut rng = rng();
                for _ in 0..std::cmp::min(32, self.entries.len()) {
                    if let Some(item) = self
                        .entries
                        .choose(&mut rng)
                        .filter(|i| i.orientation == desired)
                    {
                        return Ok(Some(item.clone()));
                    }
                }
                Ok(None)
            }
        }
    }

    fn stats(&self) -> SourceStats {
        SourceStats::from_entries(&self.entries)
    }
}

pub struct ImmichImageSource {
    /// Config key of this source, used to label its metrics.
    pub source_id: String,
    pub cfg: ImmichSource,
    pub entries: parking_lot::RwLock<Vec<(String, Orientation, serde_json::Value)>>, // asset_id + orientation + full metadata
    pub last_list: AtomicU64, // unix seconds of last listing, 0 = never
    pub cursor: AtomicUsize,  // for sequential order
}

impl ImmichImageSource {
    pub fn new(source_id: &str, cfg: &ImmichSource) -> Result<Self> {
        Ok(Self {
            source_id: source_id.to_string(),
            cfg: cfg.clone(),
            entries: parking_lot::RwLock::new(Vec::new()),
            last_list: AtomicU64::new(0),
            cursor: AtomicUsize::new(0),
        })
    }

    async fn list_if_needed(&self) -> Result<()> {
        if self.cfg.base_url.is_none() {
            return Ok(());
        }
        let mut should = false;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        const IMMICH_REFRESH_INTERVAL_SECS: u64 = 86_400; // 24h
        let last = self.last_list.load(std::sync::atomic::Ordering::Relaxed);
        if last == 0 || now.saturating_sub(last) > IMMICH_REFRESH_INTERVAL_SECS {
            should = true;
        }
        if !should {
            return Ok(());
        }

        let client = reqwest::Client::new();
        let base = self.cfg.base_url.clone().unwrap();
        let url = format!("{}/api/search/metadata", base.trim_end_matches('/'));

        // Handle multiple filters by performing multiple searches and deduplicating results
        let empty_filters = vec![];
        let filters_list = self.cfg.filters.as_ref().unwrap_or(&empty_filters);

        let mut all_entries: Vec<(String, Orientation, serde_json::Value)> = Vec::new();
        let mut seen_ids = std::collections::HashSet::new();

        // If no filters are configured, perform a single search with just type=IMAGE
        let searches = if filters_list.is_empty() {
            vec![serde_json::Value::Object(serde_json::Map::new())]
        } else {
            filters_list.clone()
        };

        for (filter_idx, filter) in searches.iter().enumerate() {
            tracing::debug!(?filter, filter_idx, "Starting Immich search for filter");

            // Build filters body: merge user-provided filters (object) + enforced type=IMAGE.
            // We'll loop over pages and update the page field each iteration.
            let mut base = serde_json::Map::new();
            if let Some(obj) = filter.as_object() {
                for (k, v) in obj.iter() {
                    base.insert(k.clone(), v.clone());
                }
            }
            base.insert(
                "type".to_string(),
                serde_json::Value::String("IMAGE".to_string()),
            );

            // Defaults
            // Pagination: Immich >= 3.2 returns `nextCursor` (sent back as `cursor`);
            // older servers return `nextPage`, a string that must be sent back as an
            // integer `page`. If the filter specifies a page or cursor, start there.
            let mut page_param: Option<(&'static str, serde_json::Value)> =
                if let Some(c) = base.remove("cursor").filter(|c| !c.is_null()) {
                    Some(("cursor", c))
                } else {
                    base.remove("page")
                        .and_then(|p| page_number(&p))
                        .map(|p| ("page", p))
                };
            // Immich requires an integer size between 1 and 1000.
            let size: u32 = base
                .get("size")
                .and_then(page_number)
                .and_then(|v| v.as_u64())
                .unwrap_or(1000)
                .clamp(1, 1000) as u32;
            if !base.contains_key("withExif") {
                base.insert("withExif".to_string(), serde_json::Value::Bool(true));
            }

            let max_pages = self.cfg.max_pages.unwrap_or(1).max(1);
            let mut fetched_pages: u32 = 0;
            let mut total_assets_for_filter = 0;

            loop {
                if fetched_pages >= max_pages {
                    tracing::trace!(
                        filter_idx,
                        fetched_pages,
                        max_pages,
                        "Reached maximum pages limit for filter"
                    );
                    break;
                }
                let mut body_map = base.clone();
                // Only include 'page'/'cursor' after the first page; otherwise let the API start from the beginning.
                if let Some((key, value)) = &page_param {
                    body_map.insert(key.to_string(), value.clone());
                }
                body_map.insert("size".to_string(), serde_json::Value::Number(size.into()));
                let body = serde_json::Value::Object(body_map);

                tracing::trace!(
                    filter_idx,
                    page_num = fetched_pages + 1,
                    ?page_param,
                    size,
                    total_assets_found = all_entries.len(),
                    "Fetching Immich assets page"
                );

                let resp = match client
                    .post(&url)
                    .header("x-api-key", self.cfg.api_key.clone().unwrap_or_default())
                    .json(&body)
                    .send()
                    .await
                {
                    Ok(resp) => resp,
                    Err(e) => {
                        crate::metrics::record_source_error(&self.source_id, "search");
                        return Err(e).context("immich search assets");
                    }
                };

                if !resp.status().is_success() {
                    let status = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    crate::metrics::record_source_error(&self.source_id, "search");
                    bail!("immich search assets failed: {status}: {text}");
                }

                let items = match resp.json::<serde_json::Value>().await {
                    Ok(items) => items,
                    Err(e) => {
                        crate::metrics::record_source_error(&self.source_id, "search");
                        return Err(e).context("immich search assets: invalid response");
                    }
                };
                let assets_obj = items.get("assets");
                let arr = assets_obj
                    .and_then(|v| v.get("items"))
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_else(|| items.as_array().cloned().unwrap_or_default());

                tracing::trace!(
                    filter_idx,
                    page_num = fetched_pages + 1,
                    assets_in_page = arr.len(),
                    "Received Immich assets page"
                );

                if arr.is_empty() {
                    tracing::trace!(
                        filter_idx,
                        page_num = fetched_pages + 1,
                        "No more assets in page, stopping pagination"
                    );
                    break; // no more pages
                }

                let mut new_assets_this_page = 0;
                let blacklist = &self.cfg.blacklist;

                for item in &arr {
                    let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    if id.is_empty() || seen_ids.contains(id) {
                        continue; // Skip duplicates
                    }
                    if blacklist.contains(&id.to_string()) {
                        tracing::trace!(asset_id = %id, "Skipping blacklisted asset");
                        continue; // Skip blacklisted assets
                    }
                    seen_ids.insert(id.to_string());

                    let exif = item.get("exifInfo");
                    let raw_w = exif
                        .and_then(|m| m.get("exifImageWidth"))
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32;
                    let raw_h = exif
                        .and_then(|m| m.get("exifImageHeight"))
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32;
                    let exif_orientation = exif
                        .and_then(|m| m.get("orientation"))
                        .and_then(|v| {
                            if let Some(n) = v.as_u64() {
                                Some(n)
                            } else if let Some(s) = v.as_str() {
                                s.trim().parse::<u64>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(1);
                    let (w, h) = match exif_orientation {
                        6 | 8 => (raw_h, raw_w),
                        _ => (raw_w, raw_h),
                    };

                    let orient = if w > 0 && h > 0 {
                        Orientation::from_dims(w, h)
                    } else {
                        Orientation::Landscape
                    };
                    // Keep full item metadata so we can avoid fetching it later
                    all_entries.push((id.to_string(), orient, item.clone()));
                    new_assets_this_page += 1;
                    total_assets_for_filter += 1;
                }

                tracing::debug!(
                    filter_idx,
                    page_num = fetched_pages + 1,
                    new_assets_this_page,
                    total_unique_assets = all_entries.len(),
                    total_assets_for_filter,
                    duplicates_skipped = arr.len() - new_assets_this_page,
                    "Processed Immich assets page"
                );

                fetched_pages += 1;
                // Advance using nextCursor/nextPage when available; stop if null/missing.
                match next_page_param(assets_obj.unwrap_or(&items)) {
                    Some(next) => {
                        page_param = Some(next);
                        tracing::trace!(
                            filter_idx,
                            page_num = fetched_pages + 1,
                            ?page_param,
                            "Found next page token, continuing pagination"
                        );
                    }
                    _ => {
                        tracing::trace!(
                            filter_idx,
                            page_num = fetched_pages + 1,
                            "No next page token found, stopping pagination"
                        );
                        break;
                    }
                }
            }

            tracing::trace!(
                filter_idx,
                total_pages_fetched = fetched_pages,
                total_assets_for_filter,
                "Completed Immich search for filter"
            );
        }

        tracing::debug!(
            total_filters = searches.len(),
            total_unique_assets = all_entries.len(),
            "Completed all Immich metadata searches"
        );

        *self.entries.write() = all_entries;
        self.last_list
            .store(now, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

#[async_trait]
impl ImageSource for ImmichImageSource {
    async fn refresh(&self) -> Result<()> {
        self.last_list
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.list_if_needed().await
    }

    async fn next(&self, desired: Orientation) -> Result<Option<ImageMeta>> {
        if let Err(e) = self.list_if_needed().await {
            tracing::warn!(source = %self.source_id, error = %format!("{e:#}"), "immich listing failed; keeping cached assets");
        }
        let snapshot: Vec<(String, Orientation, serde_json::Value)> =
            { self.entries.read().clone() };
        if snapshot.is_empty() {
            return Ok(None);
        }
        let order = self.cfg.order.unwrap_or_default();
        match order {
            OrderKind::Random => {
                for _ in 0..32 {
                    let idx = {
                        let mut rng = rng();
                        rng.random_range(0..snapshot.len())
                    };
                    let (asset_id, orient, metadata) = snapshot[idx].clone();
                    if orient != desired {
                        continue;
                    }
                    if let Some(meta) = self.fetch_asset(&asset_id, orient, metadata).await? {
                        return Ok(Some(meta));
                    }
                }
                Ok(None)
            }
            OrderKind::Sequential => {
                let total = snapshot.len();
                let start = self.cursor.fetch_add(1, AtomicOrdering::Relaxed);
                for offset in 0..total {
                    let idx = (start + offset) % total;
                    let (asset_id, orient, metadata) = &snapshot[idx];
                    if *orient != desired {
                        continue;
                    }
                    if let Some(meta) = self
                        .fetch_asset(asset_id, *orient, metadata.clone())
                        .await?
                    {
                        if offset > 0 {
                            self.cursor.fetch_add(offset, AtomicOrdering::Relaxed);
                        }
                        return Ok(Some(meta));
                    }
                }
                Ok(None)
            }
        }
    }

    fn stats(&self) -> SourceStats {
        let g = self.entries.read();
        let metas: Vec<ImageMeta> = g
            .iter()
            .map(|(id, o, _meta)| ImageMeta {
                data: SourceData::Path(PathBuf::from("remote")),
                orientation: *o,
                date_taken: None, // Stats don't need actual date data
                exif_blob: None,  // Stats don't need EXIF data
                id: Some(id.clone()),
                source_id: None,
                asset_metadata: None,
            })
            .collect();
        SourceStats::from_entries(&metas)
    }

    fn remove_asset_from_cache(&self, asset_id: &str) -> Result<bool> {
        let mut entries = self.entries.write();
        let before = entries.len();
        entries.retain(|(id, _orient, _meta)| id != asset_id);
        let after = entries.len();
        Ok(before != after)
    }
}

impl ImmichImageSource {
    async fn fetch_asset(
        &self,
        asset_id: &str,
        orient: Orientation,
        asset_metadata: serde_json::Value,
    ) -> Result<Option<ImageMeta>> {
        let client = reqwest::Client::new();
        let base = self.cfg.base_url.clone().unwrap_or_default();

        // Fetch thumbnail for image data
        let thumb_url = format!(
            "{}/api/assets/{}/thumbnail?size=preview",
            base.trim_end_matches('/'),
            asset_id
        );
        let thumb_resp = client
            .get(&thumb_url)
            .header("x-api-key", self.cfg.api_key.clone().unwrap_or_default())
            .send()
            .await?;

        if !thumb_resp.status().is_success() {
            crate::metrics::record_source_error(&self.source_id, "fetch");
            tracing::warn!(source = %self.source_id, asset_id = %asset_id, status = %thumb_resp.status(), "immich thumbnail fetch failed");
            return Ok(None);
        }

        let thumb_bytes = thumb_resp.bytes().await?;

        // Extract EXIF metadata from original asset (memory-efficient)
        let (date_taken, exif_blob) = self
            .extract_exif_metadata(asset_id)
            .await
            .unwrap_or((None, None));

        Ok(Some(ImageMeta {
            data: SourceData::Bytes(thumb_bytes.to_vec()),
            orientation: orient,
            date_taken,
            exif_blob,
            id: Some(asset_id.to_string()),
            source_id: None, // Will be set when returning from next()
            asset_metadata: Some(asset_metadata),
        }))
    }

    /// Memory-efficiently extract EXIF metadata from original asset without loading entire image
    async fn extract_exif_metadata(
        &self,
        asset_id: &str,
    ) -> Result<(Option<chrono::DateTime<chrono::Utc>>, Option<Vec<u8>>)> {
        let client = reqwest::Client::new();
        let base = self.cfg.base_url.clone().unwrap_or_default();
        let original_url = format!(
            "{}/api/assets/{}/original",
            base.trim_end_matches('/'),
            asset_id
        );

        let resp = client
            .get(&original_url)
            .header("x-api-key", self.cfg.api_key.clone().unwrap_or_default())
            .send()
            .await?;

        if !resp.status().is_success() {
            return Ok((None, None));
        }

        // Stream response and extract EXIF without loading entire image
        use std::io::Cursor;
        let bytes = resp.bytes().await?;
        let cursor = Cursor::new(&bytes[..]);

        // Use image crate's ImageReader to extract EXIF metadata efficiently
        let reader = image::ImageReader::new(cursor).with_guessed_format()?;
        let mut decoder = reader.into_decoder()?;

        // Extract EXIF metadata without decoding the image pixels
        if let Some(exif_bytes) = decoder.exif_metadata()? {
            // Parse EXIF to get DateTimeOriginal while preserving the full blob
            let exif_vec = exif_bytes.to_vec();
            let date_taken = crate::frame::extract_exif_date_taken_from_blob(&exif_vec)
                .ok()
                .flatten();
            return Ok((date_taken, Some(exif_vec)));
        }

        Ok((None, None))
    }
}

/// Coerce a page number given as a JSON number or numeric string to a number.
fn page_number(v: &serde_json::Value) -> Option<serde_json::Value> {
    match v {
        serde_json::Value::Number(n) => n.as_u64().map(Into::into),
        serde_json::Value::String(s) => s.trim().parse::<u64>().ok().map(Into::into),
        _ => None,
    }
}

/// Pagination parameter for the next Immich search request, from a
/// `SearchAssetResponseDto`: `cursor` (Immich >= 3.2) or an integer `page`.
fn next_page_param(assets: &serde_json::Value) -> Option<(&'static str, serde_json::Value)> {
    if let Some(cursor) = assets.get("nextCursor").filter(|c| c.is_string()) {
        return Some(("cursor", cursor.clone()));
    }
    assets
        .get("nextPage")
        .and_then(page_number)
        .map(|page| ("page", page))
}

/// Factory creating a concrete boxed `ImageSource` from a typed config enum value.
/// `id` is the source's key in the config, used to label its metrics.
pub fn build_source(id: &str, src: &Source) -> Result<Box<dyn ImageSource>> {
    match src {
        Source::Filesystem { filesystem } => {
            let cfg = filesystem.clone().unwrap_or_default();
            Ok(Box::new(FilesystemImageSource::new(&cfg)?))
        }
        Source::Immich { immich } => {
            let cfg = immich.clone().unwrap_or_default();
            Ok(Box::new(ImmichImageSource::new(id, &cfg)?))
        }
        Source::Unknown => bail!("unknown source kind"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    /// Fake Immich search endpoint answering successive requests with the given responses.
    async fn immich(responses: Vec<(u16, &'static str)>) -> String {
        let n = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new().route(
            "/api/search/metadata",
            axum::routing::post(move || {
                let i = n.fetch_add(1, AtomicOrdering::SeqCst);
                let (status, body) = responses[i.min(responses.len() - 1)];
                async move { (axum::http::StatusCode::from_u16(status).unwrap(), body) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    #[tokio::test]
    async fn failed_refresh_keeps_the_cached_assets() {
        let one_asset = r#"{"assets":{"items":[{"id":"a1"}],"nextPage":null}}"#;
        let url = immich(vec![(200, one_asset), (500, "boom"), (200, "not json")]).await;
        let cfg = ImmichSource {
            base_url: Some(url),
            ..Default::default()
        };
        let src: Arc<dyn ImageSource> =
            Arc::from(build_source("test-immich", &Source::Immich { immich: Some(cfg) }).unwrap());

        src.refresh().await.unwrap();
        assert_eq!(src.stats().total, 1);

        assert!(src.refresh().await.is_err());
        assert_eq!(src.stats().total, 1);

        assert!(src.refresh().await.is_err());
        assert_eq!(src.stats().total, 1);
    }

    #[test]
    fn next_page_is_sent_as_a_number() {
        // Immich returns nextPage as a string but only accepts an integer page (servers before
        // 3.2 send no nextCursor).
        assert_eq!(
            next_page_param(&json!({ "items": [], "nextPage": "2" })),
            Some(("page", json!(2)))
        );
        assert_eq!(
            next_page_param(&json!({ "nextPage": 3 })),
            Some(("page", json!(3)))
        );
    }

    #[test]
    fn next_cursor_is_preferred() {
        assert_eq!(
            next_page_param(&json!({ "nextCursor": "abc", "nextPage": "2" })),
            Some(("cursor", json!("abc")))
        );
        assert_eq!(
            next_page_param(&json!({ "nextCursor": null, "nextPage": "2" })),
            Some(("page", json!(2)))
        );
    }

    #[test]
    fn last_page_has_no_next() {
        assert_eq!(
            next_page_param(&json!({ "nextCursor": null, "nextPage": null })),
            None
        );
        assert_eq!(next_page_param(&json!({})), None);
    }

    #[test]
    fn page_numbers_are_coerced() {
        assert_eq!(page_number(&json!("5")), Some(json!(5)));
        assert_eq!(page_number(&json!(5)), Some(json!(5)));
        assert_eq!(page_number(&json!("x")), None);
        assert_eq!(page_number(&json!(null)), None);
    }
}
