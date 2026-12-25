use crate::targeting::{CompiledTargeting, compile_rule};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// A flag definition from a flagd configuration.
///
/// The targeting rule is compiled when the flag is created or deserialized,
/// and recompiled by [`Self::set_targeting`], so [`Self::targeting_state`]
/// always matches [`Self::targeting`]. Build one with [`Self::new`] or by
/// deserializing it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "RawFeatureFlag")]
#[non_exhaustive]
pub struct FeatureFlag {
    pub state: String,
    pub default_variant: String,
    pub variants: HashMap<String, serde_json::Value>,
    targeting: Option<serde_json::Value>,
    pub metadata: HashMap<String, serde_json::Value>,
    #[serde(skip)]
    targeting_state: TargetingState,
}

/// The compiled form of a flag's targeting rule.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub enum TargetingState {
    /// No targeting rule (absent, `null` or `{}`): the flag is static.
    #[default]
    Static,
    /// A rule compiled and ready to evaluate.
    Compiled(CompiledTargeting),
    /// A rule that failed to compile or refers to an evaluator that can't be
    /// resolved, with the error message. Evaluating the flag is a parse error.
    Invalid(String),
}

/// The serialized shape of [`FeatureFlag`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFeatureFlag {
    state: String,
    default_variant: String,
    variants: HashMap<String, serde_json::Value>,
    targeting: Option<serde_json::Value>,
    #[serde(default)]
    metadata: HashMap<String, serde_json::Value>,
}

impl From<RawFeatureFlag> for FeatureFlag {
    fn from(raw: RawFeatureFlag) -> Self {
        FeatureFlag::new(
            raw.state,
            raw.default_variant,
            raw.variants,
            raw.targeting,
            raw.metadata,
        )
    }
}

impl PartialEq for FeatureFlag {
    fn eq(&self, other: &Self) -> bool {
        // targeting_state is derived from targeting, so it is not compared
        self.state == other.state
            && self.default_variant == other.default_variant
            && self.variants == other.variants
            && self.targeting == other.targeting
            && self.metadata == other.metadata
    }
}

impl FeatureFlag {
    /// Creates a flag, compiling its targeting rule.
    pub fn new(
        state: impl Into<String>,
        default_variant: impl Into<String>,
        variants: HashMap<String, serde_json::Value>,
        targeting: Option<serde_json::Value>,
        metadata: HashMap<String, serde_json::Value>,
    ) -> Self {
        let targeting_state = compile_targeting(targeting.as_ref());
        FeatureFlag {
            state: state.into(),
            default_variant: default_variant.into(),
            variants,
            targeting,
            metadata,
            targeting_state,
        }
    }

    /// The targeting rule as configured.
    pub fn targeting(&self) -> Option<&serde_json::Value> {
        self.targeting.as_ref()
    }

    /// Replaces the targeting rule and recompiles it.
    pub fn set_targeting(&mut self, targeting: Option<serde_json::Value>) {
        self.targeting_state = compile_targeting(targeting.as_ref());
        self.targeting = targeting;
    }

    /// Marks the targeting rule as unusable, so that evaluating the flag is a parse error.
    pub(super) fn invalidate_targeting(&mut self, message: String) {
        self.targeting_state = TargetingState::Invalid(message);
    }

    /// The compiled targeting rule, compiled once when the flag was created.
    pub fn targeting_state(&self) -> &TargetingState {
        &self.targeting_state
    }

    /// Whether the flag has a targeting rule to evaluate (absent, `null` or
    /// `{}` means static).
    pub fn has_targeting(&self) -> bool {
        is_targeting_rule(self.targeting.as_ref())
    }

    pub fn get_targeting(&self) -> String {
        self.targeting
            .as_ref()
            .map(|t| t.to_string())
            .unwrap_or_else(|| "{}".to_string())
    }
}

fn is_targeting_rule(targeting: Option<&serde_json::Value>) -> bool {
    match targeting {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Object(map)) => !map.is_empty(),
        Some(_) => true,
    }
}

fn compile_targeting(targeting: Option<&serde_json::Value>) -> TargetingState {
    match targeting {
        Some(rule) if is_targeting_rule(targeting) => match compile_rule(rule) {
            Ok(compiled) => TargetingState::Compiled(compiled),
            Err(e) => TargetingState::Invalid(e.to_string()),
        },
        _ => TargetingState::Static,
    }
}

#[derive(Debug)]
pub struct ParsingResult {
    pub flags: HashMap<String, FeatureFlag>,
    pub flag_set_metadata: HashMap<String, serde_json::Value>,
}
