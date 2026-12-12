//! Evaluation steps shared by the in-process resolvers.

use crate::resolver::in_process::targeting::Operator;
use flagd_evaluation_engine::{FeatureFlag, FlagdEvaluationError, TargetingState};
use open_feature::{
    EvaluationContext, EvaluationContextFieldValue, EvaluationError, EvaluationErrorCode,
    EvaluationReason, FlagMetadata, FlagMetadataValue,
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
        _ => return Ok((default_variant(flag, flag_key)?, EvaluationReason::Static)),
    };

    let outcome = operator
        .evaluate(flag_key, compiled, context)
        .map_err(targeting_evaluation_error)?;
    Ok(match outcome.variant {
        Some(variant) => (variant, EvaluationReason::TargetingMatch),
        None => (default_variant(flag, flag_key)?, EvaluationReason::Default),
    })
}

/// The variant a flag falls back to, or `FlagNotFound` when it declares no
/// default variant. The provider never sees the caller's code default, so an
/// error is how a flag without one defers to it.
fn default_variant(flag: &FeatureFlag, flag_key: &str) -> Result<String, EvaluationError> {
    flag.default_variant.clone().ok_or_else(|| {
        EvaluationError::builder()
            .code(EvaluationErrorCode::FlagNotFound)
            .message(format!("Flag {} has no default variant", flag_key))
            .build()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn static_flag(default_variant: Option<&str>) -> FeatureFlag {
        FeatureFlag::new(
            "ENABLED",
            default_variant.map(str::to_string),
            HashMap::from([("on".to_string(), JsonValue::Bool(true))]),
            None,
            HashMap::new(),
        )
    }

    #[test]
    fn a_static_flag_without_a_default_variant_defers_to_the_code_default() {
        let operator = Operator::new();
        let error = evaluate_targeting(
            &operator,
            "no-default",
            &static_flag(None),
            &EvaluationContext::default(),
        )
        .expect_err("a flag with no default variant cannot resolve a variant");

        assert_eq!(error.code, EvaluationErrorCode::FlagNotFound);
        assert!(
            error
                .message
                .as_deref()
                .unwrap_or_default()
                .contains("no default variant"),
            "{:?}",
            error.message
        );
    }

    #[test]
    fn a_static_flag_with_a_default_variant_still_resolves() {
        let operator = Operator::new();
        let (variant, reason) = evaluate_targeting(
            &operator,
            "with-default",
            &static_flag(Some("on")),
            &EvaluationContext::default(),
        )
        .unwrap();

        assert_eq!(variant, "on");
        assert_eq!(reason, EvaluationReason::Static);
    }
}
