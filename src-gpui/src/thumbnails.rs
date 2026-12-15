use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

use gpui_kit::{
    App, AppContext as _, Context, Entity, ImageCache, ImageCacheError, ImageCacheItem,
    RenderImage, Resource, Window, hash,
};

use crate::bridge::{AssetResolution, CollectionSummaryInfo, HostBridge};

pub const DEFAULT_IMAGE_CACHE_MAX_ENTRIES: usize = 128;
pub const DEFAULT_IMAGE_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
const ASSET_META_CACHE_MAX_ENTRIES: usize = 512;
const COLLECTION_META_CACHE_MAX_ENTRIES: usize = 256;

/// Snapshot of cache hit, miss, eviction, and residency counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub entries: usize,
    pub total_bytes: usize,
}

struct LruEntry<V> {
    value: V,
    bytes: usize,
    last_used: u64,
}

/// Deterministic LRU cache bounded by both entry count and byte budget.
pub struct LruBudgetCache<K, V> {
    max_entries: usize,
    max_bytes: usize,
    seq: u64,
    total_bytes: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
    entries: HashMap<K, LruEntry<V>>,
}

impl<K, V> LruBudgetCache<K, V>
where
    K: Eq + Hash + Clone,
{
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
            seq: 0,
            total_bytes: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
            entries: HashMap::new(),
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    pub fn get(&mut self, key: &K) -> Option<&V> {
        if self.entries.contains_key(key) {
            let seq = self.next_seq();
            self.hits += 1;
            let entry = self.entries.get_mut(key)?;
            entry.last_used = seq;
            Some(&entry.value)
        } else {
            self.misses += 1;
            None
        }
    }

    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        if self.entries.contains_key(key) {
            let seq = self.next_seq();
            self.hits += 1;
            let entry = self.entries.get_mut(key)?;
            entry.last_used = seq;
            Some(&mut entry.value)
        } else {
            self.misses += 1;
            None
        }
    }

    pub fn insert(&mut self, key: K, value: V, bytes: usize) -> Vec<(K, V)> {
        let seq = self.next_seq();
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(
            key.clone(),
            LruEntry {
                value,
                bytes,
                last_used: seq,
            },
        );
        self.evict_excess(Some(&key))
    }

    /// Update the accounted byte size for an existing key and evict LRU entries if over budget.
    pub fn update_bytes(&mut self, key: &K, bytes: usize) -> Vec<(K, V)> {
        if let Some(entry) = self.entries.get_mut(key) {
            self.total_bytes = self
                .total_bytes
                .saturating_sub(entry.bytes)
                .saturating_add(bytes);
            entry.bytes = bytes;
        }
        self.evict_excess(Some(key))
    }

    pub fn clear(&mut self) -> Vec<(K, V)> {
        self.total_bytes = 0;
        self.entries
            .drain()
            .map(|(k, entry)| (k, entry.value))
            .collect()
    }

    pub fn stats(&self) -> CacheStats {
        CacheStats {
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
            entries: self.entries.len(),
            total_bytes: self.total_bytes,
        }
    }

    fn evict_excess(&mut self, pinned_key: Option<&K>) -> Vec<(K, V)> {
        let mut evicted = Vec::new();
        while self.entries.len() > self.max_entries || self.total_bytes > self.max_bytes {
            let victim = self
                .entries
                .iter()
                .filter(|(k, _)| pinned_key != Some(*k))
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone());
            let Some(victim_key) = victim else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                self.evictions += 1;
                evicted.push((victim_key, removed.value));
            }
        }
        evicted
    }
}

struct CachedImageEntry {
    item: ImageCacheItem,
    accounted_bytes: Option<usize>,
}

/// Bounded LRU GPUI `ImageCache` that releases evicted textures from GPU memory.
pub struct BoundedImageCache {
    cache: LruBudgetCache<u64, CachedImageEntry>,
}

impl BoundedImageCache {
    pub fn new(max_entries: usize, max_bytes: usize, cx: &mut App) -> Entity<Self> {
        let entity = cx.new(|_| Self {
            cache: LruBudgetCache::new(max_entries, max_bytes),
        });
        cx.observe_release(&entity, |this, cx| {
            for (_, entry) in this.cache.clear() {
                if let Some(Ok(image)) = entry.item.get() {
                    cx.drop_image(image, None);
                }
            }
        })
        .detach();
        entity
    }

    pub fn load_resource(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        let key = hash(resource);
        if let Some(entry) = self.cache.get_mut(&key) {
            let res = entry.item.use_image(window);
            if entry.accounted_bytes.is_none()
                && let Some(Ok(ref image)) = res
            {
                let bytes = estimate_render_image_bytes(image);
                entry.accounted_bytes = Some(bytes);
                let evicted = self.cache.update_bytes(&key, bytes);
                drop_evicted_images(evicted, window, cx);
            }
            res
        } else {
            let item = ImageCacheItem::new(resource, cx);
            let res = item.use_image(window);
            let accounted = res.as_ref().and_then(|r| r.as_ref().ok()).map(|img| {
                let bytes = estimate_render_image_bytes(img);
                (bytes, Some(bytes))
            });
            let (bytes, accounted_bytes) = accounted.unwrap_or((0, None));
            let evicted = self.cache.insert(
                key,
                CachedImageEntry {
                    item,
                    accounted_bytes,
                },
                bytes,
            );
            drop_evicted_images(evicted, window, cx);
            res
        }
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> CacheStats {
        self.cache.stats()
    }
}

impl ImageCache for BoundedImageCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        self.load_resource(resource, window, cx)
    }
}

fn estimate_render_image_bytes(image: &RenderImage) -> usize {
    let mut total = 0usize;
    for frame_idx in 0..image.frame_count() {
        let sz = image.size(frame_idx);
        let w = sz.width.0.max(0) as usize;
        let h = sz.height.0.max(0) as usize;
        total = total.saturating_add(w.saturating_mul(h).saturating_mul(4));
    }
    total.max(1)
}

fn drop_evicted_images(evicted: Vec<(u64, CachedImageEntry)>, window: &mut Window, cx: &mut App) {
    for (_, entry) in evicted {
        if let Some(Ok(image)) = entry.item.get() {
            cx.drop_image(image, Some(window));
        }
    }
}

#[derive(Debug, Clone)]
pub enum AssetLookupState {
    Pending,
    Ready(AssetResolution),
}

#[derive(Debug, Clone)]
pub enum CollectionLookupState {
    Pending,
    Ready(Option<CollectionSummaryInfo>),
}

/// Asynchronous asset and collection resolver backed by bounded LRU caches.
pub struct AssetRegistry {
    bridge: Arc<HostBridge>,
    image_cache: Entity<BoundedImageCache>,
    assets: LruBudgetCache<String, AssetLookupState>,
    collections: LruBudgetCache<String, CollectionLookupState>,
}

impl AssetRegistry {
    pub fn new(bridge: Arc<HostBridge>, cx: &mut Context<Self>) -> Self {
        let image_cache = BoundedImageCache::new(
            DEFAULT_IMAGE_CACHE_MAX_ENTRIES,
            DEFAULT_IMAGE_CACHE_MAX_BYTES,
            cx,
        );
        Self {
            bridge,
            image_cache,
            assets: LruBudgetCache::new(ASSET_META_CACHE_MAX_ENTRIES, usize::MAX),
            collections: LruBudgetCache::new(COLLECTION_META_CACHE_MAX_ENTRIES, usize::MAX),
        }
    }

    pub fn image_cache(&self) -> &Entity<BoundedImageCache> {
        &self.image_cache
    }

    pub fn asset_state(&mut self, asset_id: &str, cx: &mut Context<Self>) -> AssetLookupState {
        if let Some(cached) = self.assets.get(&asset_id.to_owned()) {
            return cached.clone();
        }
        let key = asset_id.to_owned();
        self.assets
            .insert(key.clone(), AssetLookupState::Pending, 1);
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let key_bg = key.clone();
            let resolved = cx
                .background_executor()
                .spawn(async move { bridge.resolve_asset_blocking(&key_bg) })
                .await;
            let _ = this.update(cx, |registry, cx| {
                registry
                    .assets
                    .insert(key, AssetLookupState::Ready(resolved), 1);
                cx.notify();
            });
        })
        .detach();
        AssetLookupState::Pending
    }

    pub fn collection_state(
        &mut self,
        collection_id: &str,
        cx: &mut Context<Self>,
    ) -> CollectionLookupState {
        if let Some(cached) = self.collections.get(&collection_id.to_owned()) {
            return cached.clone();
        }
        let key = collection_id.to_owned();
        self.collections
            .insert(key.clone(), CollectionLookupState::Pending, 1);
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let key_bg = key.clone();
            let info = cx
                .background_executor()
                .spawn(async move { bridge.resolve_collection_blocking(&key_bg) })
                .await;
            let _ = this.update(cx, |registry, cx| {
                registry
                    .collections
                    .insert(key, CollectionLookupState::Ready(info), 1);
                cx.notify();
            });
        })
        .detach();
        CollectionLookupState::Pending
    }

    pub fn invalidate_collections(&mut self, cx: &mut Context<Self>) {
        self.collections.clear();
        cx.notify();
    }

    pub fn invalidate_all(&mut self, cx: &mut Context<Self>) {
        self.assets.clear();
        self.collections.clear();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mera_core::model::StepId;

    #[test]
    fn lru_budget_cache_evicts_by_entry_count_and_byte_budget() {
        let mut cache = LruBudgetCache::new(4, 1024);

        // Insert 3 entries of 400 bytes -> total 1200 > 1024 triggers eviction of oldest ("a").
        let ev1 = cache.insert("a", 1_u32, 400);
        assert!(ev1.is_empty());
        let ev2 = cache.insert("b", 2_u32, 400);
        assert!(ev2.is_empty());
        // Touch "a" so "b" becomes LRU before inserting "c".
        assert_eq!(cache.get(&"a"), Some(&1));
        let ev3 = cache.insert("c", 3_u32, 400);
        assert_eq!(ev3, vec![("b", 2)]);

        let stats = cache.stats();
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.total_bytes, 800);
        assert_eq!(stats.evictions, 1);
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 0);

        // Exceed entry count with tiny items.
        assert!(cache.insert("d", 4, 10).is_empty());
        assert!(cache.insert("e", 5, 10).is_empty());
        let ev4 = cache.insert("f", 6, 10);
        assert_eq!(ev4.len(), 1);
        assert!(cache.stats().entries <= 4);
        assert!(cache.stats().total_bytes <= 1024);
    }

    #[test]
    fn resolve_asset_handles_missing_invalid_text_and_image_safely() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bridge = HostBridge::bootstrap(temp.path().to_path_buf()).expect("bootstrap");

        // Invalid id and nonexistent id must return Missing without panicking.
        assert_eq!(
            bridge.resolve_asset_blocking("art/invalid/slash"),
            AssetResolution::Missing
        );
        assert_eq!(
            bridge.resolve_asset_blocking("asset-does-not-exist"),
            AssetResolution::Missing
        );

        let project_id = bridge.active_project_id();
        let project_dir = bridge
            .desktop_host()
            .workspace_arc()
            .config()
            .paths()
            .project_dir(project_id.as_str());
        let store = mera_app_host::AssetStore::new(&project_dir);

        // Ingest a text file and a minimal valid 1x1 PNG.
        let txt_path = temp.path().join("note.txt");
        std::fs::write(&txt_path, b"hello asset preview").expect("write txt");
        let txt_record = bridge
            .runtime()
            .block_on(store.ingest_file(StepId::new("step-1"), &txt_path, Some("text/plain")))
            .expect("ingest txt");

        match bridge.resolve_asset_blocking(txt_record.id.as_str()) {
            AssetResolution::Text {
                snippet,
                media_type,
                size,
            } => {
                assert_eq!(media_type, "text/plain");
                assert_eq!(snippet, "hello asset preview");
                assert_eq!(size, 19);
            }
            other => panic!("expected Text resolution, got {other:?}"),
        }

        // Valid 1x1 transparent PNG bytes.
        let png_bytes: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let png_path = temp.path().join("pixel.png");
        std::fs::write(&png_path, png_bytes).expect("write png");
        let png_record = bridge
            .runtime()
            .block_on(store.ingest_file(StepId::new("step-2"), &png_path, Some("image/png")))
            .expect("ingest png");

        match bridge.resolve_asset_blocking(png_record.id.as_str()) {
            AssetResolution::Image {
                path,
                media_type,
                size,
            } => {
                assert!(path.is_file());
                assert_eq!(media_type, "image/png");
                assert_eq!(size, png_bytes.len() as u64);
            }
            other => panic!("expected Image resolution, got {other:?}"),
        }

        bridge.shutdown();
    }
}
