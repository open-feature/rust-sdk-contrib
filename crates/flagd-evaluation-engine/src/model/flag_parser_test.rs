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
fn parse_string_isolates_broken_evaluator_refs() {
    let config = r#"{
        "$evaluators": {
            "emailSuffix": { "ends_with": [{ "var": "email" }, "@example.com"] },
            "nested": { "and": [{ "$ref": "unknown" }, true] },
            "loop": { "!": [{ "$ref": "loop" }] }
        },
        "flags": {
            "valid": {
                "state": "ENABLED",
                "variants": { "on": true, "off": false },
                "defaultVariant": "off",
                "targeting": { "if": [{ "$ref": "emailSuffix" }, "on", "off"] }
            },
            "missing-ref": {
                "state": "ENABLED",
                "variants": { "on": true, "off": false },
                "defaultVariant": "off",
                "targeting": { "if": [{ "$ref": "unknown" }, "on", "off"] }
            },
            "missing-nested-ref": {
                "state": "ENABLED",
                "variants": { "on": true, "off": false },
                "defaultVariant": "off",
                "targeting": { "if": [{ "$ref": "nested" }, "on", "off"] }
            },
            "circular-ref": {
                "state": "ENABLED",
                "variants": { "on": true, "off": false },
                "defaultVariant": "off",
                "targeting": { "if": [{ "$ref": "loop" }, "on", "off"] }
            }
        }
    }"#;

    let result = FlagParser::parse_string(config).unwrap();

    assert!(matches!(
        result.flags["valid"].targeting_state(),
        TargetingState::Compiled(_)
    ));
    for (key, expected) in [
        ("missing-ref", "'unknown' was not found"),
        ("missing-nested-ref", "'unknown' was not found"),
        ("circular-ref", "Circular evaluator reference"),
    ] {
        let TargetingState::Invalid(message) = result.flags[key].targeting_state() else {
            panic!("{key}: {:?}", result.flags[key].targeting_state());
        };
        assert!(message.contains(expected), "{key}: {message}");
    }
    assert_eq!(
        result.flags["missing-ref"].targeting().unwrap(),
        &json!({ "if": [{ "$ref": "unknown" }, "on", "off"] })
    );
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
        "off",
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
