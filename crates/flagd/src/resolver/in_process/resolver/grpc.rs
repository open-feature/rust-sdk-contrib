use crate::cache::{CachedResolution, should_cache};
use crate::error::FlagdError;
use crate::resolver::common::upstream::UpstreamConfig;
use crate::resolver::in_process::targeting::Operator;
use crate::{CacheService, FlagdOptions};
use async_trait::async_trait;
use open_feature::provider::{FeatureProvider, ProviderMetadata, ResolutionDetails};
use open_feature::{EvaluationContext, EvaluationError, EvaluationErrorCode, StructValue, Value};
use serde_json::Value as JsonValue;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::debug;

use super::common::{enrich_context, evaluate_targeting, resolve_metadata};

use crate::resolver::in_process::storage::GrpcStreamConnector;
use crate::resolver::in_process::{FlagStore, StorageStateChange};

struct StateSync {
    receiver: tokio::sync::mpsc::Receiver<StorageStateChange>,
    epoch: u64,
    pending_purge: bool,
}

pub struct InProcessResolver {
    store: Arc<FlagStore>,
    operator: Operator,
    metadata: ProviderMetadata,
    cache: Option<Arc<CacheService<CachedResolution>>>,
    state_sync: Arc<Mutex<StateSync>>,
}

impl InProcessResolver {
    /// Gracefully shutdown the resolver and release resources
    pub async fn shutdown(&self) -> Result<(), FlagdError> {
        debug!("Shutting down InProcessResolver");
        self.store.shutdown().await?;
        Ok(())
    }
}

impl InProcessResolver {
    pub async fn new(options: &FlagdOptions) -> Result<Self, FlagdError> {
        let (store, state_receiver) = match &options.socket_path {
            Some(_) => Self::create_unix_socket_store(options).await?,
            None => Self::create_tcp_store(options).await?,
        };

        let cache = options
            .cache_settings
            .clone()
            .map(CacheService::new)
            .filter(CacheService::is_enabled)
            .map(Arc::new);

        Ok(Self {
            store,
            operator: Operator::new(),
            metadata: ProviderMetadata::new("flagd"),
            cache,
            state_sync: Arc::new(Mutex::new(StateSync {
                receiver: state_receiver,
                epoch: 0,
                pending_purge: false,
            })),
        })
    }

    /// Drain pending storage updates, purge cache if anything changed, and return current epoch.
    async fn check_for_updates(&self) -> u64 {
        let mut state = self.state_sync.lock().await;

        // Always drain state changes so FlagStore's bounded channel never backpressures,
        // even when caching is disabled.
        let mut changed = false;
        while state.receiver.try_recv().is_ok() {
            changed = true;
        }

        if changed {
            state.epoch = state.epoch.wrapping_add(1);
            if self.cache.is_some() {
                state.pending_purge = true;
            }
        }

        if state.pending_purge {
            if let Some(cache) = &self.cache {
                debug!("Flag store state changed, clearing cache");
                cache.purge().await;
            }
            state.pending_purge = false;
        }

        state.epoch
    }

    async fn cache_if_fresh(&self, flag_key: &str, start_epoch: u64, cached: CachedResolution) {
        let Some(cache) = &self.cache else {
            return;
        };

        let mut state = self.state_sync.lock().await;
        let mut changed = false;
        while state.receiver.try_recv().is_ok() {
            changed = true;
        }

        if changed {
            state.epoch = state.epoch.wrapping_add(1);
            state.pending_purge = true;
        }

        if state.pending_purge {
            debug!("Flag store state changed during evaluation, clearing cache");
            cache.purge().await;
            state.pending_purge = false;
            return;
        }

        if state.epoch == start_epoch {
            let _ = cache.add_by_key(flag_key, cached).await;
        }
    }

    async fn create_unix_socket_store(
        options: &FlagdOptions,
    ) -> Result<
        (
            Arc<FlagStore>,
            tokio::sync::mpsc::Receiver<crate::resolver::in_process::StorageStateChange>,
        ),
        FlagdError,
    > {
        let socket_path = options
            .socket_path
            .as_ref()
            .ok_or_else(|| FlagdError::Config("Unix socket path not provided".to_string()))?;

        debug!("Creating Unix socket store with path: {}", socket_path);

        // For Unix sockets, we use a special URI format
        let target = format!("unix://{}", socket_path);
        let connector = GrpcStreamConnector::new_unix(
            target,
            socket_path.clone(),
            options.selector.clone(),
            options,
        );

        let (store, state_receiver) = FlagStore::new(Arc::new(connector));
        let store = Arc::new(store);
        store.init().await?;
        Ok((store, state_receiver))
    }

    async fn create_tcp_store(
        options: &FlagdOptions,
    ) -> Result<
        (
            Arc<FlagStore>,
            tokio::sync::mpsc::Receiver<crate::resolver::in_process::StorageStateChange>,
        ),
        FlagdError,
    > {
        let target = options
            .target_uri
            .clone()
            .unwrap_or_else(|| format!("{}:{}", options.host, options.port));
        let upstream_config =
            UpstreamConfig::new(target, true, options.tls, options.cert_path.as_deref())?;
        let connector = GrpcStreamConnector::new(
            upstream_config.endpoint().uri().to_string(),
            options.selector.clone(),
            options,
            upstream_config.authority(),
        );

        let (store, state_receiver) = FlagStore::new(Arc::new(connector));
        let store = Arc::new(store);
        store.init().await?;
        Ok((store, state_receiver))
    }

    async fn resolve_value<T>(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
        value_converter: impl Fn(&JsonValue) -> Option<T>,
        from_cache_value: impl Fn(Value) -> Option<T>,
        to_cache_value: impl Fn(&T) -> Value,
        type_name: &str,
    ) -> Result<ResolutionDetails<T>, EvaluationError> {
        // Check for flag updates and clear cache if needed
        let start_epoch = self.check_for_updates().await;

        // Try cache first
        if let Some(cache) = &self.cache
            && let Some(cached) = cache.get_by_key(flag_key).await
            && let Some(result) = cached.into_resolution(from_cache_value)
        {
            debug!("Cache hit for key: {}", flag_key);
            return Ok(result);
        }

        let query_result = self.store.get_flag(flag_key).await;
        let enriched_context = enrich_context(context, &query_result.sync_metadata);

        let flag = match query_result.feature_flag {
            Some(flag) => flag,
            None => {
                return Err(EvaluationError::builder()
                    .code(EvaluationErrorCode::FlagNotFound)
                    .message(format!("Flag {} not found", flag_key))
                    .build());
            }
        };

        if flag.state == "DISABLED" {
            return Err(EvaluationError::builder()
                .code(EvaluationErrorCode::FlagNotFound)
                .message(format!("Flag {} is disabled", flag_key))
                .build());
        }

        let flag_metadata = resolve_metadata(&query_result.flag_set_metadata, &flag.metadata);

        let (variant, reason) =
            evaluate_targeting(&self.operator, flag_key, &flag, &enriched_context)?;

        let variant_value = flag.variants.get(&variant).ok_or_else(|| {
            EvaluationError::builder()
                .code(EvaluationErrorCode::General(format!(
                    "Variant {} for flag {} was not found",
                    variant, flag_key
                )))
                .message(format!(
                    "Variant {} for flag {} was not found",
                    variant, flag_key
                ))
                .build()
        })?;

        let value = value_converter(variant_value).ok_or_else(|| {
            EvaluationError::builder()
                .code(EvaluationErrorCode::TypeMismatch)
                .message(format!(
                    "Value for flag {} is not a {}",
                    flag_key, type_name
                ))
                .build()
        })?;

        let result = ResolutionDetails {
            value,
            variant: Some(variant),
            reason: Some(reason),
            flag_metadata,
        };

        if self.cache.is_some() && should_cache(&result) {
            let cached = CachedResolution::from_resolution(to_cache_value(&result.value), &result);
            self.cache_if_fresh(flag_key, start_epoch, cached).await;
        }

        Ok(result)
    }
}

#[async_trait]
impl FeatureProvider for InProcessResolver {
    fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
    }

    async fn resolve_bool_value(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
    ) -> Result<ResolutionDetails<bool>, EvaluationError> {
        self.resolve_value(
            flag_key,
            context,
            |v| v.as_bool(),
            |v| match v {
                Value::Bool(b) => Some(b),
                _ => None,
            },
            |v| Value::Bool(*v),
            "boolean",
        )
        .await
    }

    async fn resolve_string_value(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
    ) -> Result<ResolutionDetails<String>, EvaluationError> {
        self.resolve_value(
            flag_key,
            context,
            |v| v.as_str().map(String::from),
            |v| match v {
                Value::String(s) => Some(s),
                _ => None,
            },
            |v| Value::String(v.clone()),
            "string",
        )
        .await
    }

    async fn resolve_float_value(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
    ) -> Result<ResolutionDetails<f64>, EvaluationError> {
        self.resolve_value(
            flag_key,
            context,
            |v| v.as_f64(),
            |v| match v {
                Value::Float(f) => Some(f),
                _ => None,
            },
            |v| Value::Float(*v),
            "float",
        )
        .await
    }

    async fn resolve_int_value(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
    ) -> Result<ResolutionDetails<i64>, EvaluationError> {
        self.resolve_value(
            flag_key,
            context,
            |v| v.as_i64(),
            |v| match v {
                Value::Int(i) => Some(i),
                _ => None,
            },
            |v| Value::Int(*v),
            "integer",
        )
        .await
    }

    async fn resolve_struct_value(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
    ) -> Result<ResolutionDetails<StructValue>, EvaluationError> {
        self.resolve_value(
            flag_key,
            context,
            |v| {
                v.as_object().map(|obj| {
                    let fields = obj
                        .iter()
                        .map(|(k, v)| {
                            let value = match v {
                                JsonValue::String(s) => Value::String(s.clone()),
                                JsonValue::Number(n) => {
                                    if n.is_i64() {
                                        Value::Int(n.as_i64().unwrap())
                                    } else {
                                        Value::Float(n.as_f64().unwrap())
                                    }
                                }
                                JsonValue::Bool(b) => Value::Bool(*b),
                                _ => Value::String(v.to_string()),
                            };
                            (k.clone(), value)
                        })
                        .collect();
                    StructValue { fields }
                })
            },
            |v| match v {
                Value::Struct(s) => Some(s),
                _ => None,
            },
            |v| Value::Struct(v.clone()),
            "struct",
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{CacheSettings, CacheType};
    use crate::resolver::in_process::storage::{Connector, QueuePayload, QueuePayloadType};
    use open_feature::{EvaluationReason, FlagMetadataValue};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::mpsc;

    struct MockConnector {
        tx: Mutex<Option<mpsc::Sender<QueuePayload>>>,
        rx: Arc<Mutex<Option<mpsc::Receiver<QueuePayload>>>>,
        shutdown_called: AtomicBool,
    }

    impl MockConnector {
        fn new(initial_json: &str) -> (Arc<Self>, mpsc::Sender<QueuePayload>) {
            let (tx, rx) = mpsc::channel(16);
            let init_tx = tx.clone();
            let payload = QueuePayload {
                payload_type: QueuePayloadType::Data,
                flag_data: initial_json.to_string(),
                metadata: None,
            };
            init_tx.try_send(payload).expect("channel has capacity");
            let connector = Arc::new(Self {
                tx: Mutex::new(Some(init_tx)),
                rx: Arc::new(Mutex::new(Some(rx))),
                shutdown_called: AtomicBool::new(false),
            });
            (connector, tx)
        }
    }

    #[async_trait]
    impl Connector for MockConnector {
        async fn init(&self) -> Result<(), FlagdError> {
            Ok(())
        }

        fn get_stream(&self) -> Arc<Mutex<Option<mpsc::Receiver<QueuePayload>>>> {
            Arc::clone(&self.rx)
        }

        async fn shutdown(&self) -> Result<(), FlagdError> {
            self.shutdown_called.store(true, Ordering::SeqCst);
            self.tx.lock().await.take();
            Ok(())
        }
    }

    const TEST_FLAGS_JSON: &str = r#"{
        "metadata": {
            "scope": "in-process-suite"
        },
        "flags": {
            "static-bool": {
                "state": "ENABLED",
                "variants": { "on": true, "off": false },
                "defaultVariant": "on",
                "metadata": { "owner": "team-a" }
            },
            "static-string": {
                "state": "ENABLED",
                "variants": { "v1": "hello", "v2": "world" },
                "defaultVariant": "v1"
            },
            "static-int": {
                "state": "ENABLED",
                "variants": { "one": 42, "two": 99 },
                "defaultVariant": "one"
            },
            "static-float": {
                "state": "ENABLED",
                "variants": { "half": 2.5, "quarter": 0.25 },
                "defaultVariant": "half"
            },
            "static-struct": {
                "state": "ENABLED",
                "variants": { "cfg": { "nested": "value", "count": 7 } },
                "defaultVariant": "cfg"
            },
            "targeted-string": {
                "state": "ENABLED",
                "variants": { "admin": "allowed", "guest": "denied" },
                "defaultVariant": "guest",
                "targeting": {
                    "if": [
                        { "==": [{ "var": "role" }, "admin"] },
                        "admin",
                        null
                    ]
                }
            }
        }
    }"#;

    async fn build_resolver(
        initial_json: &str,
        cache_settings: Option<CacheSettings>,
    ) -> (InProcessResolver, mpsc::Sender<QueuePayload>) {
        let (connector, tx) = MockConnector::new(initial_json);
        let (store, mut state_receiver) = FlagStore::new(connector);
        let store = Arc::new(store);
        store.init().await.expect("store init should succeed");
        let initial_state =
            tokio::time::timeout(std::time::Duration::from_secs(5), state_receiver.recv())
                .await
                .expect("timed out waiting for initial state")
                .expect("initial state missing");
        assert_eq!(
            initial_state.storage_state,
            crate::resolver::in_process::StorageState::Ok
        );

        let cache = cache_settings
            .map(CacheService::new)
            .filter(CacheService::is_enabled)
            .map(Arc::new);

        let resolver = InProcessResolver {
            store,
            operator: Operator::new(),
            metadata: ProviderMetadata::new("flagd"),
            cache,
            state_sync: Arc::new(Mutex::new(StateSync {
                receiver: state_receiver,
                epoch: 0,
                pending_purge: false,
                pending_purge: false,
            })),
        };
        (resolver, tx)
    }

    #[tokio::test]
    async fn test_in_process_caches_static_all_types_and_preserves_details() {
        let (resolver, _tx) = build_resolver(
            TEST_FLAGS_JSON,
            Some(CacheSettings {
                cache_type: CacheType::Lru,
                max_size: 100,
                ttl: None,
            }),
        )
        .await;

        let ctx1 = EvaluationContext::default().with_targeting_key("user-1");
        let ctx2 = EvaluationContext::default().with_targeting_key("user-2");

        // Bool
        let b1 = resolver
            .resolve_bool_value("static-bool", &ctx1)
            .await
            .unwrap();
        assert!(b1.value);
        assert_eq!(b1.variant.as_deref(), Some("on"));
        assert_eq!(b1.reason, Some(EvaluationReason::Static));
        assert_eq!(
            b1.flag_metadata
                .as_ref()
                .and_then(|m| m.values.get("owner")),
            Some(&FlagMetadataValue::String("team-a".to_string()))
        );

        let b2 = resolver
            .resolve_bool_value("static-bool", &ctx2)
            .await
            .unwrap();
        assert!(b2.value);
        assert_eq!(b2.variant, b1.variant);
        assert_eq!(b2.reason, Some(EvaluationReason::Cached));
        assert_eq!(b2.flag_metadata, b1.flag_metadata);

        // Type mismatch on cached key falls through to TypeMismatch without corrupting cache
        let mismatch = resolver.resolve_string_value("static-bool", &ctx1).await;
        assert!(mismatch.is_err());
        assert_eq!(
            mismatch.unwrap_err().code,
            EvaluationErrorCode::TypeMismatch
        );
        let b3 = resolver
            .resolve_bool_value("static-bool", &ctx1)
            .await
            .unwrap();
        assert_eq!(b3.reason, Some(EvaluationReason::Cached));

        // String
        let s1 = resolver
            .resolve_string_value("static-string", &ctx1)
            .await
            .unwrap();
        assert_eq!(s1.reason, Some(EvaluationReason::Static));
        let s2 = resolver
            .resolve_string_value("static-string", &ctx2)
            .await
            .unwrap();
        assert_eq!(s2.value, "hello");
        assert_eq!(s2.variant, s1.variant);
        assert_eq!(s2.flag_metadata, s1.flag_metadata);
        assert_eq!(s2.reason, Some(EvaluationReason::Cached));

        // Int
        let i1 = resolver
            .resolve_int_value("static-int", &ctx1)
            .await
            .unwrap();
        assert_eq!(i1.reason, Some(EvaluationReason::Static));
        let i2 = resolver
            .resolve_int_value("static-int", &ctx2)
            .await
            .unwrap();
        assert_eq!(i2.value, 42);
        assert_eq!(i2.variant, i1.variant);
        assert_eq!(i2.flag_metadata, i1.flag_metadata);
        assert_eq!(i2.reason, Some(EvaluationReason::Cached));

        // Float
        let f1 = resolver
            .resolve_float_value("static-float", &ctx1)
            .await
            .unwrap();
        assert_eq!(f1.reason, Some(EvaluationReason::Static));
        let f2 = resolver
            .resolve_float_value("static-float", &ctx2)
            .await
            .unwrap();
        assert_eq!(f2.value, 2.5);
        assert_eq!(f2.variant, f1.variant);
        assert_eq!(f2.flag_metadata, f1.flag_metadata);
        assert_eq!(f2.reason, Some(EvaluationReason::Cached));

        // Struct
        let obj1 = resolver
            .resolve_struct_value("static-struct", &ctx1)
            .await
            .unwrap();
        assert_eq!(obj1.reason, Some(EvaluationReason::Static));
        let obj2 = resolver
            .resolve_struct_value("static-struct", &ctx2)
            .await
            .unwrap();
        assert_eq!(obj2.value, obj1.value);
        assert_eq!(obj2.variant, obj1.variant);
        assert_eq!(obj2.flag_metadata, obj1.flag_metadata);
        assert_eq!(obj2.reason, Some(EvaluationReason::Cached));

        resolver.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_in_process_does_not_cache_non_static_flags() {
        let (resolver, _tx) = build_resolver(
            TEST_FLAGS_JSON,
            Some(CacheSettings {
                cache_type: CacheType::Lru,
                max_size: 100,
                ttl: None,
            }),
        )
        .await;

        let admin_ctx = EvaluationContext::default().with_custom_field("role", "admin");
        let guest_ctx = EvaluationContext::default().with_custom_field("role", "guest");

        let r1 = resolver
            .resolve_string_value("targeted-string", &admin_ctx)
            .await
            .unwrap();
        assert_eq!(r1.value, "allowed");
        assert_eq!(r1.reason, Some(EvaluationReason::TargetingMatch));

        let r2 = resolver
            .resolve_string_value("targeted-string", &admin_ctx)
            .await
            .unwrap();
        assert_eq!(r2.value, "allowed");
        assert_eq!(r2.reason, Some(EvaluationReason::TargetingMatch));

        let r3 = resolver
            .resolve_string_value("targeted-string", &guest_ctx)
            .await
            .unwrap();
        assert_eq!(r3.value, "denied");
        assert_eq!(r3.reason, Some(EvaluationReason::Default));

        let r4 = resolver
            .resolve_string_value("targeted-string", &guest_ctx)
            .await
            .unwrap();
        assert_eq!(r4.value, "denied");
        assert_eq!(r4.reason, Some(EvaluationReason::Default));

        resolver.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_in_process_purges_cache_on_storage_update_and_error() {
        let (resolver, tx) = build_resolver(
            TEST_FLAGS_JSON,
            Some(CacheSettings {
                cache_type: CacheType::Lru,
                max_size: 100,
                ttl: None,
            }),
        )
        .await;

        let ctx = EvaluationContext::default();
        let first = resolver
            .resolve_bool_value("static-bool", &ctx)
            .await
            .unwrap();
        assert!(first.value);
        assert_eq!(first.reason, Some(EvaluationReason::Static));

        let cached = resolver
            .resolve_bool_value("static-bool", &ctx)
            .await
            .unwrap();
        assert_eq!(cached.reason, Some(EvaluationReason::Cached));

        // Storage DATA update invalidates cache
        let updated_json =
            TEST_FLAGS_JSON.replace(r#""defaultVariant": "on""#, r#""defaultVariant": "off""#);
        tx.send(QueuePayload {
            payload_type: QueuePayloadType::Data,
            flag_data: updated_json,
            metadata: None,
        })
        .await
        .unwrap();

        let updated = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let res = resolver
                    .resolve_bool_value("static-bool", &ctx)
                    .await
                    .unwrap();
                if !res.value && res.reason == Some(EvaluationReason::Static) {
                    return res;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for updated flag");
        assert!(!updated.value);
        assert_eq!(updated.variant.as_deref(), Some("off"));

        // Re-populate cache, then send ERROR storage state change and verify purge
        let re_cached = resolver
            .resolve_bool_value("static-bool", &ctx)
            .await
            .unwrap();
        assert_eq!(re_cached.reason, Some(EvaluationReason::Cached));

        tx.send(QueuePayload {
            payload_type: QueuePayloadType::Error,
            flag_data: "stream error".to_string(),
            metadata: None,
        })
        .await
        .unwrap();

        let after_err = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let res = resolver
                    .resolve_bool_value("static-bool", &ctx)
                    .await
                    .unwrap();
                if res.reason == Some(EvaluationReason::Static) {
                    return res;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for error-triggered cache purge");
        assert!(!after_err.value);
        assert_eq!(after_err.reason, Some(EvaluationReason::Static));

        resolver.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_in_process_disabled_cache_still_drains_state_receiver() {
        let (resolver, tx) = build_resolver(
            TEST_FLAGS_JSON,
            Some(CacheSettings {
                cache_type: CacheType::Disabled,
                max_size: 100,
                ttl: None,
            }),
        )
        .await;

        let ctx = EvaluationContext::default();
        let initial_epoch = resolver.check_for_updates().await;

        tx.send(QueuePayload {
            payload_type: QueuePayloadType::Data,
            flag_data: TEST_FLAGS_JSON.to_string(),
            metadata: None,
        })
        .await
        .unwrap();

        let next_epoch = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let _ = resolver
                    .resolve_bool_value("static-bool", &ctx)
                    .await
                    .unwrap();
                let epoch = resolver.state_sync.lock().await.epoch;
                if epoch > initial_epoch {
                    return epoch;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("disabled cache should still drain state_receiver");
        assert!(next_epoch > initial_epoch);

        resolver.shutdown().await.unwrap();
    }
}
