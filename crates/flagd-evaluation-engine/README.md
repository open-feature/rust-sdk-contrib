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
repeatedly, compile it once. A `FeatureFlag` compiles its rule when it is parsed,
deserialized or built with `FeatureFlag::new`; read it with
`FeatureFlag::targeting_state()`.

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
let outcome = operator.evaluate("my-flag", &compiled, &ctx).unwrap();
assert_eq!(outcome.variant.as_deref(), Some("gold"));

// JSON data (keeps nulls): $flagd.flagKey and $flagd.timestamp are added for you
let outcome = operator
    .evaluate_json_enriched("my-flag", &compiled, json!({"tier": "basic"}))
    .unwrap();
assert_eq!(outcome.variant.as_deref(), Some("silver"));
```

`evaluate_json` uses the data exactly as given, without adding `$flagd`.

A rule must return a variant name, a boolean (shorthand for the `"true"` and
`"false"` variants) or `null` (the default variant); any other result is an error.

### Clock

`$flagd.timestamp` comes from the system clock. On `wasm32-unknown-unknown`, which
has none, it is omitted unless the host supplies a clock, which also makes
time-based rules testable:

```rust
use flagd_evaluation_engine::Operator;

let operator = Operator::with_clock(|| Some(1_765_000_000));
```

## License

Apache 2.0 - See [LICENSE](./LICENSE) for more information.
