# Flagd Evaluation Engine

A JSONLogic-based evaluation engine for flagd, providing local flag evaluation with support for targeting rules, fractional rollouts, and semantic version comparisons.

## Features

- **JSONLogic-based Targeting**: Support for complex targeting rules using JSONLogic
- **Fractional Rollouts**: Consistent hashing (murmurhash3) for percentage-based rollouts
- **Semantic Versioning**: Compare values using semver operators (^, ~, =, !=, <, <=, >, >=)
- **String Operations**: Custom operators for "starts_with" and "ends_with" comparisons

## Installation
Add the dependency in your `Cargo.toml`:

```bash
cargo add flagd-evaluation-engine
```

## Usage

```rust
use flagd_evaluation_engine::{FlagdEvaluationError, FeatureFlag, FlagParser, Operator};
use open_feature::EvaluationContext;

fn main() {
    // Create the operator for evaluating targeting rules
    let operator = Operator::new();
    // Create evaluation context
    let context = EvaluationContext::default()
        .with_targeting_key("user-123")
        .with_custom_field("tier", "premium");

    // Apply a targeting rule (synchronous)
    let result = operator.apply(
        "my-flag",
        r#"{"if": [{"==": [{"var": "tier"}, "premium"]}, "gold", "silver"]}"#,
        &context,
    );
    println!("Result: {:?}", result);
}
```

### Compiling rules once

`Operator::apply` parses and compiles the rule on every call. To evaluate a rule
repeatedly, compile it once; `FlagParser` already does this and stores the result in
`FeatureFlag::compiled_targeting`.

```rust
use flagd_evaluation_engine::Operator;
use open_feature::EvaluationContext;
use serde_json::json;

let operator = Operator::new();
let compiled = operator
    .compile(&json!({"if": [{"==": [{"var": "tier"}, "premium"]}, "gold", "silver"]}))
    .unwrap();

// OpenFeature context: targetingKey and $flagd are added for you
let ctx = EvaluationContext::default().with_custom_field("tier", "premium");
assert_eq!(operator.evaluate("my-flag", &compiled, &ctx).unwrap(), Some("gold".into()));

// JSON data used as-is (keeps nulls, reads no clock): you add targetingKey and $flagd
let data = json!({"tier": "basic", "$flagd": {"flagKey": "my-flag", "timestamp": 1765000000}});
assert_eq!(operator.evaluate_json(&compiled, &data).unwrap(), Some("silver".into()));
```

On `wasm32-unknown-unknown` there is no system clock, so `evaluate` and `apply` omit
`$flagd.timestamp`; use `evaluate_json` and supply it.

## License

Apache 2.0 - See [LICENSE](./LICENSE) for more information.
