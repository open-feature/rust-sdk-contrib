mod in_memory;
mod lru;
mod service;

pub use service::{CacheService, CacheSettings, CacheType};
pub(crate) use service::{CachedResolution, should_cache};
