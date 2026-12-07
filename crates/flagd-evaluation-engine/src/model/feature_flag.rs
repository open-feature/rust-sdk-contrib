use crate::targeting::CompiledTargeting;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureFlag {
    pub state: String,
    pub default_variant: String,
    pub variants: HashMap<String, serde_json::Value>,
    pub targeting: Option<serde_json::Value>,
    #[serde(default)]
    pub metadata: HashMap<String, serde_json::Value>,
    /// `targeting` compiled once by [`crate::FlagParser`]; `None` when the flag has
    /// no targeting rule or the rule failed to compile.
    #[serde(skip)]
    pub compiled_targeting: Option<CompiledTargeting>,
}

impl PartialEq for FeatureFlag {
    fn eq(&self, other: &Self) -> bool {
        // compiled_targeting is derived from targeting, so it is not compared
        self.state == other.state
            && self.default_variant == other.default_variant
            && self.variants == other.variants
            && self.targeting == other.targeting
            && self.metadata == other.metadata
    }
}

impl FeatureFlag {
    /// Whether the flag has a targeting rule to evaluate (absent or `{}` means static).
    pub fn has_targeting(&self) -> bool {
        match &self.targeting {
            None => false,
            Some(serde_json::Value::Object(map)) => !map.is_empty(),
            Some(_) => true,
        }
    }

    pub fn get_targeting(&self) -> String {
        self.targeting
            .as_ref()
            .map(|t| t.to_string())
            .unwrap_or_else(|| "{}".to_string())
    }
}

#[derive(Debug)]
pub struct ParsingResult {
    pub flags: HashMap<String, FeatureFlag>,
    pub flag_set_metadata: HashMap<String, serde_json::Value>,
}
