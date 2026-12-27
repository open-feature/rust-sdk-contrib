use crate::cache::{CachedResolution, should_cache};
use crate::error::FlagdError;
use crate::resolver::in_process::storage::FileConnector;
use crate::resolver::in_process::targeting::Operator;
use crate::resolver::in_process::{FlagStore, StorageState, StorageStateChange};
use crate::{CacheService, CacheSettings};
use async_trait::async_trait;
use open_feature::provider::{FeatureProvider, ProviderMetadata, ResolutionDetails};
use open_feature::{EvaluationContext, EvaluationError, EvaluationErrorCode, StructValue, Value};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::debug;

use super::common::{enrich_context, evaluate_targeting, resolve_metadata};

struct StateSync {
    receiver: tokio::sync::mpsc::Receiver<StorageStateChange>,
    epoch: u64,
    pending_purge: bool,
}

pub struct FileResolver {
    store: Arc<FlagStore>,
    operator: Operator,
    metadata: ProviderMetadata,
    cache: Option<Arc<CacheService<CachedResolution>>>,
    state_sync: Arc<Mutex<StateSync>>,
}
impl FileResolver {
    pub async fn new(
        source_path: String,
        cache_settings: Option<CacheSettings>,
    ) -> Result<Self, FlagdError> {
        let connector = FileConnector::new(source_path);
        let (store, mut state_receiver) = FlagStore::new(Arc::new(connector));
        let store = Arc::new(store);

        store.init().await?;

        // Wait for initial state update with timeout
        if let Ok(Some(state_change)) =
            tokio::time::timeout(std::time::Duration::from_secs(5), state_receiver.recv()).await
        {
            if state_change.storage_state != StorageState::Ok {
                return Err(FlagdError::Sync(
                    "Failed to initialize flag store".to_string(),
                ));
            }
        } else {
            return Err(FlagdError::Timeout(
                "Timeout waiting for initial flag state".to_string(),
            ));
        }

        let cache = cache_settings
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

    async fn resolve_value<T>(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
        value_converter: impl Fn(&serde_json::Value) -> Option<T>,
        from_cache_value: impl Fn(Value) -> Option<T>,
        to_cache_value: impl Fn(&T) -> Value,
        type_name: &str,
    ) -> Result<ResolutionDetails<T>, EvaluationError> {
        // Check for flag updates and clear cache if needed
        let start_epoch = self.check_for_updates().await;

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
impl FeatureProvider for FileResolver {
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
                                serde_json::Value::String(s) => Value::String(s.clone()),
                                serde_json::Value::Number(n) => {
                                    if n.is_i64() {
                                        Value::Int(n.as_i64().unwrap())
                                    } else {
                                        Value::Float(n.as_f64().unwrap())
                                    }
                                }
                                serde_json::Value::Bool(b) => Value::Bool(*b),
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
