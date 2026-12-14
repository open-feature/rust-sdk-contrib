use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::time::Instant;

use crate::provider::ParameterValue;

/// A cached lookup: `Some` for a found parameter, `None` for "not found".
pub(crate) type CachedLookup = Option<Arc<ParameterValue>>;

/// In-memory TTL cache keyed on the fully resolved parameter name.
#[derive(Debug)]
pub(crate) struct Cache {
    ttl: Duration,
    entries: RwLock<HashMap<String, Entry>>,
}

#[derive(Debug)]
struct Entry {
    lookup: CachedLookup,
    inserted_at: Instant,
}

impl Cache {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: RwLock::new(HashMap::new()),
        }
    }

    /// Returns the cached lookup for `name` if present and not expired.
    pub(crate) fn get(&self, name: &str) -> Option<CachedLookup> {
        let entries = self.entries.read().unwrap_or_else(|e| e.into_inner());
        entries
            .get(name)
            .filter(|entry| entry.inserted_at.elapsed() < self.ttl)
            .map(|entry| entry.lookup.clone())
    }

    pub(crate) fn insert(&self, name: String, lookup: CachedLookup) {
        let entry = Entry {
            lookup,
            inserted_at: Instant::now(),
        };
        self.entries
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name, entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use open_feature::FlagMetadata;

    fn value(v: &str) -> CachedLookup {
        Some(Arc::new(ParameterValue {
            value: v.to_owned(),
            metadata: FlagMetadata::default(),
        }))
    }

    #[tokio::test(start_paused = true)]
    async fn entries_expire_after_ttl() {
        let cache = Cache::new(Duration::from_secs(10));
        cache.insert("a".into(), value("1"));
        cache.insert("missing".into(), None);

        assert_eq!(cache.get("a").unwrap().unwrap().value, "1");
        assert!(cache.get("missing").unwrap().is_none());
        assert!(cache.get("unknown").is_none());

        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(cache.get("a").is_none());
        assert!(cache.get("missing").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn max_ttl_does_not_overflow() {
        let cache = Cache::new(Duration::MAX);
        cache.insert("a".into(), value("1"));
        assert_eq!(cache.get("a").unwrap().unwrap().value, "1");
    }
}
