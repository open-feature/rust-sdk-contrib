use crate::error::FlagdEvaluationError;
use datalogic_rs::bumpalo::Bump;
use datalogic_rs::datavalue::OwnedDataValue;
use datalogic_rs::operator::EvalContext;
use datalogic_rs::{ArenaExt, CustomOperator, DataValue};
use datalogic_rs::{Engine, Logic};
use open_feature::{EvaluationContext, EvaluationContextFieldValue};
use serde_json::Value;
use std::sync::{Arc, OnceLock};

mod fractional;
mod semver;

use fractional::FractionalOperator;
use semver::SemVerOperator;

/// The datalogic engine with the flagd custom operators registered.
///
/// Shared by every [`Operator`], so a rule compiled by one operator (or by
/// [`crate::FlagParser`]) can be evaluated by any other.
fn shared_engine() -> &'static Arc<Engine> {
    static ENGINE: OnceLock<Arc<Engine>> = OnceLock::new();
    ENGINE.get_or_init(|| {
        Arc::new(
            Engine::builder()
                .add_operator("fractional", FractionalOperator)
                .add_operator("sem_ver", SemVerOperator)
                .add_operator("starts_with", StartsWithOperator)
                .add_operator("ends_with", EndsWithOperator)
                .build(),
        )
    })
}

/// A targeting rule compiled once, ready to be evaluated many times.
///
/// Cheap to clone (reference counted) and safe to share across threads.
/// Create one with [`Operator::compile`]; [`crate::FlagParser`] and
/// deserializing a [`crate::FeatureFlag`] compile its rule upfront (see
/// [`crate::FeatureFlag::targeting_state`]).
#[derive(Clone)]
pub struct CompiledTargeting(Arc<Logic>);

impl std::fmt::Debug for CompiledTargeting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CompiledTargeting").finish_non_exhaustive()
    }
}

/// Compiles a targeting rule with the shared engine.
pub(crate) fn compile_rule(
    targeting_rule: &Value,
) -> Result<CompiledTargeting, FlagdEvaluationError> {
    shared_engine()
        .compile_arc(targeting_rule)
        .map(CompiledTargeting)
        .map_err(|e| {
            FlagdEvaluationError::Parse(format!("Failed to compile targeting rule: {:?}", e))
        })
}

/// The result of evaluating a targeting rule.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TargetingOutcome {
    /// The variant the rule selected, or `None` when it returned `null`
    /// and the flag's default variant applies.
    pub variant: Option<String>,
}

/// Source of `$flagd.timestamp`: Unix time in seconds, or `None` to omit it.
type Clock = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

/// JSONLogic-based targeting rule evaluator for flag evaluation
///
/// Supports custom operators for flagd-specific targeting:
/// - `fractional`: Consistent hashing for percentage-based rollouts
/// - `sem_ver`: Semantic version comparison
/// - `starts_with` / `ends_with`: String prefix and suffix comparison
#[derive(Clone)]
pub struct Operator {
    logic: Arc<Engine>,
    /// `None` uses the system clock.
    clock: Option<Clock>,
}

impl std::fmt::Debug for Operator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Operator")
            .field("custom_clock", &self.clock.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for Operator {
    fn default() -> Self {
        Self::new()
    }
}

impl Operator {
    /// An operator that reads `$flagd.timestamp` from the system clock.
    ///
    /// On `wasm32-unknown-unknown`, which has no system clock, the timestamp
    /// is omitted unless a clock is supplied with [`Self::with_clock`].
    pub fn new() -> Self {
        Operator {
            logic: Arc::clone(shared_engine()),
            clock: None,
        }
    }

    /// An operator that takes `$flagd.timestamp` (Unix seconds) from `clock`.
    ///
    /// For hosts without a system clock (WASM, FFI) and for deterministic
    /// tests of time-based rules. Returning `None` omits the timestamp.
    pub fn with_clock(clock: impl Fn() -> Option<u64> + Send + Sync + 'static) -> Self {
        Operator {
            logic: Arc::clone(shared_engine()),
            clock: Some(Arc::new(clock)),
        }
    }

    fn now(&self) -> Option<u64> {
        match &self.clock {
            Some(clock) => clock(),
            None => unix_now(),
        }
    }

    /// Compiles a targeting rule so it can be evaluated repeatedly without
    /// re-parsing it.
    pub fn compile(
        &self,
        targeting_rule: &Value,
    ) -> Result<CompiledTargeting, FlagdEvaluationError> {
        compile_rule(targeting_rule)
    }

    /// Parses, compiles and evaluates a targeting rule in one step.
    ///
    /// Prefer [`Self::compile`] once plus [`Self::evaluate`] per evaluation.
    pub fn apply(
        &self,
        flag_key: &str,
        targeting_rule: &str,
        ctx: &EvaluationContext,
    ) -> Result<Option<String>, FlagdEvaluationError> {
        let targeting_rule: Value = serde_json::from_str(targeting_rule)?;
        let compiled = self.compile(&targeting_rule)?;
        Ok(self.evaluate(flag_key, &compiled, ctx)?.variant)
    }

    /// Evaluates a compiled targeting rule against an OpenFeature context.
    ///
    /// `targetingKey`, `$flagd.flagKey` and `$flagd.timestamp` are added to
    /// the evaluation data, overriding custom fields of the same name.
    pub fn evaluate(
        &self,
        flag_key: &str,
        compiled: &CompiledTargeting,
        ctx: &EvaluationContext,
    ) -> Result<TargetingOutcome, FlagdEvaluationError> {
        let context_data = self.build_context(flag_key, ctx);
        self.evaluate_json(compiled, &context_data)
    }

    /// Evaluates a compiled targeting rule against evaluation data given as
    /// JSON, adding the flagd properties.
    ///
    /// `$flagd.flagKey` and `$flagd.timestamp` (from this operator's clock)
    /// are set in `data`, replacing any `$flagd` the caller provided; `null`
    /// values in `data` are preserved. `data` must be a JSON object (or
    /// `null`, treated as empty). `targetingKey` is taken from `data` as is.
    pub fn evaluate_json_enriched(
        &self,
        flag_key: &str,
        compiled: &CompiledTargeting,
        data: Value,
    ) -> Result<TargetingOutcome, FlagdEvaluationError> {
        let mut root = match data {
            Value::Object(map) => map,
            Value::Null => serde_json::Map::new(),
            other => {
                return Err(FlagdEvaluationError::Targeting(format!(
                    "Evaluation data must be a JSON object, got {other}"
                )));
            }
        };
        root.insert("$flagd".to_string(), self.flagd_properties(flag_key));
        self.evaluate_json(compiled, &Value::Object(root))
    }

    /// Evaluates a compiled targeting rule against evaluation data given as
    /// JSON, used as-is.
    ///
    /// No flagd properties are added and no clock is read: the caller is
    /// responsible for `targetingKey`, `$flagd.flagKey` and
    /// `$flagd.timestamp`. Prefer [`Self::evaluate_json_enriched`] unless the
    /// data already carries them.
    ///
    /// Per the flagd specification, a rule must return a variant name, a
    /// boolean (shorthand for the `"true"`/`"false"` variants) or `null`
    /// (the default variant); any other result is an error.
    pub fn evaluate_json(
        &self,
        compiled: &CompiledTargeting,
        data: &Value,
    ) -> Result<TargetingOutcome, FlagdEvaluationError> {
        let mut session = self.logic.session();
        let variant = match session.eval(&compiled.0, data) {
            Ok(OwnedDataValue::String(s)) => Some(s),
            Ok(OwnedDataValue::Bool(b)) => Some(b.to_string()),
            Ok(OwnedDataValue::Null) => None,
            Ok(other) => {
                return Err(FlagdEvaluationError::Targeting(format!(
                    "Targeting rule returned {}, expected a variant name, boolean or null",
                    other.to_json_string()
                )));
            }
            Err(e) => {
                tracing::debug!("DataLogic evaluation error: {:?}", e);
                return Err(FlagdEvaluationError::Parse(format!(
                    "Failed to evaluate targeting rule: {:?}",
                    e
                )));
            }
        };
        Ok(TargetingOutcome { variant })
    }

    fn flagd_properties(&self, flag_key: &str) -> Value {
        let mut flagd_props = serde_json::Map::new();
        flagd_props.insert("flagKey".to_string(), Value::String(flag_key.to_string()));
        if let Some(timestamp) = self.now() {
            flagd_props.insert(
                "timestamp".to_string(),
                Value::Number(serde_json::Number::from(timestamp)),
            );
        }
        Value::Object(flagd_props)
    }

    fn build_context(&self, flag_key: &str, ctx: &EvaluationContext) -> Value {
        let mut root = serde_json::Map::new();

        // Custom fields first, so the flagd properties below take precedence.
        for (key, value) in &ctx.custom_fields {
            root.insert(key.clone(), self.evaluation_context_value_to_json(value));
        }

        if let Some(targeting_key) = &ctx.targeting_key {
            root.insert(
                "targetingKey".to_string(),
                Value::String(targeting_key.clone()),
            );
        }

        root.insert("$flagd".to_string(), self.flagd_properties(flag_key));

        Value::Object(root)
    }

    /// Convert EvaluationContextFieldValue to serde_json::Value
    fn evaluation_context_value_to_json(&self, value: &EvaluationContextFieldValue) -> Value {
        match value {
            EvaluationContextFieldValue::String(s) => Value::String(s.clone()),
            EvaluationContextFieldValue::Bool(b) => Value::Bool(*b),
            EvaluationContextFieldValue::Int(i) => Value::Number(serde_json::Number::from(*i)),
            EvaluationContextFieldValue::Float(f) => {
                if let Some(num) = serde_json::Number::from_f64(*f) {
                    Value::Number(num)
                } else {
                    Value::Null
                }
            }
            EvaluationContextFieldValue::DateTime(dt) => Value::String(dt.to_string()),
            EvaluationContextFieldValue::Struct(s) => {
                // Try to downcast to StructValue or Value for proper serialization
                if let Some(struct_value) = s.downcast_ref::<open_feature::StructValue>() {
                    self.struct_value_to_json(struct_value)
                } else if let Some(of_value) = s.downcast_ref::<open_feature::Value>() {
                    self.open_feature_value_to_json(of_value)
                } else {
                    // Fallback for other types - serialize as string representation
                    Value::Object(serde_json::Map::new())
                }
            }
        }
    }

    /// Convert StructValue to serde_json::Value with proper nested serialization
    fn struct_value_to_json(&self, struct_value: &open_feature::StructValue) -> Value {
        let mut map = serde_json::Map::new();
        for (key, value) in &struct_value.fields {
            map.insert(key.clone(), self.open_feature_value_to_json(value));
        }
        Value::Object(map)
    }

    /// Convert OpenFeature Value to serde_json::Value
    fn open_feature_value_to_json(&self, value: &open_feature::Value) -> Value {
        match value {
            open_feature::Value::String(s) => Value::String(s.clone()),
            open_feature::Value::Bool(b) => Value::Bool(*b),
            open_feature::Value::Int(i) => Value::Number(serde_json::Number::from(*i)),
            open_feature::Value::Float(f) => {
                if let Some(num) = serde_json::Number::from_f64(*f) {
                    Value::Number(num)
                } else {
                    Value::Null
                }
            }
            open_feature::Value::Struct(s) => self.struct_value_to_json(s),
            open_feature::Value::Array(arr) => Value::Array(
                arr.iter()
                    .map(|v| self.open_feature_value_to_json(v))
                    .collect(),
            ),
        }
    }
}

/// Current Unix time in seconds, or `None` where the target has no clock.
/// The default clock of [`Operator`].
///
/// `std::time::SystemTime::now()` panics on `wasm32-unknown-unknown`.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn unix_now() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
fn unix_now() -> Option<u64> {
    None
}

struct StartsWithOperator;
struct EndsWithOperator;

impl CustomOperator for StartsWithOperator {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _context: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        Ok(string_op(args, arena, |text, pattern| {
            text.starts_with(pattern)
        }))
    }
}

impl CustomOperator for EndsWithOperator {
    fn evaluate<'a>(
        &self,
        args: &[&'a DataValue<'a>],
        _context: &mut EvalContext<'_, 'a>,
        arena: &'a Bump,
    ) -> datalogic_rs::Result<&'a DataValue<'a>> {
        Ok(string_op(args, arena, |text, pattern| {
            text.ends_with(pattern)
        }))
    }
}

/// Returns null (not false) for non-string inputs or a wrong argument count, per the flagd spec.
fn string_op<'a>(
    args: &[&'a DataValue<'a>],
    arena: &'a Bump,
    op: impl Fn(&str, &str) -> bool,
) -> &'a DataValue<'a> {
    match args {
        [text, pattern] => match (text.as_str(), pattern.as_str()) {
            (Some(text), Some(pattern)) => arena.bool(op(text, pattern)),
            _ => arena.null(),
        },
        _ => arena.null(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use open_feature::{EvaluationContext, StructValue, Value as OFValue};
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn test_build_context_with_targeting_key() {
        let operator = Operator::new();
        let ctx = EvaluationContext::default().with_targeting_key("user-123");

        let result = operator.build_context("test-flag", &ctx);

        assert!(result.is_object());
        let obj = result.as_object().unwrap();
        assert_eq!(obj.get("targetingKey").unwrap(), "user-123");
        assert!(obj.contains_key("$flagd"));

        let flagd = obj.get("$flagd").unwrap().as_object().unwrap();
        assert_eq!(flagd.get("flagKey").unwrap(), "test-flag");
        assert!(flagd.contains_key("timestamp"));
    }

    #[test]
    fn test_build_context_with_custom_fields() {
        let operator = Operator::new();
        let ctx = EvaluationContext::default()
            .with_custom_field("string_field", "value")
            .with_custom_field("int_field", 42i64)
            .with_custom_field("bool_field", true)
            .with_custom_field("float_field", 3.14f64);

        let result = operator.build_context("test-flag", &ctx);
        let obj = result.as_object().unwrap();

        assert_eq!(obj.get("string_field").unwrap(), "value");
        assert_eq!(obj.get("int_field").unwrap(), 42);
        assert_eq!(obj.get("bool_field").unwrap(), true);
        assert_eq!(obj.get("float_field").unwrap(), 3.14);
    }

    #[test]
    fn test_open_feature_value_to_json_primitives() {
        let operator = Operator::new();

        assert_eq!(
            operator.open_feature_value_to_json(&OFValue::String("test".to_string())),
            Value::String("test".to_string())
        );
        assert_eq!(
            operator.open_feature_value_to_json(&OFValue::Bool(true)),
            Value::Bool(true)
        );
        assert_eq!(
            operator.open_feature_value_to_json(&OFValue::Int(42)),
            Value::Number(42.into())
        );
        assert_eq!(
            operator.open_feature_value_to_json(&OFValue::Float(3.14)),
            Value::Number(serde_json::Number::from_f64(3.14).unwrap())
        );
    }

    #[test]
    fn test_struct_value_to_json() {
        let operator = Operator::new();

        let mut fields = HashMap::new();
        fields.insert("name".to_string(), OFValue::String("test".to_string()));
        fields.insert("count".to_string(), OFValue::Int(5));
        fields.insert("enabled".to_string(), OFValue::Bool(true));

        let struct_value = StructValue { fields };
        let result = operator.struct_value_to_json(&struct_value);

        assert!(result.is_object());
        let obj = result.as_object().unwrap();
        assert_eq!(obj.get("name").unwrap(), "test");
        assert_eq!(obj.get("count").unwrap(), 5);
        assert_eq!(obj.get("enabled").unwrap(), true);
    }

    #[test]
    fn test_nested_struct_value_to_json() {
        let operator = Operator::new();

        // Create nested struct
        let mut inner_fields = HashMap::new();
        inner_fields.insert(
            "inner_key".to_string(),
            OFValue::String("inner_value".to_string()),
        );
        let inner_struct = StructValue {
            fields: inner_fields,
        };

        let mut outer_fields = HashMap::new();
        outer_fields.insert(
            "outer_key".to_string(),
            OFValue::String("outer_value".to_string()),
        );
        outer_fields.insert("nested".to_string(), OFValue::Struct(inner_struct));

        let outer_struct = StructValue {
            fields: outer_fields,
        };
        let result = operator.struct_value_to_json(&outer_struct);

        assert!(result.is_object());
        let obj = result.as_object().unwrap();
        assert_eq!(obj.get("outer_key").unwrap(), "outer_value");

        let nested = obj.get("nested").unwrap().as_object().unwrap();
        assert_eq!(nested.get("inner_key").unwrap(), "inner_value");
    }

    #[test]
    fn test_array_value_to_json() {
        let operator = Operator::new();

        let array = vec![
            OFValue::String("a".to_string()),
            OFValue::Int(1),
            OFValue::Bool(true),
        ];

        let result = operator.open_feature_value_to_json(&OFValue::Array(array));

        assert!(result.is_array());
        let arr = result.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0], "a");
        assert_eq!(arr[1], 1);
        assert_eq!(arr[2], true);
    }

    #[test]
    fn test_apply_simple_targeting_rule() {
        let operator = Operator::new();
        let ctx = EvaluationContext::default().with_custom_field("tier", "premium");

        // Simple if rule: if tier == "premium" then "gold" else "silver"
        let rule = r#"{
            "if": [
                {"==": [{"var": "tier"}, "premium"]},
                "gold",
                "silver"
            ]
        }"#;

        let result = operator.apply("test-flag", rule, &ctx).unwrap();
        assert_eq!(result, Some("gold".to_string()));
    }

    #[test]
    fn test_apply_targeting_rule_with_default() {
        let operator = Operator::new();
        let ctx = EvaluationContext::default().with_custom_field("tier", "basic");

        let rule = r#"{
            "if": [
                {"==": [{"var": "tier"}, "premium"]},
                "gold",
                "silver"
            ]
        }"#;

        let result = operator.apply("test-flag", rule, &ctx).unwrap();
        assert_eq!(result, Some("silver".to_string()));
    }

    #[test]
    fn test_apply_targeting_rule_with_string_operators() {
        let operator = Operator::new();
        let ctx = EvaluationContext::default().with_custom_field("email", "employee@company.com");

        let ends_with_rule = r#"{
            "if": [
                {"ends_with": [{"var": "email"}, "@company.com"]},
                "internal",
                "external"
            ]
        }"#;

        let result = operator.apply("test-flag", ends_with_rule, &ctx).unwrap();
        assert_eq!(result, Some("internal".to_string()));

        let starts_with_rule = r#"{
            "if": [
                {"starts_with": [{"var": "email"}, "employee@"]},
                "internal",
                "external"
            ]
        }"#;

        let result = operator.apply("test-flag", starts_with_rule, &ctx).unwrap();
        assert_eq!(result, Some("internal".to_string()));
    }

    #[test]
    fn test_string_operators_with_extra_argument_return_null() {
        let operator = Operator::new();
        let ctx = EvaluationContext::default();

        for rule in [
            r#"{"starts_with": ["abc", "a", "x"]}"#,
            r#"{"ends_with": ["abc", "c", "x"]}"#,
        ] {
            assert_eq!(operator.apply("test-flag", rule, &ctx).unwrap(), None);
        }
    }

    #[test]
    fn test_apply_empty_targeting_returns_none() {
        let operator = Operator::new();
        let ctx = EvaluationContext::default();

        let rule = "null";
        let result = operator.apply("test-flag", rule, &ctx).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_apply_substring_operators_with_numeric_pattern() {
        let operator = Operator::new();
        let ctx = EvaluationContext::default().with_custom_field("id", "3");

        let rule = r#"{
            "if": [
                {"starts_with": [{"var": "id"}, "abc"]},
                "prefix",
                {"if": [
                    {"ends_with": [{"var": "id"}, "xyz"]},
                    "postfix",
                    {"if": [
                        {"ends_with": [{"var": "id"}, 3]},
                        "fail",
                        "none"
                    ]}
                ]}
            ]
        }"#;

        let result = operator.apply("test-flag", rule, &ctx).unwrap();
        assert_eq!(result, Some("none".to_string()));
    }

    fn fractional_basic_rule() -> Value {
        let mut rule = vec![serde_json::json!({"var": "hashing_input"})];
        rule.extend((1..=25).map(|i| serde_json::json!([format!("bucket{i}"), 4])));
        serde_json::json!({ "fractional": rule })
    }

    #[test]
    fn test_compiled_evaluate_matches_apply() {
        let operator = Operator::new();
        let rule = r#"{"if": [{"ends_with": [{"var": "email"}, "@company.com"]}, "internal", "external"]}"#;
        let compiled = operator
            .compile(&serde_json::from_str(rule).unwrap())
            .unwrap();

        for email in ["a@company.com", "a@example.com"] {
            let ctx = EvaluationContext::default().with_custom_field("email", email);
            assert_eq!(
                operator
                    .evaluate("test-flag", &compiled, &ctx)
                    .unwrap()
                    .variant,
                operator.apply("test-flag", rule, &ctx).unwrap()
            );
        }
    }

    #[test]
    fn test_compiled_rule_is_shared_across_operators() {
        let compiled = Operator::new()
            .compile(&serde_json::json!({"starts_with": [{"var": "id"}, "abc"]}))
            .unwrap();
        let ctx = EvaluationContext::default().with_custom_field("id", "abcdef");

        let result = Operator::new()
            .evaluate("test-flag", &compiled, &ctx)
            .unwrap();
        assert_eq!(result.variant, Some("true".to_string()));
    }

    #[test]
    fn test_unknown_operator_errors_at_evaluation() {
        let operator = Operator::new();
        let compiled = operator
            .compile(&serde_json::json!({"no_such_operator": [1]}))
            .unwrap();
        assert!(
            operator
                .evaluate_json(&compiled, &serde_json::json!({}))
                .is_err()
        );
    }

    #[test]
    fn test_evaluate_json_uses_data_verbatim() {
        let operator = Operator::new();
        let compiled = operator
            .compile(&serde_json::json!({"var": "$flagd.flagKey"}))
            .unwrap();

        // No enrichment: $flagd is only present if the caller provides it.
        assert_eq!(
            operator
                .evaluate_json(&compiled, &serde_json::json!({}))
                .unwrap()
                .variant,
            None
        );
        let data = serde_json::json!({"$flagd": {"flagKey": "my-flag", "timestamp": 1}});
        assert_eq!(
            operator.evaluate_json(&compiled, &data).unwrap().variant,
            Some("my-flag".to_string())
        );
    }

    /// Expectations from flagd-testbed v3.11.0 targeting.feature
    /// ("Fractional operator with advanced structures", @fractional-v3).
    /// The null cases cannot be expressed through an OpenFeature context.
    #[test]
    fn test_evaluate_json_preserves_nulls_for_fractional_bucketing() {
        let operator = Operator::new();
        let compiled = operator.compile(&fractional_basic_rule()).unwrap();

        for (hashing_input, expected) in [
            (r#"{"a": [] }"#, "bucket12"),
            (r#"{"a": [1, [], 3], "b": null}"#, "bucket3"),
            (r#"{"a": [1, "two", true, [], null]}"#, "bucket23"),
            (r#"{"x": [{"a": {"b": null}}] }"#, "bucket6"),
        ] {
            let input: Value = serde_json::from_str(hashing_input).unwrap();
            let data = serde_json::json!({ "hashing_input": input });
            assert_eq!(
                operator.evaluate_json(&compiled, &data).unwrap().variant,
                Some(expected.to_string()),
                "hashing_input {hashing_input}"
            );
        }
    }

    fn eval_json(rule: Value, data: Value) -> Result<TargetingOutcome, FlagdEvaluationError> {
        let operator = Operator::new();
        operator.evaluate_json(&operator.compile(&rule).unwrap(), &data)
    }

    #[test]
    fn test_boolean_result_is_variant_shorthand() {
        for (rule, expected) in [(json!(true), "true"), (json!(false), "false")] {
            let outcome = eval_json(json!({"if": [true, rule, null]}), json!({})).unwrap();
            assert_eq!(outcome.variant.as_deref(), Some(expected));
        }
    }

    #[test]
    fn test_non_variant_results_are_errors() {
        for result in [json!(1), json!(1.5), json!(["a"]), json!({"a": 1})] {
            assert!(
                matches!(
                    eval_json(json!({"var": "result"}), json!({ "result": result })),
                    Err(FlagdEvaluationError::Targeting(_))
                ),
                "{result}"
            );
        }
    }

    #[test]
    fn test_flagd_properties_override_custom_fields() {
        let operator = Operator::with_clock(|| Some(42));
        let ctx = EvaluationContext::default()
            .with_targeting_key("real-key")
            .with_custom_field("targetingKey", "spoofed")
            .with_custom_field("$flagd", "spoofed");

        let data = operator.build_context("real-flag", &ctx);
        assert_eq!(data["targetingKey"], "real-key");
        assert_eq!(
            data["$flagd"],
            json!({"flagKey": "real-flag", "timestamp": 42})
        );
    }

    #[test]
    fn test_injected_clock_drives_timestamp_rules() {
        let rule = json!({"if": [{"<": [{"var": "$flagd.timestamp"}, 1000]}, "active", "expired"]});
        let ctx = EvaluationContext::default();
        for (now, expected) in [(999, "active"), (1000, "expired")] {
            let operator = Operator::with_clock(move || Some(now));
            let compiled = operator.compile(&rule).unwrap();
            assert_eq!(
                operator
                    .evaluate("f", &compiled, &ctx)
                    .unwrap()
                    .variant
                    .as_deref(),
                Some(expected)
            );
            assert_eq!(
                operator
                    .evaluate_json_enriched("f", &compiled, json!({}))
                    .unwrap()
                    .variant
                    .as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn test_evaluate_json_enriched_adds_flagd_and_keeps_nulls() {
        let operator = Operator::with_clock(|| Some(7));
        let compiled = operator
            .compile(&json!({"cat": [{"var": "$flagd.flagKey"}, "/", {"var": "$flagd.timestamp"}]}))
            .unwrap();
        let data = json!({"$flagd": {"flagKey": "spoofed"}, "n": null});
        assert_eq!(
            operator
                .evaluate_json_enriched("my-flag", &compiled, data)
                .unwrap()
                .variant
                .as_deref(),
            Some("my-flag/7")
        );

        // Null data is an empty object; any other non-object is rejected.
        let key = operator.compile(&json!({"var": "$flagd.flagKey"})).unwrap();
        assert_eq!(
            operator
                .evaluate_json_enriched("my-flag", &key, Value::Null)
                .unwrap()
                .variant
                .as_deref(),
            Some("my-flag")
        );
        assert!(
            operator
                .evaluate_json_enriched("my-flag", &key, json!([1]))
                .is_err()
        );
    }

    #[test]
    fn test_enriched_fractional_shorthand_hashes_flag_key() {
        let operator = Operator::new();
        let compiled = operator
            .compile(&json!({"fractional": [["a", 50], ["b", 50]]}))
            .unwrap();
        let ctx = EvaluationContext::default().with_targeting_key("user-1");
        assert_eq!(
            operator
                .evaluate_json_enriched("flag", &compiled, json!({"targetingKey": "user-1"}))
                .unwrap(),
            operator.evaluate("flag", &compiled, &ctx).unwrap()
        );
    }
}
