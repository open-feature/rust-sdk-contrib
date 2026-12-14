# AWS SSM Parameter Store Provider for OpenFeature

An [OpenFeature](https://openfeature.dev/) provider that resolves feature flags from
[AWS Systems Manager Parameter Store](https://docs.aws.amazon.com/systems-manager/latest/userguide/systems-manager-parameter-store.html).

Each flag key is a parameter name, optionally joined to a prefix. The parameter's value
is parsed into the requested type. This is the Rust counterpart of the
[Go AWS SSM provider](https://github.com/open-feature/go-sdk-contrib/tree/main/providers/aws-ssm).

## Features

- Boolean, integer, float, string and struct (JSON object) flags
- `SecureString` decryption through KMS
- Optional parameter prefix, such as `/myapp/prod/features`
- Optional in-memory TTL cache, to cut latency and avoid `GetParameter` throttling
- Startup check, so bad credentials, region or IAM setup fail when the provider is created
- Flag metadata with the parameter's version, type, last-modified time and ARN

## Installation

```bash
cargo add tokio open-feature open-feature-aws-ssm
cargo add aws-config # to load AWS credentials and region
```

Minimum supported Rust version: **1.94.1**. This follows the AWS SDK for Rust's own
MSRV policy.

## Usage

```rust
use std::time::Duration;
use aws_config::BehaviorVersion;
use open_feature::OpenFeature;
use open_feature_aws_ssm::{AwsSsmOptions, AwsSsmProvider};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let sdk_config = aws_config::load_defaults(BehaviorVersion::latest()).await;

    let provider = AwsSsmProvider::from_conf(
        &sdk_config,
        AwsSsmOptions::new()
            .with_prefix("/myapp/prod/features")
            .with_decryption(true)
            .with_cache_ttl(Duration::from_secs(30)),
    )
    .await?; // fails on invalid credentials, region or IAM setup

    let mut api = OpenFeature::singleton_mut().await;
    api.set_provider(provider).await;
    let client = api.create_client();
    drop(api);

    // Reads /myapp/prod/features/new-checkout
    let enabled = client
        .get_bool_value("new-checkout", None, None)
        .await
        .unwrap_or(false);
    println!("new-checkout: {enabled}");
    Ok(())
}
```

To control region, credentials, retries or endpoints yourself (for example LocalStack),
build an `aws_sdk_ssm::Client` and pass it to `AwsSsmProvider::new`. The crate
re-exports `aws_sdk_ssm` so the versions always match.

## Options

| Option | Default | Description |
|---|---|---|
| `with_decryption(bool)` | `false` | Decrypt `SecureString` parameters. Needs `kms:Decrypt`. |
| `with_prefix(str)` | none | Joined to every flag key with a single `/`. |
| `with_cache_ttl(Duration)` | no cache | Cache lookups for this long. A zero TTL disables the cache. |
| `with_probe_parameter(str)` | `__openfeature_probe__` | Parameter used by the startup check, relative to the prefix. |
| `with_startup_check(bool)` | `true` | Run the startup check when the provider is created. |

## Flag keys and parameter names

| Prefix | Flag key | Parameter name |
|---|---|---|
| none | `/features/new-checkout` | `/features/new-checkout` |
| `/myapp/prod` | `new-checkout` | `/myapp/prod/new-checkout` |
| `myapp/prod` | `new-checkout` | `/myapp/prod/new-checkout` |
| `/myapp/prod/` | `/new-checkout` | `/myapp/prod/new-checkout` |
| `/myapp/prod` | `new-checkout:3` | `/myapp/prod/new-checkout:3` (version 3) |
| `/myapp/prod` | `new-checkout:live` | `/myapp/prod/new-checkout:live` (label `live`) |

## Value parsing

| Flag type | Parameter value | On failure |
|---|---|---|
| bool | exactly `true` or `false`, as accepted by Rust's `bool::from_str` | `PARSE_ERROR` |
| int | an `i64`, such as `42` or `-7` | `PARSE_ERROR` |
| float | an `f64`, such as `0.25` | `PARSE_ERROR` |
| string | returned as stored | n/a |
| struct | a JSON object | `PARSE_ERROR` for invalid JSON, `null` values or out-of-range integers; `TYPE_MISMATCH` for valid JSON that isn't an object |

Notes:

- **`StringList`** parameters come back as the raw comma-separated string.
- **`SecureString`** parameters return their encrypted value unless `with_decryption(true)` is set.
- Error messages never include parameter values.

## Errors

| Cause | OpenFeature error code |
|---|---|
| Parameter, version or label not found | `FLAG_NOT_FOUND` |
| Value can't be parsed | `PARSE_ERROR` |
| JSON that isn't an object (struct flags) | `TYPE_MISMATCH` |
| Any other AWS error (IAM, KMS, throttling, network) | `GENERAL`, carrying the AWS error code (such as `AccessDeniedException`) and the SDK's message |

## Resolution details

- **Reason:** `STATIC`, or `CACHED` when served from the cache. The evaluation context is not used.
- **Flag metadata:**

| Key | Type | Value |
|---|---|---|
| `ssm_version` | int | Parameter version |
| `ssm_type` | string | `String`, `StringList` or `SecureString` |
| `ssm_last_modified` | string | Last-modified time, RFC 3339 |
| `ssm_arn` | string | Parameter ARN |

## Caching

When `with_cache_ttl` is set:

- Entries are keyed on the full parameter name, including the prefix and any version or label suffix.
- Found parameters **and** "not found" results are cached. A newly created parameter can take up to one TTL to appear.
- Other errors are never cached. If an entry has expired and the refresh fails, the error is returned rather than the stale value.
- The cache is in memory and grows with the number of distinct flag keys evaluated.
- Concurrent misses for the same key each call SSM. Calls are not deduplicated.

## Startup check

`AwsSsmProvider::new` and `from_conf` make one `GetParameter` call on the probe parameter.

- A `ParameterNotFound` response counts as success. IAM is evaluated before existence, so it
  proves credentials, region, network and permissions all work.
- Anything else, such as `AccessDeniedException`, missing credentials or a timeout, returns
  `AwsSsmError::StartupCheck`.
- To also check KMS access, point the probe at a real `SecureString` with decryption enabled.
- Disable the check with `with_startup_check(false)`.

The check happens in the constructor because `FeatureProvider::initialize` cannot report
a failure in `open-feature` 0.3.

## IAM permissions

```json
{
  "Effect": "Allow",
  "Action": "ssm:GetParameter",
  "Resource": "arn:aws:ssm:<region>:<account>:parameter/myapp/prod/features/*"
}
```

Add `kms:Decrypt` on the parameters' KMS key when using `with_decryption(true)`.

## Differences from the Go provider

- Struct flags are parsed from JSON. The Go provider always returns the default value.
- Bool parsing is strict (`true` / `false`). Go's `strconv.ParseBool` also accepts `1`, `0`, `t` and `f`.
- Specific error codes (`FLAG_NOT_FOUND`, `PARSE_ERROR`, `TYPE_MISMATCH`) replace `GENERAL` for every failure.
- Flag metadata holds parameter details rather than the SDK's internal request metadata.
- Adds an optional prefix, TTL cache and startup check.

## TLS and HTTP client

The default `default-https-client` feature uses the AWS SDK's default HTTP client
(hyper 1 + rustls with `aws-lc-rs`). To use a different HTTP client or TLS stack, disable
default features, enable `rt-tokio`, and set `http_client` on your `aws_sdk_ssm::Config`.

## Testing

```bash
cargo test -p open-feature-aws-ssm
```

Tests use [`aws-smithy-mocks`](https://docs.rs/aws-smithy-mocks) against a real
`aws_sdk_ssm::Client`, so they need no AWS account or network.

To try the provider against real AWS or [LocalStack](https://localstack.cloud/), run the
`basic` example. See [`examples/basic.rs`](examples/basic.rs) for the parameters to
create first:

```bash
# LocalStack: export AWS_ENDPOINT_URL=http://localhost:4566 and test credentials first
cargo run -p open-feature-aws-ssm --example basic
```

## License

Apache 2.0. See [LICENSE](../../LICENSE).
