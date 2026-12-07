use crate::error::FlagdError;
use crate::resolver::in_process::storage::FileConnector;
use crate::resolver::in_process::targeting::Operator;
use crate::resolver::in_process::{FlagStore, StorageState, StorageStateChange};
use crate::{CacheService, CacheSettings};
use async_trait::async_trait;
use flagd_evaluation_engine::FlagdEvaluationError;
use flagd_evaluation_engine::model::value_converter::ValueConverter;
use open_feature::provider::{FeatureProvider, ProviderMetadata, ResolutionDetails};
use open_feature::{
    EvaluationContext, EvaluationContextFieldValue, EvaluationError, EvaluationErrorCode,
    FlagMetadata, FlagMetadataValue, StructValue, Value,
};
use serde_json::Value as JsonValue;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::debug;

pub struct FileResolver {
    store: Arc<FlagStore>,
    operator: Operator,
    metadata: ProviderMetadata,
    cache: Option<Arc<CacheService<Value>>>,
    state_receiver: Arc<Mutex<tokio::sync::mpsc::Receiver<StorageStateChange>>>,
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

        let cache = cache_settings.map(|settings| Arc::new(CacheService::new(settings)));

        Ok(Self {
            store,
            operator: Operator::new(),
            metadata: ProviderMetadata::new("flagd"),
            cache,
            state_receiver: Arc::new(Mutex::new(state_receiver)),
        })
    }

    /// Check for flag updates and clear cache if needed (non-blocking)
    async fn check_for_updates(&self) {
        if self.cache.is_none() {
            return;
        }

        let mut receiver = self.state_receiver.lock().await;

        // Drain all pending state changes (non-blocking)
        let mut should_clear = false;
        while let Ok(state_change) = receiver.try_recv() {
            if state_change.storage_state == StorageState::Ok {
                should_clear = true;
            }
        }

        if should_clear {
            debug!("Flag store updated, clearing cache");
            if let Some(cache) = &self.cache {
                cache.purge().await;
            }
        }
    }

    async fn resolve_value<T>(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
        value_converter: impl Fn(&serde_json::Value) -> Option<T>,
        type_name: &str,
    ) -> Result<ResolutionDetails<T>, EvaluationError> {
        // Check for flag updates and clear cache if needed
        self.check_for_updates().await;

        if let Some(cache) = &self.cache
            && let Some(cached_value) = cache.get(flag_key, context).await
        {
            debug!("Cache hit for key: {}", flag_key);
            let json_value = cached_value.to_serde_json();
            if let Some(value) = value_converter(&json_value) {
                return Ok(ResolutionDetails::new(value));
            }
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

        let (variant, reason) = if !flag.has_targeting() {
            (flag.default_variant, open_feature::EvaluationReason::Static)
        } else {
            let result = match &flag.compiled_targeting {
                Some(compiled) => self
                    .operator
                    .evaluate(flag_key, compiled, &enriched_context),
                None => self
                    .operator
                    .apply(flag_key, &flag.get_targeting(), &enriched_context),
            };
            match result.map_err(targeting_evaluation_error)? {
                Some(variant) => (variant, open_feature::EvaluationReason::TargetingMatch),
                None => (
                    flag.default_variant,
                    open_feature::EvaluationReason::Default,
                ),
            }
        };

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

        if let Some(cache) = &self.cache {
            let _ = cache
                .add(flag_key, context, Value::String(variant_value.to_string()))
                .await;
        }

        Ok(ResolutionDetails {
            value,
            variant: Some(variant),
            reason: Some(reason),
            flag_metadata,
        })
    }
}

fn targeting_evaluation_error(error: FlagdEvaluationError) -> EvaluationError {
    let message = error.to_string();
    let code = match error {
        FlagdEvaluationError::Parse(_) | FlagdEvaluationError::Json(_) => {
            EvaluationErrorCode::ParseError
        }
        _ => EvaluationErrorCode::General(message.clone()),
    };

    EvaluationError::builder()
        .code(code)
        .message(message)
        .build()
}

fn enrich_context(
    context: &EvaluationContext,
    sync_metadata: &std::collections::HashMap<String, JsonValue>,
) -> EvaluationContext {
    let mut enriched = context.clone();

    for (key, value) in sync_metadata {
        if enriched.custom_fields.contains_key(key) {
            continue;
        }
        if let Some(value) = context_field_value(value) {
            enriched.add_custom_field(key.clone(), value);
        }
    }

    enriched
}

fn context_field_value(value: &JsonValue) -> Option<EvaluationContextFieldValue> {
    match value {
        JsonValue::Bool(value) => Some(EvaluationContextFieldValue::Bool(*value)),
        JsonValue::Number(value) => {
            if let Some(value) = value.as_i64() {
                Some(EvaluationContextFieldValue::Int(value))
            } else {
                value.as_f64().map(EvaluationContextFieldValue::Float)
            }
        }
        JsonValue::String(value) => Some(EvaluationContextFieldValue::String(value.clone())),
        _ => None,
    }
}

fn resolve_metadata(
    flag_set_metadata: &std::collections::HashMap<String, JsonValue>,
    flag_metadata: &std::collections::HashMap<String, JsonValue>,
) -> Option<FlagMetadata> {
    let mut metadata = FlagMetadata::default();

    for (key, value) in flag_set_metadata {
        if let Some(value) = metadata_value(value) {
            metadata.add_value(key.clone(), value);
        }
    }

    for (key, value) in flag_metadata {
        if let Some(value) = metadata_value(value) {
            metadata.add_value(key.clone(), value);
        }
    }

    if metadata.values.is_empty() {
        None
    } else {
        Some(metadata)
    }
}

fn metadata_value(value: &JsonValue) -> Option<FlagMetadataValue> {
    match value {
        JsonValue::Bool(value) => Some(FlagMetadataValue::Bool(*value)),
        JsonValue::Number(value) => {
            if let Some(value) = value.as_i64() {
                Some(FlagMetadataValue::Int(value))
            } else {
                value.as_f64().map(FlagMetadataValue::Float)
            }
        }
        JsonValue::String(value) => Some(FlagMetadataValue::String(value.clone())),
        _ => None,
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
        self.resolve_value(flag_key, context, |v| v.as_bool(), "boolean")
            .await
    }

    async fn resolve_int_value(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
    ) -> Result<ResolutionDetails<i64>, EvaluationError> {
        self.resolve_value(flag_key, context, |v| v.as_i64(), "integer")
            .await
    }

    async fn resolve_float_value(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
    ) -> Result<ResolutionDetails<f64>, EvaluationError> {
        self.resolve_value(flag_key, context, |v| v.as_f64(), "float")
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
            "struct",
        )
        .await
    }
}
