//! # Cache Service for Feature Flags
//!
//! Provides configurable caching functionality for feature flag values.
//!
//! ## Features
//!
//! * Thread-safe cache operations
//! * Multiple cache implementations
//! * TTL-based invalidation
//! * Size-bounded caching
//!
//! ## Cache Types
//!
//! * [`CacheType::Lru`] - Least Recently Used cache
//! * [`CacheType::InMemory`] - Simple in-memory cache
//! * [`CacheType::Disabled`] - No caching
//!
//! ## Example
//!
//! ```rust
//! use open_feature_flagd::cache::{CacheSettings, CacheType};
//! use std::time::Duration;
//!
//! let settings = CacheSettings {
//!     cache_type: CacheType::Lru,
//!     max_size: 1000,
//!     ttl: Some(Duration::from_secs(60)),
//! };
//! ```

use open_feature::provider::ResolutionDetails;
use open_feature::{EvaluationContext, EvaluationReason, FlagMetadata, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

#[derive(Debug, Clone)]
pub enum CacheType {
    Lru,
    InMemory,
    Disabled,
}

impl<'a> From<&'a str> for CacheType {
    fn from(s: &'a str) -> Self {
        match s.to_lowercase().as_str() {
            "lru" => CacheType::Lru,
            "mem" => CacheType::InMemory,
            "disabled" => CacheType::Disabled,
            _ => CacheType::Lru,
        }
    }
}

impl std::fmt::Display for CacheType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CacheType::Lru => write!(f, "lru"),
            CacheType::InMemory => write!(f, "mem"),
            CacheType::Disabled => write!(f, "disabled"),
        }
    }
}

/// Settings for configuring the cache behavior
#[derive(Debug, Clone)]
pub struct CacheSettings {
    /// Type of cache to use (LRU, InMemory, or Disabled)
    /// Default: LRU
    pub cache_type: CacheType,
    /// Maximum number of entries the cache can hold
    /// Default: 1000
    pub max_size: usize,
    /// Optional time-to-live for cache entries
    /// Default: 60 seconds
    pub ttl: Option<Duration>,
}

impl Default for CacheSettings {
    fn default() -> Self {
        let cache_type = std::env::var("FLAGD_CACHE")
            .map(|s| CacheType::from(s.as_str()))
            .unwrap_or(CacheType::Lru);

        let max_size = std::env::var("FLAGD_MAX_CACHE_SIZE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1000);

        // Java or Golang implementation does not use a default TTL, however
        // if there is no TTL cache is never expired, resulting in flag resolution
        // not updated. 60 second as a default is taken from gofeatureflag implementation.
        let ttl = std::env::var("FLAGD_CACHE_TTL")
            .ok()
            .and_then(|s| s.parse().ok())
            .map(Duration::from_secs)
            .or_else(|| Some(Duration::from_secs(60)));

        Self {
            cache_type,
            max_size,
            ttl,
        }
    }
}

/// Cached evaluation result preserving typed value, variant, and flag metadata.
#[derive(Clone, Debug)]
pub(crate) struct CachedResolution {
    value: Value,
    variant: Option<String>,
    flag_metadata: Option<FlagMetadata>,
}

impl CachedResolution {
    pub(crate) fn from_resolution<T>(value: Value, result: &ResolutionDetails<T>) -> Self {
        Self {
            value,
            variant: result.variant.clone(),
            flag_metadata: result.flag_metadata.clone(),
        }
    }

    pub(crate) fn into_resolution<T>(
        self,
        value_converter: impl Fn(Value) -> Option<T>,
    ) -> Option<ResolutionDetails<T>> {
        value_converter(self.value).map(|value| ResolutionDetails {
            value,
            variant: self.variant,
            reason: Some(EvaluationReason::Cached),
            flag_metadata: self.flag_metadata,
        })
    }
}

/// Returns true only for STATIC evaluations per the flagd provider specification.
pub(crate) fn should_cache<T>(result: &ResolutionDetails<T>) -> bool {
    match result.reason.as_ref() {
        Some(EvaluationReason::Static) => true,
        Some(EvaluationReason::Other(reason)) => reason.eq_ignore_ascii_case("STATIC"),
        _ => false,
    }
}

/// Entry in the cache with timestamp for TTL tracking
#[derive(Debug)]
struct CacheEntry<V>
where
    V: Clone + Send + Sync + std::fmt::Debug + 'static,
{
    value: V,
    created_at: Instant,
}

/// Core trait defining cache behavior
pub trait Cache<K, V>: Send + Sync + std::fmt::Debug {
    /// Adds a new key-value pair to the cache
    fn add(&mut self, key: K, value: V) -> bool;
    /// Removes all entries from the cache
    #[allow(dead_code)]
    fn purge(&mut self);
    /// Retrieves a value by key
    fn get(&mut self, key: &K) -> Option<&V>;
    /// Removes a specific key from the cache
    fn remove(&mut self, key: &K) -> bool;
}

/// Type alias for the thread-safe cache implementation keyed by flag key
type SharedCache<V> = Arc<RwLock<Box<dyn Cache<String, CacheEntry<V>>>>>;

/// Service managing cache operations and lifecycle
#[derive(Debug)]
pub struct CacheService<V>
where
    V: Clone + Send + Sync + std::fmt::Debug + 'static,
{
    /// Whether the cache is currently enabled
    enabled: bool,
    /// Time-to-live configuration for cache entries
    ttl: Option<Duration>,
    /// The underlying cache implementation
    cache: SharedCache<V>,
}

impl<V> CacheService<V>
where
    V: Clone + Send + Sync + std::fmt::Debug + 'static,
{
    pub fn new(settings: CacheSettings) -> Self {
        let (enabled, cache) = match settings.cache_type {
            CacheType::Lru => {
                let lru = crate::cache::lru::LruCacheImpl::new(settings.max_size);
                (true, Box::new(lru) as Box<dyn Cache<String, CacheEntry<V>>>)
            }
            CacheType::InMemory => {
                let mem = crate::cache::in_memory::InMemoryCache::new();
                (true, Box::new(mem) as Box<dyn Cache<String, CacheEntry<V>>>)
            }
            CacheType::Disabled => {
                let mem = crate::cache::in_memory::InMemoryCache::new();
                (
                    false,
                    Box::new(mem) as Box<dyn Cache<String, CacheEntry<V>>>,
                )
            }
        };

        Self {
            enabled,
            ttl: settings.ttl,
            cache: Arc::new(RwLock::new(cache)),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Retrieve a cached value by `flag_key`.
    ///
    /// `_context` is accepted for backwards compatibility and ignored because only
    /// context-independent `STATIC` flag evaluations are cached.
    pub async fn get(&self, flag_key: &str, _context: &EvaluationContext) -> Option<V> {
        self.get_by_key(flag_key).await
    }

    /// Store a cached value by `flag_key`.
    ///
    /// `_context` is accepted for backwards compatibility and ignored because only
    /// context-independent `STATIC` flag evaluations are cached.
    pub async fn add(&self, flag_key: &str, _context: &EvaluationContext, value: V) -> bool {
        self.add_by_key(flag_key, value).await
    }

    pub(crate) async fn get_by_key(&self, flag_key: &str) -> Option<V> {
        if !self.enabled {
            return None;
        }

        let cache_key = flag_key.to_string();
        let mut cache = self.cache.write().await;

        if let Some(entry) = cache.get(&cache_key) {
            if let Some(ttl) = self.ttl
                && entry.created_at.elapsed() > ttl
            {
                cache.remove(&cache_key);
                return None;
            }
            return Some(entry.value.clone());
        }
        None
    }

    pub(crate) async fn add_by_key(&self, flag_key: &str, value: V) -> bool {
        if !self.enabled {
            return false;
        }
        let mut cache = self.cache.write().await;
        let entry = CacheEntry {
            value,
            created_at: Instant::now(),
        };
        cache.add(flag_key.to_string(), entry)
    }

    pub async fn remove(&self, flag_key: &str) -> bool {
        if !self.enabled {
            return false;
        }
        let mut cache = self.cache.write().await;
        cache.remove(&flag_key.to_string())
    }

    pub async fn purge(&self) {
        if self.enabled {
            let mut cache = self.cache.write().await;
            cache.purge();
        }
    }

    pub fn disable(&mut self) {
        if self.enabled {
            self.enabled = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_log::test;

    #[test(tokio::test)]
    async fn test_cache_service_lru() {
        let settings = CacheSettings {
            cache_type: CacheType::Lru,
            max_size: 2,
            ttl: None,
        };
        let service = CacheService::<String>::new(settings);
        let ctx1 = EvaluationContext::default().with_targeting_key("user-1");
        let ctx2 = EvaluationContext::default().with_targeting_key("user-2");

        service.add("key1", &ctx1, "value1".to_string()).await;
        service.add("key2", &ctx1, "value2".to_string()).await;

        // Context is ignored because only STATIC flags are cached
        assert_eq!(service.get("key1", &ctx2).await, Some("value1".to_string()));
        assert_eq!(service.get("key2", &ctx2).await, Some("value2".to_string()));

        // Adding a 3rd entry evicts least recently used ("key1")
        service.add("key3", &ctx1, "value3".to_string()).await;
        assert_eq!(service.get("key1", &ctx1).await, None);
        assert_eq!(service.get("key2", &ctx1).await, Some("value2".to_string()));
        assert_eq!(service.get("key3", &ctx1).await, Some("value3".to_string()));
    }

    #[test(tokio::test)]
    async fn test_cache_service_ttl() {
        let settings = CacheSettings {
            cache_type: CacheType::InMemory,
            max_size: 10,
            ttl: Some(Duration::from_millis(150)),
        };
        let service = CacheService::<String>::new(settings);

        service.add_by_key("key1", "value1".to_string()).await;
        assert_eq!(service.get_by_key("key1").await, Some("value1".to_string()));

        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(service.get_by_key("key1").await, None);
    }

    #[test(tokio::test)]
    async fn test_cache_service_disabled() {
        let settings = CacheSettings {
            cache_type: CacheType::Disabled,
            max_size: 2,
            ttl: None,
        };
        let service = CacheService::<String>::new(settings);
        assert!(!service.is_enabled());

        service.add_by_key("key1", "value1".to_string()).await;
        assert_eq!(service.get_by_key("key1").await, None);
        assert!(!service.remove("key1").await);
    }

    #[test(tokio::test)]
    async fn test_cache_service_remove_and_purge() {
        let settings = CacheSettings {
            cache_type: CacheType::InMemory,
            max_size: 10,
            ttl: None,
        };
        let service = CacheService::<String>::new(settings);

        service.add_by_key("flag-a", "v1".to_string()).await;
        service.add_by_key("flag-b", "v2".to_string()).await;

        assert!(service.remove("flag-a").await);
        assert_eq!(service.get_by_key("flag-a").await, None);
        assert_eq!(service.get_by_key("flag-b").await, Some("v2".to_string()));

        service.purge().await;
        assert_eq!(service.get_by_key("flag-b").await, None);
    }

    #[test]
    fn test_cached_resolution_preserves_details_and_handles_type_mismatch() {
        let metadata = FlagMetadata::default().with_value("scope", "app");
        let original = ResolutionDetails {
            value: true,
            variant: Some("on".to_string()),
            reason: Some(EvaluationReason::Static),
            flag_metadata: Some(metadata.clone()),
        };

        let cached = CachedResolution::from_resolution(Value::Bool(original.value), &original);

        let hit = cached
            .clone()
            .into_resolution(|v| match v {
                Value::Bool(b) => Some(b),
                _ => None,
            })
            .expect("matching type should succeed");
        assert!(hit.value);
        assert_eq!(hit.variant.as_deref(), Some("on"));
        assert_eq!(hit.reason, Some(EvaluationReason::Cached));
        assert_eq!(hit.flag_metadata, Some(metadata));

        let mismatch = cached.into_resolution(|v| match v {
            Value::String(s) => Some(s),
            _ => None,
        });
        assert!(mismatch.is_none());
    }
}
