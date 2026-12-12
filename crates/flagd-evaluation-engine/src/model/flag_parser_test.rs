use super::*;
use crate::model::TargetingState;
use serde_json::json;

#[test]
fn parse_string_transposes_evaluator_refs() {
    let config = r#"{
        "$evaluators": {
            "emailSuffix": { "ends_with": [{ "var": "email" }, "@example.com"] }
        },
        "flags": {
            "my-flag": {
                "state": "ENABLED",
                "variants": {
                    "variant-a": "a",
                    "variant-b": "b"
                },
                "defaultVariant": "variant-b",
                "targeting": {
                    "if": [{ "$ref": "emailSuffix" }, "variant-a", "variant-b"]
                }
            }
        }
    }"#;

    let result = FlagParser::parse_string(config).unwrap();
    let flag = result.flags.get("my-flag").unwrap();

    assert_eq!(
        flag.targeting().unwrap(),
        &json!({
            "if": [
                { "ends_with": [{ "var": "email" }, "@example.com"] },
                "variant-a",
                "variant-b"
            ]
        })
    );
}

#[test]
fn parse_string_rejects_missing_evaluator_refs() {
    let config = r#"{
        "flags": {
            "my-flag": {
                "state": "ENABLED",
                "variants": {
                    "variant-a": "a",
                    "variant-b": "b"
                },
                "defaultVariant": "variant-b",
                "targeting": {
                    "if": [{ "$ref": "emailSuffix" }, "variant-a", "variant-b"]
                }
            }
        }
    }"#;

    let result = FlagParser::parse_string(config);

    assert!(result.is_err());
}

#[test]
fn parse_string_only_transposes_refs_in_targeting_rules() {
    let config = r#"{
        "$evaluators": {
            "emailSuffix": { "ends_with": [{ "var": "email" }, "@example.com"] }
        },
        "flags": {
            "my-flag": {
                "state": "ENABLED",
                "variants": {
                    "variant-a": { "$ref": "external-id" },
                    "variant-b": "b"
                },
                "defaultVariant": "variant-b",
                "metadata": {
                    "owner": { "$ref": "external-owner" }
                },
                "targeting": {
                    "if": [{ "$ref": "emailSuffix" }, "variant-a", "variant-b"]
                }
            }
        },
        "metadata": {
            "source": { "$ref": "external-source" }
        }
    }"#;

    let result = FlagParser::parse_string(config).unwrap();
    let flag = result.flags.get("my-flag").unwrap();

    assert_eq!(flag.variants["variant-a"], json!({ "$ref": "external-id" }));
    assert_eq!(flag.metadata["owner"], json!({ "$ref": "external-owner" }));
    assert_eq!(
        result.flag_set_metadata["source"],
        json!({ "$ref": "external-source" })
    );
    assert_eq!(
        flag.targeting().unwrap(),
        &json!({
            "if": [
                { "ends_with": [{ "var": "email" }, "@example.com"] },
                "variant-a",
                "variant-b"
            ]
        })
    );
}

#[test]
fn parse_string_compiles_targeting_upfront() {
    let config = r#"{
        "$evaluators": {
            "emailSuffix": { "ends_with": [{ "var": "email" }, "@example.com"] }
        },
        "flags": {
            "targeted": {
                "state": "ENABLED",
                "variants": { "on": true, "off": false },
                "defaultVariant": "off",
                "targeting": { "if": [{ "$ref": "emailSuffix" }, "on", "off"] }
            },
            "empty-targeting": {
                "state": "ENABLED",
                "variants": { "on": true, "off": false },
                "defaultVariant": "off",
                "targeting": {}
            },
            "static": {
                "state": "ENABLED",
                "variants": { "on": true, "off": false },
                "defaultVariant": "off"
            },
            "invalid-rule": {
                "state": "ENABLED",
                "variants": { "on": true, "off": false },
                "defaultVariant": "off",
                "targeting": { "no_such_operator": [1] }
            }
        }
    }"#;

    let result = FlagParser::parse_string(config).unwrap();
    let flag = &result.flags["targeted"];
    assert!(flag.has_targeting());
    let TargetingState::Compiled(compiled) = flag.targeting_state() else {
        panic!("expected a compiled rule, got {:?}", flag.targeting_state());
    };
    let data = json!({ "email": "user@example.com" });
    assert_eq!(
        crate::Operator::new()
            .evaluate_json(compiled, &data)
            .unwrap()
            .variant,
        Some("on".to_string())
    );

    for key in ["empty-targeting", "static"] {
        assert!(!result.flags[key].has_targeting(), "{key}");
        assert!(
            matches!(result.flags[key].targeting_state(), TargetingState::Static),
            "{key}"
        );
    }

    // datalogic compiles unknown operators; evaluation reports the error.
    let TargetingState::Compiled(invalid) = result.flags["invalid-rule"].targeting_state() else {
        panic!("expected a compiled rule");
    };
    assert!(
        crate::Operator::new()
            .evaluate_json(invalid, &json!({}))
            .is_err()
    );
}

#[test]
fn feature_flag_keeps_compiled_rule_in_sync() {
    let flag_json = json!({
        "state": "ENABLED",
        "variants": { "on": true, "off": false },
        "defaultVariant": "off",
        "targeting": { "if": [true, "on", "off"] }
    });

    // Deserializing directly (not through FlagParser) compiles the rule.
    let mut flag: FeatureFlag = serde_json::from_value(flag_json).unwrap();
    assert!(matches!(
        flag.targeting_state(),
        TargetingState::Compiled(_)
    ));

    flag.set_targeting(None);
    assert!(matches!(flag.targeting_state(), TargetingState::Static));

    // A rule datalogic cannot compile is recorded as invalid.
    flag.set_targeting(Some(json!({ "a": 1, "b": 2 })));
    assert!(
        matches!(flag.targeting_state(), TargetingState::Invalid(_)),
        "{:?}",
        flag.targeting_state()
    );

    // An explicit null rule is static, like an absent one.
    let null_rule = FeatureFlag::new(
        "ENABLED",
        Some("off".to_string()),
        HashMap::new(),
        Some(serde_json::Value::Null),
        HashMap::new(),
    );
    assert!(!null_rule.has_targeting());
    assert!(matches!(
        null_rule.targeting_state(),
        TargetingState::Static
    ));
}

#[test]
fn parse_string_accepts_flags_without_a_default_variant() {
    // defaultVariant is optional and may be null per the flag definitions
    // schema, so a flag set that contains such a flag must still parse and
    // must not take the valid flags down with it.
    let config = r#"{
        "flags": {
            "valid": {
                "state": "ENABLED",
                "variants": { "on": true, "off": false },
                "defaultVariant": "on"
            },
            "omitted": {
                "state": "ENABLED",
                "variants": { "small": 10, "big": 1000 }
            },
            "null-default": {
                "state": "ENABLED",
                "variants": { "on": true, "off": false },
                "defaultVariant": null
            }
        }
    }"#;

    let result =
        FlagParser::parse_string(config).expect("a flag without defaultVariant must parse");

    assert_eq!(result.flags.len(), 3);
    assert_eq!(
        result.flags.get("valid").unwrap().default_variant,
        Some("on".to_string())
    );
    assert_eq!(result.flags.get("omitted").unwrap().default_variant, None);
    assert_eq!(
        result.flags.get("null-default").unwrap().default_variant,
        None
    );
}

#[test]
fn parse_string_keeps_targeting_when_the_default_variant_is_missing() {
    let config = r#"{
        "flags": {
            "no-default": {
                "state": "ENABLED",
                "variants": { "normal": "CFO", "special": "CEO" },
                "targeting": {
                    "if": [{ "==": [{ "var": "email" }, "jobs@orange.com"] }, "special", null]
                }
            }
        }
    }"#;

    let result = FlagParser::parse_string(config).unwrap();
    let flag = result.flags.get("no-default").unwrap();

    assert_eq!(flag.default_variant, None);
    assert!(matches!(
        flag.targeting_state(),
        TargetingState::Compiled(_)
    ));
}
