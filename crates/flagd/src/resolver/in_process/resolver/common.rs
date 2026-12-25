//! Evaluation steps shared by the in-process resolvers.

use crate::resolver::in_process::targeting::Operator;
use flagd_evaluation_engine::{FeatureFlag, FlagdEvaluationError, TargetingState};
use open_feature::{
    EvaluationContext, EvaluationContextFieldValue, EvaluationError, EvaluationErrorCode,
    EvaluationReason, FlagMetadata, FlagMetadataValue, StructValue, Value,
};
use serde_json::Value as JsonValue;

/// Picks the variant for an enabled flag: its default for a static flag,
/// otherwise the result of its compiled targeting rule.
pub(super) fn evaluate_targeting(
    operator: &Operator,
    flag_key: &str,
    flag: &FeatureFlag,
    context: &EvaluationContext,
) -> Result<(String, EvaluationReason), EvaluationError> {
    let compiled = match flag.targeting_state() {
        TargetingState::Compiled(compiled) => compiled,
        TargetingState::Invalid(message) => {
            return Err(targeting_evaluation_error(FlagdEvaluationError::Parse(
                message.clone(),
            )));
        }
        _ => return Ok((flag.default_variant.clone(), EvaluationReason::Static)),
    };

    let outcome = operator
        .evaluate(flag_key, compiled, context)
        .map_err(targeting_evaluation_error)?;
    Ok(match outcome.variant {
        Some(variant) => (variant, EvaluationReason::TargetingMatch),
        None => (flag.default_variant.clone(), EvaluationReason::Default),
    })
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

pub(super) fn enrich_context(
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

pub(super) fn resolve_metadata(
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

/// Converts the JSON object of a variant, with the objects and arrays nested in it.
pub(super) fn struct_value(value: &JsonValue) -> Option<StructValue> {
    value.as_object().map(|object| StructValue {
        fields: object
            .iter()
            .map(|(key, value)| (key.clone(), feature_value(value)))
            .collect(),
    })
}

fn feature_value(value: &JsonValue) -> Value {
    match value {
        JsonValue::Bool(value) => Value::Bool(*value),
        JsonValue::Number(value) => match value.as_i64() {
            Some(value) => Value::Int(value),
            None => Value::Float(value.as_f64().unwrap_or_default()),
        },
        JsonValue::String(value) => Value::String(value.clone()),
        JsonValue::Array(values) => Value::Array(values.iter().map(feature_value).collect()),
        JsonValue::Object(_) => Value::Struct(struct_value(value).unwrap_or_default()),
        // OpenFeature has no null, the other resolvers return an empty string as well
        JsonValue::Null => Value::String(String::new()),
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
